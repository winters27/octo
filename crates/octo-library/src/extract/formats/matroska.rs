//! TagLib's Matroska reader (`Matroska::File` and the EBML elements it reads) in the fast read
//! style, with go-taglib's additions to the Matroska property map: album-level simple tags
//! TagLib's table does not name, string tags bound to a track, edition, chapter or attachment,
//! and the segment title.
//!
//! The reads follow TagLib's: an element header is an ID of 1 to 4 bytes and a size of 1 to 8
//! bytes; a size with every value bit set fills its parent; a master element reads its children
//! up to its end and fails when it does not end exactly there; a child that fails to read is
//! dropped. Chapters and Cues are read only for whether they read; nothing of theirs reaches
//! go-taglib's output.

use std::collections::BTreeMap;

use super::bytes;
use super::property_map::PropertyMap;
use super::stream::{From, Res, Stream};
use super::tagutils;
use super::tstring::{Enc, TStr};
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

/// The EBML and Matroska element IDs TagLib's factory knows.
mod id {
    pub(super) const EBML_HEADER: u32 = 0x1A45_DFA3;
    pub(super) const DOC_TYPE: u32 = 0x4282;
    pub(super) const DOC_TYPE_VERSION: u32 = 0x4287;
    pub(super) const VOID: u32 = 0xEC;
    pub(super) const SEGMENT: u32 = 0x1853_8067;
    pub(super) const TAGS: u32 = 0x1254_C367;
    pub(super) const TAG: u32 = 0x7373;
    pub(super) const TAG_TARGETS: u32 = 0x63C0;
    pub(super) const TAG_TARGET_TYPE_VALUE: u32 = 0x68CA;
    pub(super) const TAG_TRACK_UID: u32 = 0x63C5;
    pub(super) const TAG_EDITION_UID: u32 = 0x63C9;
    pub(super) const TAG_CHAPTER_UID: u32 = 0x63C4;
    pub(super) const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    pub(super) const SIMPLE_TAG: u32 = 0x67C8;
    pub(super) const TAG_NAME: u32 = 0x45A3;
    pub(super) const TAG_LANGUAGE: u32 = 0x447A;
    pub(super) const TAG_BINARY: u32 = 0x4485;
    pub(super) const TAG_STRING: u32 = 0x4487;
    pub(super) const TAG_LANGUAGE_DEFAULT: u32 = 0x4484;
    pub(super) const ATTACHMENTS: u32 = 0x1941_A469;
    pub(super) const ATTACHED_FILE: u32 = 0x61A7;
    pub(super) const ATTACHED_FILE_DESCRIPTION: u32 = 0x467E;
    pub(super) const ATTACHED_FILE_NAME: u32 = 0x466E;
    pub(super) const ATTACHED_FILE_MEDIA_TYPE: u32 = 0x4660;
    pub(super) const ATTACHED_FILE_DATA: u32 = 0x465C;
    pub(super) const ATTACHED_FILE_UID: u32 = 0x46AE;
    pub(super) const SEEK_HEAD: u32 = 0x114D_9B74;
    pub(super) const SEEK: u32 = 0x4DBB;
    pub(super) const SEEK_ID: u32 = 0x53AB;
    pub(super) const SEEK_POSITION: u32 = 0x53AC;
    pub(super) const CLUSTER: u32 = 0x1F43_B675;
    pub(super) const CODEC_STATE: u32 = 0xA4;
    pub(super) const CUES: u32 = 0x1C53_BB6B;
    pub(super) const CUE_POINT: u32 = 0xBB;
    pub(super) const CUE_TIME: u32 = 0xB3;
    pub(super) const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub(super) const CUE_TRACK: u32 = 0xF7;
    pub(super) const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub(super) const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub(super) const CUE_DURATION: u32 = 0xB2;
    pub(super) const CUE_BLOCK_NUMBER: u32 = 0x5378;
    pub(super) const CUE_CODEC_STATE: u32 = 0xEA;
    pub(super) const CUE_REFERENCE: u32 = 0xDB;
    pub(super) const CUE_REF_TIME: u32 = 0x96;
    pub(super) const INFO: u32 = 0x1549_A966;
    pub(super) const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub(super) const DURATION: u32 = 0x4489;
    pub(super) const TITLE: u32 = 0x7BA9;
    pub(super) const TRACKS: u32 = 0x1654_AE6B;
    pub(super) const TRACK_ENTRY: u32 = 0xAE;
    pub(super) const CODEC_ID: u32 = 0x86;
    pub(super) const AUDIO: u32 = 0xE1;
    pub(super) const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub(super) const BIT_DEPTH: u32 = 0x6264;
    pub(super) const CHANNELS: u32 = 0x9F;
    pub(super) const CHAPTERS: u32 = 0x1043_A770;
    pub(super) const EDITION_ENTRY: u32 = 0x45B9;
    pub(super) const EDITION_UID: u32 = 0x45BC;
    pub(super) const EDITION_FLAG_DEFAULT: u32 = 0x45DB;
    pub(super) const EDITION_FLAG_ORDERED: u32 = 0x45DD;
    pub(super) const CHAPTER_ATOM: u32 = 0xB6;
    pub(super) const CHAPTER_UID: u32 = 0x73C4;
    pub(super) const CHAPTER_TIME_START: u32 = 0x91;
    pub(super) const CHAPTER_TIME_END: u32 = 0x92;
    pub(super) const CHAPTER_FLAG_HIDDEN: u32 = 0x98;
    pub(super) const CHAPTER_DISPLAY: u32 = 0x80;
    pub(super) const CHAP_STRING: u32 = 0x85;
    pub(super) const CHAP_LANGUAGE: u32 = 0x437C;
}

