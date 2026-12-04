//! TagLib's Musepack file (`MPC::File`, `MPC::Properties`): stream versions 4 to 7 from the
//! fixed header, version 8 from its packets, with APE and ID3v1 tags at the end.

use super::ape::{leading_id3v2, seek_past_id3v2};
use super::ape_tag::EndTags;
use super::bytes;
use super::stream::{From, Res, Stream};
use super::tag::{union_pictures, union_properties};
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// `MPC::HeaderSize`.
const HEADER_SIZE: usize = 8 * 7;
const SAMPLE_RATES: [i32; 8] = [44100, 48000, 37800, 32000, 0, 0, 0, 0];

#[derive(Default)]
struct Properties {
    version: i32,
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    total_frames: u32,
    sample_frames: u32,
}

/// `readSize` from the file: 7 bits a byte while the high bit is set; the size, its byte count
/// and whether the file ended first.
fn read_size_file(s: &mut Stream<'_>) -> Res<(u32, u32, bool)> {
    let mut size: u32 = 0;
    let mut length: u32 = 0;
    loop {
        let b = s.read_block(1)?;
        let Some(tmp) = b.first().copied() else {
            return Ok((size, length, true));
        };
        size = (size << 7) | u32::from(tmp & 0x7f);
        length += 1;
        if tmp & 0x80 == 0 {
            return Ok((size, length, false));
        }
    }
}

/// `readSize` from a packet: stops at a byte without the high bit or at the data's end.
fn read_size_data(data: &[u8], pos: &mut u32) -> u32 {
    let mut size: u32 = 0;
    loop {
        let tmp = data[*pos as usize];
        *pos += 1;
        size = (size << 7) | u32::from(tmp & 0x7f);
        if tmp & 0x80 == 0 || *pos as usize >= data.len() {
            return size;
        }
    }
}

impl Properties {
    /// `MPC::Properties(file, streamLength)`, from the stream's position.
    fn read(s: &mut Stream<'_>, stream_length: i64) -> Res<Properties> {
        let mut p = Properties::default();
        let magic = s.read_block(4)?;
        if magic == b"MPCK" {
            p.read_sv8(s, stream_length)?;
        } else {
            let mut data = magic;
            data.extend(s.read_block(HEADER_SIZE - 4)?);
            p.read_sv7(&data, stream_length);
        }
        Ok(p)
    }

    /// `readSV8`: packets until the first "SH" or "RG" one, or an "SE" one.
    fn read_sv8(&mut self, s: &mut Stream<'_>, stream_length: i64) -> Res<()> {
        loop {
            let packet_type = s.read_block(2)?;
            let (packet_size, size_length, eof) = read_size_file(s)?;
            if eof {
                break;
            }
            let header_size = 2 + size_length;
            let offset = s.tell();
            if packet_size < header_size || offset < 0 || offset > stream_length {
                break;
            }
            let data_size = packet_size - header_size;
            let remaining = (stream_length - offset) as u64;
            if u64::from(data_size) > remaining {
                break;
            }
            let data = s.read_block(data_size as usize)?;
            if data.len() != data_size as usize {
                break;
            }
            if packet_type == b"SH" {
                if data_size > 5 {
                    self.read_stream_header(&data, data_size, stream_length);
                }
                break;
            } else if packet_type == b"RG" || packet_type == b"SE" {
                // A replay gain packet ends the loop as a stream header does; its values are
                // not used here.
                break;
            }
            // The data was read already: this skips as much again.
            s.seek(i64::from(data_size), From::Current);
        }
        Ok(())
    }

