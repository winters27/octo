//! Port of gopkg.in/yaml.v3 v3.0.1 `readerc.go` and `scannerc.go`.
//!
//! The reader keeps yaml.v3's 512-byte raw chunks and checks each whole chunk as it decodes it,
//! so a disallowed character fails the decode exactly when yaml.v3 meets it. The scanner keeps
//! yaml.v3's lookahead: at least three queued tokens, the simple key rules and the
//! 512-character comment peeks. Comment text is not kept: yaml.v3 only hangs it on nodes, which
//! the decode never reads, and it never changes which characters are read. Every reader or
//! scanner error ends the decode, as in yaml.v3, where even an error a comment peek swallows
//! fails the next `peek`.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};

/// Go's `input_raw_buffer_size`.
const RAW_BUFFER_SIZE: usize = 512;
/// Go's `input_buffer_size`; yaml.v3 panics on a write past it.
const BUFFER_SIZE: usize = RAW_BUFFER_SIZE * 3;
/// Go's `max_flow_level`.
const MAX_FLOW_LEVEL: i64 = 10000;
/// Go's `max_indents`.
const MAX_INDENTS: usize = 10000;

/// Go's `yaml_mark_t`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Mark {
    index: i64,
    pub(super) line: i64,
    column: i64,
}

/// Go's `yaml_token_type_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenType {
    StreamStart,
    StreamEnd,
    VersionDirective,
    TagDirective,
    DocumentStart,
    DocumentEnd,
    BlockSequenceStart,
    BlockMappingStart,
    BlockEnd,
    FlowSequenceStart,
    FlowSequenceEnd,
    FlowMappingStart,
    FlowMappingEnd,
    BlockEntry,
    FlowEntry,
    Key,
    Value,
    Alias,
    Anchor,
    Tag,
    Scalar,
}

/// Go's `yaml_scalar_style_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScalarStyle {
    Plain,
    SingleQuoted,
    DoubleQuoted,
    Literal,
    Folded,
}

/// Go's `yaml_token_t`, keeping the start mark only.
#[derive(Debug, Clone)]
pub(super) struct Token {
    pub(super) typ: TokenType,
    pub(super) mark: Mark,
    /// Scalar text, anchor or alias name, tag handle, or `%TAG` handle.
    pub(super) value: Vec<u8>,
    /// Tag suffix.
    pub(super) suffix: Vec<u8>,
    /// `%TAG` prefix.
    pub(super) prefix: Vec<u8>,
    pub(super) style: ScalarStyle,
    /// `%YAML` version numbers.
    pub(super) major: i8,
    pub(super) minor: i8,
}

impl Token {
    fn new(typ: TokenType, mark: Mark) -> Self {
        Token {
            typ,
            mark,
            value: Vec::new(),
            suffix: Vec::new(),
            prefix: Vec::new(),
            style: ScalarStyle::Plain,
            major: 0,
            minor: 0,
        }
    }
}

/// Go's `yaml_simple_key_t`.
#[derive(Debug, Clone, Copy, Default)]
struct SimpleKey {
    possible: bool,
    required: bool,
    token_number: usize,
    mark: Mark,
}

/// Go's `width`: the length of the UTF-8 sequence a leading byte starts, 0 for any other byte.
fn width(b: u8) -> usize {
    if b & 0x80 == 0x00 {
        1
    } else if b & 0xE0 == 0xC0 {
        2
    } else if b & 0xF0 == 0xE0 {
        3
    } else if b & 0xF8 == 0xF0 {
        4
    } else {
        0
    }
}

/// The reader and scanner fields of Go's `yaml_parser_t`.
pub(super) struct Scanner<'a> {
    input: &'a [u8],
    input_pos: usize,
    eof: bool,
    raw: Vec<u8>,
    raw_pos: usize,
    encoding_known: bool,
    buffer: Vec<u8>,
    buffer_pos: usize,
    unread: i64,
    newlines: i64,
    mark: Mark,
    /// Set where yaml.v3 would panic (an index out of range or an invalid character width);
    /// the fetch that set it fails.
    fault: Cell<bool>,
    stream_start_produced: bool,
    stream_end_produced: bool,
    flow_level: i64,
    tokens: VecDeque<Token>,
    /// Type of the last token taken; Go's `tokens[len(tokens)-1]` when the queue is empty.
    last_taken: Option<TokenType>,
    tokens_parsed: usize,
    token_available: bool,
    indent: i64,
    indents: Vec<i64>,
    simple_key_allowed: bool,
    simple_keys: Vec<SimpleKey>,
    simple_keys_by_tok: HashMap<usize, usize>,
}

impl<'a> Scanner<'a> {
    /// Go's `yaml_parser_initialize` and `yaml_parser_set_input_reader` over a `bytes.Reader`.
    pub(super) fn new(input: &'a [u8]) -> Self {
        Scanner {
            input,
            input_pos: 0,
            eof: false,
            raw: Vec::with_capacity(RAW_BUFFER_SIZE),
            raw_pos: 0,
            encoding_known: false,
            buffer: Vec::with_capacity(BUFFER_SIZE),
            buffer_pos: 0,
            unread: 0,
            newlines: 0,
            mark: Mark::default(),
            fault: Cell::new(false),
            stream_start_produced: false,
            stream_end_produced: false,
            flow_level: 0,
            tokens: VecDeque::new(),
            last_taken: None,
            tokens_parsed: 0,
            token_available: false,
            indent: 0,
            indents: Vec::new(),
            simple_key_allowed: false,
            simple_keys: Vec::new(),
            simple_keys_by_tok: HashMap::new(),
        }
    }

    /// Go's `peek_token`: the head token's type, fetching tokens as needed.
    pub(super) fn peek_type(&mut self) -> Result<TokenType, String> {
        if !self.token_available {
            self.fetch_more_tokens()?;
        }
        match self.tokens.front() {
            Some(token) => Ok(token.typ),
            None => Err("yaml: internal error: empty token queue".to_string()),
        }
    }

    /// The head token's mark, after `peek_type`.
    pub(super) fn head_mark(&self) -> Mark {
        self.tokens.front().map(|token| token.mark).unwrap_or_default()
    }

    /// Go's `skip_token`, handing over the token it drops.
    pub(super) fn take(&mut self) -> Result<Token, String> {
        let Some(token) = self.tokens.pop_front() else {
            return Err("yaml: internal error: empty token queue".to_string());
        };
        self.token_available = false;
        self.tokens_parsed += 1;
        self.stream_end_produced = token.typ == TokenType::StreamEnd;
        self.last_taken = Some(token.typ);
        Ok(token)
    }

