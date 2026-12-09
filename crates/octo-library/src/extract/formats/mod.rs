//! Octo's Rust reader of audio files: TagLib 2.3.2's readers as Navidrome's go-taglib build runs
//! them (the type picked from the file name, then from the content; the fast read style), with
//! go-taglib's collection of the property map, the raw tags and the audio properties, and
//! ffprobe for files TagLib cannot open.

mod ape;
mod ape_tag;
mod asf;
mod bytes;
mod dsdiff;
mod dsf;
mod ffprobe;
mod flac;
mod id3v1;
mod id3v2;
mod matroska;
mod mp4;
mod mpc;
mod mpeg;
mod ogg;
mod property_map;
mod riff;
mod shorten;
mod stream;
mod tag;
mod tagutils;
mod trueaudio;
mod tstring;
mod wavpack;
mod xiph;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub use self::riff::{info_text, wav_info_fields};
use self::stream::{Res, Stop, Stream};
use self::tstring::TStr;
use super::{TaglibFormat, TaglibProperties, TaglibRead, container_for_name, extract_version};
use crate::path::LibPath;
use crate::read::{Container, Extractor, ParseBudget, RawRead, ReadError, ReadSeek};

/// One file a TagLib reader opened, as go-taglib collects it.
pub(crate) struct Opened {
    pub(crate) format: TaglibFormat,
    /// `taglib_handle_tags`: `KEY\tvalue` rows of the property map.
    pub(crate) tags: Vec<TStr>,
    /// `taglib_handle_raw_tags` for MPEG, WAV, AIFF, MP4 and ASF; `None` repeats `tags`.
    pub(crate) raw: Option<Vec<TStr>>,
    /// `None` when TagLib has no audio properties for the file.
    pub(crate) audio: Option<Audio>,
}

/// TagLib's audio properties as go-taglib reads them, before its clamp to 0.
pub(crate) struct Audio {
    pub(crate) length_ms: i32,
    pub(crate) channels: i32,
    pub(crate) sample_rate: i32,
    pub(crate) bitrate: i32,
    pub(crate) bits_per_sample: i32,
    pub(crate) codec: TStr,
    /// `complexProperties("PICTURE").size()`.
    pub(crate) pictures: usize,
}

impl Opened {
    fn into_read(self) -> TaglibRead {
        let tags: Vec<String> = self.tags.iter().map(TStr::c_string).collect();
        let raw: Vec<String> = match &self.raw {
            Some(rows) => rows.iter().map(TStr::c_string).collect(),
            None => tags.clone(),
        };
        let mut read = TaglibRead {
            format: self.format,
            ..TaglibRead::default()
        };
        TaglibRead::push_rows(&mut read.tags, tags);
        TaglibRead::push_rows(&mut read.raw, raw);
        if let Some(audio) = self.audio {
            let clamp = |v: i32| u32::try_from(v.max(0)).unwrap_or(0);
            read.properties = TaglibProperties {
                length_ms: clamp(audio.length_ms),
                channels: clamp(audio.channels),
                sample_rate: clamp(audio.sample_rate),
                bitrate: clamp(audio.bitrate),
                bits_per_sample: clamp(audio.bits_per_sample),
                images: audio.pictures,
                codec: audio.codec.c_string(),
            };
        }
        read
    }
}

/// The extension TagLib's `FileRef` reads: the text after the last dot of the whole name, in
/// upper case.
fn extension(name: &[u8]) -> Vec<u8> {
    match name.iter().rposition(|b| *b == b'.') {
        Some(dot) => name[dot + 1..].to_ascii_uppercase(),
        None => Vec::new(),
    }
}

/// Names TagLib opens as tracker modules; no Navidrome version lists them as audio.
fn is_module_name(name: &[u8]) -> bool {
    matches!(
        extension(name).as_slice(),
        b"MOD" | b"MODULE" | b"NST" | b"WOW" | b"S3M" | b"IT" | b"XM"
    )
}

/// `detectByExtension`: the reader the extension names, kept only when the file is valid.
fn by_extension(s: &mut Stream<'_>, ext: &[u8]) -> Res<Option<Opened>> {
    match ext {
        b"MP3" | b"MP2" | b"AAC" => mpeg::open(s),
        b"OGG" => ogg::open_vorbis(s),
        b"OGA" => match ogg::open_flac(s)? {
            Some(opened) => Ok(Some(opened)),
            None => ogg::open_vorbis(s),
        },
        b"FLAC" => flac::open(s),
        b"SPX" => ogg::open_speex(s),
        b"OPUS" => ogg::open_opus(s),
        b"MPC" => mpc::open(s),
        b"WV" => wavpack::open(s),
        b"APE" => ape::open(s),
        b"TTA" => trueaudio::open(s),
        b"M4A" | b"M4R" | b"M4B" | b"M4P" | b"MP4" | b"3G2" | b"M4V" => mp4::open(s),
        b"WMA" | b"ASF" => asf::open(s),
        b"AIF" | b"AIFF" | b"AFC" | b"AIFC" => riff::open_aiff(s),
        b"WAV" => riff::open_wav(s),
        b"DSF" => dsf::open(s),
        b"DFF" | b"DSDIFF" => dsdiff::open(s),
        b"SHN" => shorten::open(s),
        b"MKA" | b"MKV" | b"WEBM" => matroska::open(s),
        _ => Ok(None),
    }
}

