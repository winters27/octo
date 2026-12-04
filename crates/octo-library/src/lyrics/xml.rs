//! Go's `encoding/xml` `Decoder.Token` (Go 1.27.4, `xml.go`) with the settings `xml.NewDecoder`
//! gives: strict, no auto-close list, no entity map, no charset reader and no default name space.
//! Navidrome's TTML parser reads its documents through it.

use std::collections::HashMap;

use super::go::{decode_rune, equal_fold, parse_uint};

/// The name space of the `xml` prefix.
const XML_URL: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_PREFIX: &str = "xmlns";
const XML_PREFIX: &str = "xml";

/// One token of Go's `Decoder.Token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
    Start(StartElement),
    End(Name),
    CharData(String),
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "the TTML reader skips comments; the tests read them")
    )]
    Comment(String),
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "the TTML reader skips processing instructions; the tests read them"
        )
    )]
    ProcInst {
        target: String,
        inst: String,
    },
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "the TTML reader skips directives; the tests read them")
    )]
    Directive(String),
}

/// Go's `xml.Name`: `space` is the name space URL once translated, else the prefix as written.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Name {
    pub(super) space: String,
    pub(super) local: String,
}

/// Go's `xml.StartElement`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StartElement {
    pub(super) name: Name,
    pub(super) attrs: Vec<Attr>,
}

/// Go's `xml.Attr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Attr {
    pub(super) name: Name,
    pub(super) value: String,
}

/// Any error Go's decoder returns other than `io.EOF`, with Go's message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct XmlError(pub(super) String);

impl std::fmt::Display for XmlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What stopped reading, kept like Go's `d.err`: once set, every later read returns it.
#[derive(Debug, Clone)]
enum Stop {
    /// Go's `io.EOF`.
    Eof,
    Error(String),
}

/// A token of Go's `rawToken`: names still carry their prefix as `space`.
enum Raw {
    Start(Name, Vec<Attr>),
    End(Name),
    CharData(String),
    Comment(Vec<u8>),
    ProcInst(String, Vec<u8>),
    Directive(Vec<u8>),
}

/// One record of Go's decoder stack: an open element, or a name space binding that an open
/// element's attributes replaced (with the value it had before, if any).
enum Frame {
    Start(Name),
    Ns { local: String, previous: Option<String> },
}

/// Go's `xml.Decoder` over one document.
pub(super) struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
    line: usize,
    buf: Vec<u8>,
    stack: Vec<Frame>,
    ns: HashMap<String, String>,
    stop: Option<Stop>,
    /// The end element owed by a self-closing `<a/>` (Go's `needClose` and `toClose`).
    to_close: Option<Name>,
}

impl<'a> Decoder<'a> {
    /// Go's `xml.NewDecoder` over the document.
    pub(super) fn new(input: &'a str) -> Self {
        Decoder {
            input: input.as_bytes(),
            pos: 0,
            line: 1,
            buf: Vec::new(),
            stack: Vec::new(),
            ns: HashMap::new(),
            stop: None,
            to_close: None,
        }
    }

    /// Go's `Decoder.Token`: the next token, `Ok(None)` at the end of the document (Go's
    /// `io.EOF`), an error when the document is malformed, its elements unbalanced or it ends
    /// inside an element.
    pub(super) fn token(&mut self) -> Result<Option<Token>, XmlError> {
        let raw = match self.raw_token() {
            Ok(raw) => raw,
            Err(Stop::Eof) if self.stack.is_empty() => return Ok(None),
            Err(Stop::Eof) => return Err(XmlError(self.syntax_message("unexpected EOF"))),
            Err(Stop::Error(message)) => return Err(XmlError(message)),
        };
        Ok(Some(match raw {
            Raw::Start(mut name, mut attrs) => {
                // The bindings an element declares apply to its own name and attributes, so
                // they are recorded first.
                for attr in &attrs {
                    if attr.name.space == XMLNS_PREFIX {
                        self.bind(attr.name.local.clone(), attr.value.clone());
                    }
                    if attr.name.space.is_empty() && attr.name.local == XMLNS_PREFIX {
                        self.bind(String::new(), attr.value.clone());
                    }
                }
                self.stack.push(Frame::Start(name.clone()));
                self.translate(&mut name, true);
                for attr in &mut attrs {
                    self.translate(&mut attr.name, false);
                }
                Token::Start(StartElement { name, attrs })
            }
            Raw::End(mut name) => {
                if let Err(message) = self.pop_element(&mut name) {
                    self.stop = Some(Stop::Error(message.clone()));
                    return Err(XmlError(message));
                }
                Token::End(name)
            }
            Raw::CharData(data) => Token::CharData(data),
            Raw::Comment(data) => Token::Comment(String::from_utf8_lossy(&data).into_owned()),
            Raw::ProcInst(target, inst) => Token::ProcInst {
                target,
                inst: String::from_utf8_lossy(&inst).into_owned(),
            },
            Raw::Directive(data) => Token::Directive(String::from_utf8_lossy(&data).into_owned()),
        }))
    }

