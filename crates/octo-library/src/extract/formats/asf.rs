//! TagLib's ASF reader: the header object at the stream's position and the objects inside it
//! (file and stream properties, content description, extended content description, the header
//! extension with its metadata and metadata library objects), the ASF tag they fill, and
//! go-taglib's raw rows of that tag.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::bytes;
use super::property_map::PropertyMap;
use super::stream::{From, Res, Stream};
use super::tagutils;
use super::tstring::{Enc, TStr};
use super::{Audio, Opened};
use crate::extract::TaglibFormat;

const HEADER_GUID: &[u8] = b"\x30\x26\xB2\x75\x8E\x66\xCF\x11\xA6\xD9\x00\xAA\x00\x62\xCE\x6C";
const FILE_PROPERTIES_GUID: &[u8] = b"\xA1\xDC\xAB\x8C\x47\xA9\xCF\x11\x8E\xE4\x00\xC0\x0C\x20\x53\x65";
const STREAM_PROPERTIES_GUID: &[u8] = b"\x91\x07\xDC\xB7\xB7\xA9\xCF\x11\x8E\xE6\x00\xC0\x0C\x20\x53\x65";
const CONTENT_DESCRIPTION_GUID: &[u8] = b"\x33\x26\xB2\x75\x8E\x66\xCF\x11\xA6\xD9\x00\xAA\x00\x62\xCE\x6C";
const EXTENDED_CONTENT_DESCRIPTION_GUID: &[u8] =
    b"\x40\xA4\xD0\xD2\x07\xE3\xD2\x11\x97\xF0\x00\xA0\xC9\x5E\xA8\x50";
const HEADER_EXTENSION_GUID: &[u8] = b"\xb5\x03\xbf_.\xa9\xcf\x11\x8e\xe3\x00\xc0\x0c Se";
const METADATA_GUID: &[u8] = b"\xEA\xCB\xF8\xC5\xAF[wH\x84g\xAA\x8CD\xFAL\xCA";
const METADATA_LIBRARY_GUID: &[u8] = b"\x94\x1c#D\x98\x94\xd1I\xa1A\x1d\x13NEpT";

/// `MAX_ASF_HEADER_OBJECT_COUNT` and `MAX_ASF_HEADER_EXTENSION_OBJECT_COUNT`.
const MAX_OBJECT_COUNT: u32 = 50000;

/// `ASF::Attribute::AttributeTypes`.
const UNICODE_TYPE: u16 = 0;
const BYTES_TYPE: u16 = 1;
const BOOL_TYPE: u16 = 2;
const DWORD_TYPE: u16 = 3;
const QWORD_TYPE: u16 = 4;
const WORD_TYPE: u16 = 5;
const GUID_TYPE: u16 = 6;

/// `ASF::Attribute` as parsed: its type, its text (Unicode attributes), its number (word,
/// bool, dword and qword attributes) and its bytes (GUID attributes).
struct Attribute {
    kind: u16,
    text: TStr,
    number: u64,
    guid: Vec<u8>,
}

/// `ASF::Tag`.
#[derive(Default)]
struct AsfTag {
    title: TStr,
    artist: TStr,
    copyright: TStr,
    comment: TStr,
    rating: TStr,
    attributes: BTreeMap<TStr, Vec<Attribute>>,
}

/// The file as `ASF::File::read` leaves it.
struct AsfFile {
    valid: bool,
    tag: AsfTag,
    audio: Audio,
}

/// `readWORD`: the number, and whether two bytes were there.
fn read_word(s: &mut Stream<'_>) -> Res<(u16, bool)> {
    let v = s.read_block(2)?;
    if v.len() != 2 {
        return Ok((0, false));
    }
    Ok((bytes::to_u16(&v, 0, false), true))
}

/// `readDWORD`.
fn read_dword(s: &mut Stream<'_>) -> Res<(u32, bool)> {
    let v = s.read_block(4)?;
    if v.len() != 4 {
        return Ok((0, false));
    }
    Ok((bytes::to_u32(&v, 0, false), true))
}