/// `FAST_SCAN_LIMIT`: how far into the file and into the segment the fast read style looks
/// for elements.
const FAST_SCAN_LIMIT: i64 = 512 * 1024;
/// `MAX_EBML_DEPTH`.
const MAX_DEPTH: i32 = 64;
/// `MAX_EBML_ELEMENT_COUNT` and `MAX_EBML_ELEMENT_COUNT_PER_LEVEL`.
const MAX_ELEMENTS: u32 = 50_000;
/// `MAX_CHAINED_SEEKHEADS`.
const MAX_CHAINED_SEEK_HEADS: u32 = 8;

/// `SimpleTag::TargetTypeValue` values the reader compares with.
const TARGET_NONE: u32 = 0;
const TARGET_TRACK: u32 = 30;
const TARGET_ALBUM: u32 = 50;

/// The element class TagLib's factory makes for an ID.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Master,
    Text(Enc),
    Uint,
    Binary,
    /// `DeferredBinaryElement`: the data stays in the file.
    Deferred,
    Float,
    /// `Element` and `VoidElement`: the data is skipped.
    Skip,
}

fn kind(element: u32) -> Kind {
    use id::*;
    match element {
        EBML_HEADER | SEGMENT | INFO | TRACKS | TAGS | ATTACHMENTS | TAG | TAG_TARGETS | SIMPLE_TAG
        | ATTACHED_FILE | SEEK | TRACK_ENTRY | AUDIO | CUE_POINT | CUE_TRACK_POSITIONS | CUE_REFERENCE
        | CLUSTER | CUES | SEEK_HEAD | CHAPTERS | EDITION_ENTRY | CHAPTER_ATOM | CHAPTER_DISPLAY => {
            Kind::Master
        }
        DOC_TYPE | TAG_LANGUAGE | ATTACHED_FILE_MEDIA_TYPE | CODEC_ID | CHAP_LANGUAGE => {
            Kind::Text(Enc::Latin1)
        }
        TAG_NAME | TAG_STRING | ATTACHED_FILE_NAME | ATTACHED_FILE_DESCRIPTION | TITLE | CHAP_STRING => {
            Kind::Text(Enc::Utf8)
        }
        DOC_TYPE_VERSION
        | TAG_TARGET_TYPE_VALUE
        | TAG_TRACK_UID
        | TAG_EDITION_UID
        | TAG_CHAPTER_UID
        | TAG_ATTACHMENT_UID
        | ATTACHED_FILE_UID
        | SEEK_POSITION
        | TIMESTAMP_SCALE
        | BIT_DEPTH
        | CHANNELS
        | CUE_TIME
        | CUE_TRACK
        | CUE_CLUSTER_POSITION
        | CUE_RELATIVE_POSITION
        | CUE_DURATION
        | CUE_BLOCK_NUMBER
        | CUE_CODEC_STATE
        | CUE_REF_TIME
        | TAG_LANGUAGE_DEFAULT
        | EDITION_UID
        | EDITION_FLAG_DEFAULT
        | EDITION_FLAG_ORDERED
        | CHAPTER_UID
        | CHAPTER_TIME_START
        | CHAPTER_TIME_END
        | CHAPTER_FLAG_HIDDEN => Kind::Uint,
        ATTACHED_FILE_DATA => Kind::Deferred,
        SEEK_ID | TAG_BINARY | CODEC_STATE => Kind::Binary,
        DURATION | SAMPLING_FREQUENCY => Kind::Float,
        _ => Kind::Skip,
    }
}

/// An element header as `Element::factory` reads it.
#[derive(Clone, Copy)]
struct Header {
    id: u32,
    /// Where the header starts.
    offset: i64,
    size_length: i64,
    /// Negative when a size that fills its parent starts past the parent's end.
    data_size: i64,
}

/// What a read element holds; the parts the reader never looks at are not kept.
enum Value {
    Skipped,
    Master(Vec<Element>),
    Uint(u64),
    Text(TStr),
    /// The data of a `SeekID`; empty for other binary elements.
    Binary(Vec<u8>),
    /// `std::monostate` for an empty float.
    Float(Option<f64>),
    Deferred,
}

/// An element a master element kept: its children were read without failing.
struct Element {
    id: u32,
    value: Value,
}

