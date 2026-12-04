//! Port of gopkg.in/yaml.v3 v3.0.1 `parserc.go`: the event state machine over the scanner's
//! tokens. yaml.v3's comment bookkeeping is left out: it only moves comment text between
//! events, and its one extra `peek_token` (in `yaml_parser_split_stem_comment`) reads the same
//! token its caller reads next.

use super::scanner::{Mark, ScalarStyle, Scanner, Token, TokenType};

/// Go's `yaml_event_type_t`. The parser never produces the tail comment event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventType {
    /// Go's `yaml_NO_EVENT`, which `yaml_parser_parse` gives after the stream end.
    None,
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias,
    Scalar,
    SequenceStart,
    SequenceEnd,
    MappingStart,
    MappingEnd,
}

/// Go's `yaml_event_t`, with the fields the node builder reads.
#[derive(Debug, Clone)]
pub(super) struct Event {
    pub(super) typ: EventType,
    /// Zero-based line of the event's start mark.
    pub(super) line: i64,
    pub(super) anchor: Option<Vec<u8>>,
    pub(super) tag: Vec<u8>,
    pub(super) value: Vec<u8>,
    pub(super) style: ScalarStyle,
}

impl Event {
    fn new(typ: EventType, mark: Mark) -> Self {
        Event {
            typ,
            line: mark.line,
            anchor: None,
            tag: Vec::new(),
            value: Vec::new(),
            style: ScalarStyle::Plain,
        }
    }
}

/// Go's `yaml_parser_state_t`, without the two states yaml.v3 never enters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    StreamStart,
    ImplicitDocumentStart,
    DocumentStart,
    DocumentContent,
    DocumentEnd,
    BlockNode,
    BlockSequenceFirstEntry,
    BlockSequenceEntry,
    IndentlessSequenceEntry,
    BlockMappingFirstKey,
    BlockMappingKey,
    BlockMappingValue,
    FlowSequenceFirstEntry,
    FlowSequenceEntry,
    FlowSequenceEntryMappingKey,
    FlowSequenceEntryMappingValue,
    FlowSequenceEntryMappingEnd,
    FlowMappingFirstKey,
    FlowMappingKey,
    FlowMappingValue,
    FlowMappingEmptyValue,
    End,
}

/// Go's `default_tag_directives`.
const DEFAULT_TAG_DIRECTIVES: [(&[u8], &[u8]); 2] = [(b"!", b"!"), (b"!!", b"tag:yaml.org,2002:")];

/// The parser fields of Go's `yaml_parser_t`.
pub(super) struct Parser<'a> {
    scanner: Scanner<'a>,
    state: State,
    states: Vec<State>,
    tag_directives: Vec<(Vec<u8>, Vec<u8>)>,
}