/// `readQWORD`.
fn read_qword(s: &mut Stream<'_>) -> Res<(i64, bool)> {
    let v = s.read_block(8)?;
    if v.len() != 8 {
        return Ok((0, false));
    }
    Ok((bytes::to_i64(&v, 0, false), true))
}

/// `readString`: UTF-16LE text with its trailing NUL pairs dropped.
fn read_string(s: &mut Stream<'_>, length: usize) -> Res<TStr> {
    let mut data = s.read_block(length)?;
    let mut size = data.len();
    while size >= 2 {
        if data[size - 1] != 0 || data[size - 2] != 0 {
            break;
        }
        size -= 2;
    }
    data.truncate(size);
    Ok(TStr::from_bytes(&data, Enc::Utf16Le))
}

/// `ASF::Attribute::parse`: the attribute's name (empty for an unknown type, which drops the
/// attribute) and the attribute. `kind` 0 is the extended content description, 1 the metadata
/// object and 2 the metadata library object.
fn parse_attribute(s: &mut Stream<'_>, kind: u32) -> Res<(TStr, Attribute)> {
    let name;
    let data_type;
    let size: u32;
    if kind == 0 {
        let name_length = read_word(s)?.0;
        name = read_string(s, usize::from(name_length))?;
        data_type = read_word(s)?.0;
        size = u32::from(read_word(s)?.0);
    } else {
        read_word(s)?;
        read_word(s)?;
        let name_length = read_word(s)?.0;
        data_type = read_word(s)?.0;
        size = read_dword(s)?.0;
        name = read_string(s, usize::from(name_length))?;
    }

    let mut attribute = Attribute {
        kind: data_type,
        text: TStr::new(),
        number: 0,
        guid: Vec::new(),
    };
    match data_type {
        WORD_TYPE => attribute.number = u64::from(read_word(s)?.0),
        BOOL_TYPE => {
            attribute.number = if kind == 0 {
                u64::from(read_dword(s)?.0 != 0)
            } else {
                u64::from(read_word(s)?.0 != 0)
            };
        }
        DWORD_TYPE => attribute.number = u64::from(read_dword(s)?.0),
        QWORD_TYPE => attribute.number = read_qword(s)?.0 as u64,
        UNICODE_TYPE => attribute.text = read_string(s, size as usize)?,
        BYTES_TYPE => {
            s.read_block(size as usize)?;
        }
        GUID_TYPE => attribute.guid = s.read_block(size as usize)?,
        _ => return Ok((TStr::new(), attribute)),
    }
    Ok((name, attribute))
}

/// `attributeDataFits`: where the object's data ends, when it fits the file.
fn attribute_data_end(s: &Stream<'_>, size: i64) -> Option<i64> {
    if size < 26 {
        return None;
    }
    let position = s.tell();
    let file_length = s.length();
    let data_size = size - 24;
    if position < 0 || position > file_length || data_size > file_length - position {
        return None;
    }
    Some(position + data_size)
}

/// `BaseObject::parse`: the object's data, read only when its size is above 24 and within the
/// file length.
fn read_object_data(s: &mut Stream<'_>, size: i64) -> Res<Vec<u8>> {
    if size > 24 && size <= s.length() {
        return s.read_block((size - 24) as u32 as usize);
    }
    Ok(Vec::new())
}

impl AsfTag {
    /// `addAttribute`.
    fn add_attribute(&mut self, name: TStr, attribute: Attribute) {
        self.attributes.entry(name).or_default().push(attribute);
    }

