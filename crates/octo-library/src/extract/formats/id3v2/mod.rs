//! TagLib's ID3v2 tag as read: the header, a duplicate tag after it counted into its size, the
//! whole-tag unsynchronisation of 2.3 and before, the extended header and footer, every frame
//! up to padding or a frame that does not parse, and the 2.3 date and involved-people frames
//! rebuilt as 2.4 ones. Also go-taglib's raw rows of a tag's frames.

mod frame;

use std::borrow::Cow;
use std::collections::BTreeMap;

use self::frame::{
    Body, Frame, FrameHeader, create_frame, create_picture_frame_from_prefix, encoding_from_byte,
    is_involved_role, synch_decode,
};
use super::bytes;
use super::id3v1;
use super::property_map::PropertyMap;
use super::stream::{Res, Stream};
use super::tag::Tag;
use super::tagutils::{ID3V2_ID, Id3v2Header, synch_to_u32};
use super::tstring::{Enc, TStr, join};
use crate::read::PictureMark;

/// `MAX_ID3V2_FRAME_COUNT`.
const MAX_FRAME_COUNT: u32 = 50_000;

/// The size of an ID3v2 header and of its footer.
const HEADER_SIZE: u32 = 10;

/// An APIC frame that is a picture (2.2 PIC frames are read as APIC).
fn is_picture(frame: &frame::Frame) -> bool {
    frame.frame_id() == b"APIC" && matches!(frame.body, Body::Picture { .. })
}

/// An ID3v2 tag as TagLib reads it.
#[derive(Clone, Debug)]
pub(crate) struct Id3v2Tag {
    header: Id3v2Header,
    /// `frameList()`, in the order frames were added.
    frames: Vec<Frame>,
}

impl Id3v2Tag {
    /// `ID3v2::Tag(file, tagOffset)`: the header at `offset`, then its frames, then any ID3v2
    /// tags right after it, whose sizes are added to this tag's.
    pub(crate) fn read(s: &mut Stream<'_>, offset: i64) -> Res<Id3v2Tag> {
        s.seek_to(offset);
        let header = Id3v2Header::parse(&s.read_block(HEADER_SIZE as usize)?);
        let mut tag = Id3v2Tag {
            header,
            frames: Vec::new(),
        };
        if tag.header.tag_size != 0 {
            // Stream large non-unsynchronised ID3v2 tags frame-by-frame so embedded APIC/PIC
            // cover art and trailing zero padding are skipped via seek instead of downloaded.
            if !tag.header.unsynchronisation && tag.header.tag_size > 16_384 {
                tag.parse_stream(s, offset + i64::from(HEADER_SIZE), tag.header.tag_size)?;
            } else {
                let data = s.read_block(tag.header.tag_size as usize)?;
                tag.parse(s, &data)?;
            }
        }
        let mut extra: u32 = 0;
        loop {
            s.seek_to(offset + i64::from(tag.header.complete_tag_size()) + i64::from(extra));
            let data = s.read_block(HEADER_SIZE as usize)?;
            if data.len() < HEADER_SIZE as usize || !bytes::starts_with(&data, ID3V2_ID) {
                break;
            }
            extra = extra.wrapping_add(Id3v2Header::parse(&data).complete_tag_size());
        }
        if extra != 0 {
            tag.header.tag_size = tag.header.tag_size.wrapping_add(extra);
        }
        Ok(tag)
    }

