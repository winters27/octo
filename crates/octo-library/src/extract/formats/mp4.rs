//! TagLib's MP4 file: the atom tree and its validity, the iTunes item list (`moov.udta.meta.ilst`
//! and `moov.udta.stem`) with its property map and cover count, the audio properties of the first
//! sound track, and go-taglib's raw item rows and codec name.

use std::collections::BTreeMap;

use super::property_map::PropertyMap;
use super::stream::{From, Res, Stream};
use super::tagutils::read_header;
use super::tstring::{Enc, TStr};
use super::{Audio, Opened};
use super::{bytes, id3v1};
use crate::extract::TaglibFormat;

/// Atoms whose payload is a list of child atoms.
const CONTAINERS: [&[u8]; 12] = [
    b"moov", b"udta", b"mdia", b"meta", b"ilst", b"stbl", b"minf", b"moof", b"traf", b"trak", b"stsd",
    b"stem",
];

/// The first child names that mark a `meta` atom without version and flags.
const META_CHILDREN: [&[u8]; 5] = [b"hdlr", b"ilst", b"mhdr", b"ctry", b"lang"];

const MAX_ATOM_COUNT: u32 = 50000;
const MAX_ATOM_COUNT_PER_LEVEL: usize = 50000;
const MAX_ATOM_DEPTH: i32 = 64;

/// `"----:com.apple.iTunes:"`, the free-form names the property map knows by their last part.
const FREE_FORM_PREFIX: &[u8] = b"----:com.apple.iTunes:";

/// `TypeUTF8`, the data type of text values.
const TYPE_UTF8: i32 = 1;

/// `readBlock` takes a 32-bit `size_t` on wasm32, so an atom length is cut to 32 bits.
fn block_len(length: i64) -> usize {
    length as u32 as usize
}

/// `ByteVector::containsAt(pattern, offset)`.
fn has_at(v: &[u8], pattern: &[u8], offset: usize) -> bool {
    bytes::contains_at(v, pattern, offset, 0, usize::MAX)
}

/// One `MP4::Atom`: where it sits, its length (0 when invalid), its name and its children.
struct Atom {
    offset: i64,
    length: i64,
    name: Vec<u8>,
    children: Vec<usize>,
}

/// `MP4::Atoms`: every atom read, and the root level by index.
struct Atoms {
    nodes: Vec<Atom>,
    roots: Vec<usize>,
}

impl Atoms {
    /// `Atoms(File *)`: root atoms from the start while 8 bytes remain, until an invalid one.
    fn read(s: &mut Stream<'_>) -> Res<Atoms> {
        let mut atoms = Atoms {
            nodes: Vec::new(),
            roots: Vec::new(),
        };
        let mut count: u32 = 0;
        s.seek(0, From::End);
        let end = s.tell();
        s.seek_to(0);
        while s.tell() + 8 <= end {
            let atom = atoms.read_atom(s, 0, &mut count)?;
            atoms.roots.push(atom);
            if atoms.nodes[atom].length == 0 {
                break;
            }
            if atoms.roots.len() > MAX_ATOM_COUNT_PER_LEVEL {
                atoms.roots.clear();
                break;
            }
        }
        Ok(atoms)
    }

    /// `Atom::read`: the header (with a 64-bit size when the size is 1, the rest of the file
    /// when it is 0), then the children of a container. An invalid atom has length 0 and moves
    /// the position to the end of the file.
    fn read_atom(&mut self, s: &mut Stream<'_>, depth: i32, count: &mut u32) -> Res<usize> {
        let offset = s.tell();
        let index = self.nodes.len();
        self.nodes.push(Atom {
            offset,
            length: 0,
            name: Vec::new(),
            children: Vec::new(),
        });
        *count = count.saturating_add(1);
        if *count > MAX_ATOM_COUNT {
            s.seek(0, From::End);
            return Ok(index);
        }
        let header = s.read_block(8)?;
        if header.len() != 8 {
            s.seek(0, From::End);
            return Ok(index);
        }
        let mut length = i64::from(bytes::to_u32(&header, 0, true));
        if length == 0 {
            length = s.length() - offset;
        } else if length == 1 {
            length = bytes::to_i64(&s.read_block(8)?, 0, true);
        }
        if length < 8 || length > s.length() - offset {
            s.seek(0, From::End);
            return Ok(index);
        }
        let name = header[4..8].to_vec();
        self.nodes[index].length = length;
        self.nodes[index].name.clone_from(&name);
        let end = offset.saturating_add(length);

        if name == b"stem" {
            s.seek_to(end);
            return Ok(index);
        }
        if !CONTAINERS.contains(&name.as_slice()) {
            s.seek_to(end);
            return Ok(index);
        }
        if name == b"meta" {
            let after_meta = s.tell();
            let next = s.read_block(8)?;
            let next_name = bytes::mid(&next, 4, 4);
            let full_atom = !META_CHILDREN.contains(&next_name);
            s.seek_to(after_meta + if full_atom { 4 } else { 0 });
        } else if name == b"stsd" {
            s.seek(8, From::Current);
        }
        if depth > MAX_ATOM_DEPTH {
            return Ok(index);
        }
        while s.tell() < end {
            if self.nodes[index].children.len() >= MAX_ATOM_COUNT_PER_LEVEL {
                self.nodes[index].children.clear();
                self.nodes[index].length = 0;
                s.seek(0, From::End);
                return Ok(index);
            }
            let child = self.read_atom(s, depth + 1, count)?;
            self.nodes[index].children.push(child);
            if self.nodes[child].length == 0 {
                return Ok(index);
            }
        }
        Ok(index)
    }

