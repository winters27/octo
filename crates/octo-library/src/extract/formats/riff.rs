//! TagLib's RIFF readers: the chunk list of a RIFF file (little-endian, WAV, with the RF64 and
//! BW64 long forms) or a FORM file (big-endian, AIFF); the WAV file with its ID3v2 and INFO tags
//! and its `fmt `, `fact` and `data` chunks; the AIFF file with its ID3v2 tag and its `COMM`
//! and `SSND` chunks; and the RIFF INFO tag.

use std::collections::BTreeMap;

use super::bytes;
use super::id3v2::Id3v2Tag;
use super::property_map::PropertyMap;
use super::stream::{Res, Stream};
use super::tag::{Tag, union_pictures, union_properties};
use super::tagutils;
#[cfg(test)]
use super::tstring::Enc;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;
use crate::read::{ParseBudget, ReadSeek};

/// `MAX_RIFF_CHUNK_COUNT`.
const MAX_CHUNK_COUNT: usize = 50000;

/// One chunk of the file: its data starts at `offset` and runs `size` bytes, then `padding`
/// bytes of padding.
struct Chunk {
    name: Vec<u8>,
    offset: i64,
    size: i64,
    padding: u32,
}

/// `RIFF::File` as read: its chunks, and whether the file is still valid.
struct RiffFile {
    chunks: Vec<Chunk>,
    valid: bool,
}

/// `isValidChunkName`: four bytes from 32 to 127.
fn is_valid_chunk_name(name: &[u8]) -> bool {
    name.len() == 4 && name.iter().all(|c| (32..=127).contains(c))
}

impl RiffFile {
    /// `RIFF::File::read`, from the stream's position.
    fn read(s: &mut Stream<'_>, big_endian: bool) -> Res<RiffFile> {
        let mut file = RiffFile {
            chunks: Vec::new(),
            valid: true,
        };
        let mut offset = s.tell();
        let mut is_long_form = false;
        if !big_endian {
            s.seek_to(offset);
            let magic = s.read_block(4)?;
            is_long_form = magic == b"RF64" || magic == b"BW64";
        }
        offset += 4;
        s.seek_to(offset);
        s.read_block(4)?;
        offset += 8;

        let mut data_size64: u64 = 0;
        let file_length = s.length();
        while offset >= 0 && offset <= file_length && file_length - offset >= 8 {
            if file.chunks.len() >= MAX_CHUNK_COUNT {
                file.valid = false;
                return Ok(file);
            }
            s.seek_to(offset);
            let name = s.read_block(4)?;
            let declared = bytes::to_u32(&s.read_block(4)?, 0, big_endian);
            if !is_valid_chunk_name(&name) {
                break;
            }

            if is_long_form && name == b"ds64" && file.chunks.is_empty() && declared >= 28 {
                s.seek_to(offset + 8);
                let ds64 = s.read_block(28)?;
                if ds64.len() == 28 {
                    data_size64 = bytes::to_u64(&ds64, 8, big_endian);
                }
            }

            let available = file_length - offset - 8;
            let mut chunk_size = i64::from(declared);
            if is_long_form && name == b"data" && declared == 0xffff_ffff && data_size64 > 0 {
                chunk_size = match i64::try_from(data_size64) {
                    Ok(size) if size <= available => size,
                    _ => available,
                };
            }
            if chunk_size > available {
                chunk_size = s.length() - offset - 8;
            }

            let mut chunk = Chunk {
                name,
                offset: offset + 8,
                size: chunk_size,
                padding: 0,
            };
            offset = chunk.offset + chunk.size;

            if offset & 1 != 0 {
                s.seek_to(offset);
                let byte = s.read_block(1)?;
                if byte.len() == 1 {
                    let mut skip_padding = byte[0] == 0;
                    if !skip_padding && is_valid_chunk_name(&s.read_block(4)?) {
                        skip_padding = true;
                    }
                    if skip_padding {
                        chunk.padding = 1;
                        offset += 1;
                    }
                }
            }
            file.chunks.push(chunk);
        }
        Ok(file)
    }

