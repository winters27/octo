//! x/net/html v0.63.0's `Tokenizer` over a byte slice (`token.go`), with the escaping and
//! character reference decoding its tokens use (`escape.go`).

use std::collections::HashSet;

use super::entity_table::{ENTITIES, LONGEST_NAME};

/// Go's `html.TokenType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TokenType {
    Error,
    Text,
    StartTag,
    EndTag,
    SelfClosingTag,
    Comment,
    Doctype,
}

/// Go's `html.Attribute` (its namespace is always empty here).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attribute {
    pub(super) key: Vec<u8>,
    pub(super) val: Vec<u8>,
}

/// Go's `html.Token`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Token {
    pub(super) kind: TokenType,
    pub(super) data: Vec<u8>,
    pub(super) attr: Vec<Attribute>,
}

impl Token {
    /// Go's `Token.String` for text and tag tokens. Comment, doctype and error tokens write
    /// nothing: bluemonday drops them without calling `String`.
    pub(super) fn write_go_string(&self, out: &mut Vec<u8>) {
        match self.kind {
            TokenType::Text => escape(out, &self.data),
            TokenType::StartTag => {
                out.push(b'<');
                self.write_tag_string(out);
                out.push(b'>');
            }
            TokenType::EndTag => {
                out.extend_from_slice(b"</");
                self.write_tag_string(out);
                out.push(b'>');
            }
            TokenType::SelfClosingTag => {
                out.push(b'<');
                self.write_tag_string(out);
                out.extend_from_slice(b"/>");
            }
            TokenType::Error | TokenType::Comment | TokenType::Doctype => {}
        }
    }

    /// Go's `Token.tagString`.
    fn write_tag_string(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.data);
        for attr in &self.attr {
            out.push(b' ');
            out.extend_from_slice(&attr.key);
            out.extend_from_slice(b"=\"");
            escape(out, &attr.val);
            out.push(b'"');
        }
    }
}

/// Go's `escape`: `&`, `'`, `<`, `>`, `"` and CR become references.
fn escape(out: &mut Vec<u8>, s: &[u8]) {
    for &b in s {
        match b {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'\'' => out.extend_from_slice(b"&#39;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'"' => out.extend_from_slice(b"&#34;"),
            b'\r' => out.extend_from_slice(b"&#13;"),
            _ => out.push(b),
        }
    }
}

/// A byte range of the input, start inclusive, end exclusive (Go's `span`).
#[derive(Clone, Copy, Default)]
struct Span {
    start: usize,
    end: usize,
}

/// The states of Go's `readScript`.
#[derive(Clone, Copy)]
enum ScriptState {
    Data,
    LessThanSign,
    EndTagOpen,
    EscapeStart,
    EscapeStartDash,
    Escaped,
    EscapedDash,
    EscapedDashDash,
    EscapedLessThanSign,
    EscapedEndTagOpen,
    DoubleEscapeStart,
    DoubleEscaped,
    DoubleEscapedDash,
    DoubleEscapedDashDash,
    DoubleEscapedLessThanSign,
    DoubleEscapeEnd,
}

/// Go's `html.Tokenizer` made by `NewTokenizer`, reading a whole byte slice: no CDATA, no
/// buffer limit, and the end of input as its only error.
pub(super) struct Tokenizer<'a> {
    buf: &'a [u8],
    tt: TokenType,
    /// Go's `err` (always `io.EOF` when set).
    eof: bool,
    raw: Span,
    data: Span,
    pending_attr: [Span; 2],
    attr: Vec<[Span; 2]>,
    attr_names: HashSet<Vec<u8>>,
    raw_tag: Option<&'static str>,
    text_is_raw: bool,
    convert_nul: bool,
}