    /// `Atom::find` over a list: the first atom named `path[0]`, then the rest of the path
    /// inside it only.
    fn find(&self, list: &[usize], path: &[&[u8]]) -> Option<usize> {
        let (first, rest) = path.split_first()?;
        let hit = *list.iter().find(|i| self.nodes[**i].name.as_slice() == *first)?;
        if rest.is_empty() {
            Some(hit)
        } else {
            self.find(&self.nodes[hit].children, rest)
        }
    }

    fn find_root(&self, path: &[&[u8]]) -> Option<usize> {
        self.find(&self.roots, path)
    }

    /// `checkValid`: no atom in the list or below it has length 0.
    fn check_valid(&self, s: &Stream<'_>, list: &[usize]) -> Res<bool> {
        for &i in list {
            s.step()?;
            if self.nodes[i].length == 0 || !self.check_valid(s, &self.nodes[i].children)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `checkRootLevelAtoms`: an invalid root atom before a valid `moov`, or an invalid `moof`,
    /// makes the file invalid; invalid root atoms after a valid `moov` are dropped with
    /// everything after them.
    fn check_root_level_atoms(&mut self, s: &Stream<'_>) -> Res<bool> {
        let mut moov_valid = false;
        for i in 0..self.roots.len() {
            let atom = &self.nodes[self.roots[i]];
            let invalid = atom.length == 0 || !self.check_valid(s, &atom.children)?;
            if !moov_valid && !invalid && atom.name == b"moov" {
                moov_valid = true;
            }
            if invalid {
                if !moov_valid || atom.name == b"moof" {
                    return Ok(false);
                }
                self.roots.truncate(i);
                return Ok(true);
            }
        }
        Ok(true)
    }

    /// `calculateMdatLength`: the lengths of every `mdat` in the list and below it, or 0 for a
    /// list holding an atom of length 0.
    fn mdat_length(&self, s: &Stream<'_>, list: &[usize]) -> Res<i64> {
        let mut total: i64 = 0;
        for &i in list {
            s.step()?;
            let atom = &self.nodes[i];
            if atom.length == 0 {
                return Ok(0);
            }
            if atom.name == b"mdat" {
                total = total.wrapping_add(atom.length);
            }
            total = total.wrapping_add(self.mdat_length(s, &atom.children)?);
        }
        Ok(total)
    }
}

/// `ItemFactory::ItemHandlerType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handler {
    Unknown,
    FreeForm,
    IntPair,
    IntPairNoTrailing,
    Bool,
    Int,
    TextOrInt,
    UInt,
    LongLong,
    Byte,
    Gnre,
    Covr,
    Stem,
    TextImplicit,
    Text,
}

/// `handlerTypeForName`: the item name table, and text for any other 4-byte name.
fn handler_for(name: &[u8]) -> Handler {
    match name {
        b"----" => Handler::FreeForm,
        b"trkn" => Handler::IntPair,
        b"disk" => Handler::IntPairNoTrailing,
        b"cpil" | b"pgap" | b"pcst" | b"shwm" => Handler::Bool,
        b"tmpo" | b"\xa9mvi" | b"\xa9mvc" | b"hdvd" => Handler::Int,
        b"rate" => Handler::TextOrInt,
        b"tvsn" | b"tves" | b"sfID" | b"atID" | b"geID" | b"cmID" => Handler::UInt,
        b"cnID" | b"plID" => Handler::LongLong,
        b"stik" | b"rtng" | b"akID" => Handler::Byte,
        b"gnre" => Handler::Gnre,
        b"covr" => Handler::Covr,
        b"stem" => Handler::Stem,
        b"purl" | b"egid" => Handler::TextImplicit,
        _ if name.len() == 4 => Handler::Text,
        _ => Handler::Unknown,
    }
}

/// `namePropertyMap`: the property key of an item name.
fn mapped_property_key(name: &[u8]) -> Option<&'static str> {
    let key = match name {
        b"\xa9nam" => "TITLE",
        b"\xa9ART" => "ARTIST",
        b"\xa9alb" => "ALBUM",
        b"\xa9cmt" => "COMMENT",
        b"\xa9gen" => "GENRE",
        b"\xa9day" => "DATE",
        b"\xa9wrt" => "COMPOSER",
        b"\xa9grp" => "GROUPING",
        b"aART" => "ALBUMARTIST",
        b"trkn" => "TRACKNUMBER",
        b"disk" => "DISCNUMBER",
        b"cpil" => "COMPILATION",
        b"tmpo" => "BPM",
        b"cprt" => "COPYRIGHT",
        b"\xa9lyr" => "LYRICS",
        b"\xa9too" => "ENCODING",
        b"\xa9enc" => "ENCODEDBY",
        b"soal" => "ALBUMSORT",
        b"soaa" => "ALBUMARTISTSORT",
        b"soar" => "ARTISTSORT",
        b"sonm" => "TITLESORT",
        b"soco" => "COMPOSERSORT",
        b"sosn" => "SHOWSORT",
        b"shwm" => "SHOWWORKMOVEMENT",
        b"pgap" => "GAPLESSPLAYBACK",
        b"pcst" => "PODCAST",
        b"catg" => "PODCASTCATEGORY",
        b"desc" => "PODCASTDESC",
        b"egid" => "PODCASTID",
        b"purl" => "PODCASTURL",
        b"tves" => "TVEPISODE",
        b"tven" => "TVEPISODEID",
        b"tvnn" => "TVNETWORK",
        b"tvsn" => "TVSEASON",
        b"tvsh" => "TVSHOW",
        b"\xa9wrk" => "WORK",
        b"\xa9mvn" => "MOVEMENTNAME",
        b"\xa9mvi" => "MOVEMENTNUMBER",
        b"\xa9mvc" => "MOVEMENTCOUNT",
        b"ownr" => "OWNER",
        b"----:com.apple.iTunes:MusicBrainz Track Id" => "MUSICBRAINZ_TRACKID",
        b"----:com.apple.iTunes:MusicBrainz Artist Id" => "MUSICBRAINZ_ARTISTID",
        b"----:com.apple.iTunes:MusicBrainz Album Id" => "MUSICBRAINZ_ALBUMID",
        b"----:com.apple.iTunes:MusicBrainz Album Artist Id" => "MUSICBRAINZ_ALBUMARTISTID",
        b"----:com.apple.iTunes:MusicBrainz Release Group Id" => "MUSICBRAINZ_RELEASEGROUPID",
        b"----:com.apple.iTunes:MusicBrainz Release Track Id" => "MUSICBRAINZ_RELEASETRACKID",
        b"----:com.apple.iTunes:MusicBrainz Work Id" => "MUSICBRAINZ_WORKID",
        b"----:com.apple.iTunes:MusicBrainz Album Release Country" => "RELEASECOUNTRY",
        b"----:com.apple.iTunes:MusicBrainz Album Status" => "RELEASESTATUS",
        b"----:com.apple.iTunes:MusicBrainz Album Type" => "RELEASETYPE",
        b"----:com.apple.iTunes:ARTISTS" => "ARTISTS",
        b"----:com.apple.iTunes:ORIGINALDATE" => "ORIGINALDATE",
        b"----:com.apple.iTunes:RELEASEDATE" => "RELEASEDATE",
        b"----:com.apple.iTunes:ASIN" => "ASIN",
        b"----:com.apple.iTunes:LABEL" => "LABEL",
        b"----:com.apple.iTunes:LYRICIST" => "LYRICIST",
        b"----:com.apple.iTunes:CONDUCTOR" => "CONDUCTOR",
        b"----:com.apple.iTunes:REMIXER" => "REMIXER",
        b"----:com.apple.iTunes:ENGINEER" => "ENGINEER",
        b"----:com.apple.iTunes:PRODUCER" => "PRODUCER",
        b"----:com.apple.iTunes:DJMIXER" => "DJMIXER",
        b"----:com.apple.iTunes:MIXER" => "MIXER",
        b"----:com.apple.iTunes:SUBTITLE" => "SUBTITLE",
        b"----:com.apple.iTunes:DISCSUBTITLE" => "DISCSUBTITLE",
        b"----:com.apple.iTunes:MOOD" => "MOOD",
        b"----:com.apple.iTunes:ISRC" => "ISRC",
        b"----:com.apple.iTunes:CATALOGNUMBER" => "CATALOGNUMBER",
        b"----:com.apple.iTunes:BARCODE" => "BARCODE",
        b"----:com.apple.iTunes:SCRIPT" => "SCRIPT",
        b"----:com.apple.iTunes:LANGUAGE" => "LANGUAGE",
        b"----:com.apple.iTunes:LICENSE" => "LICENSE",
        b"----:com.apple.iTunes:MEDIA" => "MEDIA",
        _ => return None,
    };
    Some(key)
}

