//! TagLib's APE tag (`APE::Tag`, `APE::Footer`, `APE::Item`) as read from a file: the footer,
//! the items in key order, the property map with TagLib's key names, and the cover pictures.
//! Also the tag layout the APE, WavPack and MPC files share: an ID3v1 tag last, an APE tag
//! before it.

use std::collections::BTreeMap;

use super::bytes;
use super::id3v1::Id3v1Tag;
use super::property_map::PropertyMap;
use super::stream::{Res, Stream};
use super::tag::Tag;
use super::tagutils;
use super::tstring::{Enc, TStr, join};

/// `APE::Footer::size()`.
pub(crate) const FOOTER_SIZE: u32 = 32;
const MIN_KEY_LENGTH: u32 = 2;
const MAX_KEY_LENGTH: u32 = 255;
const MAX_ITEM_COUNT: u32 = 50000;
const FRONT_COVER: &str = "COVER ART (FRONT)";
const BACK_COVER: &str = "COVER ART (BACK)";

/// `APE::Item::ItemTypes`: 0 text, 1 binary, 2 locator; the two flag bits can also give 3.
const ITEM_TEXT: u32 = 0;
const ITEM_BINARY: u32 = 1;
const ITEM_LOCATOR: u32 = 2;

/// `APE::Footer`: the fields a read uses.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ApeFooter {
    header_present: bool,
    item_count: u32,
    tag_size: u32,
}

impl ApeFooter {
    /// `parse`: nothing changes when the data is shorter than a footer.
    fn parse(&mut self, data: &[u8]) {
        if data.len() < FOOTER_SIZE as usize {
            return;
        }
        self.tag_size = bytes::to_u32(data, 12, false);
        self.item_count = bytes::to_u32(data, 16, false);
        let flags = bytes::to_u32(data, 20, false);
        self.header_present = flags & (1 << 31) != 0;
    }

    /// `completeTagSize`: the items and footer, plus the header when there is one.
    pub(crate) fn complete_tag_size(&self) -> u32 {
        if self.header_present {
            self.tag_size.wrapping_add(FOOTER_SIZE)
        } else {
            self.tag_size
        }
    }
}

/// `APE::Item`.
#[derive(Clone, Debug, Default)]
struct ApeItem {
    kind: u32,
    key: TStr,
    value: Vec<u8>,
    text: Vec<TStr>,
}

/// `ByteVectorList::split(v, '\0')`: an empty piece for each NUL that directly follows another
/// NUL or starts the data, none for a NUL that ends it.
fn split_nul(v: &[u8]) -> Vec<&[u8]> {
    let mut list = Vec::new();
    let mut previous = 0;
    for (offset, byte) in v.iter().enumerate() {
        if *byte == 0 {
            list.push(&v[previous..offset]);
            previous = offset + 1;
        }
    }
    if previous < v.len() {
        list.push(&v[previous..]);
    }
    list
}

impl ApeItem {
    /// `APE::Item::parse`: the key runs to the NUL the caller found, the value follows it.
    fn parse(data: &[u8]) -> ApeItem {
        let mut item = ApeItem::default();
        if data.len() < 11 {
            return item;
        }
        let value_length = bytes::to_u32(data, 0, false);
        let flags = bytes::to_u32(data, 4, false);
        let key_end = data[8..]
            .iter()
            .position(|b| *b == 0)
            .map_or(data.len(), |p| p + 8);
        item.key = TStr::latin1(&data[8..key_end]);
        let value = bytes::mid(data, 8 + item.key.len() + 1, value_length as usize);
        item.kind = (flags >> 1) & 3;
        if item.kind == ITEM_TEXT {
            item.text = split_nul(value)
                .into_iter()
                .map(|piece| TStr::from_bytes(piece, Enc::Utf8))
                .collect();
        } else {
            item.value = value.to_vec();
        }
        item
    }

    /// `APE::Item::isEmpty`.
    fn is_empty(&self) -> bool {
        match self.kind {
            ITEM_TEXT => self.text.is_empty() || (self.text.len() == 1 && self.text[0].is_empty()),
            ITEM_BINARY | ITEM_LOCATOR => self.value.is_empty(),
            _ => false,
        }
    }