    /// `ID3v2::Tag::parse`: frames from after the extended header until padding (a 0 byte), the
    /// last 10 bytes, the frame limit, or data that holds no frame (which also skips the
    /// rebuild of aggregate frames). Frames of size 0 are dropped.
    fn parse(&mut self, s: &mut Stream<'_>, orig: &[u8]) -> Res<()> {
        let data: Cow<'_, [u8]> = if self.header.unsynchronisation && self.header.major_version <= 3 {
            Cow::Owned(synch_decode(orig))
        } else {
            Cow::Borrowed(orig)
        };
        let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let mut position: u32 = 0;
        let mut length = size;
        if self.header.extended_header {
            let extended = synch_to_u32(bytes::mid(&data, 0, 4));
            if extended <= size {
                position = position.wrapping_add(extended);
            }
        }
        if self.header.footer_present && HEADER_SIZE <= length {
            length -= HEADER_SIZE;
        }
        let version = self.header.major_version;
        let mut count: u32 = 0;
        while position < length.wrapping_sub(HEADER_SIZE) {
            s.step()?;
            if bytes::at(&data, position as usize) == 0 {
                break;
            }
            if count >= MAX_FRAME_COUNT {
                break;
            }
            count += 1;
            let rest = bytes::mid(&data, position as usize, usize::MAX);
            let Some(frame) = create_frame(s, rest, &self.header, 0)? else {
                return Ok(());
            };
            let original = FrameHeader::parse(rest, version);
            position = position
                .wrapping_add(original.frame_size)
                .wrapping_add(original.size());
            if frame.header.frame_size > 0 {
                if is_picture(&frame) {
                    let body = bytes::mid(rest, original.size() as usize, original.frame_size as usize);
                    s.push_mark(PictureMark::of(body));
                }
                self.frames.push(frame);
            }
        }
        self.rebuild_aggregate_frames();
        Ok(())
    }

    /// Streams non-unsynchronised ID3v2 frames directly from `s`, reading only a 2 KB header
    /// prefix of large `APIC`/`PIC` picture frames and stopping immediately at `0x00` padding.
    fn parse_stream(&mut self, s: &mut Stream<'_>, body_start: i64, tag_size: u32) -> Res<()> {
        let avail = u32::try_from((s.length() - body_start).max(0)).unwrap_or(u32::MAX);
        let size = tag_size.min(avail);
        let mut position: u32 = 0;
        let mut length = size;
        if self.header.extended_header && size >= 4 {
            s.seek_to(body_start);
            let ext_bytes = s.read_block(4)?;
            let extended = synch_to_u32(&ext_bytes);
            if extended <= size {
                position = position.wrapping_add(extended);
            }
        }
        if self.header.footer_present && HEADER_SIZE <= length {
            length -= HEADER_SIZE;
        }
        let version = self.header.major_version;
        let hdr_len: u32 = if version <= 2 { 6 } else { 10 };
        let mut count: u32 = 0;
        while position < length.wrapping_sub(HEADER_SIZE) {
            s.step()?;
            s.seek_to(body_start + i64::from(position));
            let hdr_bytes = s.read_block(hdr_len as usize)?;
            if hdr_bytes.is_empty() || hdr_bytes[0] == 0 {
                break;
            }
            if hdr_bytes.len() < hdr_len as usize || count >= MAX_FRAME_COUNT {
                break;
            }
            count += 1;
            let mut original = FrameHeader::parse(&hdr_bytes, version);
            // Mirror iTunes v2.4 plain-size fallback when synch-safe size differs from plain size.
            if version >= 4 && hdr_bytes.len() >= 10 {
                let synch_size = synch_to_u32(&hdr_bytes[4..8]);
                let plain_size = bytes::to_u32(&hdr_bytes, 4, true);
                if synch_size != plain_size {
                    let is_id = |b: &[u8]| {
                        b.len() == 4 && b.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                    };
                    let after_synch_pos = position.saturating_add(hdr_len).saturating_add(synch_size);
                    let synch_valid = after_synch_pos + 4 <= length && {
                        s.seek_to(body_start + i64::from(after_synch_pos));
                        let probe = s.read_block(4)?;
                        probe.first() == Some(&0) || is_id(&probe)
                    };
                    if !synch_valid {
                        let after_plain_pos = position.saturating_add(hdr_len).saturating_add(plain_size);
                        let plain_valid = after_plain_pos + 4 <= length && {
                            s.seek_to(body_start + i64::from(after_plain_pos));
                            let probe = s.read_block(4)?;
                            probe.first() == Some(&0) || is_id(&probe)
                        };
                        if plain_valid {
                            original.frame_size = plain_size;
                        }
                    }
                }
            }

            let remaining = length.saturating_sub(position.saturating_add(hdr_len));
            if original.frame_size > remaining {
                return Ok(());
            }

            let is_fast_picture = (original.frame_id == b"APIC" || original.frame_id == b"PIC")
                && original.frame_size > 2048
                && !original.compression
                && !original.encryption
                && !original.unsynchronisation
                && !original.data_length_indicator;

            if is_fast_picture {
                let frame_body = body_start + i64::from(position) + i64::from(hdr_len);
                s.seek_to(frame_body);
                let prefix = s.read_block(2048)?;
                let frame = create_picture_frame_from_prefix(original.clone(), &prefix);
                if frame.header.frame_size > 0 {
                    if is_picture(&frame) {
                        s.mark_picture(frame_body, u64::from(original.frame_size))?;
                    }
                    self.frames.push(frame);
                }
            } else {
                let mut raw = Vec::with_capacity(hdr_bytes.len() + original.frame_size as usize);
                raw.extend_from_slice(&hdr_bytes);
                if original.frame_size > 0 {
                    s.seek_to(body_start + i64::from(position) + i64::from(hdr_len));
                    let payload = s.read_block(original.frame_size as usize)?;
                    raw.extend_from_slice(&payload);
                }
                let Some(frame) = create_frame(s, &raw, &self.header, 0)? else {
                    return Ok(());
                };
                if frame.header.frame_size > 0 {
                    if is_picture(&frame) {
                        s.push_mark(PictureMark::of(&raw[hdr_bytes.len()..]));
                    }
                    self.frames.push(frame);
                }
            }

            position = position.wrapping_add(original.frame_size).wrapping_add(hdr_len);
        }
        self.rebuild_aggregate_frames();
        Ok(())
    }

    /// The indexes of the frames with this ID, in order (`frameList(id)`).
    fn indexes(&self, id: &[u8]) -> Vec<usize> {
        self.frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.frame_id() == id)
            .map(|(i, _)| i)
            .collect()
    }

    fn first(&self, id: &[u8]) -> Option<&Frame> {
        self.frames.iter().find(|f| f.frame_id() == id)
    }

    /// The text of an unknown 2.3 TDAT or TIME frame: an encoding byte, then four characters.
    fn unknown_text(&self, index: usize) -> Option<TStr> {
        match &self.frames[index].body {
            Body::Unknown { data } if data.len() >= 5 => Some(TStr::from_bytes(
                bytes::mid(data, 1, usize::MAX),
                encoding_from_byte(data[0]),
            )),
            _ => None,
        }
    }

    /// `FrameFactory::rebuildAggregateFrames`: in tags before 2.4, one TDRC year with one TDAT
    /// (and one TIME) becomes `YYYY-MM-DD` (and `THH:MM`); and TIPL pairs whose role TIPL's
    /// property map does not know move to a new TMCL frame.
    fn rebuild_aggregate_frames(&mut self) {
        if self.header.major_version >= 4 {
            return;
        }
        let tdrc = self.indexes(b"TDRC");
        let tdat = self.indexes(b"TDAT");
        if tdrc.len() == 1 && tdat.len() == 1 {
            let year = match &self.frames[tdrc[0]].body {
                Body::Text { fields } if fields.len() == 1 && fields[0].len() == 4 => Some(fields[0].clone()),
                _ => None,
            };
            if let (Some(year), Some(date)) = (year, self.unknown_text(tdat[0]))
                && date.len() == 4
            {
                let mut text = year
                    .plus_lit("-")
                    .plus(&date.substr(2, 2))
                    .plus_lit("-")
                    .plus(&date.substr(0, 2));
                let time = self.indexes(b"TIME");
                if time.len() == 1
                    && let Some(time) = self.unknown_text(time[0])
                    && time.len() == 4
                {
                    text = text
                        .plus_lit("T")
                        .plus(&time.substr(0, 2))
                        .plus_lit(":")
                        .plus(&time.substr(2, 2));
                }
                self.frames[tdrc[0]].body = Body::Text { fields: vec![text] };
            }
        }
        let tipl = self.indexes(b"TIPL");
        if tipl.len() == 1 && self.indexes(b"TMCL").is_empty() {
            let Body::Text { fields } = &self.frames[tipl[0]].body else {
                return;
            };
            if !fields.len().is_multiple_of(2) {
                return;
            }
            let mut kept = Vec::new();
            let mut moved = Vec::new();
            for pair in fields.chunks(2) {
                if is_involved_role(&pair[0].upper()) {
                    kept.extend_from_slice(pair);
                } else {
                    moved.extend_from_slice(pair);
                }
            }
            if moved.is_empty() {
                return;
            }
            let header = FrameHeader {
                frame_id: b"TMCL".to_vec(),
                version: 4,
                ..FrameHeader::default()
            };
            self.frames.push(Frame {
                header,
                body: Body::Text { fields: moved },
            });
            if kept.is_empty() {
                self.frames.remove(tipl[0]);
            } else {
                self.frames[tipl[0]].body = Body::Text { fields: kept };
            }
        }
    }

    /// `header()->completeTagSize()`, duplicate tags included.
    pub(crate) fn complete_tag_size(&self) -> u32 {
        self.header.complete_tag_size()
    }

    /// go-taglib's `read_id3v2_frames_from_tag`: `ID\tvalue` per frame in frame-ID order, with
    /// TXXX, COMM, POPM, USLT and SYLT keyed by their description, email or language.
    pub(crate) fn raw_rows(&self) -> Vec<TStr> {
        let mut by_id: BTreeMap<&[u8], Vec<&Frame>> = BTreeMap::new();
        for frame in &self.frames {
            by_id.entry(frame.frame_id()).or_default().push(frame);
        }
        let mut rows = Vec::new();
        for (id, frames) in by_id {
            let id_text = TStr::from_bytes(id, Enc::Latin1);
            for frame in frames {
                let (key, value) = raw_row(&id_text, frame);
                rows.push(key.plus_lit("\t").plus(&value));
            }
        }
        rows
    }
}