/// `propertyKeyForName`: the mapped key, else the part after `----:com.apple.iTunes:` read as
/// Latin-1 up to its first NUL; empty when neither applies.
fn property_key_for_name(name: &[u8]) -> TStr {
    if let Some(key) = mapped_property_key(name) {
        return TStr::lit(key);
    }
    if bytes::starts_with(name, FREE_FORM_PREFIX) {
        return TStr::from_bytes(&name[FREE_FORM_PREFIX.len()..], Enc::Latin1);
    }
    TStr::new()
}

/// `MP4::Item` as reading builds it: the value kinds go-taglib and the property map tell apart.
enum Item {
    Bool(bool),
    Int(i32),
    IntPair(i32, i32),
    Byte(u8),
    UInt(u32),
    LongLong(i64),
    Strings(Vec<TStr>),
    /// A free-form value whose first data type is not text.
    Bytes,
    /// `covr`: the number of pictures.
    Covers(usize),
    Stem,
}

/// `atomDataTypeFromFlags`: the type field when it is 0 to 255, else `TypeUndefined`.
fn data_type(flags: i32) -> i32 {
    if (0..=255).contains(&flags) { flags } else { 255 }
}

/// `parseData2`: the child atoms of an item's payload as (data type, bytes). Free-form items
/// start with `mean` and `name`; every other child must be `data`, kept when its flags match
/// `expected` (-1 keeps all). A child shorter than 12 bytes or with another name ends the list.
fn parse_data2<'d>(
    s: &Stream<'_>,
    data: &'d [u8],
    expected: i32,
    free_form: bool,
) -> Res<Vec<(i32, &'d [u8])>> {
    let mut result = Vec::new();
    let mut i = 0;
    let mut pos: u32 = 0;
    while (pos as usize) < data.len() {
        s.step()?;
        let at = pos as usize;
        let length = bytes::to_u32(data, at, true) as i32;
        if length < 12 {
            return Ok(result);
        }
        let name = bytes::mid(data, at + 4, 4);
        let flags = bytes::to_u32(data, at + 8, true) as i32;
        if free_form && i < 2 {
            if i == 0 && name != b"mean" {
                return Ok(result);
            }
            if i == 1 && name != b"name" {
                return Ok(result);
            }
            result.push((
                data_type(flags),
                bytes::mid(data, at + 12, (length - 12) as u32 as usize),
            ));
        } else {
            if name != b"data" {
                return Ok(result);
            }
            if expected == -1 || flags == expected {
                // A length of 12 to 15 makes the count negative, which `mid` reads as the rest.
                result.push((
                    data_type(flags),
                    bytes::mid(data, at + 16, (length - 16) as u32 as usize),
                ));
            }
        }
        pos = pos.wrapping_add(length as u32);
        i += 1;
    }
    Ok(result)
}