    /// Go's `parser.stream_end_produced`.
    pub(super) fn stream_end_produced(&self) -> bool {
        self.stream_end_produced
    }

    fn error(&self, problem: &str) -> String {
        format!("yaml: line {}: {}", self.mark.line + 1, problem)
    }

    // Reader: Go's readerc.go.

    /// Go's `yaml_parser_update_raw_buffer` with `bytes.Reader.Read` as the read handler.
    fn update_raw_buffer(&mut self) {
        if self.raw_pos == 0 && self.raw.len() == RAW_BUFFER_SIZE {
            return;
        }
        if self.eof {
            return;
        }
        if self.raw_pos > 0 {
            let kept = self.raw.len().saturating_sub(self.raw_pos);
            self.raw.copy_within(self.raw_pos.., 0);
            self.raw.truncate(kept);
        }
        self.raw_pos = 0;
        if self.input_pos >= self.input.len() {
            self.eof = true;
            return;
        }
        let space = RAW_BUFFER_SIZE - self.raw.len();
        let n = space.min(self.input.len() - self.input_pos);
        self.raw
            .extend_from_slice(&self.input[self.input_pos..self.input_pos + n]);
        self.input_pos += n;
    }

    /// Go's `yaml_parser_determine_encoding`. The UTF-16 byte order marks start with 0xFF or
    /// 0xFE, which never occur in UTF-8, so only the UTF-8 mark is looked for.
    fn determine_encoding(&mut self) {
        while !self.eof && self.raw.len() - self.raw_pos < 3 {
            self.update_raw_buffer();
        }
        if self.raw[self.raw_pos..].starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.raw_pos += 3;
        }
        self.encoding_known = true;
    }

    /// Go's `yaml_parser_update_buffer` for UTF-8 input: decodes every whole character in the
    /// raw buffer, refilling it until `length` characters are unread or the input ends.
    fn update_buffer(&mut self, length: i64) -> Result<(), String> {
        if self.unread >= length {
            return Ok(());
        }
        if !self.encoding_known {
            self.determine_encoding();
        }
        let buffer_len = self.buffer.len();
        if self.buffer_pos > 0 && self.buffer_pos < buffer_len {
            self.buffer.copy_within(self.buffer_pos.., 0);
            self.buffer.truncate(buffer_len - self.buffer_pos);
            self.buffer_pos = 0;
        } else if self.buffer_pos == buffer_len {
            self.buffer.clear();
            self.buffer_pos = 0;
        }
        let mut first = true;
        while self.unread < length {
            if !first || self.raw_pos == self.raw.len() {
                self.update_raw_buffer();
            }
            first = false;
            while self.raw_pos != self.raw.len() {
                let raw_unread = self.raw.len() - self.raw_pos;
                let octet = self.raw[self.raw_pos];
                let w = width(octet);
                if w == 0 {
                    return Err("yaml: invalid leading UTF-8 octet".to_string());
                }
                if w > raw_unread {
                    if self.eof {
                        return Err("yaml: incomplete UTF-8 octet sequence".to_string());
                    }
                    break;
                }
                let mut value = u32::from(match w {
                    1 => octet & 0x7F,
                    2 => octet & 0x1F,
                    3 => octet & 0x0F,
                    _ => octet & 0x07,
                });
                for k in 1..w {
                    let next = self.raw[self.raw_pos + k];
                    if next & 0xC0 != 0x80 {
                        return Err("yaml: invalid trailing UTF-8 octet".to_string());
                    }
                    value = (value << 6) + u32::from(next & 0x3F);
                }
                let shortest = w == 1
                    || (w == 2 && value >= 0x80)
                    || (w == 3 && value >= 0x800)
                    || (w == 4 && value >= 0x10000);
                if !shortest {
                    return Err("yaml: invalid length of a UTF-8 sequence".to_string());
                }
                if (0xD800..=0xDFFF).contains(&value) || value > 0x10FFFF {
                    return Err("yaml: invalid Unicode character".to_string());
                }
                let allowed = value == 0x09
                    || value == 0x0A
                    || value == 0x0D
                    || (0x20..=0x7E).contains(&value)
                    || value == 0x85
                    || (0xA0..=0xD7FF).contains(&value)
                    || (0xE000..=0xFFFD).contains(&value)
                    || (0x10000..=0x10FFFF).contains(&value);
                if !allowed {
                    return Err("yaml: control characters are not allowed".to_string());
                }
                if self.buffer.len() + w > BUFFER_SIZE {
                    return Err("yaml: internal error: reader buffer overflow".to_string());
                }
                self.buffer
                    .extend_from_slice(&self.raw[self.raw_pos..self.raw_pos + w]);
                self.raw_pos += w;
                self.unread += 1;
            }
            if self.eof {
                self.push_buffer_zero()?;
                self.unread += 1;
                break;
            }
        }
        while (self.buffer.len() as i64) < length {
            self.push_buffer_zero()?;
        }
        Ok(())
    }

    fn push_buffer_zero(&mut self) -> Result<(), String> {
        if self.buffer.len() >= BUFFER_SIZE {
            return Err("yaml: internal error: reader buffer overflow".to_string());
        }
        self.buffer.push(0);
        Ok(())
    }

    /// Go's `cache`: at least `length` characters unread.
    fn cache(&mut self, length: i64) -> Result<(), String> {
        if self.unread >= length {
            Ok(())
        } else {
            self.update_buffer(length)
        }
    }

    // Character tests: Go's yamlprivateh.go, relative to the current position.

    fn byte_at(&self, index: usize) -> u8 {
        match self.buffer.get(index) {
            Some(&b) => b,
            None => {
                self.fault.set(true);
                0
            }
        }
    }

    fn at(&self, offset: usize) -> u8 {
        self.byte_at(self.buffer_pos + offset)
    }

    fn is_alpha(&self, offset: usize) -> bool {
        let b = self.at(offset);
        b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
    }

    fn is_digit(&self, offset: usize) -> bool {
        self.at(offset).is_ascii_digit()
    }

    fn as_digit(&self, offset: usize) -> i64 {
        i64::from(self.at(offset)) - i64::from(b'0')
    }

    fn is_hex(&self, offset: usize) -> bool {
        self.at(offset).is_ascii_hexdigit()
    }

    fn as_hex(&self, offset: usize) -> u32 {
        let b = self.at(offset);
        match b {
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            _ => u32::from(b.wrapping_sub(b'0')),
        }
    }

    fn is_z(&self, offset: usize) -> bool {
        self.at(offset) == 0
    }

    /// Go's `is_bom`, which looks at the first three bytes of the whole buffer rather than the
    /// current position.
    fn is_bom(&self) -> bool {
        self.byte_at(0) == 0xEF && self.byte_at(1) == 0xBB && self.byte_at(2) == 0xBF
    }

    fn is_space(&self, offset: usize) -> bool {
        self.at(offset) == b' '
    }

    fn is_tab(&self, offset: usize) -> bool {
        self.at(offset) == b'\t'
    }

    fn is_blank(&self, offset: usize) -> bool {
        let b = self.at(offset);
        b == b' ' || b == b'\t'
    }

    fn is_break(&self, offset: usize) -> bool {
        let b = self.at(offset);
        b == b'\r'
            || b == b'\n'
            || (b == 0xC2 && self.at(offset + 1) == 0x85)
            || (b == 0xE2
                && self.at(offset + 1) == 0x80
                && (self.at(offset + 2) == 0xA8 || self.at(offset + 2) == 0xA9))
    }

    fn is_crlf(&self, offset: usize) -> bool {
        self.at(offset) == b'\r' && self.at(offset + 1) == b'\n'
    }

    fn is_breakz(&self, offset: usize) -> bool {
        self.is_break(offset) || self.is_z(offset)
    }

    fn is_blankz(&self, offset: usize) -> bool {
        self.is_blank(offset) || self.is_breakz(offset)
    }

    // Position primitives: Go's `skip`, `skip_line`, `read` and `read_line`.

    fn advance(&mut self) {
        let w = width(self.at(0));
        if w == 0 {
            self.fault.set(true);
            self.buffer_pos += 1;
        } else {
            self.buffer_pos += w;
        }
    }

    fn skip(&mut self) {
        if !self.is_blank(0) {
            self.newlines = 0;
        }
        self.mark.index += 1;
        self.mark.column += 1;
        self.unread -= 1;
        self.advance();
    }

    /// Go's `skip_line`; false when the current character is not a line break.
    fn skip_line(&mut self) -> bool {
        if self.is_crlf(0) {
            self.mark.index += 2;
            self.mark.column = 0;
            self.mark.line += 1;
            self.unread -= 2;
            self.buffer_pos += 2;
            self.newlines += 1;
            true
        } else if self.is_break(0) {
            self.mark.index += 1;
            self.mark.column = 0;
            self.mark.line += 1;
            self.unread -= 1;
            self.advance();
            self.newlines += 1;
            true
        } else {
            false
        }
    }

    fn read(&mut self, s: &mut Vec<u8>) {
        if !self.is_blank(0) {
            self.newlines = 0;
        }
        let w = width(self.at(0));
        if w == 0 {
            self.fault.set(true);
            self.buffer_pos += 1;
        } else {
            for k in 0..w {
                s.push(self.at(k));
            }
            self.buffer_pos += w;
        }
        self.mark.index += 1;
        self.mark.column += 1;
        self.unread -= 1;
    }

    fn read_line(&mut self, s: &mut Vec<u8>) {
        let b = self.at(0);
        if b == b'\r' && self.at(1) == b'\n' {
            s.push(b'\n');
            self.buffer_pos += 2;
            self.mark.index += 1;
            self.unread -= 1;
        } else if b == b'\r' || b == b'\n' {
            s.push(b'\n');
            self.buffer_pos += 1;
        } else if b == 0xC2 && self.at(1) == 0x85 {
            s.push(b'\n');
            self.buffer_pos += 2;
        } else if b == 0xE2 && self.at(1) == 0x80 && (self.at(2) == 0xA8 || self.at(2) == 0xA9) {
            s.extend_from_slice(&[b, self.at(1), self.at(2)]);
            self.buffer_pos += 3;
        } else {
            return;
        }
        self.mark.index += 1;
        self.mark.column = 0;
        self.mark.line += 1;
        self.unread -= 1;
        self.newlines += 1;
    }

    // Token queue: Go's `yaml_insert_token` and the simple key bookkeeping.

    fn last_token_type(&self) -> Option<TokenType> {
        self.tokens.back().map(|token| token.typ).or(self.last_taken)
    }

    /// Go's `yaml_insert_token`: a negative position appends.
    fn insert_token(&mut self, pos: i64, token: Token) {
        match usize::try_from(pos) {
            Err(_) => self.tokens.push_back(token),
            Ok(pos) if pos <= self.tokens.len() => self.tokens.insert(pos, token),
            Ok(_) => {
                self.fault.set(true);
                self.tokens.push_back(token);
            }
        }
    }

    /// Go's `yaml_parser_fetch_more_tokens`.
    fn fetch_more_tokens(&mut self) -> Result<(), String> {
        loop {
            if self.tokens.len() > 2 {
                let Some(&index) = self.simple_keys_by_tok.get(&self.tokens_parsed) else {
                    break;
                };
                if !self.simple_key_is_valid(index)? {
                    break;
                }
            }
            self.fetch_next_token()?;
            if self.fault.get() {
                return Err("yaml: internal error: scanner index out of range".to_string());
            }
        }
        self.token_available = true;
        Ok(())
    }

    /// Go's `yaml_simple_key_is_valid`.
    fn simple_key_is_valid(&mut self, index: usize) -> Result<bool, String> {
        let mark = self.mark;
        let Some(key) = self.simple_keys.get_mut(index) else {
            return Err("yaml: internal error: simple key out of range".to_string());
        };
        if !key.possible {
            return Ok(false);
        }
        if key.mark.line < mark.line || key.mark.index + 1024 < mark.index {
            if key.required {
                return Err(format!(
                    "yaml: line {}: could not find expected ':'",
                    key.mark.line + 1
                ));
            }
            key.possible = false;
            return Ok(false);
        }
        Ok(true)
    }

    /// Go's `yaml_parser_save_simple_key`.
    fn save_simple_key(&mut self) -> Result<(), String> {
        let required = self.flow_level == 0 && self.indent == self.mark.column;
        if self.simple_key_allowed {
            let key = SimpleKey {
                possible: true,
                required,
                token_number: self.tokens_parsed + self.tokens.len(),
                mark: self.mark,
            };
            self.remove_simple_key()?;
            let last = self.simple_keys.len() - 1;
            self.simple_keys[last] = key;
            self.simple_keys_by_tok.insert(key.token_number, last);
        }
        Ok(())
    }

    /// Go's `yaml_parser_remove_simple_key`.
    fn remove_simple_key(&mut self) -> Result<(), String> {
        let Some(key) = self.simple_keys.last_mut() else {
            return Err("yaml: internal error: no simple key level".to_string());
        };
        if key.possible {
            if key.required {
                return Err(format!(
                    "yaml: line {}: could not find expected ':'",
                    key.mark.line + 1
                ));
            }
            key.possible = false;
            let number = key.token_number;
            self.simple_keys_by_tok.remove(&number);
        }
        Ok(())
    }

    /// Go's `yaml_parser_increase_flow_level`.
    fn increase_flow_level(&mut self) -> Result<(), String> {
        self.simple_keys.push(SimpleKey {
            possible: false,
            required: false,
            token_number: self.tokens_parsed + self.tokens.len(),
            mark: self.mark,
        });
        self.flow_level += 1;
        if self.flow_level > MAX_FLOW_LEVEL {
            return Err(self.error("exceeded max depth of 10000"));
        }
        Ok(())
    }

    /// Go's `yaml_parser_decrease_flow_level`.
    fn decrease_flow_level(&mut self) {
        if self.flow_level > 0 {
            self.flow_level -= 1;
            if let Some(key) = self.simple_keys.pop() {
                self.simple_keys_by_tok.remove(&key.token_number);
            }
        }
    }

    /// Go's `yaml_parser_roll_indent`: `number` is a token number, or -1 to append.
    fn roll_indent(&mut self, column: i64, number: i64, typ: TokenType, mark: Mark) -> Result<(), String> {
        if self.flow_level > 0 {
            return Ok(());
        }
        if self.indent < column {
            self.indents.push(self.indent);
            self.indent = column;
            if self.indents.len() > MAX_INDENTS {
                return Err(self.error("exceeded max depth of 10000"));
            }
            let pos = if number > -1 {
                number - self.tokens_parsed as i64
            } else {
                number
            };
            self.insert_token(pos, Token::new(typ, mark));
        }
        Ok(())
    }

    /// Go's `yaml_parser_unroll_indent`. The BLOCK-END marks only feed error positions, so the
    /// comment-based mark adjustment is left out.
    fn unroll_indent(&mut self, column: i64) {
        if self.flow_level > 0 {
            return;
        }
        while self.indent > column {
            self.tokens.push_back(Token::new(TokenType::BlockEnd, self.mark));
            match self.indents.pop() {
                Some(indent) => self.indent = indent,
                None => {
                    self.fault.set(true);
                    break;
                }
            }
        }
    }

    // Token fetching: Go's `yaml_parser_fetch_*`.

    /// Go's `yaml_parser_fetch_next_token`, with its deferred line comment scan.
    fn fetch_next_token(&mut self) -> Result<(), String> {
        self.cache(1)?;
        if !self.stream_start_produced {
            self.fetch_stream_start();
            return Ok(());
        }
        self.scan_to_next_token()?;
        self.unroll_indent(self.mark.column);
        self.cache(4)?;
        if self.is_z(0) {
            return self.fetch_stream_end();
        }
        let c = self.at(0);
        if self.mark.column == 0 {
            if c == b'%' {
                return self.fetch_directive();
            }
            if c == b'-' && self.at(1) == b'-' && self.at(2) == b'-' && self.is_blankz(3) {
                return self.fetch_document_indicator(TokenType::DocumentStart);
            }
            if c == b'.' && self.at(1) == b'.' && self.at(2) == b'.' && self.is_blankz(3) {
                return self.fetch_document_indicator(TokenType::DocumentEnd);
            }
        }
        match c {
            b'[' => self.fetch_flow_collection_start(TokenType::FlowSequenceStart)?,
            b'{' => self.fetch_flow_collection_start(TokenType::FlowMappingStart)?,
            b']' => self.fetch_flow_collection_end(TokenType::FlowSequenceEnd)?,
            b'}' => self.fetch_flow_collection_end(TokenType::FlowMappingEnd)?,
            b',' => self.fetch_flow_entry()?,
            b'-' if self.is_blankz(1) => self.fetch_block_entry()?,
            b'?' if self.flow_level > 0 || self.is_blankz(1) => self.fetch_key()?,
            b':' if self.flow_level > 0 || self.is_blankz(1) => self.fetch_value()?,
            b'*' => self.fetch_anchor(TokenType::Alias)?,
            b'&' => self.fetch_anchor(TokenType::Anchor)?,
            b'!' => self.fetch_tag()?,
            b'|' if self.flow_level == 0 => self.fetch_block_scalar(true)?,
            b'>' if self.flow_level == 0 => self.fetch_block_scalar(false)?,
            b'\'' => self.fetch_flow_scalar(true)?,
            b'"' => self.fetch_flow_scalar(false)?,
            _ if self.starts_plain_scalar() => self.fetch_plain_scalar()?,
            _ => return Err(self.error("found character that cannot start any token")),
        }
        if self.last_token_type() != Some(TokenType::BlockEntry) {
            self.scan_line_comment()?;
        }
        Ok(())
    }

    /// The plain scalar condition at the end of Go's `yaml_parser_fetch_next_token`.
    fn starts_plain_scalar(&self) -> bool {
        let c = self.at(0);
        let indicator = matches!(
            c,
            b'-' | b'?'
                | b':'
                | b','
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'#'
                | b'&'
                | b'*'
                | b'!'
                | b'|'
                | b'>'
                | b'\''
                | b'"'
                | b'%'
                | b'@'
                | b'`'
        );
        let plain_start = !self.is_blankz(0) && !indicator;
        plain_start
            || (c == b'-' && !self.is_blank(1))
            || (self.flow_level == 0 && (c == b'?' || c == b':') && !self.is_blankz(1))
    }

    fn fetch_stream_start(&mut self) {
        self.indent = -1;
        self.simple_keys.push(SimpleKey::default());
        self.simple_keys_by_tok.clear();
        self.simple_key_allowed = true;
        self.stream_start_produced = true;
        self.tokens
            .push_back(Token::new(TokenType::StreamStart, self.mark));
    }

    fn fetch_stream_end(&mut self) -> Result<(), String> {
        if self.mark.column != 0 {
            self.mark.column = 0;
            self.mark.line += 1;
        }
        self.unroll_indent(-1);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        self.tokens.push_back(Token::new(TokenType::StreamEnd, self.mark));
        Ok(())
    }

    fn fetch_directive(&mut self) -> Result<(), String> {
        self.unroll_indent(-1);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        let token = self.scan_directive()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_document_indicator(&mut self, typ: TokenType) -> Result<(), String> {
        self.unroll_indent(-1);
        self.remove_simple_key()?;
        self.simple_key_allowed = false;
        let mark = self.mark;
        self.skip();
        self.skip();
        self.skip();
        self.tokens.push_back(Token::new(typ, mark));
        Ok(())
    }

    fn fetch_flow_collection_start(&mut self, typ: TokenType) -> Result<(), String> {
        self.save_simple_key()?;
        self.increase_flow_level()?;
        self.simple_key_allowed = true;
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(typ, mark));
        Ok(())
    }

    fn fetch_flow_collection_end(&mut self, typ: TokenType) -> Result<(), String> {
        self.remove_simple_key()?;
        self.decrease_flow_level();
        self.simple_key_allowed = false;
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(typ, mark));
        Ok(())
    }

    fn fetch_flow_entry(&mut self) -> Result<(), String> {
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(TokenType::FlowEntry, mark));
        Ok(())
    }

    fn fetch_block_entry(&mut self) -> Result<(), String> {
        if self.flow_level == 0 {
            if !self.simple_key_allowed {
                return Err(self.error("block sequence entries are not allowed in this context"));
            }
            let mark = self.mark;
            self.roll_indent(mark.column, -1, TokenType::BlockSequenceStart, mark)?;
        }
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(TokenType::BlockEntry, mark));
        Ok(())
    }

    fn fetch_key(&mut self) -> Result<(), String> {
        if self.flow_level == 0 {
            if !self.simple_key_allowed {
                return Err(self.error("mapping keys are not allowed in this context"));
            }
            let mark = self.mark;
            self.roll_indent(mark.column, -1, TokenType::BlockMappingStart, mark)?;
        }
        self.remove_simple_key()?;
        self.simple_key_allowed = self.flow_level == 0;
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(TokenType::Key, mark));
        Ok(())
    }

    fn fetch_value(&mut self) -> Result<(), String> {
        let last = self.simple_keys.len().saturating_sub(1);
        if self.simple_key_is_valid(last)? {
            let key = self.simple_keys[last];
            let number = key.token_number as i64;
            self.insert_token(
                number - self.tokens_parsed as i64,
                Token::new(TokenType::Key, key.mark),
            );
            self.roll_indent(key.mark.column, number, TokenType::BlockMappingStart, key.mark)?;
            self.simple_keys[last].possible = false;
            self.simple_keys_by_tok.remove(&key.token_number);
            self.simple_key_allowed = false;
        } else {
            if self.flow_level == 0 {
                if !self.simple_key_allowed {
                    return Err(self.error("mapping values are not allowed in this context"));
                }
                let mark = self.mark;
                self.roll_indent(mark.column, -1, TokenType::BlockMappingStart, mark)?;
            }
            self.simple_key_allowed = self.flow_level == 0;
        }
        let mark = self.mark;
        self.skip();
        self.tokens.push_back(Token::new(TokenType::Value, mark));
        Ok(())
    }

    fn fetch_anchor(&mut self, typ: TokenType) -> Result<(), String> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        let token = self.scan_anchor(typ)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_tag(&mut self) -> Result<(), String> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        let token = self.scan_tag()?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_block_scalar(&mut self, literal: bool) -> Result<(), String> {
        self.remove_simple_key()?;
        self.simple_key_allowed = true;
        let token = self.scan_block_scalar(literal)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_flow_scalar(&mut self, single: bool) -> Result<(), String> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        let token = self.scan_flow_scalar(single)?;
        self.tokens.push_back(token);
        Ok(())
    }

    fn fetch_plain_scalar(&mut self) -> Result<(), String> {
        self.save_simple_key()?;
        self.simple_key_allowed = false;
        let token = self.scan_plain_scalar()?;
        self.tokens.push_back(token);
        Ok(())
    }

    // Scanning: Go's `yaml_parser_scan_*`.

    /// Go's `yaml_parser_scan_to_next_token`, without the line-to-head comment move.
    fn scan_to_next_token(&mut self) -> Result<(), String> {
        loop {
            self.cache(1)?;
            if self.mark.column == 0 && self.is_bom() {
                self.skip();
            }
            self.cache(1)?;
            while self.at(0) == b' '
                || ((self.flow_level > 0 || !self.simple_key_allowed) && self.at(0) == b'\t')
            {
                self.skip();
                self.cache(1)?;
            }
            if self.at(0) == b'#' {
                self.scan_comments()?;
            }
            if !self.is_break(0) {
                break;
            }
            self.cache(2)?;
            self.skip_line();
            if self.flow_level == 0 {
                self.simple_key_allowed = true;
            }
        }
        Ok(())
    }

    /// The consuming loop shared by Go's `yaml_parser_scan_line_comment` and
    /// `yaml_parser_scan_comments`: skips to the character at index `seen`, then reads the
    /// comment up to the line break.
    fn consume_comment(&mut self, seen: i64) -> Result<(), String> {
        let mut text = Vec::new();
        loop {
            self.cache(1)?;
            if self.is_breakz(0) {
                if self.mark.index >= seen {
                    break;
                }
                self.cache(2)?;
                if !self.skip_line() {
                    self.fault.set(true);
                    break;
                }
            } else if self.mark.index >= seen {
                self.read(&mut text);
            } else {
                self.skip();
            }
        }
        Ok(())
    }

    /// Go's `yaml_parser_scan_line_comment`: a comment after a token on the same line.
    fn scan_line_comment(&mut self) -> Result<(), String> {
        if self.newlines > 0 {
            return Ok(());
        }
        let mut peek = 0;
        while peek < 512 {
            self.cache(peek as i64 + 1)?;
            if self.is_blank(peek) {
                peek += 1;
                continue;
            }
            if self.at(peek) == b'#' {
                let seen = self.mark.index + peek as i64;
                self.consume_comment(seen)?;
            }
            break;
        }
        Ok(())
    }

    /// Go's `yaml_parser_scan_comments`: the comment lines (and blank lines between them) from
    /// the current `#` on, peeking at most 512 bytes past the last one consumed.
    fn scan_comments(&mut self) -> Result<(), String> {
        let mut peek = 0;
        while peek < 512 {
            self.cache(peek as i64 + 1)?;
            if self.is_blank(peek) {
                peek += 1;
                continue;
            }
            let c = self.at(peek);
            let close_flow = self.flow_level > 0 && (c == b']' || c == b'}');
            if close_flow || self.is_breakz(peek) {
                if !self.is_break(peek) {
                    break;
                }
                peek += 1;
                continue;
            }
            if c != b'#' {
                break;
            }
            let seen = self.mark.index + peek as i64;
            self.consume_comment(seen)?;
            peek = 1;
        }
        Ok(())
    }

    /// Go's `yaml_parser_scan_directive`.
    fn scan_directive(&mut self) -> Result<Token, String> {
        let start_mark = self.mark;
        self.skip();
        let name = self.scan_directive_name()?;
        let mut token = Token::new(TokenType::VersionDirective, start_mark);
        if name == b"YAML" {
            let (major, minor) = self.scan_version_directive_value()?;
            token.major = major;
            token.minor = minor;
        } else if name == b"TAG" {
            let (handle, prefix) = self.scan_tag_directive_value()?;
            token.typ = TokenType::TagDirective;
            token.value = handle;
            token.prefix = prefix;
        } else {
            return Err(self.error("found unknown directive name"));
        }
        self.cache(1)?;
        while self.is_blank(0) {
            self.skip();
            self.cache(1)?;
        }
        if self.at(0) == b'#' {
            while !self.is_breakz(0) {
                self.skip();
                self.cache(1)?;
            }
        }
        if !self.is_breakz(0) {
            return Err(self.error("did not find expected comment or line break"));
        }
        if self.is_break(0) {
            self.cache(2)?;
            self.skip_line();
        }
        Ok(token)
    }

    fn scan_directive_name(&mut self) -> Result<Vec<u8>, String> {
        self.cache(1)?;
        let mut s = Vec::new();
        while self.is_alpha(0) {
            self.read(&mut s);
            self.cache(1)?;
        }
        if s.is_empty() {
            return Err(self.error("could not find expected directive name"));
        }
        if !self.is_blankz(0) {
            return Err(self.error("found unexpected non-alphabetical character"));
        }
        Ok(s)
    }

    fn scan_version_directive_value(&mut self) -> Result<(i8, i8), String> {
        self.cache(1)?;
        while self.is_blank(0) {
            self.skip();
            self.cache(1)?;
        }
        let major = self.scan_version_directive_number()?;
        if self.at(0) != b'.' {
            return Err(self.error("did not find expected digit or '.' character"));
        }
        self.skip();
        let minor = self.scan_version_directive_number()?;
        Ok((major, minor))
    }

    fn scan_version_directive_number(&mut self) -> Result<i8, String> {
        self.cache(1)?;
        let mut value: i8 = 0;
        let mut length = 0;
        while self.is_digit(0) {
            length += 1;
            if length > 2 {
                return Err(self.error("found extremely long version number"));
            }
            value = value * 10 + (self.at(0) - b'0') as i8;
            self.skip();
            self.cache(1)?;
        }
        if length == 0 {
            return Err(self.error("did not find expected version number"));
        }
        Ok(value)
    }

    fn scan_tag_directive_value(&mut self) -> Result<(Vec<u8>, Vec<u8>), String> {
        self.cache(1)?;
        while self.is_blank(0) {
            self.skip();
            self.cache(1)?;
        }
        let handle = self.scan_tag_handle(true)?;
        self.cache(1)?;
        if !self.is_blank(0) {
            return Err(self.error("did not find expected whitespace"));
        }
        while self.is_blank(0) {
            self.skip();
            self.cache(1)?;
        }
        let prefix = self.scan_tag_uri(true, &[])?;
        self.cache(1)?;
        if !self.is_blankz(0) {
            return Err(self.error("did not find expected whitespace or line break"));
        }
        Ok((handle, prefix))
    }

    /// Go's `yaml_parser_scan_anchor` for anchors and aliases.
    fn scan_anchor(&mut self, typ: TokenType) -> Result<Token, String> {
        let start_mark = self.mark;
        self.skip();
        self.cache(1)?;
        let mut s = Vec::new();
        while self.is_alpha(0) {
            self.read(&mut s);
            self.cache(1)?;
        }
        let ends =
            self.is_blankz(0) || matches!(self.at(0), b'?' | b':' | b',' | b']' | b'}' | b'%' | b'@' | b'`');
        if s.is_empty() || !ends {
            return Err(self.error("did not find expected alphabetic or numeric character"));
        }
        let mut token = Token::new(typ, start_mark);
        token.value = s;
        Ok(token)
    }

    /// Go's `yaml_parser_scan_tag`.
    fn scan_tag(&mut self) -> Result<Token, String> {
        let start_mark = self.mark;
        self.cache(2)?;
        let (handle, suffix) = if self.at(1) == b'<' {
            self.skip();
            self.skip();
            let suffix = self.scan_tag_uri(false, &[])?;
            if self.at(0) != b'>' {
                return Err(self.error("did not find the expected '>'"));
            }
            self.skip();
            (Vec::new(), suffix)
        } else {
            let handle = self.scan_tag_handle(false)?;
            if handle.len() > 1 && handle.first() == Some(&b'!') && handle.last() == Some(&b'!') {
                let suffix = self.scan_tag_uri(false, &[])?;
                (handle, suffix)
            } else {
                // A `!local` tag: the handle's tail starts the suffix, and a lone `!` becomes
                // the empty handle with suffix `!`.
                let suffix = self.scan_tag_uri(false, &handle)?;
                if suffix.is_empty() {
                    (Vec::new(), b"!".to_vec())
                } else {
                    (b"!".to_vec(), suffix)
                }
            }
        };
        self.cache(1)?;
        if !self.is_blankz(0) {
            return Err(self.error("did not find expected whitespace or line break"));
        }
        let mut token = Token::new(TokenType::Tag, start_mark);
        token.value = handle;
        token.suffix = suffix;
        Ok(token)
    }

    /// Go's `yaml_parser_scan_tag_handle`.
    fn scan_tag_handle(&mut self, directive: bool) -> Result<Vec<u8>, String> {
        self.cache(1)?;
        if self.at(0) != b'!' {
            return Err(self.error("did not find expected '!'"));
        }
        let mut s = Vec::new();
        self.read(&mut s);
        self.cache(1)?;
        while self.is_alpha(0) {
            self.read(&mut s);
            self.cache(1)?;
        }
        if self.at(0) == b'!' {
            self.read(&mut s);
        } else if directive && s != b"!" {
            return Err(self.error("did not find expected '!'"));
        }
        Ok(s)
    }

    /// Go's `yaml_parser_scan_tag_uri`; `head` is the handle already read (empty for none).
    fn scan_tag_uri(&mut self, directive: bool, head: &[u8]) -> Result<Vec<u8>, String> {
        let mut s = Vec::new();
        let mut has_tag = !head.is_empty();
        if head.len() > 1 {
            s.extend_from_slice(&head[1..]);
        }
        self.cache(1)?;
        while self.is_alpha(0)
            || matches!(
                self.at(0),
                b';' | b'/'
                    | b'?'
                    | b':'
                    | b'@'
                    | b'&'
                    | b'='
                    | b'+'
                    | b'$'
                    | b','
                    | b'.'
                    | b'!'
                    | b'~'
                    | b'*'
                    | b'\''
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'%'
            )
        {
            if self.at(0) == b'%' {
                self.scan_uri_escapes(&mut s)?;
            } else {
                self.read(&mut s);
            }
            self.cache(1)?;
            has_tag = true;
        }
        if !has_tag {
            let problem = if directive {
                "did not find expected tag URI in %TAG directive"
            } else {
                "did not find expected tag URI"
            };
            return Err(self.error(problem));
        }
        Ok(s)
    }

    /// Go's `yaml_parser_scan_uri_escapes`: one UTF-8 sequence of `%XX` escapes.
    fn scan_uri_escapes(&mut self, s: &mut Vec<u8>) -> Result<(), String> {
        let mut w = 1024;
        while w > 0 {
            self.cache(3)?;
            if !(self.at(0) == b'%' && self.is_hex(1) && self.is_hex(2)) {
                return Err(self.error("did not find URI escaped octet"));
            }
            let octet = ((self.as_hex(1) << 4) + self.as_hex(2)) as u8;
            if w == 1024 {
                w = width(octet);
                if w == 0 {
                    return Err(self.error("found an incorrect leading UTF-8 octet"));
                }
            } else if octet & 0xC0 != 0x80 {
                return Err(self.error("found an incorrect trailing UTF-8 octet"));
            }
            s.push(octet);
            self.skip();
            self.skip();
            self.skip();
            w -= 1;
        }
        Ok(())
    }

    /// Go's `yaml_parser_scan_block_scalar`.
    fn scan_block_scalar(&mut self, literal: bool) -> Result<Token, String> {
        let start_mark = self.mark;
        self.skip();
        self.cache(1)?;
        let mut chomping: i64 = 0;
        let mut increment: i64 = 0;
        if self.at(0) == b'+' || self.at(0) == b'-' {
            chomping = if self.at(0) == b'+' { 1 } else { -1 };
            self.skip();
            self.cache(1)?;
            if self.is_digit(0) {
                if self.at(0) == b'0' {
                    return Err(self.error("found an indentation indicator equal to 0"));
                }
                increment = self.as_digit(0);
                self.skip();
            }
        } else if self.is_digit(0) {
            if self.at(0) == b'0' {
                return Err(self.error("found an indentation indicator equal to 0"));
            }
            increment = self.as_digit(0);
            self.skip();
            self.cache(1)?;
            if self.at(0) == b'+' || self.at(0) == b'-' {
                chomping = if self.at(0) == b'+' { 1 } else { -1 };
                self.skip();
            }
        }
        self.cache(1)?;
        while self.is_blank(0) {
            self.skip();
            self.cache(1)?;
        }
        if self.at(0) == b'#' {
            self.scan_line_comment()?;
            while !self.is_breakz(0) {
                self.skip();
                self.cache(1)?;
            }
        }
        if !self.is_breakz(0) {
            return Err(self.error("did not find expected comment or line break"));
        }
        if self.is_break(0) {
            self.cache(2)?;
            self.skip_line();
        }
        let mut indent = if increment == 0 {
            0
        } else if self.indent >= 0 {
            self.indent + increment
        } else {
            increment
        };
        let mut s = Vec::new();
        let mut leading_break = Vec::new();
        let mut trailing_breaks = Vec::new();
        self.scan_block_scalar_breaks(&mut indent, &mut trailing_breaks)?;
        self.cache(1)?;
        let mut leading_blank = false;
        while self.mark.column == indent && !self.is_z(0) {
            let trailing_blank = self.is_blank(0);
            if !literal && !leading_blank && !trailing_blank && leading_break.first() == Some(&b'\n') {
                if trailing_breaks.is_empty() {
                    s.push(b' ');
                }
            } else {
                s.extend_from_slice(&leading_break);
            }
            leading_break.clear();
            s.extend_from_slice(&trailing_breaks);
            trailing_breaks.clear();
            leading_blank = self.is_blank(0);
            while !self.is_breakz(0) {
                self.read(&mut s);
                self.cache(1)?;
            }
            self.cache(2)?;
            self.read_line(&mut leading_break);
            self.scan_block_scalar_breaks(&mut indent, &mut trailing_breaks)?;
        }
        if chomping != -1 {
            s.extend_from_slice(&leading_break);
        }
        if chomping == 1 {
            s.extend_from_slice(&trailing_breaks);
        }
        let mut token = Token::new(TokenType::Scalar, start_mark);
        token.value = s;
        token.style = if literal {
            ScalarStyle::Literal
        } else {
            ScalarStyle::Folded
        };
        Ok(token)
    }

    /// Go's `yaml_parser_scan_block_scalar_breaks`.
    fn scan_block_scalar_breaks(&mut self, indent: &mut i64, breaks: &mut Vec<u8>) -> Result<(), String> {
        let mut max_indent: i64 = 0;
        loop {
            self.cache(1)?;
            while (*indent == 0 || self.mark.column < *indent) && self.is_space(0) {
                self.skip();
                self.cache(1)?;
            }
            if self.mark.column > max_indent {
                max_indent = self.mark.column;
            }
            if (*indent == 0 || self.mark.column < *indent) && self.is_tab(0) {
                return Err(self.error("found a tab character where an indentation space is expected"));
            }
            if !self.is_break(0) {
                break;
            }
            self.cache(2)?;
            self.read_line(breaks);
        }
        if *indent == 0 {
            *indent = max_indent.max(self.indent + 1).max(1);
        }
        Ok(())
    }

    /// Go's `yaml_parser_scan_flow_scalar` for single and double quotes.
    fn scan_flow_scalar(&mut self, single: bool) -> Result<Token, String> {
        let start_mark = self.mark;
        self.skip();
        let mut s = Vec::new();
        let mut leading_break = Vec::new();
        let mut trailing_breaks = Vec::new();
        let mut whitespaces = Vec::new();
        loop {
            self.cache(4)?;
            if self.mark.column == 0
                && ((self.at(0) == b'-' && self.at(1) == b'-' && self.at(2) == b'-')
                    || (self.at(0) == b'.' && self.at(1) == b'.' && self.at(2) == b'.'))
                && self.is_blankz(3)
            {
                return Err(self.error("found unexpected document indicator"));
            }
            if self.is_z(0) {
                return Err(self.error("found unexpected end of stream"));
            }
            let mut leading_blanks = false;
            while !self.is_blankz(0) {
                let c = self.at(0);
                if single && c == b'\'' && self.at(1) == b'\'' {
                    s.push(b'\'');
                    self.skip();
                    self.skip();
                } else if (single && c == b'\'') || (!single && c == b'"') {
                    break;
                } else if !single && c == b'\\' && self.is_break(1) {
                    self.cache(3)?;
                    self.skip();
                    self.skip_line();
                    leading_blanks = true;
                    break;
                } else if !single && c == b'\\' {
                    let mut code_length = 0;
                    match self.at(1) {
                        b'0' => s.push(0),
                        b'a' => s.push(0x07),
                        b'b' => s.push(0x08),
                        b't' | b'\t' => s.push(0x09),
                        b'n' => s.push(0x0A),
                        b'v' => s.push(0x0B),
                        b'f' => s.push(0x0C),
                        b'r' => s.push(0x0D),
                        b'e' => s.push(0x1B),
                        b' ' => s.push(0x20),
                        b'"' => s.push(b'"'),
                        b'\'' => s.push(b'\''),
                        b'\\' => s.push(b'\\'),
                        b'N' => s.extend_from_slice(&[0xC2, 0x85]),
                        b'_' => s.extend_from_slice(&[0xC2, 0xA0]),
                        b'L' => s.extend_from_slice(&[0xE2, 0x80, 0xA8]),
                        b'P' => s.extend_from_slice(&[0xE2, 0x80, 0xA9]),
                        b'x' => code_length = 2,
                        b'u' => code_length = 4,
                        b'U' => code_length = 8,
                        _ => return Err(self.error("found unknown escape character")),
                    }
                    self.skip();
                    self.skip();
                    if code_length > 0 {
                        self.cache(code_length as i64)?;
                        let mut value: u32 = 0;
                        for k in 0..code_length {
                            if !self.is_hex(k) {
                                return Err(self.error("did not find expected hexdecimal number"));
                            }
                            value = (value << 4) + self.as_hex(k);
                        }
                        if (0xD800..=0xDFFF).contains(&value) || value > 0x10FFFF {
                            return Err(self.error("found invalid Unicode character escape code"));
                        }
                        if value <= 0x7F {
                            s.push(value as u8);
                        } else if value <= 0x7FF {
                            s.push((0xC0 + (value >> 6)) as u8);
                            s.push((0x80 + (value & 0x3F)) as u8);
                        } else if value <= 0xFFFF {
                            s.push((0xE0 + (value >> 12)) as u8);
                            s.push((0x80 + ((value >> 6) & 0x3F)) as u8);
                            s.push((0x80 + (value & 0x3F)) as u8);
                        } else {
                            s.push((0xF0 + (value >> 18)) as u8);
                            s.push((0x80 + ((value >> 12) & 0x3F)) as u8);
                            s.push((0x80 + ((value >> 6) & 0x3F)) as u8);
                            s.push((0x80 + (value & 0x3F)) as u8);
                        }
                        for _ in 0..code_length {
                            self.skip();
                        }
                    }
                } else {
                    self.read(&mut s);
                }
                self.cache(2)?;
            }
            self.cache(1)?;
            let quote = if single { b'\'' } else { b'"' };
            if self.at(0) == quote {
                break;
            }
            while self.is_blank(0) || self.is_break(0) {
                if self.is_blank(0) {
                    if leading_blanks {
                        self.skip();
                    } else {
                        self.read(&mut whitespaces);
                    }
                } else {
                    self.cache(2)?;
                    if leading_blanks {
                        self.read_line(&mut trailing_breaks);
                    } else {
                        whitespaces.clear();
                        self.read_line(&mut leading_break);
                        leading_blanks = true;
                    }
                }
                self.cache(1)?;
            }
            if leading_blanks {
                if leading_break.first() == Some(&b'\n') {
                    if trailing_breaks.is_empty() {
                        s.push(b' ');
                    } else {
                        s.extend_from_slice(&trailing_breaks);
                    }
                } else {
                    s.extend_from_slice(&leading_break);
                    s.extend_from_slice(&trailing_breaks);
                }
                trailing_breaks.clear();
                leading_break.clear();
            } else {
                s.extend_from_slice(&whitespaces);
                whitespaces.clear();
            }
        }
        self.skip();
        let mut token = Token::new(TokenType::Scalar, start_mark);
        token.value = s;
        token.style = if single {
            ScalarStyle::SingleQuoted
        } else {
            ScalarStyle::DoubleQuoted
        };
        Ok(token)
    }

    /// Go's `yaml_parser_scan_plain_scalar`.
    fn scan_plain_scalar(&mut self) -> Result<Token, String> {
        let mut s = Vec::new();
        let mut leading_break = Vec::new();
        let mut trailing_breaks = Vec::new();
        let mut whitespaces = Vec::new();
        let mut leading_blanks = false;
        let indent = self.indent + 1;
        let start_mark = self.mark;
        loop {
            self.cache(4)?;
            if self.mark.column == 0
                && ((self.at(0) == b'-' && self.at(1) == b'-' && self.at(2) == b'-')
                    || (self.at(0) == b'.' && self.at(1) == b'.' && self.at(2) == b'.'))
                && self.is_blankz(3)
            {
                break;
            }
            if self.at(0) == b'#' {
                break;
            }
            while !self.is_blankz(0) {
                if (self.at(0) == b':' && self.is_blankz(1))
                    || (self.flow_level > 0 && matches!(self.at(0), b',' | b'?' | b'[' | b']' | b'{' | b'}'))
                {
                    break;
                }
                if leading_blanks {
                    match leading_break.first() {
                        Some(b'\n') => {
                            if trailing_breaks.is_empty() {
                                s.push(b' ');
                            } else {
                                s.extend_from_slice(&trailing_breaks);
                            }
                        }
                        Some(_) => {
                            s.extend_from_slice(&leading_break);
                            s.extend_from_slice(&trailing_breaks);
                        }
                        None => self.fault.set(true),
                    }
                    trailing_breaks.clear();
                    leading_break.clear();
                    leading_blanks = false;
                } else if !whitespaces.is_empty() {
                    s.extend_from_slice(&whitespaces);
                    whitespaces.clear();
                }
                self.read(&mut s);
                self.cache(2)?;
            }
            if !(self.is_blank(0) || self.is_break(0)) {
                break;
            }
            self.cache(1)?;
            while self.is_blank(0) || self.is_break(0) {
                if self.is_blank(0) {
                    if leading_blanks && self.mark.column < indent && self.is_tab(0) {
                        return Err(self.error("found a tab character that violates indentation"));
                    }
                    if leading_blanks {
                        self.skip();
                    } else {
                        self.read(&mut whitespaces);
                    }
                } else {
                    self.cache(2)?;
                    if leading_blanks {
                        self.read_line(&mut trailing_breaks);
                    } else {
                        whitespaces.clear();
                        self.read_line(&mut leading_break);
                        leading_blanks = true;
                    }
                }
                self.cache(1)?;
            }
            if self.flow_level == 0 && self.mark.column < indent {
                break;
            }
        }
        if leading_blanks {
            self.simple_key_allowed = true;
        }
        let mut token = Token::new(TokenType::Scalar, start_mark);
        token.value = s;
        Ok(token)
    }
}
