//! TagLib's DSDIFF reader: the root chunks after the `FRM8` header at the stream's position,
//! the chunks inside `PROP`, `DST ` and `DIIN`, the ID3v2 tag (at the root or inside `PROP`) and
//! the DIIN tag's title and artist.

use super::bytes;
use super::id3v2::Id3v2Tag;
use super::property_map::PropertyMap;
use super::stream::{From, Res, Stream};
use super::tag::{Tag, union_pictures, union_properties};
use super::tagutils;
use super::tstring::{Enc, TStr};
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// One chunk: its data starts at `offset` and runs `size` bytes.
struct Chunk64 {
    name: Vec<u8>,
    offset: u64,
    size: u64,
}

/// `isValidChunkID`: four bytes from 32 to 126.
fn is_valid_chunk_id(name: &[u8]) -> bool {
    name.len() == 4 && name.iter().all(|c| (32..=126).contains(c))
}

/// `chunkFits`: `size` bytes from `offset` end at or before `end`.
fn chunk_fits(offset: i64, size: u64, end: u64) -> bool {
    let Ok(position) = u64::try_from(offset) else {
        return false;
    };
    position <= end && size <= end - position
}

/// `DSDIFF::DIIN::Tag`: a title and an artist.
#[derive(Default)]
struct DiinTag {
    title: TStr,
    artist: TStr,
}

impl Tag for DiinTag {
    fn title(&self) -> TStr {
        self.title.clone()
    }
    fn artist(&self) -> TStr {
        self.artist.clone()
    }
    fn album(&self) -> TStr {
        TStr::new()
    }
    fn comment(&self) -> TStr {
        TStr::new()
    }
    fn genre(&self) -> TStr {
        TStr::new()
    }
    fn year(&self) -> u32 {
        0
    }
    fn track(&self) -> u32 {
        0
    }

    /// Both keys, each with one value even when it is empty.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        map.replace(&TStr::lit("TITLE"), vec![self.title.clone()]);
        map.replace(&TStr::lit("ARTIST"), vec![self.artist.clone()]);
        map
    }
}

/// `DSDIFF::File::isSupported`.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 16, false)?;
    Ok(bytes::starts_with(&id, b"FRM8") && bytes::contains_at(&id, b"DSD ", 12, 0, usize::MAX))
}

/// Reads one chunk list from the stream's position up to `end`: the chunks, and `false` when
/// a chunk has a bad id or does not fit. A chunk at an odd end skips one zero padding byte.
fn read_chunks(s: &mut Stream<'_>, end: u64) -> Res<(Vec<Chunk64>, bool)> {
    let mut chunks = Vec::new();
    while chunk_fits(s.tell(), 12, end) {
        let name = s.read_block(4)?;
        let size = bytes::to_u64(&s.read_block(8)?, 0, true);
        if !is_valid_chunk_id(&name) || !chunk_fits(s.tell(), size, end) {
            return Ok((chunks, false));
        }
        let offset = u64::try_from(s.tell()).unwrap_or(0);
        s.seek(i64::try_from(size).unwrap_or(i64::MAX), From::Current);
        skip_padding(s)?;
        chunks.push(Chunk64 { name, offset, size });
    }
    Ok((chunks, true))
}

/// The padding check after a chunk: at an odd position, a zero byte is skipped and any other
/// byte (or the end of the file) is left in place.
fn skip_padding(s: &mut Stream<'_>) -> Res<()> {
    let position = s.tell();
    if position & 1 != 0 {
        let byte = s.read_block(1)?;
        if byte.len() != 1 || byte[0] != 0 {
            s.seek_to(position);
        }
    }
    Ok(())
}

/// The 4-byte big-endian length and the Latin-1 text after it, when the length fits the chunk.
fn read_diin_text(s: &mut Stream<'_>, chunk: &Chunk64) -> Res<Option<TStr>> {
    s.seek_to(i64::try_from(chunk.offset).unwrap_or(i64::MAX));
    let length = bytes::to_u32_len(&s.read_block(4)?, 0, 4, true);
    if u64::from(length) <= chunk.size {
        let text = s.read_block(length as usize)?;
        return Ok(Some(TStr::from_bytes(&text, Enc::Latin1)));
    }
    Ok(None)
}

