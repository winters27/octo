//! ID3v2 frames as TagLib's frame factory builds them when reading: the frame header of each
//! version, the checks that turn a frame into an unknown frame, the 2.2 and 2.3 frame IDs
//! moved to 2.4, and each frame type's fields, `toString()` and `asProperties()`. TagLib here
//! is built without zlib, so a compressed frame is always an unknown frame.

use std::borrow::Cow;

use crate::extract::formats::bytes;
use crate::extract::formats::id3v1;
use crate::extract::formats::property_map::PropertyMap;
use crate::extract::formats::stream::{Res, Stream};
use crate::extract::formats::tagutils::{Id3v2Header, synch_to_u32};
use crate::extract::formats::tstring::{Enc, TStr, join};

/// How deep `createEmbeddedFrame` nests chapter and table-of-contents frames.
const MAX_EMBEDDED_FRAME_DEPTH: u32 = 64;

/// `Utils::textEncodingFromByte`: 0 to 4, anything else Latin-1.
pub(crate) fn encoding_from_byte(byte: u8) -> Enc {
    match byte {
        1 => Enc::Utf16,
        2 => Enc::Utf16Be,
        3 => Enc::Utf8,
        4 => Enc::Utf16Le,
        _ => Enc::Latin1,
    }
}

/// `Frame::textDelimiter`.
fn text_delimiter(enc: Enc) -> &'static [u8] {
    match enc {
        Enc::Utf16 | Enc::Utf16Be | Enc::Utf16Le => &[0, 0],
        Enc::Latin1 | Enc::Utf8 => &[0],
    }
}

/// The byte alignment a frame's text fields are split at.
fn byte_align(enc: Enc) -> usize {
    if matches!(enc, Enc::Latin1 | Enc::Utf8) {
        1
    } else {
        2
    }
}

/// `ByteVector::size()` as TagLib's `unsigned int`.
fn size32(data: &[u8]) -> u32 {
    u32::try_from(data.len()).unwrap_or(u32::MAX)
}

/// `isValidFrameID`: four bytes, each `A` to `Z` or `0` to `9`.
fn is_valid_frame_id(id: &[u8]) -> bool {
    id.len() == 4 && id.iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// `ID3v2::Frame::Header` as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    pub(crate) frame_id: Vec<u8>,
    pub(crate) frame_size: u32,
    pub(crate) version: u32,
    pub(crate) tag_alter_preservation: bool,
    pub(crate) compression: bool,
    pub(crate) encryption: bool,
    pub(crate) unsynchronisation: bool,
    pub(crate) data_length_indicator: bool,
}

impl FrameHeader {
    /// `Frame::Header(data, version)`: versions 0 to 2 have three-byte IDs and sizes, 3 a
    /// plain four-byte size, every other version a synch-safe size that falls back to the
    /// plain one when only that points at a valid frame ID (iTunes writes such 2.4 tags).
    pub(crate) fn parse(data: &[u8], version: u32) -> FrameHeader {
        let mut header = FrameHeader {
            version,
            ..FrameHeader::default()
        };
        match version {
            0..=2 => {
                if data.len() < 3 {
                    return header;
                }
                header.frame_id = data[..3].to_vec();
                if data.len() < 6 {
                    return header;
                }
                header.frame_size = bytes::to_u32_len(data, 3, 3, true);
            }
            3 => {
                if data.len() < 4 {
                    return header;
                }
                header.frame_id = data[..4].to_vec();
                if data.len() < 10 {
                    return header;
                }
                header.frame_size = bytes::to_u32(data, 4, true);
                header.tag_alter_preservation = data[8] & 0x80 != 0;
                header.compression = data[9] & 0x80 != 0;
                header.encryption = data[9] & 0x40 != 0;
            }
            _ => {
                if data.len() < 4 {
                    return header;
                }
                header.frame_id = data[..4].to_vec();
                if data.len() < 10 {
                    return header;
                }
                header.frame_size = synch_to_u32(bytes::mid(data, 4, 4));
                if header.frame_size > 127 {
                    let next = header.frame_size.wrapping_add(10) as usize;
                    if !is_valid_frame_id(bytes::mid(data, next, 4)) {
                        let plain = bytes::to_u32(data, 4, true);
                        if is_valid_frame_id(bytes::mid(data, plain.wrapping_add(10) as usize, 4)) {
                            header.frame_size = plain;
                        }
                    }
                }
                header.tag_alter_preservation = data[8] & 0x40 != 0;
                header.compression = data[9] & 0x08 != 0;
                header.encryption = data[9] & 0x04 != 0;
                header.unsynchronisation = data[9] & 0x02 != 0;
                header.data_length_indicator = data[9] & 0x01 != 0;
            }
        }
        header
    }

    /// `Frame::Header::size()`: 6 bytes in 2.2 and before, 10 after.
    pub(crate) fn size(&self) -> u32 {
        if self.version <= 2 { 6 } else { 10 }
    }
}

/// One SYLT entry: its time stamp and text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SynchedText {
    pub(crate) time: u32,
    pub(crate) text: TStr,
}

/// The fields of each frame type that reading uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Body {
    /// `TextIdentificationFrame`.
    Text { fields: Vec<TStr> },
    /// `UserTextIdentificationFrame` (TXXX): the description is the first field.
    UserText { fields: Vec<TStr> },
    /// `CommentsFrame` (COMM).
    Comments { description: TStr, text: TStr },
    /// `UnsynchronizedLyricsFrame` (USLT).
    Lyrics {
        language: Vec<u8>,
        description: TStr,
        text: TStr,
    },
    /// `SynchronizedLyricsFrame` (SYLT).
    SynchedLyrics {
        language: Vec<u8>,
        timestamp_format: u8,
        description: TStr,
        entries: Vec<SynchedText>,
    },
    /// `AttachedPictureFrame` (APIC, and 2.2 PIC read as APIC).
    Picture { mime_type: TStr, description: TStr },
    /// `RelativeVolumeFrame` (RVA2).
    RelativeVolume { identification: TStr },
    /// `UniqueFileIdentifierFrame` (UFID).
    UniqueFileId { owner: TStr, identifier: Vec<u8> },
    /// `GeneralEncapsulatedObjectFrame` (GEOB).
    Object {
        mime_type: TStr,
        file_name: TStr,
        description: TStr,
    },
    /// `UrlLinkFrame` (W frames).
    Url { url: TStr },
    /// `UserUrlLinkFrame` (WXXX).
    UserUrl { description: TStr, url: TStr },
    /// `EventTimingCodesFrame` (ETCO).
    EventTiming,
    /// `PopularimeterFrame` (POPM).
    Popularimeter { email: TStr, rating: i32, counter: u32 },
    /// `PrivateFrame` (PRIV).
    Private { owner: TStr },
    /// `OwnershipFrame` (OWNE).
    Ownership {
        price_paid: TStr,
        date_purchased: TStr,
        seller: TStr,
    },
    /// `ChapterFrame` (CHAP): the IDs of its embedded frames.
    Chapter {
        element_id: Vec<u8>,
        start_time: u32,
        end_time: u32,
        start_offset: u32,
        end_offset: u32,
        embedded: Vec<Vec<u8>>,
    },
    /// `TableOfContentsFrame` (CTOC).
    TableOfContents {
        element_id: Vec<u8>,
        top_level: bool,
        ordered: bool,
        children: Vec<Vec<u8>>,
        embedded: Vec<Vec<u8>>,
    },
    /// `PodcastFrame` (PCST).
    Podcast,
    /// `UnknownFrame`: its field data.
    Unknown { data: Vec<u8> },
}

