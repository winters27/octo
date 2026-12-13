//! The OpenSubsonic fields of the song and album rows Octo's library server writes, filled the way
//! Navidrome v0.65.0 fills them (`server/subsonic/helpers.go`: `osChildFromMediaFile`,
//! `osChildFromAlbum`, `buildOSAlbumID3`) from what the scanner stores: a song's credits (every
//! role, `song_artist`) and tags, an album's credits, tags and disc subtitles.
//!
//! JSON carries every field even when it is empty (`[]`, `""`, `0`), as the spec asks of a server
//! that supports a field; XML leaves an empty one out, as Navidrome's encoder does. A legacy client
//! (DSub) gets none of them on songs or albums and a minimal one (SubMusic) none on songs.

use std::collections::{BTreeMap, HashSet};

use octo_core::soulseek::row_facts::ServeShape;
use octo_subsonic::subsonic_response_builder::SUBSONIC_NAMESPACE;
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value, json};

use super::query::{AlbumItem, SongItem};
use crate::middleware::serve_context;

/// Navidrome's `consts.ArtistJoiner`, between the names of `displayComposer`.
const ARTIST_JOINER: &str = " \u{2022} ";

/// The song tags a song row reads.
const SONG_TAGS: &[&str] = &[
    "mood",
    "isrc",
    "grouping",
    "work",
    "musicbrainz_workid",
    "movementname",
    "movement",
    "movementtotal",
    "subtitle",
    "albumversion",
    "genre",
];

/// The album tags an album row reads.
const ALBUM_TAGS: &[&str] = &[
    "releasetype",
    "recordlabel",
    "mood",
    "grouping",
    "albumversion",
    "genre",
];

/// The genres of a song or album as its files spell them, else as its genre rows do. Two
/// spellings of one genre are one.
pub fn own_genres(
    tags: &BTreeMap<String, Vec<String>>,
    rows: Option<Vec<String>>,
    first: &str,
) -> Vec<String> {
    let mut genres = match tags.get("genre") {
        Some(own) => own.clone(),
        None => rows.unwrap_or_default(),
    };
    if genres.is_empty() && !first.is_empty() {
        genres.push(first.to_string());
    }
    let mut seen = HashSet::new();
    genres.retain(|name| seen.insert(name.to_lowercase()));
    genres
}

/// One artist credited on a song or album, as the row reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Credit {
    pub role: String,
    pub sub_role: String,
    pub id: String,
    pub name: String,
}

/// What a song row's OpenSubsonic fields are read from beyond its plain columns.
#[derive(Debug, Clone, Default)]
pub struct SongOs {
    /// Every credit, roles in byte order, each role in the file's order.
    pub credits: Vec<Credit>,
    /// The stored tags a song row reads.
    pub tags: BTreeMap<String, Vec<String>>,
    pub shown: Shown,
    /// What everyone here rated it on average, when anyone did.
    pub average_rating: Option<f64>,
    /// Where the caller's bookmark is, 0 without one.
    pub bookmark_ms: i64,
}

/// Which names carry their subtitle or version, by the library's Navidrome settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct Shown {
    pub subtitles: bool,
    pub album_versions: bool,
}

/// What an album row's OpenSubsonic fields are read from beyond its plain columns.
#[derive(Debug, Clone, Default)]
pub struct AlbumOs {
    /// The album's album artist credits, in Navidrome's order.
    pub album_artists: Vec<Credit>,
    /// The stored album-level tags an album row reads.
    pub tags: BTreeMap<String, Vec<String>>,
    /// Disc subtitles by disc number.
    pub discs: BTreeMap<i64, String>,
    pub shown: Shown,
    /// What everyone here rated it on average, when anyone did.
    pub average_rating: Option<f64>,
}

/// `name` with `suffix` after it, in brackets of its own or in round ones, as Navidrome writes a
/// subtitle and an album version.
fn with_suffix(name: &str, suffix: &str) -> String {
    let suffix = suffix.trim();
    if suffix.is_empty() {
        return name.to_string();
    }
    let bracketed = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')]
        .iter()
        .any(|(open, close)| suffix.starts_with(*open) && suffix.ends_with(*close));
    if bracketed {
        format!("{name} {suffix}")
    } else {
        format!("{name} ({suffix})")
    }
}