    /// `chunkData`: the chunk's bytes, at most 4 GB of them.
    fn chunk_data(&self, s: &mut Stream<'_>, i: usize) -> Res<Vec<u8>> {
        let chunk = &self.chunks[i];
        s.seek_to(chunk.offset);
        let length = chunk.size.min(0xffff_ffff);
        s.read_block(usize::try_from(length).unwrap_or(0))
    }

    /// `chunkDataSize`: the size cut to 32 bits.
    fn chunk_data_size(&self, i: usize) -> u32 {
        u32::try_from(self.chunks[i].size.min(0xffff_ffff)).unwrap_or(0)
    }
}

/// `RIFF::Info::Tag`: the INFO list's fields by their four-byte id.
#[derive(Default)]
struct InfoTag {
    fields: BTreeMap<Vec<u8>, TStr>,
}

/// `propertyKeyForId`.
const INFO_KEYS: &[(&[u8], &str)] = &[
    (b"IPRD", "ALBUM"),
    (b"IENG", "ARRANGER"),
    (b"IART", "ARTIST"),
    (b"IBSU", "ARTISTWEBPAGE"),
    (b"IBPM", "BPM"),
    (b"ICMT", "COMMENT"),
    (b"IMUS", "COMPOSER"),
    (b"ICOP", "COPYRIGHT"),
    (b"ICRD", "DATE"),
    (b"PRT1", "DISCSUBTITLE"),
    (b"ITCH", "ENCODEDBY"),
    (b"ISFT", "ENCODING"),
    (b"IDIT", "ENCODINGTIME"),
    (b"IGNR", "GENRE"),
    (b"ISRC", "ISRC"),
    (b"IPUB", "LABEL"),
    (b"ILNG", "LANGUAGE"),
    (b"IWRI", "LYRICIST"),
    (b"IMED", "MEDIA"),
    (b"ISTR", "PERFORMER"),
    (b"ICNT", "RELEASECOUNTRY"),
    (b"IEDT", "REMIXER"),
    (b"INAM", "TITLE"),
    (b"IPRT", "TRACKNUMBER"),
];

impl InfoTag {
    /// `RIFF::Info::Tag::parse`: id, 32-bit little-endian size and text, each field padded to
    /// an even length; a later field with the same id replaces the earlier one. The text is read
    /// with [`info_text`], not TagLib's UTF-8 with invalid bytes replaced.
    fn parse(s: &Stream<'_>, data: &[u8]) -> Res<InfoTag> {
        let mut tag = InfoTag::default();
        let length = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let mut p: u32 = 4;
        while p < length {
            s.step()?;
            let size = bytes::to_u32(data, p.wrapping_add(4) as usize, false);
            if size > length.wrapping_sub(p).wrapping_sub(8) {
                break;
            }
            let id = bytes::mid(data, p as usize, 4);
            if is_valid_chunk_name(id) {
                let text = bytes::mid(data, p.wrapping_add(8) as usize, size as usize);
                tag.fields.insert(id.to_vec(), info_tstr(text));
            }
            p = p.wrapping_add((size.wrapping_add(1) & !1).wrapping_add(8));
        }
        Ok(tag)
    }

    /// `fieldText`.
    fn field(&self, id: &[u8]) -> TStr {
        self.fields.get(id).cloned().unwrap_or_default()
    }
}

impl Tag for InfoTag {
    fn title(&self) -> TStr {
        self.field(b"INAM")
    }
    fn artist(&self) -> TStr {
        self.field(b"IART")
    }
    fn album(&self) -> TStr {
        self.field(b"IPRD")
    }
    fn comment(&self) -> TStr {
        self.field(b"ICMT")
    }
    fn genre(&self) -> TStr {
        self.field(b"IGNR")
    }
    fn year(&self) -> u32 {
        self.field(b"ICRD").substr(0, 4).to_int_value() as u32
    }
    fn track(&self) -> u32 {
        self.field(b"IPRT").to_int_value() as u32
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Every field with a known id, under its key; empty texts included.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        for (id, value) in &self.fields {
            if let Some((_, key)) = INFO_KEYS.iter().find(|(known, _)| *known == id.as_slice()) {
                map.entry(&TStr::lit(key)).push(value.clone());
            }
        }
        map
    }
}