/// One frame of a tag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) header: FrameHeader,
    pub(crate) body: Body,
}

/// `Frame::readStringField`: the text up to the delimiter at or after `pos` (aligned to the
/// delimiter's size from `pos`), then `pos` past the delimiter; an empty string and `pos` kept
/// when there is no delimiter.
fn read_string_field(data: &[u8], enc: Enc, pos: &mut i32) -> TStr {
    let delimiter = text_delimiter(enc);
    let start = *pos as u32 as usize;
    let end = bytes::find(data, delimiter, start, delimiter.len()) as i32;
    if end < *pos {
        return TStr::new();
    }
    let text = TStr::from_bytes(
        bytes::mid(data, start, end.wrapping_sub(*pos) as u32 as usize),
        enc,
    );
    *pos = end + delimiter.len() as i32;
    text
}

/// `ByteVectorList::split(v, pattern, byteAlign, max)`.
fn split(s: &Stream<'_>, v: &[u8], pattern: &[u8], align: usize, max: usize) -> Res<Vec<Vec<u8>>> {
    let mut list: Vec<Vec<u8>> = Vec::new();
    let mut previous: u32 = 0;
    let mut offset = bytes::find(v, pattern, 0, align);
    while offset != -1 && (max == 0 || max > list.len() + 1) {
        s.step()?;
        let at = offset as u32;
        let gap = at.wrapping_sub(previous);
        if gap >= 1 {
            list.push(bytes::mid(v, previous as usize, gap as usize).to_vec());
        } else {
            list.push(Vec::new());
        }
        previous = at.wrapping_add(size32(pattern));
        offset = bytes::find(v, pattern, at as usize + pattern.len(), align);
    }
    if (previous as usize) < v.len() {
        list.push(v[previous as usize..].to_vec());
    }
    Ok(list)
}

/// `Frame::fieldData` without zlib: the bytes after the header and any data length
/// indicator, cut to what is there unless the frame is compressed.
fn field_data<'d>(header: &FrameHeader, frame_data: &'d [u8]) -> &'d [u8] {
    let header_size = header.size();
    let mut offset = header_size;
    let mut length = header.frame_size;
    if header.compression || header.data_length_indicator {
        length = synch_to_u32(bytes::mid(frame_data, header_size as usize, 4));
        offset += 4;
    }
    let size = size32(frame_data);
    if !header.compression && size >= header_size && offset.wrapping_add(length) > size {
        if offset > size {
            return &[];
        }
        length = size - offset;
    }
    bytes::mid(frame_data, offset as usize, length as usize)
}

/// ID3v2.2 frame IDs and their 2.4 equivalents.
const CONVERSION_2: [(&[u8], &[u8]); 70] = [
    (b"BUF", b"RBUF"),
    (b"CNT", b"PCNT"),
    (b"COM", b"COMM"),
    (b"CRA", b"AENC"),
    (b"ETC", b"ETCO"),
    (b"GEO", b"GEOB"),
    (b"IPL", b"TIPL"),
    (b"MCI", b"MCDI"),
    (b"MLL", b"MLLT"),
    (b"POP", b"POPM"),
    (b"REV", b"RVRB"),
    (b"SLT", b"SYLT"),
    (b"STC", b"SYTC"),
    (b"TAL", b"TALB"),
    (b"TBP", b"TBPM"),
    (b"TCM", b"TCOM"),
    (b"TCO", b"TCON"),
    (b"TCP", b"TCMP"),
    (b"TCR", b"TCOP"),
    (b"TDY", b"TDLY"),
    (b"TEN", b"TENC"),
    (b"TFT", b"TFLT"),
    (b"TKE", b"TKEY"),
    (b"TLA", b"TLAN"),
    (b"TLE", b"TLEN"),
    (b"TMT", b"TMED"),
    (b"TOA", b"TOAL"),
    (b"TOF", b"TOFN"),
    (b"TOL", b"TOLY"),
    (b"TOR", b"TDOR"),
    (b"TOT", b"TOAL"),
    (b"TP1", b"TPE1"),
    (b"TP2", b"TPE2"),
    (b"TP3", b"TPE3"),
    (b"TP4", b"TPE4"),
    (b"TPA", b"TPOS"),
    (b"TPB", b"TPUB"),
    (b"TRC", b"TSRC"),
    (b"TRD", b"TDRC"),
    (b"TRK", b"TRCK"),
    (b"TS2", b"TSO2"),
    (b"TSA", b"TSOA"),
    (b"TSC", b"TSOC"),
    (b"TSP", b"TSOP"),
    (b"TSS", b"TSSE"),
    (b"TST", b"TSOT"),
    (b"TT1", b"TIT1"),
    (b"TT2", b"TIT2"),
    (b"TT3", b"TIT3"),
    (b"TXT", b"TOLY"),
    (b"TXX", b"TXXX"),
    (b"TYE", b"TDRC"),
    (b"UFI", b"UFID"),
    (b"ULT", b"USLT"),
    (b"WAF", b"WOAF"),
    (b"WAR", b"WOAR"),
    (b"WAS", b"WOAS"),
    (b"WCM", b"WCOM"),
    (b"WCP", b"WCOP"),
    (b"WPB", b"WPUB"),
    (b"WXX", b"WXXX"),
    (b"PCS", b"PCST"),
    (b"TCT", b"TCAT"),
    (b"TDR", b"TDRL"),
    (b"TDS", b"TDES"),
    (b"TID", b"TGID"),
    (b"WFD", b"WFED"),
    (b"MVN", b"MVNM"),
    (b"MVI", b"MVIN"),
    (b"GP1", b"GRP1"),
];