fn first<'a>(tags: &'a BTreeMap<String, Vec<String>>, name: &str) -> &'a str {
    tag(tags, name).first().map_or("", String::as_str)
}

/// A song's title as a Subsonic app shows it: with its subtitle.
pub fn full_title(song: &SongItem) -> String {
    let subtitle = if song.os.shown.subtitles {
        first(&song.os.tags, "subtitle")
    } else {
        ""
    };
    with_suffix(&song.title, subtitle)
}

/// A song's album as a Subsonic app shows it: with its version.
pub fn full_album(song: &SongItem) -> String {
    let version = if song.os.shown.album_versions && !song.album.is_empty() {
        first(&song.os.tags, "albumversion")
    } else {
        ""
    };
    with_suffix(&song.album, version)
}

/// An album's name as a Subsonic app shows it: with its version.
pub fn full_name(album: &AlbumItem) -> String {
    let version = if album.os.shown.album_versions {
        first(&album.os.tags, "albumversion")
    } else {
        ""
    };
    with_suffix(&album.name, version)
}

/// A song's stored tags (JSON text) cut to the ones a song row reads; none when unreadable.
pub fn song_tags_of(json_text: &str) -> BTreeMap<String, Vec<String>> {
    tags_of(json_text, SONG_TAGS)
}

/// An album's stored tags (JSON text) cut to the ones an album row reads.
pub fn album_tags_of(json_text: &str) -> BTreeMap<String, Vec<String>> {
    tags_of(json_text, ALBUM_TAGS)
}

fn tags_of(json_text: &str, wanted: &[&str]) -> BTreeMap<String, Vec<String>> {
    let Ok(Value::Object(all)) = serde_json::from_str::<Value>(json_text) else {
        return BTreeMap::new();
    };
    wanted
        .iter()
        .filter_map(|name| {
            let values: Vec<String> = all
                .get(*name)?
                .as_array()?
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect();
            (!values.is_empty()).then(|| ((*name).to_string(), values))
        })
        .collect()
}

/// An album's album artist credits from its stored credits (JSON text).
pub fn album_artists_of(json_text: &str) -> Vec<Credit> {
    let Ok(Value::Array(all)) = serde_json::from_str::<Value>(json_text) else {
        return Vec::new();
    };
    let text = |credit: &Value, key: &str| credit.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    all.iter()
        .filter(|credit| credit.get("role").and_then(Value::as_str) == Some("albumartist"))
        .map(|credit| Credit {
            role: "albumartist".into(),
            sub_role: text(credit, "sub_role"),
            id: text(credit, "artist_id"),
            name: text(credit, "name"),
        })
        .filter(|credit| !credit.id.is_empty())
        .collect()
}

/// An album's disc subtitles from its stored discs (JSON text).
pub fn discs_of(json_text: &str) -> BTreeMap<i64, String> {
    serde_json::from_str(json_text).unwrap_or_default()
}

/// Whether this request's song rows carry OpenSubsonic fields: not for Navidrome's legacy and
/// minimal clients.
pub fn song_fields_wanted() -> bool {
    serve_context::current()
        .is_none_or(|context| !matches!(context.song_shape(), ServeShape::Legacy | ServeShape::Minimal))
}

/// Whether this request's album rows carry OpenSubsonic fields: not for Navidrome's legacy
/// clients.
pub fn album_fields_wanted() -> bool {
    serve_context::current().is_none_or(|context| context.song_shape() != ServeShape::Legacy)
}

fn el(name: &str) -> XElement {
    XElement::in_namespace(Some(SUBSONIC_NAMESPACE), name)
}

fn refs_json(credits: &[&Credit]) -> Value {
    Value::Array(
        credits
            .iter()
            .map(|credit| json!({ "id": credit.id, "name": credit.name }))
            .collect(),
    )
}

fn refs_xml(parent: &mut XElement, name: &str, credits: &[&Credit]) {
    for credit in credits {
        parent.push(
            el(name)
                .attr("id", credit.id.as_str())
                .attr("name", credit.name.as_str()),
        );
    }
}

fn texts_json(values: &[String]) -> Value {
    Value::Array(values.iter().map(|value| Value::String(value.clone())).collect())
}

fn texts_xml(parent: &mut XElement, name: &str, values: &[String]) {
    for value in values {
        parent.push(el(name).text(value.clone()));
    }
}

fn set_if(el: &mut XElement, name: &str, value: &str) {
    if !value.is_empty() {
        el.set_attr(name, value);
    }
}