    /// `ASF::Tag::properties`.
    fn properties(&self) -> PropertyMap {
        let mut map = PropertyMap::new();
        for (key, value) in [
            ("TITLE", &self.title),
            ("ARTIST", &self.artist),
            ("COPYRIGHT", &self.copyright),
            ("COMMENT", &self.comment),
        ] {
            if !value.is_empty() {
                map.replace(&TStr::lit(key), vec![value.clone()]);
            }
        }
        // The values each translated key already holds; none of these keys is one of the four
        // above, so each starts empty.
        let mut held: HashMap<&'static str, HashSet<TStr>> = HashMap::new();
        for (name, attributes) in &self.attributes {
            let Some(key) = translate_key(name) else {
                continue;
            };
            let values = held.entry(key).or_default();
            let key = TStr::lit(key);
            for attribute in attributes {
                let value = attribute_to_string(attribute);
                if values.insert(value.clone()) {
                    map.insert(&key, vec![value]);
                }
            }
        }
        map
    }

    /// go-taglib's `read_asf_attributes_from_tag`: the five content description fields that
    /// are set, then every attribute in name order.
    fn raw_rows(&self) -> Vec<TStr> {
        let mut rows = Vec::new();
        for (name, value) in [
            ("Title\t", &self.title),
            ("Author\t", &self.artist),
            ("Copyright\t", &self.copyright),
            ("Description\t", &self.comment),
            ("Rating\t", &self.rating),
        ] {
            if !value.is_empty() {
                rows.push(TStr::lit(name).plus(value));
            }
        }
        for (name, attributes) in &self.attributes {
            for attribute in attributes {
                let value = match attribute.kind {
                    UNICODE_TYPE => attribute.text.clone(),
                    BOOL_TYPE => TStr::lit(if attribute.number != 0 { "1" } else { "0" }),
                    DWORD_TYPE => TStr::number(i64::from(attribute.number as u32 as i32)),
                    QWORD_TYPE => TStr::number(i64::from(attribute.number as i32)),
                    WORD_TYPE => TStr::number(i64::from(attribute.number as u16)),
                    _ => TStr::new(),
                };
                rows.push(name.plus_lit("\t").plus(&value));
            }
        }
        rows
    }
}

