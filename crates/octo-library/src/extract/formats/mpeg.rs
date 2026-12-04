//! TagLib's MPEG file (`MPEG::File`, `MPEG::Header`, `MPEG::Properties`, `MPEG::XingHeader`):
//! MPEG 1, 2 and 2.5 layer I to III streams and ADTS AAC, with an ID3v2 tag at the start and
//! APE and ID3v1 tags at the end, read in the fast style.

use super::ape_tag::EndTags;
use super::bytes;
use super::id3v2::Id3v2Tag;
use super::stream::{BUFFER_SIZE, Res, Stream};
use super::tag::{Tag, union_pictures, union_properties};
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// `MPEG::Header::Version`.
const VERSION_1: u8 = 0;
const VERSION_2: u8 = 1;
const VERSION_2_5: u8 = 2;
const VERSION_4: u8 = 3;

/// `MPEG::Header::SingleChannel`.
const SINGLE_CHANNEL: u8 = 3;

const ADTS_SAMPLE_RATES: [i32; 16] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350, 0, 0, 0,
];

const BITRATES: [[[i32; 16]; 3]; 2] = [
    [
        [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0,
        ],
        [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
        ],
        [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ],
    ],
    [
        [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0,
        ],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0],
    ],
];

const SAMPLE_RATES: [[i32; 4]; 3] = [
    [44100, 48000, 32000, 0],
    [22050, 24000, 16000, 0],
    [11025, 12000, 8000, 0],
];

/// Samples a frame of each layer holds: MPEG 1, then MPEG 2 and 2.5.
const SAMPLES_PER_FRAME: [(i32, i32); 3] = [(384, 384), (1152, 1152), (1152, 576)];
const PADDING_SIZE: [i32; 3] = [4, 1, 1];

/// `isFrameSync`: 0xFF, then a byte with its top three bits set that is not 0xFF.
fn is_frame_sync(bytes: &[u8], offset: usize) -> bool {
    let b1 = bytes[offset];
    let b2 = bytes[offset + 1];
    b1 == 0xff && b2 != 0xff && (b2 & 0xe0) == 0xe0
}

/// `MPEG::Header`: the fields reading uses. A parse that stops early keeps what it set.
#[derive(Clone, Copy, Debug)]
struct Header {
    valid: bool,
    version: u8,
    layer: i32,
    bitrate: i32,
    sample_rate: i32,
    channel_mode: u8,
    channel_configuration: u8,
    frame_length: i32,
    samples_per_frame: i32,
}

impl Header {
    fn is_adts(&self) -> bool {
        self.layer == 0 && (self.version == VERSION_2 || self.version == VERSION_4)
    }

    /// `MPEG::Header(file, offset, checkLength)`.
    fn parse(s: &mut Stream<'_>, offset: i64, check_length: bool) -> Res<Header> {
        let mut h = Header {
            valid: false,
            version: VERSION_1,
            layer: 0,
            bitrate: 0,
            sample_rate: 0,
            channel_mode: 0,
            channel_configuration: 0,
            frame_length: 0,
            samples_per_frame: 0,
        };
        s.seek_to(offset);
        let data = s.read_block(4)?;
        if data.len() < 4 || !is_frame_sync(&data, 0) {
            return Ok(h);
        }
        let version_bits = (data[1] >> 3) & 0x03;
        h.version = match version_bits {
            0 => VERSION_2_5,
            2 => VERSION_2,
            3 => VERSION_1,
            _ => return Ok(h),
        };
        match (data[1] >> 1) & 0x03 {
            1 => h.layer = 3,
            2 => h.layer = 2,
            3 => h.layer = 1,
            _ => {
                if version_bits == 2 {
                    h.version = VERSION_4;
                } else if version_bits == 3 {
                    h.version = VERSION_2;
                } else {
                    return Ok(h);
                }
                h.layer = 0;
            }
        }
        if h.is_adts() {
            h.sample_rate = ADTS_SAMPLE_RATES[usize::from((data[2] >> 2) & 0x0f)];
            h.samples_per_frame = 1024;
            h.channel_configuration = ((data[3] >> 6) & 0x03) | ((data[2] << 2) & 0x04);
            h.channel_mode = if h.channel_configuration == 1 {
                SINGLE_CHANNEL
            } else {
                0
            };
            let frame_length_data = s.read_block(2)?;
            if frame_length_data.len() >= 2 {
                h.frame_length = i32::from(data[3] & 0x3) << 11
                    | i32::from(frame_length_data[0]) << 3
                    | i32::from(frame_length_data[1]) >> 5;
                h.bitrate = (f64::from(h.frame_length * h.sample_rate) / 1024.0 + 0.5) as i32 * 8 / 1000;
            }
        } else {
            let version_index = usize::from(h.version != VERSION_1);
            let layer_index = if h.layer > 0 { (h.layer - 1) as usize } else { 0 };
            h.bitrate = BITRATES[version_index][layer_index][usize::from((data[2] >> 4) & 0x0f)];
            if h.bitrate == 0 {
                return Ok(h);
            }
            h.sample_rate = SAMPLE_RATES[usize::from(h.version)][usize::from((data[2] >> 2) & 0x03)];
            if h.sample_rate == 0 {
                return Ok(h);
            }
            h.channel_mode = (data[3] >> 6) & 0x03;
            let padded = data[2] & 0x02 != 0;
            let samples = SAMPLES_PER_FRAME[layer_index];
            h.samples_per_frame = if version_index == 1 { samples.1 } else { samples.0 };
            h.frame_length = h.samples_per_frame * h.bitrate * 125 / h.sample_rate;
            if padded {
                h.frame_length += PADDING_SIZE[layer_index];
            }
        }
        if check_length {
            if h.frame_length == 0 {
                return Ok(h);
            }
            s.seek_to(offset + i64::from(h.frame_length));
            let next = s.read_block(4)?;
            if next.len() < 4 {
                return Ok(h);
            }
            const HEADER_MASK: u32 = 0xfffe_0c00;
            if bytes::to_u32(&data, 0, true) & HEADER_MASK != bytes::to_u32(&next, 0, true) & HEADER_MASK {
                return Ok(h);
            }
        }
        h.valid = true;
        Ok(h)
    }
}