    /// Go's `pushNs` and the binding it records: `ns[local] = url`.
    fn bind(&mut self, local: String, url: String) {
        let previous = self.ns.insert(local.clone(), url);
        self.stack.push(Frame::Ns { local, previous });
    }

    /// Go's `translate`: the prefix of a name as its bound URL. Unprefixed attribute names keep
    /// no name space; `xmlns` names are left as written.
    fn translate(&self, name: &mut Name, is_element_name: bool) {
        if name.space == XMLNS_PREFIX || (name.space.is_empty() && !is_element_name) {
            return;
        }
        if name.space == XML_PREFIX {
            name.space = XML_URL.to_owned();
        } else if name.space.is_empty() && name.local == XMLNS_PREFIX {
            return;
        }
        if let Some(url) = self.ns.get(&name.space) {
            name.space = url.clone();
        }
    }

    /// Go's `popElement`: the end element must close the element on top of the stack, by
    /// prefix and local name as written; then the bindings that element made are undone.
    fn pop_element(&mut self, name: &mut Name) -> Result<(), String> {
        match self.stack.pop() {
            Some(Frame::Start(open)) => {
                if open.local != name.local {
                    return Err(
                        self.syntax_message(&format!("element <{}> closed by </{}>", open.local, name.local))
                    );
                }
                if open.space != name.space {
                    let space = if name.space.is_empty() {
                        "\"\""
                    } else {
                        name.space.as_str()
                    };
                    return Err(self.syntax_message(&format!(
                        "element <{}> in space {} closed by </{}> in space {}",
                        open.local, open.space, name.local, space
                    )));
                }
            }
            _ => {
                return Err(self.syntax_message(&format!("unexpected end element </{}>", name.local)));
            }
        }
        self.translate(name, true);
        while let Some(Frame::Ns { .. }) = self.stack.last() {
            if let Some(Frame::Ns { local, previous }) = self.stack.pop() {
                match previous {
                    Some(url) => {
                        self.ns.insert(local, url);
                    }
                    None => {
                        self.ns.remove(&local);
                    }
                }
            }
        }
        Ok(())
    }

    /// Go's `SyntaxError` text at the current line.
    fn syntax_message(&self, message: &str) -> String {
        format!("XML syntax error on line {}: {}", self.line, message)
    }

    /// Records a syntax error as the decoder's stop.
    fn fail(&mut self, message: &str) {
        self.stop = Some(Stop::Error(self.syntax_message(message)));
    }

    /// The recorded stop, after a reader returned nothing.
    fn stopped(&self) -> Stop {
        self.stop
            .clone()
            .unwrap_or_else(|| Stop::Error("xml: the reader stopped without an error".to_owned()))
    }

    /// Go's `getc`: the next byte, or `None` with the stop recorded (`io.EOF` at the end).
    fn getc(&mut self) -> Option<u8> {
        if self.stop.is_some() {
            return None;
        }
        match self.input.get(self.pos) {
            Some(&b) => {
                self.pos += 1;
                if b == b'\n' {
                    self.line += 1;
                }
                Some(b)
            }
            None => {
                self.stop = Some(Stop::Eof);
                None
            }
        }
    }

    /// Go's `mustgetc`: as `getc`, the end of the input being a syntax error.
    fn mustgetc(&mut self) -> Option<u8> {
        let b = self.getc();
        if b.is_none() && matches!(self.stop, Some(Stop::Eof)) {
            self.fail("unexpected EOF");
        }
        b
    }

    /// Go's `ungetc`, always of the byte just read.
    fn ungetc(&mut self, b: u8) {
        if b == b'\n' {
            self.line -= 1;
        }
        self.pos -= 1;
    }

    /// Go's `space`: skips XML white space.
    fn space(&mut self) {
        while let Some(b) = self.getc() {
            if !matches!(b, b' ' | b'\r' | b'\n' | b'\t') {
                self.ungetc(b);
                return;
            }
        }
    }

    /// Go's `rawToken`.
    fn raw_token(&mut self) -> Result<Raw, Stop> {
        if let Some(stop) = &self.stop {
            return Err(stop.clone());
        }
        if let Some(name) = self.to_close.take() {
            return Ok(Raw::End(name));
        }
        let Some(b) = self.getc() else {
            return Err(self.stopped());
        };
        if b != b'<' {
            self.ungetc(b);
            return match self.text(None, false) {
                Some(data) => Ok(Raw::CharData(data)),
                None => Err(self.stopped()),
            };
        }
        let Some(b) = self.mustgetc() else {
            return Err(self.stopped());
        };
        match b {
            b'/' => return self.end_element(),
            b'?' => return self.proc_inst(),
            b'!' => return self.bang(),
            _ => {}
        }
        self.ungetc(b);
        self.start_element()
    }