/// `keyTranslation`.
const KEY_TRANSLATION: &[(&str, &str)] = &[
    ("WM/AlbumTitle", "ALBUM"),
    ("WM/AlbumArtist", "ALBUMARTIST"),
    ("WM/AuthorURL", "ARTISTWEBPAGE"),
    ("WM/Composer", "COMPOSER"),
    ("WM/Writer", "LYRICIST"),
    ("WM/Conductor", "CONDUCTOR"),
    ("WM/ModifiedBy", "REMIXER"),
    ("WM/Year", "DATE"),
    ("WM/OriginalAlbumTitle", "ORIGINALALBUM"),
    ("WM/OriginalArtist", "ORIGINALARTIST"),
    ("WM/OriginalFilename", "ORIGINALFILENAME"),
    ("WM/OriginalLyricist", "ORIGINALLYRICIST"),
    ("WM/OriginalReleaseYear", "ORIGINALDATE"),
    ("WM/Producer", "PRODUCER"),
    ("WM/ContentGroupDescription", "WORK"),
    ("WM/SubTitle", "SUBTITLE"),
    ("WM/SetSubTitle", "DISCSUBTITLE"),
    ("WM/TrackNumber", "TRACKNUMBER"),
    ("WM/PartOfSet", "DISCNUMBER"),
    ("WM/Genre", "GENRE"),
    ("WM/BeatsPerMinute", "BPM"),
    ("WM/Mood", "MOOD"),
    ("WM/InitialKey", "INITIALKEY"),
    ("WM/ISRC", "ISRC"),
    ("WM/Lyrics", "LYRICS"),
    ("WM/Media", "MEDIA"),
    ("WM/Publisher", "LABEL"),
    ("WM/CatalogNo", "CATALOGNUMBER"),
    ("WM/Barcode", "BARCODE"),
    ("WM/EncodedBy", "ENCODEDBY"),
    ("WM/EncodingSettings", "ENCODING"),
    ("WM/EncodingTime", "ENCODINGTIME"),
    ("WM/AudioFileURL", "FILEWEBPAGE"),
    ("WM/AlbumSortOrder", "ALBUMSORT"),
    ("WM/AlbumArtistSortOrder", "ALBUMARTISTSORT"),
    ("WM/ArtistSortOrder", "ARTISTSORT"),
    ("WM/TitleSortOrder", "TITLESORT"),
    ("WM/Script", "SCRIPT"),
    ("WM/Language", "LANGUAGE"),
    ("WM/ARTISTS", "ARTISTS"),
    ("ASIN", "ASIN"),
    ("MusicBrainz/Track Id", "MUSICBRAINZ_TRACKID"),
    ("MusicBrainz/Artist Id", "MUSICBRAINZ_ARTISTID"),
    ("MusicBrainz/Album Id", "MUSICBRAINZ_ALBUMID"),
    ("MusicBrainz/Album Artist Id", "MUSICBRAINZ_ALBUMARTISTID"),
    ("MusicBrainz/Album Release Country", "RELEASECOUNTRY"),
    ("MusicBrainz/Album Status", "RELEASESTATUS"),
    ("MusicBrainz/Album Type", "RELEASETYPE"),
    ("MusicBrainz/Release Group Id", "MUSICBRAINZ_RELEASEGROUPID"),
    ("MusicBrainz/Release Track Id", "MUSICBRAINZ_RELEASETRACKID"),
    ("MusicBrainz/Work Id", "MUSICBRAINZ_WORKID"),
    ("MusicIP/PUID", "MUSICIP_PUID"),
    ("Acoustid/Id", "ACOUSTID_ID"),
    ("Acoustid/Fingerprint", "ACOUSTID_FINGERPRINT"),
    ("replaygain_track_gain", "REPLAYGAIN_TRACK_GAIN"),
    ("replaygain_track_peak", "REPLAYGAIN_TRACK_PEAK"),
    ("replaygain_album_gain", "REPLAYGAIN_ALBUM_GAIN"),
    ("replaygain_album_peak", "REPLAYGAIN_ALBUM_PEAK"),
    ("WM/MediaClassPrimaryID", "MEDIACLASSPRIMARYID"),
    ("WM/MediaClassSecondaryID", "MEDIACLASSSECONDARYID"),
    ("WM/WMCollectionGroupID", "COLLECTIONGROUPID"),
    ("WM/WMCollectionID", "COLLECTIONID"),
    ("WM/WMContentID", "CONTENTID"),
    ("WM/ContentDistributor", "CONTENTDISTRIBUTOR"),
    ("WM/ParentalRating", "PARENTALRATING"),
    ("WM/Period", "PERIOD"),
    ("WM/PromotionURL", "PROMOTIONURL"),
    ("WM/ToolName", "TOOLNAME"),
    ("WM/ToolVersion", "TOOLVERSION"),
    ("WM/Provider", "PROVIDER"),
    ("WM/UniqueFileIdentifier", "UNIQUEFILEIDENTIFIER"),
    ("WMFSDKVersion", "WMFSDKVERSION"),
    ("WMFSDKNeeded", "WMFSDKNEEDED"),
    ("DeviceConformanceTemplate", "DEVICECONFORMANCETEMPLATE"),
    ("MediaFoundationVersion", "MEDIAFOUNDATIONVERSION"),
    ("IsVBR", "ISVBR"),
    ("PeakValue", "PEAKVALUE"),
    ("AverageLevel", "AVERAGELEVEL"),
];

/// `translateKey`: the property key for an attribute name, matched without ASCII case.
fn translate_key(name: &TStr) -> Option<&'static str> {
    let upper = name.upper();
    KEY_TRANSLATION
        .iter()
        .find(|(known, _)| TStr::lit(known).upper() == upper)
        .map(|(_, key)| *key)
}