fn tag<'a>(tags: &'a BTreeMap<String, Vec<String>>, name: &str) -> &'a [String] {
    tags.get(name).map_or(&[], Vec::as_slice)
}

/// Go's `number.ParseInt`: the number, 0 when the text is not one.
fn go_int(text: &str) -> i64 {
    text.trim().parse().unwrap_or(0)
}

/// A song's credits in one role.
fn role<'a>(song: &'a SongItem, name: &str) -> Vec<&'a Credit> {
    song.os
        .credits
        .iter()
        .filter(|credit| credit.role == name)
        .collect()
}

/// A song's artists: its artist credits, else the one artist its row names.
fn song_artists(song: &SongItem) -> Vec<Credit> {
    let artists: Vec<Credit> = role(song, "artist").into_iter().cloned().collect();
    if !artists.is_empty() || song.artist_id.is_empty() {
        return artists;
    }
    vec![Credit {
        role: "artist".into(),
        sub_role: String::new(),
        id: song.artist_id.clone(),
        name: song.artist.clone(),
    }]
}

/// The ids of the artists credited on a song, the main one first.
pub fn singer_ids(song: &SongItem) -> Vec<String> {
    song_artists(song)
        .into_iter()
        .map(|credit| credit.id)
        .filter(|id| !id.is_empty())
        .collect()
}

/// Every credit but the artists and album artists, as `contributors` lists them.
fn contributors(song: &SongItem) -> Vec<&Credit> {
    song.os
        .credits
        .iter()
        .filter(|credit| credit.role != "artist" && credit.role != "albumartist")
        .collect()
}

/// Navidrome's `ParticipantList.Join`: names with their sub-role in brackets.
fn display_composer(song: &SongItem) -> String {
    role(song, "composer")
        .iter()
        .map(|credit| {
            if credit.sub_role.is_empty() {
                credit.name.clone()
            } else {
                format!("{} ({})", credit.name, credit.sub_role)
            }
        })
        .collect::<Vec<_>>()
        .join(ARTIST_JOINER)
}

/// Navidrome's `MediaFile.Works`: each work with the MusicBrainz id at its place.
fn works(tags: &BTreeMap<String, Vec<String>>) -> Vec<(String, String)> {
    let ids = tag(tags, "musicbrainz_workid");
    tag(tags, "work")
        .iter()
        .enumerate()
        .map(|(at, name)| (name.clone(), ids.get(at).cloned().unwrap_or_default()))
        .collect()
}

/// Navidrome's `MediaFile.Movements`: each movement name with its number and count.
fn movements(tags: &BTreeMap<String, Vec<String>>) -> Vec<(String, i64, i64)> {
    let numbers = tag(tags, "movement");
    let counts = tag(tags, "movementtotal");
    tag(tags, "movementname")
        .iter()
        .enumerate()
        .map(|(at, name)| {
            let number = numbers.get(at).map_or(0, |text| go_int(text));
            let count = counts.get(at).map_or(0, |text| go_int(text));
            (name.clone(), number, count)
        })
        .collect()
}

fn works_json(works: &[(String, String)]) -> Value {
    Value::Array(
        works
            .iter()
            .map(|(name, id)| {
                let mut work = Map::new();
                work.insert("name".into(), name.clone().into());
                if !id.is_empty() {
                    work.insert("musicBrainzId".into(), id.clone().into());
                }
                Value::Object(work)
            })
            .collect(),
    )
}

fn movements_json(movements: &[(String, i64, i64)]) -> Value {
    Value::Array(
        movements
            .iter()
            .map(|(name, number, count)| {
                let mut movement = Map::new();
                movement.insert("name".into(), name.clone().into());
                if *number != 0 {
                    movement.insert("number".into(), (*number).into());
                }
                if *count != 0 {
                    movement.insert("count".into(), (*count).into());
                }
                Value::Object(movement)
            })
            .collect(),
    )
}

fn contributors_json(credits: &[&Credit]) -> Value {
    Value::Array(
        credits
            .iter()
            .map(|credit| {
                let mut item = Map::new();
                item.insert("role".into(), credit.role.clone().into());
                if !credit.sub_role.is_empty() {
                    item.insert("subRole".into(), credit.sub_role.clone().into());
                }
                item.insert("artist".into(), json!({ "id": credit.id, "name": credit.name }));
                Value::Object(item)
            })
            .collect(),
    )
}