/// ID3v2.3 frame IDs and their 2.4 equivalents.
const CONVERSION_3: [(&[u8], &[u8]); 3] = [(b"TORY", b"TDOR"), (b"TYER", b"TDRC"), (b"IPLS", b"TIPL")];

/// `FrameFactory::updateFrame`: the 2.4 ID of a 2.2 or 2.3 frame; false for frame types 2.4
/// dropped. Versions other than 2 and 3 only fix TagLib's old TRDC typo.
fn update_frame(header: &mut FrameHeader) -> bool {
    let id = header.frame_id.clone();
    match header.version {
        2 => {
            if [&b"CRM"[..], b"EQU", b"LNK", b"RVA", b"TIM", b"TSI", b"TDA"].contains(&id.as_slice()) {
                return false;
            }
            if let Some((_, to)) = CONVERSION_2.iter().find(|(from, _)| *from == id.as_slice()) {
                header.frame_id = to.to_vec();
            }
        }
        3 => {
            if [&b"EQUA"[..], b"RVAD", b"TIME", b"TRDA", b"TSIZ", b"TDAT"].contains(&id.as_slice()) {
                return false;
            }
            if let Some((_, to)) = CONVERSION_3.iter().find(|(from, _)| *from == id.as_slice()) {
                header.frame_id = to.to_vec();
            }
        }
        _ => {
            if id == b"TRDC" {
                header.frame_id = b"TDRC".to_vec();
            }
        }
    }
    true
}

/// `FrameFactory::prepareFrameHeader`: `None` when the data holds no frame (the tag's parse
/// stops there), else the header and whether the frame is read as its own type rather than
/// as an unknown frame. A 2.4 frame that is unsynchronised has its data decoded here.
fn prepare_frame_header(data: &mut Cow<'_, [u8]>, tag: &Id3v2Header) -> Option<(FrameHeader, bool)> {
    let version = tag.major_version;
    let mut header = FrameHeader::parse(data, version);
    let mut frame_id = header.frame_id.clone();
    let id_length = if version < 3 { 3 } else { 4 };
    let least = if header.data_length_indicator { 4 } else { 0 };
    if frame_id.len() != id_length
        || header.frame_size < least
        || u64::from(header.frame_size) > data.len() as u64
    {
        return None;
    }
    if version == 3 && (frame_id[3] == 0 || frame_id[3] == b' ') {
        frame_id.truncate(3);
        header.frame_id = frame_id.clone();
        header.version = 2;
        update_frame(&mut header);
        header.version = 3;
    }
    if !frame_id
        .iter()
        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return None;
    }
    if version > 3 && (tag.unsynchronisation || header.unsynchronisation) {
        let header_size = header.size() as usize;
        let decoded = synch_decode(bytes::mid(data, header_size, header.frame_size as usize));
        let mut whole = bytes::mid(data, 0, header_size).to_vec();
        whole.extend_from_slice(&decoded);
        *data = Cow::Owned(whole);
    }
    if header.compression || header.encryption {
        return Some((header, false));
    }
    if !update_frame(&mut header) {
        header.tag_alter_preservation = true;
        return Some((header, false));
    }
    Some((header, true))
}

/// `SynchData::decode`: every `FF 00` becomes `FF`.
pub(crate) fn synch_decode(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut src = 0;
    while src < data.len() - 1 {
        out.push(data[src]);
        src += 1;
        if data[src - 1] == 0xff && data[src] == 0 {
            src += 1;
        }
    }
    if src < data.len() {
        out.push(data[src]);
    }
    out
}

/// `FrameFactory::createFrame(origData, tagHeader)`: `None` when the data holds no frame.
/// `depth` is how many embedded frames enclose this one.
pub(crate) fn create_frame(s: &Stream<'_>, orig: &[u8], tag: &Id3v2Header, depth: u32) -> Res<Option<Frame>> {
    s.step()?;
    let mut data = Cow::Borrowed(orig);
    let Some((header, known)) = prepare_frame_header(&mut data, tag) else {
        return Ok(None);
    };
    if !known {
        let body = Body::Unknown {
            data: field_data(&header, &data).to_vec(),
        };
        return Ok(Some(Frame { header, body }));
    }
    create_known(s, &data, header, tag, depth).map(Some)
}

/// `FrameFactory::createEmbeddedFrame`.
fn create_embedded(s: &Stream<'_>, orig: &[u8], tag: &Id3v2Header, depth: u32) -> Res<Option<Frame>> {
    if depth >= MAX_EMBEDDED_FRAME_DEPTH {
        return Ok(None);
    }
    create_frame(s, orig, tag, depth + 1)
}

/// `FrameFactory::createFrame(data, header, tagHeader)`: the frame type its ID names.
fn create_known(
    s: &Stream<'_>,
    data: &[u8],
    header: FrameHeader,
    tag: &Id3v2Header,
    depth: u32,
) -> Res<Frame> {
    let id = header.frame_id.clone();
    let fields = field_data(&header, data);
    let body =
        if id.first() == Some(&b'T') || [&b"WFED"[..], b"MVNM", b"MVIN", b"GRP1"].contains(&id.as_slice()) {
            let mut list = parse_text(s, fields, &id)?;
            if id == b"TXXX" {
                check_user_fields(&mut list);
                Body::UserText { fields: list }
            } else {
                if id == b"TCON" {
                    list = update_genre(s, &list)?;
                }
                Body::Text { fields: list }
            }
        } else if id == b"COMM" {
            let (_, description, text) = parse_language_text(s, fields)?;
            Body::Comments { description, text }
        } else if id == b"APIC" {
            parse_picture(fields)
        } else if id == b"PIC" {
            let body = parse_picture_v22(fields);
            let header = FrameHeader {
                frame_id: b"APIC".to_vec(),
                frame_size: header.frame_size,
                version: 4,
                ..FrameHeader::default()
            };
            return Ok(Frame { header, body });
        } else if id == b"RVA2" {
            let mut pos = 0;
            Body::RelativeVolume {
                identification: read_string_field(fields, Enc::Latin1, &mut pos),
            }
        } else if id == b"UFID" {
            parse_unique_file_id(fields)
        } else if id == b"GEOB" {
            parse_object(fields)
        } else if id.first() == Some(&b'W') {
            if id == b"WXXX" {
                parse_user_url(fields)
            } else {
                Body::Url {
                    url: TStr::from_bytes(fields, Enc::Latin1),
                }
            }
        } else if id == b"USLT" {
            let (language, description, text) = parse_language_text(s, fields)?;
            Body::Lyrics {
                language,
                description,
                text,
            }
        } else if id == b"SYLT" {
            parse_synched_lyrics(s, fields)?
        } else if id == b"ETCO" {
            Body::EventTiming
        } else if id == b"POPM" {
            parse_popularimeter(fields)
        } else if id == b"PRIV" {
            parse_private(fields)
        } else if id == b"OWNE" {
            parse_ownership(fields)
        } else if id == b"CHAP" {
            parse_chapter(s, fields, &header, tag, depth)?
        } else if id == b"CTOC" {
            parse_table_of_contents(s, fields, &header, tag, depth)?
        } else if id == b"PCST" {
            Body::Podcast
        } else {
            Body::Unknown {
                data: fields.to_vec(),
            }
        };
    Ok(Frame { header, body })
}