impl Element {
    fn children(&self) -> &[Element] {
        match &self.value {
            Value::Master(children) => children,
            _ => &[],
        }
    }

    fn uint(&self) -> u64 {
        match self.value {
            Value::Uint(value) => value,
            _ => 0,
        }
    }

    fn text(&self) -> Option<&TStr> {
        match &self.value {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    /// `FloatElement::getValueAsDouble()`: 0 for an empty float.
    fn float(&self) -> f64 {
        match self.value {
            Value::Float(Some(value)) => value,
            _ => 0.0,
        }
    }
}

/// `VINTSizeLength<max>`: the length the first byte's leading zeros give, 0 when it is too
/// long or the byte is 0.
fn vint_size_length(first: u8, max: usize) -> usize {
    if first == 0 {
        return 0;
    }
    let count = first.leading_zeros() as usize + 1;
    if count > max { 0 } else { count }
}

/// `Element::readId`: 0 when the ID is cut short or longer than 4 bytes.
fn read_id(s: &mut Stream<'_>) -> Res<u32> {
    let mut buffer = s.read_block(1)?;
    if buffer.len() != 1 {
        return Ok(0);
    }
    let count = vint_size_length(buffer[0], 4);
    if count == 0 {
        return Ok(0);
    }
    if count > 1 {
        buffer.extend(s.read_block(count - 1)?);
    }
    if buffer.len() != count {
        return Ok(0);
    }
    Ok(bytes::to_u32(&buffer, 0, true))
}

/// `readVINT`: the size length and the value without its marker bit; a size cut short by the
/// end of the file keeps the bytes there are.
fn read_vint(s: &mut Stream<'_>) -> Res<(usize, u64)> {
    let mut buffer = s.read_block(1)?;
    if buffer.len() != 1 {
        return Ok((0, 0));
    }
    let count = vint_size_length(buffer[0], 8);
    if count == 0 {
        return Ok((0, 0));
    }
    if count > 1 {
        buffer.extend(s.read_block(count - 1)?);
    }
    let mask = u64::MAX >> (64 - 7 * count);
    Ok((count, bytes::to_u64(&buffer, 0, true) & mask))
}

/// `isUnknownSize`: every value bit set.
fn is_unknown_size(size_length: usize, size: u64) -> bool {
    let mask = (1u64 << (7 * size_length)) - 1;
    size & mask == mask
}

/// `Element::factory`: the header at the position, `None` when it cannot be read or its data
/// would end past `max_offset`.
fn factory(s: &mut Stream<'_>, max_offset: i64) -> Res<Option<Header>> {
    let offset = s.tell();
    let element = read_id(s)?;
    if element == 0 {
        return Ok(None);
    }
    let (size_length, size) = read_vint(s)?;
    if size_length == 0 {
        return Ok(None);
    }
    let room = max_offset.wrapping_sub(s.tell());
    let data_size = if is_unknown_size(size_length, size) {
        room
    } else {
        // The size has at most 56 value bits.
        let size = size as i64;
        if size > room {
            return Ok(None);
        }
        size
    };
    Ok(Some(Header {
        id: element,
        offset,
        size_length: size_length as i64,
        data_size,
    }))
}

/// `skipData`.
fn skip_data(s: &mut Stream<'_>, header: &Header) {
    s.seek(header.data_size, From::Current);
}

/// `findNextElement`: a header when the position is before `max_scan`.
fn find_next(s: &mut Stream<'_>, max_offset: i64, max_scan: i64) -> Res<Option<Header>> {
    if s.tell() < max_scan {
        factory(s, max_offset)
    } else {
        Ok(None)
    }
}

/// `findElement`: the first element with the ID, skipping others, while the position is before
/// `max_scan`.
fn find_element(s: &mut Stream<'_>, wanted: u32, max_offset: i64, max_scan: i64) -> Res<Option<Header>> {
    while s.tell() < max_scan {
        match factory(s, max_offset)? {
            None => return Ok(None),
            Some(header) if header.id == wanted => return Ok(Some(header)),
            Some(header) => skip_data(s, &header),
        }
    }
    Ok(None)
}

/// The element's data as `readBlock(dataSize)` gives it (the size passes through wasm32's
/// 32-bit `size_t`); `None` when fewer bytes than the size came back.
fn read_data(s: &mut Stream<'_>, header: &Header) -> Res<Option<Vec<u8>>> {
    let data = s.read_block(header.data_size as u32 as usize)?;
    if data.len() as i64 != header.data_size {
        return Ok(None);
    }
    Ok(Some(data))
}

/// `read` of an element that is not a master element; `None` when it fails.
fn read_leaf(s: &mut Stream<'_>, header: &Header) -> Res<Option<Value>> {
    Ok(match kind(header.id) {
        Kind::Master | Kind::Skip => {
            skip_data(s, header);
            Some(Value::Skipped)
        }
        Kind::Deferred => {
            skip_data(s, header);
            Some(Value::Deferred)
        }
        Kind::Binary => read_data(s, header)?.map(|data| {
            Value::Binary(if header.id == id::SEEK_ID {
                data
            } else {
                Vec::new()
            })
        }),
        Kind::Text(enc) => read_data(s, header)?.map(|data| {
            let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
            Value::Text(TStr::from_bytes(&data[..end], enc))
        }),
        Kind::Uint => read_data(s, header)?.map(|data| Value::Uint(bytes::to_u64(&data, 0, true))),
        Kind::Float => read_data(s, header)?.and_then(|data| match data.len() {
            0 => Some(Value::Float(None)),
            4 => Some(Value::Float(Some(f64::from(bytes::to_f32(&data, 0, true))))),
            8 => Some(Value::Float(Some(bytes::to_f64(&data, 0, true)))),
            _ => None,
        }),
    })
}

/// `MasterElement::read(file, depth, elementCount)`: the children up to the element's end;
/// `None` when the depth or the element count runs out, or the children do not end exactly at
/// the element's end (the position then moves there).
fn read_master(s: &mut Stream<'_>, data_size: i64, depth: i32, count: &mut u32) -> Res<Option<Vec<Element>>> {
    if depth > MAX_DEPTH {
        return Ok(None);
    }
    let max_offset = s.tell() + data_size;
    let mut elements = Vec::new();
    while let Some(header) = find_next(s, max_offset, max_offset)? {
        if *count >= MAX_ELEMENTS || elements.len() >= MAX_ELEMENTS as usize {
            return Ok(None);
        }
        *count += 1;
        let value = if kind(header.id) == Kind::Master {
            read_master(s, header.data_size, depth + 1, count)?.map(Value::Master)
        } else {
            read_leaf(s, &header)?
        };
        if let Some(value) = value {
            elements.push(Element { id: header.id, value });
        }
    }
    if s.tell() == max_offset {
        return Ok(Some(elements));
    }
    s.seek_to(max_offset);
    Ok(None)
}

/// `MasterElement::read(file)`: a top-level read with its own element count.
fn read_top(s: &mut Stream<'_>, header: &Header) -> Res<Option<Vec<Element>>> {
    read_master(s, header.data_size, 0, &mut 0)
}

/// `readElementAt`: the master element with the ID at `offset`, read whole.
fn read_at(s: &mut Stream<'_>, wanted: u32, offset: i64, max_offset: i64) -> Res<Option<Vec<Element>>> {
    if offset < 0 || offset >= max_offset {
        return Ok(None);
    }
    s.seek_to(offset);
    let Some(header) = factory(s, max_offset)? else {
        return Ok(None);
    };
    if header.id != wanted {
        return Ok(None);
    }
    read_top(s, &header)
}

/// The segment's elements the reader looks at.
#[derive(Default)]
struct Segment {
    info: Option<Vec<Element>>,
    tracks: Option<Vec<Element>>,
    tags: Option<Vec<Element>>,
    attachments: Option<Vec<Element>>,
}

/// Stores a master element read whole, or answers that the segment failed.
macro_rules! keep_or_fail {
    ($slot:expr, $read:expr) => {
        match $read {
            Some(children) => $slot = Some(children),
            None => return Ok(None),
        }
    };
}

/// `MkSeekHead::parse`: the seek entries with a 4-byte ID and a position.
fn seek_entries(s: &Stream<'_>, seek_head: &[Element]) -> Res<Vec<(u32, i64)>> {
    let mut entries = Vec::new();
    for seek in seek_head.iter().filter(|e| e.id == id::SEEK) {
        s.step()?;
        let mut entry_id: u32 = 0;
        let mut offset: i64 = -1;
        for child in seek.children() {
            if child.id == id::SEEK_ID && entry_id == 0 {
                if let Value::Binary(data) = &child.value
                    && data.len() == 4
                {
                    entry_id = bytes::to_u32(data, 0, true);
                }
            } else if child.id == id::SEEK_POSITION && offset < 0 {
                offset = child.uint() as i64;
            }
        }
        if entry_id != 0 && offset >= 0 {
            entries.push((entry_id, offset));
        }
    }
    Ok(entries)
}

/// The void elements after an element a seek entry pointed at, skipped.
fn skip_void_padding(s: &mut Stream<'_>, max_offset: i64) -> Res<()> {
    while let Some(next) = find_next(s, max_offset, max_offset)? {
        if next.id != id::VOID {
            break;
        }
        skip_data(s, &next);
    }
    Ok(())
}

/// The seek-head half of `MkSegment::readLimited`: every entry followed, chained seek heads
/// included; any element it points at that does not read fails the segment.
fn follow_seek_head(
    s: &mut Stream<'_>,
    segment: &Header,
    seek_head: &[Element],
    max_offset: i64,
    skip_cues: bool,
    mut parts: Segment,
) -> Res<Option<Segment>> {
    let segment_data_offset = segment.offset + 4 + segment.size_length;
    let mut entries = seek_entries(s, seek_head)?;
    let mut chained: u32 = 0;
    let mut index = 0;
    while index < entries.len() {
        s.step()?;
        let (entry_id, relative) = entries[index];
        index += 1;
        let absolute = segment_data_offset.wrapping_add(relative);
        match entry_id {
            id::SEEK_HEAD => {
                let follow = chained < MAX_CHAINED_SEEK_HEADS;
                chained += 1;
                if follow && let Some(children) = read_at(s, id::SEEK_HEAD, absolute, max_offset)? {
                    entries.extend(seek_entries(s, &children)?);
                }
            }
            id::CUES => {
                if !skip_cues && read_at(s, id::CUES, absolute, max_offset)?.is_none() {
                    return Ok(None);
                }
            }
            id::INFO => keep_or_fail!(parts.info, read_at(s, id::INFO, absolute, max_offset)?),
            id::TRACKS => keep_or_fail!(parts.tracks, read_at(s, id::TRACKS, absolute, max_offset)?),
            id::TAGS => {
                keep_or_fail!(parts.tags, read_at(s, id::TAGS, absolute, max_offset)?);
                skip_void_padding(s, max_offset)?;
            }
            id::ATTACHMENTS => {
                keep_or_fail!(
                    parts.attachments,
                    read_at(s, id::ATTACHMENTS, absolute, max_offset)?
                );
                skip_void_padding(s, max_offset)?;
            }
            id::CHAPTERS => {
                if read_at(s, id::CHAPTERS, absolute, max_offset)?.is_none() {
                    return Ok(None);
                }
                skip_void_padding(s, max_offset)?;
            }
            _ => {}
        }
    }
    Ok(Some(parts))
}

/// `MkSegment::readLimited`: the segment's top elements that start before the scan limit, or
/// the elements its first seek head points at; `None` when one of them fails to read.
fn read_segment(s: &mut Stream<'_>, segment: &Header, scan_limit: i64) -> Res<Option<Segment>> {
    let file_pos = s.tell();
    let max_offset = file_pos + segment.data_size;
    let max_scan = file_pos + scan_limit.min(segment.data_size);
    // Navidrome's stream is read-only, so a limited scan leaves the Cues alone.
    let skip_cues = scan_limit < segment.data_size;
    let mut parts = Segment::default();
    while let Some(header) = find_next(s, max_offset, max_scan)? {
        match header.id {
            id::SEEK_HEAD => {
                let Some(seek_head) = read_top(s, &header)? else {
                    return Ok(None);
                };
                // The element after the seek head is read for its padding.
                find_next(s, max_offset, max_scan)?;
                return follow_seek_head(s, segment, &seek_head, max_offset, skip_cues, parts);
            }
            id::CUES if !skip_cues => {
                if read_top(s, &header)?.is_none() {
                    return Ok(None);
                }
            }
            id::INFO => keep_or_fail!(parts.info, read_top(s, &header)?),
            id::TRACKS => keep_or_fail!(parts.tracks, read_top(s, &header)?),
            id::TAGS => keep_or_fail!(parts.tags, read_top(s, &header)?),
            id::ATTACHMENTS => keep_or_fail!(parts.attachments, read_top(s, &header)?),
            id::CHAPTERS => {
                if read_top(s, &header)?.is_none() {
                    return Ok(None);
                }
            }
            _ => skip_data(s, &header),
        }
    }
    Ok(Some(parts))
}

/// One `Matroska::SimpleTag` as the reader needs it.
struct SimpleTag {
    name: TStr,
    /// `None` for a binary tag.
    value: Option<TStr>,
    /// `static_cast<TargetTypeValue>` of the 64-bit value: its low 32 bits.
    target: u32,
    track_uid: u64,
    edition_uid: u64,
    chapter_uid: u64,
    attachment_uid: u64,
}

impl SimpleTag {
    fn unbound(&self) -> bool {
        self.track_uid == 0 && self.edition_uid == 0 && self.chapter_uid == 0 && self.attachment_uid == 0
    }

    /// Left out of `Tag::properties()`, so listed by `complexPropertyKeys()`.
    fn is_complex(&self) -> bool {
        self.value.is_none() || !self.unbound() || translate_tag(&self.name, self.target).is_empty()
    }
}

/// `MkTags::parse`: the simple tags of every Tag, with the Tag's first Targets.
fn parse_tags(s: &Stream<'_>, tags: &[Element]) -> Res<Vec<SimpleTag>> {
    let mut list = Vec::new();
    for tag in tags.iter().filter(|e| e.id == id::TAG) {
        s.step()?;
        let mut targets: Option<&[Element]> = None;
        let mut simple_tags: Vec<&[Element]> = Vec::new();
        for child in tag.children() {
            if targets.is_none() && child.id == id::TAG_TARGETS {
                targets = Some(child.children());
            } else if child.id == id::SIMPLE_TAG {
                simple_tags.push(child.children());
            }
        }
        let mut target = TARGET_NONE;
        let (mut track_uid, mut edition_uid, mut chapter_uid, mut attachment_uid) = (0, 0, 0, 0);
        for child in targets.unwrap_or_default() {
            match child.id {
                id::TAG_TARGET_TYPE_VALUE if target == TARGET_NONE => target = child.uint() as u32,
                id::TAG_TRACK_UID => track_uid = child.uint(),
                id::TAG_EDITION_UID => edition_uid = child.uint(),
                id::TAG_CHAPTER_UID => chapter_uid = child.uint(),
                id::TAG_ATTACHMENT_UID => attachment_uid = child.uint(),
                _ => {}
            }
        }
        for simple_tag in simple_tags {
            s.step()?;
            let mut name = TStr::new();
            let mut string: Option<&TStr> = None;
            let mut binary = false;
            for child in simple_tag {
                match child.id {
                    id::TAG_NAME if name.is_empty() => name = child.text().cloned().unwrap_or_default(),
                    id::TAG_STRING if string.is_none() => string = child.text(),
                    id::TAG_BINARY => binary = true,
                    _ => {}
                }
            }
            if name.is_empty() || string.is_some() == binary {
                continue;
            }
            list.push(SimpleTag {
                name,
                value: string.cloned(),
                target,
                track_uid,
                edition_uid,
                chapter_uid,
                attachment_uid,
            });
        }
    }
    Ok(list)
}

/// `complexProperties("PICTURE").size()`: the attached files with a name and data whose media
/// type starts with `image/`, or whose name or media type is `PICTURE`.
fn count_pictures(s: &Stream<'_>, attachments: &[Element]) -> Res<usize> {
    let image = TStr::lit("image/");
    let mut count = 0;
    for file in attachments.iter().filter(|e| e.id == id::ATTACHED_FILE) {
        s.step()?;
        let mut file_name: Option<&TStr> = None;
        let mut media_type: Option<&TStr> = None;
        let mut has_data = false;
        for child in file.children() {
            match child.id {
                id::ATTACHED_FILE_NAME => file_name = child.text(),
                id::ATTACHED_FILE_DATA => has_data = true,
                id::ATTACHED_FILE_MEDIA_TYPE => media_type = child.text(),
                _ => {}
            }
        }
        let Some(file_name) = file_name else {
            continue;
        };
        if !has_data {
            continue;
        }
        let empty = TStr::new();
        let media_type = media_type.unwrap_or(&empty);
        if media_type.starts_with(&image) || file_name.eq_lit("PICTURE") || media_type.eq_lit("PICTURE") {
            count += 1;
        }
    }
    Ok(count)
}

/// `Matroska::Properties` as the fast read fills it.
#[derive(Default)]
struct Properties {
    length_ms: i32,
    sample_rate: i32,
    channels: i32,
    bits_per_sample: i32,
    codec: TStr,
    title: TStr,
}

/// `MkInfo::parse`: the length from the last duration and timestamp scale, and the first title.
fn parse_info(info: &[Element], properties: &mut Properties) {
    let mut timestamp_scale: u64 = 1_000_000;
    let mut duration = 0.0;
    for element in info {
        match element.id {
            id::TIMESTAMP_SCALE => timestamp_scale = element.uint(),
            id::DURATION => duration = element.float(),
            _ => {}
        }
    }
    let length = duration * timestamp_scale as f64 / 1_000_000.0;
    if length >= 0.0 && length + 0.5 <= f64::from(i32::MAX) {
        properties.length_ms = length as i32;
    }
    properties.title = info_title(info);
}

/// `MkInfo::parseTitle`.
fn info_title(info: &[Element]) -> TStr {
    info.iter()
        .find(|e| e.id == id::TITLE)
        .and_then(Element::text)
        .cloned()
        .unwrap_or_default()
}

/// `MkTracks::parse`: the first track entry with a bit depth or channel count in range.
fn parse_tracks(s: &Stream<'_>, tracks: &[Element], properties: &mut Properties) -> Res<()> {
    let max = i32::MAX as u64;
    for entry in tracks.iter().filter(|e| e.id == id::TRACK_ENTRY) {
        s.step()?;
        let mut codec = TStr::new();
        let mut sampling_frequency = 0.0;
        let mut bit_depth: u64 = 0;
        let mut channels: u64 = 0;
        for child in entry.children() {
            match child.id {
                id::CODEC_ID => codec = child.text().cloned().unwrap_or_default(),
                id::AUDIO => {
                    for audio in child.children() {
                        match audio.id {
                            id::SAMPLING_FREQUENCY => sampling_frequency = audio.float(),
                            id::BIT_DEPTH => bit_depth = audio.uint(),
                            id::CHANNELS => channels = audio.uint(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if (bit_depth != 0 || channels != 0)
            && sampling_frequency >= 0.0
            && sampling_frequency + 0.5 <= f64::from(i32::MAX)
            && bit_depth <= max
            && channels <= max
        {
            properties.sample_rate = sampling_frequency as i32;
            properties.bits_per_sample = bit_depth as i32;
            properties.channels = channels as i32;
            properties.codec = codec;
            return Ok(());
        }
    }
    Ok(())
}

/// `simpleTagsTranslation`: property key, tag name, target type value, strict.
const TRANSLATION: [(&str, &str, u32, bool); 32] = [
    ("TITLE", "TITLE", TARGET_TRACK, false),
    ("ALBUM", "TITLE", TARGET_ALBUM, true),
    ("ARTIST", "ARTIST", TARGET_TRACK, false),
    ("ALBUMARTIST", "ARTIST", TARGET_ALBUM, true),
    ("TRACKNUMBER", "PART_NUMBER", TARGET_TRACK, false),
    ("DISCNUMBER", "PART_NUMBER", TARGET_ALBUM, true),
    ("TRACKTOTAL", "TOTAL_PARTS", TARGET_TRACK, false),
    ("DISCTOTAL", "TOTAL_PARTS", TARGET_ALBUM, true),
    ("DATE", "DATE_RECORDED", TARGET_TRACK, false),
    ("TITLESORT", "TITLESORT", TARGET_TRACK, false),
    ("ALBUMSORT", "TITLESORT", TARGET_ALBUM, true),
    ("ARTISTSORT", "ARTISTSORT", TARGET_TRACK, false),
    ("ALBUMARTISTSORT", "ARTISTSORT", TARGET_ALBUM, true),
    ("MEDIA", "ORIGINAL_MEDIA_TYPE", TARGET_TRACK, false),
    ("LABEL", "LABEL_CODE", TARGET_TRACK, false),
    ("CATALOGNUMBER", "CATALOG_NUMBER", TARGET_TRACK, false),
    ("DJMIXER", "MIXED_BY", TARGET_TRACK, false),
    ("REMIXER", "REMIXED_BY", TARGET_TRACK, false),
    ("INITIALKEY", "INITIAL_KEY", TARGET_TRACK, false),
    ("RELEASEDATE", "DATE_RELEASED", TARGET_ALBUM, false),
    ("ENCODINGTIME", "DATE_ENCODED", TARGET_TRACK, false),
    ("TAGGINGDATE", "DATE_TAGGED", TARGET_TRACK, false),
    ("ENCODEDBY", "ENCODER", TARGET_TRACK, false),
    ("ENCODING", "ENCODER_SETTINGS", TARGET_TRACK, false),
    ("OWNER", "PURCHASE_OWNER", TARGET_TRACK, false),
    ("REPLAYGAIN_TRACK_GAIN", "REPLAYGAIN_GAIN", TARGET_TRACK, false),
    ("REPLAYGAIN_ALBUM_GAIN", "REPLAYGAIN_GAIN", TARGET_ALBUM, true),
    ("REPLAYGAIN_TRACK_PEAK", "REPLAYGAIN_PEAK", TARGET_TRACK, false),
    ("REPLAYGAIN_ALBUM_PEAK", "REPLAYGAIN_PEAK", TARGET_ALBUM, true),
    (
        "MUSICBRAINZ_ALBUMARTISTID",
        "MUSICBRAINZ_ALBUMARTISTID",
        TARGET_ALBUM,
        false,
    ),
    ("MUSICBRAINZ_ALBUMID", "MUSICBRAINZ_ALBUMID", TARGET_ALBUM, false),
    (
        "MUSICBRAINZ_RELEASEGROUPID",
        "MUSICBRAINZ_RELEASEGROUPID",
        TARGET_ALBUM,
        false,
    ),
];

/// `translateTag`: the property key for a tag name at a target; the name itself at the track
/// level or with no target, otherwise empty.
fn translate_tag(name: &TStr, target: u32) -> TStr {
    let found = TRANSLATION.iter().find(|(_, tag_name, tag_target, strict)| {
        name.eq_lit(tag_name) && (target == *tag_target || (target == TARGET_NONE && !*strict))
    });
    match found {
        Some((key, ..)) => TStr::lit(key),
        None if target == TARGET_TRACK || target == TARGET_NONE => name.clone(),
        None => TStr::new(),
    }
}

/// `Tag::title()`: the first unbound string `TITLE` at the track level or with no target, else
/// the segment title.
fn tag_title(tags: &[SimpleTag], segment_title: &TStr) -> TStr {
    let title = tags
        .iter()
        .find(|t| {
            t.name.eq_lit("TITLE")
                && t.value.is_some()
                && (t.target == TARGET_TRACK || t.target == TARGET_NONE)
                && t.unbound()
        })
        .and_then(|t| t.value.clone())
        .unwrap_or_default();
    if title.is_empty() {
        segment_title.clone()
    } else {
        title
    }
}

/// go-taglib's `knownAlbumTags`.
const KNOWN_ALBUM_TAGS: [&str; 14] = [
    "TITLE",
    "ARTIST",
    "PART_NUMBER",
    "TOTAL_PARTS",
    "TITLESORT",
    "ARTISTSORT",
    "REPLAYGAIN_GAIN",
    "REPLAYGAIN_PEAK",
    "DATE_RELEASED",
    "LABEL_CODE",
    "CATALOG_NUMBER",
    "MUSICBRAINZ_ALBUMARTISTID",
    "MUSICBRAINZ_ALBUMID",
    "MUSICBRAINZ_RELEASEGROUPID",
];

/// go-taglib's `internalTrackTags`.
const INTERNAL_TRACK_TAGS: [&str; 3] = ["DURATION", "ENCODER", "ENCODER_SETTINGS"];

/// `Tag::properties()` and go-taglib's `enrich_matroska_properties`.
fn enriched_properties(s: &Stream<'_>, tags: &[SimpleTag], segment_title: &TStr) -> Res<PropertyMap> {
    let mut properties = PropertyMap::new();
    for tag in tags {
        s.step()?;
        if let Some(value) = &tag.value
            && tag.unbound()
        {
            let key = translate_tag(&tag.name, tag.target);
            if !key.is_empty() {
                properties.entry(&key).push(value.clone());
            }
        }
    }
    // Album-level string tags not bound to a track whose names neither the map nor the
    // translation table has; a name already added is skipped.
    for tag in tags {
        s.step()?;
        let Some(value) = &tag.value else {
            continue;
        };
        if tag.track_uid != 0 || tag.target != TARGET_ALBUM {
            continue;
        }
        if tag.name.is_empty()
            || properties.contains(&tag.name)
            || KNOWN_ALBUM_TAGS.iter().any(|known| tag.name.eq_lit(known))
        {
            continue;
        }
        properties.entry(&tag.name).push(value.clone());
    }
    // `complexPropertyKeys()` in order, each with the string values of `complexProperties(key)`.
    // The keys of attached files and chapters carry no string value, so they add nothing.
    let mut keys: Vec<&TStr> = Vec::new();
    let mut values: BTreeMap<&TStr, Vec<&TStr>> = BTreeMap::new();
    for tag in tags {
        s.step()?;
        if !tag.is_complex() {
            continue;
        }
        let list = values.entry(&tag.name).or_insert_with(|| {
            keys.push(&tag.name);
            Vec::new()
        });
        if let Some(value) = &tag.value {
            list.push(value);
        }
    }
    for key in keys {
        s.step()?;
        if key.eq_lit("PICTURE")
            || properties.contains(key)
            || INTERNAL_TRACK_TAGS.iter().any(|internal| key.eq_lit(internal))
            || key.upper().eq_lit("PICTURE")
        {
            continue;
        }
        for value in values.get(key).map(Vec::as_slice).unwrap_or_default() {
            properties.entry(key).push((*value).clone());
        }
    }
    if !properties.is_empty() && !properties.contains(&TStr::lit("TITLE")) {
        let title = tag_title(tags, segment_title);
        if !title.is_empty() {
            properties.append("TITLE", title);
        }
    }
    Ok(properties)
}

/// `Matroska::File::isSupported`: the EBML magic at the start.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (header, _) = tagutils::read_header(s, 4, false)?;
    Ok(bytes::starts_with(&header, &[0x1A, 0x45, 0xDF, 0xA3]))
}

/// `Matroska::File::read` from the stream's position, with audio properties in the fast read
/// style; `None` when the file is not valid.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    let file_length = s.length();
    let Some(head) = factory(s, file_length)? else {
        return Ok(None);
    };
    if head.id != id::EBML_HEADER {
        return Ok(None);
    }
    // The header's DocType and DocTypeVersion reach no output; its read only moves the position.
    read_top(s, &head)?;
    let max_scan = file_length.min(FAST_SCAN_LIMIT);
    let Some(segment) = find_element(s, id::SEGMENT, file_length, max_scan)? else {
        return Ok(None);
    };
    let scan_limit = segment.data_size.min(FAST_SCAN_LIMIT);
    let Some(parts) = read_segment(s, &segment, scan_limit)? else {
        return Ok(None);
    };

    let tags = match &parts.tags {
        Some(elements) => parse_tags(s, elements)?,
        None => Vec::new(),
    };
    let pictures = match &parts.attachments {
        Some(elements) => count_pictures(s, elements)?,
        None => 0,
    };
    let mut properties = Properties::default();
    if let Some(info) = &parts.info {
        parse_info(info, &mut properties);
    }
    if let Some(tracks) = &parts.tracks {
        parse_tracks(s, tracks, &mut properties)?;
    }
    let map = enriched_properties(s, &tags, &properties.title)?;
    let bitrate = if properties.length_ms != 0 {
        (file_length * 8 / i64::from(properties.length_ms)) as i32
    } else {
        0
    };
    Ok(Some(Opened {
        format: TaglibFormat::Matroska,
        tags: map.rows(),
        raw: None,
        audio: Some(Audio {
            length_ms: properties.length_ms,
            channels: properties.channels,
            sample_rate: properties.sample_rate,
            bitrate,
            bits_per_sample: properties.bits_per_sample,
            codec: properties.codec,
            pictures,
        }),
    }))
}