/// `attributeToString`: numbers in decimal, a 16-byte GUID in upper-case hex with dashes, any
/// other attribute's text (empty for bytes).
fn attribute_to_string(attribute: &Attribute) -> TStr {
    match attribute.kind {
        WORD_TYPE | DWORD_TYPE | QWORD_TYPE | BOOL_TYPE => TStr::number_u(attribute.number),
        GUID_TYPE => {
            if attribute.guid.len() != 16 {
                return TStr::new();
            }
            let hex = |d: u8| if d >= 10 { d - 10 + b'A' } else { d + b'0' };
            let mut text = Vec::with_capacity(36);
            for (i, c) in attribute.guid.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) {
                    text.push(b'-');
                }
                text.push(hex(c >> 4));
                text.push(hex(c & 0x0f));
            }
            TStr::latin1(&text)
        }
        _ => attribute.text.clone(),
    }
}

impl AsfFile {
    /// `ExtendedContentDescriptionObject`, `MetadataObject` and `MetadataLibraryObject::parse`.
    fn parse_attributes(&mut self, s: &mut Stream<'_>, size: i64, kind: u32) -> Res<()> {
        let Some(end) = attribute_data_end(s, size) else {
            self.valid = false;
            return Ok(());
        };
        let count = read_word(s)?.0;
        for _ in 0..count {
            if s.tell() >= end {
                self.valid = false;
                break;
            }
            let (name, attribute) = parse_attribute(s, kind)?;
            if !name.is_empty() {
                self.tag.add_attribute(name, attribute);
            }
            if s.tell() > end {
                self.valid = false;
                break;
            }
        }
        Ok(())
    }

    /// `HeaderExtensionObject::parse`.
    fn parse_header_extension(&mut self, s: &mut Stream<'_>, size: i64) -> Res<()> {
        if size < 46 {
            self.valid = false;
            return Ok(());
        }
        s.seek(18, From::Current);
        let (data_size, ok) = read_dword(s)?;
        let data_size = i64::from(data_size);
        if !ok || data_size > size - 46 {
            self.valid = false;
            return Ok(());
        }
        let mut data_position: i64 = 0;
        let mut object_count: u32 = 0;
        while data_position < data_size {
            if object_count >= MAX_OBJECT_COUNT {
                self.valid = false;
                break;
            }
            object_count += 1;
            let uid = s.read_block(16)?;
            if uid.len() != 16 {
                self.valid = false;
                break;
            }
            let (child_size, ok) = read_qword(s)?;
            if !ok || child_size < 24 || child_size > data_size - data_position {
                self.valid = false;
                break;
            }
            if uid == METADATA_GUID {
                self.parse_attributes(s, child_size, 1)?;
            } else if uid == METADATA_LIBRARY_GUID {
                self.parse_attributes(s, child_size, 2)?;
            } else {
                read_object_data(s, child_size)?;
            }
            data_position += child_size;
        }
        Ok(())
    }

    /// `ContentDescriptionObject::parse`: five lengths, then the five strings.
    fn parse_content_description(&mut self, s: &mut Stream<'_>) -> Res<()> {
        let mut lengths = [0u16; 5];
        for length in &mut lengths {
            *length = read_word(s)?.0;
        }
        self.tag.title = read_string(s, usize::from(lengths[0]))?;
        self.tag.artist = read_string(s, usize::from(lengths[1]))?;
        self.tag.copyright = read_string(s, usize::from(lengths[2]))?;
        self.tag.comment = read_string(s, usize::from(lengths[3]))?;
        self.tag.rating = read_string(s, usize::from(lengths[4]))?;
        Ok(())
    }

    /// `FilePropertiesObject::parse`: the length from the play duration less the preroll.
    fn parse_file_properties(&mut self, s: &mut Stream<'_>, size: i64) -> Res<()> {
        let data = read_object_data(s, size)?;
        if data.len() < 64 {
            return Ok(());
        }
        let duration = bytes::to_i64(&data, 40, false);
        let preroll = bytes::to_i64(&data, 56, false);
        let milliseconds = duration as f64 / 10000.0 - preroll as f64 + 0.5;
        if milliseconds > f64::from(i32::MIN) && milliseconds < f64::from(i32::MAX) {
            self.audio.length_ms = milliseconds as i32;
        }
        Ok(())
    }