fn replay_gain_json(song: &SongItem) -> Value {
    let mut gain = Map::new();
    let rg = &song.replay_gain;
    for (name, value) in [
        ("trackGain", rg.track_gain),
        ("trackPeak", rg.track_peak),
        ("albumGain", rg.album_gain),
        ("albumPeak", rg.album_peak),
    ] {
        if let Some(value) = value {
            gain.insert(name.into(), json!(value));
        }
    }
    Value::Object(gain)
}

/// A song row's OpenSubsonic fields in JSON.
pub fn song_json(obj: &mut Map<String, Value>, song: &SongItem) {
    let artists = song_artists(song);
    let tags = &song.os.tags;
    if let Some(played) = song.played.as_deref() {
        obj.insert("played".into(), played.into());
    }
    obj.insert("bpm".into(), song.bpm.filter(|&bpm| bpm > 0).unwrap_or(0).into());
    obj.insert("comment".into(), song.comment.clone().into());
    obj.insert("sortName".into(), song.sort_name.clone().into());
    obj.insert("mediaType".into(), "song".into());
    obj.insert("musicBrainzId".into(), song.mbz_recording_id.clone().into());
    obj.insert("isrc".into(), texts_json(tag(tags, "isrc")));
    obj.insert(
        "genres".into(),
        Value::Array(song.genres.iter().map(|genre| json!({ "name": genre })).collect()),
    );
    obj.insert("replayGain".into(), replay_gain_json(song));
    obj.insert("channelCount".into(), song.channel_count.max(0).into());
    obj.insert("samplingRate".into(), song.sampling_rate.max(0).into());
    obj.insert(
        "bitDepth".into(),
        song.bit_depth.filter(|&depth| depth > 0).unwrap_or(0).into(),
    );
    obj.insert("moods".into(), texts_json(tag(tags, "mood")));
    obj.insert("artists".into(), refs_json(&artists.iter().collect::<Vec<_>>()));
    obj.insert("displayArtist".into(), song.artist.clone().into());
    obj.insert("albumArtists".into(), refs_json(&role(song, "albumartist")));
    obj.insert("displayAlbumArtist".into(), song.album_artist.clone().into());
    obj.insert("contributors".into(), contributors_json(&contributors(song)));
    obj.insert("displayComposer".into(), display_composer(song).into());
    obj.insert("explicitStatus".into(), song.explicit_status.clone().into());
    obj.insert("groupings".into(), texts_json(tag(tags, "grouping")));
    obj.insert("works".into(), works_json(&works(tags)));
    obj.insert("movements".into(), movements_json(&movements(tags)));
}

/// A song row's OpenSubsonic fields in XML: attributes when set, lists as repeated elements.
pub fn song_xml(row: &mut XElement, song: &SongItem) {
    let artists = song_artists(song);
    let tags = &song.os.tags;
    if let Some(played) = song.played.as_deref() {
        row.set_attr("played", played);
    }
    if let Some(bpm) = song.bpm.filter(|&bpm| bpm > 0) {
        row.set_attr("bpm", bpm);
    }
    set_if(row, "comment", &song.comment);
    set_if(row, "sortName", &song.sort_name);
    row.set_attr("mediaType", "song");
    set_if(row, "musicBrainzId", &song.mbz_recording_id);
    if song.channel_count > 0 {
        row.set_attr("channelCount", song.channel_count);
    }
    if song.sampling_rate > 0 {
        row.set_attr("samplingRate", song.sampling_rate);
    }
    if let Some(depth) = song.bit_depth.filter(|&depth| depth > 0) {
        row.set_attr("bitDepth", depth);
    }
    set_if(row, "displayArtist", &song.artist);
    set_if(row, "displayAlbumArtist", &song.album_artist);
    set_if(row, "displayComposer", &display_composer(song));
    set_if(row, "explicitStatus", &song.explicit_status);
    texts_xml(row, "isrc", tag(tags, "isrc"));
    for genre in &song.genres {
        row.push(el("genres").attr("name", genre.as_str()));
    }
    let mut rg = el("replayGain");
    let gain = &song.replay_gain;
    for (name, value) in [
        ("trackGain", gain.track_gain),
        ("trackPeak", gain.track_peak),
        ("albumGain", gain.album_gain),
        ("albumPeak", gain.album_peak),
    ] {
        if let Some(value) = value {
            rg.set_attr(name, value.to_string());
        }
    }
    row.push(rg);
    texts_xml(row, "moods", tag(tags, "mood"));
    refs_xml(row, "artists", &artists.iter().collect::<Vec<_>>());
    refs_xml(row, "albumArtists", &role(song, "albumartist"));
    for credit in contributors(song) {
        let mut item = el("contributors").attr("role", credit.role.as_str());
        set_if(&mut item, "subRole", &credit.sub_role);
        item.push(
            el("artist")
                .attr("id", credit.id.as_str())
                .attr("name", credit.name.as_str()),
        );
        row.push(item);
    }
    texts_xml(row, "groupings", tag(tags, "grouping"));
    for (name, id) in works(tags) {
        let mut work = el("works").attr("name", name);
        set_if(&mut work, "musicBrainzId", &id);
        row.push(work);
    }
    for (name, number, count) in movements(tags) {
        let mut movement = el("movements").attr("name", name);
        if number != 0 {
            movement.set_attr("number", number);
        }
        if count != 0 {
            movement.set_attr("count", count);
        }
        row.push(movement);
    }
}

