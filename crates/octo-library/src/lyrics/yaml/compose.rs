//! Port of the node builder in gopkg.in/yaml.v3 v3.0.1 `decode.go` (its `parser` type): events
//! become an arena of nodes, an anchor is recorded when its node opens, and an alias points at
//! the latest node with that anchor. Collections are built with an explicit stack, so the
//! nesting depth yaml.v3 allows cannot overflow the Rust stack. Comments are not kept.

use std::collections::HashMap;

use super::parser::{Event, EventType, Parser};
use super::resolve::{MAP_TAG, MERGE_TAG, SEQ_TAG, STR_TAG, resolve, short_tag};
use super::scanner::ScalarStyle;

pub(super) type NodeId = usize;

/// Go's `yaml.Kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Document,
    Sequence,
    Mapping,
    Scalar,
    Alias,
}

/// Go's `yaml.Style` bits.
const TAGGED_STYLE: u32 = 1;
pub(super) const DOUBLE_QUOTED_STYLE: u32 = 1 << 1;
pub(super) const SINGLE_QUOTED_STYLE: u32 = 1 << 2;
pub(super) const LITERAL_STYLE: u32 = 1 << 3;
pub(super) const FOLDED_STYLE: u32 = 1 << 4;

/// Go's `yaml.Node`, with the fields the decoder reads.
#[derive(Debug, Clone)]
pub(super) struct Node {
    pub(super) kind: Kind,
    pub(super) style: u32,
    pub(super) tag: Vec<u8>,
    pub(super) value: Vec<u8>,
    pub(super) alias: Option<NodeId>,
    pub(super) content: Vec<NodeId>,
    /// One-based line, for error messages.
    pub(super) line: i64,
}

/// Go's decode.go `parser`.
pub(super) struct Composer<'a> {
    parser: Parser<'a>,
    event: Option<Event>,
    anchors: HashMap<Vec<u8>, NodeId>,
    nodes: Vec<Node>,
    done_init: bool,
}

