//! TagLib's Shorten file (`Shorten::File`, `Shorten::Properties`): the Rice-coded stream
//! header and the WAVE or AIFF header kept verbatim at the start of the stream. Shorten files
//! have no tags.

use super::bytes;
use super::stream::{Res, Stream};
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

const MIN_SUPPORTED_VERSION: i32 = 1;
const MAX_SUPPORTED_VERSION: i32 = 3;
const CHANNEL_COUNT_CODE_SIZE: i32 = 0;
const FUNCTION_CODE_SIZE: i32 = 2;
const VERBATIM_CHUNK_SIZE_CODE_SIZE: i32 = 5;
const VERBATIM_BYTE_CODE_SIZE: i32 = 8;
const UINT32_CODE_SIZE: i32 = 2;
const SKIP_BYTES_CODE_SIZE: i32 = 1;
const LPCQ_CODE_SIZE: i32 = 2;
const EXTRA_BYTE_CODE_SIZE: i32 = 7;
const FILE_TYPE_CODE_SIZE: i32 = 4;
const FUNCTION_VERBATIM: i32 = 9;
const CANONICAL_HEADER_SIZE: i32 = 44;
const VERBATIM_CHUNK_MAX_SIZE: i32 = 256;
const MAX_CHANNEL_COUNT: u32 = 8;
/// `log2(defaultBlockSize)` with a default block size of 256.
const DEFAULT_BLOCK_SIZE_CODE_SIZE: i32 = 8;
const MAX_BLOCK_SIZE: u32 = 65535;
const WAVE_FORMAT_PCM_TAG: i32 = 0x0001;

/// `VariableLengthInput`: big-endian 32-bit words from 512-byte reads.
struct BitInput {
    buffer: Vec<u8>,
    position: u32,
    bit_buffer: u32,
    bits_available: i32,
}

impl BitInput {
    fn new() -> BitInput {
        BitInput {
            buffer: Vec::new(),
            position: 0,
            bit_buffer: 0,
            bits_available: 0,
        }
    }

    /// `refillBitBuffer`: a read drops the bytes of the old buffer that are short of a word.
    fn refill(&mut self, s: &mut Stream<'_>) -> Res<bool> {
        if (self.buffer.len() as u32).wrapping_sub(self.position) < 4 {
            let block = s.read_block(512)?;
            if block.len() < 4 {
                return Ok(false);
            }
            self.buffer = block;
            self.position = 0;
        }
        self.bit_buffer = bytes::to_u32(&self.buffer, self.position as usize, true);
        self.position += 4;
        self.bits_available = 32;
        Ok(true)
    }

    /// `getRiceGolombCode`: a unary high part, then `k` low bits.
    fn rice(&mut self, s: &mut Stream<'_>, mut k: i32) -> Res<Option<i32>> {
        if !(0..=31).contains(&k) {
            return Ok(None);
        }
        if self.bits_available == 0 && !self.refill(s)? {
            return Ok(None);
        }
        let mut result: i32 = 0;
        loop {
            self.bits_available -= 1;
            if self.bit_buffer & (1u32 << self.bits_available) != 0 {
                break;
            }
            result = result.wrapping_add(1);
            if self.bits_available == 0 && !self.refill(s)? {
                return Ok(None);
            }
        }
        while k != 0 {
            if self.bits_available >= k {
                let low = (self.bit_buffer >> (self.bits_available - k)) & mask(k);
                result = result.wrapping_shl(k as u32) | low as i32;
                self.bits_available -= k;
                k = 0;
            } else {
                let low = self.bit_buffer & mask(self.bits_available);
                result = result.wrapping_shl(self.bits_available as u32) | low as i32;
                k -= self.bits_available;
                if !self.refill(s)? {
                    return Ok(None);
                }
            }
        }
        Ok(Some(result))
    }

    /// `getUInt`: from version 1 on, the code size itself comes first.
    fn uint(&mut self, s: &mut Stream<'_>, version: i32, k: i32) -> Res<Option<u32>> {
        let mut k = k;
        if version > 0 {
            match self.rice(s, UINT32_CODE_SIZE)? {
                Some(size) => k = size,
                None => return Ok(None),
            }
        }
        Ok(self.rice(s, k)?.map(|v| v as u32))
    }
}

