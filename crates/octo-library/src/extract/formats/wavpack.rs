//! TagLib's WavPack file (`WavPack::File`, `WavPack::Properties`): the "wvpk" blocks up to the
//! final block of the first set, with APE and ID3v1 tags at the end.

use super::ape_tag::EndTags;
use super::bytes;
use super::stream::{Res, Stream};
use super::tag::{union_pictures, union_properties};
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

const BYTES_STORED: u32 = 3;
const MONO_FLAG: u32 = 4;
const DSD_FLAG: u32 = 0x8000_0000;
const SHIFT_LSB: u32 = 13;
const SHIFT_MASK: u32 = 0x1f << SHIFT_LSB;
const SRATE_LSB: u32 = 23;
const SRATE_MASK: u32 = 0xf << SRATE_LSB;
const MIN_STREAM_VERS: i32 = 0x402;
const MAX_STREAM_VERS: i32 = 0x410;
const INITIAL_BLOCK: u32 = 0x800;
const FINAL_BLOCK: u32 = 0x1000;
const ID_DSD_BLOCK: u8 = 0x0e;
const ID_OPTIONAL_DATA: u8 = 0x20;
const ID_UNIQUE: u8 = 0x3f;
const ID_ODD_SIZE: u8 = 0x40;
const ID_LARGE: u8 = 0x80;
const ID_SAMPLE_RATE: u8 = ID_OPTIONAL_DATA | 0x7;

const SAMPLE_RATES: [u32; 16] = [
    6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000, 192000, 0,
];

/// `getMetaDataChunk`: a non-standard sample rate or the DSD rate shift from a block's
/// metadata, or 0.
fn meta_data_chunk(s: &Stream<'_>, block: &[u8], id: u8) -> Res<i32> {
    if id != ID_SAMPLE_RATE && id != ID_DSD_BLOCK {
        return Ok(0);
    }
    let block_size = block.len() as i32;
    let mut index: i32 = 0;
    while index + 1 < block_size {
        s.step()?;
        let meta_id = block[index as usize];
        let mut meta_bc = i32::from(block[index as usize + 1]) << 1;
        index += 2;
        if meta_id & ID_LARGE != 0 {
            if index + 2 > block_size {
                return Ok(0);
            }
            meta_bc += (i32::from(block[index as usize]) << 9) + (i32::from(block[index as usize + 1]) << 17);
            index += 2;
        }
        if index + meta_bc > block_size {
            return Ok(0);
        }
        let at = index as usize;
        if id == ID_SAMPLE_RATE && (meta_id & ID_UNIQUE) == ID_SAMPLE_RATE && meta_bc == 4 {
            let mut sample_rate = i32::from(block[at]);
            sample_rate |= i32::from(block[at + 1]) << 8;
            sample_rate |= i32::from(block[at + 2]) << 16;
            if meta_id & ID_ODD_SIZE == 0 {
                sample_rate |= i32::from(block[at + 3] & 0x7f) << 24;
            }
            return Ok(sample_rate);
        }
        if id == ID_DSD_BLOCK && (meta_id & ID_UNIQUE) == ID_DSD_BLOCK && meta_bc > 0 && block[at] <= 31 {
            return Ok(i32::from(block[at]));
        }
        index += meta_bc;
    }
    Ok(0)
}

#[derive(Default)]
struct Properties {
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    bits_per_sample: i32,
    sample_frames: u32,
}