impl<'a> Tokenizer<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Tokenizer {
            buf,
            tt: TokenType::Error,
            eof: false,
            raw: Span::default(),
            data: Span::default(),
            pending_attr: [Span::default(); 2],
            attr: Vec::new(),
            attr_names: HashSet::new(),
            raw_tag: None,
            text_is_raw: false,
            convert_nul: false,
        }
    }

    fn slice(&self, span: Span) -> &'a [u8] {
        self.buf.get(span.start..span.end).unwrap_or_default()
    }

    /// Go's `readByte`: 0 and the error set at the end of input.
    fn read_byte(&mut self) -> u8 {
        match self.buf.get(self.raw.end) {
            Some(&b) => {
                self.raw.end += 1;
                b
            }
            None => {
                self.eof = true;
                0
            }
        }
    }

    /// `readByte` followed by Go's `if z.err != nil` check.
    fn next_byte(&mut self) -> Option<u8> {
        let b = self.read_byte();
        (!self.eof).then_some(b)
    }

    /// Go's `skipWhiteSpace`.
    fn skip_white_space(&mut self) {
        if self.eof {
            return;
        }
        while let Some(c) = self.next_byte() {
            if !is_html_space(c) {
                self.raw.end -= 1;
                return;
            }
        }
    }

    /// Go's `readRawOrRCDATA`.
    fn read_raw_or_rcdata(&mut self) {
        if self.raw_tag == Some("script") {
            self.read_script();
            self.text_is_raw = true;
            self.raw_tag = None;
            return;
        }
        while let Some(c) = self.next_byte() {
            if c != b'<' {
                continue;
            }
            let Some(c) = self.next_byte() else {
                break;
            };
            if c != b'/' {
                self.raw.end -= 1;
                continue;
            }
            if self.read_raw_end_tag() || self.eof {
                break;
            }
        }
        self.data.end = self.raw.end;
        // A textarea's or title's RCDATA can hold character references.
        self.text_is_raw = !matches!(self.raw_tag, Some("textarea" | "title"));
        self.raw_tag = None;
    }

    /// Go's `readRawEndTag`: after `</`, reads the raw tag's name and a byte that may end it,
    /// then backs up to the `<` and answers true; otherwise backs up one byte and answers false.
    fn read_raw_end_tag(&mut self) -> bool {
        let tag = self.raw_tag.unwrap_or_default().as_bytes();
        for &expected in tag {
            let Some(c) = self.next_byte() else {
                return false;
            };
            if c != expected && c != expected.to_ascii_uppercase() {
                self.raw.end -= 1;
                return false;
            }
        }
        let Some(c) = self.next_byte() else {
            return false;
        };
        if is_tag_end(c) {
            // 3 is 2 for the leading "</" plus 1 for the byte after the name.
            self.raw.end -= 3 + tag.len();
            return true;
        }
        self.raw.end -= 1;
        false
    }

    /// Go's `readScript`: reads to the next `</script>`, following the rules for escaped and
    /// double escaped script text.
    fn read_script(&mut self) {
        let mut state = ScriptState::Data;
        while let Some(next) = self.script_step(state) {
            state = next;
        }
        self.data.end = self.raw.end;
    }

    /// One state of Go's `readScript`; `None` where Go returns.
    fn script_step(&mut self, state: ScriptState) -> Option<ScriptState> {
        use ScriptState as S;
        Some(match state {
            S::Data => match self.next_byte()? {
                b'<' => S::LessThanSign,
                _ => S::Data,
            },
            S::LessThanSign => match self.next_byte()? {
                b'/' => S::EndTagOpen,
                b'!' => S::EscapeStart,
                _ => {
                    self.raw.end -= 1;
                    S::Data
                }
            },
            S::EndTagOpen => {
                if self.read_raw_end_tag() || self.eof {
                    return None;
                }
                S::Data
            }
            S::EscapeStart => match self.next_byte()? {
                b'-' => S::EscapeStartDash,
                _ => {
                    self.raw.end -= 1;
                    S::Data
                }
            },
            S::EscapeStartDash => match self.next_byte()? {
                b'-' => S::EscapedDashDash,
                _ => {
                    self.raw.end -= 1;
                    S::Data
                }
            },
            S::Escaped => match self.next_byte()? {
                b'-' => S::EscapedDash,
                b'<' => S::EscapedLessThanSign,
                _ => S::Escaped,
            },
            S::EscapedDash => match self.next_byte()? {
                b'-' => S::EscapedDashDash,
                b'<' => S::EscapedLessThanSign,
                _ => S::Escaped,
            },
            S::EscapedDashDash => match self.next_byte()? {
                b'-' => S::EscapedDashDash,
                b'<' => S::EscapedLessThanSign,
                b'>' => S::Data,
                _ => S::Escaped,
            },
            S::EscapedLessThanSign => {
                let c = self.next_byte()?;
                if c == b'/' {
                    S::EscapedEndTagOpen
                } else if c.is_ascii_alphabetic() {
                    S::DoubleEscapeStart
                } else {
                    self.raw.end -= 1;
                    S::Data
                }
            }
            S::EscapedEndTagOpen => {
                if self.read_raw_end_tag() || self.eof {
                    return None;
                }
                S::Escaped
            }
            S::DoubleEscapeStart => {
                self.raw.end -= 1;
                for (&lower, &upper) in b"script".iter().zip(b"SCRIPT") {
                    let c = self.next_byte()?;
                    if c != lower && c != upper {
                        self.raw.end -= 1;
                        return Some(S::Escaped);
                    }
                }
                if is_tag_end(self.next_byte()?) {
                    S::DoubleEscaped
                } else {
                    self.raw.end -= 1;
                    S::Escaped
                }
            }
            S::DoubleEscaped => match self.next_byte()? {
                b'-' => S::DoubleEscapedDash,
                b'<' => S::DoubleEscapedLessThanSign,
                _ => S::DoubleEscaped,
            },
            S::DoubleEscapedDash => match self.next_byte()? {
                b'-' => S::DoubleEscapedDashDash,
                b'<' => S::DoubleEscapedLessThanSign,
                _ => S::DoubleEscaped,
            },
            S::DoubleEscapedDashDash => match self.next_byte()? {
                b'-' => S::DoubleEscapedDashDash,
                b'<' => S::DoubleEscapedLessThanSign,
                b'>' => S::Data,
                _ => S::DoubleEscaped,
            },
            S::DoubleEscapedLessThanSign => match self.next_byte()? {
                b'/' => S::DoubleEscapeEnd,
                _ => {
                    self.raw.end -= 1;
                    S::DoubleEscaped
                }
            },
            S::DoubleEscapeEnd => {
                if self.read_raw_end_tag() {
                    self.raw.end += b"</script>".len();
                    S::Escaped
                } else if self.eof {
                    return None;
                } else {
                    S::DoubleEscaped
                }
            }
        })
    }

    /// Go's `readComment`: the opening `<!--` has been read.
    fn read_comment(&mut self) {
        self.data.start = self.raw.end;
        let mut dash_count = 0_usize;
        let mut beginning = true;
        loop {
            let Some(c) = self.next_byte() else {
                self.data.end = self.abrupt_comment_data_end();
                break;
            };
            match c {
                b'-' => {
                    dash_count += 1;
                    continue;
                }
                b'>' if dash_count >= 2 || beginning => {
                    self.data.end = self.raw.end - b"-->".len();
                    break;
                }
                b'!' if dash_count >= 2 => match self.next_byte() {
                    None => {
                        self.data.end = self.abrupt_comment_data_end();
                        break;
                    }
                    Some(b'>') => {
                        self.data.end = self.raw.end - b"--!>".len();
                        break;
                    }
                    Some(b'-') => {
                        dash_count = 1;
                        beginning = false;
                        continue;
                    }
                    Some(_) => {}
                },
                _ => {}
            }
            dash_count = 0;
            beginning = false;
        }
        // A comment with no data, like `<!-->`.
        if self.data.end < self.data.start {
            self.data.end = self.data.start;
        }
    }

    /// Go's `calculateAbruptCommentDataEnd`.
    fn abrupt_comment_data_end(&self) -> usize {
        if let Some(rest) = self.slice(self.raw).get(b"<!--".len()..) {
            if rest.ends_with(b"--!") {
                return self.raw.end - 3;
            }
            if rest.ends_with(b"--") {
                return self.raw.end - 2;
            }
            if rest.ends_with(b"-") {
                return self.raw.end - 1;
            }
        }
        self.raw.end
    }

    /// Go's `readUntilCloseAngle`.
    fn read_until_close_angle(&mut self) {
        self.data.start = self.raw.end;
        loop {
            match self.next_byte() {
                None => {
                    self.data.end = self.raw.end;
                    return;
                }
                Some(b'>') => {
                    self.data.end = self.raw.end - 1;
                    return;
                }
                Some(_) => {}
            }
        }
    }

    /// Go's `readMarkupDeclaration`: the opening `<!` has been read. CDATA is never allowed
    /// (`NewTokenizer`'s default), so Go's `readCDATA` branch is not taken.
    fn read_markup_declaration(&mut self) -> TokenType {
        self.data.start = self.raw.end;
        let Some(first) = self.next_byte() else {
            self.data.end = self.raw.end;
            return TokenType::Comment;
        };
        let Some(second) = self.next_byte() else {
            self.data.end = self.raw.end;
            if first == b'>' {
                self.data.end -= 1;
            }
            return TokenType::Comment;
        };
        if first == b'-' && second == b'-' {
            self.read_comment();
            return TokenType::Comment;
        }
        self.raw.end -= 2;
        if self.read_doctype() {
            return TokenType::Doctype;
        }
        // A bogus comment.
        self.read_until_close_angle();
        TokenType::Comment
    }

    /// Go's `readDoctype`: the opening `<!` has been read.
    fn read_doctype(&mut self) -> bool {
        for &upper in b"DOCTYPE" {
            let Some(c) = self.next_byte() else {
                // Back up to read the fragment of "DOCTYPE" again, and clear the error so the
                // next read reports the end of input.
                self.raw.end = self.data.start;
                self.eof = false;
                return false;
            };
            if c != upper && c != upper.to_ascii_lowercase() {
                self.raw.end = self.data.start;
                return false;
            }
        }
        self.skip_white_space();
        if self.eof {
            self.data.start = self.raw.end;
            self.data.end = self.raw.end;
            return true;
        }
        self.read_until_close_angle();
        true
    }

    /// Go's `startTagIn`: the name in `ss` the tag name matches, ASCII case-insensitively.
    fn start_tag_in(&self, names: &[&'static str]) -> Option<&'static str> {
        let tag = self.slice(self.data);
        names
            .iter()
            .copied()
            .find(|name| tag.eq_ignore_ascii_case(name.as_bytes()))
    }

    /// Go's `readStartTag`: the opening `<` and a letter have been read.
    fn read_start_tag(&mut self) -> TokenType {
        self.read_tag(true);
        if self.eof {
            return TokenType::Error;
        }
        // Several tags make the tokenizer's next token raw text.
        let first = self.buf.get(self.data.start).map_or(0, u8::to_ascii_lowercase);
        let raw_tag = match first {
            b'i' => self.start_tag_in(&["iframe"]),
            b'n' => self.start_tag_in(&["noembed", "noframes", "noscript"]),
            b'p' => self.start_tag_in(&["plaintext"]),
            b's' => self.start_tag_in(&["script", "style"]),
            b't' => self.start_tag_in(&["textarea", "title"]),
            b'x' => self.start_tag_in(&["xmp"]),
            _ => None,
        };
        if raw_tag.is_some() {
            self.raw_tag = raw_tag;
        }
        // A self-closing tag ends in "/>", unless that slash is the last byte of the last
        // attribute's unquoted value (as in `<p a=/>`).
        let slash_at = self.raw.end - 2;
        let slash_ends_value = self
            .attr
            .last()
            .is_some_and(|last| last[1].end.checked_sub(1) == Some(slash_at));
        if self.buf.get(slash_at) == Some(&b'/') && !slash_ends_value {
            return TokenType::SelfClosingTag;
        }
        TokenType::StartTag
    }

    /// Go's `readTag`: reads the tag name and attributes, saving each attribute with a
    /// non-empty key not seen before (ASCII case-insensitively) when `save_attr` is set.
    fn read_tag(&mut self, save_attr: bool) {
        self.attr.clear();
        self.attr_names.clear();
        self.read_tag_name();
        self.skip_white_space();
        if self.eof {
            return;
        }
        loop {
            let c = self.read_byte();
            if self.eof || c == b'>' {
                break;
            }
            self.raw.end -= 1;
            self.read_tag_attr_key();
            self.read_tag_attr_val();
            let key_span = self.pending_attr[0];
            let key = self.slice(key_span).to_ascii_lowercase();
            if save_attr && key_span.start != key_span.end && !self.attr_names.contains(&key) {
                self.attr.push(self.pending_attr);
                self.attr_names.insert(key);
            }
            self.skip_white_space();
            if self.eof {
                break;
            }
        }
    }

    /// Go's `readTagName`: the name's first byte has been read.
    fn read_tag_name(&mut self) {
        self.data.start = self.raw.end - 1;
        loop {
            match self.next_byte() {
                None => {
                    self.data.end = self.raw.end;
                    return;
                }
                Some(c) if is_html_space(c) => {
                    self.data.end = self.raw.end - 1;
                    return;
                }
                Some(b'/' | b'>') => {
                    self.raw.end -= 1;
                    self.data.end = self.raw.end;
                    return;
                }
                Some(_) => {}
            }
        }
    }

    /// Go's `readTagAttrKey`. An `=` before the name begins is part of the name.
    fn read_tag_attr_key(&mut self) {
        self.pending_attr[0].start = self.raw.end;
        loop {
            match self.next_byte() {
                None => {
                    self.pending_attr[0].end = self.raw.end;
                    return;
                }
                Some(b'=') if self.pending_attr[0].start + 1 == self.raw.end => {}
                Some(c) if c == b'=' || is_tag_end(c) => {
                    self.raw.end -= 1;
                    self.pending_attr[0].end = self.raw.end;
                    return;
                }
                Some(_) => {}
            }
        }
    }

    /// Go's `readTagAttrVal`.
    fn read_tag_attr_val(&mut self) {
        self.pending_attr[1] = Span {
            start: self.raw.end,
            end: self.raw.end,
        };
        self.skip_white_space();
        let Some(c) = self.next_byte() else {
            return;
        };
        if c == b'/' {
            // A slash after the name starts a self-closing tag.
            return;
        }
        if c != b'=' {
            self.raw.end -= 1;
            return;
        }
        self.skip_white_space();
        let Some(quote) = self.next_byte() else {
            return;
        };
        match quote {
            b'>' => self.raw.end -= 1,
            b'\'' | b'"' => {
                self.pending_attr[1].start = self.raw.end;
                loop {
                    match self.next_byte() {
                        None => {
                            self.pending_attr[1].end = self.raw.end;
                            return;
                        }
                        Some(c) if c == quote => {
                            self.pending_attr[1].end = self.raw.end - 1;
                            return;
                        }
                        Some(_) => {}
                    }
                }
            }
            _ => {
                self.pending_attr[1].start = self.raw.end - 1;
                loop {
                    match self.next_byte() {
                        None => {
                            self.pending_attr[1].end = self.raw.end;
                            return;
                        }
                        Some(c) if is_html_space(c) => {
                            self.pending_attr[1].end = self.raw.end - 1;
                            return;
                        }
                        Some(b'>') => {
                            self.raw.end -= 1;
                            self.pending_attr[1].end = self.raw.end;
                            return;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    }

    /// Go's `Tokenizer.Next`.
    pub(super) fn next_token(&mut self) -> TokenType {
        self.raw.start = self.raw.end;
        self.data = Span {
            start: self.raw.end,
            end: self.raw.end,
        };
        if self.eof {
            self.tt = TokenType::Error;
            return self.tt;
        }
        if let Some(raw_tag) = self.raw_tag {
            if raw_tag == "plaintext" {
                // Everything up to the end of input.
                while self.next_byte().is_some() {}
                self.data.end = self.raw.end;
                self.text_is_raw = true;
            } else {
                self.read_raw_or_rcdata();
            }
            if self.data.end > self.data.start {
                self.tt = TokenType::Text;
                self.convert_nul = true;
                return self.tt;
            }
        }
        self.text_is_raw = false;
        self.convert_nul = false;

        while let Some(c) = self.next_byte() {
            if c != b'<' {
                continue;
            }
            // Whether this `<` starts a tag, comment or doctype; if not, it is text.
            let Some(c) = self.next_byte() else {
                break;
            };
            let kind = if c.is_ascii_alphabetic() {
                TokenType::StartTag
            } else if c == b'/' {
                TokenType::EndTag
            } else if c == b'!' || c == b'?' {
                TokenType::Comment
            } else {
                self.raw.end -= 1;
                continue;
            };
            // Text read before the tag is returned first; the tag comes on the next call.
            let text_end = self.raw.end - b"<a".len();
            if self.raw.start < text_end {
                self.raw.end = text_end;
                self.data.end = text_end;
                self.tt = TokenType::Text;
                return self.tt;
            }
            self.tt = match kind {
                TokenType::StartTag => self.read_start_tag(),
                TokenType::EndTag => {
                    let Some(c) = self.next_byte() else {
                        break;
                    };
                    if c == b'>' {
                        // "</>" makes no token; Go returns an empty comment.
                        TokenType::Comment
                    } else if c.is_ascii_alphabetic() {
                        self.read_tag(false);
                        if self.eof {
                            TokenType::Error
                        } else {
                            TokenType::EndTag
                        }
                    } else {
                        self.raw.end -= 1;
                        self.read_until_close_angle();
                        TokenType::Comment
                    }
                }
                _ if c == b'!' => self.read_markup_declaration(),
                _ => {
                    self.raw.end -= 1;
                    self.read_until_close_angle();
                    TokenType::Comment
                }
            };
            return self.tt;
        }
        self.tt = if self.raw.start < self.raw.end {
            self.data.end = self.raw.end;
            TokenType::Text
        } else {
            TokenType::Error
        };
        self.tt
    }

    /// Go's `Tokenizer.Text` for the current text, comment or doctype token.
    fn text(&self) -> Vec<u8> {
        let mut s = convert_newlines(self.slice(self.data));
        if (self.convert_nul || self.tt == TokenType::Comment) && s.contains(&0) {
            s = replace_nul(&s);
        }
        if !self.text_is_raw {
            s = unescape(&s, false);
        }
        s
    }

    /// Go's `Tokenizer.Token`: tag names and attribute keys ASCII-lowercased, attribute values
    /// unescaped, NUL bytes in names, keys and values replaced by U+FFFD.
    pub(super) fn token(&self) -> Token {
        let mut token = Token {
            kind: self.tt,
            data: Vec::new(),
            attr: Vec::new(),
        };
        match self.tt {
            TokenType::Text | TokenType::Comment | TokenType::Doctype => token.data = self.text(),
            TokenType::StartTag | TokenType::SelfClosingTag | TokenType::EndTag => {
                if self.data.start < self.data.end {
                    token.data = replace_nul(self.slice(self.data));
                    token.data.make_ascii_lowercase();
                    if self.tt != TokenType::EndTag {
                        for &[key, val] in &self.attr {
                            let mut key = replace_nul(self.slice(key));
                            key.make_ascii_lowercase();
                            let val = unescape(&convert_newlines(&replace_nul(self.slice(val))), true);
                            token.attr.push(Attribute { key, val });
                        }
                    }
                }
            }
            TokenType::Error => {}
        }
        token
    }
}

fn is_html_space(c: u8) -> bool {
    matches!(c, b' ' | b'\n' | b'\r' | b'\t' | 0x0C)
}

/// A byte that may follow a tag name: white space, `/` or `>`.
fn is_tag_end(c: u8) -> bool {
    is_html_space(c) || c == b'/' || c == b'>'
}

/// Go's `convertNewlines`: CR LF and lone CR become LF.
fn convert_newlines(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while let Some(&b) = s.get(i) {
        i += 1;
        if b == b'\r' {
            if s.get(i) == Some(&b'\n') {
                i += 1;
            }
            out.push(b'\n');
        } else {
            out.push(b);
        }
    }
    out
}

/// Each NUL byte becomes U+FFFD, as Go's `bytes.Replace(s, nul, replacement, -1)` does.
fn replace_nul(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for &b in s {
        if b == 0 {
            out.extend_from_slice("\u{FFFD}".as_bytes());
        } else {
            out.push(b);
        }
    }
    out
}

/// What a character reference stands for.
enum Reference {
    Char(char),
    Named(&'static str),
}

/// x/net/html's `unescape`: character references in `b` replaced. `attribute` is set for
/// attribute values.
pub(super) fn unescape(b: &[u8], attribute: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut src = 0;
    while let Some(&c) = b.get(src) {
        if c != b'&' {
            out.push(c);
            src += 1;
            continue;
        }
        match unescape_entity(&b[src..], attribute) {
            Some((Reference::Char(c), len)) => {
                push_char(&mut out, c);
                src += len;
            }
            Some((Reference::Named(value), len)) => {
                out.extend_from_slice(value.as_bytes());
                src += len;
            }
            None => {
                out.push(b'&');
                src += 1;
            }
        }
    }
    out
}

/// x/net/html's `unescapeEntity`: the reference that starts `s` (whose first byte is `&`) and
/// the bytes it spans, or `None` where Go answers `('&', 0, 1)`.
fn unescape_entity(s: &[u8], attribute: bool) -> Option<(Reference, usize)> {
    if s.len() <= 1 {
        return None;
    }
    if s[1] == b'#' {
        if s.len() <= 2 {
            return None;
        }
        let mut i = 2;
        let hex = matches!(s[i], b'x' | b'X');
        if hex {
            i += 1;
        }
        let digits_start = i;
        let radix = if hex { 16 } else { 10 };
        // Go stops growing the value once it passes U+10FFFF, so it stays well inside `i32`.
        let mut x: i32 = 0;
        while let Some(d) = s.get(i).and_then(|&c| digit_value(c, hex)) {
            if x <= 0x10FFFF {
                x = radix * x + d;
            }
            i += 1;
        }
        if i == digits_start {
            return None;
        }
        if s.get(i) == Some(&b';') {
            i += 1;
        }
        return Some((Reference::Char(numeric_char(x)), i));
    }
    // The longest run of letters and digits, with a trailing `;` when there is one.
    let mut i = 1;
    while let Some(&c) = s.get(i) {
        i += 1;
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if c != b';' {
            i -= 1;
        }
        break;
    }
    let name = &s[1..i];
    if name.is_empty() || (attribute && name.last() != Some(&b';') && s.get(i) == Some(&b'=')) {
        return None;
    }
    if let Some(value) = lookup_entity(name) {
        return Some((Reference::Named(value), i));
    }
    if !attribute {
        let max_len = (name.len() - 1).min(LONGEST_NAME);
        for j in (2..=max_len).rev() {
            if let Some(value) = lookup_single_char_entity(&name[..j]) {
                return Some((Reference::Named(value), j + 1));
            }
        }
    }
    None
}

/// The value of a digit in a numeric character reference: `0-9`, and `a-f` or `A-F` when `hex`.
pub(super) fn digit_value(c: u8, hex: bool) -> Option<i32> {
    let d = match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' if hex => c - b'a' + 10,
        b'A'..=b'F' if hex => c - b'A' + 10,
        _ => return None,
    };
    Some(i32::from(d))
}

/// x/net/html's and Go's `replacementTable`: the characters Windows-1252 puts at 0x80 to 0x9F.
const REPLACEMENT_TABLE: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// The character a numeric reference's value stands for: Windows-1252 for 0x80 to 0x9F, and
/// U+FFFD for zero, surrogates and values outside Unicode (Go's `EncodeRune` also writes U+FFFD
/// for the negative values Go's std `html` can wrap to).
pub(super) fn numeric_char(x: i32) -> char {
    if (0x80..=0x9F).contains(&x) {
        return REPLACEMENT_TABLE[(x - 0x80) as usize];
    }
    if x == 0 || (0xD800..=0xDFFF).contains(&x) || x > 0x10FFFF {
        return '\u{FFFD}';
    }
    u32::try_from(x)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or('\u{FFFD}')
}

/// Go's `utf8.AppendRune`.
pub(super) fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// Go's `entity[name]`, then `entity2[name]`: the text a named reference stands for, with
/// `name` holding its trailing `;` where it has one.
pub(super) fn lookup_entity(name: &[u8]) -> Option<&'static str> {
    ENTITIES
        .binary_search_by(|(entry, _)| entry.as_bytes().cmp(name))
        .ok()
        .and_then(|at| ENTITIES.get(at))
        .map(|&(_, value)| value)
}

/// Go's `entity[name]` alone: references that stand for one character.
pub(super) fn lookup_single_char_entity(name: &[u8]) -> Option<&'static str> {
    lookup_entity(name).filter(|value| value.chars().count() == 1)
}
