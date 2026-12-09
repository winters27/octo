//! `TagLib.File`: an audio file's tags in memory, read and changed through TagLib#'s generic
//! `Tag` properties and saved back with lofty.
//!
//! The format comes from the extension, as TagLib# chose it. Each format carries the tags
//! TagLib# gives it: an MP3 an ID3v2 tag (created at its default version, 3) and an ID3v1
//! tag, a FLAC and an Ogg file a Vorbis comment, an MP4 an iTunes item list, an AIFF or a WAV
//! an ID3v2 tag. The generic properties read the first tag that has a value and write every
//! tag, as TagLib#'s combined tag does.

use std::io::{Read, Seek, SeekFrom};

use lofty::io::{Length, Truncate};

use super::save_target::SaveTarget;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::FileType;
use lofty::flac::FlacFile;
use lofty::id3::v1::Id3v1Tag;
use lofty::id3::v2::Id3v2Tag;
use lofty::iff::aiff::AiffFile;
use lofty::iff::wav::WavFile;
use lofty::mp4::Mp4File;
use lofty::mpeg::MpegFile;
use lofty::ogg::{OggPictureStorage, OpusFile, SpeexFile, VorbisFile};
use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
use lofty::prelude::*;
use lofty::tag::TagType;

use super::apple::{AppleTag, names};
use super::genres;
use super::id3::Id3Tag;
use super::net::{parse_double, parse_uint};
use super::xiph::XiphComment;

/// Why a file could not be opened or saved (TagLib#'s `CorruptFileException`,
/// `UnsupportedFormatException`, and I/O errors).
#[derive(Debug, thiserror::Error)]
pub enum TagError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Read(#[from] lofty::error::FileParseError),
    #[error("{0}")]
    Write(#[from] lofty::error::FileEncodingError),
    #[error("{0}")]
    Picture(#[from] lofty::picture::error::PictureParseError),
    #[error("unsupported format: {0}")]
    Unsupported(String),
    /// A save that would not do what it says, in the words the person sees.
    #[error("{0}")]
    Refused(&'static str),
}

/// Why a WAV whose names live only in its RIFF INFO list cannot have every field cleared: with no
/// ID3v2 tag left, readers show the INFO names again, and Octo does not rewrite that list.
pub const WAV_INFO_KEEPS_NAMES: &str =
    "This WAV keeps its names in an older tag Octo can't clear. Keep at least one field.";

/// The container a file was opened as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Mpeg,
    Flac,
    Ogg,
    Mp4,
    Aiff,
    Wav,
    /// A format whose length lofty reads but whose tags are not handled here (APE, WavPack,
    /// Musepack, ADTS AAC): it reads as untagged and cannot be saved.
    Other,
}

/// TagLib#'s `PictureType.FrontCover`.
pub const FRONT_COVER: u8 = 3;

/// TagLib#'s `IPicture`: what an embedded picture is, its MIME type, description and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagPicture {
    pub picture_type: u8,
    pub mime_type: String,
    pub description: String,
    pub data: Vec<u8>,
}

impl TagPicture {
    /// The picture the download pipeline embeds: a front cover described as "Cover".
    pub fn front_cover(data: Vec<u8>, mime_type: &str) -> Self {
        Self {
            picture_type: FRONT_COVER,
            mime_type: mime_type.to_string(),
            description: "Cover".into(),
            data,
        }
    }

    /// `new TagLib.Picture(data)`: the type and MIME type from the bytes' signature, described
    /// as "cover.png" and the like.
    fn from_data(data: Vec<u8>) -> Self {
        let extension = if data.len() >= 4 {
            if &data[1..4] == b"PNG" {
                Some("png")
            } else if data.starts_with(b"GIF") {
                Some("gif")
            } else if data.starts_with(b"BM") {
                Some("bmp")
            } else if data[0] == 0xFF
                && data[1] == 0xD8
                && data[data.len() - 2] == 0xFF
                && data[data.len() - 1] == 0xD9
            {
                Some("jpg")
            } else {
                None
            }
        } else {
            None
        };
        match extension {
            Some(extension) => Self {
                picture_type: FRONT_COVER,
                mime_type: match extension {
                    "png" => "image/png",
                    "gif" => "image/gif",
                    "bmp" => "image/bmp",
                    _ => "image/jpeg",
                }
                .to_string(),
                description: format!("cover.{extension}"),
                data,
            },
            None => Self {
                picture_type: 0xFF,
                mime_type: "application/octet-stream".into(),
                description: String::new(),
                data,
            },
        }
    }

    fn from_lofty(picture: &Picture) -> Self {
        Self {
            picture_type: picture.pic_type().as_u8(),
            mime_type: picture
                .mime_type()
                .map(|mime| mime.as_str().to_string())
                .unwrap_or_default(),
            description: picture.description().unwrap_or_default().to_string(),
            data: picture.data().to_vec(),
        }
    }

    pub(crate) fn to_lofty(&self) -> Picture {
        let mut builder =
            Picture::unchecked(self.data.clone()).pic_type(PictureType::from_u8(self.picture_type));
        if !self.mime_type.is_empty() {
            builder = builder.mime_type(MimeType::from_str(&self.mime_type));
        }
        if !self.description.is_empty() {
            builder = builder.description(self.description.clone());
        }
        builder.build()
    }
}

enum Inner {
    Mpeg,
    Flac(Box<FlacFile>),
    Opus(Box<OpusFile>),
    Vorbis(Box<VorbisFile>),
    Speex(Box<SpeexFile>),
    Mp4(Box<Mp4File>),
    Aiff,
    Wav,
    Other,
}

/// An audio file's tags, open for reading and changing (`TagLib.File`).
pub struct TagFile {
    path: PathBuf,
    format: Format,
    inner: Inner,
    duration: Duration,
    sample_rate: u32,
    pub(crate) id3v2: Option<Id3Tag>,
    pub(crate) id3v1: Option<Id3v1Tag>,
    pub(crate) xiph: Option<XiphComment>,
    pub(crate) apple: Option<AppleTag>,
    /// A FLAC file's picture blocks, in file order.
    pub(crate) flac_pictures: Vec<(Picture, PictureInformation)>,
    /// `TagTypesOnDisk` has ID3v2: the file arrived with an ID3v2 tag.
    pub(crate) id3v2_on_disk: bool,
    /// A WAV whose RIFF INFO list names something: with no ID3v2 tag, readers show those names.
    riff_info_names: bool,
    /// The MPEG file arrived with an ID3v1 tag at its end.
    pub(crate) id3v1_on_disk: bool,
    /// A save leaves a missing ID3v1 tag missing instead of adding a blank one.
    keep_id3v1_as_found: bool,
}

impl std::fmt::Debug for TagFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TagFile")
            .field("path", &self.path)
            .field("format", &self.format)
            .finish()
    }
}