/// `parseData`: the first kept value, if any.
fn first_data<'d>(s: &Stream<'_>, data: &'d [u8], expected: i32) -> Res<Option<&'d [u8]>> {
    Ok(parse_data2(s, data, expected, false)?.first().map(|(_, d)| *d))
}

fn short_at(v: &[u8], offset: usize) -> i32 {
    i32::from(bytes::to_i16(v, offset, true))
}

/// `parseCovr`: one picture for every `data` child, whatever its flags, until a short child or
/// another name.
fn parse_covr(s: &Stream<'_>, data: &[u8]) -> Res<Option<Item>> {
    let mut count = 0;
    let mut pos: u32 = 0;
    while (pos as usize) < data.len() {
        s.step()?;
        let at = pos as usize;
        let length = bytes::to_u32(data, at, true) as i32;
        if length < 12 {
            break;
        }
        if bytes::mid(data, at + 4, 4) != b"data" {
            break;
        }
        count += 1;
        pos = pos.wrapping_add(length as u32);
    }
    Ok((count > 0).then_some(Item::Covers(count)))
}

/// `parseFreeForm`: `----:<mean>:<name>`, with text values when the first value is text.
fn parse_free_form(s: &Stream<'_>, atom_name: &[u8], data: &[u8]) -> Res<(TStr, Option<Item>)> {
    let list = parse_data2(s, data, -1, true)?;
    if list.len() <= 2 {
        return Ok((TStr::from_bytes(atom_name, Enc::Latin1), None));
    }
    let mut name = TStr::lit("----:");
    name.push_str(&TStr::from_bytes(list[0].1, Enc::Utf8));
    name.push_str(&TStr::lit(":"));
    name.push_str(&TStr::from_bytes(list[1].1, Enc::Utf8));
    let item = if list[2].0 == TYPE_UTF8 {
        Item::Strings(
            list[2..]
                .iter()
                .map(|(_, d)| TStr::from_bytes(d, Enc::Utf8))
                .collect(),
        )
    } else {
        Item::Bytes
    };
    Ok((name, Some(item)))
}