/// go-taglib's language key: the three bytes up to a NUL, or `xxx` when there are not three.
fn language_key(language: &[u8]) -> TStr {
    if language.len() != 3 {
        return TStr::lit("xxx");
    }
    let end = language.iter().position(|b| *b == 0).unwrap_or(3);
    TStr::latin1(&language[..end])
}

/// `snprintf(buf, 16, "[%02d:%02d.%02d]", ...)` of a time stamp in milliseconds.
fn lrc_time(time: u32) -> TStr {
    let ms = time as i32;
    let mut text = format!(
        "[{:02}:{:02}.{:02}]",
        ms / 60000,
        (ms % 60000) / 1000,
        (ms % 1000) / 10
    );
    text.truncate(15);
    TStr::lit(&text)
}

/// One raw row's key and value; a frame whose type does not match its special ID keeps the
/// bare ID and an empty value.
fn raw_row(id: &TStr, frame: &Frame) -> (TStr, TStr) {
    let colon = |rest: &TStr| id.plus_lit(":").plus(rest);
    if id.eq_lit("TXXX") {
        if let Body::UserText { fields } = &frame.body {
            let value = fields.last().cloned().unwrap_or_default();
            return (colon(fields.first().unwrap_or(&TStr::new())), value);
        }
        (id.clone(), TStr::new())
    } else if id.eq_lit("COMM") {
        if let Body::Comments { description, text } = &frame.body {
            return (colon(description), text.clone());
        }
        (id.clone(), TStr::new())
    } else if id.eq_lit("POPM") {
        if let Body::Popularimeter { email, rating, .. } = &frame.body {
            return (colon(email), TStr::number(i64::from(*rating)));
        }
        (id.clone(), TStr::new())
    } else if id.eq_lit("USLT") {
        if let Body::Lyrics { language, text, .. } = &frame.body {
            return (colon(&language_key(language)), text.clone());
        }
        (id.clone(), TStr::new())
    } else if id.eq_lit("SYLT") {
        if let Body::SynchedLyrics {
            language,
            timestamp_format,
            entries,
            ..
        } = &frame.body
        {
            let mut lrc = TStr::new();
            for entry in entries {
                if *timestamp_format == 1 {
                    continue;
                }
                lrc = lrc.plus(&lrc_time(entry.time)).plus(&entry.text).plus_lit("\n");
            }
            return (colon(&language_key(language)), lrc);
        }
        (id.clone(), TStr::new())
    } else {
        (id.clone(), frame.to_tstring())
    }
}

