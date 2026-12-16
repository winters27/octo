//! The one writer of the rows Octo makes itself (songs, albums, playlists) in JSON and XML. A
//! field is left out exactly where Navidrome's own answer leaves it out: its `omitempty` flags,
//! field by field and format by format, copied from Navidrome's `responses.go`. A legacy client
//! (DSub) gets no OpenSubsonic fields and a minimal one (SubMusic) a song's `id`, `title` and
//! `isDir` only, as Navidrome's `helpers.go` gives them.
//!
//! Rows Navidrome made (library songs Octo passes on) keep every field they have; only a client's
//! shape changes them.

use octo_core::json::dom::Node;
use octo_core::soulseek::row_facts::ServeShape;
use serde_json::Value;

use super::{Fields, json_shape_to_xml, scalar};
use crate::xml::XElement;

/// Which of Navidrome's response types a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A song: a `Child` with `isDir` false.
    Song,
    /// An album as a `Child` with `isDir` true (getAlbumList, getMusicDirectory, search2, getStarred).
    AlbumChild,
    /// An album as an `AlbumID3` (getAlbum, getArtist, search3, getAlbumList2, getStarred2).
    AlbumId3,
    /// A playlist.
    Playlist,
}

/// The album type an answer lists its albums as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumShape {
    Child,
    Id3,
}

impl AlbumShape {
    pub fn kind(self) -> RowKind {
        match self {
            AlbumShape::Child => RowKind::AlbumChild,
            AlbumShape::Id3 => RowKind::AlbumId3,
        }
    }

    /// A search answer's album type by its element: search2's are `Child` rows.
    pub fn of_search(element: &str) -> AlbumShape {
        if element.eq_ignore_ascii_case("searchResult2") {
            AlbumShape::Child
        } else {
            AlbumShape::Id3
        }
    }

    /// A starred answer's album type by its element: getStarred's are `Child` rows.
    pub fn of_starred(element: &str) -> AlbumShape {
        if element.eq_ignore_ascii_case("starred2") {
            AlbumShape::Id3
        } else {
            AlbumShape::Child
        }
    }
}

/// How a field is written in XML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// A plain value: an attribute.
    Attr,
    /// A list of plain values: one text element each.
    Texts,
    /// A list of objects: one element each.
    Items,
    /// One object: one element, left out when none of its values is set.
    Object,
}

/// One field of a row type: how it is written, whether JSON and XML leave it out when it is
/// empty, and whether it is an OpenSubsonic field.
#[derive(Debug, Clone, Copy)]
struct Rule {
    name: &'static str,
    form: Form,
    json_omit: bool,
    xml_omit: bool,
    open_subsonic: bool,
}

const fn base(name: &'static str, json_omit: bool, xml_omit: bool) -> Rule {
    Rule {
        name,
        form: Form::Attr,
        json_omit,
        xml_omit,
        open_subsonic: false,
    }
}

const fn open(name: &'static str, form: Form, json_omit: bool, xml_omit: bool) -> Rule {
    Rule {
        name,
        form,
        json_omit,
        xml_omit,
        open_subsonic: true,
    }
}

