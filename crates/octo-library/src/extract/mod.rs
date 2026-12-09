//! What every reader shares: a read in the shape go-taglib gives Navidrome (TagLib's property map,
//! the format's raw tags and the audio properties), how that shape is kept in a `RawRead`, the
//! container a file name says, and each container's reader version.

use std::collections::BTreeMap;

use crate::ids::go_lower;
use crate::path::LibPath;
use crate::read::{AudioProperties, Container, ExtractSource, RawRead};

pub mod formats;
#[cfg(test)]
pub(crate) mod oracle;

pub use formats::RustExtractor;
#[cfg(test)]
#[path = "oracle_tests.rs"]
mod oracle_tests;

/// Tag names to their values, in file order.
pub type Tags = BTreeMap<String, Vec<String>>;

/// Raw tags are kept in `RawRead::tags` and `RawRead::lyrics` under this prefix. A TagLib key never
/// holds a tab, since go-taglib splits each row at its first one.
pub const RAW_PREFIX: &str = "raw\t";

/// go-taglib's format numbers, as `taglib_stream_open` returns them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaglibFormat {
    #[default]
    Unknown,
    Mpeg,
    Mp4,
    Flac,
    OggVorbis,
    OggOpus,
    OggFlac,
    OggSpeex,
    Wav,
    Aiff,
    Asf,
    Ape,
    WavPack,
    Dsf,
    Dsdiff,
    TrueAudio,
    Mpc,
    Shorten,
    Matroska,
}

impl TaglibFormat {
    pub fn from_number(number: u8) -> TaglibFormat {
        match number {
            1 => TaglibFormat::Mpeg,
            2 => TaglibFormat::Mp4,
            3 => TaglibFormat::Flac,
            4 => TaglibFormat::OggVorbis,
            5 => TaglibFormat::OggOpus,
            6 => TaglibFormat::OggFlac,
            7 => TaglibFormat::OggSpeex,
            8 => TaglibFormat::Wav,
            9 => TaglibFormat::Aiff,
            10 => TaglibFormat::Asf,
            11 => TaglibFormat::Ape,
            12 => TaglibFormat::WavPack,
            13 => TaglibFormat::Dsf,
            14 => TaglibFormat::Dsdiff,
            15 => TaglibFormat::TrueAudio,
            16 => TaglibFormat::Mpc,
            17 => TaglibFormat::Shorten,
            18 => TaglibFormat::Matroska,
            _ => TaglibFormat::Unknown,
        }
    }

    /// The container whose reader version covers this format.
    pub fn container(self) -> Container {
        match self {
            TaglibFormat::Mpeg => Container::Mpeg,
            TaglibFormat::Mp4 => Container::Mp4,
            TaglibFormat::Flac => Container::Flac,
            TaglibFormat::OggVorbis
            | TaglibFormat::OggOpus
            | TaglibFormat::OggFlac
            | TaglibFormat::OggSpeex => Container::Ogg,
            TaglibFormat::Wav => Container::Wav,
            TaglibFormat::Aiff => Container::Aiff,
            TaglibFormat::Asf => Container::Asf,
            TaglibFormat::Ape => Container::Ape,
            TaglibFormat::WavPack => Container::WavPack,
            TaglibFormat::Dsf => Container::Dsf,
            TaglibFormat::Matroska => Container::Matroska,
            TaglibFormat::Unknown
            | TaglibFormat::Dsdiff
            | TaglibFormat::TrueAudio
            | TaglibFormat::Mpc
            | TaglibFormat::Shorten => Container::Other,
        }
    }

    /// Whether go-taglib's raw tags for this format are its own (ID3v2 frames, MP4 atoms, ASF
    /// attributes); for every other format they repeat the property map and Navidrome never reads them.
    pub fn has_own_raw_tags(self) -> bool {
        matches!(
            self,
            TaglibFormat::Mpeg
                | TaglibFormat::Wav
                | TaglibFormat::Aiff
                | TaglibFormat::Mp4
                | TaglibFormat::Asf
        )
    }
}

/// go-taglib's `Properties()`: zeros when TagLib has none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaglibProperties {
    pub length_ms: u32,
    pub channels: u32,
    pub sample_rate: u32,
    pub bitrate: u32,
    pub bits_per_sample: u32,
    /// Embedded pictures go-taglib reports (rows with a type, a description and a MIME type).
    pub images: usize,
    pub codec: String,
}

/// One file as go-taglib returns it to Navidrome.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaglibRead {
    pub format: TaglibFormat,
    /// `Tags()`: TagLib's property map.
    pub tags: Tags,
    /// `RawTags()`: the format's own tags.
    pub raw: Tags,
    pub properties: TaglibProperties,
}