/// `TextIdentificationFrame::parseFields`: trailing NULs dropped, the rest split at the
/// delimiter; empty fields skipped except a TXXX frame's first. In UTF-16 a field without
/// its own byte-order mark takes the first field's.
fn parse_text(s: &Stream<'_>, data: &[u8], frame_id: &[u8]) -> Res<Vec<TStr>> {
    if data.len() < 2 {
        return Ok(Vec::new());
    }
    let encoding = encoding_from_byte(data[0]);
    let align = byte_align(encoding);
    let mut data_length = data.len() as i32 - 1;
    while data_length > 0 && data[data_length as usize] == 0 {
        data_length -= 1;
    }
    while data_length % align as i32 != 0 {
        data_length += 1;
    }
    let list = split(
        s,
        bytes::mid(data, 1, data_length as usize),
        text_delimiter(encoding),
        align,
        0,
    )?;
    let mut fields = Vec::new();
    let mut first_bom: u16 = 0;
    for (i, item) in list.iter().enumerate() {
        s.step()?;
        if item.is_empty() && !(i == 0 && frame_id == b"TXXX") {
            continue;
        }
        let mut enc = encoding;
        if encoding == Enc::Utf16 {
            let bom = bytes::to_u16(bytes::mid(item, 0, 2), 0, true);
            if i == 0 {
                first_bom = bom;
            } else if bom != 0xfeff && bom != 0xfffe {
                if first_bom == 0xfeff {
                    enc = Enc::Utf16Be;
                } else if first_bom == 0xfffe {
                    enc = Enc::Utf16Le;
                }
            }
        }
        fields.push(TStr::from_bytes(item, enc));
    }
    Ok(fields)
}

/// `UserTextIdentificationFrame::checkFields`: a description and at least one value.
fn check_user_fields(fields: &mut Vec<TStr>) {
    if fields.len() <= 1 {
        let description = fields.first().cloned().unwrap_or_default();
        *fields = vec![description, TStr::new()];
    }
}

/// `updateGenre`: "(12)Genre" fields split into the code and the name; a code is kept when it
/// is RX, CR, or a number from 0 to 255 whose ID3v1 name is not the text after it.
fn update_genre(s: &Stream<'_>, fields: &[TStr]) -> Res<Vec<TStr>> {
    let open = u16::from(b'(');
    let close = TStr::lit(")");
    let mut out = Vec::new();
    for field in fields {
        let mut text = field.clone();
        loop {
            s.step()?;
            if text.is_empty() || text.0[0] != open {
                break;
            }
            let end = text.find(&close, 1);
            if end <= 0 {
                break;
            }
            let end = end as usize;
            let code = text.substr(1, end - 1);
            text = text.substr(end + 1, usize::MAX);
            let (number, ok) = code.to_int();
            if (ok && (0..=255).contains(&number) && id3v1::genre(number) != text)
                || code.eq_lit("RX")
                || code.eq_lit("CR")
            {
                out.push(code);
            }
        }
        if !text.is_empty() {
            out.push(text);
        }
    }
    Ok(out)
}

/// `CommentsFrame::parseFields` and `UnsynchronizedLyricsFrame::parseFields`: encoding,
/// language, then the description and text split at the first delimiter.
fn parse_language_text(s: &Stream<'_>, data: &[u8]) -> Res<(Vec<u8>, TStr, TStr)> {
    if data.len() < 5 {
        return Ok((Vec::new(), TStr::new(), TStr::new()));
    }
    let encoding = encoding_from_byte(data[0]);
    let language = bytes::mid(data, 1, 3).to_vec();
    let list = split(
        s,
        bytes::mid(data, 4, usize::MAX),
        text_delimiter(encoding),
        byte_align(encoding),
        2,
    )?;
    if list.len() == 2 {
        return Ok((
            language,
            TStr::from_bytes(&list[0], encoding),
            TStr::from_bytes(&list[1], encoding),
        ));
    }
    Ok((language, TStr::new(), TStr::new()))
}

/// Builds a `Body::Picture` frame directly from a small prefix of an uncompressed,
/// unencrypted, non-unsynchronised `APIC` or `PIC` frame payload so streaming ID3v2 scans can
/// seek past megabytes of embedded cover art.
pub(crate) fn create_picture_frame_from_prefix(header: FrameHeader, prefix: &[u8]) -> Frame {
    if header.frame_id == b"PIC" {
        let body = parse_picture_v22(prefix);
        let upgraded = FrameHeader {
            frame_id: b"APIC".to_vec(),
            frame_size: header.frame_size,
            version: 4,
            ..FrameHeader::default()
        };
        Frame {
            header: upgraded,
            body,
        }
    } else {
        let body = parse_picture(prefix);
        Frame { header, body }
    }
}

/// `AttachedPictureFrame::parseFields`.
fn parse_picture(data: &[u8]) -> Body {
    let mut mime_type = TStr::new();
    let mut description = TStr::new();
    if data.len() >= 5 {
        let encoding = encoding_from_byte(data[0]);
        let mut pos = 1;
        mime_type = read_string_field(data, Enc::Latin1, &mut pos);
        if u64::from(pos as u32) + 1 < data.len() as u64 {
            pos += 1;
            description = read_string_field(data, encoding, &mut pos);
        }
    }
    Body::Picture {
        mime_type,
        description,
    }
}

