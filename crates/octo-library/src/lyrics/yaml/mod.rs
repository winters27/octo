//! Port of gopkg.in/yaml.v3 v3.0.1 as Navidrome's `parseLyricsfile` calls it: a `Decoder` over
//! `bytes.NewReader(contents)` with `KnownFields(false)` and one `Decode` into
//! `lyricsfileDocument`. Only the first document is read, and any error yaml.v3 returns (or any
//! panic it would raise) makes the decode fail.

mod compose;
mod decode;
mod parser;
mod resolve;
mod scanner;
#[cfg(test)]
mod tests;

/// Go's `lyricsfileDocument`. Strings are Go string bytes: valid UTF-8 except where a
/// `!!binary` value decodes to other bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Document {
    pub(super) version: Vec<u8>,
    pub(super) metadata: Metadata,
    pub(super) lines: Vec<LineEntry>,
    pub(super) plain: Vec<u8>,
}

/// Go's `lyricsfileMetadata`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Metadata {
    pub(super) title: Vec<u8>,
    pub(super) artist: Vec<u8>,
    pub(super) album: Vec<u8>,
    pub(super) duration_ms: i64,
    pub(super) offset_ms: i64,
    pub(super) language: Vec<u8>,
    pub(super) instrumental: bool,
}

/// Go's `lyricsfileLineEntry`; `end_ms` is Go's `*int64`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LineEntry {
    pub(super) text: Vec<u8>,
    pub(super) start_ms: i64,
    pub(super) end_ms: Option<i64>,
    pub(super) words: Vec<WordEntry>,
}

/// Go's `lyricsfileWordEntry`; `end_ms` is Go's `*int64`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WordEntry {
    pub(super) text: Vec<u8>,
    pub(super) start_ms: i64,
    pub(super) end_ms: Option<i64>,
}

/// Go's `yaml.NewDecoder(bytes.NewReader(input))`, `KnownFields(false)` and `Decode(&doc)`.
/// An input with no document gives Go's `io.EOF` error.
pub(super) fn decode_lyricsfile(input: &str) -> Result<Document, String> {
    let mut composer = compose::Composer::new(input.as_bytes());
    let Some(root) = composer.parse()? else {
        return Err("EOF".to_string());
    };
    let mut doc = Document::default();
    decode::decode(composer.nodes(), root, &mut doc)?;
    Ok(doc)
}