/// `MPEG::XingHeader`: the frame count and stream size of a Xing, Info or VBRI header, or
/// `None` when the header is missing, short or has a zero.
fn xing_header(data: &[u8]) -> Option<(u32, u32)> {
    let mut offset = bytes::find(data, b"Xing", 0, 1);
    if offset < 0 {
        offset = bytes::find(data, b"Info", 0, 1);
    }
    let (frames, size) = if offset >= 0 {
        let offset = offset as usize;
        if data.len() < offset + 16 || (data[offset + 7] & 0x03) != 0x03 {
            return None;
        }
        (
            bytes::to_u32(data, offset + 8, true),
            bytes::to_u32(data, offset + 12, true),
        )
    } else {
        let offset = bytes::find(data, b"VBRI", 0, 1);
        if offset < 0 {
            return None;
        }
        let offset = offset as usize;
        if data.len() < offset + 32 {
            return None;
        }
        (
            bytes::to_u32(data, offset + 14, true),
            bytes::to_u32(data, offset + 10, true),
        )
    };
    (frames > 0 && size > 0).then_some((frames, size))
}

/// `MPEG::File::nextFrameOffset`: the first offset at or after `position` where a frame header
/// passes the length check, or -1. A sync pair can span two buffers.
fn next_frame_offset(s: &mut Stream<'_>, mut position: i64) -> Res<i64> {
    let mut sync = [0u8; 2];
    loop {
        s.seek_to(position);
        let buffer = s.read_block(BUFFER_SIZE)?;
        if buffer.is_empty() {
            return Ok(-1);
        }
        for (i, byte) in buffer.iter().enumerate() {
            sync[0] = sync[1];
            sync[1] = *byte;
            if is_frame_sync(&sync, 0) {
                let at = position + i as i64 - 1;
                if Header::parse(s, at, true)?.valid {
                    return Ok(at);
                }
            }
        }
        position += BUFFER_SIZE as i64;
    }
}

/// `MPEG::File::previousFrameOffset`: searching back from `position`, the end of the last
/// frame whose header passes the length check, or -1.
fn previous_frame_offset(s: &mut Stream<'_>, mut position: i64) -> Res<i64> {
    let mut sync = [0u8; 2];
    while position > 0 {
        let length = position.min(BUFFER_SIZE as i64);
        position -= length;
        s.seek_to(position);
        let buffer = s.read_block(length as usize)?;
        for (i, byte) in buffer.iter().enumerate().rev() {
            sync[1] = sync[0];
            sync[0] = *byte;
            if is_frame_sync(&sync, 0) {
                let header = Header::parse(s, position + i as i64, true)?;
                if header.valid {
                    return Ok(position + i as i64 + i64::from(header.frame_length));
                }
            }
        }
    }
    Ok(-1)
}

/// `MPEG::Properties` in the fast style.
struct Properties {
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    layer: i32,
    version: u8,
}

impl Properties {
    fn is_adts(&self) -> bool {
        self.layer == 0 && (self.version == VERSION_2 || self.version == VERSION_4)
    }