/// `detectByContent`: the first reader whose quick check passes; that reader decides.
fn by_content(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    if ogg::vorbis_supported(s)? {
        ogg::open_vorbis(s)
    } else if ogg::flac_supported(s)? {
        ogg::open_flac(s)
    } else if flac::is_supported(s)? {
        flac::open(s)
    } else if ogg::speex_supported(s)? {
        ogg::open_speex(s)
    } else if ogg::opus_supported(s)? {
        ogg::open_opus(s)
    } else if mpc::is_supported(s)? {
        mpc::open(s)
    } else if wavpack::is_supported(s)? {
        wavpack::open(s)
    } else if ape::is_supported(s)? {
        ape::open(s)
    } else if trueaudio::is_supported(s)? {
        trueaudio::open(s)
    } else if mp4::is_supported(s)? {
        mp4::open(s)
    } else if asf::is_supported(s)? {
        asf::open(s)
    } else if riff::aiff_supported(s)? {
        riff::open_aiff(s)
    } else if riff::wav_supported(s)? {
        riff::open_wav(s)
    } else if dsf::is_supported(s)? {
        dsf::open(s)
    } else if dsdiff::is_supported(s)? {
        dsdiff::open(s)
    } else if shorten::is_supported(s)? {
        shorten::open(s)
    } else if matroska::is_supported(s)? {
        matroska::open(s)
    } else if mpeg::is_supported(s)? {
        mpeg::open(s)
    } else {
        Ok(None)
    }
}

/// One file read as Navidrome's go-taglib reads it; `None` when TagLib cannot open it.
pub(crate) fn read_taglib(s: &mut Stream<'_>, name: &[u8]) -> Res<Option<TaglibRead>> {
    let ext = extension(name);
    if !ext.is_empty()
        && let Some(opened) = by_extension(s, &ext)?
    {
        return Ok(Some(opened.into_read()));
    }
    s.clear_marks();
    Ok(by_content(s)?.map(Opened::into_read))
}

/// Octo's production extractor: the TagLib port, then ffprobe for files TagLib cannot open.
pub struct RustExtractor {
    ffprobe: Option<ffprobe::Ffprobe>,
    stopped: AtomicBool,
    children: ffprobe::Children,
}

impl RustExtractor {
    /// `ffprobe`: the program run for files TagLib cannot open (`None`: such files fail).
    pub fn new(ffprobe: Option<PathBuf>) -> Arc<RustExtractor> {
        Arc::new(RustExtractor::with_ffprobe(ffprobe.map(ffprobe::Ffprobe::new)))
    }

    pub(crate) fn with_ffprobe(ffprobe: Option<ffprobe::Ffprobe>) -> RustExtractor {
        RustExtractor {
            ffprobe,
            stopped: AtomicBool::new(false),
            children: ffprobe::Children::default(),
        }
    }

    /// Stops for good: every ffprobe child is killed, reads in flight end at their next read,
    /// and later reads fail as transient.
    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        self.children.kill_all();
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn error_for(stop: Stop, budget: &ParseBudget) -> ReadError {
        match stop {
            Stop::Deadline => ReadError::deadline(),
            Stop::Shutdown => ReadError::transient("the reader is shut down"),
            Stop::Io(_) if budget.expired() => ReadError::deadline(),
            Stop::Io(error) => ReadError::transient(format!("the file could not be read: {error}")),
        }
    }
}

impl std::fmt::Debug for RustExtractor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustExtractor")
            .field("stopped", &self.is_stopped())
            .finish_non_exhaustive()
    }
}

impl Extractor for RustExtractor {
    fn container_of(&self, name: &LibPath) -> Option<Container> {
        (!is_module_name(name.as_bytes())).then(|| container_for_name(name))
    }

    fn extract_version(&self, container: Container) -> u32 {
        extract_version(container)
    }

    fn extract(
        &self,
        file: &mut dyn ReadSeek,
        name: &LibPath,
        size: u64,
        budget: &ParseBudget,
    ) -> Result<RawRead, ReadError> {
        if self.is_stopped() {
            return Err(ReadError::transient("the reader is shut down"));
        }
        budget.check()?;
        if is_module_name(name.as_bytes()) {
            return Err(ReadError::permanent("not a file Navidrome reads"));
        }
        let (read, marks) = {
            let mut stream = Stream::new(file, size, budget, Some(&self.stopped));
            let read = read_taglib(&mut stream, name.as_bytes());
            (read, stream.take_marks())
        };
        match read {
            Ok(Some(read)) => {
                // The marks stand for the pictures only when there is one per picture counted.
                let counted = read.properties.images;
                let mut raw = read.into_raw_read();
                raw.picture_marks = (marks.len() == counted).then_some(marks);
                Ok(raw)
            }
            Ok(None) => match &self.ffprobe {
                Some(ffprobe) => ffprobe.read(file, name, budget, &self.stopped, &self.children),
                None => Err(ReadError::permanent("TagLib cannot open this file")),
            },
            Err(stop) => Err(RustExtractor::error_for(stop, budget)),
        }
    }
}

#[cfg(test)]
mod corpus;
#[cfg(test)]
#[path = "picture_marks_tests.rs"]
mod picture_marks_tests;
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