/// Windows-1252's bytes 0x80 to 0x9F, as the WHATWG Encoding Standard maps them: the five it
/// leaves undefined (0x81, 0x8D, 0x8F, 0x90, 0x9D) map to the same code point.
const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// A RIFF INFO field's text as Octo reads it: the bytes up to the first NUL, kept as they are
/// when they are UTF-8, else read as Windows-1252, the code page INFO lists are written in on
/// Windows. Every byte maps to a character, so no name is lost to a replacement character.
pub fn info_text(bytes: &[u8]) -> String {
    let bytes = bytes.split(|b| *b == 0).next().unwrap_or_default();
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    bytes
        .iter()
        .map(|b| match b {
            0x80..=0x9F => CP1252_HIGH[usize::from(b - 0x80)],
            _ => char::from(*b),
        })
        .collect()
}

#[cfg(test)]
thread_local! {
    /// Set by the oracle comparisons, which read INFO text as TagLib does so every other
    /// difference from Navidrome's reader still shows.
    pub(crate) static TAGLIB_INFO_TEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn info_tstr(bytes: &[u8]) -> TStr {
    #[cfg(test)]
    if TAGLIB_INFO_TEXT.with(std::cell::Cell::get) {
        return TStr::from_bytes(bytes, Enc::Utf8);
    }
    TStr::utf8(info_text(bytes).as_bytes())
}

/// The fields of a WAV's first `LIST` `INFO` chunk as the scanner reads them, by four-byte id in
/// id order, with [`info_text`]'s text. Empty when the file is not a WAV the reader takes, or has
/// no INFO list.
pub fn wav_info_fields(file: &mut dyn ReadSeek, length: u64) -> Vec<([u8; 4], String)> {
    let budget = ParseBudget::new();
    let mut s = Stream::new(file, length, &budget, None);
    let read = (|| -> Res<Option<InfoTag>> {
        let file = RiffFile::read(&mut s, false)?;
        let mut info = None;
        for i in 0..file.chunks.len() {
            s.step()?;
            if file.chunks[i].name.as_slice() == b"LIST" && info.is_none() {
                let data = file.chunk_data(&mut s, i)?;
                if bytes::starts_with(&data, b"INFO") {
                    info = Some(InfoTag::parse(&s, &data)?);
                }
            }
        }
        wav_audio(&mut s, &file)?;
        // A file the scanner refuses shows no names, so it seeds none.
        Ok(info.filter(|_| file.valid))
    })();
    let Ok(Some(info)) = read else {
        return Vec::new();
    };
    info.fields
        .into_iter()
        .filter_map(|(id, text)| Some((<[u8; 4]>::try_from(id.as_slice()).ok()?, text.c_string())))
        .collect()
}

/// `RIFF::WAV::File::isSupported`.
pub(crate) fn wav_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 12, false)?;
    Ok((bytes::starts_with(&id, b"RIFF")
        || bytes::starts_with(&id, b"RF64")
        || bytes::starts_with(&id, b"BW64"))
        && bytes::contains_at(&id, b"WAVE", 8, 0, usize::MAX))
}

/// `RIFF::AIFF::File::isSupported`.
pub(crate) fn aiff_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 12, false)?;
    Ok(bytes::starts_with(&id, b"FORM")
        && (bytes::contains_at(&id, b"AIFF", 8, 0, usize::MAX)
            || bytes::contains_at(&id, b"AIFC", 8, 0, usize::MAX)))
}

/// `RIFF::WAV::File`: valid unless the chunk list runs past its limit.
pub(crate) fn open_wav(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let file = RiffFile::read(s, false)?;
    let mut id3v2: Option<Id3v2Tag> = None;
    let mut info: Option<InfoTag> = None;
    for i in 0..file.chunks.len() {
        s.step()?;
        let name = file.chunks[i].name.as_slice();
        if name == b"ID3 " || name == b"id3 " {
            if id3v2.is_none() {
                id3v2 = Some(Id3v2Tag::read(s, file.chunks[i].offset)?);
            }
        } else if name == b"LIST" {
            let data = file.chunk_data(s, i)?;
            if bytes::starts_with(&data, b"INFO") && info.is_none() {
                info = Some(InfoTag::parse(s, &data)?);
            }
        } else if name == b"iXML" || name == b"bext" {
            file.chunk_data(s, i)?;
        }
    }
    let info = info.unwrap_or_default();
    let audio = wav_audio(s, &file)?;
    if !file.valid {
        return Ok(None);
    }

    // A file without an ID3v2 chunk gets an empty ID3v2 tag, which no union call picks.
    let tags: [Option<&dyn Tag>; 2] = [id3v2.as_ref().map(|tag| tag as &dyn Tag), Some(&info)];
    Ok(Some(Opened {
        format: TaglibFormat::Wav,
        tags: union_properties(&tags).rows(),
        raw: Some(id3v2.as_ref().map_or_else(Vec::new, Id3v2Tag::raw_rows)),
        audio: Some(Audio {
            pictures: union_pictures(&tags),
            ..audio
        }),
    }))
}