    fn read(s: &mut Stream<'_>, first_frame: i64, last_frame_from: i64) -> Res<Properties> {
        let mut p = Properties {
            length: 0,
            bitrate: 0,
            sample_rate: 0,
            channels: 0,
            layer: 0,
            version: VERSION_1,
        };
        if first_frame < 0 {
            return Ok(p);
        }
        let first = Header::parse(s, first_frame, false)?;
        s.seek_to(first_frame);
        let frame = s.read_block(first.frame_length as usize)?;
        let xing = xing_header(&frame);
        if let Some((frames, size)) = xing.filter(|_| first.samples_per_frame > 0 && first.sample_rate > 0) {
            let time_per_frame = f64::from(first.samples_per_frame) * 1000.0 / f64::from(first.sample_rate);
            let length = time_per_frame * f64::from(frames);
            if length > 0.0 && length < f64::from(i32::MAX) {
                p.length = (length + 0.5) as i32;
                let bitrate = f64::from(size) * 8.0 / length;
                if (0.0..f64::from(i32::MAX)).contains(&bitrate) {
                    p.bitrate = (bitrate + 0.5) as i32;
                }
            }
        } else {
            // The fast style leaves an ADTS stream without bitrate and length.
            let bitrate = if first.is_adts() { 0 } else { first.bitrate };
            if bitrate > 0 {
                p.bitrate = bitrate;
                let last_frame = previous_frame_offset(s, last_frame_from)?;
                if last_frame >= 0 {
                    let last = Header::parse(s, last_frame, false)?;
                    let stream_length = last_frame - first_frame + i64::from(last.frame_length);
                    if stream_length > 0 {
                        let length = stream_length as f64 * 8.0 / f64::from(p.bitrate);
                        if length > 0.0 && length < f64::from(i32::MAX) {
                            p.length = (length + 0.5) as i32;
                        }
                    }
                }
            }
        }
        p.sample_rate = first.sample_rate;
        p.channels = match first.channel_configuration {
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 4,
            5 => 5,
            6 => 6,
            7 => 8,
            _ => {
                if first.channel_mode == SINGLE_CHANNEL {
                    1
                } else {
                    2
                }
            }
        };
        p.version = first.version;
        p.layer = first.layer;
        Ok(p)
    }

    /// go-taglib's `extract_codec` for MPEG.
    fn codec(&self) -> TStr {
        if self.is_adts() {
            return TStr::lit("AAC");
        }
        match self.layer {
            1 => TStr::lit("MP1"),
            2 => TStr::lit("MP2"),
            3 => TStr::lit("MP3"),
            _ => TStr::new(),
        }
    }
}

/// `MPEG::File::isSupported`: a frame header that passes the length check in the first 1 KB
/// after any ID3v2 tag.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (buffer, header_offset) = tagutils::read_header(s, BUFFER_SIZE, true)?;
    if buffer.is_empty() {
        return Ok(false);
    }
    let original = s.tell();
    for i in 0..buffer.len() - 1 {
        if is_frame_sync(&buffer, i) && Header::parse(s, header_offset + i as i64, true)?.valid {
            s.seek_to(original);
            return Ok(true);
        }
    }
    s.seek_to(original);
    Ok(false)
}

/// `MPEG::File(stream, true, Fast)`: always valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    // `findID3v2` in the fast style: only a tag at the very start.
    s.seek_to(0);
    let id3v2_location = if s.read_block(3)? == tagutils::ID3V2_ID {
        0
    } else {
        -1
    };
    let id3v2 = if id3v2_location >= 0 {
        Some(Id3v2Tag::read(s, id3v2_location)?)
    } else {
        None
    };
    let end = EndTags::read(s)?;

    let first_from = match &id3v2 {
        Some(tag) => id3v2_location + i64::from(tag.complete_tag_size()),
        None => 0,
    };
    let first_frame = next_frame_offset(s, first_from)?;
    let last_from = if end.ape_location >= 0 {
        end.ape_location - 1
    } else if end.id3v1_location >= 0 {
        end.id3v1_location - 1
    } else {
        s.length()
    };
    let properties = Properties::read(s, first_frame, last_from)?;

    let [ape, id3v1] = end.tags();
    let tags: [Option<&dyn Tag>; 3] = [id3v2.as_ref().map(|t| t as &dyn Tag), ape, id3v1];
    let raw = id3v2.as_ref().map_or_else(Vec::new, Id3v2Tag::raw_rows);
    Ok(Some(Opened {
        format: TaglibFormat::Mpeg,
        tags: union_properties(&tags).rows(),
        raw: Some(raw),
        audio: Some(Audio {
            length_ms: properties.length,
            channels: properties.channels,
            sample_rate: properties.sample_rate,
            bitrate: properties.bitrate,
            bits_per_sample: 0,
            codec: properties.codec(),
            pictures: union_pictures(&tags),
        }),
    }))
}