/// How TagLib# picks a reader: by the file name's extension.
fn format_of(path: &Path) -> Option<Format> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "mp3" | "mp2" | "mp1" | "mpa" => Format::Mpeg,
        "flac" => Format::Flac,
        "ogg" | "oga" | "opus" | "spx" => Format::Ogg,
        "m4a" | "m4b" | "m4p" | "m4r" | "m4v" | "mp4" | "3gp" => Format::Mp4,
        "aif" | "aiff" | "aifc" => Format::Aiff,
        "wav" | "wave" => Format::Wav,
        "aac" | "ape" | "wv" | "mpc" | "mp+" | "mpp" => Format::Other,
        _ => return None,
    })
}

/// Whether a FLAC file's metadata blocks (after an ID3v2 tag, if any) run to the end of the
/// file, that is, it has no audio frames.
fn flac_metadata_reaches_end<F: Read + Seek + Length>(file: &mut F) -> std::io::Result<bool> {
    let length = Length::len(file)?;
    let mut header = [0u8; 10];
    file.rewind()?;
    file.read_exact(&mut header[..4])?;
    let mut position = 0u64;
    if &header[..3] == b"ID3" {
        file.read_exact(&mut header[4..10])?;
        let size = header[6..10]
            .iter()
            .fold(0u64, |size, byte| (size << 7) | u64::from(*byte));
        let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
        position = 10 + size + footer;
        file.seek(SeekFrom::Start(position))?;
        file.read_exact(&mut header[..4])?;
    }
    if &header[..4] != b"fLaC" {
        return Ok(false);
    }
    position += 4;
    loop {
        let mut block = [0u8; 4];
        file.seek(SeekFrom::Start(position))?;
        if file.read_exact(&mut block).is_err() {
            return Ok(true);
        }
        let size = u64::from(block[1]) << 16 | u64::from(block[2]) << 8 | u64::from(block[3]);
        position += 4 + size;
        if block[0] & 0x80 != 0 || position >= length {
            file.rewind()?;
            return Ok(position >= length);
        }
    }
}

/// The padding TagLib# gives a rewritten ID3v2 tag at the start of an MPEG file
/// (`Id3v2.Tag.Render`): the tag keeps the size it had on disk when its frames fit in it, and
/// otherwise (or with no tag before) gets 1024 bytes after the frames. So an edit in place leaves
/// the file the same size, as the library server last saw it. lofty's own rule is always 1024.
fn taglib_padding<F: Read + Seek>(
    file: &mut F,
    tag: &Id3v2Tag,
    options: WriteOptions,
) -> Result<u32, TagError> {
    const DEFAULT_PADDING: u32 = 1024;
    let mut header = [0u8; 10];
    file.rewind()?;
    let on_disk = match file.read_exact(&mut header) {
        Ok(()) if &header[..3] == b"ID3" && header[6..10].iter().all(|byte| byte & 0x80 == 0) => header
            [6..10]
            .iter()
            .fold(0u32, |size, byte| (size << 7) | u32::from(*byte)),
        _ => return Ok(DEFAULT_PADDING),
    };
    let mut rendered = Vec::new();
    tag.dump_to(&mut rendered, options.preferred_padding(0))
        .map_err(|e| TagError::Io(std::io::Error::other(e.to_string())))?;
    // The rendered tag's own header is not part of the size TagLib compares.
    let frames = u32::try_from(rendered.len().saturating_sub(10)).unwrap_or(u32::MAX);
    Ok(if frames < on_disk {
        on_disk - frames
    } else {
        DEFAULT_PADDING
    })
}

/// An ID3v1 tag with nothing in it, as TagLib# writes one: `TAG`, every field zero, and genre
/// 255 (none).
const BLANK_ID3V1: [u8; 128] = {
    let mut tag = [0u8; 128];
    tag[0] = b'T';
    tag[1] = b'A';
    tag[2] = b'G';
    tag[127] = 255;
    tag
};

/// Puts a blank ID3v1 tag at the end of an MPEG file: over the ID3v1 tag it ends with, or after
/// its last byte when it has none.
fn write_blank_id3v1<F: SaveTarget>(file: &mut F) -> Result<(), TagError> {
    let length = Length::len(file)?;
    let mut at = length;
    if length >= 128 {
        let mut marker = [0u8; 3];
        file.seek(SeekFrom::Start(length - 128))?;
        file.read_exact(&mut marker)?;
        if &marker == b"TAG" {
            at = length - 128;
        }
    }
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&BLANK_ID3V1)?;
    file.rewind()?;
    Ok(())
}

/// The bytes from a FLAC file's start to the end of its last metadata block, found block header
/// by block header so the audio is never read. None when the file is not a FLAC stream or its
/// blocks run past its end.
fn flac_head<F: Read + Seek>(file: &mut F) -> Result<Option<Vec<u8>>, TagError> {
    let mut header = [0u8; 10];
    file.rewind()?;
    if file.read_exact(&mut header[..4]).is_err() {
        file.rewind()?;
        return Ok(None);
    }
    let mut position = 0u64;
    if &header[..3] == b"ID3" {
        file.read_exact(&mut header[4..10])?;
        let size = header[6..10]
            .iter()
            .fold(0u64, |size, byte| (size << 7) | u64::from(*byte));
        let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
        position = 10 + size + footer;
        file.seek(SeekFrom::Start(position))?;
        if file.read_exact(&mut header[..4]).is_err() {
            file.rewind()?;
            return Ok(None);
        }
    }
    if &header[..4] != b"fLaC" {
        file.rewind()?;
        return Ok(None);
    }
    position += 4;
    loop {
        let mut block = [0u8; 4];
        file.seek(SeekFrom::Start(position))?;
        if file.read_exact(&mut block).is_err() {
            file.rewind()?;
            return Ok(None);
        }
        let size = u64::from(block[1]) << 16 | u64::from(block[2]) << 8 | u64::from(block[3]);
        position += 4 + size;
        if block[0] & 0x80 != 0 {
            break;
        }
    }
    let Ok(length) = usize::try_from(position) else {
        file.rewind()?;
        return Ok(None);
    };
    let mut head = vec![0u8; length];
    file.rewind()?;
    let read = file.read_exact(&mut head);
    file.rewind()?;
    Ok(read.ok().map(|()| head))
}

/// A FLAC's metadata blocks (each block's type and its bytes, header included), and where the
/// metadata starts (just after `fLaC`, past an ID3v2 tag in front) and ends; None when the bytes
/// are not a FLAC stream or its blocks run past the end.
fn flac_metadata(bytes: &[u8]) -> Option<(Vec<(u8, std::ops::Range<usize>)>, usize, usize)> {
    let mut start = 0usize;
    if bytes.len() >= 10 && &bytes[..3] == b"ID3" {
        let size = bytes[6..10]
            .iter()
            .fold(0usize, |size, byte| (size << 7) | usize::from(*byte));
        let footer = if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        start = 10 + size + footer;
    }
    if bytes.get(start..start + 4)? != b"fLaC" {
        return None;
    }
    start += 4;
    let mut blocks = Vec::new();
    let mut position = start;
    loop {
        let header = bytes.get(position..position + 4)?;
        let size = usize::from(header[1]) << 16 | usize::from(header[2]) << 8 | usize::from(header[3]);
        let end = position + 4 + size;
        if end > bytes.len() {
            return None;
        }
        blocks.push((header[0] & 0x7f, position..end));
        position = end;
        if header[0] & 0x80 != 0 {
            return Some((blocks, start, position));
        }
    }
}