/// `ItemFactory::parseItem`: the item's name and value, `None` when the item is invalid.
fn parse_item(s: &Stream<'_>, atom_name: &[u8], data: &[u8]) -> Res<(TStr, Option<Item>)> {
    let name = TStr::from_bytes(atom_name, Enc::Latin1);
    let text = |expected: i32| -> Res<Option<Item>> {
        let list = parse_data2(s, data, expected, false)?;
        Ok((!list.is_empty())
            .then(|| Item::Strings(list.iter().map(|(_, d)| TStr::from_bytes(d, Enc::Utf8)).collect())))
    };
    let item = match handler_for(atom_name) {
        Handler::Unknown => None,
        Handler::FreeForm => return parse_free_form(s, atom_name, data),
        Handler::IntPair | Handler::IntPairNoTrailing => {
            first_data(s, data, -1)?.map(|d| Item::IntPair(short_at(d, 2), short_at(d, 4)))
        }
        Handler::Bool => first_data(s, data, -1)?.map(|d| Item::Bool(!d.is_empty() && d[0] != 0)),
        Handler::Int => first_data(s, data, -1)?.map(|d| Item::Int(short_at(d, 0))),
        Handler::TextOrInt => parse_data2(s, data, -1, false)?.first().map(|(kind, d)| {
            if *kind == TYPE_UTF8 {
                Item::Strings(vec![TStr::from_bytes(d, Enc::Utf8)])
            } else {
                Item::Int(short_at(d, 0))
            }
        }),
        Handler::UInt => first_data(s, data, -1)?.map(|d| Item::UInt(bytes::to_u32(d, 0, true))),
        Handler::LongLong => first_data(s, data, -1)?.map(|d| Item::LongLong(bytes::to_i64(d, 0, true))),
        Handler::Byte => first_data(s, data, -1)?.map(|d| Item::Byte(bytes::at(d, 0))),
        Handler::Gnre => {
            let genre = first_data(s, data, -1)?
                .map(|d| short_at(d, 0))
                .filter(|index| *index > 0)
                .map(|index| Item::Strings(vec![id3v1::genre(index - 1)]));
            return Ok((TStr::latin1(b"\xa9gen"), genre));
        }
        Handler::Covr => parse_covr(s, data)?,
        Handler::Stem => Some(Item::Stem),
        Handler::TextImplicit => text(-1)?,
        Handler::Text => text(TYPE_UTF8)?,
    };
    Ok((name, item))
}

/// Streams `covr` child `data` atom headers by seeking past each image payload so megabytes of
/// embedded cover art are never read into RAM during metadata scans.
fn parse_covr_stream(s: &mut Stream<'_>, body_offset: i64, body_len: i64) -> Res<Option<Item>> {
    let limit = u64::try_from(body_len.max(0)).unwrap_or(0);
    let mut count = 0;
    let mut pos: u64 = 0;
    while pos + 8 <= limit {
        s.step()?;
        s.seek_to(body_offset + pos as i64);
        let hdr = s.read_block(8)?;
        if hdr.len() < 8 {
            break;
        }
        let length = bytes::to_u32(&hdr, 0, true) as i32;
        if length < 12 {
            break;
        }
        if &hdr[4..8] != b"data" {
            break;
        }
        s.mark_picture(body_offset + pos as i64 + 8, length as u64 - 8)?;
        count += 1;
        pos = pos.saturating_add(length as u64);
    }
    Ok((count > 0).then_some(Item::Covers(count)))
}