/// Navidrome's `Child` and `OpenSubsonicChild`, for songs and albums listed as children.
const CHILD: &[Rule] = &[
    base("id", false, false),
    base("parent", true, true),
    base("isDir", false, false),
    base("title", false, false),
    base("name", true, true),
    base("album", true, true),
    base("artist", true, true),
    base("track", true, true),
    base("year", true, true),
    base("genre", true, true),
    base("coverArt", true, true),
    base("size", true, true),
    base("contentType", true, true),
    base("suffix", true, true),
    base("starred", true, true),
    base("transcodedContentType", true, true),
    base("transcodedSuffix", true, true),
    base("duration", true, true),
    base("bitRate", true, true),
    base("path", true, true),
    base("playCount", true, true),
    base("discNumber", true, true),
    base("created", true, true),
    base("albumId", true, true),
    base("artistId", true, true),
    base("type", true, true),
    base("userRating", true, true),
    base("averageRating", true, true),
    base("songCount", true, true),
    base("isVideo", true, true),
    base("bookmarkPosition", true, true),
    open("played", Form::Attr, true, true),
    open("bpm", Form::Attr, false, true),
    open("comment", Form::Attr, false, true),
    open("sortName", Form::Attr, false, true),
    open("mediaType", Form::Attr, false, true),
    open("musicBrainzId", Form::Attr, false, true),
    open("isrc", Form::Texts, false, true),
    open("genres", Form::Items, false, true),
    open("replayGain", Form::Object, false, true),
    open("channelCount", Form::Attr, false, true),
    open("samplingRate", Form::Attr, false, true),
    open("bitDepth", Form::Attr, false, true),
    open("moods", Form::Texts, false, true),
    open("artists", Form::Items, false, true),
    open("displayArtist", Form::Attr, false, true),
    open("albumArtists", Form::Items, false, true),
    open("displayAlbumArtist", Form::Attr, false, true),
    open("contributors", Form::Items, false, true),
    open("displayComposer", Form::Attr, false, true),
    open("explicitStatus", Form::Attr, false, true),
    open("groupings", Form::Texts, false, true),
    open("works", Form::Items, false, true),
    open("movements", Form::Items, false, true),
];

/// Navidrome's `AlbumID3` and `OpenSubsonicAlbumID3`.
const ALBUM_ID3: &[Rule] = &[
    base("id", false, false),
    base("name", false, false),
    base("artist", true, true),
    base("artistId", true, true),
    base("coverArt", true, true),
    base("songCount", false, false),
    base("duration", false, false),
    base("playCount", true, true),
    base("created", false, false),
    base("starred", true, true),
    base("year", true, true),
    base("genre", true, true),
    open("played", Form::Attr, true, true),
    open("userRating", Form::Attr, false, true),
    open("averageRating", Form::Attr, true, true),
    open("genres", Form::Items, false, true),
    open("musicBrainzId", Form::Attr, false, true),
    open("isCompilation", Form::Attr, false, true),
    open("sortName", Form::Attr, false, true),
    open("discTitles", Form::Items, false, true),
    open("originalReleaseDate", Form::Object, false, true),
    open("releaseDate", Form::Object, false, true),
    open("releaseTypes", Form::Texts, false, true),
    open("recordLabels", Form::Items, false, true),
    open("moods", Form::Texts, false, true),
    open("artists", Form::Items, false, true),
    open("displayArtist", Form::Attr, false, true),
    open("explicitStatus", Form::Attr, false, true),
    open("version", Form::Attr, false, true),
];

/// Navidrome's `Playlist` and `OpenSubsonicPlaylist`.
const PLAYLIST: &[Rule] = &[
    base("id", false, false),
    base("name", false, false),
    base("comment", true, true),
    base("songCount", false, false),
    base("duration", false, false),
    base("public", true, false),
    base("owner", true, true),
    base("created", false, false),
    base("changed", false, false),
    base("coverArt", true, true),
    open("readonly", Form::Attr, false, true),
    open("validUntil", Form::Attr, true, true),
];

/// The attributes of the objects inside Navidrome's lists (`Contributor`, `Work`, `Movement`,
/// `DiscTitle`) that XML and JSON leave out when empty.
const ITEM_OMIT: &[&str] = &["subRole", "musicBrainzId", "coverArt", "number", "count"];

/// The parts of an `ItemDate`, each left out when 0.
const DATE_PARTS: &[&str] = &["year", "month", "day"];

/// A song's fields a minimal client gets.
const MINIMAL_SONG: &[&str] = &["id", "title", "isDir"];

fn table(kind: RowKind) -> &'static [Rule] {
    match kind {
        RowKind::Song | RowKind::AlbumChild => CHILD,
        RowKind::AlbumId3 => ALBUM_ID3,
        RowKind::Playlist => PLAYLIST,
    }
}