/// `RIFF::WAV::Properties::read`.
fn wav_audio(s: &mut Stream<'_>, file: &RiffFile) -> Res<Audio> {
    let mut audio = Audio {
        length_ms: 0,
        channels: 0,
        sample_rate: 0,
        bitrate: 0,
        bits_per_sample: 0,
        codec: TStr::new(),
        pictures: 0,
    };
    let mut data: Vec<u8> = Vec::new();
    let mut stream_length: i64 = 0;
    let mut total_samples: u32 = 0;
    for i in 0..file.chunks.len() {
        s.step()?;
        let chunk = &file.chunks[i];
        if chunk.name == b"fmt " {
            if data.is_empty() {
                data = file.chunk_data(s, i)?;
            }
        } else if chunk.name == b"data" {
            if stream_length == 0 {
                stream_length = chunk.size + i64::from(chunk.padding);
            }
        } else if chunk.name == b"fact" && total_samples == 0 {
            total_samples = bytes::to_u32(&file.chunk_data(s, i)?, 0, false);
        }
    }

    if data.len() < 16 || stream_length == 0 {
        return Ok(audio);
    }

    let mut format = i32::from(bytes::to_i16(&data, 0, false));
    if format & 0xffff == 0xfffe {
        if data.len() != 40 {
            return Ok(audio);
        }
        format = i32::from(bytes::to_i16(&data, 24, false));
    }
    const PCM: i32 = 1;
    const IEEE_FLOAT: i32 = 3;
    if format != PCM && format != IEEE_FLOAT && total_samples == 0 {
        return Ok(audio);
    }

    audio.channels = i32::from(bytes::to_i16(&data, 2, false));
    audio.sample_rate = bytes::to_u32(&data, 4, false) as i32;
    audio.bits_per_sample = i32::from(bytes::to_i16(&data, 14, false));

    let mut sample_frames: u32 = 0;
    if format != PCM && (format != IEEE_FLOAT || total_samples != 0) {
        sample_frames = total_samples;
    } else if audio.channels > 0 && audio.bits_per_sample > 0 {
        let frame = i64::from(audio.channels * ((audio.bits_per_sample + 7) / 8));
        sample_frames = u32::try_from((stream_length / frame).min(0xffff_ffff)).unwrap_or(0);
    }

    let max_int = f64::from(i32::MAX);
    if sample_frames > 0 && audio.sample_rate > 0 {
        let length = f64::from(sample_frames) * 1000.0 / f64::from(audio.sample_rate);
        if length > 0.0 && length + 0.5 <= max_int {
            audio.length_ms = (length + 0.5) as i32;
            let bitrate = stream_length as f64 * 8.0 / length;
            if bitrate >= 0.0 && bitrate + 0.5 <= max_int {
                audio.bitrate = (bitrate + 0.5) as i32;
            }
        }
    } else {
        let byte_rate = bytes::to_u32(&data, 8, false);
        if byte_rate > 0 {
            let length = stream_length as f64 * 1000.0 / f64::from(byte_rate);
            if length >= 0.0 && length + 0.5 <= max_int {
                audio.length_ms = (length + 0.5) as i32;
            }
            let bitrate = f64::from(byte_rate) * 8.0 / 1000.0;
            if bitrate + 0.5 <= max_int {
                audio.bitrate = (bitrate + 0.5) as i32;
            }
        }
    }
    Ok(audio)
}