/// `AttachedPictureFrameV22::parseFields`: a three-letter image format for the MIME type.
fn parse_picture_v22(data: &[u8]) -> Body {
    let mut mime_type = TStr::new();
    let mut description = TStr::new();
    if data.len() >= 5 {
        let encoding = encoding_from_byte(data[0]);
        let format = TStr::from_bytes(bytes::mid(data, 1, 3), Enc::Latin1);
        let upper = format.upper();
        mime_type = if upper.eq_lit("JPG") {
            TStr::lit("image/jpeg")
        } else if upper.eq_lit("PNG") {
            TStr::lit("image/png")
        } else {
            TStr::lit("image/").plus(&format)
        };
        let mut pos = 5;
        description = read_string_field(data, encoding, &mut pos);
    }
    Body::Picture {
        mime_type,
        description,
    }
}

/// `UniqueFileIdentifierFrame::parseFields`.
fn parse_unique_file_id(data: &[u8]) -> Body {
    let mut owner = TStr::new();
    let mut identifier = Vec::new();
    if !data.is_empty() {
        let mut pos = 0;
        owner = read_string_field(data, Enc::Latin1, &mut pos);
        identifier = bytes::mid(data, pos as u32 as usize, usize::MAX).to_vec();
    }
    Body::UniqueFileId { owner, identifier }
}

/// `GeneralEncapsulatedObjectFrame::parseFields`.
fn parse_object(data: &[u8]) -> Body {
    let mut mime_type = TStr::new();
    let mut file_name = TStr::new();
    let mut description = TStr::new();
    if data.len() >= 4 {
        let encoding = encoding_from_byte(data[0]);
        let mut pos = 1;
        mime_type = read_string_field(data, Enc::Latin1, &mut pos);
        file_name = read_string_field(data, encoding, &mut pos);
        description = read_string_field(data, encoding, &mut pos);
    }
    Body::Object {
        mime_type,
        file_name,
        description,
    }
}

/// `UserUrlLinkFrame(data, header)`: `UrlLinkFrame` first reads all the field data as the
/// URL, and that stays when the user frame's own parse returns early.
fn parse_user_url(data: &[u8]) -> Body {
    let mut url = TStr::from_bytes(data, Enc::Latin1);
    let mut description = TStr::new();
    if data.len() >= 2 {
        let encoding = encoding_from_byte(data[0]);
        let mut pos: i32 = 1;
        let found = if matches!(encoding, Enc::Latin1 | Enc::Utf8) {
            let offset = bytes::find(data, text_delimiter(encoding), 1, 1) as i32;
            if offset < pos {
                None
            } else {
                description = TStr::from_bytes(bytes::mid(data, 1, (offset - pos) as usize), encoding);
                pos = offset + 1;
                Some(())
            }
        } else {
            let rest = bytes::mid(data, 1, usize::MAX);
            let length = bytes::find(rest, text_delimiter(encoding), 0, 2) as i32;
            if length < 0 {
                None
            } else {
                description = TStr::from_bytes(bytes::mid(data, 1, length as usize), encoding);
                pos += length + 2;
                Some(())
            }
        };
        if found.is_some() {
            url = TStr::from_bytes(bytes::mid(data, pos as u32 as usize, usize::MAX), Enc::Latin1);
        }
    }
    Body::UserUrl { description, url }
}

/// `SynchronizedLyricsFrame::parseFields`: in UTF-16 the entries without a byte-order mark
/// take the description's.
fn parse_synched_lyrics(s: &Stream<'_>, data: &[u8]) -> Res<Body> {
    let end = data.len() as i32;
    let mut language = Vec::new();
    let mut timestamp_format = 0;
    let mut description = TStr::new();
    let mut entries = Vec::new();
    if end >= 7 {
        let encoding = encoding_from_byte(data[0]);
        language = bytes::mid(data, 1, 3).to_vec();
        timestamp_format = if data[4] <= 2 { data[4] } else { 0 };
        let mut pos: i32 = 6;
        description = read_string_field(data, encoding, &mut pos);
        if pos != 6 {
            let mut with_endianness = encoding;
            if encoding == Enc::Utf16 {
                let bom = bytes::to_u16(data, 6, true);
                if bom == 0xfffe {
                    with_endianness = Enc::Utf16Le;
                } else if bom == 0xfeff {
                    with_endianness = Enc::Utf16Be;
                }
            }
            while pos < end {
                s.step()?;
                let mut enc = encoding;
                if enc == Enc::Utf16 && pos + 1 < end {
                    let bom = bytes::to_u16(data, pos as usize, true);
                    if bom != 0xfffe && bom != 0xfeff {
                        enc = with_endianness;
                    }
                }
                let text = read_string_field(data, enc, &mut pos);
                if pos + 4 > end {
                    break;
                }
                let time = bytes::to_u32(data, pos as usize, true);
                pos += 4;
                entries.push(SynchedText { time, text });
            }
        }
    }
    Ok(Body::SynchedLyrics {
        language,
        timestamp_format,
        description,
        entries,
    })
}

/// `PopularimeterFrame::parseFields`.
fn parse_popularimeter(data: &[u8]) -> Body {
    let size = data.len() as i32;
    let mut pos = 0;
    let email = read_string_field(data, Enc::Latin1, &mut pos);
    let mut rating = 0;
    let mut counter = 0;
    if pos < size {
        rating = i32::from(data[pos as usize]);
        pos += 1;
        if pos < size {
            counter = bytes::to_u32(data, pos as usize, true);
        }
    }
    Body::Popularimeter {
        email,
        rating,
        counter,
    }
}

/// `PrivateFrame::parseFields`: the owner is the text before the first NUL.
fn parse_private(data: &[u8]) -> Body {
    if data.len() < 2 {
        return Body::Private { owner: TStr::new() };
    }
    let end = bytes::find(data, &[0], 0, 1) as i32;
    Body::Private {
        owner: TStr::from_bytes(bytes::mid(data, 0, end as u32 as usize), Enc::Latin1),
    }
}