    /// `APE::Item::toString`: the first value of a text item.
    fn to_tstr(&self) -> TStr {
        if self.kind == ITEM_TEXT && !self.is_empty() {
            self.text[0].clone()
        } else {
            TStr::new()
        }
    }
}

/// `isKeyValid`: printable ASCII and none of the names other tags start with.
fn is_key_valid(key: &[u8]) -> bool {
    if key.iter().any(|c| *c < 32 || *c > 126) {
        return false;
    }
    let upper = TStr::latin1(key).upper();
    !["ID3", "TAG", "OGGS", "MP+"]
        .iter()
        .any(|invalid| upper.eq_lit(invalid))
}

/// `APE::Tag` as read from a file.
#[derive(Default)]
pub(crate) struct ApeTag {
    footer: ApeFooter,
    items: BTreeMap<TStr, ApeItem>,
}

impl ApeTag {
    /// `APE::Tag(file, footerLocation)`.
    pub(crate) fn read(s: &mut Stream<'_>, footer_location: i64) -> Res<ApeTag> {
        let mut tag = ApeTag::default();
        s.seek_to(footer_location);
        let footer = s.read_block(FOOTER_SIZE as usize)?;
        tag.footer.parse(&footer);
        let tag_size = tag.footer.tag_size;
        // `unsigned long` is 32 bits on wasm32: the length is compared modulo 2^32.
        if tag_size <= FOOTER_SIZE || tag_size > s.length() as u32 {
            return Ok(tag);
        }
        s.seek_to(footer_location + i64::from(FOOTER_SIZE) - i64::from(tag_size));
        let data = s.read_block((tag_size - FOOTER_SIZE) as usize)?;
        tag.parse(s, &data)?;
        Ok(tag)
    }

    pub(crate) fn footer(&self) -> &ApeFooter {
        &self.footer
    }

    /// `APE::Tag::parse`.
    fn parse(&mut self, s: &Stream<'_>, data: &[u8]) -> Res<()> {
        if data.len() < 11 {
            return Ok(());
        }
        let size = data.len() as u32;
        let mut pos: u32 = 0;
        let mut i: u32 = 0;
        while i < self.footer.item_count && pos <= size - 11 {
            s.step()?;
            if i >= MAX_ITEM_COUNT {
                return Ok(());
            }
            let null_pos = bytes::find(data, &[0], (pos + 8) as usize, 1);
            if null_pos < 0 {
                return Ok(());
            }
            let key_length = (null_pos as u32).wrapping_sub(pos).wrapping_sub(8);
            let val_length = bytes::to_u32(data, pos as usize, false);
            if val_length >= size || pos > size - val_length {
                return Ok(());
            }
            if (MIN_KEY_LENGTH..=MAX_KEY_LENGTH).contains(&key_length)
                && is_key_valid(bytes::mid(data, (pos + 8) as usize, key_length as usize))
            {
                let item = ApeItem::parse(bytes::mid(data, pos as usize, usize::MAX));
                self.items.insert(item.key.upper(), item);
            }
            pos = pos
                .wrapping_add(key_length)
                .wrapping_add(val_length)
                .wrapping_add(9);
            i += 1;
        }
        Ok(())
    }

    fn item(&self, key: &str) -> Option<&ApeItem> {
        self.items.get(&TStr::lit(key))
    }

    /// The text fields: every value of a non-empty item, joined with " / ".
    fn joined(&self, key: &str) -> TStr {
        match self.item(key) {
            Some(item) if !item.is_empty() => join(&item.text, " / "),
            _ => TStr::new(),
        }
    }

    /// The number fields: `toInt` of the first value, as unsigned.
    fn number(&self, key: &str) -> u32 {
        match self.item(key) {
            Some(item) if !item.is_empty() => item.to_tstr().to_int_value() as u32,
            _ => 0,
        }
    }
}

