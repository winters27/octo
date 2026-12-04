//! Port of the decoder in gopkg.in/yaml.v3 v3.0.1 `decode.go` (its `decoder` type) for the one
//! value Navidrome decodes into, a `lyricsfileDocument`. Go's reflection becomes `Target`: one
//! variant per field type the document holds, plus the `interface{}` a merging mapping's keys
//! decode into. Type errors are gathered and fail the decode at the end, as yaml.v3's
//! `TypeError` does; every other yaml.v3 failure, and every runtime panic its decoder can raise
//! on this value, fails it at once.
//!
//! Merges are the one place yaml.v3 recurses as deep as the input goes (a merge source may
//! merge again). Their sources wait on an explicit stack, taken in the order yaml.v3's
//! recursion takes them, so the decode counts and the merged field set match it step by step
//! while the Rust stack stays shallow.

use std::collections::HashSet;

use super::compose::{
    DOUBLE_QUOTED_STYLE, FOLDED_STYLE, Kind, LITERAL_STYLE, Node, NodeId, SINGLE_QUOTED_STYLE,
};
use super::resolve::{
    BINARY_TAG, MAP_TAG, MERGE_TAG, NULL_TAG, Resolved, SEQ_TAG, STR_TAG, base64_std_decode, resolve,
    short_tag,
};
use super::{Document, LineEntry, Metadata, WordEntry};
use crate::lyrics::go::float_to_int;

/// Go's `alias_ratio_range_low`.
const ALIAS_RATIO_RANGE_LOW: i64 = 400_000;
/// Go's `alias_ratio_range_high`.
const ALIAS_RATIO_RANGE_HIGH: i64 = 4_000_000;

/// Go's `failWantMap` message.
const WANT_MAP: &str = "yaml: map merge requires map or sequence of maps as the value";
/// The runtime panic Go raises when a merging mapping's key is a mapping or a sequence.
const UNHASHABLE_KEY: &str = "runtime error: hash of unhashable type";