impl<'a> Parser<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        Parser {
            scanner: Scanner::new(input),
            state: State::StreamStart,
            states: Vec::new(),
            tag_directives: Vec::new(),
        }
    }

    /// Go's `yaml_parser_parse` and `yaml_parser_state_machine`.
    pub(super) fn parse(&mut self) -> Result<Event, String> {
        if self.scanner.stream_end_produced() || self.state == State::End {
            return Ok(Event::new(EventType::None, Mark::default()));
        }
        match self.state {
            State::StreamStart => self.parse_stream_start(),
            State::ImplicitDocumentStart => self.parse_document_start(true),
            State::DocumentStart => self.parse_document_start(false),
            State::DocumentContent => self.parse_document_content(),
            State::DocumentEnd => self.parse_document_end(),
            State::BlockNode => self.parse_node(true, false),
            State::BlockSequenceFirstEntry => self.parse_block_sequence_entry(true),
            State::BlockSequenceEntry => self.parse_block_sequence_entry(false),
            State::IndentlessSequenceEntry => self.parse_indentless_sequence_entry(),
            State::BlockMappingFirstKey => self.parse_block_mapping_key(true),
            State::BlockMappingKey => self.parse_block_mapping_key(false),
            State::BlockMappingValue => self.parse_block_mapping_value(),
            State::FlowSequenceFirstEntry => self.parse_flow_sequence_entry(true),
            State::FlowSequenceEntry => self.parse_flow_sequence_entry(false),
            State::FlowSequenceEntryMappingKey => self.parse_flow_sequence_entry_mapping_key(),
            State::FlowSequenceEntryMappingValue => self.parse_flow_sequence_entry_mapping_value(),
            State::FlowSequenceEntryMappingEnd => self.parse_flow_sequence_entry_mapping_end(),
            State::FlowMappingFirstKey => self.parse_flow_mapping_key(true),
            State::FlowMappingKey => self.parse_flow_mapping_key(false),
            State::FlowMappingValue => self.parse_flow_mapping_value(false),
            State::FlowMappingEmptyValue => self.parse_flow_mapping_value(true),
            State::End => Ok(Event::new(EventType::None, Mark::default())),
        }
    }

    fn peek(&mut self) -> Result<TokenType, String> {
        self.scanner.peek_type()
    }

    fn mark(&self) -> Mark {
        self.scanner.head_mark()
    }

    fn take(&mut self) -> Result<Token, String> {
        self.scanner.take()
    }

    fn pop_state(&mut self) -> Result<State, String> {
        self.states
            .pop()
            .ok_or_else(|| "yaml: internal error: parser state stack is empty".to_string())
    }

    fn error(&self, problem: &str) -> String {
        format!("yaml: line {}: {}", self.mark().line + 1, problem)
    }

    /// Go's `yaml_parser_process_empty_scalar`.
    fn empty_scalar(mark: Mark) -> Event {
        Event::new(EventType::Scalar, mark)
    }

    fn parse_stream_start(&mut self) -> Result<Event, String> {
        if self.peek()? != TokenType::StreamStart {
            return Err(self.error("did not find expected <stream-start>"));
        }
        self.state = State::ImplicitDocumentStart;
        let token = self.take()?;
        Ok(Event::new(EventType::StreamStart, token.mark))
    }

    fn parse_document_start(&mut self, implicit: bool) -> Result<Event, String> {
        let mut typ = self.peek()?;
        if !implicit {
            while typ == TokenType::DocumentEnd {
                self.take()?;
                typ = self.peek()?;
            }
        }
        if implicit
            && !matches!(
                typ,
                TokenType::VersionDirective
                    | TokenType::TagDirective
                    | TokenType::DocumentStart
                    | TokenType::StreamEnd
            )
        {
            let mark = self.mark();
            self.process_directives()?;
            self.states.push(State::DocumentEnd);
            self.state = State::BlockNode;
            Ok(Event::new(EventType::DocumentStart, mark))
        } else if typ != TokenType::StreamEnd {
            self.process_directives()?;
            if self.peek()? != TokenType::DocumentStart {
                return Err(self.error("did not find expected <document start>"));
            }
            self.states.push(State::DocumentEnd);
            self.state = State::DocumentContent;
            let token = self.take()?;
            Ok(Event::new(EventType::DocumentStart, token.mark))
        } else {
            self.state = State::End;
            let token = self.take()?;
            Ok(Event::new(EventType::StreamEnd, token.mark))
        }
    }

    /// Go's `yaml_parser_process_directives`.
    fn process_directives(&mut self) -> Result<(), String> {
        let mut version_seen = false;
        let mut typ = self.peek()?;
        while typ == TokenType::VersionDirective || typ == TokenType::TagDirective {
            let token = self.take()?;
            if typ == TokenType::VersionDirective {
                if version_seen {
                    return Err(self.error("found duplicate %YAML directive"));
                }
                if token.major != 1 || token.minor != 1 {
                    return Err(self.error("found incompatible YAML document"));
                }
                version_seen = true;
            } else {
                self.append_tag_directive(token.value, token.prefix, false)?;
            }
            typ = self.peek()?;
        }
        for (handle, prefix) in DEFAULT_TAG_DIRECTIVES {
            self.append_tag_directive(handle.to_vec(), prefix.to_vec(), true)?;
        }
        Ok(())
    }

    /// Go's `yaml_parser_append_tag_directive`.
    fn append_tag_directive(
        &mut self,
        handle: Vec<u8>,
        prefix: Vec<u8>,
        allow_duplicates: bool,
    ) -> Result<(), String> {
        if self.tag_directives.iter().any(|(known, _)| *known == handle) {
            if allow_duplicates {
                return Ok(());
            }
            return Err(self.error("found duplicate %TAG directive"));
        }
        self.tag_directives.push((handle, prefix));
        Ok(())
    }

    fn parse_document_content(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        if matches!(
            typ,
            TokenType::VersionDirective
                | TokenType::TagDirective
                | TokenType::DocumentStart
                | TokenType::DocumentEnd
                | TokenType::StreamEnd
        ) {
            self.state = self.pop_state()?;
            return Ok(Self::empty_scalar(self.mark()));
        }
        self.parse_node(true, false)
    }

    fn parse_document_end(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        let mark = self.mark();
        if typ == TokenType::DocumentEnd {
            self.take()?;
        }
        self.tag_directives.clear();
        self.state = State::DocumentStart;
        Ok(Event::new(EventType::DocumentEnd, mark))
    }

    /// Go's `yaml_parser_parse_node`.
    fn parse_node(&mut self, block: bool, indentless_sequence: bool) -> Result<Event, String> {
        let mut typ = self.peek()?;
        if typ == TokenType::Alias {
            self.state = self.pop_state()?;
            let token = self.take()?;
            let mut event = Event::new(EventType::Alias, token.mark);
            event.anchor = Some(token.value);
            return Ok(event);
        }
        let start_mark = self.mark();
        let mut anchor = None;
        let mut tag_token = None;
        if typ == TokenType::Anchor {
            anchor = Some(self.take()?.value);
            typ = self.peek()?;
            if typ == TokenType::Tag {
                let token = self.take()?;
                tag_token = Some((token.value, token.suffix));
                typ = self.peek()?;
            }
        } else if typ == TokenType::Tag {
            let token = self.take()?;
            tag_token = Some((token.value, token.suffix));
            typ = self.peek()?;
            if typ == TokenType::Anchor {
                anchor = Some(self.take()?.value);
                typ = self.peek()?;
            }
        }
        let mut tag = Vec::new();
        if let Some((handle, suffix)) = tag_token {
            if handle.is_empty() {
                tag = suffix;
            } else {
                if let Some((_, prefix)) = self.tag_directives.iter().find(|(h, _)| *h == handle) {
                    tag.extend_from_slice(prefix);
                    tag.extend_from_slice(&suffix);
                }
                if tag.is_empty() {
                    return Err(self.error("found undefined tag handle"));
                }
            }
        }
        let mut event = Event::new(EventType::Scalar, start_mark);
        event.anchor = anchor;
        event.tag = tag;
        if indentless_sequence && typ == TokenType::BlockEntry {
            self.state = State::IndentlessSequenceEntry;
            event.typ = EventType::SequenceStart;
            return Ok(event);
        }
        if typ == TokenType::Scalar {
            self.state = self.pop_state()?;
            let token = self.take()?;
            event.value = token.value;
            event.style = token.style;
            return Ok(event);
        }
        if typ == TokenType::FlowSequenceStart {
            self.state = State::FlowSequenceFirstEntry;
            event.typ = EventType::SequenceStart;
            return Ok(event);
        }
        if typ == TokenType::FlowMappingStart {
            self.state = State::FlowMappingFirstKey;
            event.typ = EventType::MappingStart;
            return Ok(event);
        }
        if block && typ == TokenType::BlockSequenceStart {
            self.state = State::BlockSequenceFirstEntry;
            event.typ = EventType::SequenceStart;
            return Ok(event);
        }
        if block && typ == TokenType::BlockMappingStart {
            self.state = State::BlockMappingFirstKey;
            event.typ = EventType::MappingStart;
            return Ok(event);
        }
        if event.anchor.is_some() || !event.tag.is_empty() {
            self.state = self.pop_state()?;
            return Ok(event);
        }
        Err(self.error("did not find expected node content"))
    }

    fn parse_block_sequence_entry(&mut self, first: bool) -> Result<Event, String> {
        if first {
            self.peek()?;
            self.take()?;
        }
        let typ = self.peek()?;
        if typ == TokenType::BlockEntry {
            let mark = self.mark();
            self.take()?;
            let next = self.peek()?;
            if next != TokenType::BlockEntry && next != TokenType::BlockEnd {
                self.states.push(State::BlockSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = State::BlockSequenceEntry;
            return Ok(Self::empty_scalar(mark));
        }
        if typ == TokenType::BlockEnd {
            self.state = self.pop_state()?;
            let token = self.take()?;
            return Ok(Event::new(EventType::SequenceEnd, token.mark));
        }
        Err(self.error("did not find expected '-' indicator"))
    }

    fn parse_indentless_sequence_entry(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        if typ == TokenType::BlockEntry {
            let mark = self.mark();
            self.take()?;
            let next = self.peek()?;
            if !matches!(
                next,
                TokenType::BlockEntry | TokenType::Key | TokenType::Value | TokenType::BlockEnd
            ) {
                self.states.push(State::IndentlessSequenceEntry);
                return self.parse_node(true, false);
            }
            self.state = State::IndentlessSequenceEntry;
            return Ok(Self::empty_scalar(mark));
        }
        self.state = self.pop_state()?;
        Ok(Event::new(EventType::SequenceEnd, self.mark()))
    }

    fn parse_block_mapping_key(&mut self, first: bool) -> Result<Event, String> {
        if first {
            self.peek()?;
            self.take()?;
        }
        let typ = self.peek()?;
        if typ == TokenType::Key {
            let mark = self.mark();
            self.take()?;
            let next = self.peek()?;
            if !matches!(next, TokenType::Key | TokenType::Value | TokenType::BlockEnd) {
                self.states.push(State::BlockMappingValue);
                return self.parse_node(true, true);
            }
            self.state = State::BlockMappingValue;
            return Ok(Self::empty_scalar(mark));
        }
        if typ == TokenType::BlockEnd {
            self.state = self.pop_state()?;
            let token = self.take()?;
            return Ok(Event::new(EventType::MappingEnd, token.mark));
        }
        Err(self.error("did not find expected key"))
    }

    fn parse_block_mapping_value(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        if typ == TokenType::Value {
            let mark = self.mark();
            self.take()?;
            let next = self.peek()?;
            if !matches!(next, TokenType::Key | TokenType::Value | TokenType::BlockEnd) {
                self.states.push(State::BlockMappingKey);
                return self.parse_node(true, true);
            }
            self.state = State::BlockMappingKey;
            return Ok(Self::empty_scalar(mark));
        }
        self.state = State::BlockMappingKey;
        Ok(Self::empty_scalar(self.mark()))
    }

    fn parse_flow_sequence_entry(&mut self, first: bool) -> Result<Event, String> {
        if first {
            self.peek()?;
            self.take()?;
        }
        let mut typ = self.peek()?;
        if typ != TokenType::FlowSequenceEnd {
            if !first {
                if typ == TokenType::FlowEntry {
                    self.take()?;
                    typ = self.peek()?;
                } else {
                    return Err(self.error("did not find expected ',' or ']'"));
                }
            }
            if typ == TokenType::Key {
                self.state = State::FlowSequenceEntryMappingKey;
                let token = self.take()?;
                return Ok(Event::new(EventType::MappingStart, token.mark));
            }
            if typ != TokenType::FlowSequenceEnd {
                self.states.push(State::FlowSequenceEntry);
                return self.parse_node(false, false);
            }
        }
        self.state = self.pop_state()?;
        let token = self.take()?;
        Ok(Event::new(EventType::SequenceEnd, token.mark))
    }

    /// Go's `yaml_parser_parse_flow_sequence_entry_mapping_key`, which drops the token after
    /// an empty key even when it is a ',' or ']'.
    fn parse_flow_sequence_entry_mapping_key(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        if !matches!(
            typ,
            TokenType::Value | TokenType::FlowEntry | TokenType::FlowSequenceEnd
        ) {
            self.states.push(State::FlowSequenceEntryMappingValue);
            return self.parse_node(false, false);
        }
        let mark = self.mark();
        self.take()?;
        self.state = State::FlowSequenceEntryMappingValue;
        Ok(Self::empty_scalar(mark))
    }

    fn parse_flow_sequence_entry_mapping_value(&mut self) -> Result<Event, String> {
        let typ = self.peek()?;
        let mark = self.mark();
        if typ == TokenType::Value {
            self.take()?;
            let next = self.peek()?;
            if next != TokenType::FlowEntry && next != TokenType::FlowSequenceEnd {
                self.states.push(State::FlowSequenceEntryMappingEnd);
                return self.parse_node(false, false);
            }
        }
        self.state = State::FlowSequenceEntryMappingEnd;
        Ok(Self::empty_scalar(mark))
    }

    fn parse_flow_sequence_entry_mapping_end(&mut self) -> Result<Event, String> {
        self.peek()?;
        self.state = State::FlowSequenceEntry;
        Ok(Event::new(EventType::MappingEnd, self.mark()))
    }

    fn parse_flow_mapping_key(&mut self, first: bool) -> Result<Event, String> {
        if first {
            self.peek()?;
            self.take()?;
        }
        let mut typ = self.peek()?;
        if typ != TokenType::FlowMappingEnd {
            if !first {
                if typ == TokenType::FlowEntry {
                    self.take()?;
                    typ = self.peek()?;
                } else {
                    return Err(self.error("did not find expected ',' or '}'"));
                }
            }
            if typ == TokenType::Key {
                self.take()?;
                let next = self.peek()?;
                if !matches!(
                    next,
                    TokenType::Value | TokenType::FlowEntry | TokenType::FlowMappingEnd
                ) {
                    self.states.push(State::FlowMappingValue);
                    return self.parse_node(false, false);
                }
                self.state = State::FlowMappingValue;
                return Ok(Self::empty_scalar(self.mark()));
            }
            if typ != TokenType::FlowMappingEnd {
                self.states.push(State::FlowMappingEmptyValue);
                return self.parse_node(false, false);
            }
        }
        self.state = self.pop_state()?;
        let token = self.take()?;
        Ok(Event::new(EventType::MappingEnd, token.mark))
    }

    fn parse_flow_mapping_value(&mut self, empty: bool) -> Result<Event, String> {
        let typ = self.peek()?;
        let mark = self.mark();
        if empty {
            self.state = State::FlowMappingKey;
            return Ok(Self::empty_scalar(mark));
        }
        if typ == TokenType::Value {
            self.take()?;
            let next = self.peek()?;
            if next != TokenType::FlowEntry && next != TokenType::FlowMappingEnd {
                self.states.push(State::FlowMappingKey);
                return self.parse_node(false, false);
            }
        }
        self.state = State::FlowMappingKey;
        Ok(Self::empty_scalar(mark))
    }
}