    /// `</name>`.
    fn end_element(&mut self) -> Result<Raw, Stop> {
        let Some(name) = self.nsname() else {
            if self.stop.is_none() {
                self.fail("expected element name after </");
            }
            return Err(self.stopped());
        };
        self.space();
        let Some(b) = self.mustgetc() else {
            return Err(self.stopped());
        };
        if b != b'>' {
            self.fail(&format!("invalid characters between </{} and >", name.local));
            return Err(self.stopped());
        }
        Ok(Raw::End(name))
    }

    /// `<?target inst?>`, with Go's checks of the `<?xml` declaration.
    fn proc_inst(&mut self) -> Result<Raw, Stop> {
        let Some(target) = self.name() else {
            if self.stop.is_none() {
                self.fail("expected target name after <?");
            }
            return Err(self.stopped());
        };
        self.space();
        self.buf.clear();
        let mut b0 = 0u8;
        loop {
            let Some(b) = self.mustgetc() else {
                return Err(self.stopped());
            };
            self.buf.push(b);
            if b0 == b'?' && b == b'>' {
                break;
            }
            b0 = b;
        }
        let data = self.buf[..self.buf.len() - 2].to_vec();
        if target == "xml" {
            let version = proc_inst_param("version", &data);
            if !version.is_empty() && version != b"1.0" {
                let message = format!(
                    "xml: unsupported version {:?}; only version 1.0 is supported",
                    String::from_utf8_lossy(version)
                );
                self.stop = Some(Stop::Error(message));
                return Err(self.stopped());
            }
            let encoding = proc_inst_param("encoding", &data);
            let is_utf8 = encoding == b"utf-8"
                || encoding == b"UTF-8"
                || std::str::from_utf8(encoding).is_ok_and(|name| equal_fold(name, "utf-8"));
            if !encoding.is_empty() && !is_utf8 {
                // Go's decoder has no charset reader unless one is set.
                let message = format!(
                    "xml: encoding {:?} declared but Decoder.CharsetReader is nil",
                    String::from_utf8_lossy(encoding)
                );
                self.stop = Some(Stop::Error(message));
                return Err(self.stopped());
            }
        }
        Ok(Raw::ProcInst(target, data))
    }

    /// `<!`: a comment, a CDATA section or a directive.
    fn bang(&mut self) -> Result<Raw, Stop> {
        let Some(b) = self.mustgetc() else {
            return Err(self.stopped());
        };
        match b {
            b'-' => return self.comment(),
            b'[' => {
                for expected in *b"CDATA[" {
                    let Some(b) = self.mustgetc() else {
                        return Err(self.stopped());
                    };
                    if b != expected {
                        self.fail("invalid <![ sequence");
                        return Err(self.stopped());
                    }
                }
                return match self.text(None, true) {
                    Some(data) => Ok(Raw::CharData(data)),
                    None => Err(self.stopped()),
                };
            }
            _ => {}
        }
        self.directive(b)
    }

    /// `<!-- comment -->`, after `<!-`.
    fn comment(&mut self) -> Result<Raw, Stop> {
        let Some(b) = self.mustgetc() else {
            return Err(self.stopped());
        };
        if b != b'-' {
            self.fail("invalid sequence <!- not part of <!--");
            return Err(self.stopped());
        }
        self.buf.clear();
        let (mut b0, mut b1) = (0u8, 0u8);
        loop {
            let Some(b) = self.mustgetc() else {
                return Err(self.stopped());
            };
            self.buf.push(b);
            if b0 == b'-' && b1 == b'-' {
                if b != b'>' {
                    self.fail("invalid sequence \"--\" not allowed in comments");
                    return Err(self.stopped());
                }
                break;
            }
            b0 = b1;
            b1 = b;
        }
        Ok(Raw::Comment(self.buf[..self.buf.len() - 3].to_vec()))
    }