/// `OwnershipFrame::parseFields`.
fn parse_ownership(data: &[u8]) -> Body {
    let mut price_paid = TStr::new();
    let mut date_purchased = TStr::new();
    let mut seller = TStr::new();
    if !data.is_empty() {
        let encoding = encoding_from_byte(data[0]);
        let mut pos: i32 = 1;
        price_paid = read_string_field(data, Enc::Latin1, &mut pos);
        if size32(data).wrapping_sub(pos as u32) >= 8 {
            date_purchased = TStr::from_bytes(bytes::mid(data, pos as usize, 8), Enc::Latin1);
            pos += 8;
            seller = TStr::from_bytes(bytes::mid(data, pos as usize, usize::MAX), encoding);
        }
    }
    Body::Ownership {
        price_paid,
        date_purchased,
        seller,
    }
}

/// The embedded frames of a CHAP or CTOC frame from `pos`: each must parse, be longer than
/// 0 bytes and not be an unknown frame; frames are stepped over by their size plus the size
/// of the enclosing frame's header.
fn embedded_frames(
    s: &Stream<'_>,
    data: &[u8],
    pos: i32,
    header: &FrameHeader,
    tag: &Id3v2Header,
    depth: u32,
) -> Res<Vec<Vec<u8>>> {
    let mut ids = Vec::new();
    let size = size32(data).wrapping_sub(pos as u32);
    let header_size = header.size();
    if size < header_size {
        return Ok(ids);
    }
    let mut embedded_pos: u32 = 0;
    while embedded_pos < size - header_size {
        s.step()?;
        let at = (pos as u32).wrapping_add(embedded_pos) as usize;
        let Some(frame) = create_embedded(s, bytes::mid(data, at, usize::MAX), tag, depth)? else {
            break;
        };
        if frame.header.frame_size == 0 || matches!(frame.body, Body::Unknown { .. }) {
            break;
        }
        embedded_pos = embedded_pos
            .wrapping_add(frame.header.frame_size)
            .wrapping_add(header_size);
        ids.push(frame.header.frame_id);
    }
    Ok(ids)
}

/// `ChapterFrame::parseFields`.
fn parse_chapter(
    s: &Stream<'_>,
    data: &[u8],
    header: &FrameHeader,
    tag: &Id3v2Header,
    depth: u32,
) -> Res<Body> {
    if data.len() < 18 {
        return Ok(Body::Chapter {
            element_id: Vec::new(),
            start_time: 0,
            end_time: 0,
            start_offset: 0,
            end_offset: 0,
            embedded: Vec::new(),
        });
    }
    let mut pos: i32 = 0;
    let id = read_string_field(data, Enc::Latin1, &mut pos).latin1_bytes();
    let mut number = || {
        let value = bytes::to_u32(data, pos as u32 as usize, true);
        pos += 4;
        value
    };
    let (start, end, start_offset, end_offset) = (number(), number(), number(), number());
    let embedded = embedded_frames(s, data, pos, header, tag, depth)?;
    Ok(Body::Chapter {
        element_id: id,
        start_time: start,
        end_time: end,
        start_offset,
        end_offset,
        embedded,
    })
}

/// `TableOfContentsFrame::parseFields`.
fn parse_table_of_contents(
    s: &Stream<'_>,
    data: &[u8],
    header: &FrameHeader,
    tag: &Id3v2Header,
    depth: u32,
) -> Res<Body> {
    if data.len() < 6 {
        return Ok(Body::TableOfContents {
            element_id: Vec::new(),
            top_level: false,
            ordered: false,
            children: Vec::new(),
            embedded: Vec::new(),
        });
    }
    let mut pos: i32 = 0;
    let element_id = read_string_field(data, Enc::Latin1, &mut pos).latin1_bytes();
    let flags = bytes::at(data, pos as u32 as usize);
    let top_level = flags & 2 != 0;
    let ordered = flags & 1 != 0;
    pos += 1;
    let entry_count = bytes::at(data, pos as u32 as usize);
    pos += 1;
    let mut children = Vec::new();
    for _ in 0..entry_count {
        s.step()?;
        children.push(read_string_field(data, Enc::Latin1, &mut pos).latin1_bytes());
    }
    let embedded = embedded_frames(s, data, pos, header, tag, depth)?;
    Ok(Body::TableOfContents {
        element_id,
        top_level,
        ordered,
        children,
        embedded,
    })
}

/// `Frame::frameIDToKey`'s table.
const FRAME_KEYS: [(&[u8], &str); 62] = [
    (b"TALB", "ALBUM"),
    (b"TBPM", "BPM"),
    (b"TCOM", "COMPOSER"),
    (b"TCON", "GENRE"),
    (b"TCOP", "COPYRIGHT"),
    (b"TDEN", "ENCODINGTIME"),
    (b"TDLY", "PLAYLISTDELAY"),
    (b"TDOR", "ORIGINALDATE"),
    (b"TDRC", "DATE"),
    (b"TDRL", "RELEASEDATE"),
    (b"TDTG", "TAGGINGDATE"),
    (b"TENC", "ENCODEDBY"),
    (b"TEXT", "LYRICIST"),
    (b"TFLT", "FILETYPE"),
    (b"TIT1", "WORK"),
    (b"TIT2", "TITLE"),
    (b"TIT3", "SUBTITLE"),
    (b"TKEY", "INITIALKEY"),
    (b"TLAN", "LANGUAGE"),
    (b"TLEN", "LENGTH"),
    (b"TMED", "MEDIA"),
    (b"TMOO", "MOOD"),
    (b"TOAL", "ORIGINALALBUM"),
    (b"TOFN", "ORIGINALFILENAME"),
    (b"TOLY", "ORIGINALLYRICIST"),
    (b"TOPE", "ORIGINALARTIST"),
    (b"TOWN", "OWNER"),
    (b"TPE1", "ARTIST"),
    (b"TPE2", "ALBUMARTIST"),
    (b"TPE3", "CONDUCTOR"),
    (b"TPE4", "REMIXER"),
    (b"TPOS", "DISCNUMBER"),
    (b"TPRO", "PRODUCEDNOTICE"),
    (b"TPUB", "LABEL"),
    (b"TRCK", "TRACKNUMBER"),
    (b"TRSN", "RADIOSTATION"),
    (b"TRSO", "RADIOSTATIONOWNER"),
    (b"TSOA", "ALBUMSORT"),
    (b"TSOC", "COMPOSERSORT"),
    (b"TSOP", "ARTISTSORT"),
    (b"TSOT", "TITLESORT"),
    (b"TSO2", "ALBUMARTISTSORT"),
    (b"TSRC", "ISRC"),
    (b"TSSE", "ENCODING"),
    (b"TSST", "DISCSUBTITLE"),
    (b"WCOP", "COPYRIGHTURL"),
    (b"WOAF", "FILEWEBPAGE"),
    (b"WOAR", "ARTISTWEBPAGE"),
    (b"WOAS", "AUDIOSOURCEWEBPAGE"),
    (b"WORS", "RADIOSTATIONWEBPAGE"),
    (b"WPAY", "PAYMENTWEBPAGE"),
    (b"WPUB", "PUBLISHERWEBPAGE"),
    (b"COMM", "COMMENT"),
    (b"PCST", "PODCAST"),
    (b"TCAT", "PODCASTCATEGORY"),
    (b"TDES", "PODCASTDESC"),
    (b"TGID", "PODCASTID"),
    (b"WFED", "PODCASTURL"),
    (b"MVNM", "MOVEMENTNAME"),
    (b"MVIN", "MOVEMENTNUMBER"),
    (b"GRP1", "GROUPING"),
    (b"TCMP", "COMPILATION"),
];