/// `sMaskTable`: the low `bits` bits set.
fn mask(bits: i32) -> u32 {
    if bits >= 32 { u32::MAX } else { (1u32 << bits) - 1 }
}

/// `PropertyValues` as the stream header fills them.
#[derive(Default)]
struct Values {
    channel_count: i32,
    sample_rate: i32,
    bits_per_sample: i32,
    sample_frames: u32,
}

/// `Shorten::File::read`: the values, or `None` when the file is invalid. The magic is read
/// where the stream stands, without a seek to the start.
fn read_values(s: &mut Stream<'_>) -> Res<Option<Values>> {
    if s.read_block(4)? != b"ajkg" {
        return Ok(None);
    }
    let mut values = Values::default();
    let version_byte = s.read_block(1)?;
    let version = bytes::to_u32(&version_byte, 0, true) as i32;
    if !(MIN_SUPPORTED_VERSION..=MAX_SUPPORTED_VERSION).contains(&version) {
        return Ok(None);
    }
    let mut input = BitInput::new();
    if input.uint(s, version, FILE_TYPE_CODE_SIZE)?.is_none() {
        return Ok(None);
    }
    let channel_count = match input.uint(s, version, CHANNEL_COUNT_CODE_SIZE)? {
        Some(count) if count != 0 && count <= MAX_CHANNEL_COUNT => count,
        _ => return Ok(None),
    };
    values.channel_count = channel_count as i32;
    if version > 0 {
        match input.uint(s, version, DEFAULT_BLOCK_SIZE_CODE_SIZE)? {
            Some(size) if size != 0 && size <= MAX_BLOCK_SIZE => {}
            _ => return Ok(None),
        }
        if input.uint(s, version, LPCQ_CODE_SIZE)?.is_none() || input.uint(s, version, 0)?.is_none() {
            return Ok(None);
        }
        let Some(skip_count) = input.uint(s, version, SKIP_BYTES_CODE_SIZE)? else {
            return Ok(None);
        };
        for _ in 0..skip_count {
            s.step()?;
            if input.uint(s, version, EXTRA_BYTE_CODE_SIZE)?.is_none() {
                return Ok(None);
            }
        }
    }
    if input.rice(s, FUNCTION_CODE_SIZE)? != Some(FUNCTION_VERBATIM) {
        return Ok(None);
    }
    let header_size = match input.rice(s, VERBATIM_CHUNK_SIZE_CODE_SIZE)? {
        Some(size) if (CANONICAL_HEADER_SIZE..=VERBATIM_CHUNK_MAX_SIZE).contains(&size) => size as usize,
        _ => return Ok(None),
    };
    let mut header = Vec::with_capacity(header_size);
    for _ in 0..header_size {
        match input.rice(s, VERBATIM_BYTE_CODE_SIZE)? {
            Some(byte) => header.push(byte as u8),
            None => return Ok(None),
        }
    }
    let chunk_id = bytes::to_u32(&header, 0, true);
    let chunk_data = &header[8..];
    let size = chunk_data.len() as u32;
    if chunk_id == 0x5249_4646 {
        // RIFF: only the "fmt " and "data" chunks are looked at, and no chunk's data is
        // skipped: the next chunk id is read right after the 8-byte chunk header or the 16
        // bytes of "fmt ".
        if bytes::to_u32(chunk_data, 0, true) != 0x5741_5645 {
            return Ok(None);
        }
        let mut offset: u32 = 4;
        let mut saw_format_chunk = false;
        let mut data_chunk_size: u32 = 0;
        let mut block_align: u16 = 0;
        while offset < size {
            s.step()?;
            let id = bytes::to_u32(chunk_data, offset as usize, true);
            offset += 4;
            let chunk_size = bytes::to_u32(chunk_data, offset as usize, false);
            offset += 4;
            match id {
                0x666d_7420 => {
                    if chunk_size < 16 {
                        return Ok(None);
                    }
                    let format_tag = i32::from(bytes::to_u16(chunk_data, offset as usize, false));
                    offset += 2;
                    if format_tag != WAVE_FORMAT_PCM_TAG {
                        return Ok(None);
                    }
                    offset += 2;
                    values.sample_rate = bytes::to_u32(chunk_data, offset as usize, false) as i32;
                    offset += 8;
                    block_align = bytes::to_u16(chunk_data, offset as usize, false);
                    offset += 2;
                    values.bits_per_sample = i32::from(bytes::to_u16(chunk_data, offset as usize, false));
                    offset += 2;
                    saw_format_chunk = true;
                }
                0x6461_7461 => data_chunk_size = chunk_size,
                _ => {}
            }
        }
        if !saw_format_chunk {
            return Ok(None);
        }
        if data_chunk_size != 0 && block_align != 0 {
            values.sample_frames = data_chunk_size / u32::from(block_align);
        }
    } else if chunk_id == 0x464f_524d {
        let form = bytes::to_u32(chunk_data, 0, true);
        if form != 0x4149_4646 && form != 0x4149_4643 {
            return Ok(None);
        }
        let mut offset: u32 = 4;
        let mut saw_common_chunk = false;
        while offset < size {
            s.step()?;
            if size - offset < 8 {
                return Ok(None);
            }
            let id = bytes::to_u32(chunk_data, offset as usize, true);
            offset += 4;
            let chunk_size = bytes::to_u32(chunk_data, offset as usize, true);
            offset += 4;
            let padded = u64::from(chunk_size) + u64::from(chunk_size & 1);
            if padded > u64::from(size - offset) {
                return Ok(None);
            }
            let chunk_end = offset + padded as u32;
            if id == 0x434f_4d4d {
                if chunk_size < 18 {
                    return Ok(None);
                }
                offset += 2;
                values.sample_frames = bytes::to_u32(chunk_data, offset as usize, true);
                offset += 4;
                values.bits_per_sample = i32::from(bytes::to_u16(chunk_data, offset as usize, true));
                offset += 2;
                let exp = i32::from(bytes::to_i16(chunk_data, offset as usize, true)) - 16383 - 63;
                offset += 2;
                if !(-63..=63).contains(&exp) {
                    return Ok(None);
                }
                let frac = bytes::to_u64(chunk_data, offset as usize, true);
                values.sample_rate = if exp >= 0 {
                    (frac << exp) as i32
                } else {
                    (frac.wrapping_add(1u64 << (-exp - 1)) >> -exp) as i32
                };
                saw_common_chunk = true;
            }
            offset = chunk_end;
        }
        if !saw_common_chunk {
            return Ok(None);
        }
    } else {
        return Ok(None);
    }
    Ok(Some(values))
}

