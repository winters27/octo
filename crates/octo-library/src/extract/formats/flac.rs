//! TagLib's `FLAC::File` as reading needs it: the ID3v2 and ID3v1 tags it also reads, the
//! metadata block scan, the STREAMINFO audio properties, picture blocks, and the tag order
//! Xiph comment, ID3v2, ID3v1. Audio frames are never read.

use super::id3v1::Id3v1Tag;
use super::id3v2::Id3v2Tag;
use super::stream::{Res, Stream};
use super::tag::{Tag, union_properties};
use super::tagutils;
use super::tstring::TStr;
use super::xiph::XiphComment;
use super::{Audio, Opened, TaglibFormat, bytes};

/// `MAX_FLAC_METADATA_BLOCK_COUNT`.
const MAX_BLOCK_COUNT: u32 = 50000;

/// `MetadataBlock::BlockType` values the scan tells apart.
const STREAM_INFO: u8 = 0;
const PADDING: u8 = 1;
const SEEK_TABLE: u8 = 3;
const VORBIS_COMMENT: u8 = 4;
const PICTURE: u8 = 6;

/// The allocator's header word just before a buffer of `allocation` bytes in the 32-bit build
/// (wasi-libc's dlmalloc): the chunk size (the request plus 4, rounded up to 8, at least 16) with
/// its two in-use bits. The low bit says whether the chunk before is in use and can differ; it
/// only ever moves a value that is already past any block's size.
fn malloc_header(allocation: usize) -> [u8; 4] {
    let chunk = allocation.saturating_add(4 + 7) & !7;
    let chunk = u32::try_from(chunk.max(16)).unwrap_or(!7);
    (chunk | 3).to_le_bytes()
}

/// `ByteVector::toUInt(offset)` as the 32-bit build runs it: when `offset + 4` wraps past 2^32 to
/// within the data, the four bytes start before the buffer, in the allocator's header word.
fn wrapped_u32(data: &[u8], header: [u8; 4], pos: u32) -> u32 {
    let end = pos.wrapping_add(4);
    if end < pos && end as usize <= data.len() {
        let end = end as usize;
        let mut word = [0u8; 4];
        word[..4 - end].copy_from_slice(&header[end..]);
        word[4 - end..].copy_from_slice(&data[..end]);
        return u32::from_be_bytes(word);
    }
    bytes::to_u32(data, pos as usize, true)
}

/// `FLAC::Picture::parse`: whether a PICTURE block's lengths fit its data. The sums wrap at
/// 32 bits as TagLib's `unsigned int` arithmetic does. `allocation` is the size of the buffer
/// TagLib holds `data` in: the block's length, or the base64 text a comment's picture was
/// decoded from.
pub(crate) fn picture_parses(data: &[u8], allocation: usize) -> bool {
    if data.len() < 32 {
        return false;
    }
    let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let header = malloc_header(allocation);
    let at = |pos: u32| wrapped_u32(data, header, pos);
    let mut pos: u32 = 4;
    let mime_length = at(pos);
    pos = pos.wrapping_add(4);
    if pos.wrapping_add(mime_length).wrapping_add(24) > size {
        return false;
    }
    pos = pos.wrapping_add(mime_length);
    let description_length = at(pos);
    pos = pos.wrapping_add(4);
    if pos.wrapping_add(description_length).wrapping_add(20) > size {
        return false;
    }
    pos = pos.wrapping_add(description_length);
    // Width, height, color depth and color count.
    pos = pos.wrapping_add(16);
    let data_length = at(pos);
    pos = pos.wrapping_add(4);
    pos.wrapping_add(data_length) <= size
}