    /// The "SH" packet of `readSV8`.
    fn read_stream_header(&mut self, data: &[u8], data_size: u32, stream_length: i64) {
        let mut pos: u32 = 4;
        // `ByteVector::operator[]` gives a signed char.
        self.version = i32::from(data[pos as usize] as i8);
        pos += 1;
        self.sample_frames = read_size_data(data, &mut pos);
        if pos > data_size - 3 {
            return;
        }
        let beg_silence = read_size_data(data, &mut pos);
        if pos > data_size - 2 {
            return;
        }
        let flags = bytes::to_u16(data, pos as usize, true);
        self.sample_rate = SAMPLE_RATES[usize::from((flags >> 13) & 0x07)];
        self.channels = i32::from((flags >> 4) & 0x0f) + 1;
        let frame_count = self.sample_frames.wrapping_sub(beg_silence);
        if frame_count > 0 && self.sample_rate > 0 {
            let length = f64::from(frame_count) * 1000.0 / f64::from(self.sample_rate);
            let max_int = f64::from(i32::MAX);
            if length > 0.0 && length + 0.5 <= max_int {
                self.length = (length + 0.5) as i32;
                let bitrate = stream_length as f64 * 8.0 / length;
                if bitrate >= 0.0 && bitrate + 0.5 <= max_int {
                    self.bitrate = (bitrate + 0.5) as i32;
                }
            }
        }
    }

    /// `readSV7`: the "MP+" header of version 7, or the header of versions 4 to 6.
    fn read_sv7(&mut self, data: &[u8], stream_length: i64) {
        if bytes::starts_with(data, b"MP+") {
            if data.len() < 4 {
                return;
            }
            self.version = i32::from(data[3] & 15);
            if self.version < 7 {
                return;
            }
            self.total_frames = bytes::to_u32(data, 4, false);
            let flags = bytes::to_u32(data, 8, false);
            self.sample_rate = SAMPLE_RATES[((flags >> 16) & 0x03) as usize];
            self.channels = 2;
            let gapless = bytes::to_u32(data, 5, false);
            let last_frame_samples = if (gapless >> 31) & 0x0001 != 0 {
                (gapless >> 20) & 0x07ff
            } else {
                576
            };
            self.sample_frames = self
                .total_frames
                .wrapping_mul(1152)
                .wrapping_sub(last_frame_samples);
        } else {
            let header_data = bytes::to_u32(data, 0, false);
            self.bitrate = ((header_data >> 23) & 0x01ff) as i32;
            self.version = ((header_data >> 11) & 0x03ff) as i32;
            self.sample_rate = 44100;
            self.channels = 2;
            self.total_frames = if self.version >= 5 {
                bytes::to_u32(data, 4, false)
            } else {
                u32::from(bytes::to_u16(data, 6, false))
            };
            self.sample_frames = self.total_frames.wrapping_mul(1152).wrapping_sub(576);
        }
        if self.sample_frames > 0 && self.sample_rate > 0 {
            let length = f64::from(self.sample_frames) * 1000.0 / f64::from(self.sample_rate);
            let max_int = f64::from(i32::MAX);
            if length + 0.5 <= max_int {
                self.length = (length + 0.5) as i32;
                if self.bitrate == 0 {
                    let bitrate = stream_length as f64 * 8.0 / length;
                    if bitrate + 0.5 <= max_int {
                        self.bitrate = (bitrate + 0.5) as i32;
                    }
                }
            }
        }
    }

    /// go-taglib's `extract_codec` for Musepack.
    fn codec(&self) -> TStr {
        if self.version >= 8 {
            TStr::lit("MPC8")
        } else if self.version >= 7 {
            TStr::lit("MPC7")
        } else {
            TStr::new()
        }
    }
}

/// `MPC::File::isSupported`: "MPCK" or "MP+" after any ID3v2 tag.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 4, true)?;
    Ok(id == b"MPCK" || bytes::starts_with(&id, b"MP+"))
}

/// `MPC::File(stream, true)`: always valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let id3v2 = leading_id3v2(s)?;
    let end = EndTags::read(s)?;
    let stream_end = end.stream_end(s);
    let stream_length = seek_past_id3v2(s, id3v2, stream_end);
    let p = Properties::read(s, stream_length)?;
    let tags = end.tags();
    Ok(Some(Opened {
        format: TaglibFormat::Mpc,
        tags: union_properties(&tags).rows(),
        raw: None,
        audio: Some(Audio {
            length_ms: p.length,
            channels: p.channels,
            sample_rate: p.sample_rate,
            bitrate: p.bitrate,
            bits_per_sample: 0,
            codec: p.codec(),
            pictures: union_pictures(&tags),
        }),
    }))
}