/// `RIFF::AIFF::File`: valid unless the chunk list runs past its limit.
pub(crate) fn open_aiff(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let file = RiffFile::read(s, true)?;
    let mut id3v2: Option<Id3v2Tag> = None;
    for chunk in &file.chunks {
        s.step()?;
        if (chunk.name == b"ID3 " || chunk.name == b"id3 ") && id3v2.is_none() {
            id3v2 = Some(Id3v2Tag::read(s, chunk.offset)?);
        }
    }
    let audio = aiff_audio(s, &file)?;
    if !file.valid {
        return Ok(None);
    }
    // A file without an ID3v2 chunk gets an empty ID3v2 tag: no properties, no pictures.
    Ok(Some(Opened {
        format: TaglibFormat::Aiff,
        tags: id3v2
            .as_ref()
            .map_or_else(Vec::new, |tag| tag.properties().rows()),
        raw: Some(id3v2.as_ref().map_or_else(Vec::new, Id3v2Tag::raw_rows)),
        audio: Some(Audio {
            pictures: id3v2.as_ref().map_or(0, Tag::pictures),
            ..audio
        }),
    }))
}

/// `RIFF::AIFF::Properties::read`, with the 80-bit sample rate and the length worked in
/// binary128 (`long double`), as the reader does.
fn aiff_audio(s: &mut Stream<'_>, file: &RiffFile) -> Res<Audio> {
    let mut audio = Audio {
        length_ms: 0,
        channels: 0,
        sample_rate: 0,
        bitrate: 0,
        bits_per_sample: 0,
        codec: TStr::new(),
        pictures: 0,
    };
    let mut data: Vec<u8> = Vec::new();
    let mut stream_length: u32 = 0;
    for i in 0..file.chunks.len() {
        s.step()?;
        let name = file.chunks[i].name.as_slice();
        if name == b"COMM" {
            if data.is_empty() {
                data = file.chunk_data(s, i)?;
            }
        } else if name == b"SSND" && stream_length == 0 {
            stream_length = file.chunk_data_size(i).wrapping_add(file.chunks[i].padding);
        }
    }

    if data.len() < 18 || stream_length == 0 {
        return Ok(audio);
    }

    audio.channels = i32::from(bytes::to_i16(&data, 0, true));
    let sample_frames = bytes::to_u32(&data, 2, true);
    audio.bits_per_sample = i32::from(bytes::to_i16(&data, 6, true));

    let rate = Float80::parse(bytes::mid(&data, 8, 10));
    if let Some(rate) = rate.in_int_range() {
        audio.sample_rate = rate.round_half_up();
        if sample_frames > 0 && audio.sample_rate > 0 {
            let length = Quad::div(
                u128::from(sample_frames) * 1000,
                u128::from(rate.fraction),
                -rate.shift,
            );
            if length.m != 0 && length.below(2_147_483_647) {
                audio.length_ms = length.plus_half_trunc();
                let bitrate = f64::from(stream_length) * 8.0 / length.to_f64();
                if (0.0..f64::from(i32::MAX)).contains(&bitrate) {
                    audio.bitrate = (bitrate + 0.5) as i32;
                }
            }
        }
    }
    Ok(audio)
}

/// An 80-bit extended float as `toFloat80` reads it: `fraction * 2^shift`, its sign, and
/// whether it reads as 0 (out of range, zero, infinity or NaN).
struct Float80 {
    negative: bool,
    zero: bool,
    fraction: u64,
    shift: i32,
}

/// A value from 1 up to `i32::MAX` as `fraction * 2^shift`, with `shift` above -64.
struct Rate {
    fraction: u64,
    shift: i32,
}

impl Float80 {
    /// `toFloat80BE`: `ldexpl(fraction, exponent - 16383 - 63)`, exact in binary128.
    fn parse(data: &[u8]) -> Float80 {
        if data.len() < 10 {
            return Float80 {
                negative: false,
                zero: true,
                fraction: 0,
                shift: 0,
            };
        }
        let negative = data[0] & 0x80 != 0;
        let exponent = (i32::from(data[0] & 0x7f) << 8) | i32::from(data[1]);
        let fraction = bytes::to_u64(data, 2, true);
        let zero = (exponent == 0 && fraction == 0) || exponent == 0x7fff;
        Float80 {
            negative,
            zero,
            fraction,
            shift: exponent - 16383 - 63,
        }
    }