/// The padding TagLib# gives rewritten FLAC metadata (`Flac.File.Save`): the metadata keeps the
/// size it had on disk when its blocks fit in it, with one padding block last taking up the rest
/// (none when they fill it exactly), and otherwise gets 4096 bytes of padding. So an edit in place
/// leaves the file the same size, as the library server last saw it. lofty keeps the old padding
/// block as it was, so the file grows or shrinks by what the comment did.
fn taglib_flac_padding<F: SaveTarget>(file: &mut F, before: usize) -> Result<(), TagError> {
    const PADDING: u8 = 1;
    const GROWN_PADDING: usize = 4096;
    let Some(head) = flac_head(file)? else {
        return Ok(());
    };
    let Some((blocks, start, end)) = flac_metadata(&head) else {
        return Ok(());
    };
    let kept: Vec<&std::ops::Range<usize>> = blocks
        .iter()
        .filter(|(kind, _)| *kind != PADDING)
        .map(|(_, range)| range)
        .collect();
    let length: usize = kept.iter().map(|range| range.len()).sum();
    let padding = before
        .checked_sub(4 + length)
        .unwrap_or(GROWN_PADDING)
        .min(0x00ff_ffff);
    let mut metadata = Vec::with_capacity(length + 4 + padding);
    let mut last_header = 0;
    for range in kept {
        last_header = metadata.len();
        metadata.extend_from_slice(&head[range.clone()]);
        metadata[last_header] &= 0x7f;
    }
    if padding > 0 {
        last_header = metadata.len();
        metadata.push(PADDING);
        metadata.extend_from_slice(&(padding as u32).to_be_bytes()[1..]);
        metadata.resize(metadata.len() + padding, 0);
    }
    metadata[last_header] |= 0x80;
    if metadata[..] == head[start..end] {
        return Ok(());
    }
    let total = Length::len(file)?;
    if end as u64 == total {
        // No audio after the metadata: lofty's splice mis-sizes an edit that runs to the end.
        file.seek(SeekFrom::Start(start as u64))?;
        file.write_all(&metadata)?;
        Truncate::truncate(file, (start + metadata.len()) as u64)?;
    } else {
        file.splice(start as u64..end as u64, &metadata)?;
    }
    file.rewind()?;
    Ok(())
}

/// An ID3v2 tag holding a WAV's RIFF INFO `fields` (as `wav_info_fields` reads them, the
/// scanner's own read) under the frames the scanner reads for the same names
/// (`propertyKeyForId`); `None` when no field has text.
fn id3_from_riff_info(fields: &[([u8; 4], String)]) -> Option<Id3Tag> {
    use lofty::tag::{ItemKey, Tag};
    let mut tag = Tag::new(TagType::Id3v2);
    for (id, text) in fields {
        let key = match id {
            b"IPRD" => ItemKey::AlbumTitle,
            b"IENG" => ItemKey::Arranger,
            b"IART" => ItemKey::TrackArtist,
            b"IBSU" => ItemKey::TrackArtistUrl,
            b"IBPM" => ItemKey::IntegerBpm,
            b"ICMT" => ItemKey::Comment,
            b"IMUS" => ItemKey::Composer,
            b"ICOP" => ItemKey::CopyrightMessage,
            b"ICRD" => ItemKey::RecordingDate,
            b"PRT1" => ItemKey::SetSubtitle,
            b"ITCH" => ItemKey::EncodedBy,
            b"ISFT" => ItemKey::EncoderSoftware,
            b"IDIT" => ItemKey::EncodingTime,
            b"IGNR" => ItemKey::Genre,
            b"ISRC" => ItemKey::Isrc,
            b"IPUB" => ItemKey::Label,
            b"ILNG" => ItemKey::Language,
            b"IWRI" => ItemKey::Lyricist,
            b"IMED" => ItemKey::OriginalMediaType,
            b"ICNT" => ItemKey::ReleaseCountry,
            b"IEDT" => ItemKey::Remixer,
            b"INAM" => ItemKey::TrackTitle,
            b"IPRT" => ItemKey::TrackNumber,
            _ => continue,
        };
        if !text.trim().is_empty() {
            tag.insert_text(key, text.clone());
        }
    }
    let mut id3 = Id3Tag::from_lofty(Id3v2Tag::from(tag));
    // lofty has no ID3v2 frame for a performer; the scanner reads a TXXX frame by its
    // description, so `TXXX:PERFORMER` is the PERFORMER the INFO list's ISTR gave.
    if let Some((_, performer)) = fields
        .iter()
        .find(|(id, text)| id == b"ISTR" && !text.trim().is_empty())
    {
        id3.set_user_text("PERFORMER", std::slice::from_ref(performer), false);
    }
    (!id3.is_empty()).then_some(id3)
}

/// lofty reads what is on disk, unconverted: TagLib# reads a version 3 date its own way (see
/// `Id3Tag::from_lofty`), and keeps a Vorbis TRACKNUMBER and an MP4 gnre as they are.
fn parse_options(implicit_conversions: bool) -> ParseOptions {
    ParseOptions::new()
        .parsing_mode(ParsingMode::Relaxed)
        .read_cover_art(true)
        .implicit_conversions(implicit_conversions)
}

impl TagFile {
    /// `TagLib.File.Create(path)`.
    pub fn open(path: impl AsRef<Path>) -> Result<TagFile, TagError> {
        let path = path.as_ref();
        let mut reader = std::fs::File::open(path)?;
        Self::open_handle(path, &mut reader)
    }

