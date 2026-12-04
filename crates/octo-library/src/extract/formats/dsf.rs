//! TagLib's DSF reader: the `DSD ` and `fmt ` chunks at the stream's position, and the ID3v2
//! tag the metadata offset points to.

use super::bytes;
use super::id3v2::Id3v2Tag;
use super::stream::{Res, Stream};
use super::tag::Tag;
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// `DSF::File::isSupported`.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 4, false)?;
    Ok(bytes::starts_with(&id, b"DSD "))
}

/// `DSF::File::read`: `None` when a header field is wrong.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    if s.read_block(4)? != b"DSD " {
        return Ok(None);
    }
    if bytes::to_u64(&s.read_block(8)?, 0, false) != 28 {
        return Ok(None);
    }
    let file_size = bytes::to_u64(&s.read_block(8)?, 0, false);
    if file_size > u64::try_from(s.length()).unwrap_or(0) {
        return Ok(None);
    }
    let metadata_offset = bytes::to_u64(&s.read_block(8)?, 0, false);
    if metadata_offset > file_size {
        return Ok(None);
    }
    if s.read_block(4)? != b"fmt " {
        return Ok(None);
    }
    if bytes::to_u64(&s.read_block(8)?, 0, false) != 52 {
        return Ok(None);
    }
    let audio = dsf_audio(&s.read_block(52)?);
    // A metadata offset of 0 means an empty ID3v2 tag: no properties, no pictures.
    let tag = if metadata_offset == 0 {
        None
    } else {
        Some(Id3v2Tag::read(
            s,
            i64::try_from(metadata_offset).unwrap_or(i64::MAX),
        )?)
    };
    Ok(Some(Opened {
        format: TaglibFormat::Dsf,
        tags: tag.as_ref().map_or_else(Vec::new, |tag| tag.properties().rows()),
        raw: None,
        audio: Some(Audio {
            pictures: tag.as_ref().map_or(0, Tag::pictures),
            ..audio
        }),
    }))
}

/// `DSF::Properties::read` on the `fmt ` chunk's 52 bytes (fewer at the end of the file).
fn dsf_audio(data: &[u8]) -> Audio {
    let channels = bytes::to_u32(data, 12, false);
    let sampling_frequency = bytes::to_u32(data, 16, false);
    let bits_per_sample = bytes::to_u32(data, 20, false);
    let sample_count = bytes::to_i64(data, 24, false);

    let bits = sampling_frequency
        .wrapping_mul(bits_per_sample)
        .wrapping_mul(channels);
    let bitrate = (f64::from(bits) / 1000.0 + 0.5) as u32;

    let mut length: u32 = 0;
    if sampling_frequency > 0 && sample_count > 0 {
        let milliseconds = sample_count as f64 * 1000.0 / f64::from(sampling_frequency) + 0.5;
        if milliseconds < f64::from(u32::MAX) {
            length = milliseconds as u32;
        }
    }
    Audio {
        length_ms: length as i32,
        channels: channels as i32,
        sample_rate: sampling_frequency as i32,
        bitrate: bitrate as i32,
        bits_per_sample: bits_per_sample as i32,
        codec: TStr::new(),
        pictures: 0,
    }
}
