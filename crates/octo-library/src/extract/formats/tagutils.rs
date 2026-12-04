//! TagLib's `tagutils`: where the ID3v1, ID3v2 and APE tags of a file sit, and a file's first
//! bytes after any ID3v2 tag; plus the ID3v2 header's whole-tag size, which several readers skip.

use super::bytes;
use super::stream::{From, Res, Stream};

pub(crate) const ID3V1_ID: &[u8] = b"TAG";
pub(crate) const ID3V2_ID: &[u8] = b"ID3";
pub(crate) const APE_ID: &[u8] = b"APETAGEX";

/// The ID3v2 header's fields that decide the tag's size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Id3v2Header {
    pub(crate) major_version: u32,
    pub(crate) revision: u32,
    pub(crate) unsynchronisation: bool,
    pub(crate) extended_header: bool,
    pub(crate) experimental: bool,
    pub(crate) footer_present: bool,
    pub(crate) tag_size: u32,
}

/// `SynchData::toUInt`: 7 bits a byte, or a plain big-endian number when a byte has its high
/// bit set.
pub(crate) fn synch_to_u32(data: &[u8]) -> u32 {
    if data.is_empty() {
        return 0;
    }
    let last = if data.len() > 4 { 3 } else { data.len() - 1 };
    let mut sum: u32 = 0;
    let mut not_synch_safe = false;
    for (i, byte) in data.iter().take(last + 1).enumerate() {
        if byte & 0x80 != 0 {
            not_synch_safe = true;
            break;
        }
        sum |= u32::from(byte & 0x7f) << ((last - i) * 7);
    }
    if not_synch_safe {
        if data.len() >= 4 {
            sum = bytes::to_u32(data, 0, true);
        } else {
            let mut tmp = data.to_vec();
            tmp.resize(4, 0);
            sum = bytes::to_u32(&tmp, 0, true);
        }
    }
    sum
}

impl Id3v2Header {
    /// `ID3v2::Header(data)`: version 4 and size 0 when the data is short or a size byte or
    /// the version is out of range.
    pub(crate) fn parse(data: &[u8]) -> Id3v2Header {
        let mut header = Id3v2Header {
            major_version: 4,
            ..Id3v2Header::default()
        };
        if data.len() < 10 {
            return header;
        }
        let size = &data[6..10];
        if size.iter().any(|b| *b >= 128) {
            return header;
        }
        if data[3] == 0xff || data[4] == 0xff {
            return header;
        }
        header.major_version = data[3] as i8 as i32 as u32;
        header.revision = data[4] as i8 as i32 as u32;
        let flags = data[5];
        header.unsynchronisation = flags & 0x80 != 0;
        header.extended_header = flags & 0x40 != 0;
        header.experimental = flags & 0x20 != 0;
        header.footer_present = flags & 0x10 != 0;
        header.tag_size = synch_to_u32(size);
        header
    }

    /// `completeTagSize`: the tag with its header and footer.
    pub(crate) fn complete_tag_size(&self) -> u32 {
        let footer = if self.footer_present { 10 } else { 0 };
        self.tag_size.wrapping_add(10).wrapping_add(footer)
    }
}

/// `Utils::findID3v1`.
pub(crate) fn find_id3v1(s: &mut Stream<'_>) -> Res<i64> {
    if s.length() >= 131 {
        s.seek(-131, From::End);
        let p = s.tell() + 3;
        let data = s.read_block(8)?;
        if bytes::contains_at(&data, ID3V1_ID, 3, 0, usize::MAX) && data != APE_ID {
            return Ok(p);
        }
    } else {
        s.seek(-128, From::End);
        let p = s.tell();
        if s.read_block(3)? == ID3V1_ID {
            return Ok(p);
        }
    }
    Ok(-1)
}

/// `Utils::findID3v2`.
pub(crate) fn find_id3v2(s: &mut Stream<'_>) -> Res<i64> {
    s.seek_to(0);
    if s.read_block(3)? == ID3V2_ID {
        return Ok(0);
    }
    Ok(-1)
}

/// `Utils::findAPE`.
pub(crate) fn find_ape(s: &mut Stream<'_>, id3v1_location: i64) -> Res<i64> {
    if id3v1_location >= 0 {
        s.seek(id3v1_location - 32, From::Start);
    } else {
        s.seek(-32, From::End);
    }
    let p = s.tell();
    if s.read_block(8)? == APE_ID {
        return Ok(p);
    }
    Ok(-1)
}

/// `Utils::readHeader`: `length` bytes from the start, or from after an ID3v2 tag; the position
/// is kept. Also answers where the bytes were read.
pub(crate) fn read_header(s: &mut Stream<'_>, length: usize, skip_id3v2: bool) -> Res<(Vec<u8>, i64)> {
    let original = s.tell();
    let mut offset: i64 = 0;
    if skip_id3v2 {
        s.seek_to(0);
        let data = s.read_block(10)?;
        if bytes::starts_with(&data, ID3V2_ID) {
            offset = i64::from(Id3v2Header::parse(&data).complete_tag_size());
        }
    }
    s.seek_to(offset);
    let header = s.read_block(length)?;
    s.seek_to(original);
    Ok((header, offset))
}