    /// Opens tags from an already-open readable handle, using `path` only to determine the
    /// container format from its extension and for diagnostics.
    pub fn open_handle<R: Read + Seek + Send>(
        path: impl AsRef<Path>,
        reader: &mut R,
    ) -> Result<TagFile, TagError> {
        let path = path.as_ref().to_path_buf();
        let format = format_of(&path).ok_or_else(|| {
            TagError::Unsupported(path.extension().unwrap_or_default().to_string_lossy().into())
        })?;
        reader.rewind()?;
        let mut file = TagFile {
            path,
            format,
            inner: Inner::Other,
            duration: Duration::ZERO,
            sample_rate: 0,
            id3v2: None,
            id3v1: None,
            xiph: None,
            apple: None,
            flac_pictures: Vec::new(),
            id3v2_on_disk: false,
            riff_info_names: false,
            id3v1_on_disk: false,
            keep_id3v1_as_found: false,
        };
        match format {
            Format::Mpeg => {
                let mut mpeg = MpegFile::read_from(reader, parse_options(false))?;
                file.set_properties(mpeg.properties().duration(), mpeg.properties().sample_rate());
                file.take_id3(mpeg.remove_id3v2());
                // TagLib# gives every MPEG file both ID3 tags.
                let id3v1 = mpeg.remove_id3v1();
                file.id3v1_on_disk = id3v1.is_some();
                file.id3v1 = Some(id3v1.unwrap_or_default());
                file.inner = Inner::Mpeg;
            }
            Format::Flac => {
                let mut flac = FlacFile::read_from(reader, parse_options(false))?;
                // TagLib#'s FLAC length needs audio after the metadata (`StreamHeader.Duration` is
                // zero for a stream length of zero), whatever STREAMINFO claims; lofty reads it
                // from STREAMINFO alone, and leaves the audio bitrate at zero for no audio.
                let duration = if flac.properties().audio_bitrate() == 0 {
                    Duration::ZERO
                } else {
                    flac.properties().duration()
                };
                file.set_properties(duration, flac.properties().sample_rate());
                let comments = flac.remove_vorbis_comments();
                file.xiph = Some(
                    comments
                        .as_ref()
                        .map_or_else(XiphComment::new, XiphComment::from_lofty),
                );
                file.flac_pictures = flac.remove_pictures();
                file.inner = Inner::Flac(Box::new(flac));
            }
            Format::Ogg => file.open_ogg(reader)?,
            Format::Mp4 => {
                let mut mp4 = Mp4File::read_from(reader, parse_options(false))?;
                file.set_properties(
                    mp4.properties().duration(),
                    mp4.properties().sample_rate().unwrap_or(0),
                );
                file.apple = Some(
                    mp4.remove_ilst()
                        .as_ref()
                        .map_or_else(AppleTag::default, AppleTag::from_lofty),
                );
                file.inner = Inner::Mp4(Box::new(mp4));
            }
            Format::Aiff => {
                let mut aiff = AiffFile::read_from(reader, parse_options(false))?;
                file.set_properties(aiff.properties().duration(), aiff.properties().sample_rate());
                file.take_id3(aiff.remove_id3v2());
                file.inner = Inner::Aiff;
            }
            Format::Wav => {
                let mut wav = WavFile::read_from(reader, parse_options(false))?;
                file.set_properties(wav.properties().duration(), wav.properties().sample_rate());
                file.take_id3(wav.remove_id3v2());
                // The INFO list, read as the scanner reads it. It stays on disk as it is: a save
                // writes only the ID3 chunk, so fields Octo does not map keep their bytes.
                let length = reader.seek(SeekFrom::End(0))?;
                reader.rewind()?;
                let fields = octo_library::extract::formats::wav_info_fields(reader, length);
                reader.rewind()?;
                file.riff_info_names = fields.iter().any(|(_, text)| !text.trim().is_empty());
                if file.id3v2.as_ref().is_none_or(Id3Tag::is_empty)
                    && let Some(seeded) = id3_from_riff_info(&fields)
                {
                    // A reader takes the first tag that holds any frame, ID3v2 before RIFF INFO,
                    // so the ID3v2 tag a save adds (or an ID3 chunk with no frames, which a reader
                    // passes over) starts from what the INFO list says; seeded empty, it would
                    // hide every name the file holds.
                    file.id3v2 = Some(seeded);
                }
                file.inner = Inner::Wav;
            }
            Format::Other => {
                let tagged = lofty::probe::Probe::new(&mut *reader).guess_file_type()?.read()?;
                file.set_properties(
                    tagged.properties().duration(),
                    tagged.properties().sample_rate().unwrap_or(0),
                );
            }
        }
        Ok(file)
    }

    fn set_properties(&mut self, duration: Duration, sample_rate: u32) {
        self.duration = duration;
        self.sample_rate = sample_rate;
    }

    fn take_id3(&mut self, tag: Option<Id3v2Tag>) {
        self.id3v2_on_disk = tag.is_some();
        self.id3v2 = Some(tag.map_or_else(Id3Tag::new, Id3Tag::from_lofty));
    }