    /// `StreamPropertiesObject::parse`: the audio format of the stream.
    fn parse_stream_properties(&mut self, s: &mut Stream<'_>, size: i64) -> Res<()> {
        let data = read_object_data(s, size)?;
        if data.len() < 70 {
            return Ok(());
        }
        let codec = match bytes::to_u16(&data, 54, false) {
            0x0160 => "WMA1",
            0x0161 => "WMA2",
            0x0162 => "WMA9Pro",
            0x0163 => "WMA9Lossless",
            _ => "",
        };
        self.audio.codec = TStr::lit(codec);
        self.audio.channels = i32::from(bytes::to_u16(&data, 56, false));
        self.audio.sample_rate = bytes::to_u32(&data, 58, false) as i32;
        self.audio.bitrate = (f64::from(bytes::to_u32(&data, 62, false)) * 8.0 / 1000.0 + 0.5) as i32;
        self.audio.bits_per_sample = i32::from(bytes::to_u16(&data, 68, false));
        Ok(())
    }
}

/// `ASF::File::isSupported`.
pub(crate) fn is_supported(s: &mut Stream<'_>) -> Res<bool> {
    let (id, _) = tagutils::read_header(s, 16, false)?;
    Ok(id == HEADER_GUID)
}

/// `ASF::File::read`: `None` when the header is broken or the file or stream properties
/// object is missing.
pub(crate) fn open(s: &mut Stream<'_>) -> Res<Option<Opened>> {
    if s.read_block(16)? != HEADER_GUID {
        return Ok(None);
    }
    let mut file = AsfFile {
        valid: true,
        tag: AsfTag::default(),
        audio: Audio {
            length_ms: 0,
            channels: 0,
            sample_rate: 0,
            bitrate: 0,
            bits_per_sample: 0,
            codec: TStr::new(),
            pictures: 0,
        },
    };
    if !read_qword(s)?.1 {
        return Ok(None);
    }
    let (object_count, ok) = read_dword(s)?;
    if !ok || object_count > MAX_OBJECT_COUNT {
        return Ok(None);
    }
    s.seek(2, From::Current);

    let mut has_file_properties = false;
    let mut has_stream_properties = false;
    for _ in 0..object_count {
        let guid = s.read_block(16)?;
        if guid.len() != 16 {
            file.valid = false;
            break;
        }
        let (size, ok) = read_qword(s)?;
        if !ok {
            file.valid = false;
            break;
        }
        if guid == FILE_PROPERTIES_GUID {
            has_file_properties = true;
            file.parse_file_properties(s, size)?;
        } else if guid == STREAM_PROPERTIES_GUID {
            has_stream_properties = true;
            file.parse_stream_properties(s, size)?;
        } else if guid == CONTENT_DESCRIPTION_GUID {
            file.parse_content_description(s)?;
        } else if guid == EXTENDED_CONTENT_DESCRIPTION_GUID {
            file.parse_attributes(s, size, 0)?;
        } else if guid == HEADER_EXTENSION_GUID {
            file.parse_header_extension(s, size)?;
        } else {
            read_object_data(s, size)?;
        }
    }

    if !file.valid || !has_file_properties || !has_stream_properties {
        return Ok(None);
    }
    let pictures = file
        .tag
        .attributes
        .get(&TStr::lit("WM/Picture"))
        .map_or(0, Vec::len);
    Ok(Some(Opened {
        format: TaglibFormat::Asf,
        tags: file.tag.properties().rows(),
        raw: Some(file.tag.raw_rows()),
        audio: Some(Audio {
            pictures,
            ..file.audio
        }),
    }))
}