/// `Frame::frameIDToKey`: TRDA, TDAT, TYER and TIME read as TDRC.
fn frame_id_to_key(id: &[u8]) -> TStr {
    let id = if [&b"TRDA"[..], b"TDAT", b"TYER", b"TIME"].contains(&id) {
        &b"TDRC"[..]
    } else {
        id
    };
    FRAME_KEYS
        .iter()
        .find(|(from, _)| *from == id)
        .map_or_else(TStr::new, |(_, to)| TStr::lit(to))
}

/// `TextIdentificationFrame`'s involved-people roles and their property keys.
const INVOLVED_PEOPLE: [(&str, &str); 5] = [
    ("ARRANGER", "ARRANGER"),
    ("ENGINEER", "ENGINEER"),
    ("PRODUCER", "PRODUCER"),
    ("DJ-MIX", "DJMIXER"),
    ("MIX", "MIXER"),
];

/// The roles `rebuildAggregateFrames` keeps in TIPL.
pub(crate) fn is_involved_role(role: &TStr) -> bool {
    INVOLVED_PEOPLE.iter().any(|(r, _)| role.eq_lit(r))
}

/// `UserTextIdentificationFrame`'s descriptions and their property keys.
const TXXX_KEYS: [(&str, &str); 12] = [
    ("MUSICBRAINZ ALBUM ID", "MUSICBRAINZ_ALBUMID"),
    ("MUSICBRAINZ ARTIST ID", "MUSICBRAINZ_ARTISTID"),
    ("MUSICBRAINZ ALBUM ARTIST ID", "MUSICBRAINZ_ALBUMARTISTID"),
    ("MUSICBRAINZ ALBUM RELEASE COUNTRY", "RELEASECOUNTRY"),
    ("MUSICBRAINZ ALBUM STATUS", "RELEASESTATUS"),
    ("MUSICBRAINZ ALBUM TYPE", "RELEASETYPE"),
    ("MUSICBRAINZ RELEASE GROUP ID", "MUSICBRAINZ_RELEASEGROUPID"),
    ("MUSICBRAINZ RELEASE TRACK ID", "MUSICBRAINZ_RELEASETRACKID"),
    ("MUSICBRAINZ WORK ID", "MUSICBRAINZ_WORKID"),
    ("ACOUSTID ID", "ACOUSTID_ID"),
    ("ACOUSTID FINGERPRINT", "ACOUSTID_FINGERPRINT"),
    ("MUSICIP PUID", "MUSICIP_PUID"),
];

/// `UserTextIdentificationFrame::txxxToKey`.
fn txxx_to_key(description: &TStr) -> TStr {
    let upper = description.upper();
    TXXX_KEYS
        .iter()
        .find(|(from, _)| upper.eq_lit(from))
        .map_or(upper, |(_, to)| TStr::lit(to))
}

/// `"[" + description + "] " + rest`.
fn bracketed(description: &TStr, rest: &TStr) -> TStr {
    TStr::lit("[").plus(description).plus_lit("] ").plus(rest)
}

/// `String::number(int)` of an unsigned number, as TagLib passes them.
fn number(n: u32) -> TStr {
    TStr::number(i64::from(n as i32))
}

/// The frame IDs of embedded frames as `toString()` lists them.
fn sub_frames(ids: &[Vec<u8>]) -> TStr {
    let names: Vec<TStr> = ids.iter().map(|id| TStr::from_bytes(id, Enc::Latin1)).collect();
    TStr::lit(", sub-frames: [ ")
        .plus(&join(&names, ", "))
        .plus_lit(" ]")
}

impl Frame {
    pub(crate) fn frame_id(&self) -> &[u8] {
        &self.header.frame_id
    }

    /// The frame type's `toString()`.
    pub(crate) fn to_tstring(&self) -> TStr {
        match &self.body {
            Body::Text { fields, .. } => join(fields, " "),
            Body::UserText { fields } => {
                let rest = if fields.is_empty() {
                    TStr::new()
                } else {
                    join(&fields[1..], " ")
                };
                bracketed(fields.first().unwrap_or(&TStr::new()), &rest)
            }
            Body::Comments { text, .. } | Body::Lyrics { text, .. } => text.clone(),
            Body::SynchedLyrics { description, .. } => description.clone(),
            Body::Picture {
                mime_type,
                description,
            } => {
                let s = TStr::lit("[").plus(mime_type).plus_lit("]");
                if description.is_empty() {
                    s
                } else {
                    description.plus_lit(" ").plus(&s)
                }
            }
            Body::RelativeVolume { identification } => identification.clone(),
            Body::Object {
                mime_type,
                file_name,
                description,
            } => {
                let mut text = TStr::lit("[").plus(mime_type).plus_lit("]");
                if !file_name.is_empty() {
                    text = text.plus_lit(" ").plus(file_name);
                }
                if !description.is_empty() {
                    text = text.plus_lit(" \"").plus(description).plus_lit("\"");
                }
                text
            }
            Body::Url { url } => url.clone(),
            Body::UserUrl { description, url } => bracketed(description, url),
            Body::Popularimeter {
                email,
                rating,
                counter,
            } => email
                .plus_lit(" rating=")
                .plus(&TStr::number(i64::from(*rating)))
                .plus_lit(" counter=")
                .plus(&number(*counter)),
            Body::Private { owner } => owner.clone(),
            Body::Ownership {
                price_paid,
                date_purchased,
                seller,
            } => TStr::lit("pricePaid=")
                .plus(price_paid)
                .plus_lit(" datePurchased=")
                .plus(date_purchased)
                .plus_lit(" seller=")
                .plus(seller),
            Body::Chapter {
                element_id,
                start_time,
                end_time,
                start_offset,
                end_offset,
                embedded,
            } => {
                let mut text = TStr::from_bytes(element_id, Enc::Latin1)
                    .plus_lit(": start time: ")
                    .plus(&number(*start_time))
                    .plus_lit(", end time: ")
                    .plus(&number(*end_time));
                if *start_offset != u32::MAX {
                    text = text.plus_lit(", start offset: ").plus(&number(*start_offset));
                }
                if *end_offset != u32::MAX {
                    text = text.plus_lit(", end offset: ").plus(&number(*end_offset));
                }
                if !embedded.is_empty() {
                    text = text.plus(&sub_frames(embedded));
                }
                text
            }
            Body::TableOfContents {
                element_id,
                top_level,
                ordered,
                children,
                embedded,
            } => {
                let flag = |b: bool| if b { "true" } else { "false" };
                let mut text = TStr::from_bytes(element_id, Enc::Latin1)
                    .plus_lit(": top level: ")
                    .plus_lit(flag(*top_level))
                    .plus_lit(", ordered: ")
                    .plus_lit(flag(*ordered));
                if !children.is_empty() {
                    let joined = children.join(&b", "[..]);
                    text = text
                        .plus_lit(", chapters: [ ")
                        .plus(&TStr::from_bytes(&joined, Enc::Latin1))
                        .plus_lit(" ]");
                }
                if !embedded.is_empty() {
                    text = text.plus(&sub_frames(embedded));
                }
                text
            }
            Body::UniqueFileId { .. } | Body::EventTiming | Body::Podcast | Body::Unknown { .. } => {
                TStr::new()
            }
        }
    }