    fn open_ogg<R: Read + Seek>(&mut self, reader: &mut R) -> Result<(), TagError> {
        let probe = lofty::probe::Probe::new(&mut *reader)
            .options(parse_options(false))
            .guess_file_type()?;
        let file_type = probe.file_type();
        reader.rewind()?;
        let (comments, inner) = match file_type {
            Some(FileType::Opus) => {
                let opus = OpusFile::read_from(reader, parse_options(false))?;
                self.set_properties(
                    opus.properties().duration(),
                    opus.properties().input_sample_rate(),
                );
                (
                    XiphComment::from_lofty(opus.vorbis_comments()),
                    Inner::Opus(Box::new(opus)),
                )
            }
            Some(FileType::Vorbis) => {
                let vorbis = VorbisFile::read_from(reader, parse_options(false))?;
                self.set_properties(vorbis.properties().duration(), vorbis.properties().sample_rate());
                (
                    XiphComment::from_lofty(vorbis.vorbis_comments()),
                    Inner::Vorbis(Box::new(vorbis)),
                )
            }
            Some(FileType::Speex) => {
                let speex = SpeexFile::read_from(reader, parse_options(false))?;
                self.set_properties(speex.properties().duration(), speex.properties().sample_rate());
                (
                    XiphComment::from_lofty(speex.vorbis_comments()),
                    Inner::Speex(Box::new(speex)),
                )
            }
            other => return Err(TagError::Unsupported(format!("Ogg stream {other:?}"))),
        };
        self.xiph = Some(comments);
        self.inner = inner;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// The audio's length.
    pub fn duration(&self) -> Duration {
        self.duration
    }

    /// The audio's length in whole seconds, rounded half to even.
    pub fn duration_seconds(&self) -> i32 {
        super::net::round_seconds(self.duration.as_secs_f64())
    }

    /// `Properties.AudioSampleRate`.
    pub fn sample_rate(&self) -> i32 {
        self.sample_rate as i32
    }

    /// The file has an ID3v2 tag (`GetTag(TagTypes.Id3v2, false) is not null`).
    pub fn has_id3v2(&self) -> bool {
        self.id3v2.is_some()
    }

    /// Whether a save leaves a missing ID3v1 tag missing (true) or adds a blank one as TagLib#
    /// does (false, the default).
    pub fn keep_id3v1_as_found(&mut self, keep: bool) {
        self.keep_id3v1_as_found = keep;
    }

    /// Saves onto the fixture file at this file's path. Tests only.
    #[cfg(any(test, feature = "fixtures"))]
    pub fn save_fixture(&mut self) -> Result<(), TagError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)?;
        self.save_to_handle(&mut super::save_target::FixtureTarget(file))
    }

    /// Saves this file's tags through `file`, which holds the same bytes this file was opened
    /// from.
    pub fn save_to_handle<F: SaveTarget>(&mut self, file: &mut F) -> Result<(), TagError> {
        file.rewind()?;
        let options = WriteOptions::new().lossy_text_encoding(true);
        match &mut self.inner {
            Inner::Mpeg | Inner::Aiff | Inner::Wav => {
                let tag_type = TagType::Id3v2;
                match self.id3v2.as_ref().filter(|tag| !tag.is_empty()) {
                    Some(tag) => {
                        let (tag, version3) = tag.to_lofty();
                        let mut tag_options = options.clone().use_id3v23(version3);
                        if matches!(self.inner, Inner::Mpeg) {
                            tag_options =
                                tag_options.preferred_padding(taglib_padding(file, &tag, tag_options)?);
                            file.rewind()?;
                        }
                        tag.save_to(file, tag_options)?;
                    }
                    None if matches!(self.inner, Inner::Wav) && self.riff_info_names => {
                        return Err(TagError::Refused(WAV_INFO_KEEPS_NAMES));
                    }
                    None => tag_type.remove_from(file, options)?,
                }
                if matches!(self.inner, Inner::Mpeg) && (self.id3v1_on_disk || !self.keep_id3v1_as_found) {
                    file.rewind()?;
                    match self.id3v1.as_ref().filter(|tag| !tag.is_empty()) {
                        Some(tag) => tag.save_to(file, options)?,
                        None => {
                            // TagLib# gives every MPEG file an ID3v1 tag, a blank one when it has
                            // nothing to say, so a file keeps its size across edits that empty it.
                            // Written by hand over the one there, or after the audio: lofty's
                            // remove appends a blank tag to a file that has none.
                            write_blank_id3v1(file)?;
                        }
                    }
                }
            }
            Inner::Flac(flac) => {
                if let Some(xiph) = &mut self.xiph {
                    flac.set_vorbis_comments(xiph.render());
                }
                flac.remove_pictures();
                for (picture, info) in &self.flac_pictures {
                    flac.insert_picture(picture.clone(), Some(*info))?;
                }
                // lofty 0.25's splice truncates a file whose edited range runs to its end to the
                // size of what it removed instead of to the new length. A FLAC's metadata only
                // runs to its end when it has no audio, but then a shrinking comment would wreck
                // it, so a byte stands in for the audio while lofty writes.
                let Some(head) = flac_head(file)? else {
                    // Blocks that run past the end: lofty writes onto the file itself.
                    let stand_in = flac_metadata_reaches_end(file)?;
                    if stand_in {
                        file.seek(SeekFrom::End(0))?;
                        file.write_all(&[0])?;
                        file.rewind()?;
                    }
                    flac.save_to(file, options)?;
                    if stand_in {
                        let length = Length::len(file)?;
                        Truncate::truncate(file, length.saturating_sub(1))?;
                    }
                    return Ok(());
                };
                // lofty keeps the old padding block as it was, so a growing comment would move
                // the audio once for lofty and again when TagLib's padding takes the growth back.
                // lofty and the padding pass write onto a copy of the head instead, the stand-in
                // byte after it, and the file takes the new head in one splice: an edit the
                // padding absorbs reads the metadata and never the audio.
                let metadata_before = flac_metadata(&head).map(|(_, start, end)| end - start);
                let mut copy = std::io::Cursor::new(head.clone());
                copy.get_mut().push(0);
                flac.save_to(&mut copy, options)?;
                if let Some(before) = metadata_before {
                    taglib_flac_padding(&mut copy, before)?;
                }
                let mut new_head = copy.into_inner();
                new_head.pop();
                if new_head != head {
                    let old = head.len() as u64;
                    if old == Length::len(file)? {
                        file.rewind()?;
                        file.write_all(&new_head)?;
                        Truncate::truncate(file, new_head.len() as u64)?;
                    } else {
                        file.splice(0..old, &new_head)?;
                    }
                }
                file.rewind()?;
            }
            Inner::Opus(opus) => {
                if let Some(xiph) = &mut self.xiph {
                    opus.set_vorbis_comments(xiph.render());
                }
                opus.save_to(file, options)?;
            }
            Inner::Vorbis(vorbis) => {
                if let Some(xiph) = &mut self.xiph {
                    vorbis.set_vorbis_comments(xiph.render());
                }
                vorbis.save_to(file, options)?;
            }
            Inner::Speex(speex) => {
                if let Some(xiph) = &mut self.xiph {
                    speex.set_vorbis_comments(xiph.render());
                }
                speex.save_to(file, options)?;
            }
            Inner::Mp4(mp4) => {
                if let Some(apple) = &self.apple {
                    mp4.set_ilst(apple.to_lofty());
                }
                mp4.save_to(file, options)?;
            }
            Inner::Other => {
                return Err(TagError::Unsupported(format!(
                    "tags are not written to {}",
                    self.path.display()
                )));
            }
        }
        Ok(())
    }

    // ---- TagLib#'s generic Tag, over the tags this file has --------------------------------

    /// `Tag.Title`.
    pub fn title(&self) -> Option<String> {
        if let Some(id3) = &self.id3v2
            && let Some(title) = id3.text_string("TIT2")
        {
            return Some(title);
        }
        if let Some(v1) = &self.id3v1
            && let Some(title) = v1.title.as_ref().filter(|title| !title.is_empty())
        {
            return Some(title.clone());
        }
        if let Some(xiph) = &self.xiph {
            return xiph.first_field("TITLE");
        }
        self.apple
            .as_ref()
            .and_then(|apple| apple.text(names::NAM).into_iter().next())
    }

    pub fn set_title(&mut self, title: Option<&str>) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TIT2", &[title.unwrap_or_default()]);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.title = title
                .map(|title| title.trim().to_string())
                .filter(|title| !title.is_empty());
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("TITLE", &[title.unwrap_or_default()]);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_text(names::NAM, title);
        }
    }

    /// `Tag.Performers`.
    pub fn performers(&self) -> Vec<String> {
        if let Some(id3) = &self.id3v2 {
            let values = id3.text_values("TPE1");
            if !values.is_empty() {
                return values;
            }
        }
        if let Some(v1) = &self.id3v1
            && let Some(artist) = v1.artist.as_ref().filter(|artist| !artist.is_empty())
        {
            return artist.split(';').map(str::to_string).collect();
        }
        if let Some(xiph) = &self.xiph {
            return xiph.field("ARTIST");
        }
        self.apple
            .as_ref()
            .map(|apple| apple.text(names::ART))
            .unwrap_or_default()
    }

    /// `Tag.FirstPerformer`.
    pub fn first_performer(&self) -> Option<String> {
        self.performers().into_iter().next()
    }

    pub fn set_performers(&mut self, performers: &[String]) {
        let values: Vec<&str> = performers.iter().map(String::as_str).collect();
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TPE1", &values);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.artist = Some(values.join(";")).filter(|artist| !artist.is_empty());
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("ARTIST", &values);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_texts(names::ART, performers);
        }
    }

    /// `Tag.AlbumArtists`.
    pub fn album_artists(&self) -> Vec<String> {
        if let Some(id3) = &self.id3v2 {
            let values = id3.text_values("TPE2");
            if !values.is_empty() {
                return values;
            }
        }
        if let Some(xiph) = &self.xiph {
            return xiph.album_artists();
        }
        self.apple
            .as_ref()
            .map(|apple| apple.text(names::AART))
            .unwrap_or_default()
    }

    /// `Tag.FirstAlbumArtist`.
    pub fn first_album_artist(&self) -> Option<String> {
        self.album_artists().into_iter().next()
    }

    pub fn set_album_artists(&mut self, album_artists: &[String]) {
        let values: Vec<&str> = album_artists.iter().map(String::as_str).collect();
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TPE2", &values);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("ALBUMARTIST", &values);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_texts(names::AART, album_artists);
        }
    }

    /// `Tag.Composers`.
    pub fn composers(&self) -> Vec<String> {
        if let Some(id3) = &self.id3v2 {
            let values = id3.text_values("TCOM");
            if !values.is_empty() {
                return values;
            }
        }
        if let Some(xiph) = &self.xiph {
            return xiph.field("COMPOSER");
        }
        self.apple
            .as_ref()
            .map(|apple| apple.text(names::WRT))
            .unwrap_or_default()
    }

    pub fn set_composers(&mut self, composers: &[String]) {
        let values: Vec<&str> = composers.iter().map(String::as_str).collect();
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TCOM", &values);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("COMPOSER", &values);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_texts(names::WRT, composers);
        }
    }

    /// `Tag.Album`.
    pub fn album(&self) -> Option<String> {
        if let Some(id3) = &self.id3v2
            && let Some(album) = id3.text_string("TALB")
        {
            return Some(album);
        }
        if let Some(v1) = &self.id3v1
            && let Some(album) = v1.album.as_ref().filter(|album| !album.is_empty())
        {
            return Some(album.clone());
        }
        if let Some(xiph) = &self.xiph {
            return xiph.first_field("ALBUM");
        }
        self.apple
            .as_ref()
            .and_then(|apple| apple.text(names::ALB).into_iter().next())
    }

    pub fn set_album(&mut self, album: Option<&str>) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TALB", &[album.unwrap_or_default()]);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.album = album
                .map(|album| album.trim().to_string())
                .filter(|album| !album.is_empty());
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("ALBUM", &[album.unwrap_or_default()]);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_text(names::ALB, album);
        }
    }

    /// `Tag.Genres`: an ID3 genre that is a number reads as its name.
    pub fn genres(&self) -> Vec<String> {
        if let Some(id3) = &self.id3v2 {
            let values: Vec<String> = id3
                .text_values("TCON")
                .into_iter()
                .filter(|genre| !genre.is_empty())
                .map(|genre| genres::text_to_audio(&genre).map_or(genre, str::to_string))
                .collect();
            if !values.is_empty() {
                return values;
            }
        }
        if let Some(v1) = &self.id3v1
            && let Some(genre) = v1.genre.and_then(genres::index_to_audio)
        {
            return vec![genre.to_string()];
        }
        if let Some(xiph) = &self.xiph {
            return xiph.field("GENRE");
        }
        self.apple.as_ref().map(AppleTag::genres).unwrap_or_default()
    }

    /// `Tag.Genres` (set). ID3v2 writes a genre in TagLib#'s table as its number
    /// (`UseNumericGenres`); ID3v1 keeps the first genre's number.
    pub fn set_genres(&mut self, values: &[String]) {
        if let Some(id3) = &mut self.id3v2 {
            let numeric: Vec<String> = values
                .iter()
                .map(|genre| match genres::audio_to_index(genre) {
                    255 => genre.clone(),
                    index => index.to_string(),
                })
                .collect();
            let numeric: Vec<&str> = numeric.iter().map(String::as_str).collect();
            id3.set_text_frame("TCON", &numeric);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.genre = match values.first() {
                Some(first) => Some(genres::audio_to_index(first.trim())),
                None => Some(255),
            };
        }
        if let Some(xiph) = &mut self.xiph {
            let values: Vec<&str> = values.iter().map(String::as_str).collect();
            xiph.set_field("GENRE", &values);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_genres(values);
        }
    }

    /// `Tag.Year`.
    pub fn year(&self) -> u32 {
        if let Some(id3) = &self.id3v2 {
            let year = id3.text_string("TDRC").and_then(|text| {
                let head: String = text.chars().take(4).collect();
                (text.chars().count() >= 4).then(|| parse_uint(&head)).flatten()
            });
            if let Some(year @ 1..) = year {
                return year;
            }
        }
        if let Some(v1) = &self.id3v1
            && let Some(year @ 1..) = v1.year
        {
            return u32::from(year);
        }
        if let Some(xiph) = &self.xiph {
            return xiph.year();
        }
        self.apple.as_ref().map_or(0, AppleTag::year)
    }

    pub fn set_year(&mut self, year: u32) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_number_frame("TDRC", if year > 9999 { 0 } else { year }, 0, 1);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.year = (year > 0 && year < 10000).then_some(year as u16);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_number_field("DATE", year, 1);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_year(year);
        }
    }

    /// `Tag.Track`.
    pub fn track(&self) -> u32 {
        self.first_number(
            |id3| id3.text_number("TRCK", 0),
            |v1| v1.track_number.map_or(0, u32::from),
            |x| x.track(),
            AppleTag::track,
        )
    }

    /// `Tag.TrackCount`.
    pub fn track_count(&self) -> u32 {
        self.first_number(
            |id3| id3.text_number("TRCK", 1),
            |_| 0,
            XiphComment::track_count,
            AppleTag::track_count,
        )
    }

    /// `Tag.Disc`.
    pub fn disc(&self) -> u32 {
        self.first_number(
            |id3| id3.text_number("TPOS", 0),
            |_| 0,
            XiphComment::disc,
            AppleTag::disc,
        )
    }

    /// `Tag.DiscCount`.
    pub fn disc_count(&self) -> u32 {
        self.first_number(
            |id3| id3.text_number("TPOS", 1),
            |_| 0,
            XiphComment::disc_count,
            AppleTag::disc_count,
        )
    }

    /// A combined number: the first tag's that is not zero.
    fn first_number(
        &self,
        id3: impl Fn(&Id3Tag) -> u32,
        v1: impl Fn(&Id3v1Tag) -> u32,
        xiph: impl Fn(&XiphComment) -> u32,
        apple: impl Fn(&AppleTag) -> u32,
    ) -> u32 {
        [
            self.id3v2.as_ref().map(&id3),
            self.id3v1.as_ref().map(&v1),
            self.xiph.as_ref().map(&xiph),
            self.apple.as_ref().map(&apple),
        ]
        .into_iter()
        .flatten()
        .find(|value| *value != 0)
        .unwrap_or(0)
    }

    pub fn set_track(&mut self, track: u32) {
        let count = self.id3v2.as_ref().map(|id3| id3.text_number("TRCK", 1));
        if let (Some(id3), Some(count)) = (&mut self.id3v2, count) {
            id3.set_number_frame("TRCK", track, count, 2);
        }
        if let Some(v1) = &mut self.id3v1 {
            v1.track_number = Some(if track < 256 { track as u8 } else { 0 }).filter(|track| *track != 0);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_track(track);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_track(track);
        }
    }

    pub fn set_track_count(&mut self, count: u32) {
        let track = self.id3v2.as_ref().map(|id3| id3.text_number("TRCK", 0));
        if let (Some(id3), Some(track)) = (&mut self.id3v2, track) {
            id3.set_number_frame("TRCK", track, count, 2);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_track_count(count);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_track_count(count);
        }
    }

    pub fn set_disc(&mut self, disc: u32) {
        let count = self.id3v2.as_ref().map(|id3| id3.text_number("TPOS", 1));
        if let (Some(id3), Some(count)) = (&mut self.id3v2, count) {
            id3.set_number_frame("TPOS", disc, count, 1);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_disc(disc);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_disc(disc);
        }
    }

    pub fn set_disc_count(&mut self, count: u32) {
        let disc = self.id3v2.as_ref().map(|id3| id3.text_number("TPOS", 0));
        if let (Some(id3), Some(disc)) = (&mut self.id3v2, disc) {
            id3.set_number_frame("TPOS", disc, count, 1);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_disc_count(count);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_disc_count(count);
        }
    }

    /// `Tag.BeatsPerMinute`.
    pub fn bpm(&mut self) -> u32 {
        if let Some(id3) = &self.id3v2 {
            let bpm = id3
                .text_string("TBPM")
                .and_then(|text| parse_double(&text))
                .filter(|bpm| *bpm >= 0.0);
            if let Some(bpm) = bpm
                .map(|bpm| bpm.round_ties_even() as u32)
                .filter(|bpm| *bpm != 0)
            {
                return bpm;
            }
        }
        if let Some(xiph) = &mut self.xiph {
            let bpm = xiph.bpm();
            if bpm != 0 {
                return bpm;
            }
        }
        self.apple.as_ref().map_or(0, AppleTag::bpm)
    }

    pub fn set_bpm(&mut self, bpm: u32) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_number_frame("TBPM", bpm, 0, 1);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_bpm(bpm);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_bpm(bpm);
        }
    }

    /// `Tag.Copyright`.
    pub fn copyright(&self) -> Option<String> {
        self.first_string(
            |id3| id3.text_string("TCOP"),
            "COPYRIGHT",
            |apple| apple.first_text(names::CPRT),
        )
    }

    pub fn set_copyright(&mut self, copyright: Option<&str>) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_text_frame("TCOP", &[copyright.unwrap_or_default()]);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("COPYRIGHT", &[copyright.unwrap_or_default()]);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_text(names::CPRT, copyright);
        }
    }

    /// A combined string with no ID3v1 part: the first tag's that is not null.
    fn first_string(
        &self,
        id3: impl Fn(&Id3Tag) -> Option<String>,
        xiph_key: &str,
        apple: impl Fn(&AppleTag) -> Option<String>,
    ) -> Option<String> {
        if let Some(value) = self.id3v2.as_ref().and_then(&id3) {
            return Some(value);
        }
        if let Some(xiph) = &self.xiph {
            return xiph.first_field(xiph_key);
        }
        self.apple.as_ref().and_then(apple)
    }

    /// `Tag.Lyrics`.
    pub fn lyrics(&self) -> Option<String> {
        self.first_string(Id3Tag::lyrics, "LYRICS", |apple| apple.first_text(names::LYR))
    }

    pub fn set_lyrics(&mut self, lyrics: Option<&str>) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_lyrics(lyrics);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field("LYRICS", &[lyrics.unwrap_or_default()]);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_text(names::LYR, lyrics);
        }
    }

    /// `Tag.ISRC`. An Ogg file's tag (`GroupedComment`) does not have one.
    pub fn isrc(&self) -> Option<String> {
        if self.format == Format::Ogg {
            return None;
        }
        self.first_string(
            |id3| id3.text_string("TSRC"),
            "ISRC",
            |apple| apple.dash_box(super::tag_writer_extras::APPLE_MEAN, "ISRC"),
        )
    }

    /// `Tag.Publisher`. An Ogg file's tag (`GroupedComment`) does not have one.
    pub fn publisher(&self) -> Option<String> {
        if self.format == Format::Ogg {
            return None;
        }
        self.first_string(
            |id3| id3.text_string("TPUB"),
            "ORGANIZATION",
            |apple| apple.dash_box(super::tag_writer_extras::APPLE_MEAN, "publisher"),
        )
    }

    /// `Tag.MusicBrainzReleaseId`.
    pub fn music_brainz_release_id(&self) -> Option<String> {
        self.first_string(
            |id3| id3.user_text_string("MusicBrainz Album Id", false),
            "MUSICBRAINZ_ALBUMID",
            |apple| apple.dash_box(super::tag_writer_extras::APPLE_MEAN, "MusicBrainz Album Id"),
        )
    }

    pub fn set_music_brainz_release_id(&mut self, id: Option<&str>) {
        self.set_music_brainz("MusicBrainz Album Id", "MUSICBRAINZ_ALBUMID", id);
    }

    /// `Tag.MusicBrainzReleaseGroupId`.
    pub fn music_brainz_release_group_id(&self) -> Option<String> {
        self.first_string(
            |id3| id3.user_text_string("MusicBrainz Release Group Id", false),
            "MUSICBRAINZ_RELEASEGROUPID",
            |apple| {
                apple.dash_box(
                    super::tag_writer_extras::APPLE_MEAN,
                    "MusicBrainz Release Group Id",
                )
            },
        )
    }

    pub fn set_music_brainz_release_group_id(&mut self, id: Option<&str>) {
        self.set_music_brainz("MusicBrainz Release Group Id", "MUSICBRAINZ_RELEASEGROUPID", id);
    }

    fn set_music_brainz(&mut self, name: &str, vorbis: &str, id: Option<&str>) {
        if let Some(id3) = &mut self.id3v2 {
            id3.set_user_text_string(name, id);
        }
        if let Some(xiph) = &mut self.xiph {
            xiph.set_field(vorbis, &[id.unwrap_or_default()]);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_dash_box(super::tag_writer_extras::APPLE_MEAN, name, id);
        }
    }

    /// `Tag.Pictures`.
    pub fn pictures(&self) -> Vec<TagPicture> {
        if let Some(id3) = &self.id3v2 {
            let pictures: Vec<TagPicture> = id3
                .pictures()
                .iter()
                .map(|picture| TagPicture::from_lofty(&picture.picture))
                .collect();
            if !pictures.is_empty() {
                return pictures;
            }
        }
        if self.format == Format::Flac {
            return self
                .flac_pictures
                .iter()
                .map(|(picture, _)| TagPicture::from_lofty(picture))
                .collect();
        }
        if let Some(xiph) = &self.xiph {
            return xiph
                .pictures()
                .iter()
                .map(|(picture, _)| TagPicture::from_lofty(picture))
                .collect();
        }
        self.apple
            .as_ref()
            .map(|apple| apple.pictures().into_iter().map(TagPicture::from_data).collect())
            .unwrap_or_default()
    }

    /// `Tag.Pictures` (set). A FLAC file keeps them in its own picture blocks.
    pub fn set_pictures(&mut self, pictures: &[TagPicture]) {
        let lofty: Vec<Picture> = pictures.iter().map(TagPicture::to_lofty).collect();
        if let Some(id3) = &mut self.id3v2 {
            id3.set_pictures(&lofty);
        }
        if self.format == Format::Flac {
            self.flac_pictures = lofty
                .iter()
                .map(|picture| (picture.clone(), PictureInformation::default()))
                .collect();
        } else if let Some(xiph) = &mut self.xiph {
            xiph.set_pictures(&lofty);
        }
        if let Some(apple) = &mut self.apple {
            apple.set_pictures(&lofty);
        }
    }
}