    /// `<!directive>`, after `<!` and its first byte: quoted `>` do not count, nested `<...>`
    /// pairs do, and each `<!-- -->` inside becomes one space.
    fn directive(&mut self, first: u8) -> Result<Raw, Stop> {
        self.buf.clear();
        self.buf.push(first);
        let mut inquote = 0u8;
        let mut depth = 0i64;
        loop {
            let Some(mut b) = self.mustgetc() else {
                return Err(self.stopped());
            };
            if inquote == 0 && b == b'>' && depth == 0 {
                break;
            }
            // Go's `HandleB` label: a `<` not opening a comment comes back here with the byte
            // that broke the `<!--` match.
            'handle: loop {
                self.buf.push(b);
                if b == inquote {
                    inquote = 0;
                } else if inquote != 0 {
                    // Inside quotes nothing is special.
                } else if b == b'\'' || b == b'"' {
                    inquote = b;
                } else if b == b'>' {
                    depth -= 1;
                } else if b == b'<' {
                    let marker = b"!--";
                    for at in 0..marker.len() {
                        let Some(next) = self.mustgetc() else {
                            return Err(self.stopped());
                        };
                        b = next;
                        if b != marker[at] {
                            self.buf.extend_from_slice(&marker[..at]);
                            depth += 1;
                            continue 'handle;
                        }
                    }
                    // The `<` written above opened a comment: drop it, skip to `-->`, and leave
                    // one space so the parts around the comment stay apart.
                    self.buf.pop();
                    let (mut b0, mut b1) = (0u8, 0u8);
                    loop {
                        let Some(next) = self.mustgetc() else {
                            return Err(self.stopped());
                        };
                        if b0 == b'-' && b1 == b'-' && next == b'>' {
                            break;
                        }
                        b0 = b1;
                        b1 = next;
                    }
                    self.buf.push(b' ');
                }
                break;
            }
        }
        Ok(Raw::Directive(self.buf.clone()))
    }

    /// `<name attr="value" ...>` or `<name .../>`; the byte after `<` was put back.
    fn start_element(&mut self) -> Result<Raw, Stop> {
        let Some(name) = self.nsname() else {
            if self.stop.is_none() {
                self.fail("expected element name after <");
            }
            return Err(self.stopped());
        };
        let mut attrs = Vec::new();
        let mut empty = false;
        loop {
            self.space();
            let Some(b) = self.mustgetc() else {
                return Err(self.stopped());
            };
            if b == b'/' {
                empty = true;
                let Some(b) = self.mustgetc() else {
                    return Err(self.stopped());
                };
                if b != b'>' {
                    self.fail("expected /> in element");
                    return Err(self.stopped());
                }
                break;
            }
            if b == b'>' {
                break;
            }
            self.ungetc(b);
            let Some(attr_name) = self.nsname() else {
                if self.stop.is_none() {
                    self.fail("expected attribute name in element");
                }
                return Err(self.stopped());
            };
            self.space();
            let Some(b) = self.mustgetc() else {
                return Err(self.stopped());
            };
            if b != b'=' {
                self.fail("attribute name without = in element");
                return Err(self.stopped());
            }
            self.space();
            let Some(value) = self.attrval() else {
                return Err(self.stopped());
            };
            attrs.push(Attr {
                name: attr_name,
                value,
            });
        }
        if empty {
            self.to_close = Some(name.clone());
        }
        Ok(Raw::Start(name, attrs))
    }

    /// Go's `attrval` under Strict: a quoted value.
    fn attrval(&mut self) -> Option<String> {
        let b = self.mustgetc()?;
        if b == b'"' || b == b'\'' {
            return self.text(Some(b), false);
        }
        self.fail("unquoted or missing attribute value in element");
        None
    }

    /// Go's `text`: character data up to `<`, an attribute value up to its quote, or a CDATA
    /// section up to `]]>`; references replaced (only the five predefined entities and
    /// character references, as Strict has no entity map), `\r` and `\r\n` as `\n`, and every
    /// character checked against XML's Char production.
    fn text(&mut self, quote: Option<u8>, cdata: bool) -> Option<String> {
        let (mut b0, mut b1) = (0u8, 0u8);
        let mut trunc = 0usize;
        self.buf.clear();
        loop {
            let Some(b) = self.getc() else {
                if cdata {
                    if matches!(self.stop, Some(Stop::Eof)) {
                        self.fail("unexpected EOF in CDATA section");
                    }
                    return None;
                }
                break;
            };
            if quote.is_none() && b0 == b']' && b1 == b']' && b == b'>' {
                if cdata {
                    trunc = 2;
                    break;
                }
                self.fail("unescaped ]]> not in CDATA section");
                return None;
            }
            if b == b'<' && !cdata {
                if quote.is_some() {
                    self.fail("unescaped < inside quoted string");
                    return None;
                }
                self.ungetc(b'<');
                break;
            }
            if quote == Some(b) {
                break;
            }
            if b == b'&' && !cdata {
                let before = self.buf.len();
                self.buf.push(b'&');
                let mut replacement: Option<String> = None;
                let mut b = self.mustgetc()?;
                if b == b'#' {
                    self.buf.push(b);
                    b = self.mustgetc()?;
                    let mut base = 10;
                    if b == b'x' {
                        base = 16;
                        self.buf.push(b);
                        b = self.mustgetc()?;
                    }
                    let start = self.buf.len();
                    while b.is_ascii_digit() || (base == 16 && b.is_ascii_hexdigit()) {
                        self.buf.push(b);
                        b = self.mustgetc()?;
                    }
                    if b != b';' {
                        self.ungetc(b);
                    } else {
                        let digits = String::from_utf8_lossy(&self.buf[start..]).into_owned();
                        self.buf.push(b';');
                        if let Some(n) = parse_uint(&digits, base)
                            && n <= 0x10FFFF
                        {
                            // Go's `string(rune(n))`: a surrogate becomes U+FFFD.
                            let c = u32::try_from(n)
                                .ok()
                                .and_then(char::from_u32)
                                .unwrap_or('\u{fffd}');
                            replacement = Some(c.to_string());
                        }
                    }
                } else {
                    self.ungetc(b);
                    if !self.read_name() && self.stop.is_some() {
                        return None;
                    }
                    let b = self.mustgetc()?;
                    if b != b';' {
                        self.ungetc(b);
                    } else {
                        let name = self.buf[before + 1..].to_vec();
                        self.buf.push(b';');
                        if is_name(&name) {
                            replacement = predefined_entity(&name).map(str::to_owned);
                        }
                    }
                }
                if let Some(replacement) = replacement {
                    self.buf.truncate(before);
                    self.buf.extend_from_slice(replacement.as_bytes());
                    b0 = 0;
                    b1 = 0;
                    continue;
                }
                let mut entity = String::from_utf8_lossy(&self.buf[before..]).into_owned();
                if !entity.ends_with(';') {
                    entity.push_str(" (no semicolon)");
                }
                self.fail(&format!("invalid character entity {entity}"));
                return None;
            }
            if b == b'\r' {
                self.buf.push(b'\n');
            } else if b1 == b'\r' && b == b'\n' {
                // The `\n` of `\r\n` was written for the `\r`.
            } else {
                self.buf.push(b);
            }
            b0 = b1;
            b1 = b;
        }
        let data = self.buf[..self.buf.len().saturating_sub(trunc)].to_vec();
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            let (c, size) = decode_rune(rest);
            if c == '\u{fffd}' && size == 1 {
                self.fail("invalid UTF-8");
                return None;
            }
            rest = &rest[size..];
            if !is_in_character_range(c) {
                self.fail(&format!("illegal character code U+{:04X}", u32::from(c)));
                return None;
            }
        }
        match String::from_utf8(data) {
            Ok(text) => Some(text),
            Err(_) => {
                self.fail("invalid UTF-8");
                None
            }
        }
    }

    /// Go's `nsname`: a name split at its one colon into prefix and local name. A name with two
    /// colons fails without an error of its own, so the caller names the error.
    fn nsname(&mut self) -> Option<Name> {
        let s = self.name()?;
        if s.matches(':').count() > 1 {
            return None;
        }
        match s.split_once(':') {
            Some((space, local)) if !space.is_empty() && !local.is_empty() => Some(Name {
                space: space.to_owned(),
                local: local.to_owned(),
            }),
            _ => Some(Name {
                space: String::new(),
                local: s,
            }),
        }
    }

    /// Go's `name`: a name, checked against XML's name characters. A missing name fails
    /// without an error of its own (unless the input ended).
    fn name(&mut self) -> Option<String> {
        self.buf.clear();
        if !self.read_name() {
            return None;
        }
        if !is_name(&self.buf) {
            let shown = String::from_utf8_lossy(&self.buf).into_owned();
            self.fail(&format!("invalid XML name: {shown}"));
            return None;
        }
        String::from_utf8(self.buf.clone()).ok()
    }

    /// Go's `readName`: appends to the buffer the bytes up to the first single-byte character
    /// that cannot be in a name; every byte of a multi-byte character is taken.
    fn read_name(&mut self) -> bool {
        let Some(b) = self.mustgetc() else {
            return false;
        };
        if b < 0x80 && !is_name_byte(b) {
            self.ungetc(b);
            return false;
        }
        self.buf.push(b);
        loop {
            let Some(b) = self.mustgetc() else {
                return false;
            };
            if b < 0x80 && !is_name_byte(b) {
                self.ungetc(b);
                return true;
            }
            self.buf.push(b);
        }
    }
}