/// An album's artists: its album artist credits, else the one artist its row names.
fn album_artists(album: &AlbumItem) -> Vec<Credit> {
    if !album.os.album_artists.is_empty() || album.artist_id.is_empty() {
        return album.os.album_artists.clone();
    }
    vec![Credit {
        role: "albumartist".into(),
        sub_role: String::new(),
        id: album.artist_id.clone(),
        name: album.artist.clone(),
    }]
}

/// Navidrome's `buildDiscSubtitles`: every disc by number, none when the album has one disc and
/// it has no subtitle.
fn disc_titles(album: &AlbumItem) -> Vec<(i64, &str)> {
    let discs = &album.os.discs;
    if discs.len() == 1 && discs.values().all(String::is_empty) {
        return Vec::new();
    }
    discs
        .iter()
        .map(|(disc, title)| (*disc, title.as_str()))
        .collect()
}

/// Navidrome's `toItemDate` over a `YYYY-MM-DD`, `YYYY-MM` or `YYYY` date: none without a year,
/// a month or day that is not a real one left out.
fn item_date_parts(raw: &str) -> Vec<(&'static str, i64)> {
    let mut parts = raw.trim().split('-');
    let Some(year) = parts
        .next()
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|&year| year > 0)
    else {
        return Vec::new();
    };
    let month = parts
        .next()
        .and_then(|text| text.parse::<i64>().ok())
        .filter(|month| (1..=12).contains(month));
    let day = parts
        .next()
        .and_then(|text| text.get(..2).unwrap_or(text).parse::<i64>().ok())
        .filter(|day| (1..=31).contains(day));
    let mut out = vec![("year", year)];
    out.extend(month.map(|month| ("month", month)));
    out.extend(day.map(|day| ("day", day)));
    out
}

fn item_date_json(raw: &str) -> Value {
    Value::Object(
        item_date_parts(raw)
            .into_iter()
            .map(|(name, value)| (name.to_string(), value.into()))
            .collect(),
    )
}

fn item_date_xml(name: &str, raw: &str) -> Option<XElement> {
    let parts = item_date_parts(raw);
    if parts.is_empty() {
        return None;
    }
    let mut date = el(name);
    for (part, value) in parts {
        date.set_attr(part, value);
    }
    Some(date)
}