#[cfg(test)]
mod padding_tests {
    use super::*;
    use crate::tags::test_support::{mp3, write};

    fn retitled(path: &Path, title: &str) -> u64 {
        let mut file = TagFile::open(path).expect("opens");
        file.set_title(Some(title));
        file.save_fixture().expect("saved");
        std::fs::metadata(path).expect("there").len()
    }

    fn tag_size(path: &Path) -> u64 {
        let header = std::fs::read(path).expect("there");
        assert_eq!(&header[..3], b"ID3");
        header[6..10]
            .iter()
            .fold(0u64, |size, byte| (size << 7) | u64::from(*byte))
    }

    /// TagLib#'s rule (`Id3v2.Tag.Render`): a rewritten tag keeps its size on disk while its
    /// frames fit, so an edit in place leaves an MP3 the size the library server saw; frames that
    /// outgrow it get 1024 bytes of padding, as does a tag written where there was none.
    #[test]
    fn a_rewritten_id3v2_tag_keeps_its_size_while_the_frames_fit() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = write(dir.path(), "song.mp3", &mp3());

        let first = retitled(&path, "A");
        assert!(tag_size(&path) >= 1024, "{}", tag_size(&path));

        assert_eq!(retitled(&path, "A much longer title than before"), first);
        assert_eq!(retitled(&path, "B"), first);