fn rule(kind: RowKind, name: &str) -> Option<&'static Rule> {
    table(kind).iter().find(|rule| rule.name == name)
}

/// Whether Go's encoder counts a value as empty for `omitempty`: "", 0, false or none.
fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::Bool(flag) => !flag,
        Value::Array(_) | Value::Object(_) => false,
    }
}

/// Whether `name` stays in a row of `kind` for a client of `shape`. A playlist takes no shape,
/// and only a song takes the minimal one.
fn kept(kind: RowKind, name: &str, shape: ServeShape) -> bool {
    match (shape, kind) {
        (ServeShape::Full | ServeShape::NumericLength | ServeShape::FileFacts, _)
        | (_, RowKind::Playlist) => true,
        (ServeShape::Minimal, RowKind::Song) => MINIMAL_SONG.contains(&name),
        (ServeShape::Minimal, _) => true,
        (ServeShape::Legacy, _) => !rule(kind, name).is_some_and(|rule| rule.open_subsonic),
    }
}

/// The row type a merged answer's element holds: `song` and `entry` are songs, `child` and
/// `album` are albums listed as children when `isDir` is true, an `album` otherwise is an
/// AlbumID3, and `playlist` a playlist.
pub fn kind_of(element: &str, fields: &Fields) -> Option<RowKind> {
    let is_dir = fields.get("isDir").and_then(Value::as_bool) == Some(true);
    match element {
        "song" | "entry" => Some(RowKind::Song),
        "child" if is_dir => Some(RowKind::AlbumChild),
        "child" => Some(RowKind::Song),
        "album" if is_dir => Some(RowKind::AlbumChild),
        "album" => Some(RowKind::AlbumId3),
        "playlist" => Some(RowKind::Playlist),
        _ => None,
    }
}