/// `FLAC::Properties` from a STREAMINFO block: zeros when the block is under 18 bytes; the
/// length and bitrate stay 0 when they would not fit an `int`.
pub(crate) fn stream_info_audio(data: &[u8], stream_length: i64) -> Audio {
    let mut audio = Audio {
        length_ms: 0,
        channels: 0,
        sample_rate: 0,
        bitrate: 0,
        bits_per_sample: 0,
        codec: TStr::new(),
        pictures: 0,
    };
    if data.len() < 18 {
        return audio;
    }
    let flags = bytes::to_u32(data, 10, true);
    audio.sample_rate = (flags >> 12) as i32;
    audio.channels = ((flags >> 9) & 7) as i32 + 1;
    audio.bits_per_sample = ((flags >> 4) & 31) as i32 + 1;
    let hi = u64::from(flags & 0xf);
    let lo = u64::from(bytes::to_u32(data, 14, true));
    let sample_frames = (hi << 32) | lo;
    if sample_frames > 0 && audio.sample_rate > 0 {
        let length = sample_frames as f64 * 1000.0 / f64::from(audio.sample_rate);
        if length > 0.0 && length < f64::from(i32::MAX) {
            audio.length_ms = (length + 0.5) as i32;
            let bitrate = stream_length as f64 * 8.0 / length;
            if (0.0..f64::from(i32::MAX)).contains(&bitrate) {
                audio.bitrate = (bitrate + 0.5) as i32;
            }
        }
    }
    audio
}

/// `FLAC::File::isSupported`: `fLaC` in the first 1 KB after any ID3v2 tag.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (buffer, _) = tagutils::read_header(s, super::stream::BUFFER_SIZE, true)?;
    Ok(bytes::find(&buffer, b"fLaC", 0, 1) >= 0)
}

/// What `FLAC::File::scan` keeps of the metadata blocks.
struct Scan {
    stream_info: Vec<u8>,
    xiph_comment: Vec<u8>,
    pictures: usize,
    stream_start: i64,
}

/// Streams only the header fields of a FLAC `PICTURE` block via seek (never reading the
/// megabytes of embedded JPEG/PNG payload) using the exact same wrapping-u32 and dlmalloc
/// header-word semantics as [`picture_parses`].
fn picture_parses_stream(s: &mut Stream<'_>, block_start: i64, block_length: u32) -> Res<bool> {
    if block_length < 32 {
        return Ok(false);
    }
    let size = block_length;
    let header = malloc_header(block_length as usize);
    let read_u32_at = |s: &mut Stream<'_>, pos: u32| -> Res<u32> {
        let end = pos.wrapping_add(4);
        if end < pos && end <= size {
            let end_usize = end as usize;
            let mut word = [0u8; 4];
            word[..4 - end_usize].copy_from_slice(&header[end_usize..]);
            if end_usize > 0 {
                s.seek_to(block_start);
                let head = s.read_block(end_usize)?;
                let n = head.len().min(end_usize);
                word[4 - end_usize..4 - end_usize + n].copy_from_slice(&head[..n]);
            }
            return Ok(u32::from_be_bytes(word));
        }
        if pos >= size {
            return Ok(0);
        }
        let avail = (size - pos).min(4) as usize;
        s.seek_to(block_start + i64::from(pos));
        let b = s.read_block(avail)?;
        Ok(bytes::to_u32(&b, 0, true))
    };

    let mut pos: u32 = 4;
    let mime_length = read_u32_at(s, pos)?;
    pos = pos.wrapping_add(4);
    if pos.wrapping_add(mime_length).wrapping_add(24) > size {
        return Ok(false);
    }
    pos = pos.wrapping_add(mime_length);
    let description_length = read_u32_at(s, pos)?;
    pos = pos.wrapping_add(4);
    if pos.wrapping_add(description_length).wrapping_add(20) > size {
        return Ok(false);
    }
    pos = pos.wrapping_add(description_length);
    // Width, height, color depth and color count.
    pos = pos.wrapping_add(16);
    let data_length = read_u32_at(s, pos)?;
    pos = pos.wrapping_add(4);
    Ok(pos.wrapping_add(data_length) <= size)
}