/// A settable Go value of one of the document's field types.
enum Target<'t> {
    /// `string`.
    Str(&'t mut Vec<u8>),
    /// `int64`.
    Int(&'t mut i64),
    /// `*int64`.
    OptInt(&'t mut Option<i64>),
    /// `bool`.
    Bool(&'t mut bool),
    /// One of the document's structs.
    Struct(&'t mut dyn Fields),
    /// `[]lyricsfileLineEntry`.
    Lines(&'t mut Vec<LineEntry>),
    /// `[]lyricsfileWordEntry`.
    Words(&'t mut Vec<WordEntry>),
    /// The `interface{}` a merging mapping's keys decode into. Only a string is kept: only a
    /// string can match a field name.
    Key(&'t mut Option<Vec<u8>>),
}

impl Target<'_> {
    /// Go's `out.Type()`, for error messages.
    fn type_name(&self) -> &'static str {
        match self {
            Target::Str(_) => "string",
            Target::Int(_) => "int64",
            Target::OptInt(_) => "*int64",
            Target::Bool(_) => "bool",
            Target::Struct(fields) => fields.type_name(),
            Target::Lines(_) => "[]model.lyricsfileLineEntry",
            Target::Words(_) => "[]model.lyricsfileWordEntry",
            Target::Key(_) => "interface {}",
        }
    }
}

/// yaml.v3's `getStructInfo` for a document struct: each field by its `yaml` tag name, with
/// its index for the "already set" check.
trait Fields {
    /// Go's `reflect.Type` name, for error messages.
    fn type_name(&self) -> &'static str;
    /// The field named `name`, if the struct has one.
    fn field(&mut self, name: &[u8]) -> Option<(usize, Target<'_>)>;
}

impl Fields for Document {
    fn type_name(&self) -> &'static str {
        "model.lyricsfileDocument"
    }

    fn field(&mut self, name: &[u8]) -> Option<(usize, Target<'_>)> {
        Some(match name {
            b"version" => (0, Target::Str(&mut self.version)),
            b"metadata" => (1, Target::Struct(&mut self.metadata)),
            b"lines" => (2, Target::Lines(&mut self.lines)),
            b"plain" => (3, Target::Str(&mut self.plain)),
            _ => return None,
        })
    }
}

impl Fields for Metadata {
    fn type_name(&self) -> &'static str {
        "model.lyricsfileMetadata"
    }

    fn field(&mut self, name: &[u8]) -> Option<(usize, Target<'_>)> {
        Some(match name {
            b"title" => (0, Target::Str(&mut self.title)),
            b"artist" => (1, Target::Str(&mut self.artist)),
            b"album" => (2, Target::Str(&mut self.album)),
            b"duration_ms" => (3, Target::Int(&mut self.duration_ms)),
            b"offset_ms" => (4, Target::Int(&mut self.offset_ms)),
            b"language" => (5, Target::Str(&mut self.language)),
            b"instrumental" => (6, Target::Bool(&mut self.instrumental)),
            _ => return None,
        })
    }
}

impl Fields for LineEntry {
    fn type_name(&self) -> &'static str {
        "model.lyricsfileLineEntry"
    }

    fn field(&mut self, name: &[u8]) -> Option<(usize, Target<'_>)> {
        Some(match name {
            b"text" => (0, Target::Str(&mut self.text)),
            b"start_ms" => (1, Target::Int(&mut self.start_ms)),
            b"end_ms" => (2, Target::OptInt(&mut self.end_ms)),
            b"words" => (3, Target::Words(&mut self.words)),
            _ => return None,
        })
    }
}

impl Fields for WordEntry {
    fn type_name(&self) -> &'static str {
        "model.lyricsfileWordEntry"
    }

    fn field(&mut self, name: &[u8]) -> Option<(usize, Target<'_>)> {
        Some(match name {
            b"text" => (0, Target::Str(&mut self.text)),
            b"start_ms" => (1, Target::Int(&mut self.start_ms)),
            b"end_ms" => (2, Target::OptInt(&mut self.end_ms)),
            _ => return None,
        })
    }
}

/// One step of a merge: decode a source into the struct, or end an alias that led to one.
enum MergeStep {
    Source(NodeId),
    LeaveAlias(NodeId),
}

/// Go's `decoder`.
struct Decoder<'n> {
    nodes: &'n [Node],
    aliases: HashSet<NodeId>,
    terrors: Vec<String>,
    decode_count: i64,
    alias_count: i64,
    alias_depth: i64,
    merged_fields: Option<HashSet<Vec<u8>>>,
}

/// Go's `Decoder.Decode` from the parsed document node on.
pub(super) fn decode(nodes: &[Node], root: NodeId, doc: &mut Document) -> Result<(), String> {
    let mut decoder = Decoder {
        nodes,
        aliases: HashSet::new(),
        terrors: Vec::new(),
        decode_count: 0,
        alias_count: 0,
        alias_depth: 0,
        merged_fields: None,
    };
    decoder.unmarshal(root, Target::Struct(doc))?;
    if decoder.terrors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "yaml: unmarshal errors:\n  {}",
            decoder.terrors.join("\n  ")
        ))
    }
}

/// Go's `allowedAliasRatio`.
fn allowed_alias_ratio(decode_count: i64) -> f64 {
    if decode_count <= ALIAS_RATIO_RANGE_LOW {
        0.99
    } else if decode_count >= ALIAS_RATIO_RANGE_HIGH {
        0.10
    } else {
        0.99 - 0.89
            * ((decode_count - ALIAS_RATIO_RANGE_LOW) as f64
                / (ALIAS_RATIO_RANGE_HIGH - ALIAS_RATIO_RANGE_LOW) as f64)
    }
}

/// Go's `Node.indicatedString`.
fn indicated_string(node: &Node) -> bool {
    node.kind == Kind::Scalar
        && (short_tag(&node.tag) == STR_TAG
            || ((node.tag.is_empty() || node.tag == b"!")
                && node.style & (SINGLE_QUOTED_STYLE | DOUBLE_QUOTED_STYLE | LITERAL_STYLE | FOLDED_STYLE)
                    != 0))
}

/// Go's `isMerge`.
fn is_merge(node: &Node) -> bool {
    node.kind == Kind::Scalar
        && node.value == b"<<"
        && (node.tag.is_empty() || node.tag == b"!" || short_tag(&node.tag) == MERGE_TAG)
}

/// Go's `decoder.null`: pointers, interfaces and slices are cleared; other values are not set.
fn null(out: Target<'_>) -> bool {
    match out {
        Target::OptInt(slot) => *slot = None,
        Target::Key(slot) => *slot = None,
        Target::Lines(slot) => slot.clear(),
        Target::Words(slot) => slot.clear(),
        Target::Str(_) | Target::Int(_) | Target::Bool(_) | Target::Struct(_) => return false,
    }
    true
}