/// An Octo-made row as JSON: the fields JSON leaves out when empty are left out, and the
/// client's shape applied. Fields the table does not name (Octo's own) are kept.
pub fn json_row(kind: RowKind, fields: &Fields, shape: ServeShape) -> Fields {
    let numeric_length = numeric_length(kind, shape);
    let mut row: Fields = fields
        .iter()
        .filter(|(name, value)| {
            kept(kind, name, shape)
                && (numeric_length && name.as_str() == "duration"
                    || keeps_empty(shape, name) && value.is_string()
                    || !rule(kind, name).is_some_and(|rule| rule.json_omit && empty(value)))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    if numeric_length && row.get("duration").is_none_or(Value::is_null) {
        row.insert("duration".into(), 0.into());
    }
    row
}

/// Whether a row of `kind` for a client of `shape` carries a `duration` whatever is known: a
/// song row for an app that needs a number there, 0 when no length is known.
fn numeric_length(kind: RowKind, shape: ServeShape) -> bool {
    kind == RowKind::Song && shape == ServeShape::NumericLength
}

/// The fields a [`ServeShape::FileFacts`] client gets even when empty, because it files rows
/// under them: a song's or album's `genre`, `""` when the catalog names none.
const FILE_FACTS_KEPT_EMPTY: &[&str] = &["genre"];

/// Whether `name` is written even when empty for a client of `shape`.
fn keeps_empty(shape: ServeShape, name: &str) -> bool {
    shape == ServeShape::FileFacts && FILE_FACTS_KEPT_EMPTY.contains(&name)
}

/// A row with only the client's shape applied: what a row Navidrome made becomes.
pub fn shaped(kind: RowKind, fields: &Fields, shape: ServeShape) -> Fields {
    if shape.is_full() {
        return fields.clone();
    }
    fields
        .iter()
        .filter(|(name, _)| kept(kind, name, shape))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Whether a plain field of an Octo-made row of `kind` is written as an XML attribute.
pub fn xml_attribute_kept(kind: RowKind, name: &str, value: &Value) -> bool {
    match rule(kind, name) {
        Some(rule) => rule.form == Form::Attr && !(rule.xml_omit && empty(value)),
        None => !value.is_null() && !matches!(value, Value::Array(_) | Value::Object(_)),
    }
}

/// An Octo-made row as XML: plain fields as attributes (left out where Navidrome leaves them
/// out), lists of plain values as text elements, lists of objects as elements, an object as an
/// element when one of its values is set. Fields the table does not name are written as
/// [`json_shape_to_xml`] writes them.
pub fn xml_row(ns: Option<&str>, name: &str, kind: RowKind, fields: &Fields, shape: ServeShape) -> XElement {
    let mut element = XElement::in_namespace(ns, name);
    for (key, value) in fields {
        if value.is_null() || !kept(kind, key, shape) {
            continue;
        }
        match rule(kind, key).map(|rule| (rule.form, rule.xml_omit)) {
            Some((Form::Attr, omit)) => {
                if !(omit && empty(value))
                    || numeric_length(kind, shape) && key == "duration"
                    || keeps_empty(shape, key)
                {
                    element.set_attr(key.as_str(), scalar(value));
                }
            }
            Some((Form::Texts, _)) => push_texts(&mut element, ns, key, value),
            Some((Form::Items, _)) => push_items(&mut element, ns, key, value),
            Some((Form::Object, _)) => {
                if let Some(child) = object_element(ns, key, value) {
                    element.push(child);
                }
            }
            None => match value {
                Value::Array(items) => {
                    for item in items.iter().filter(|item| !item.is_null()) {
                        element.push(json_shape_to_xml(ns, key, item));
                    }
                }
                Value::Object(_) => element.push(json_shape_to_xml(ns, key, value)),
                _ => element.set_attr(key.as_str(), scalar(value)),
            },
        }
    }
    if numeric_length(kind, shape) && element.attribute("duration").is_none() {
        element.set_attr("duration", 0);
    }
    element
}

/// Whether `name` stays in a row of `kind` for a client of `shape` (rows Navidrome made).
pub(crate) fn keeps(kind: RowKind, name: &str, shape: ServeShape) -> bool {
    kept(kind, name, shape)
}

/// A row Navidrome made, as Navidrome's XML writes it: plain values as attributes, lists of
/// plain values as text elements, lists of objects as elements, an object as an element when
/// one of its values is set. The client's shape applied.
pub fn library_xml(
    ns: Option<&str>,
    name: &str,
    kind: RowKind,
    fields: &Fields,
    shape: ServeShape,
) -> XElement {
    let mut element = XElement::in_namespace(ns, name);
    for (key, value) in fields {
        if !kept(kind, key, shape) {
            continue;
        }
        match value {
            Value::Null => {}
            Value::Array(items) if items.iter().all(|item| !item.is_object()) => {
                push_texts(&mut element, ns, key, value);
            }
            Value::Array(_) => push_items(&mut element, ns, key, value),
            Value::Object(_) => {
                if let Some(child) = object_element(ns, key, value) {
                    element.push(child);
                }
            }
            _ => element.set_attr(key.as_str(), scalar(value)),
        }
    }
    element
}

/// [`library_xml`] over a row as Navidrome's JSON wrote it, numbers in its own text.
pub fn library_xml_node(
    ns: Option<&str>,
    name: &str,
    kind: RowKind,
    node: &Node,
    shape: ServeShape,
) -> XElement {
    let mut element = XElement::in_namespace(ns, name);
    let Some(fields) = node.as_object() else {
        return element;
    };
    for (key, value) in fields {
        if !kept(kind, key, shape) {
            continue;
        }
        match value {
            Node::Null => {}
            Node::String(text) => element.set_attr(key.as_str(), text.clone()),
            Node::Number(text) => element.set_attr(key.as_str(), text.clone()),
            Node::Bool(flag) => element.set_attr(key.as_str(), if *flag { "true" } else { "false" }),
            Node::Array(items) => {
                for item in items {
                    match item {
                        Node::Object(_) => {
                            if let Some(child) = node_item(ns, key, item) {
                                element.push(child);
                            }
                        }
                        Node::String(text) | Node::Number(text) => {
                            element.push(XElement::in_namespace(ns, key.as_str()).text(text.clone()));
                        }
                        _ => {}
                    }
                }
            }
            Node::Object(_) => {
                if let Some(child) = node_object(ns, key, value) {
                    element.push(child);
                }
            }
        }
    }
    element
}

fn push_texts(element: &mut XElement, ns: Option<&str>, key: &str, value: &Value) {
    let Value::Array(items) = value else {
        return;
    };
    for item in items
        .iter()
        .filter(|item| !item.is_null() && !item.is_object() && !item.is_array())
    {
        element.push(XElement::in_namespace(ns, key).text(scalar(item)));
    }
}

fn push_items(element: &mut XElement, ns: Option<&str>, key: &str, value: &Value) {
    let Value::Array(items) = value else {
        return;
    };
    for item in items {
        if let Some(child) = item_element(ns, key, item) {
            element.push(child);
        }
    }
}

/// One object of a list: its plain values as attributes (the empty ones Navidrome leaves out
/// left out), an object inside it (a contributor's artist) as an element.
fn item_element(ns: Option<&str>, name: &str, value: &Value) -> Option<XElement> {
    let Value::Object(fields) = value else {
        return None;
    };
    let mut element = XElement::in_namespace(ns, name);
    for (key, field) in fields {
        match field {
            Value::Null | Value::Array(_) => {}
            Value::Object(_) => {
                if let Some(child) = item_element(ns, key, field) {
                    element.push(child);
                }
            }
            _ if ITEM_OMIT.contains(&key.as_str()) && empty(field) => {}
            _ => element.set_attr(key.as_str(), scalar(field)),
        }
    }
    Some(element)
}

/// One object (`replayGain`, a date): its set values as attributes; none set writes nothing.
fn object_element(ns: Option<&str>, name: &str, value: &Value) -> Option<XElement> {
    let Value::Object(fields) = value else {
        return None;
    };
    let mut element = XElement::in_namespace(ns, name);
    let mut any = false;
    for (key, field) in fields {
        if field.is_null() || field.is_array() || field.is_object() {
            continue;
        }
        if DATE_PARTS.contains(&key.as_str()) && empty(field) {
            continue;
        }
        element.set_attr(key.as_str(), scalar(field));
        any = true;
    }
    any.then_some(element)
}

fn node_item(ns: Option<&str>, name: &str, node: &Node) -> Option<XElement> {
    let fields = node.as_object()?;
    let mut element = XElement::in_namespace(ns, name);
    for (key, field) in fields {
        match field {
            Node::Null | Node::Array(_) => {}
            Node::Object(_) => {
                if let Some(child) = node_item(ns, key, field) {
                    element.push(child);
                }
            }
            Node::String(text) | Node::Number(text) => {
                let zero = text.is_empty() || text.parse::<f64>().is_ok_and(|n| n == 0.0);
                if !(ITEM_OMIT.contains(&key.as_str()) && zero) {
                    element.set_attr(key.as_str(), text.clone());
                }
            }
            Node::Bool(flag) => element.set_attr(key.as_str(), if *flag { "true" } else { "false" }),
        }
    }
    Some(element)
}

fn node_object(ns: Option<&str>, name: &str, node: &Node) -> Option<XElement> {
    let fields = node.as_object()?;
    let mut element = XElement::in_namespace(ns, name);
    let mut any = false;
    for (key, field) in fields {
        let text = match field {
            Node::String(text) | Node::Number(text) => text.clone(),
            Node::Bool(flag) => flag.to_string(),
            _ => continue,
        };
        if DATE_PARTS.contains(&key.as_str()) && text.parse::<f64>().is_ok_and(|n| n == 0.0) {
            continue;
        }
        element.set_attr(key.as_str(), text);
        any = true;
    }
    any.then_some(element)
}