impl TaglibRead {
    /// Adds go-taglib's `KEY\tvalue` rows as its Go side does: a row with no tab is skipped.
    pub fn push_rows(map: &mut Tags, rows: impl IntoIterator<Item = String>) {
        for row in rows {
            if let Some((key, value)) = row.split_once('\t') {
                map.entry(key.to_owned()).or_default().push(value.to_owned());
            }
        }
    }

    /// The read as the store keeps it: the property map under its own keys, the format's own raw
    /// tags under [`RAW_PREFIX`], lyrics apart; the audio properties before Navidrome's rounding.
    pub fn into_raw_read(self) -> RawRead {
        let mut tags = Tags::new();
        let mut lyrics = Tags::new();
        let mut place = |key: String, values: Vec<String>| {
            if is_lyrics_key(&key) {
                lyrics.insert(key, values);
            } else {
                tags.insert(key, values);
            }
        };
        for (key, values) in self.tags {
            place(key, values);
        }
        if self.format.has_own_raw_tags() {
            for (key, values) in self.raw {
                place(format!("{RAW_PREFIX}{key}"), values);
            }
        }
        let props = self.properties;
        RawRead {
            container: self.format.container(),
            source: ExtractSource::Rust,
            tags,
            audio: AudioProperties {
                duration_ms: i64::from(props.length_ms),
                bit_rate: i64::from(props.bitrate),
                sample_rate: i64::from(props.sample_rate),
                bit_depth: (props.bits_per_sample > 0).then(|| i64::from(props.bits_per_sample)),
                channels: i64::from(props.channels),
                codec: props.codec,
            },
            has_picture: props.images > 0,
            lyrics,
            picture_marks: None,
        }
    }
}

/// Whether a key (raw or not) holds lyrics, which the store keeps apart from the other tags.
pub fn is_lyrics_key(key: &str) -> bool {
    let name = go_lower(key.strip_prefix(RAW_PREFIX).unwrap_or(key));
    name == "lyrics"
        || name.starts_with("lyrics:")
        || name == "unsyncedlyrics"
        || name.starts_with("uslt")
        || name.starts_with("sylt")
        || name == "\u{a9}lyr"
        || name == "wm/lyrics"
}

/// The property map and the format's raw tags of a stored read, lyrics put back.
pub fn split_stored(read: &RawRead) -> (Tags, Tags) {
    let mut tags = Tags::new();
    let mut raw = Tags::new();
    for (key, values) in read.tags.iter().chain(read.lyrics.iter()) {
        match key.strip_prefix(RAW_PREFIX) {
            Some(name) => raw.insert(name.to_owned(), values.clone()),
            None => tags.insert(key.clone(), values.clone()),
        };
    }
    (tags, raw)
}

/// The container TagLib's `FileRef` picks from a file name: the text after the last dot of the
/// whole name, compared without ASCII case. Unknown names are `Other`, which TagLib sniffs.
pub fn container_for_name(name: &LibPath) -> Container {
    let bytes = name.as_bytes();
    let Some(dot) = bytes.iter().rposition(|b| *b == b'.') else {
        return Container::Other;
    };
    let ext = bytes[dot + 1..].to_ascii_uppercase();
    match ext.as_slice() {
        b"MP3" | b"MP2" | b"AAC" => Container::Mpeg,
        b"OGG" | b"OGA" | b"SPX" | b"OPUS" => Container::Ogg,
        b"FLAC" => Container::Flac,
        b"WV" => Container::WavPack,
        b"APE" => Container::Ape,
        b"M4A" | b"M4R" | b"M4B" | b"M4P" | b"MP4" | b"3G2" | b"M4V" => Container::Mp4,
        b"WMA" | b"ASF" => Container::Asf,
        b"AIF" | b"AIFF" | b"AFC" | b"AIFC" => Container::Aiff,
        b"WAV" => Container::Wav,
        b"DSF" => Container::Dsf,
        b"MKA" | b"MKV" | b"WEBM" => Container::Matroska,
        _ => Container::Other,
    }
}

/// The reader version of each container; a bump re-reads only that container's files.
pub const EXTRACT_VERSIONS: [(Container, u32); 12] = [
    (Container::Mpeg, 1),
    (Container::Mp4, 1),
    (Container::Flac, 1),
    (Container::Ogg, 1),
    (Container::Asf, 1),
    // 2: RIFF INFO text that is not UTF-8 reads as Windows-1252.
    (Container::Wav, 2),
    (Container::Aiff, 1),
    (Container::Ape, 1),
    (Container::WavPack, 1),
    (Container::Dsf, 1),
    (Container::Matroska, 1),
    (Container::Other, 1),
];

pub fn extract_version(container: Container) -> u32 {
    EXTRACT_VERSIONS
        .iter()
        .find(|(c, _)| *c == container)
        .map(|(_, version)| *version)
        .expect("every container has a version")
}