impl Tag for Id3v2Tag {
    fn title(&self) -> TStr {
        self.first(b"TIT2")
            .map_or_else(TStr::new, |f| join(&f.to_string_list(), " / "))
    }

    fn artist(&self) -> TStr {
        self.first(b"TPE1")
            .map_or_else(TStr::new, |f| join(&f.to_string_list(), " / "))
    }

    fn album(&self) -> TStr {
        self.first(b"TALB")
            .map_or_else(TStr::new, |f| join(&f.to_string_list(), " / "))
    }

    /// The first COMM frame without a description, else the first COMM frame.
    fn comment(&self) -> TStr {
        let comments: Vec<&Frame> = self.frames.iter().filter(|f| f.frame_id() == b"COMM").collect();
        for frame in &comments {
            if let Body::Comments { description, .. } = &frame.body
                && description.is_empty()
            {
                return frame.to_tstring();
            }
        }
        comments.first().map_or_else(TStr::new, |f| f.to_tstring())
    }

    /// The first TCON frame's fields, numbers 0 to 255 as ID3v1 genre names, duplicates and
    /// empty fields left out.
    fn genre(&self) -> TStr {
        let Some(Body::Text { fields }) = self.first(b"TCON").map(|f| &f.body) else {
            return TStr::new();
        };
        let mut genres: Vec<TStr> = Vec::new();
        for field in fields {
            if field.is_empty() {
                continue;
            }
            let (number, ok) = field.to_int();
            let name = if ok && (0..=255).contains(&number) {
                id3v1::genre(number)
            } else {
                field.clone()
            };
            if !genres.contains(&name) {
                genres.push(name);
            }
        }
        join(&genres, " / ")
    }

    fn year(&self) -> u32 {
        self.first(b"TDRC")
            .map_or(0, |f| f.to_tstring().substr(0, 4).to_int_value() as u32)
    }

    fn track(&self) -> u32 {
        self.first(b"TRCK")
            .map_or(0, |f| f.to_tstring().to_int_value() as u32)
    }

    /// Empty exactly when the tag has no frames.
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Every frame's `asProperties()`, merged in frame order.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        for frame in &self.frames {
            map.merge(&frame.as_properties());
        }
        map
    }

    /// The APIC frames that are pictures (2.2 PIC frames included).
    fn pictures(&self) -> usize {
        self.frames.iter().filter(|f| is_picture(f)).count()
    }
}