/// `keyConversions`: APE item names and the property names they give.
const KEY_CONVERSIONS: [(&str, &str); 7] = [
    ("TRACKNUMBER", "TRACK"),
    ("DATE", "YEAR"),
    ("ALBUMARTIST", "ALBUM ARTIST"),
    ("DISCNUMBER", "DISC"),
    ("REMIXER", "MIXARTIST"),
    ("RELEASESTATUS", "MUSICBRAINZ_ALBUMSTATUS"),
    ("RELEASETYPE", "MUSICBRAINZ_ALBUMTYPE"),
];

impl Tag for ApeTag {
    fn title(&self) -> TStr {
        self.joined("TITLE")
    }
    fn artist(&self) -> TStr {
        self.joined("ARTIST")
    }
    fn album(&self) -> TStr {
        self.joined("ALBUM")
    }
    fn comment(&self) -> TStr {
        self.joined("COMMENT")
    }
    fn genre(&self) -> TStr {
        self.joined("GENRE")
    }
    fn year(&self) -> u32 {
        self.number("YEAR")
    }
    fn track(&self) -> u32 {
        self.number("TRACK")
    }

    /// `APE::Tag::isEmpty`: no items at all.
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// `APE::Tag::properties`: text items only, under their property names.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        for (key, item) in &self.items {
            let mut name = key.upper();
            if item.kind != ITEM_TEXT || name.is_empty() {
                continue;
            }
            for (property, ape) in KEY_CONVERSIONS {
                if name.eq_lit(ape) {
                    name = TStr::lit(property);
                }
            }
            map.entry(&name).extend(item.text.iter().cloned());
        }
        map
    }

    /// `complexProperties("PICTURE")`: the front and back cover items that are binary.
    fn pictures(&self) -> usize {
        [FRONT_COVER, BACK_COVER]
            .iter()
            .filter(|key| self.item(key).is_some_and(|item| item.kind == ITEM_BINARY))
            .count()
    }
}

/// The tags at the end of an APE, WavPack or MPC file, read as those files read them.
pub(crate) struct EndTags {
    pub(crate) ape: Option<ApeTag>,
    /// Where the APE tag starts, after the shift by its size; can be below 0 for a tag whose
    /// size is larger than the bytes before its footer.
    pub(crate) ape_location: i64,
    pub(crate) id3v1: Option<Id3v1Tag>,
    pub(crate) id3v1_location: i64,
}

impl EndTags {
    /// `findID3v1`, the ID3v1 tag, `findAPE` and the APE tag, in that order.
    pub(crate) fn read(s: &mut Stream<'_>) -> Res<EndTags> {
        let id3v1_location = tagutils::find_id3v1(s)?;
        let id3v1 = if id3v1_location >= 0 {
            Some(Id3v1Tag::read(s, id3v1_location)?)
        } else {
            None
        };
        let mut ape_location = tagutils::find_ape(s, id3v1_location)?;
        let mut ape = None;
        if ape_location >= 0 {
            let tag = ApeTag::read(s, ape_location)?;
            // `long APESize` is 32 bits: a size of 2^31 or more turns negative.
            let size = tag.footer().complete_tag_size() as i32;
            ape_location = ape_location + i64::from(FOOTER_SIZE) - i64::from(size);
            ape = Some(tag);
        }
        Ok(EndTags {
            ape,
            ape_location,
            id3v1,
            id3v1_location,
        })
    }

    /// The audio data's end: the APE tag, else the ID3v1 tag, else the file's end.
    pub(crate) fn stream_end(&self, s: &Stream<'_>) -> i64 {
        if self.ape_location >= 0 {
            self.ape_location
        } else if self.id3v1_location >= 0 {
            self.id3v1_location
        } else {
            s.length()
        }
    }

    /// The `TagUnion` order of these files: APE, then ID3v1.
    pub(crate) fn tags(&self) -> [Option<&dyn Tag>; 2] {
        [
            self.ape.as_ref().map(|t| t as &dyn Tag),
            self.id3v1.as_ref().map(|t| t as &dyn Tag),
        ]
    }
}