    /// The value when `value >= 1.0 && value < INT_MAX` holds.
    fn in_int_range(&self) -> Option<Rate> {
        if self.negative || self.zero || self.fraction == 0 {
            return None;
        }
        let fraction = u128::from(self.fraction);
        let in_range = if self.shift >= 0 {
            self.shift < 32 && (fraction << self.shift) < 2_147_483_647
        } else if self.shift <= -64 {
            false
        } else {
            let unit = -self.shift;
            fraction >= (1u128 << unit) && fraction < (2_147_483_647u128 << unit)
        };
        in_range.then_some(Rate {
            fraction: self.fraction,
            shift: self.shift,
        })
    }
}

impl Rate {
    /// `static_cast<int>(value + 0.5)`: exact, as the sum fits binary128.
    fn round_half_up(&self) -> i32 {
        let fraction = u128::from(self.fraction);
        let value = if self.shift >= 0 {
            fraction << self.shift
        } else {
            let unit = -self.shift;
            (fraction + (1u128 << (unit - 1))) >> unit
        };
        i32::try_from(value).unwrap_or(i32::MAX)
    }
}

/// A positive IEEE binary128 value `m * 2^e`, `m` below 2^113 (0 when `m` is 0).
#[derive(Clone, Copy)]
struct Quad {
    m: u128,
    e: i32,
}

/// Significant bits of a binary128 value.
const QUAD_BITS: u32 = 113;

fn bit_length(v: u128) -> u32 {
    128 - v.leading_zeros()
}

/// `m * 2^e`, with nonzero bits below `m` when `sticky`, rounded to `bits` significant bits,
/// ties to even. Callers that set `sticky` give `m` at least `bits + 2` bits.
fn round_bits(m: u128, e: i32, sticky: bool, bits: u32) -> (u128, i32) {
    let length = bit_length(m);
    if length <= bits {
        return (m, e);
    }
    let shift = length - bits;
    let dropped = m & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    let mut kept = m >> shift;
    let mut exponent = e + shift as i32;
    if dropped > half || (dropped == half && (sticky || kept & 1 == 1)) {
        kept += 1;
        if bit_length(kept) > bits {
            kept >>= 1;
            exponent += 1;
        }
    }
    (kept, exponent)
}

/// `2^e` for exponents of normal doubles.
fn pow2(e: i32) -> f64 {
    match u64::try_from(e + 1023) {
        Ok(biased) if (1..2047).contains(&biased) => f64::from_bits(biased << 52),
        _ => 2f64.powi(e),
    }
}

impl Quad {
    /// `a / b * 2^scale` rounded to binary128; `a` and `b` below 2^64, `b` above 0.
    fn div(a: u128, b: u128, scale: i32) -> Quad {
        if a == 0 {
            return Quad { m: 0, e: 0 };
        }
        let mut q = a / b;
        let mut r = a % b;
        let mut e = scale;
        while bit_length(q) < QUAD_BITS + 3 {
            r <<= 1;
            q <<= 1;
            if r >= b {
                r -= b;
                q |= 1;
            }
            e -= 1;
        }
        let (m, e) = round_bits(q, e, r != 0, QUAD_BITS);
        Quad { m, e }
    }

    /// `value < limit` for an integer `limit`.
    fn below(&self, limit: u128) -> bool {
        if self.e >= 0 {
            return false;
        }
        let unit = -self.e;
        let whole = if unit >= 128 { 0 } else { self.m >> unit };
        whole < limit
    }

    /// `static_cast<int>(value + 0.5)` with the sum rounded to binary128; the value is below
    /// `INT_MAX`.
    fn plus_half_trunc(&self) -> i32 {
        let unit = -self.e;
        if unit > 120 {
            return 0;
        }
        let sum = self.m + (1u128 << (unit - 1));
        let (m, e) = round_bits(sum, self.e, false, QUAD_BITS);
        let whole = if e >= 0 { m << e } else { m >> -e };
        i32::try_from(whole).unwrap_or(i32::MAX)
    }

    /// `static_cast<double>(value)`, ties to even.
    fn to_f64(self) -> f64 {
        let (m, e) = round_bits(self.m, self.e, false, 53);
        m as f64 * pow2(e)
    }
}