impl<'a> Composer<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        Composer {
            parser: Parser::new(input),
            event: None,
            anchors: HashMap::new(),
            nodes: Vec::new(),
            done_init: false,
        }
    }

    pub(super) fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    /// Go's `(*parser).parse` as `Decoder.Decode` calls it: the first document, or `None` when
    /// the stream holds none.
    pub(super) fn parse(&mut self) -> Result<Option<NodeId>, String> {
        if !self.done_init {
            self.take_event(EventType::StreamStart)?;
            self.done_init = true;
        }
        match self.peek()? {
            EventType::DocumentStart => self.document().map(Some),
            EventType::StreamEnd => Ok(None),
            _ => self.node_tree().map(Some),
        }
    }

    /// Go's `(*parser).peek`.
    fn peek(&mut self) -> Result<EventType, String> {
        if let Some(event) = &self.event {
            return Ok(event.typ);
        }
        let event = self.parser.parse()?;
        let typ = event.typ;
        self.event = Some(event);
        Ok(typ)
    }

    /// Go's `(*parser).expect`, handing the event over.
    fn take_event(&mut self, expected: EventType) -> Result<Event, String> {
        let event = match self.event.take() {
            Some(event) => event,
            None => self.parser.parse()?,
        };
        if event.typ == EventType::StreamEnd {
            return Err("yaml: attempted to go past the end of stream; corrupted value?".to_string());
        }
        if event.typ != expected {
            return Err(format!(
                "yaml: expected {expected:?} event but got {:?}",
                event.typ
            ));
        }
        Ok(event)
    }

    /// Go's `(*parser).node`: an explicit tag other than `!` is shortened and marks the node
    /// tagged; otherwise the default tag applies, or a scalar's resolved tag.
    fn node(kind: Kind, default_tag: &[u8], tag: &[u8], value: Vec<u8>, line: i64) -> Result<Node, String> {
        let (tag, style) = if !tag.is_empty() && tag != b"!" {
            (short_tag(tag), TAGGED_STYLE)
        } else if !default_tag.is_empty() {
            (default_tag.to_vec(), 0)
        } else if kind == Kind::Scalar {
            (resolve(b"", &value)?.0, 0)
        } else {
            (Vec::new(), 0)
        };
        Ok(Node {
            kind,
            style,
            tag,
            value,
            alias: None,
            content: Vec::new(),
            line: line + 1,
        })
    }

    fn push(&mut self, node: Node) -> NodeId {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    /// Go's `(*parser).anchor`.
    fn anchor(&mut self, id: NodeId, anchor: Option<Vec<u8>>) {
        if let Some(name) = anchor {
            self.anchors.insert(name, id);
        }
    }

    /// Go's `(*parser).document`.
    fn document(&mut self) -> Result<NodeId, String> {
        let event = self.take_event(EventType::DocumentStart)?;
        let doc = Self::node(Kind::Document, b"", b"", Vec::new(), event.line)?;
        let doc = self.push(doc);
        let child = self.node_tree()?;
        self.nodes[doc].content.push(child);
        self.peek()?;
        self.take_event(EventType::DocumentEnd)?;
        Ok(doc)
    }

    /// Go's `(*parser).parse` below the document: one node with everything inside it. A
    /// collection's children are appended as each is finished, as `parseChild` does.
    fn node_tree(&mut self) -> Result<NodeId, String> {
        let mut open: Vec<NodeId> = Vec::new();
        loop {
            let typ = self.peek()?;
            if let Some(&top) = open.last() {
                let node = &self.nodes[top];
                let end = if node.kind == Kind::Sequence {
                    EventType::SequenceEnd
                } else {
                    EventType::MappingEnd
                };
                // A mapping waiting for a value still parses one, as `(*parser).mapping` does.
                let waiting = node.kind == Kind::Mapping && !node.content.len().is_multiple_of(2);
                if typ == end && !waiting {
                    self.take_event(end)?;
                    open.pop();
                    match open.last() {
                        Some(&parent) => {
                            self.nodes[parent].content.push(top);
                            continue;
                        }
                        None => return Ok(top),
                    }
                }
            }
            let id = match typ {
                EventType::Scalar => self.scalar()?,
                EventType::Alias => self.alias()?,
                EventType::SequenceStart => {
                    let id = self.collection(Kind::Sequence, EventType::SequenceStart, SEQ_TAG)?;
                    open.push(id);
                    continue;
                }
                EventType::MappingStart => {
                    let id = self.collection(Kind::Mapping, EventType::MappingStart, MAP_TAG)?;
                    open.push(id);
                    continue;
                }
                other => {
                    return Err(format!(
                        "yaml: internal error: attempted to parse unknown event: {other:?}"
                    ));
                }
            };
            match open.last() {
                Some(&parent) => self.nodes[parent].content.push(id),
                None => return Ok(id),
            }
        }
    }

    /// Go's `(*parser).scalar`.
    fn scalar(&mut self) -> Result<NodeId, String> {
        let event = self.take_event(EventType::Scalar)?;
        let style = match event.style {
            ScalarStyle::DoubleQuoted => DOUBLE_QUOTED_STYLE,
            ScalarStyle::SingleQuoted => SINGLE_QUOTED_STYLE,
            ScalarStyle::Literal => LITERAL_STYLE,
            ScalarStyle::Folded => FOLDED_STYLE,
            ScalarStyle::Plain => 0,
        };
        let default_tag: &[u8] = if style != 0 {
            STR_TAG
        } else if event.value == b"<<" {
            MERGE_TAG
        } else {
            b""
        };
        let mut node = Self::node(Kind::Scalar, default_tag, &event.tag, event.value, event.line)?;
        node.style |= style;
        let id = self.push(node);
        self.anchor(id, event.anchor);
        Ok(id)
    }

    /// Go's `(*parser).alias`.
    fn alias(&mut self) -> Result<NodeId, String> {
        let event = self.take_event(EventType::Alias)?;
        let name = event.anchor.unwrap_or_default();
        let Some(&target) = self.anchors.get(&name) else {
            return Err(format!(
                "yaml: unknown anchor '{}' referenced",
                String::from_utf8_lossy(&name)
            ));
        };
        let mut node = Self::node(Kind::Alias, b"", b"", name, event.line)?;
        node.alias = Some(target);
        Ok(self.push(node))
    }

    /// The opening half of Go's `(*parser).sequence` and `(*parser).mapping`.
    fn collection(&mut self, kind: Kind, typ: EventType, default_tag: &[u8]) -> Result<NodeId, String> {
        let event = self.take_event(typ)?;
        let node = Self::node(kind, default_tag, &event.tag, Vec::new(), event.line)?;
        let id = self.push(node);
        self.anchor(id, event.anchor);
        Ok(id)
    }
}
