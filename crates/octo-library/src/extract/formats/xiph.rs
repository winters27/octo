//! TagLib's `Ogg::XiphComment` as reading needs it: the comment block parse with its field and
//! key checks, the field map that is the property map, and the pictures that
//! `METADATA_BLOCK_PICTURE` and `COVERART` fields carry.

use super::bytes;
use super::flac;
use super::property_map::PropertyMap;
use super::tag::Tag;
use super::tstring::{Enc, TStr, join};
use crate::read::PictureMark;

/// `MAX_XIPH_COMMENT_FIELD_COUNT`.
const MAX_FIELD_COUNT: u32 = 50000;

/// A parsed Xiph comment: its fields (keys in upper case, values never empty) and how many
/// pictures it holds.
#[derive(Clone, Debug, Default)]
pub(crate) struct XiphComment {
    fields: PropertyMap,
    pictures: usize,
    /// The marks of the pictures counted, in comment order.
    marks: Vec<PictureMark>,
}

/// `XiphComment::checkKey`: at least one unit, each in 0x20..=0x7D and not `=`.
fn check_key(key: &TStr) -> bool {
    !key.is_empty() && key.0.iter().all(|c| (0x20..=0x7d).contains(c) && *c != 0x3d)
}

/// The 6-bit value of a base64 character, or 0x80 for a character outside the alphabet.
fn base64_value(c: u8) -> u8 {
    match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 0x3e,
        b'/' => 0x3f,
        _ => 0x80,
    }
}

/// `ByteVector::fromBase64`: groups of four characters; `=` in the third or fourth place ends
/// the data. Anything left over (a bad character, a short group, text after the padding)
/// makes the whole answer empty.
fn from_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut len = input.len();
    let mut src = 0;
    while len >= 4 {
        let s = &input[src..src + 4];
        if base64_value(s[0]) == 0x80 || base64_value(s[1]) == 0x80 {
            break;
        }
        out.push(((base64_value(s[0]) << 2) & 0xfc) | ((base64_value(s[1]) >> 4) & 0x03));
        if s[2] == b'=' {
            len -= 4;
            break;
        }
        if base64_value(s[2]) == 0x80 {
            break;
        }
        out.push(((base64_value(s[1]) & 0x0f) << 4) | ((base64_value(s[2]) >> 2) & 0x0f));
        if s[3] == b'=' {
            len -= 4;
            break;
        }
        if base64_value(s[3]) == 0x80 {
            break;
        }
        out.push(((base64_value(s[2]) & 0x03) << 6) | (base64_value(s[3]) & 0x3f));
        src += 4;
        len -= 4;
    }
    if len == 0 { out } else { Vec::new() }
}

impl XiphComment {
    /// An empty comment (`XiphComment()`).
    pub(crate) fn new() -> XiphComment {
        XiphComment::default()
    }

    /// The marks of the pictures the comment holds, in comment order.
    pub(crate) fn picture_marks(&self) -> &[PictureMark] {
        &self.marks
    }

    /// `XiphComment(data)`: the vendor string, the field count, then `KEY=value` fields, each
    /// after its 32-bit little-endian length. A field without `=` past its first byte, with a
    /// bad key or with an empty value is dropped; a field running past the data ends the parse.
    pub(crate) fn parse(data: &[u8]) -> XiphComment {
        let mut comment = XiphComment::new();
        let size = data.len();
        if size < 8 {
            return comment;
        }
        let mut pos: usize = 0;
        let vendor_length = bytes::to_u32(data, pos, false) as usize;
        pos += 4;
        if vendor_length > size - pos {
            return comment;
        }
        pos += vendor_length;
        if size - pos < 4 {
            return comment;
        }
        let field_count = bytes::to_u32(data, pos, false);
        pos += 4;
        if field_count > MAX_FIELD_COUNT || field_count as usize > (size - 8) / 4 {
            return comment;
        }
        for _ in 0..field_count {
            if size - pos < 4 {
                break;
            }
            let length = bytes::to_u32(data, pos, false) as usize;
            pos += 4;
            if length > size - pos {
                break;
            }
            let entry = &data[pos..pos + length];
            pos += length;

            let sep = bytes::find(entry, b"=", 0, 1);
            if sep < 1 {
                continue;
            }
            let sep = sep as usize;
            let key = TStr::from_bytes(&entry[..sep], Enc::Utf8).upper();
            if !check_key(&key) {
                continue;
            }
            if key.eq_lit("METADATA_BLOCK_PICTURE") || key.eq_lit("COVERART") {
                let text = &entry[sep + 1..];
                let picture = from_base64(text);
                if picture.is_empty() {
                    continue;
                }
                // The key's first unit tells the two apart: a FLAC picture block must parse,
                // any other decoded data counts as an image.
                if key.0[0] == u16::from(b'M') {
                    if flac::picture_parses(&picture, text.len()) {
                        comment.pictures += 1;
                        comment.marks.push(PictureMark::of(&picture));
                    }
                } else {
                    comment.pictures += 1;
                    comment.marks.push(PictureMark::of(&picture));
                }
            } else {
                comment.add_field(&key, TStr::from_bytes(&entry[sep + 1..], Enc::Utf8));
            }
        }
        comment
    }

    /// `addField(key, value, false)`.
    fn add_field(&mut self, key: &TStr, value: TStr) {
        if !check_key(key) {
            return;
        }
        if !key.is_empty() && !value.is_empty() {
            self.fields.entry(key).push(value);
        }
    }

    /// The first value of the first of `keys` that has values, as `toInt()` reads it.
    fn first_number(&self, keys: &[&str]) -> u32 {
        for key in keys {
            if let Some(values) = self.fields.get(&TStr::lit(key))
                && let Some(first) = values.first()
            {
                return first.to_int_value() as u32;
            }
        }
        0
    }

    /// The values of the first of `keys` that has values, joined with ` / `.
    fn joined(&self, keys: &[&str]) -> TStr {
        for key in keys {
            if let Some(values) = self.fields.get(&TStr::lit(key))
                && !values.is_empty()
            {
                return join(values, " / ");
            }
        }
        TStr::new()
    }
}

impl Tag for XiphComment {
    fn title(&self) -> TStr {
        self.joined(&["TITLE"])
    }

    fn artist(&self) -> TStr {
        self.joined(&["ARTIST"])
    }

    fn album(&self) -> TStr {
        self.joined(&["ALBUM"])
    }

    fn comment(&self) -> TStr {
        self.joined(&["DESCRIPTION", "COMMENT"])
    }

    fn genre(&self) -> TStr {
        self.joined(&["GENRE"])
    }

    fn year(&self) -> u32 {
        self.first_number(&["DATE", "YEAR"])
    }

    fn track(&self) -> u32 {
        self.first_number(&["TRACKNUMBER", "TRACKNUM"])
    }

    /// `XiphComment::isEmpty`: no field has a value; pictures do not count.
    fn is_empty(&self) -> bool {
        self.fields.iter().all(|(_, values)| values.is_empty())
    }

    /// `XiphComment::properties`: the field map as it is.
    fn properties(&self) -> PropertyMap {
        self.fields.clone()
    }

    fn pictures(&self) -> usize {
        self.pictures
    }
}