    /// The frame type's `toStringList()`.
    pub(crate) fn to_string_list(&self) -> Vec<TStr> {
        match &self.body {
            Body::Text { fields, .. } | Body::UserText { fields } => fields.clone(),
            Body::Picture {
                mime_type,
                description,
            } => vec![description.clone(), mime_type.clone()],
            Body::Popularimeter {
                email,
                rating,
                counter,
            } => {
                vec![email.clone(), TStr::number(i64::from(*rating)), number(*counter)]
            }
            Body::Object {
                mime_type,
                file_name,
                description,
            } => {
                vec![description.clone(), file_name.clone(), mime_type.clone()]
            }
            Body::Ownership {
                price_paid,
                date_purchased,
                seller,
            } => {
                vec![price_paid.clone(), date_purchased.clone(), seller.clone()]
            }
            _ => vec![self.to_tstring()],
        }
    }

    /// The frame type's `asProperties()`, without the unsupported-data list (nothing reads it).
    pub(crate) fn as_properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        let id = self.frame_id();
        match &self.body {
            Body::Text { fields, .. } => {
                if id == b"TIPL" {
                    return involved_people_properties(fields);
                }
                if id == b"TMCL" {
                    return musician_credits_properties(fields);
                }
                let key = frame_id_to_key(id);
                if key.is_empty() {
                    return map;
                }
                let mut values = fields.clone();
                if key.eq_lit("GENRE") {
                    for value in &mut values {
                        let (n, ok) = value.to_int();
                        if ok {
                            *value = id3v1::genre(n);
                        }
                    }
                } else if key.eq_lit("DATE") {
                    let t = TStr::lit("T");
                    for value in &mut values {
                        let at = value.find(&t, 0);
                        if at != -1 {
                            value.0[at as usize] = u16::from(b' ');
                        }
                    }
                }
                map.insert(&key, values);
            }
            Body::UserText { fields } => {
                let key = txxx_to_key(fields.first().unwrap_or(&TStr::new()));
                for value in fields.iter().skip(1) {
                    map.insert(&key, vec![value.clone()]);
                }
            }
            Body::Comments { description, text } => keyed(&mut map, "COMMENT", description, text),
            Body::Lyrics {
                description, text, ..
            } => keyed(&mut map, "LYRICS", description, text),
            Body::Url { url } => {
                let key = frame_id_to_key(id);
                if !key.is_empty() {
                    map.insert(&key, vec![url.clone()]);
                }
            }
            Body::UserUrl { description, url } => keyed(&mut map, "URL", description, url),
            Body::UniqueFileId { owner, identifier } => {
                if owner.eq_lit("http://musicbrainz.org") {
                    map.insert(
                        &TStr::lit("MUSICBRAINZ_TRACKID"),
                        vec![TStr::from_bytes(identifier, Enc::Latin1)],
                    );
                }
            }
            Body::Podcast => map.insert(&TStr::lit("PODCAST"), Vec::new()),
            _ => {}
        }
        map
    }
}

/// COMMENT, LYRICS and URL: the bare key for an empty description or one equal to the key,
/// else `KEY:DESCRIPTION` in upper case.
fn keyed(map: &mut PropertyMap, base: &str, description: &TStr, value: &TStr) {
    let key = description.upper();
    if key.is_empty() || key.eq_lit(base) {
        map.insert(&TStr::lit(base), vec![value.clone()]);
    } else {
        map.insert(&TStr::lit(base).plus_lit(":").plus(&key), vec![value.clone()]);
    }
}

/// `makeTIPLProperties`: role and names pairs; any role outside the table leaves no property.
fn involved_people_properties(fields: &[TStr]) -> PropertyMap {
    let mut map = PropertyMap::new();
    if !fields.len().is_multiple_of(2) {
        return map;
    }
    let comma = TStr::lit(",");
    for pair in fields.chunks(2) {
        let role = pair[0].upper();
        match INVOLVED_PEOPLE.iter().find(|(r, _)| role.eq_lit(r)) {
            Some((_, key)) => map.insert(&TStr::lit(key), pair[1].split(&comma)),
            None => return PropertyMap::new(),
        }
    }
    map
}

/// `makeTMCLProperties`: `PERFORMER:INSTRUMENT` for each instrument and names pair.
fn musician_credits_properties(fields: &[TStr]) -> PropertyMap {
    let mut map = PropertyMap::new();
    if !fields.len().is_multiple_of(2) {
        return map;
    }
    let comma = TStr::lit(",");
    for pair in fields.chunks(2) {
        let instrument = pair[0].upper();
        if instrument.is_empty() {
            return PropertyMap::new();
        }
        map.insert(&TStr::lit("PERFORMER:").plus(&instrument), pair[1].split(&comma));
    }
    map
}