/// `Shorten::File::isSupported`: the file starts with "ajkg".
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 4, false)?;
    Ok(bytes::starts_with(&id, b"ajkg"))
}

/// `Shorten::File(stream)`: invalid unless the stream header and its WAVE or AIFF header parse.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let Some(values) = read_values(s)? else {
        return Ok(None);
    };
    let max_int = f64::from(i32::MAX);
    let mut bitrate = 0;
    let rate =
        f64::from(values.sample_rate) * f64::from(values.bits_per_sample) * f64::from(values.channel_count)
            / 1000.0;
    if rate >= 0.0 && rate + 0.5 <= max_int {
        bitrate = (rate + 0.5) as i32;
    }
    let mut length = 0;
    if values.sample_rate > 0 {
        let ms = f64::from(values.sample_frames) * 1000.0 / f64::from(values.sample_rate);
        if ms > 0.0 && ms + 0.5 <= max_int {
            length = (ms + 0.5) as i32;
        }
    }
    Ok(Some(Opened {
        format: TaglibFormat::Shorten,
        tags: Vec::new(),
        raw: None,
        audio: Some(Audio {
            length_ms: length,
            channels: values.channel_count,
            sample_rate: values.sample_rate,
            bitrate,
            bits_per_sample: values.bits_per_sample,
            codec: TStr::new(),
            pictures: 0,
        }),
    }))
}
