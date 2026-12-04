//! TagLib's Monkey's Audio file (`APE::File`, `APE::Properties`): the "MAC " descriptor of
//! version 3.98 and later and the older header, with APE and ID3v1 tags at the end.

use super::ape_tag::EndTags;
use super::bytes;
use super::stream::{BUFFER_SIZE, From, Res, Stream};
use super::tag::{union_pictures, union_properties};
use super::tagutils::{self, Id3v2Header};
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// The ID3v2 tag at the start of the files that skip it: where it starts and its size as a
/// 32-bit `long`, or `None`.
pub(crate) fn leading_id3v2(s: &mut Stream<'_>) -> Res<Option<(i64, i32)>> {
    let location = tagutils::find_id3v2(s)?;
    if location < 0 {
        return Ok(None);
    }
    s.seek_to(location);
    let header = Id3v2Header::parse(&s.read_block(10)?);
    Ok(Some((location, header.complete_tag_size() as i32)))
}

/// Seeks to the audio data after any ID3v2 tag and gives the audio data's length.
pub(crate) fn seek_past_id3v2(s: &mut Stream<'_>, id3v2: Option<(i64, i32)>, stream_end: i64) -> i64 {
    match id3v2 {
        Some((location, size)) => {
            let start = location + i64::from(size);
            s.seek_to(start);
            stream_end - start
        }
        None => {
            s.seek_to(0);
            stream_end
        }
    }
}

/// `headerVersion`: the version after "MAC ", or -1.
fn header_version(header: &[u8]) -> i32 {
    if header.len() < 6 || !bytes::starts_with(header, b"MAC ") {
        return -1;
    }
    i32::from(bytes::to_u16(header, 4, false))
}

#[derive(Default)]
struct Properties {
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    bits_per_sample: i32,
    sample_frames: u32,
    version: i32,
}

impl Properties {
    /// `APE::Properties::read`, from the stream's position.
    fn read(s: &mut Stream<'_>, stream_length: i64) -> Res<Properties> {
        let mut p = Properties::default();
        let mut offset = s.tell();
        let mut version = header_version(&s.read_block(6)?);
        if version < 0 {
            offset = s.find(b"MAC ", offset, &[])?;
            s.seek_to(offset);
            version = header_version(&s.read_block(6)?);
        }
        if version < 0 {
            return Ok(p);
        }
        p.version = version;
        if p.version >= 3980 {
            p.analyze_current(s)?;
        } else {
            p.analyze_old(s)?;
        }
        if p.sample_frames > 0 && p.sample_rate > 0 {
            let length = f64::from(p.sample_frames) * 1000.0 / f64::from(p.sample_rate);
            if length > 0.0 && length < f64::from(i32::MAX) {
                p.length = (length + 0.5) as i32;
                let bitrate = stream_length as f64 * 8.0 / length;
                if (0.0..f64::from(i32::MAX)).contains(&bitrate) {
                    p.bitrate = (bitrate + 0.5) as i32;
                }
            }
        }
        Ok(p)
    }

    /// `analyzeCurrent`: the descriptor, then the header it points to.
    fn analyze_current(&mut self, s: &mut Stream<'_>) -> Res<()> {
        s.seek(2, From::Current);
        let descriptor = s.read_block(44)?;
        if descriptor.len() < 44 {
            return Ok(());
        }
        // Unsigned: a descriptor size under 52 seeks about 4 GB ahead.
        let descriptor_bytes = bytes::to_u32(&descriptor, 0, false);
        if descriptor_bytes != 52 {
            s.seek(i64::from(descriptor_bytes.wrapping_sub(52)), From::Current);
        }
        let header = s.read_block(24)?;
        if header.len() < 24 {
            return Ok(());
        }
        self.channels = i32::from(bytes::to_i16(&header, 18, false));
        self.sample_rate = bytes::to_u32(&header, 20, false) as i32;
        self.bits_per_sample = i32::from(bytes::to_i16(&header, 16, false));
        let total_frames = bytes::to_u32(&header, 12, false);
        if total_frames == 0 {
            return Ok(());
        }
        let blocks_per_frame = bytes::to_u32(&header, 4, false);
        let final_frame_blocks = bytes::to_u32(&header, 8, false);
        self.sample_frames = (total_frames - 1)
            .wrapping_mul(blocks_per_frame)
            .wrapping_add(final_frame_blocks);
        Ok(())
    }

    /// `analyzeOld`: the header before version 3.98, then the WAVE format chunk for the bits.
    fn analyze_old(&mut self, s: &mut Stream<'_>) -> Res<()> {
        let header = s.read_block(26)?;
        if header.len() < 26 {
            return Ok(());
        }
        let total_frames = bytes::to_u32(&header, 18, false);
        if total_frames == 0 {
            return Ok(());
        }
        let compression_level = bytes::to_i16(&header, 0, false);
        let blocks_per_frame: u32 = if self.version >= 3950 {
            73728 * 4
        } else if self.version >= 3900 || (self.version >= 3800 && compression_level == 4000) {
            73728
        } else {
            9216
        };
        self.channels = i32::from(bytes::to_i16(&header, 4, false));
        self.sample_rate = bytes::to_u32(&header, 6, false) as i32;
        let final_frame_blocks = bytes::to_u32(&header, 22, false);
        self.sample_frames = (total_frames - 1)
            .wrapping_mul(blocks_per_frame)
            .wrapping_add(final_frame_blocks);
        s.seek(16, From::Current);
        let fmt = s.read_block(28)?;
        if fmt.len() < 28 || !bytes::starts_with(&fmt, b"WAVEfmt ") {
            return Ok(());
        }
        self.bits_per_sample = i32::from(bytes::to_i16(&fmt, 26, false));
        Ok(())
    }
}

/// `APE::File::isSupported`: "MAC " in the first 1 KB after any ID3v2 tag.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (buffer, _) = tagutils::read_header(s, BUFFER_SIZE, true)?;
    Ok(bytes::find(&buffer, b"MAC ", 0, 1) >= 0)
}

/// `APE::File(stream, true)`: always valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let id3v2 = leading_id3v2(s)?;
    let end = EndTags::read(s)?;
    let stream_end = end.stream_end(s);
    let stream_length = seek_past_id3v2(s, id3v2, stream_end);
    let p = Properties::read(s, stream_length)?;
    let tags = end.tags();
    Ok(Some(Opened {
        format: TaglibFormat::Ape,
        tags: union_properties(&tags).rows(),
        raw: None,
        audio: Some(Audio {
            length_ms: p.length,
            channels: p.channels,
            sample_rate: p.sample_rate,
            bitrate: p.bitrate,
            bits_per_sample: p.bits_per_sample,
            codec: TStr::new(),
            pictures: union_pictures(&tags),
        }),
    }))
}