/// The five entities Go's decoder knows without an entity map.
fn predefined_entity(name: &[u8]) -> Option<&'static str> {
    match name {
        b"lt" => Some("<"),
        b"gt" => Some(">"),
        b"amp" => Some("&"),
        b"apos" => Some("'"),
        b"quot" => Some("\""),
        _ => None,
    }
}

/// Go's `procInst`: the quoted value after `param=` in a processing instruction, empty when
/// there is none. It searches bytes, as Go does, so a match may start inside a character.
fn proc_inst_param<'s>(param: &str, s: &'s [u8]) -> &'s [u8] {
    let mut key = param.as_bytes().to_vec();
    key.push(b'=');
    let lenp = key.len();
    let mut i = 0;
    let mut sep = 0u8;
    while i < s.len() {
        let sub = &s[i..];
        let Some(k) = sub.windows(lenp).position(|window| window == key.as_slice()) else {
            return &[];
        };
        if lenp + k >= sub.len() {
            return &[];
        }
        i += lenp + k + 1;
        let c = sub[lenp + k];
        if c == b'\'' || c == b'"' {
            sep = c;
            break;
        }
    }
    if sep == 0 {
        return &[];
    }
    match s[i..].iter().position(|&b| b == sep) {
        Some(j) => &s[i..i + j],
        None => &[],
    }
}

/// Go's `isInCharacterRange`: XML's Char production.
fn is_in_character_range(c: char) -> bool {
    matches!(u32::from(c), 0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// Go's `isNameByte`: the single-byte characters a name may hold.
fn is_name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b':' | b'.' | b'-')
}

