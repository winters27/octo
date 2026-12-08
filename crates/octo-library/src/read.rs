//! What the scanner calls to read a file and turn the read into facts: the extractor, which reads
//! tags and audio properties, and the deriver, which applies Navidrome's mappings and rules.

use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::facts::{AlbumFacts, SongFacts};
use crate::path::LibPath;
use crate::rules::{LibraryRules, NavidromeSettings};

/// A file handle the extractor reads through.
pub trait ReadSeek: Read + Seek + Send {}

impl<T: Read + Seek + Send + ?Sized> ReadSeek for T {}

/// The containers whose reader version is kept apart, so a fix to one re-reads only its files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    Mpeg,
    Mp4,
    Flac,
    Ogg,
    Asf,
    Wav,
    Aiff,
    Ape,
    WavPack,
    Dsf,
    Matroska,
    Other,
}

impl Container {
    pub const ALL: [Container; 12] = [
        Container::Mpeg,
        Container::Mp4,
        Container::Flac,
        Container::Ogg,
        Container::Asf,
        Container::Wav,
        Container::Aiff,
        Container::Ape,
        Container::WavPack,
        Container::Dsf,
        Container::Matroska,
        Container::Other,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Container::Mpeg => "mpeg",
            Container::Mp4 => "mp4",
            Container::Flac => "flac",
            Container::Ogg => "ogg",
            Container::Asf => "asf",
            Container::Wav => "wav",
            Container::Aiff => "aiff",
            Container::Ape => "ape",
            Container::WavPack => "wavpack",
            Container::Dsf => "dsf",
            Container::Matroska => "matroska",
            Container::Other => "other",
        }
    }
}

/// Which reader produced a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtractSource {
    Rust,
    Ffprobe,
}

impl ExtractSource {
    pub fn name(self) -> &'static str {
        match self {
            ExtractSource::Rust => "rust",
            ExtractSource::Ffprobe => "ffprobe",
        }
    }
}

/// The key a row stores for the reader that read it: a change re-reads the file.
pub fn extract_key(container: Container, version: u32) -> String {
    format!("{}:{version}", container.name())
}

/// Whether a failed read is retried at the next pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    /// Stored; retried only when the file's size, times or the extract key change.
    Permanent,
    /// Previous facts kept; retried at the next pass.
    Transient,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct ReadError {
    pub class: ErrorClass,
    pub reason: String,
    /// The parse ran past its deadline: retried once by a re-read before it is stored.
    pub parse_deadline: bool,
}

impl ReadError {
    pub fn permanent(reason: impl Into<String>) -> ReadError {
        ReadError {
            class: ErrorClass::Permanent,
            reason: reason.into(),
            parse_deadline: false,
        }
    }

    pub fn transient(reason: impl Into<String>) -> ReadError {
        ReadError {
            class: ErrorClass::Transient,
            reason: reason.into(),
            parse_deadline: false,
        }
    }

    pub fn deadline() -> ReadError {
        ReadError {
            class: ErrorClass::Permanent,
            reason: "the parse ran past its deadline".to_owned(),
            parse_deadline: true,
        }
    }
}

/// A parse's deadline, set by the watchdog that times it; the read stops at its next check.
#[derive(Clone, Debug, Default)]
pub struct ParseBudget {
    expired: Arc<AtomicBool>,
}

impl ParseBudget {
    pub fn new() -> ParseBudget {
        ParseBudget::default()
    }

    pub fn expire(&self) {
        self.expired.store(true, Ordering::Release);
    }

    pub fn expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }

    pub fn check(&self) -> Result<(), ReadError> {
        if self.expired() {
            Err(ReadError::deadline())
        } else {
            Ok(())
        }
    }
}

/// The most text a song's stored read may hold; lyrics and pictures are kept out of it.
pub const RAW_CAP_BYTES: usize = 1 << 20;

/// A file's audio properties as read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioProperties {
    pub duration_ms: i64,
    pub bit_rate: i64,
    pub sample_rate: i64,
    pub bit_depth: Option<i64>,
    pub channels: i64,
    pub codec: String,
}

/// Bytes hashed at each end of an embedded picture.
pub const PICTURE_EDGE_BYTES: usize = 4096;

/// One embedded picture as cover versions see it: its byte length and a hash of its first and
/// last [`PICTURE_EDGE_BYTES`]. A reader that seeks past the picture and reads its two ends marks
/// it the same as a reader that holds it whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureMark {
    pub len: u64,
    pub edges: u64,
}

impl PictureMark {
    /// The mark of a picture of `len` bytes whose two ends were read.
    pub fn from_edges(len: u64, head: &[u8], tail: &[u8]) -> PictureMark {
        let mut hasher = Sha256::new();
        hasher.update((head.len() as u64).to_be_bytes());
        hasher.update(head);
        hasher.update(tail);
        let digest = hasher.finalize();
        let mut first = [0u8; 8];
        first.copy_from_slice(&digest[..8]);
        PictureMark {
            len,
            edges: u64::from_be_bytes(first),
        }
    }