/// `FLAC::File::scan`: the blocks after the first `fLaC` at or after the ID3v2 tag; `None`
/// when the file is not valid.
fn scan(s: &mut Stream<'_>, from: i64) -> Res<Option<Scan>> {
    let mut next = s.find(b"fLaC", from, &[])?;
    if next < 0 {
        return Ok(None);
    }
    next += 4;
    let file_len = s.length();
    let mut found = Scan {
        stream_info: Vec::new(),
        xiph_comment: Vec::new(),
        pictures: 0,
        stream_start: 0,
    };
    let mut block_count: u32 = 0;
    let mut first = true;
    loop {
        if block_count >= MAX_BLOCK_COUNT {
            return Ok(None);
        }
        block_count += 1;
        s.seek_to(next);
        let header = s.read_block(4)?;
        if header.len() != 4 {
            return Ok(None);
        }
        let block_type = header[0] & 0x7f;
        let is_last = header[0] & 0x80 != 0;
        let block_length = bytes::to_u32_len(&header, 1, 3, true);
        // The first block must be STREAMINFO; it is always kept, so later blocks never see an
        // empty block list.
        if first && block_type != STREAM_INFO {
            return Ok(None);
        }
        if block_length == 0 && block_type != PADDING && block_type != SEEK_TABLE {
            return Ok(None);
        }
        let body_start = next + 4;
        let block_end = body_start + i64::from(block_length);
        if block_end > file_len {
            return Ok(None);
        }
        if first {
            let data = s.read_block(block_length as usize)?;
            if data.len() != block_length as usize {
                return Ok(None);
            }
            found.stream_info = data;
        } else if block_type == VORBIS_COMMENT && found.xiph_comment.is_empty() {
            // Only the first VORBIS_COMMENT block is read.
            let data = s.read_block(block_length as usize)?;
            if data.len() != block_length as usize {
                return Ok(None);
            }
            found.xiph_comment = data;
        } else if block_type == PICTURE {
            // Validate PICTURE metadata lengths by seeking without downloading megabytes of art.
            if picture_parses_stream(s, body_start, block_length)? {
                s.mark_picture(body_start, u64::from(block_length))?;
                found.pictures += 1;
            }
        }
        // PADDING, SEEKTABLE, APPLICATION, CUESHEET, and duplicate VORBIS_COMMENT blocks are
        // skipped via `next` without reading their bodies.
        first = false;
        next = block_end;
        if is_last {
            break;
        }
    }
    found.stream_start = next;
    Ok(Some(found))
}

/// `FLAC::File(stream, true, Fast)`, kept only when it is valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let id3v2_location = tagutils::find_id3v2(s)?;
    let mut id3v2 = None;
    let mut id3v2_size: i64 = 0;
    if id3v2_location >= 0 {
        let tag = Id3v2Tag::read(s, id3v2_location)?;
        id3v2_size = i64::from(tag.complete_tag_size());
        id3v2 = Some(tag);
    }

    let from = if id3v2_location >= 0 {
        id3v2_location + id3v2_size
    } else {
        0
    };
    let Some(found) = scan(s, from)? else {
        return Ok(None);
    };

    // Only probe EOF for a legacy ID3v1 tail when the FLAC file has no Vorbis comment block,
    // eliminating an unnecessary EOF seek/RTT on normal tagged FLAC libraries.
    let (id3v1_location, id3v1) = if found.xiph_comment.is_empty() {
        let loc = tagutils::find_id3v1(s)?;
        let tag = if loc >= 0 {
            Some(Id3v1Tag::read(s, loc)?)
        } else {
            None
        };
        (loc, tag)
    } else {
        (-1, None)
    };
    let xiph = if found.xiph_comment.is_empty() {
        XiphComment::new()
    } else {
        XiphComment::parse(&found.xiph_comment)
    };

    let stream_length = if id3v1_location >= 0 {
        id3v1_location - found.stream_start
    } else {
        s.length() - found.stream_start
    };
    let mut audio = stream_info_audio(&found.stream_info, stream_length);
    // `FLAC::File::complexProperties("PICTURE")` lists PICTURE blocks only, never the pictures
    // of the Xiph comment.
    audio.pictures = found.pictures;

    let tags: [Option<&dyn Tag>; 3] = [
        Some(&xiph),
        id3v2.as_ref().map(|t| t as &dyn Tag),
        id3v1.as_ref().map(|t| t as &dyn Tag),
    ];
    Ok(Some(Opened {
        format: TaglibFormat::Flac,
        tags: union_properties(&tags).rows(),
        raw: None,
        audio: Some(audio),
    }))
}