        let long = "x".repeat(4000);
        let grown = retitled(&path, &long);
        assert!(grown > first, "{grown} {first}");
        let bytes = std::fs::read(&path).expect("there");
        let tag_end = (10 + tag_size(&path)) as usize;
        // Whatever the frames take, 1024 bytes of padding follow them.
        assert!(bytes[tag_end - 1024..tag_end].iter().all(|byte| *byte == 0));
    }

    fn padding_of(path: &Path) -> Option<usize> {
        let bytes = std::fs::read(path).expect("there");
        let (blocks, _, _) = flac_metadata(&bytes).expect("a FLAC");
        blocks
            .iter()
            .find(|(kind, _)| *kind == 1)
            .map(|(_, range)| range.len() - 4)
    }

    /// TagLib#'s rule for FLAC (`Flac.File.Save`): rewritten metadata keeps its size on disk
    /// while its blocks fit, the padding taking up the rest, so an edit in place leaves a FLAC
    /// the size the library server saw; blocks that outgrow it get 4096 bytes of padding.
    #[test]
    fn rewritten_flac_metadata_keeps_its_size_while_the_blocks_fit() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = write(dir.path(), "song.flac", &crate::tags::test_support::flac());
        let first = retitled(&path, "A");

        assert_eq!(retitled(&path, "A much longer title than before"), first);
        assert_eq!(retitled(&path, "B"), first);
        let audio = TagFile::open(&path).expect("opens");
        assert_eq!(audio.title().as_deref(), Some("B"));

        let long = "x".repeat(first as usize + 100);
        let grown = retitled(&path, &long);
        assert!(grown > first, "{grown} {first}");
        assert_eq!(padding_of(&path), Some(4096));
        assert_eq!(
            TagFile::open(&path).expect("opens").title().as_deref(),
            Some(long.as_str())
        );
    }

    /// TagLib# gives every MPEG file an ID3v1 tag, a blank one when it has nothing to say, so
    /// an edit that leaves it empty (the undo of an ISRC retag) keeps the file the size the
    /// library server saw.
    #[test]
    fn an_mp3_keeps_a_blank_id3v1_tag_across_edits() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = write(dir.path(), "song.mp3", &mp3());
        let mut file = TagFile::open(&path).expect("opens");
        file.set_composers(&["Someone".to_string()]);
        file.save_fixture().expect("saved");
        let first = std::fs::read(&path).expect("there");
        let tail = &first[first.len() - 128..];
        assert_eq!(&tail[..3], b"TAG");
        assert_eq!(tail[127], 255);
        assert!(tail[3..127].iter().all(|byte| *byte == 0));

        let mut file = TagFile::open(&path).expect("opens");
        file.set_composers(&["Someone else".to_string()]);
        file.save_fixture().expect("saved");
        let second = std::fs::read(&path).expect("there");
        assert_eq!(second.len(), first.len());
        // One tag, not a second one after the first.
        assert_ne!(&second[second.len() - 256..second.len() - 253], b"TAG");
        assert_eq!(&second[second.len() - 128..], tail);
    }

    #[test]
    fn open_handle_and_save_to_handle_roundtrip_without_reopening_path() {
        let dir = tempfile::tempdir().expect("a temp dir");
        for (name, bytes) in [
            ("song.flac", crate::tags::test_support::flac()),
            ("song.mp3", mp3()),
        ] {
            let path = write(dir.path(), name, &bytes);
            let mut handle = super::super::save_target::FixtureTarget(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .expect("open rw"),
            );
            let mut tags = TagFile::open_handle(&path, &mut handle).expect("open handle");
            tags.set_title(Some("Handle Title"));
            tags.set_lyrics(Some("[re:Octo]\n[00:01.00]Line"));
            tags.save_to_handle(&mut handle).expect("save handle");
            drop(handle);

            let mut reader = std::fs::File::open(&path).expect("open ro");
            let reread = TagFile::open_handle(&path, &mut reader).expect("reread handle");
            assert_eq!(reread.title().as_deref(), Some("Handle Title"), "{name}");
            assert_eq!(
                reread.lyrics().as_deref(),
                Some("[re:Octo]\n[00:01.00]Line"),
                "{name}"
            );
        }
    }
}