/// `DSDIFF::File::read`: `None` when a chunk is broken or there is no `PROP` chunk.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    s.read_block(4)?;
    s.read_block(8)?;
    s.read_block(4)?;

    let file_length = u64::try_from(s.length()).unwrap_or(0);
    let (chunks, mut valid) = read_chunks(s, file_length)?;

    let mut length_dsd_samples: u64 = 0;
    let mut audio_data_size: u64 = 0;
    let mut dst_num_frames: u32 = 0;
    let mut dst_frame_rate: u16 = 0;
    let mut has_prop = false;
    let mut prop_children: Vec<Chunk64> = Vec::new();
    let mut has_diin = false;
    let mut diin_children: Vec<Chunk64> = Vec::new();
    let mut id3v2: Option<Id3v2Tag> = None;

    for chunk in &chunks {
        s.step()?;
        let end = chunk.offset.wrapping_add(chunk.size);
        let start = i64::try_from(chunk.offset).unwrap_or(i64::MAX);
        if chunk.name == b"DSD " {
            length_dsd_samples = chunk.size.wrapping_mul(8);
            audio_data_size = chunk.size;
        } else if chunk.name == b"DST " {
            s.seek_to(start);
            audio_data_size = chunk.size;
            while chunk_fits(s.tell(), 12, end) {
                let name = s.read_block(4)?;
                let size = bytes::to_u64(&s.read_block(8)?, 0, true);
                if !is_valid_chunk_id(&name) || !chunk_fits(s.tell(), size, end) {
                    valid = false;
                    break;
                }
                if name == b"FRTE" {
                    dst_num_frames = bytes::to_u32(&s.read_block(4)?, 0, true);
                    dst_frame_rate = bytes::to_u16(&s.read_block(2)?, 0, true);
                    break;
                }
                s.seek(i64::try_from(size).unwrap_or(i64::MAX), From::Current);
                skip_padding(s)?;
            }
        } else if chunk.name == b"PROP" {
            has_prop = true;
            s.seek_to(start.saturating_add(4));
            let (children, fits) = read_chunks(s, end)?;
            prop_children.extend(children);
            valid &= fits;
        } else if chunk.name == b"DIIN" {
            has_diin = true;
            s.seek_to(start);
            let (children, fits) = read_chunks(s, end)?;
            diin_children.extend(children);
            valid &= fits;
        } else if chunk.name == b"ID3 " || chunk.name == b"id3 " {
            id3v2 = Some(Id3v2Tag::read(s, start)?);
        }
    }

    if !valid || !has_prop {
        return Ok(None);
    }

    let mut sample_rate: u32 = 0;
    let mut channels: u16 = 0;
    for child in &prop_children {
        s.step()?;
        let start = i64::try_from(child.offset).unwrap_or(i64::MAX);
        if child.name == b"ID3 " || child.name == b"id3 " {
            if id3v2.is_none() {
                id3v2 = Some(Id3v2Tag::read(s, start)?);
            }
        } else if child.name == b"FS  " {
            s.seek_to(start);
            sample_rate = bytes::to_u32_len(&s.read_block(4)?, 0, 4, true);
        } else if child.name == b"CHNL" {
            s.seek_to(start);
            channels = bytes::to_i16(&s.read_block(2)?, 0, true) as u16;
        }
    }

    let mut diin = DiinTag::default();
    if has_diin {
        for child in &diin_children {
            s.step()?;
            if child.name == b"DITI" {
                if let Some(title) = read_diin_text(s, child)? {
                    diin.title = title;
                }
            } else if child.name == b"DIAR"
                && let Some(artist) = read_diin_text(s, child)?
            {
                diin.artist = artist;
            }
        }
    }

    if length_dsd_samples == 0 {
        if dst_frame_rate > 0 {
            length_dsd_samples =
                u64::from(dst_num_frames).wrapping_mul(u64::from(sample_rate)) / u64::from(dst_frame_rate);
        }
    } else if channels > 0 {
        length_dsd_samples /= u64::from(channels);
    }
    let bitrate = audio_data_size
        .wrapping_mul(8)
        .wrapping_mul(u64::from(sample_rate))
        .checked_div(length_dsd_samples)
        .map_or(0, |bits| (bits / 1000) as i32);

    let rate = sample_rate as i32;
    let mut length_ms: i32 = 0;
    if rate > 0 && length_dsd_samples > 0 {
        let milliseconds = length_dsd_samples as f64 * 1000.0 / f64::from(rate) + 0.5;
        if milliseconds < f64::from(i32::MAX) {
            length_ms = milliseconds as i32;
        }
    }

    // A file without an ID3v2 chunk gets an empty ID3v2 tag, which no union call picks.
    let tags: [Option<&dyn Tag>; 2] = [id3v2.as_ref().map(|tag| tag as &dyn Tag), Some(&diin)];
    Ok(Some(Opened {
        format: TaglibFormat::Dsdiff,
        tags: union_properties(&tags).rows(),
        raw: None,
        audio: Some(Audio {
            length_ms,
            channels: i32::from(channels),
            sample_rate: rate,
            bitrate,
            bits_per_sample: 1,
            codec: TStr::new(),
            pictures: union_pictures(&tags),
        }),
    }))
}