/// `MP4::Tag(file, atoms)`: the items of `moov.udta.meta.ilst`, then `moov.udta.stem`; the first
/// item of a name wins.
fn read_items(s: &mut Stream<'_>, atoms: &Atoms) -> Res<BTreeMap<TStr, Item>> {
    let mut items = BTreeMap::new();
    let mut sources = Vec::new();
    if let Some(ilst) = atoms.find_root(&[b"moov", b"udta", b"meta", b"ilst"]) {
        sources.extend_from_slice(&atoms.nodes[ilst].children);
    }
    if let Some(stem) = atoms.find_root(&[b"moov", b"udta", b"stem"]) {
        sources.push(stem);
    }
    for index in sources {
        let atom = &atoms.nodes[index];
        if handler_for(&atom.name) == Handler::Covr {
            let name = TStr::from_bytes(&atom.name, Enc::Latin1);
            if let Some(item) = parse_covr_stream(s, atom.offset + 8, atom.length - 8)? {
                items.entry(name).or_insert(item);
            }
            continue;
        }
        s.seek_to(atom.offset + 8);
        let data = s.read_block(block_len(atom.length - 8))?;
        let (name, item) = parse_item(s, &atom.name, &data)?;
        if let Some(item) = item {
            items.entry(name).or_insert(item);
        }
    }
    Ok(items)
}

/// `MP4::Tag::properties`: each item with a property key, in item-name order, replacing what an
/// earlier item put under the same key; other items are unsupported and left out.
fn properties(s: &Stream<'_>, items: &BTreeMap<TStr, Item>) -> Res<PropertyMap> {
    let mut map = PropertyMap::new();
    for (name, item) in items {
        s.step()?;
        let name = name.latin1_bytes();
        let key = property_key_for_name(&name);
        if key.is_empty() {
            continue;
        }
        let handler = if name.starts_with(b"----") {
            Handler::FreeForm
        } else {
            handler_for(&name)
        };
        let values = match (handler, item) {
            (Handler::IntPair | Handler::IntPairNoTrailing, Item::IntPair(number, total)) => {
                let mut value = TStr::number(i64::from(*number));
                if *total != 0 {
                    value = value.plus_lit("/").plus(&TStr::number(i64::from(*total)));
                }
                vec![value]
            }
            (Handler::Int | Handler::Gnre, Item::Int(n)) => vec![TStr::number(i64::from(*n))],
            // `String::number(int)` takes the unsigned value as an int.
            (Handler::UInt, Item::UInt(n)) => vec![TStr::number(i64::from(*n as i32))],
            (Handler::LongLong, Item::LongLong(n)) => vec![TStr::number(*n)],
            (Handler::Byte, Item::Byte(n)) => vec![TStr::number(i64::from(*n))],
            (Handler::Bool, Item::Bool(b)) => vec![TStr::number(i64::from(*b))],
            (
                Handler::FreeForm | Handler::TextOrInt | Handler::TextImplicit | Handler::Text,
                Item::Strings(list),
            ) => list.clone(),
            (Handler::FreeForm | Handler::TextOrInt | Handler::TextImplicit | Handler::Text, _) => Vec::new(),
            _ => continue,
        };
        map.replace(&key, values);
    }
    Ok(map)
}

/// go-taglib's `read_mp4_items_from_tag`: `name\tvalue` rows in item-name order; a number pair
/// as `name:num` and `name:total`, a picture list or binary free-form value as one empty value.
/// Unsigned and 64-bit numbers go through `String::number(int)`, so they are cut to 32 bits.
fn raw_rows(s: &Stream<'_>, items: &BTreeMap<TStr, Item>) -> Res<Vec<TStr>> {
    let mut rows = Vec::new();
    let row = |key: &TStr, value: &TStr| key.plus_lit("\t").plus(value);
    let number = |n: i32| TStr::number(i64::from(n));
    for (key, item) in items {
        s.step()?;
        match item {
            Item::Bool(b) => rows.push(row(key, &TStr::lit(if *b { "1" } else { "0" }))),
            Item::Int(n) => rows.push(row(key, &number(*n))),
            Item::IntPair(first, second) => {
                rows.push(row(&key.plus_lit(":num"), &number(*first)));
                rows.push(row(&key.plus_lit(":total"), &number(*second)));
            }
            Item::Byte(n) => rows.push(row(key, &number(i32::from(*n)))),
            Item::UInt(n) => rows.push(row(key, &number(*n as i32))),
            Item::LongLong(n) => rows.push(row(key, &number(*n as i32))),
            Item::Strings(list) => rows.extend(list.iter().map(|value| row(key, value))),
            Item::Covers(_) | Item::Bytes => rows.push(row(key, &TStr::new())),
            Item::Stem => {}
        }
    }
    Ok(rows)
}

