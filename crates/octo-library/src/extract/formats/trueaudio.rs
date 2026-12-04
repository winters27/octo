//! TagLib's TrueAudio file (`TrueAudio::File`, `TrueAudio::Properties`): the "TTA1" header after
//! any ID3v2 tag, with an ID3v1 tag at the end.

use super::bytes;
use super::id3v1::Id3v1Tag;
use super::id3v2::Id3v2Tag;
use super::stream::{Res, Stream};
use super::tag::{Tag, union_pictures, union_properties};
use super::tagutils;
use super::tstring::TStr;
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// `TrueAudio::HeaderSize`.
const HEADER_SIZE: usize = 18;

#[derive(Default)]
struct Properties {
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    bits_per_sample: i32,
}

impl Properties {
    /// `TrueAudio::Properties::read`: only version 1 headers give values.
    fn read(data: &[u8], stream_length: i64) -> Properties {
        let mut p = Properties::default();
        if data.len() < 4 || !bytes::starts_with(data, b"TTA") {
            return p;
        }
        // `ByteVector::operator[]` gives a signed char.
        let version = i32::from(data[3] as i8) - i32::from(b'0');
        if version != 1 || data.len() < 18 {
            return p;
        }
        p.channels = i32::from(bytes::to_i16(data, 6, false));
        p.bits_per_sample = i32::from(bytes::to_i16(data, 8, false));
        p.sample_rate = bytes::to_u32(data, 10, false) as i32;
        let sample_frames = bytes::to_u32(data, 14, false);
        if sample_frames > 0 && p.sample_rate > 0 {
            let length = f64::from(sample_frames) * 1000.0 / f64::from(p.sample_rate);
            let max_int = f64::from(i32::MAX);
            if length > 0.0 && length + 0.5 <= max_int {
                p.length = (length + 0.5) as i32;
                let bitrate = stream_length as f64 * 8.0 / length;
                if bitrate >= 0.0 && bitrate + 0.5 <= max_int {
                    p.bitrate = (bitrate + 0.5) as i32;
                }
            }
        }
        p
    }
}

/// `TrueAudio::File::isSupported`: "TTA" after any ID3v2 tag.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 3, true)?;
    Ok(id == b"TTA")
}

/// `TrueAudio::File(stream, true)`: always valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let id3v2_location = tagutils::find_id3v2(s)?;
    let id3v2 = if id3v2_location >= 0 {
        Some(Id3v2Tag::read(s, id3v2_location)?)
    } else {
        None
    };
    let id3v1_location = tagutils::find_id3v1(s)?;
    let id3v1 = if id3v1_location >= 0 {
        Some(Id3v1Tag::read(s, id3v1_location)?)
    } else {
        None
    };

    let mut stream_length = if id3v1_location >= 0 {
        id3v1_location
    } else {
        s.length()
    };
    match &id3v2 {
        Some(tag) => {
            // `long ID3v2OriginalSize` is 32 bits.
            let start = id3v2_location + i64::from(tag.complete_tag_size() as i32);
            s.seek_to(start);
            stream_length -= start;
        }
        None => s.seek_to(0),
    }
    let header = s.read_block(HEADER_SIZE)?;
    let p = Properties::read(&header, stream_length);

    let tags: [Option<&dyn Tag>; 2] = [
        id3v2.as_ref().map(|t| t as &dyn Tag),
        id3v1.as_ref().map(|t| t as &dyn Tag),
    ];
    Ok(Some(Opened {
        format: TaglibFormat::TrueAudio,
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