/// An album row's OpenSubsonic fields in JSON: an `AlbumID3`'s, or a `Child`'s when the album is
/// listed as a child (`getAlbumList`, `getMusicDirectory`, `search2`, `getStarred`).
pub fn album_json(obj: &mut Map<String, Value>, album: &AlbumItem, child: bool) {
    let artists = album_artists(album);
    let artist_refs = refs_json(&artists.iter().collect::<Vec<_>>());
    let tags = &album.os.tags;
    if let Some(played) = album.played.as_deref() {
        obj.insert("played".into(), played.into());
    }
    obj.insert(
        "genres".into(),
        Value::Array(
            album
                .genres
                .iter()
                .map(|genre| json!({ "name": genre }))
                .collect(),
        ),
    );
    obj.insert("musicBrainzId".into(), album.mbz_album_id.clone().into());
    obj.insert("isCompilation".into(), album.compilation.into());
    obj.insert("sortName".into(), album.sort_name.clone().into());
    obj.insert("moods".into(), texts_json(tag(tags, "mood")));
    obj.insert("artists".into(), artist_refs.clone());
    obj.insert("displayArtist".into(), album.artist.clone().into());
    obj.insert("explicitStatus".into(), album.explicit_status.clone().into());
    if child {
        for (name, value) in [
            ("bpm", Value::from(0)),
            ("comment", Value::from("")),
            ("mediaType", Value::from("album")),
            ("isrc", Value::Array(Vec::new())),
            ("replayGain", Value::Object(Map::new())),
            ("channelCount", Value::from(0)),
            ("samplingRate", Value::from(0)),
            ("bitDepth", Value::from(0)),
            ("albumArtists", artist_refs),
            ("displayAlbumArtist", Value::from(album.artist.clone())),
            ("contributors", Value::Array(Vec::new())),
            ("displayComposer", Value::from("")),
            ("groupings", texts_json(tag(tags, "grouping"))),
            ("works", Value::Array(Vec::new())),
            ("movements", Value::Array(Vec::new())),
        ] {
            obj.insert(name.into(), value);
        }
        for (name, raw) in [
            ("releaseDate", &album.release_date),
            ("originalReleaseDate", &album.original_date),
        ] {
            if !item_date_parts(raw).is_empty() {
                obj.insert(name.into(), item_date_json(raw));
            }
        }
        return;
    }
    obj.insert("userRating".into(), album.user_rating.max(0).into());
    obj.insert(
        "discTitles".into(),
        Value::Array(
            disc_titles(album)
                .into_iter()
                .map(|(disc, title)| json!({ "disc": disc, "title": title }))
                .collect(),
        ),
    );
    obj.insert("originalReleaseDate".into(), item_date_json(&album.original_date));
    obj.insert("releaseDate".into(), item_date_json(&album.release_date));
    obj.insert("releaseTypes".into(), texts_json(tag(tags, "releasetype")));
    obj.insert(
        "recordLabels".into(),
        Value::Array(
            tag(tags, "recordlabel")
                .iter()
                .map(|label| json!({ "name": label }))
                .collect(),
        ),
    );
    obj.insert(
        "version".into(),
        tag(tags, "albumversion")
            .first()
            .cloned()
            .unwrap_or_default()
            .into(),
    );
}

/// An album row's OpenSubsonic fields in XML, as [`album_json`] picks them.
pub fn album_xml(row: &mut XElement, album: &AlbumItem, child: bool) {
    let artists = album_artists(album);
    let artist_refs: Vec<&Credit> = artists.iter().collect();
    let tags = &album.os.tags;
    if let Some(played) = album.played.as_deref() {
        row.set_attr("played", played);
    }
    row.set_attr("isCompilation", if album.compilation { "true" } else { "false" });
    set_if(row, "musicBrainzId", &album.mbz_album_id);
    set_if(row, "sortName", &album.sort_name);
    set_if(row, "displayArtist", &album.artist);
    set_if(row, "explicitStatus", &album.explicit_status);
    if child {
        row.set_attr("mediaType", "album");
        set_if(row, "displayAlbumArtist", &album.artist);
    } else if let Some(version) = tag(tags, "albumversion").first() {
        set_if(row, "version", version);
    }
    for genre in &album.genres {
        row.push(el("genres").attr("name", genre.as_str()));
    }
    texts_xml(row, "moods", tag(tags, "mood"));
    refs_xml(row, "artists", &artist_refs);
    if child {
        refs_xml(row, "albumArtists", &artist_refs);
        texts_xml(row, "groupings", tag(tags, "grouping"));
    } else {
        for (disc, title) in disc_titles(album) {
            row.push(el("discTitles").attr("disc", disc).attr("title", title));
        }
        texts_xml(row, "releaseTypes", tag(tags, "releasetype"));
        for label in tag(tags, "recordlabel") {
            row.push(el("recordLabels").attr("name", label.as_str()));
        }
    }
    for (name, raw) in [
        ("releaseDate", &album.release_date),
        ("originalReleaseDate", &album.original_date),
    ] {
        if let Some(date) = item_date_xml(name, raw) {
            row.push(date);
        }
    }
}

#[cfg(test)]
#[path = "os_fields_tests.rs"]
mod tests;