/// `MP4::Properties::Codec`, as far as reading tells codecs apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Codec {
    #[default]
    Unknown,
    Aac,
    Alac,
    Eac3,
    Flac,
    Other,
}

#[derive(Default)]
struct Props {
    length: i32,
    bitrate: i32,
    sample_rate: i32,
    channels: i32,
    bits_per_sample: i32,
    codec: Codec,
}

/// `MP4::Properties::read`: the first track whose handler is `soun` (any track without
/// `mdia.hdlr` ends the read), its length from `mdhd` (or `mvhd` when that says 0), and the
/// sample entry of `stsd`.
fn read_audio(s: &mut Stream<'_>, atoms: &Atoms) -> Res<Props> {
    let mut p = Props::default();
    let Some(moov) = atoms.find_root(&[b"moov"]) else {
        return Ok(p);
    };
    let read_atom = |s: &mut Stream<'_>, index: usize| -> Res<Vec<u8>> {
        let atom = &atoms.nodes[index];
        s.seek_to(atom.offset);
        s.read_block(block_len(atom.length))
    };

    let mut trak = None;
    for &track in &atoms.nodes[moov].children {
        if atoms.nodes[track].name != b"trak" {
            continue;
        }
        let Some(hdlr) = atoms.find(&atoms.nodes[track].children, &[b"mdia", b"hdlr"]) else {
            return Ok(p);
        };
        trak = Some(track);
        let data = read_atom(s, hdlr)?;
        if has_at(&data, b"soun", 16) {
            break;
        }
        trak = None;
    }
    let Some(trak) = trak else {
        return Ok(p);
    };
    let trak_children = &atoms.nodes[trak].children;

    let Some(mdhd) = atoms.find(trak_children, &[b"mdia", b"mdhd"]) else {
        return Ok(p);
    };
    let data = read_atom(s, mdhd)?;
    let (mut unit, mut length): (i64, i64);
    if bytes::at(&data, 8) == 1 {
        if data.len() < 36 + 8 {
            return Ok(p);
        }
        unit = i64::from(bytes::to_u32(&data, 28, true));
        length = bytes::to_i64(&data, 32, true);
    } else {
        if data.len() < 24 + 8 {
            return Ok(p);
        }
        unit = i64::from(bytes::to_u32(&data, 20, true));
        length = i64::from(bytes::to_u32(&data, 24, true));
    }
    if length == 0
        && let Some(mvhd) = atoms.find(&atoms.nodes[moov].children, &[b"mvhd"])
    {
        let data = read_atom(s, mvhd)?;
        if data.len() >= 24 + 4 {
            unit = i64::from(bytes::to_u32(&data, 20, true));
            length = i64::from(bytes::to_u32(&data, 24, true));
        }
    }
    if unit > 0 && length > 0 {
        let length_ms = length as f64 * 1000.0 / unit as f64;
        if length_ms > 0.0 && length_ms < f64::from(i32::MAX) {
            p.length = (length_ms + 0.5) as i32;
        }
    }

    let Some(stsd) = atoms.find(trak_children, &[b"mdia", b"minf", b"stbl", b"stsd"]) else {
        return Ok(p);
    };
    let data = read_atom(s, stsd)?;
    let mdat_bitrate = |s: &Stream<'_>, length: i32| -> Res<i32> {
        let total = atoms.mdat_length(s, &atoms.roots)?;
        Ok((total.wrapping_mul(8) / i64::from(length)) as i32)
    };

    if has_at(&data, b"mp4a", 20) {
        p.codec = Codec::Aac;
        p.channels = short_at(&data, 40);
        p.bits_per_sample = short_at(&data, 42);
        p.sample_rate = bytes::to_u32(&data, 46, true) as i32;
        if has_at(&data, b"esds", 56) && bytes::at(&data, 64) == 0x03 {
            let mut pos: usize = 65;
            if has_at(&data, b"\x80\x80\x80", pos) {
                pos += 3;
            }
            pos += 4;
            if bytes::at(&data, pos) == 0x04 {
                pos += 1;
                if has_at(&data, b"\x80\x80\x80", pos) {
                    pos += 3;
                }
                pos += 10;
                let value = bytes::to_u32(&data, pos, true);
                if value != 0 || p.length <= 0 {
                    p.bitrate = (f64::from(value) / 1000.0 + 0.5) as i32;
                } else {
                    p.bitrate = mdat_bitrate(s, p.length)?;
                }
            }
        }
    } else if has_at(&data, b"alac", 20) {
        if atoms.nodes[stsd].length == 88 && has_at(&data, b"alac", 56) {
            p.codec = Codec::Alac;
            // `ByteVector::at` gives a signed char.
            p.bits_per_sample = i32::from(bytes::at(&data, 69) as i8);
            p.channels = i32::from(bytes::at(&data, 73) as i8);
            p.bitrate = (f64::from(bytes::to_u32(&data, 80, true)) / 1000.0 + 0.5) as i32;
            p.sample_rate = bytes::to_u32(&data, 84, true) as i32;
            if p.bitrate == 0 && p.length > 0 {
                p.bitrate = mdat_bitrate(s, p.length)?;
            }
        }
    } else if data.len() >= 50 {
        p.codec = match bytes::mid(&data, 20, 4) {
            b"ec-3" => Codec::Eac3,
            b"fLaC" => Codec::Flac,
            b"ac-3" | b"Opus" | b"dtsc" | b"dtse" | b"dtsh" | b"dtsl" => Codec::Other,
            _ => Codec::Unknown,
        };
        p.channels = short_at(&data, 40);
        p.bits_per_sample = short_at(&data, 42);
        p.sample_rate = bytes::to_u32(&data, 46, true) as i32;
        if p.codec == Codec::Flac {
            // The FLAC STREAMINFO block in `dfLa` has the full sample rate and bit depth.
            let found = bytes::find(&data, b"dfLa", 0, 1);
            if let Ok(offset) = usize::try_from(found)
                && data.len() >= offset + 26
                && bytes::at(&data, offset + 8) & 0x7f == 0
            {
                let info = bytes::to_u32(&data, offset + 22, true);
                let rate = info >> 12;
                if rate != 0 {
                    p.sample_rate = rate as i32;
                }
                p.channels = ((info >> 9) & 0x7) as i32 + 1;
                p.bits_per_sample = ((info >> 4) & 0x1f) as i32 + 1;
            }
        } else if p.codec == Codec::Eac3 {
            // `dec3` starts with the nominal data rate in kbit/s as a 13-bit value.
            let found = bytes::find(&data, b"dec3", 0, 1);
            if let Ok(offset) = usize::try_from(found)
                && data.len() >= offset + 6
            {
                p.bitrate = i32::from(bytes::to_u16(&data, offset + 4, true) >> 3);
            }
        }
        if p.bitrate == 0 && p.length > 0 {
            p.bitrate = mdat_bitrate(s, p.length)?;
        }
    }
    Ok(p)
}