    /// The mark of a picture held whole.
    pub fn of(bytes: &[u8]) -> PictureMark {
        let head = &bytes[..bytes.len().min(PICTURE_EDGE_BYTES)];
        let tail = &bytes[bytes.len().saturating_sub(PICTURE_EDGE_BYTES)..];
        PictureMark::from_edges(bytes.len() as u64, head, tail)
    }
}

/// What the extractor read from one file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawRead {
    pub container: Container,
    pub source: ExtractSource,
    /// Every tag the file holds, keyed as TagLib gives them (not lowercased), values in file
    /// order; raw tags are kept under `extract::RAW_PREFIX`.
    pub tags: BTreeMap<String, Vec<String>>,
    pub audio: AudioProperties,
    pub has_picture: bool,
    /// Lyrics tags, kept apart from `tags` and stored in their own column.
    #[serde(skip)]
    pub lyrics: BTreeMap<String, Vec<String>>,
    /// The marks of the embedded pictures, in file order; `None` when the reader did not mark
    /// every picture it counted. Never stored: a read taken back from the store has none.
    #[serde(skip)]
    pub picture_marks: Option<Vec<PictureMark>>,
}

/// A read as the store keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRaw {
    /// JSON of the read without its lyrics, at most [`RAW_CAP_BYTES`].
    pub raw: String,
    /// Tags were left out to fit the cap; deriving again reads the file again.
    pub raw_cut: bool,
    /// JSON of the lyrics tags, or `None` when the file has none.
    pub raw_lyrics: Option<String>,
}

impl RawRead {
    /// The read for the store: past the cap, tags are kept whole in name order until the next
    /// would pass the cap, the rest are left out, and the cut is flagged.
    pub fn stored(&self) -> StoredRaw {
        let raw_lyrics =
            (!self.lyrics.is_empty()).then(|| serde_json::to_string(&self.lyrics).expect("lyrics serialize"));
        let full = serde_json::to_string(self).expect("a read serializes");
        if full.len() <= RAW_CAP_BYTES {
            return StoredRaw {
                raw: full,
                raw_cut: false,
                raw_lyrics,
            };
        }
        let mut kept = self.clone();
        kept.tags.clear();
        let mut size = serde_json::to_string(&kept).expect("a read serializes").len();
        for (name, values) in &self.tags {
            let entry = serde_json::to_string(name).expect("serializes").len()
                + serde_json::to_string(values).expect("serializes").len()
                + 2;
            if size + entry > RAW_CAP_BYTES {
                break;
            }
            size += entry;
            kept.tags.insert(name.clone(), values.clone());
        }
        StoredRaw {
            raw: serde_json::to_string(&kept).expect("a read serializes"),
            raw_cut: true,
            raw_lyrics,
        }
    }

    /// A stored read back; `None` when the text does not read as one.
    pub fn from_stored(raw: &str, raw_lyrics: Option<&str>) -> Option<RawRead> {
        let mut read: RawRead = serde_json::from_str(raw).ok()?;
        if let Some(lyrics) = raw_lyrics {
            read.lyrics = serde_json::from_str(lyrics).ok()?;
        }
        Some(read)
    }
}

/// Reads tags and audio properties from files.
pub trait Extractor: Send + Sync {
    /// The container a file name says, or `None` when the file is not one Navidrome reads.
    fn container_of(&self, name: &LibPath) -> Option<Container>;

    /// The reader version of a container; a change re-reads that container's files.
    fn extract_version(&self, container: Container) -> u32;

    /// Reads one file through `file`, whose every read is a counted filesystem call. The parse
    /// checks `budget` and returns its deadline error once it expired.
    fn extract(
        &self,
        file: &mut dyn ReadSeek,
        name: &LibPath,
        size: u64,
        budget: &ParseBudget,
    ) -> Result<RawRead, ReadError>;
}

/// What a song's facts are derived from.
#[derive(Clone, Copy, Debug)]
pub struct DeriveInput<'a> {
    pub raw: &'a RawRead,
    /// The file's path inside Navidrome's library, the root's prefix included.
    pub navidrome_path: &'a LibPath,
    pub navidrome_library_id: i64,
}

/// One song of an album, for the album's facts.
#[derive(Clone, Copy, Debug)]
pub struct AlbumSong<'a> {
    pub facts: &'a SongFacts,
    pub navidrome_path: &'a LibPath,
    pub folder_id: &'a str,
    /// The song's file size in bytes.
    pub size: i64,
}

/// Navidrome's derivation: tags to facts, songs to album facts.
pub trait Deriver: Send + Sync {
    fn derive(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        rules: &LibraryRules,
    ) -> Result<SongFacts, ReadError>;

    /// The derivation version with every setting and rule it reads; a row derived under another
    /// key is derived again.
    fn derive_key(&self, settings: &NavidromeSettings, rules: &LibraryRules) -> String;

    fn album_of(&self, songs: &[AlbumSong<'_>], settings: &NavidromeSettings) -> AlbumFacts;

    /// The album id this read gets under each candidate rule, in order. The default derives the
    /// whole song once per rule; a derivation may answer the ids alone.
    fn album_ids(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        candidates: &[LibraryRules],
    ) -> Result<Vec<String>, ReadError> {
        candidates
            .iter()
            .map(|rules| self.derive(input, settings, rules).map(|facts| facts.album_id))
            .collect()
    }
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