impl<'n> Decoder<'n> {
    fn node(&self, id: NodeId) -> &'n Node {
        let nodes: &'n [Node] = self.nodes;
        &nodes[id]
    }

    /// The counting at the top of Go's `unmarshal`, with its excessive aliasing check.
    fn count_decode(&mut self) -> Result<(), String> {
        self.decode_count += 1;
        if self.alias_depth > 0 {
            self.alias_count += 1;
        }
        if self.alias_count > 100
            && self.decode_count > 1000
            && self.alias_count as f64 / self.decode_count as f64 > allowed_alias_ratio(self.decode_count)
        {
            return Err("yaml: document contains excessive aliasing".to_string());
        }
        Ok(())
    }

    /// Go's `unmarshal`.
    fn unmarshal(&mut self, id: NodeId, out: Target<'_>) -> Result<bool, String> {
        self.count_decode()?;
        let node = self.node(id);
        match node.kind {
            Kind::Document => self.document(node, out),
            Kind::Alias => self.alias(id, node, out),
            Kind::Scalar => {
                let out = self.prepare(node, out);
                self.scalar(node, out)
            }
            Kind::Mapping => {
                let out = self.prepare(node, out);
                self.mapping(node, out)
            }
            Kind::Sequence => {
                let out = self.prepare(node, out);
                self.sequence(node, out)
            }
        }
    }

    /// Go's `Node.ShortTag`.
    fn short_tag_of(&self, node: &Node) -> Vec<u8> {
        if indicated_string(node) {
            return STR_TAG.to_vec();
        }
        if node.tag.is_empty() || node.tag == b"!" {
            return match node.kind {
                Kind::Mapping => MAP_TAG.to_vec(),
                Kind::Sequence => SEQ_TAG.to_vec(),
                Kind::Alias => node
                    .alias
                    .map(|target| self.short_tag_of(self.node(target)))
                    .unwrap_or_default(),
                Kind::Scalar => resolve(b"", &node.value).map(|(tag, _)| tag).unwrap_or_default(),
                Kind::Document => Vec::new(),
            };
        }
        short_tag(&node.tag)
    }

    /// Go's `prepare`: a `*int64` gets its value allocated unless the node is a null.
    fn prepare<'t>(&self, node: &Node, out: Target<'t>) -> Target<'t> {
        match out {
            Target::OptInt(slot) if self.short_tag_of(node) != NULL_TAG => Target::Int(slot.get_or_insert(0)),
            other => other,
        }
    }

    /// Go's `terror`.
    fn terror(&mut self, node: &Node, tag: &[u8], into: &str) {
        let tag = if node.tag.is_empty() { tag } else { &node.tag };
        let value = if tag == SEQ_TAG || tag == MAP_TAG {
            String::new()
        } else if node.value.len() > 10 {
            format!(" `{}...`", String::from_utf8_lossy(&node.value[..7]))
        } else {
            format!(" `{}`", String::from_utf8_lossy(&node.value))
        };
        self.terrors.push(format!(
            "line {}: cannot unmarshal {}{} into {}",
            node.line,
            String::from_utf8_lossy(&short_tag(tag)),
            value,
            into
        ));
    }

    /// Go's `document`.
    fn document(&mut self, node: &Node, out: Target<'_>) -> Result<bool, String> {
        match node.content.as_slice() {
            [child] => {
                self.unmarshal(*child, out)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// The start of Go's `alias`: an alias already being decoded fails, and the target is
    /// decoded one alias deeper.
    fn enter_alias(&mut self, id: NodeId, node: &Node) -> Result<NodeId, String> {
        if !self.aliases.insert(id) {
            return Err(format!(
                "yaml: anchor '{}' value contains itself",
                String::from_utf8_lossy(&node.value)
            ));
        }
        self.alias_depth += 1;
        Ok(node
            .alias
            .expect("the node builder links every alias to its anchor"))
    }

    /// The end of Go's `alias`.
    fn leave_alias(&mut self, id: NodeId) {
        self.alias_depth -= 1;
        self.aliases.remove(&id);
    }

    /// Go's `alias`.
    fn alias(&mut self, id: NodeId, node: &Node, out: Target<'_>) -> Result<bool, String> {
        let target = self.enter_alias(id, node)?;
        let good = self.unmarshal(target, out)?;
        self.leave_alias(id);
        Ok(good)
    }

    /// Go's `scalar`.
    fn scalar(&mut self, node: &Node, out: Target<'_>) -> Result<bool, String> {
        let (tag, resolved) = if indicated_string(node) {
            (STR_TAG.to_vec(), Resolved::Str(node.value.clone()))
        } else {
            let (tag, resolved) = resolve(&node.tag, &node.value)?;
            if tag == BINARY_TAG {
                let data = base64_std_decode(&node.value)
                    .ok_or_else(|| "yaml: !!binary value contains invalid base64 data".to_string())?;
                (tag, Resolved::Str(data))
            } else {
                (tag, resolved)
            }
        };
        let into = out.type_name();
        let good = match (out, resolved) {
            (out, Resolved::Nil) => return Ok(null(out)),
            (Target::OptInt(_), _) => {
                return Err("yaml internal error: please report the issue".to_string());
            }
            (Target::Str(slot), Resolved::Str(text)) => {
                *slot = text;
                true
            }
            (Target::Str(slot), _) => {
                *slot = node.value.clone();
                true
            }
            (Target::Key(slot), Resolved::Str(text)) => {
                *slot = Some(text);
                true
            }
            (Target::Key(slot), _) => {
                *slot = None;
                true
            }
            (Target::Int(slot), Resolved::Int(value)) => {
                *slot = value;
                true
            }
            (Target::Int(slot), Resolved::Uint(value)) => match i64::try_from(value) {
                Ok(value) => {
                    *slot = value;
                    true
                }
                Err(_) => false,
            },
            (Target::Int(slot), Resolved::Float(value)) if value <= i64::MAX as f64 => {
                *slot = float_to_int(value);
                true
            }
            (Target::Bool(slot), Resolved::Bool(value)) => {
                *slot = value;
                true
            }
            (Target::Bool(slot), Resolved::Str(text)) => match text.as_slice() {
                b"y" | b"Y" | b"yes" | b"Yes" | b"YES" | b"on" | b"On" | b"ON" => {
                    *slot = true;
                    true
                }
                b"n" | b"N" | b"no" | b"No" | b"NO" | b"off" | b"Off" | b"OFF" => {
                    *slot = false;
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if !good {
            self.terror(node, &tag, into);
        }
        Ok(good)
    }

    /// The `uniqueKeys` check at the top of Go's `mapping`: false when two keys of the same
    /// kind have the same value (every collection key has the empty value).
    fn unique_keys(&mut self, node: &Node) -> bool {
        let before = self.terrors.len();
        let keys: Vec<&'n Node> = node.content.iter().step_by(2).map(|&id| self.node(id)).collect();
        for (index, first) in keys.iter().enumerate() {
            for later in &keys[index + 1..] {
                if first.kind == later.kind && first.value == later.value {
                    self.terrors.push(format!(
                        "line {}: mapping key {:?} already defined at line {}",
                        later.line,
                        String::from_utf8_lossy(&later.value),
                        first.line
                    ));
                }
            }
        }
        self.terrors.len() == before
    }

    /// Go's `mapping`. A merging mapping's collection key decodes into `interface{}` as a Go
    /// map or slice, which Go then fails to hash, so it fails here.
    fn mapping(&mut self, node: &Node, out: Target<'_>) -> Result<bool, String> {
        if !self.unique_keys(node) {
            return Ok(false);
        }
        match out {
            Target::Struct(fields) => {
                if let Some(merge_id) = self.struct_keys(node, &mut *fields)? {
                    self.merge(node, merge_id, fields)?;
                }
                Ok(true)
            }
            Target::Key(_) => Err(UNHASHABLE_KEY.to_string()),
            other => {
                self.terror(node, MAP_TAG, other.type_name());
                Ok(false)
            }
        }
    }

    /// The key loop of Go's `mappingStruct`: each field is decoded once, a key a merge has
    /// already seen is skipped, unknown keys are ignored, and the merge value is handed back
    /// for `merge`.
    fn struct_keys(&mut self, node: &Node, fields: &mut dyn Fields) -> Result<Option<NodeId>, String> {
        let mut merged = self.merged_fields.take();
        let type_name = fields.type_name();
        let mut merge_node = None;
        let mut done = 0_u32;
        for pair in node.content.as_chunks::<2>().0 {
            let (key_id, value_id) = (pair[0], pair[1]);
            let key = self.node(key_id);
            if is_merge(key) {
                merge_node = Some(value_id);
                continue;
            }
            let mut name = Vec::new();
            if !self.unmarshal(key_id, Target::Str(&mut name))? {
                continue;
            }
            if let Some(seen) = merged.as_mut()
                && !seen.insert(name.clone())
            {
                continue;
            }
            let Some((index, target)) = fields.field(&name) else {
                continue;
            };
            let bit = 1_u32 << index;
            if done & bit != 0 {
                self.terrors.push(format!(
                    "line {}: field {} already set in type {}",
                    key.line,
                    String::from_utf8_lossy(&name),
                    type_name
                ));
                continue;
            }
            done |= bit;
            self.unmarshal(value_id, target)?;
        }
        self.merged_fields = merged;
        Ok(merge_node)
    }

    /// Go's `merge`. The parent's keys are seen first, then each source in order; a source's
    /// own merge is taken before the next source, as yaml.v3's recursion takes it.
    fn merge(&mut self, parent: &Node, merge_id: NodeId, fields: &mut dyn Fields) -> Result<(), String> {
        let created = self.merged_fields.is_none();
        if created {
            self.merged_fields = Some(HashSet::new());
            for pair in parent.content.as_chunks::<2>().0 {
                let mut key = None;
                if self.unmarshal(pair[0], Target::Key(&mut key))?
                    && let Some(name) = key
                    && let Some(seen) = self.merged_fields.as_mut()
                {
                    seen.insert(name);
                }
            }
        }
        let mut steps = Vec::new();
        self.push_merge_sources(merge_id, &mut steps)?;
        while let Some(step) = steps.pop() {
            match step {
                MergeStep::LeaveAlias(id) => self.leave_alias(id),
                MergeStep::Source(id) => {
                    self.count_decode()?;
                    let node = self.node(id);
                    if node.kind == Kind::Alias {
                        let target = self.enter_alias(id, node)?;
                        steps.push(MergeStep::LeaveAlias(id));
                        steps.push(MergeStep::Source(target));
                    } else if self.unique_keys(node)
                        && let Some(nested) = self.struct_keys(node, &mut *fields)?
                    {
                        self.push_merge_sources(nested, &mut steps)?;
                    }
                }
            }
        }
        if created {
            self.merged_fields = None;
        }
        Ok(())
    }

    /// The shape checks of Go's `merge`: a mapping, an alias of one, or a sequence of those.
    /// The sources are pushed so the first is taken first.
    fn push_merge_sources(&self, merge_id: NodeId, steps: &mut Vec<MergeStep>) -> Result<(), String> {
        let merge = self.node(merge_id);
        match merge.kind {
            Kind::Mapping => steps.push(MergeStep::Source(merge_id)),
            Kind::Alias => {
                self.want_mapping_alias(merge)?;
                steps.push(MergeStep::Source(merge_id));
            }
            Kind::Sequence => {
                for &item in &merge.content {
                    let node = self.node(item);
                    if node.kind == Kind::Alias {
                        self.want_mapping_alias(node)?;
                    } else if node.kind != Kind::Mapping {
                        return Err(WANT_MAP.to_string());
                    }
                }
                steps.extend(merge.content.iter().rev().map(|&item| MergeStep::Source(item)));
            }
            Kind::Document | Kind::Scalar => return Err(WANT_MAP.to_string()),
        }
        Ok(())
    }

    fn want_mapping_alias(&self, node: &Node) -> Result<(), String> {
        match node.alias {
            Some(target) if self.node(target).kind != Kind::Mapping => Err(WANT_MAP.to_string()),
            _ => Ok(()),
        }
    }

    /// Go's `sequence`: elements that do not decode (a null, for one) are dropped.
    fn sequence(&mut self, node: &Node, out: Target<'_>) -> Result<bool, String> {
        match out {
            Target::Lines(slot) => {
                let mut lines = Vec::with_capacity(node.content.len());
                for &child in &node.content {
                    let mut line = LineEntry::default();
                    if self.unmarshal(child, Target::Struct(&mut line))? {
                        lines.push(line);
                    }
                }
                *slot = lines;
                Ok(true)
            }
            Target::Words(slot) => {
                let mut words = Vec::with_capacity(node.content.len());
                for &child in &node.content {
                    let mut word = WordEntry::default();
                    if self.unmarshal(child, Target::Struct(&mut word))? {
                        words.push(word);
                    }
                }
                *slot = words;
                Ok(true)
            }
            Target::Key(_) => Err(UNHASHABLE_KEY.to_string()),
            other => {
                self.terror(node, SEQ_TAG, other.type_name());
                Ok(false)
            }
        }
    }
}