impl Properties {
    /// `WavPack::Properties::read`.
    fn read(s: &mut Stream<'_>, stream_length: i64) -> Res<Properties> {
        let mut p = Properties::default();
        let mut offset: i64 = 0;
        loop {
            s.seek_to(offset);
            let data = s.read_block(32)?;
            if data.len() < 32 || !bytes::starts_with(&data, b"wvpk") {
                break;
            }
            let block_size = bytes::to_u32(&data, 4, false);
            let smpl_frames = bytes::to_u32(&data, 12, false);
            let block_samples = bytes::to_u32(&data, 20, false);
            let flags = bytes::to_u32(&data, 24, false);
            let mut smpl_rate = SAMPLE_RATES[((flags & SRATE_MASK) >> SRATE_LSB) as usize];
            if !(24..=1_048_576).contains(&block_size) {
                break;
            }
            if block_samples == 0 {
                offset += i64::from(block_size + 8);
                continue;
            }
            if smpl_rate == 0 || flags & DSD_FLAG != 0 {
                let adjusted = block_size - 24;
                let block = s.read_block(adjusted as usize)?;
                if block.len() < adjusted as usize {
                    break;
                }
                if smpl_rate == 0 {
                    smpl_rate = meta_data_chunk(s, &block, ID_SAMPLE_RATE)? as u32;
                }
                if smpl_rate != 0 && flags & DSD_FLAG != 0 {
                    smpl_rate <<= meta_data_chunk(s, &block, ID_DSD_BLOCK)?;
                }
            }
            if flags & INITIAL_BLOCK != 0 {
                let version = i32::from(bytes::to_i16(&data, 8, false));
                if !(MIN_STREAM_VERS..=MAX_STREAM_VERS).contains(&version) {
                    break;
                }
                // `SHIFT_MASK` is a 32-bit `long`, so the subtraction is unsigned.
                p.bits_per_sample =
                    (((flags & BYTES_STORED) + 1) * 8).wrapping_sub((flags & SHIFT_MASK) >> SHIFT_LSB) as i32;
                p.sample_rate = smpl_rate as i32;
                p.sample_frames = smpl_frames;
            }
            p.channels += if flags & MONO_FLAG != 0 { 1 } else { 2 };
            if flags & FINAL_BLOCK != 0 {
                break;
            }
            offset += i64::from(block_size + 8);
        }
        if p.sample_frames == u32::MAX {
            p.sample_frames = seek_final_index(s, stream_length)?;
        }
        if p.sample_frames > 0 && p.sample_rate > 0 {
            let length = f64::from(p.sample_frames) * 1000.0 / f64::from(p.sample_rate);
            let max_int = f64::from(i32::MAX);
            if length > 0.0 && length + 0.5 <= max_int {
                p.length = (length + 0.5) as i32;
                let bitrate = stream_length as f64 * 8.0 / length;
                if bitrate >= 0.0 && bitrate + 0.5 <= max_int {
                    p.bitrate = (bitrate + 0.5) as i32;
                }
            }
        }
        Ok(p)
    }
}

/// `seekFinalIndex`: the sample count from the last final block before `stream_length`.
fn seek_final_index(s: &mut Stream<'_>, stream_length: i64) -> Res<u32> {
    let mut offset = stream_length;
    while offset >= 32 {
        offset = s.rfind(b"wvpk", offset - 4, &[])?;
        if offset == -1 {
            return Ok(0);
        }
        s.seek_to(offset);
        let data = s.read_block(32)?;
        if data.len() < 32 {
            return Ok(0);
        }
        let block_size = bytes::to_u32(&data, 4, false);
        let block_index = bytes::to_u32(&data, 16, false);
        let block_samples = bytes::to_u32(&data, 20, false);
        let flags = bytes::to_u32(&data, 24, false);
        let version = i32::from(bytes::to_i16(&data, 8, false));
        if !(MIN_STREAM_VERS..=MAX_STREAM_VERS).contains(&version)
            || block_size & 1 != 0
            || !(24..1_048_576).contains(&block_size)
            || block_samples > 131_072
        {
            continue;
        }
        if block_samples != 0 && flags & FINAL_BLOCK != 0 {
            return Ok(block_index.wrapping_add(block_samples));
        }
    }
    Ok(0)
}

/// `WavPack::File::isSupported`: the file starts with "wvpk".
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 4, false)?;
    Ok(id == b"wvpk")
}

/// `WavPack::File(stream, true)`: always valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let end = EndTags::read(s)?;
    let stream_length = end.stream_end(s);
    let p = Properties::read(s, stream_length)?;
    let tags = end.tags();
    Ok(Some(Opened {
        format: TaglibFormat::WavPack,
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