/// `MP4::File::isSupported`: `ftyp` at byte 4.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = read_header(s, 8, false)?;
    Ok(has_at(&id, b"ftyp", 4))
}

/// `MP4::File(stream)` with audio properties, as go-taglib collects it; `None` when the file is
/// invalid (a bad root atom before a valid `moov`, a bad `moof`, or no `moov`).
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let mut atoms = Atoms::read(s)?;
    if !atoms.check_root_level_atoms(s)? {
        return Ok(None);
    }
    if atoms.find_root(&[b"moov"]).is_none() {
        return Ok(None);
    }
    let items = read_items(s, &atoms)?;
    let props = read_audio(s, &atoms)?;
    let tags = properties(s, &items)?.rows();
    let has_mp4_tag = atoms.find_root(&[b"moov", b"udta", b"meta", b"ilst"]).is_some();
    let raw = if has_mp4_tag {
        raw_rows(s, &items)?
    } else {
        Vec::new()
    };
    let pictures = match items.get(&TStr::lit("covr")) {
        Some(Item::Covers(count)) => *count,
        _ => 0,
    };
    let codec = match props.codec {
        Codec::Aac => TStr::lit("AAC"),
        Codec::Alac => TStr::lit("ALAC"),
        _ => TStr::new(),
    };
    Ok(Some(Opened {
        format: TaglibFormat::Mp4,
        tags,
        raw: Some(raw),
        audio: Some(Audio {
            length_ms: props.length,
            channels: props.channels,
            sample_rate: props.sample_rate,
            bitrate: props.bitrate,
            bits_per_sample: props.bits_per_sample,
            codec,
            pictures,
        }),
    }))
}