/// Go's `isName`: a first character from [`FIRST`], the rest from [`FIRST`] or [`SECOND`].
fn is_name(s: &[u8]) -> bool {
    if s.is_empty() {
        return false;
    }
    let (c, size) = decode_rune(s);
    if (c == '\u{fffd}' && size == 1) || !in_table(FIRST, c) {
        return false;
    }
    let mut rest = &s[size..];
    while !rest.is_empty() {
        let (c, size) = decode_rune(rest);
        if (c == '\u{fffd}' && size == 1) || !(in_table(FIRST, c) || in_table(SECOND, c)) {
            return false;
        }
        rest = &rest[size..];
    }
    true
}

/// Go's `unicode.Is` over a table of `(low, high, stride)` ranges.
fn in_table(table: &[(u32, u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    table
        .iter()
        .any(|&(low, high, stride)| (low..=high).contains(&c) && (c - low) % stride == 0)
}

/// Go's `first` table: XML 1.0 (first edition) Letter, `_` and `:`.
#[rustfmt::skip]
const FIRST: &[(u32, u32, u32)] = &[
    (0x003A, 0x003A, 1), (0x0041, 0x005A, 1), (0x005F, 0x005F, 1), (0x0061, 0x007A, 1),
    (0x00C0, 0x00D6, 1), (0x00D8, 0x00F6, 1), (0x00F8, 0x00FF, 1), (0x0100, 0x0131, 1),
    (0x0134, 0x013E, 1), (0x0141, 0x0148, 1), (0x014A, 0x017E, 1), (0x0180, 0x01C3, 1),
    (0x01CD, 0x01F0, 1), (0x01F4, 0x01F5, 1), (0x01FA, 0x0217, 1), (0x0250, 0x02A8, 1),
    (0x02BB, 0x02C1, 1), (0x0386, 0x0386, 1), (0x0388, 0x038A, 1), (0x038C, 0x038C, 1),
    (0x038E, 0x03A1, 1), (0x03A3, 0x03CE, 1), (0x03D0, 0x03D6, 1), (0x03DA, 0x03E0, 2),
    (0x03E2, 0x03F3, 1), (0x0401, 0x040C, 1), (0x040E, 0x044F, 1), (0x0451, 0x045C, 1),
    (0x045E, 0x0481, 1), (0x0490, 0x04C4, 1), (0x04C7, 0x04C8, 1), (0x04CB, 0x04CC, 1),
    (0x04D0, 0x04EB, 1), (0x04EE, 0x04F5, 1), (0x04F8, 0x04F9, 1), (0x0531, 0x0556, 1),
    (0x0559, 0x0559, 1), (0x0561, 0x0586, 1), (0x05D0, 0x05EA, 1), (0x05F0, 0x05F2, 1),
    (0x0621, 0x063A, 1), (0x0641, 0x064A, 1), (0x0671, 0x06B7, 1), (0x06BA, 0x06BE, 1),
    (0x06C0, 0x06CE, 1), (0x06D0, 0x06D3, 1), (0x06D5, 0x06D5, 1), (0x06E5, 0x06E6, 1),
    (0x0905, 0x0939, 1), (0x093D, 0x093D, 1), (0x0958, 0x0961, 1), (0x0985, 0x098C, 1),
    (0x098F, 0x0990, 1), (0x0993, 0x09A8, 1), (0x09AA, 0x09B0, 1), (0x09B2, 0x09B2, 1),
    (0x09B6, 0x09B9, 1), (0x09DC, 0x09DD, 1), (0x09DF, 0x09E1, 1), (0x09F0, 0x09F1, 1),
    (0x0A05, 0x0A0A, 1), (0x0A0F, 0x0A10, 1), (0x0A13, 0x0A28, 1), (0x0A2A, 0x0A30, 1),
    (0x0A32, 0x0A33, 1), (0x0A35, 0x0A36, 1), (0x0A38, 0x0A39, 1), (0x0A59, 0x0A5C, 1),
    (0x0A5E, 0x0A5E, 1), (0x0A72, 0x0A74, 1), (0x0A85, 0x0A8B, 1), (0x0A8D, 0x0A8D, 1),
    (0x0A8F, 0x0A91, 1), (0x0A93, 0x0AA8, 1), (0x0AAA, 0x0AB0, 1), (0x0AB2, 0x0AB3, 1),
    (0x0AB5, 0x0AB9, 1), (0x0ABD, 0x0AE0, 35), (0x0B05, 0x0B0C, 1), (0x0B0F, 0x0B10, 1),
    (0x0B13, 0x0B28, 1), (0x0B2A, 0x0B30, 1), (0x0B32, 0x0B33, 1), (0x0B36, 0x0B39, 1),
    (0x0B3D, 0x0B3D, 1), (0x0B5C, 0x0B5D, 1), (0x0B5F, 0x0B61, 1), (0x0B85, 0x0B8A, 1),
    (0x0B8E, 0x0B90, 1), (0x0B92, 0x0B95, 1), (0x0B99, 0x0B9A, 1), (0x0B9C, 0x0B9C, 1),
    (0x0B9E, 0x0B9F, 1), (0x0BA3, 0x0BA4, 1), (0x0BA8, 0x0BAA, 1), (0x0BAE, 0x0BB5, 1),
    (0x0BB7, 0x0BB9, 1), (0x0C05, 0x0C0C, 1), (0x0C0E, 0x0C10, 1), (0x0C12, 0x0C28, 1),
    (0x0C2A, 0x0C33, 1), (0x0C35, 0x0C39, 1), (0x0C60, 0x0C61, 1), (0x0C85, 0x0C8C, 1),
    (0x0C8E, 0x0C90, 1), (0x0C92, 0x0CA8, 1), (0x0CAA, 0x0CB3, 1), (0x0CB5, 0x0CB9, 1),
    (0x0CDE, 0x0CDE, 1), (0x0CE0, 0x0CE1, 1), (0x0D05, 0x0D0C, 1), (0x0D0E, 0x0D10, 1),
    (0x0D12, 0x0D28, 1), (0x0D2A, 0x0D39, 1), (0x0D60, 0x0D61, 1), (0x0E01, 0x0E2E, 1),
    (0x0E30, 0x0E30, 1), (0x0E32, 0x0E33, 1), (0x0E40, 0x0E45, 1), (0x0E81, 0x0E82, 1),
    (0x0E84, 0x0E84, 1), (0x0E87, 0x0E88, 1), (0x0E8A, 0x0E8D, 3), (0x0E94, 0x0E97, 1),
    (0x0E99, 0x0E9F, 1), (0x0EA1, 0x0EA3, 1), (0x0EA5, 0x0EA7, 2), (0x0EAA, 0x0EAB, 1),
    (0x0EAD, 0x0EAE, 1), (0x0EB0, 0x0EB0, 1), (0x0EB2, 0x0EB3, 1), (0x0EBD, 0x0EBD, 1),
    (0x0EC0, 0x0EC4, 1), (0x0F40, 0x0F47, 1), (0x0F49, 0x0F69, 1), (0x10A0, 0x10C5, 1),
    (0x10D0, 0x10F6, 1), (0x1100, 0x1100, 1), (0x1102, 0x1103, 1), (0x1105, 0x1107, 1),
    (0x1109, 0x1109, 1), (0x110B, 0x110C, 1), (0x110E, 0x1112, 1), (0x113C, 0x1140, 2),
    (0x114C, 0x1150, 2), (0x1154, 0x1155, 1), (0x1159, 0x1159, 1), (0x115F, 0x1161, 1),
    (0x1163, 0x1169, 2), (0x116D, 0x116E, 1), (0x1172, 0x1173, 1), (0x1175, 0x119E, 41),
    (0x11A8, 0x11AB, 3), (0x11AE, 0x11AF, 1), (0x11B7, 0x11B8, 1), (0x11BA, 0x11BA, 1),
    (0x11BC, 0x11C2, 1), (0x11EB, 0x11F0, 5), (0x11F9, 0x11F9, 1), (0x1E00, 0x1E9B, 1),
    (0x1EA0, 0x1EF9, 1), (0x1F00, 0x1F15, 1), (0x1F18, 0x1F1D, 1), (0x1F20, 0x1F45, 1),
    (0x1F48, 0x1F4D, 1), (0x1F50, 0x1F57, 1), (0x1F59, 0x1F5B, 2), (0x1F5D, 0x1F5D, 1),
    (0x1F5F, 0x1F7D, 1), (0x1F80, 0x1FB4, 1), (0x1FB6, 0x1FBC, 1), (0x1FBE, 0x1FBE, 1),
    (0x1FC2, 0x1FC4, 1), (0x1FC6, 0x1FCC, 1), (0x1FD0, 0x1FD3, 1), (0x1FD6, 0x1FDB, 1),
    (0x1FE0, 0x1FEC, 1), (0x1FF2, 0x1FF4, 1), (0x1FF6, 0x1FFC, 1), (0x2126, 0x2126, 1),
    (0x212A, 0x212B, 1), (0x212E, 0x212E, 1), (0x2180, 0x2182, 1), (0x3007, 0x3007, 1),
    (0x3021, 0x3029, 1), (0x3041, 0x3094, 1), (0x30A1, 0x30FA, 1), (0x3105, 0x312C, 1),
    (0x4E00, 0x9FA5, 1), (0xAC00, 0xD7A3, 1),
];

/// Go's `second` table: the rest of XML 1.0 (first edition) NameChar.
#[rustfmt::skip]
const SECOND: &[(u32, u32, u32)] = &[
    (0x002D, 0x002E, 1), (0x0030, 0x0039, 1), (0x00B7, 0x00B7, 1), (0x02D0, 0x02D1, 1),
    (0x0300, 0x0345, 1), (0x0360, 0x0361, 1), (0x0387, 0x0387, 1), (0x0483, 0x0486, 1),
    (0x0591, 0x05A1, 1), (0x05A3, 0x05B9, 1), (0x05BB, 0x05BD, 1), (0x05BF, 0x05BF, 1),
    (0x05C1, 0x05C2, 1), (0x05C4, 0x0640, 124), (0x064B, 0x0652, 1), (0x0660, 0x0669, 1),
    (0x0670, 0x0670, 1), (0x06D6, 0x06DC, 1), (0x06DD, 0x06DF, 1), (0x06E0, 0x06E4, 1),
    (0x06E7, 0x06E8, 1), (0x06EA, 0x06ED, 1), (0x06F0, 0x06F9, 1), (0x0901, 0x0903, 1),
    (0x093C, 0x093C, 1), (0x093E, 0x094C, 1), (0x094D, 0x094D, 1), (0x0951, 0x0954, 1),
    (0x0962, 0x0963, 1), (0x0966, 0x096F, 1), (0x0981, 0x0983, 1), (0x09BC, 0x09BC, 1),
    (0x09BE, 0x09BF, 1), (0x09C0, 0x09C4, 1), (0x09C7, 0x09C8, 1), (0x09CB, 0x09CD, 1),
    (0x09D7, 0x09D7, 1), (0x09E2, 0x09E3, 1), (0x09E6, 0x09EF, 1), (0x0A02, 0x0A3C, 58),
    (0x0A3E, 0x0A3F, 1), (0x0A40, 0x0A42, 1), (0x0A47, 0x0A48, 1), (0x0A4B, 0x0A4D, 1),
    (0x0A66, 0x0A6F, 1), (0x0A70, 0x0A71, 1), (0x0A81, 0x0A83, 1), (0x0ABC, 0x0ABC, 1),
    (0x0ABE, 0x0AC5, 1), (0x0AC7, 0x0AC9, 1), (0x0ACB, 0x0ACD, 1), (0x0AE6, 0x0AEF, 1),
    (0x0B01, 0x0B03, 1), (0x0B3C, 0x0B3C, 1), (0x0B3E, 0x0B43, 1), (0x0B47, 0x0B48, 1),
    (0x0B4B, 0x0B4D, 1), (0x0B56, 0x0B57, 1), (0x0B66, 0x0B6F, 1), (0x0B82, 0x0B83, 1),
    (0x0BBE, 0x0BC2, 1), (0x0BC6, 0x0BC8, 1), (0x0BCA, 0x0BCD, 1), (0x0BD7, 0x0BD7, 1),
    (0x0BE7, 0x0BEF, 1), (0x0C01, 0x0C03, 1), (0x0C3E, 0x0C44, 1), (0x0C46, 0x0C48, 1),
    (0x0C4A, 0x0C4D, 1), (0x0C55, 0x0C56, 1), (0x0C66, 0x0C6F, 1), (0x0C82, 0x0C83, 1),
    (0x0CBE, 0x0CC4, 1), (0x0CC6, 0x0CC8, 1), (0x0CCA, 0x0CCD, 1), (0x0CD5, 0x0CD6, 1),
    (0x0CE6, 0x0CEF, 1), (0x0D02, 0x0D03, 1), (0x0D3E, 0x0D43, 1), (0x0D46, 0x0D48, 1),
    (0x0D4A, 0x0D4D, 1), (0x0D57, 0x0D57, 1), (0x0D66, 0x0D6F, 1), (0x0E31, 0x0E31, 1),
    (0x0E34, 0x0E3A, 1), (0x0E46, 0x0E46, 1), (0x0E47, 0x0E4E, 1), (0x0E50, 0x0E59, 1),
    (0x0EB1, 0x0EB1, 1), (0x0EB4, 0x0EB9, 1), (0x0EBB, 0x0EBC, 1), (0x0EC6, 0x0EC6, 1),
    (0x0EC8, 0x0ECD, 1), (0x0ED0, 0x0ED9, 1), (0x0F18, 0x0F19, 1), (0x0F20, 0x0F29, 1),
    (0x0F35, 0x0F39, 2), (0x0F3E, 0x0F3F, 1), (0x0F71, 0x0F84, 1), (0x0F86, 0x0F8B, 1),
    (0x0F90, 0x0F95, 1), (0x0F97, 0x0F97, 1), (0x0F99, 0x0FAD, 1), (0x0FB1, 0x0FB7, 1),
    (0x0FB9, 0x0FB9, 1), (0x20D0, 0x20DC, 1), (0x20E1, 0x3005, 3876), (0x302A, 0x302F, 1),
    (0x3031, 0x3035, 1), (0x3099, 0x309A, 1), (0x309D, 0x309E, 1), (0x30FC, 0x30FE, 1),
];

#[cfg(test)]
#[path = "xml_tests.rs"]
mod tests;
