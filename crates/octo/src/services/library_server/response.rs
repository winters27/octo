//! Subsonic and OpenSubsonic 1.16.1 response rendering (JSON, XML, and JSONP) for Octo's own
//! library server.
//!
//! Emits the OpenSubsonic 1.16.1 envelope (`status`, `version: "1.16.1"`, `type: "navidrome"`,
//! `serverVersion: "0.65.0"`, `openSubsonic: true`) so Subsonic/OpenSubsonic clients work without
//! special-casing. Subsonic errors always serialize as HTTP 200 envelopes with `status: "failed"`
//! and an `error` object (`code`, `message`).

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use octo_core::lyrics::lyrics_models::LyricsResult;
use octo_core::lyrics::lyrics_text::{LyricLine, LyricsText};
use octo_subsonic::subsonic_response_builder::{SUBSONIC_NAMESPACE, SUBSONIC_VERSION};
use octo_subsonic::xml::XElement;
use serde_json::{Map, Value, json};

use crate::controllers::subsonic::accounts::{OCTO_SUBSONIC_SERVER_VERSION, OCTO_SUBSONIC_TYPE};
use crate::services::accounts::UserSummary;
use crate::services::subsonic::subsonic_proxy_service::{RawRelayResult, RelayResponse};
use crate::services::user_data::{BookmarkRecord, InternetRadioRecord, NowPlayingSnapshot};

use super::query::{
    AlbumDetail, AlbumItem, ArtistDetail, ArtistItem, ArtistsResult, DirectoryChildFolder, DirectoryListing,
    GenreItem, IGNORED_ARTICLES, IndexesResult, MusicFolderItem, SearchResults, SongItem,
};

/// Summarized playlist metadata for `getPlaylists` / `getPlaylist`.
#[derive(Debug, Clone)]
pub struct PlaylistView {
    pub id: String,
    pub name: String,
    pub comment: String,
    pub owner: String,
    pub public: bool,
    pub song_count: usize,
    pub duration: i64,
    pub created: String,
    pub changed: String,
    pub cover_art: String,
    /// A smart playlist's rules (widened form); None for a manual playlist.
    pub smart_rules: Option<Value>,
}

/// Hydrated play queue for `getPlayQueue` / `getPlayQueueByIndex`.
#[derive(Debug, Clone)]
pub struct PlayQueueView {
    pub current_id: Option<String>,
    pub current_index: Option<i64>,
    pub position_ms: i64,
    pub username: String,
    pub changed: String,
    pub changed_by: String,
    pub entries: Vec<SongItem>,
}

/// Hydrated share for `getShares` / `createShare`.
#[derive(Debug, Clone)]
pub struct ShareView {
    pub id: String,
    pub url: String,
    pub description: String,
    pub username: String,
    pub created: String,
    pub expires: Option<String>,
    pub visit_count: i64,
    pub entries: Vec<SongItem>,
}

/// Wire format requested by the client (`f=json`, `f=jsonp`, or XML default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireFormat {
    Xml,
    Json,
    Jsonp(String),
}

impl WireFormat {
    /// Parses `f` and `callback` request parameters.
    pub fn from_params(format: Option<&str>, callback: Option<&str>) -> Self {
        let fmt = format.unwrap_or("xml").trim();
        if fmt.eq_ignore_ascii_case("jsonp") {
            let cb = callback
                .map(str::trim)
                .filter(|c| is_valid_jsonp_callback(c))
                .unwrap_or("callback");
            return WireFormat::Jsonp(cb.to_string());
        }
        if fmt.eq_ignore_ascii_case("json") {
            return WireFormat::Json;
        }
        WireFormat::Xml
    }
}

fn is_valid_jsonp_callback(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
}

/// Rendered Subsonic/OpenSubsonic reply body and content type.
#[derive(Debug, Clone)]
pub struct RenderedReply {
    pub body: Bytes,
    pub content_type: String,
}

impl RenderedReply {
    pub fn into_relay_response(self) -> RelayResponse {
        RelayResponse {
            body: self.body,
            content_type: Some(self.content_type),
        }
    }

    pub fn into_raw_relay(self) -> RawRelayResult {
        RawRelayResult {
            status: 200,
            body: self.body,
            content_type: Some(self.content_type),
            response_headers: Vec::new(),
        }
    }

    pub fn into_response(self) -> Response {
        let mut response = Response::new(Body::from(self.body));
        *response.status_mut() = StatusCode::OK;
        if let Ok(val) = HeaderValue::from_str(&self.content_type) {
            response.headers_mut().insert(header::CONTENT_TYPE, val);
        }
        response
    }
}

fn json_envelope(status: &str) -> Map<String, Value> {
    let mut root = Map::new();
    root.insert("status".into(), status.into());
    root.insert("version".into(), SUBSONIC_VERSION.into());
    root.insert("type".into(), OCTO_SUBSONIC_TYPE.into());
    root.insert("serverVersion".into(), OCTO_SUBSONIC_SERVER_VERSION.into());
    root.insert("openSubsonic".into(), true.into());
    root
}

fn xml_envelope(status: &str) -> XElement {
    XElement::ns(SUBSONIC_NAMESPACE, "subsonic-response")
        .attr("status", status)
        .attr("version", SUBSONIC_VERSION)
        .attr("type", OCTO_SUBSONIC_TYPE)
        .attr("serverVersion", OCTO_SUBSONIC_SERVER_VERSION)
        .attr("openSubsonic", "true")
}

fn ns_el(name: &str) -> XElement {
    XElement::in_namespace(Some(SUBSONIC_NAMESPACE), name)
}

fn finish_json(fmt: &WireFormat, root: Map<String, Value>) -> RenderedReply {
    let payload = json!({ "subsonic-response": Value::Object(root) });
    let serialized = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    match fmt {
        WireFormat::Jsonp(callback) => RenderedReply {
            body: Bytes::from(format!("{callback}({serialized});")),
            content_type: "application/javascript; charset=utf-8".to_string(),
        },
        _ => RenderedReply {
            body: Bytes::from(serialized),
            content_type: "application/json; charset=utf-8".to_string(),
        },
    }
}

fn finish_xml(root: &XElement) -> RenderedReply {
    RenderedReply {
        body: Bytes::from(root.to_xml_string()),
        content_type: "application/xml; charset=utf-8".to_string(),
    }
}

/// Renders an empty `"ok"` envelope (e.g. `ping`, `startScan` / `createUser` success).
pub fn ok_empty(fmt: &WireFormat) -> RenderedReply {
    match fmt {
        WireFormat::Xml => finish_xml(&xml_envelope("ok")),
        WireFormat::Json | WireFormat::Jsonp(_) => finish_json(fmt, json_envelope("ok")),
    }
}

/// Renders a Subsonic error envelope (HTTP 200, `status="failed"`).
pub fn error(fmt: &WireFormat, code: i32, message: &str) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let root =
                xml_envelope("failed").child(ns_el("error").attr("code", code).attr("message", message));
            finish_xml(&root)
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("failed");
            root.insert("error".into(), json!({ "code": code, "message": message }));
            finish_json(fmt, root)
        }
    }
}

/// Renders a simple named empty payload element (used for empty collection envelopes like
/// `nowPlaying`, `starred`, `playlists`, `bookmarks`, `shares`, `internetRadioStations`, `videos`, etc.).
pub fn ok_empty_element(fmt: &WireFormat, key: &str) -> RenderedReply {
    match fmt {
        WireFormat::Xml => finish_xml(&xml_envelope("ok").child(ns_el(key))),
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert(key.into(), Value::Object(Map::new()));
            finish_json(fmt, root)
        }
    }
}

/// `getArtistInfo` / `getArtistInfo2` (`key`) with the artist's picture links; empty without.
pub fn artist_info(fmt: &WireFormat, key: &str, links: &[(&str, String)]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut element = ns_el(key);
            for (name, url) in links {
                element.push(ns_el(name).text(url.clone()));
            }
            finish_xml(&xml_envelope("ok").child(element))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            let object: Map<String, Value> = links
                .iter()
                .map(|(name, url)| ((*name).to_string(), Value::String(url.clone())))
                .collect();
            root.insert(key.into(), Value::Object(object));
            finish_json(fmt, root)
        }
    }
}

/// `getLicense`
pub fn license(fmt: &WireFormat) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let root = xml_envelope("ok").child(ns_el("license").attr("valid", "true"));
            finish_xml(&root)
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert("license".into(), json!({ "valid": true }));
            finish_json(fmt, root)
        }
    }
}

/// `getOpenSubsonicExtensions`
pub fn open_subsonic_extensions(fmt: &WireFormat) -> RenderedReply {
    let exts: &[(&str, &[i32])] = &[
        ("apiKeyAuthentication", &[1]),
        ("formPost", &[1]),
        ("indexBasedQueue", &[1]),
        ("songLyrics", &[1, 2]),
        ("transcoding", &[1]),
    ];
    match fmt {
        WireFormat::Xml => {
            let mut root = xml_envelope("ok");
            for (name, versions) in exts {
                let mut el = ns_el("openSubsonicExtensions").attr("name", *name);
                for v in *versions {
                    el.push(ns_el("versions").text(v.to_string()));
                }
                root.push(el);
            }
            finish_xml(&root)
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            let list: Vec<Value> = exts
                .iter()
                .map(|(name, versions)| json!({ "name": name, "versions": versions }))
                .collect();
            root.insert("openSubsonicExtensions".into(), Value::Array(list));
            finish_json(fmt, root)
        }
    }
}

/// `getMusicFolders`
pub fn music_folders(fmt: &WireFormat, folders: &[MusicFolderItem]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("musicFolders");
            for f in folders {
                wrap.push(
                    ns_el("musicFolder")
                        .attr("id", f.id)
                        .attr("name", f.name.as_str()),
                );
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            let items: Vec<Value> = folders
                .iter()
                .map(|f| json!({ "id": f.id, "name": f.name }))
                .collect();
            root.insert("musicFolders".into(), json!({ "musicFolder": items }));
            finish_json(fmt, root)
        }
    }
}

/// `getIndexes`
pub fn indexes(fmt: &WireFormat, data: &IndexesResult) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("indexes")
                .attr("lastModified", data.last_modified_ms)
                .attr("ignoredArticles", IGNORED_ARTICLES);
            for (letter, items) in &data.buckets {
                let mut idx = ns_el("index").attr("name", letter.as_str());
                for folder in items {
                    idx.push(
                        ns_el("artist")
                            .attr("id", folder.id.as_str())
                            .attr("name", folder.name.as_str()),
                    );
                }
                wrap.push(idx);
            }
            for song in &data.root_songs {
                wrap.push(song_to_xml("child", song));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            obj.insert("lastModified".into(), data.last_modified_ms.into());
            obj.insert("ignoredArticles".into(), IGNORED_ARTICLES.into());
            let idx_list: Vec<Value> = data
                .buckets
                .iter()
                .map(|(letter, items)| {
                    let artists: Vec<Value> = items
                        .iter()
                        .map(|f| json!({ "id": f.id, "name": f.name }))
                        .collect();
                    json!({ "name": letter, "artist": artists })
                })
                .collect();
            obj.insert("index".into(), Value::Array(idx_list));
            if !data.root_songs.is_empty() {
                let children: Vec<Value> = data.root_songs.iter().map(song_to_json).collect();
                obj.insert("child".into(), Value::Array(children));
            }
            let mut root = json_envelope("ok");
            root.insert("indexes".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getMusicDirectory`
pub fn music_directory(fmt: &WireFormat, dir: &DirectoryListing) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut el = ns_el("directory")
                .attr("id", dir.id.as_str())
                .attr("name", dir.name.as_str())
                .attr_opt("parent", dir.parent.as_deref());
            for child in &dir.child_folders {
                el.push(dir_child_to_xml(child));
            }
            for song in &dir.child_songs {
                el.push(song_to_xml("child", song));
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            obj.insert("id".into(), dir.id.clone().into());
            obj.insert("name".into(), dir.name.clone().into());
            if let Some(parent) = &dir.parent {
                obj.insert("parent".into(), parent.clone().into());
            }
            let mut children = Vec::with_capacity(dir.child_folders.len() + dir.child_songs.len());
            for child in &dir.child_folders {
                children.push(dir_child_to_json(child));
            }
            for song in &dir.child_songs {
                children.push(song_to_json(song));
            }
            if !children.is_empty() {
                obj.insert("child".into(), Value::Array(children));
            }
            let mut root = json_envelope("ok");
            root.insert("directory".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getGenres`
pub fn genres(fmt: &WireFormat, list: &[GenreItem]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("genres");
            for g in list {
                wrap.push(
                    ns_el("genre")
                        .attr("songCount", g.song_count)
                        .attr("albumCount", g.album_count)
                        .text(g.name.as_str()),
                );
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let items: Vec<Value> = list
                .iter()
                .map(|g| {
                    json!({
                        "songCount": g.song_count,
                        "albumCount": g.album_count,
                        "value": g.name,
                    })
                })
                .collect();
            let mut root = json_envelope("ok");
            root.insert("genres".into(), json!({ "genre": items }));
            finish_json(fmt, root)
        }
    }
}

/// `getArtists`
pub fn artists(fmt: &WireFormat, data: &ArtistsResult) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("artists").attr("ignoredArticles", IGNORED_ARTICLES);
            for (letter, items) in &data.buckets {
                let mut idx = ns_el("index").attr("name", letter.as_str());
                for artist in items {
                    idx.push(artist_to_xml("artist", artist));
                }
                wrap.push(idx);
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let idx_list: Vec<Value> = data
                .buckets
                .iter()
                .map(|(letter, items)| {
                    let entries: Vec<Value> = items.iter().map(artist_to_json).collect();
                    json!({ "name": letter, "artist": entries })
                })
                .collect();
            let mut root = json_envelope("ok");
            root.insert(
                "artists".into(),
                json!({
                    "ignoredArticles": IGNORED_ARTICLES,
                    "index": idx_list,
                }),
            );
            finish_json(fmt, root)
        }
    }
}

/// `getArtist`
pub fn artist_detail(fmt: &WireFormat, detail: &ArtistDetail) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut el = artist_to_xml("artist", &detail.artist);
            for album in &detail.albums {
                el.push(album_to_xml("album", album, false));
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = artist_to_map(&detail.artist);
            let albums: Vec<Value> = detail.albums.iter().map(|a| album_to_json(a, false)).collect();
            obj.insert("album".into(), Value::Array(albums));
            let mut root = json_envelope("ok");
            root.insert("artist".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getAlbum`
pub fn album_detail(fmt: &WireFormat, detail: &AlbumDetail) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut el = album_to_xml("album", &detail.album, false);
            for song in &detail.songs {
                el.push(song_to_xml("song", song));
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = album_to_map(&detail.album, false);
            let songs: Vec<Value> = detail.songs.iter().map(song_to_json).collect();
            obj.insert("song".into(), Value::Array(songs));
            let mut root = json_envelope("ok");
            root.insert("album".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getSong`
pub fn song_detail(fmt: &WireFormat, song: &SongItem) -> RenderedReply {
    match fmt {
        WireFormat::Xml => finish_xml(&xml_envelope("ok").child(song_to_xml("song", song))),
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert("song".into(), song_to_json(song));
            finish_json(fmt, root)
        }
    }
}

/// `getAlbumList` (v1, `isDir: true` Child elements) and `getAlbumList2` (v2, AlbumID3 elements).
pub fn album_list(fmt: &WireFormat, v2: bool, albums: &[AlbumItem]) -> RenderedReply {
    let wrap_key = if v2 { "albumList2" } else { "albumList" };
    let legacy_child = !v2;
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el(wrap_key);
            for album in albums {
                wrap.push(album_to_xml("album", album, legacy_child));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let items: Vec<Value> = albums.iter().map(|a| album_to_json(a, legacy_child)).collect();
            let mut obj = Map::new();
            if !items.is_empty() {
                obj.insert("album".into(), Value::Array(items));
            }
            let mut root = json_envelope("ok");
            root.insert(wrap_key.into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getRandomSongs` (`randomSongs`) and `getSongsByGenre` (`songsByGenre`).
pub fn song_list(fmt: &WireFormat, wrapper: &str, songs: &[SongItem]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el(wrapper);
            for song in songs {
                wrap.push(song_to_xml("song", song));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let items: Vec<Value> = songs.iter().map(song_to_json).collect();
            let mut obj = Map::new();
            if !items.is_empty() {
                obj.insert("song".into(), Value::Array(items));
            }
            let mut root = json_envelope("ok");
            root.insert(wrapper.into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `search`, `search2`, and `search3`.
pub fn search_results(fmt: &WireFormat, version: u8, results: &SearchResults) -> RenderedReply {
    if version == 1 {
        return match fmt {
            WireFormat::Xml => {
                let mut wrap = ns_el("searchResult")
                    .attr("offset", 0)
                    .attr("totalHits", results.songs.len());
                for song in &results.songs {
                    wrap.push(song_to_xml("match", song));
                }
                finish_xml(&xml_envelope("ok").child(wrap))
            }
            WireFormat::Json | WireFormat::Jsonp(_) => {
                let items: Vec<Value> = results.songs.iter().map(song_to_json).collect();
                let mut obj = Map::new();
                obj.insert("offset".into(), 0.into());
                obj.insert("totalHits".into(), (items.len() as u64).into());
                if !items.is_empty() {
                    obj.insert("match".into(), Value::Array(items));
                }
                let mut root = json_envelope("ok");
                root.insert("searchResult".into(), Value::Object(obj));
                finish_json(fmt, root)
            }
        };
    }

    let wrap_key = if version == 3 {
        "searchResult3"
    } else {
        "searchResult2"
    };
    let legacy_child = version == 2;
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el(wrap_key);
            for artist in &results.artists {
                wrap.push(artist_to_xml("artist", artist));
            }
            for album in &results.albums {
                wrap.push(album_to_xml("album", album, legacy_child));
            }
            for song in &results.songs {
                wrap.push(song_to_xml("song", song));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            if !results.artists.is_empty() {
                obj.insert(
                    "artist".into(),
                    Value::Array(results.artists.iter().map(artist_to_json).collect()),
                );
            }
            if !results.albums.is_empty() {
                obj.insert(
                    "album".into(),
                    Value::Array(
                        results
                            .albums
                            .iter()
                            .map(|a| album_to_json(a, legacy_child))
                            .collect(),
                    ),
                );
            }
            if !results.songs.is_empty() {
                obj.insert(
                    "song".into(),
                    Value::Array(results.songs.iter().map(song_to_json).collect()),
                );
            }
            let mut root = json_envelope("ok");
            root.insert(wrap_key.into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getScanStatus` and `startScan`.
pub fn scan_status(
    fmt: &WireFormat,
    scanning: bool,
    count: u64,
    folder_count: u64,
    last_scan: Option<&str>,
) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let el = ns_el("scanStatus")
                .attr("scanning", if scanning { "true" } else { "false" })
                .attr("count", count)
                .attr("folderCount", folder_count)
                .attr_opt("lastScan", last_scan);
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            obj.insert("scanning".into(), scanning.into());
            obj.insert("count".into(), count.into());
            obj.insert("folderCount".into(), folder_count.into());
            if let Some(ts) = last_scan {
                obj.insert("lastScan".into(), ts.into());
            }
            let mut root = json_envelope("ok");
            root.insert("scanStatus".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// OpenSubsonic `getLyricsBySongId`.
pub fn lyrics_list(
    fmt: &WireFormat,
    found: Option<&LyricsResult>,
    artist: &str,
    title: &str,
    enhanced: bool,
) -> RenderedReply {
    let synced = found.filter(|f| f.has_synced());
    let timed: Vec<LyricLine> = synced
        .map(|f| LyricsText::parse_lrc(f.synced.as_deref().unwrap_or("")))
        .unwrap_or_default();
    let lines: Vec<(Option<i64>, String)> = match found {
        Some(f) if f.has_synced() => timed
            .iter()
            .map(|line| (Some(line.start_ms), line.text.clone()))
            .collect(),
        Some(f) if f.has_plain() => f
            .plain
            .as_deref()
            .unwrap_or("")
            .replace("\r\n", "\n")
            .split('\n')
            .map(|line| (None, line.trim().to_string()))
            .collect(),
        _ => Vec::new(),
    };
    let is_synced = synced.is_some();

    match fmt {
        WireFormat::Xml => {
            let mut list = ns_el("lyricsList");
            if !lines.is_empty() {
                let mut el =
                    ns_el("structuredLyrics")
                        .attr("lang", "xxx")
                        .attr("synced", if is_synced { "true" } else { "false" })
                        .attr("displayArtist", artist)
                        .attr("displayTitle", title)
                        .attr("offset", 0)
                        .children(lines.iter().map(|(start, text)| {
                            ns_el("line").attr_opt("start", *start).text(text.as_str())
                        }));
                if enhanced {
                    el.set_attr("kind", "main");
                    for (index, line) in timed.iter().enumerate() {
                        if line.words.is_empty() {
                            continue;
                        }
                        let mut cues = Vec::new();
                        for word in &line.words {
                            if word.to <= line.text.len()
                                && word.to > word.from
                                && let Some(val) = line.text.get(word.from..word.to)
                            {
                                cues.push(
                                    ns_el("cue")
                                        .attr("start", word.start_ms)
                                        .attr_opt("end", word.end_ms)
                                        .attr("byteStart", word.from)
                                        .attr("byteEnd", word.to - 1)
                                        .text(val),
                                );
                            }
                        }
                        if !cues.is_empty() {
                            el.push(
                                ns_el("cueLine")
                                    .attr("index", index)
                                    .attr("start", line.start_ms)
                                    .attr_opt("end", line.end_ms)
                                    .attr("value", line.text.as_str())
                                    .children(cues),
                            );
                        }
                    }
                }
                list.push(el);
            }
            finish_xml(&xml_envelope("ok").child(list))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut structured = Vec::new();
            if !lines.is_empty() {
                let mut entry = Map::new();
                entry.insert("lang".into(), "xxx".into());
                entry.insert("synced".into(), is_synced.into());
                entry.insert("displayArtist".into(), artist.into());
                entry.insert("displayTitle".into(), title.into());
                entry.insert("offset".into(), 0.into());
                entry.insert(
                    "line".into(),
                    Value::Array(
                        lines
                            .iter()
                            .map(|(start, text)| match start {
                                Some(ms) => json!({ "start": ms, "value": text }),
                                None => json!({ "value": text }),
                            })
                            .collect(),
                    ),
                );
                if enhanced {
                    entry.insert("kind".into(), "main".into());
                    let mut cue_lines = Vec::new();
                    for (index, line) in timed.iter().enumerate() {
                        if line.words.is_empty() {
                            continue;
                        }
                        let mut cues = Vec::new();
                        for word in &line.words {
                            if word.to <= line.text.len()
                                && word.to > word.from
                                && let Some(val) = line.text.get(word.from..word.to)
                            {
                                let mut w = Map::new();
                                w.insert("start".into(), word.start_ms.into());
                                if let Some(end) = word.end_ms {
                                    w.insert("end".into(), end.into());
                                }
                                w.insert("byteStart".into(), (word.from as u64).into());
                                w.insert("byteEnd".into(), ((word.to - 1) as u64).into());
                                w.insert("value".into(), val.into());
                                cues.push(Value::Object(w));
                            }
                        }
                        if !cues.is_empty() {
                            let mut cl = Map::new();
                            cl.insert("index".into(), (index as u64).into());
                            cl.insert("start".into(), line.start_ms.into());
                            if let Some(end) = line.end_ms {
                                cl.insert("end".into(), end.into());
                            }
                            cl.insert("value".into(), line.text.clone().into());
                            cl.insert("cue".into(), Value::Array(cues));
                            cue_lines.push(Value::Object(cl));
                        }
                    }
                    if !cue_lines.is_empty() {
                        entry.insert("cueLine".into(), Value::Array(cue_lines));
                    }
                }
                structured.push(Value::Object(entry));
            }
            let mut root = json_envelope("ok");
            root.insert("lyricsList".into(), json!({ "structuredLyrics": structured }));
            finish_json(fmt, root)
        }
    }
}

/// Legacy Subsonic `getLyrics`.
pub fn legacy_lyrics(
    fmt: &WireFormat,
    found: Option<&LyricsResult>,
    artist: &str,
    title: &str,
) -> RenderedReply {
    let text = match found {
        Some(f) if !f.instrumental => LyricsText::plain_text(f),
        _ => String::new(),
    };
    match fmt {
        WireFormat::Xml => {
            let mut el = ns_el("lyrics").text(text.as_str());
            if !text.is_empty() {
                el.set_attr("artist", artist);
                el.set_attr("title", title);
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            obj.insert("value".into(), text.clone().into());
            if !text.is_empty() {
                obj.insert("artist".into(), artist.into());
                obj.insert("title".into(), title.into());
            }
            let mut root = json_envelope("ok");
            root.insert("lyrics".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `tokenInfo`
pub fn token_info(fmt: &WireFormat, username: &str) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let el = ns_el("tokenInfo").attr("username", username);
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert("tokenInfo".into(), json!({ "username": username }));
            finish_json(fmt, root)
        }
    }
}

/// `getUser`
pub fn user_detail(fmt: &WireFormat, user: &UserSummary) -> RenderedReply {
    match fmt {
        WireFormat::Xml => finish_xml(&xml_envelope("ok").child(user_to_xml(user))),
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert("user".into(), user_to_json(user));
            finish_json(fmt, root)
        }
    }
}

/// `getUsers`
pub fn users_list(fmt: &WireFormat, users: &[UserSummary]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("users");
            for u in users {
                wrap.push(user_to_xml(u));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let items: Vec<Value> = users.iter().map(user_to_json).collect();
            let mut root = json_envelope("ok");
            root.insert("users".into(), json!({ "user": items }));
            finish_json(fmt, root)
        }
    }
}

/// `getStarred` (v1) and `getStarred2` (v2).
pub fn starred(
    fmt: &WireFormat,
    v2: bool,
    artists: &[ArtistItem],
    albums: &[AlbumItem],
    songs: &[SongItem],
) -> RenderedReply {
    let wrap_key = if v2 { "starred2" } else { "starred" };
    let legacy_child = !v2;
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el(wrap_key);
            for artist in artists {
                wrap.push(artist_to_xml("artist", artist));
            }
            for album in albums {
                wrap.push(album_to_xml("album", album, legacy_child));
            }
            for song in songs {
                wrap.push(song_to_xml("song", song));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            if !artists.is_empty() {
                obj.insert(
                    "artist".into(),
                    Value::Array(artists.iter().map(artist_to_json).collect()),
                );
            }
            if !albums.is_empty() {
                obj.insert(
                    "album".into(),
                    Value::Array(albums.iter().map(|a| album_to_json(a, legacy_child)).collect()),
                );
            }
            if !songs.is_empty() {
                obj.insert(
                    "song".into(),
                    Value::Array(songs.iter().map(song_to_json).collect()),
                );
            }
            let mut root = json_envelope("ok");
            root.insert(wrap_key.into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

fn stable_player_id(player_id: &str) -> i32 {
    if let Ok(n) = player_id.trim().parse::<i32>()
        && n > 0
    {
        return n;
    }
    // FNV-1a 32-bit hash folded to positive 31-bit integer (Subsonic XSD `xs:int`).
    let mut hash: u32 = 2_166_136_261;
    for b in player_id.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(16_777_619);
    }
    ((hash & 0x7FFF_FFFF) as i32).max(1)
}

/// `getNowPlaying`
pub fn now_playing(fmt: &WireFormat, entries: &[(SongItem, NowPlayingSnapshot)]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("nowPlaying");
            for (song, snap) in entries {
                let mut el = song_to_xml("entry", song);
                el.set_attr("username", snap.username.as_str());
                el.set_attr("minutesAgo", snap.minutes_ago);
                el.set_attr("playerId", stable_player_id(&snap.player_id));
                el.set_attr("playerName", snap.player_name.as_str());
                wrap.push(el);
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let items: Vec<Value> = entries
                .iter()
                .map(|(song, snap)| {
                    let mut obj = song_to_map(song);
                    obj.insert("username".into(), snap.username.clone().into());
                    obj.insert("minutesAgo".into(), snap.minutes_ago.into());
                    obj.insert("playerId".into(), stable_player_id(&snap.player_id).into());
                    obj.insert("playerName".into(), snap.player_name.clone().into());
                    Value::Object(obj)
                })
                .collect();
            let mut obj = Map::new();
            if !items.is_empty() {
                obj.insert("entry".into(), Value::Array(items));
            }
            let mut root = json_envelope("ok");
            root.insert("nowPlaying".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getPlaylists`
pub fn playlists(fmt: &WireFormat, items: &[PlaylistView]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("playlists");
            for pl in items {
                wrap.push(playlist_to_xml(pl));
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let list: Vec<Value> = items.iter().map(|p| Value::Object(playlist_to_map(p))).collect();
            let mut obj = Map::new();
            if !list.is_empty() {
                obj.insert("playlist".into(), Value::Array(list));
            }
            let mut root = json_envelope("ok");
            root.insert("playlists".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getPlaylist` and `createPlaylist`
pub fn playlist_detail(fmt: &WireFormat, item: &PlaylistView, entries: &[SongItem]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut el = playlist_to_xml(item);
            for song in entries {
                el.push(song_to_xml("entry", song));
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = playlist_to_map(item);
            let songs: Vec<Value> = entries.iter().map(song_to_json).collect();
            if !songs.is_empty() {
                obj.insert("entry".into(), Value::Array(songs));
            }
            let mut root = json_envelope("ok");
            root.insert("playlist".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getPlayQueue` and `getPlayQueueByIndex`
pub fn play_queue(fmt: &WireFormat, by_index: bool, queue: Option<&PlayQueueView>) -> RenderedReply {
    let key = if by_index { "playQueueByIndex" } else { "playQueue" };
    let Some(q) = queue else {
        return ok_empty(fmt);
    };
    match fmt {
        WireFormat::Xml => {
            let mut el = ns_el(key)
                .attr("position", q.position_ms)
                .attr("username", q.username.as_str())
                .attr("changed", q.changed.as_str())
                .attr("changedBy", q.changed_by.as_str());
            if by_index {
                if let Some(idx) = q.current_index {
                    el.set_attr("currentIndex", idx);
                }
            } else if let Some(cur) = q.current_id.as_deref() {
                el.set_attr("current", cur);
            }
            for song in &q.entries {
                el.push(song_to_xml("entry", song));
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut obj = Map::new();
            if by_index {
                if let Some(idx) = q.current_index {
                    obj.insert("currentIndex".into(), idx.into());
                }
            } else if let Some(cur) = q.current_id.as_deref() {
                obj.insert("current".into(), cur.into());
            }
            obj.insert("position".into(), q.position_ms.into());
            obj.insert("username".into(), q.username.clone().into());
            obj.insert("changed".into(), q.changed.clone().into());
            obj.insert("changedBy".into(), q.changed_by.clone().into());
            if !q.entries.is_empty() {
                obj.insert(
                    "entry".into(),
                    Value::Array(q.entries.iter().map(song_to_json).collect()),
                );
            }
            let mut root = json_envelope("ok");
            root.insert(key.into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getBookmarks`
pub fn bookmarks(fmt: &WireFormat, items: &[(BookmarkRecord, SongItem)]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("bookmarks");
            for (bm, song) in items {
                let mut el = ns_el("bookmark")
                    .attr("position", bm.position_ms)
                    .attr("username", bm.username.as_str())
                    .attr("created", bm.created_utc.as_str())
                    .attr("changed", bm.updated_utc.as_str());
                if !bm.comment.is_empty() {
                    el.set_attr("comment", bm.comment.as_str());
                }
                el.push(song_to_xml("entry", song));
                wrap.push(el);
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let list: Vec<Value> = items
                .iter()
                .map(|(bm, song)| {
                    let mut obj = Map::new();
                    obj.insert("position".into(), bm.position_ms.into());
                    obj.insert("username".into(), bm.username.clone().into());
                    if !bm.comment.is_empty() {
                        obj.insert("comment".into(), bm.comment.clone().into());
                    }
                    obj.insert("created".into(), bm.created_utc.clone().into());
                    obj.insert("changed".into(), bm.updated_utc.clone().into());
                    obj.insert("entry".into(), song_to_json(song));
                    Value::Object(obj)
                })
                .collect();
            let mut obj = Map::new();
            if !list.is_empty() {
                obj.insert("bookmark".into(), Value::Array(list));
            }
            let mut root = json_envelope("ok");
            root.insert("bookmarks".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getShares` and `createShare`
pub fn shares(fmt: &WireFormat, items: &[ShareView]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("shares");
            for sh in items {
                let mut el = ns_el("share")
                    .attr("id", sh.id.as_str())
                    .attr("url", sh.url.as_str())
                    .attr("username", sh.username.as_str())
                    .attr("created", sh.created.as_str())
                    .attr("visitCount", sh.visit_count);
                if !sh.description.is_empty() {
                    el.set_attr("description", sh.description.as_str());
                }
                if let Some(exp) = sh.expires.as_deref() {
                    el.set_attr("expires", exp);
                }
                for song in &sh.entries {
                    el.push(song_to_xml("entry", song));
                }
                wrap.push(el);
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let list: Vec<Value> = items
                .iter()
                .map(|sh| {
                    let mut obj = Map::new();
                    obj.insert("id".into(), sh.id.clone().into());
                    obj.insert("url".into(), sh.url.clone().into());
                    if !sh.description.is_empty() {
                        obj.insert("description".into(), sh.description.clone().into());
                    }
                    obj.insert("username".into(), sh.username.clone().into());
                    obj.insert("created".into(), sh.created.clone().into());
                    if let Some(exp) = sh.expires.as_deref() {
                        obj.insert("expires".into(), exp.into());
                    }
                    obj.insert("visitCount".into(), sh.visit_count.into());
                    if !sh.entries.is_empty() {
                        obj.insert(
                            "entry".into(),
                            Value::Array(sh.entries.iter().map(song_to_json).collect()),
                        );
                    }
                    Value::Object(obj)
                })
                .collect();
            let mut obj = Map::new();
            if !list.is_empty() {
                obj.insert("share".into(), Value::Array(list));
            }
            let mut root = json_envelope("ok");
            root.insert("shares".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// `getInternetRadioStations`
pub fn internet_radio_stations(fmt: &WireFormat, items: &[InternetRadioRecord]) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut wrap = ns_el("internetRadioStations");
            for st in items {
                let mut el = ns_el("internetRadioStation")
                    .attr("id", st.id.as_str())
                    .attr("name", st.name.as_str())
                    .attr("streamUrl", st.stream_url.as_str());
                if !st.homepage_url.is_empty() {
                    el.set_attr("homePageUrl", st.homepage_url.as_str());
                }
                wrap.push(el);
            }
            finish_xml(&xml_envelope("ok").child(wrap))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let list: Vec<Value> = items
                .iter()
                .map(|st| {
                    let mut obj = Map::new();
                    obj.insert("id".into(), st.id.clone().into());
                    obj.insert("name".into(), st.name.clone().into());
                    obj.insert("streamUrl".into(), st.stream_url.clone().into());
                    if !st.homepage_url.is_empty() {
                        obj.insert("homePageUrl".into(), st.homepage_url.clone().into());
                    }
                    Value::Object(obj)
                })
                .collect();
            let mut obj = Map::new();
            if !list.is_empty() {
                obj.insert("internetRadioStation".into(), Value::Array(list));
            }
            let mut root = json_envelope("ok");
            root.insert("internetRadioStations".into(), Value::Object(obj));
            finish_json(fmt, root)
        }
    }
}

/// OpenSubsonic `getTranscodeDecision`
pub fn transcode_decision(fmt: &WireFormat, decision: Value) -> RenderedReply {
    match fmt {
        WireFormat::Xml => {
            let mut el = ns_el("transcodeDecision");
            if let Some(obj) = decision.as_object() {
                if let Some(v) = obj.get("canDirectPlay").and_then(Value::as_bool) {
                    el.set_attr("canDirectPlay", bool_str(v));
                }
                if let Some(v) = obj.get("canTranscode").and_then(Value::as_bool) {
                    el.set_attr("canTranscode", bool_str(v));
                }
                if let Some(v) = obj.get("transcodeParams").and_then(Value::as_str) {
                    el.set_attr("transcodeParams", v);
                }
                if let Some(v) = obj.get("errorReason").and_then(Value::as_str) {
                    el.set_attr("errorReason", v);
                }
                if let Some(reasons) = obj.get("transcodeReason").and_then(Value::as_array) {
                    for r in reasons {
                        if let Some(s) = r.as_str() {
                            el.push(ns_el("transcodeReason").text(s));
                        }
                    }
                }
                if let Some(src) = obj.get("sourceStream").and_then(Value::as_object) {
                    el.push(stream_details_xml("sourceStream", src));
                }
                if let Some(tr) = obj.get("transcodeStream").and_then(Value::as_object) {
                    el.push(stream_details_xml("transcodeStream", tr));
                }
            }
            finish_xml(&xml_envelope("ok").child(el))
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let mut root = json_envelope("ok");
            root.insert("transcodeDecision".into(), decision);
            finish_json(fmt, root)
        }
    }
}

fn stream_details_xml(tag: &str, obj: &Map<String, Value>) -> XElement {
    let mut el = ns_el(tag);
    for (k, v) in obj {
        match v {
            Value::String(s) => el.set_attr(k.as_str(), s.as_str()),
            Value::Number(n) => el.set_attr(k.as_str(), n.to_string()),
            Value::Bool(b) => el.set_attr(k.as_str(), bool_str(*b)),
            _ => {}
        }
    }
    el
}

fn playlist_to_map(pl: &PlaylistView) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("id".into(), pl.id.clone().into());
    obj.insert("name".into(), pl.name.clone().into());
    if !pl.comment.is_empty() {
        obj.insert("comment".into(), pl.comment.clone().into());
    }
    obj.insert("owner".into(), pl.owner.clone().into());
    obj.insert("public".into(), pl.public.into());
    obj.insert("songCount".into(), (pl.song_count as u64).into());
    obj.insert("duration".into(), pl.duration.into());
    obj.insert("created".into(), pl.created.clone().into());
    obj.insert("changed".into(), pl.changed.clone().into());
    obj.insert("coverArt".into(), pl.cover_art.clone().into());
    if let Some(rules) = &pl.smart_rules {
        obj.insert("octoSmart".into(), true.into());
        obj.insert("octoRules".into(), rules.clone());
    }
    obj
}

fn playlist_to_xml(pl: &PlaylistView) -> XElement {
    let mut el = ns_el("playlist")
        .attr("id", pl.id.as_str())
        .attr("name", pl.name.as_str())
        .attr("owner", pl.owner.as_str())
        .attr("public", bool_str(pl.public))
        .attr("songCount", pl.song_count)
        .attr("duration", pl.duration)
        .attr("created", pl.created.as_str())
        .attr("changed", pl.changed.as_str())
        .attr("coverArt", pl.cover_art.as_str());
    if !pl.comment.is_empty() {
        el.set_attr("comment", pl.comment.as_str());
    }
    if let Some(rules) = &pl.smart_rules {
        el.set_attr("octoSmart", "true");
        el.set_attr("octoRules", rules.to_string());
    }
    el
}

fn dir_child_to_json(child: &DirectoryChildFolder) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), child.id.clone().into());
    if let Some(parent) = &child.parent {
        obj.insert("parent".into(), parent.clone().into());
    }
    obj.insert("isDir".into(), true.into());
    obj.insert("title".into(), child.title.clone().into());
    if let Some(album) = &child.album {
        obj.insert("album".into(), album.clone().into());
    }
    if let Some(artist) = &child.artist {
        obj.insert("artist".into(), artist.clone().into());
    }
    if let Some(cover) = &child.cover_art {
        obj.insert("coverArt".into(), cover.clone().into());
    }
    if let Some(year) = child.year.filter(|y| *y > 0) {
        obj.insert("year".into(), year.into());
    }
    if let Some(genre) = child.genre.as_deref().filter(|g| !g.is_empty()) {
        obj.insert("genre".into(), genre.into());
    }
    if let Some(created) = child.created.as_deref().filter(|c| !c.is_empty()) {
        obj.insert("created".into(), created.into());
    }
    Value::Object(obj)
}

fn dir_child_to_xml(child: &DirectoryChildFolder) -> XElement {
    ns_el("child")
        .attr("id", child.id.as_str())
        .attr_opt("parent", child.parent.as_deref())
        .attr("isDir", "true")
        .attr("title", child.title.as_str())
        .attr_opt("album", child.album.as_deref())
        .attr_opt("artist", child.artist.as_deref())
        .attr_opt("coverArt", child.cover_art.as_deref())
        .attr_opt("year", child.year.filter(|y| *y > 0))
        .attr_opt("genre", child.genre.as_deref().filter(|g| !g.is_empty()))
        .attr_opt("created", child.created.as_deref().filter(|c| !c.is_empty()))
}

fn artist_to_map(artist: &ArtistItem) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("id".into(), artist.id.clone().into());
    obj.insert("name".into(), artist.name.clone().into());
    obj.insert("coverArt".into(), artist.cover_art.clone().into());
    obj.insert("albumCount".into(), artist.album_count.into());
    if !artist.sort_name.is_empty() {
        obj.insert("sortName".into(), artist.sort_name.clone().into());
    }
    if !artist.mbz_artist_id.is_empty() {
        obj.insert("musicBrainzId".into(), artist.mbz_artist_id.clone().into());
    }
    if let Some(starred) = artist.starred.as_deref() {
        obj.insert("starred".into(), starred.into());
    }
    if artist.user_rating > 0 {
        obj.insert("userRating".into(), artist.user_rating.into());
    }
    if artist.play_count > 0 {
        obj.insert("playCount".into(), artist.play_count.into());
    }
    if let Some(played) = artist.played.as_deref() {
        obj.insert("played".into(), played.into());
    }
    obj
}

fn artist_to_json(artist: &ArtistItem) -> Value {
    Value::Object(artist_to_map(artist))
}

fn artist_to_xml(tag: &str, artist: &ArtistItem) -> XElement {
    let mut el = ns_el(tag)
        .attr("id", artist.id.as_str())
        .attr("name", artist.name.as_str())
        .attr("coverArt", artist.cover_art.as_str())
        .attr("albumCount", artist.album_count);
    if !artist.sort_name.is_empty() {
        el.set_attr("sortName", artist.sort_name.as_str());
    }
    if !artist.mbz_artist_id.is_empty() {
        el.set_attr("musicBrainzId", artist.mbz_artist_id.as_str());
    }
    if let Some(starred) = artist.starred.as_deref() {
        el.set_attr("starred", starred);
    }
    if artist.user_rating > 0 {
        el.set_attr("userRating", artist.user_rating);
    }
    if artist.play_count > 0 {
        el.set_attr("playCount", artist.play_count);
    }
    if let Some(played) = artist.played.as_deref() {
        el.set_attr("played", played);
    }
    el
}

fn album_to_map(album: &AlbumItem, legacy_child: bool) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("id".into(), album.id.clone().into());
    obj.insert("name".into(), album.name.clone().into());
    if legacy_child {
        obj.insert("title".into(), album.name.clone().into());
        obj.insert("album".into(), album.name.clone().into());
        obj.insert("isDir".into(), true.into());
    }
    obj.insert("artist".into(), album.artist.clone().into());
    if !album.artist_id.is_empty() {
        obj.insert("artistId".into(), album.artist_id.clone().into());
    }
    obj.insert("coverArt".into(), album.cover_art.clone().into());
    obj.insert("songCount".into(), album.song_count.into());
    obj.insert("duration".into(), album.duration.into());
    obj.insert("created".into(), album.created.clone().into());
    if album.year > 0 {
        obj.insert("year".into(), album.year.into());
    }
    if !album.genre.is_empty() {
        obj.insert("genre".into(), album.genre.clone().into());
    }
    if !album.genres.is_empty() {
        let genres: Vec<Value> = album.genres.iter().map(|g| json!({ "name": g })).collect();
        obj.insert("genres".into(), Value::Array(genres));
    }
    obj.insert("isCompilation".into(), album.compilation.into());
    obj.insert("displayArtist".into(), album.artist.clone().into());
    if !album.explicit_status.is_empty() {
        obj.insert("explicitStatus".into(), album.explicit_status.clone().into());
    }
    if !album.mbz_album_id.is_empty() {
        obj.insert("musicBrainzId".into(), album.mbz_album_id.clone().into());
    }
    if !album.sort_name.is_empty() {
        obj.insert("sortName".into(), album.sort_name.clone().into());
    }
    if !album.artist_id.is_empty() {
        obj.insert(
            "artists".into(),
            json!([{ "id": album.artist_id, "name": album.artist }]),
        );
    }
    if let Some(date) = parse_item_date(&album.release_date) {
        obj.insert("releaseDate".into(), date);
    }
    if let Some(date) = parse_item_date(&album.original_date) {
        obj.insert("originalReleaseDate".into(), date);
    }
    if let Some(starred) = album.starred.as_deref() {
        obj.insert("starred".into(), starred.into());
    }
    if album.user_rating > 0 {
        obj.insert("userRating".into(), album.user_rating.into());
    }
    if album.play_count > 0 {
        obj.insert("playCount".into(), album.play_count.into());
    }
    if let Some(played) = album.played.as_deref() {
        obj.insert("played".into(), played.into());
    }
    obj
}

fn album_to_json(album: &AlbumItem, legacy_child: bool) -> Value {
    Value::Object(album_to_map(album, legacy_child))
}

fn album_to_xml(tag: &str, album: &AlbumItem, legacy_child: bool) -> XElement {
    let mut el = ns_el(tag)
        .attr("id", album.id.as_str())
        .attr("name", album.name.as_str());
    if legacy_child {
        el.set_attr("title", album.name.as_str());
        el.set_attr("album", album.name.as_str());
        el.set_attr("isDir", "true");
    }
    el.set_attr("artist", album.artist.as_str());
    if !album.artist_id.is_empty() {
        el.set_attr("artistId", album.artist_id.as_str());
    }
    el.set_attr("coverArt", album.cover_art.as_str());
    el.set_attr("songCount", album.song_count);
    el.set_attr("duration", album.duration);
    el.set_attr("created", album.created.as_str());
    if album.year > 0 {
        el.set_attr("year", album.year);
    }
    if !album.genre.is_empty() {
        el.set_attr("genre", album.genre.as_str());
    }
    el.set_attr("isCompilation", if album.compilation { "true" } else { "false" });
    el.set_attr("displayArtist", album.artist.as_str());
    if !album.explicit_status.is_empty() {
        el.set_attr("explicitStatus", album.explicit_status.as_str());
    }
    if !album.mbz_album_id.is_empty() {
        el.set_attr("musicBrainzId", album.mbz_album_id.as_str());
    }
    if !album.sort_name.is_empty() {
        el.set_attr("sortName", album.sort_name.as_str());
    }
    if let Some(starred) = album.starred.as_deref() {
        el.set_attr("starred", starred);
    }
    if album.user_rating > 0 {
        el.set_attr("userRating", album.user_rating);
    }
    if album.play_count > 0 {
        el.set_attr("playCount", album.play_count);
    }
    if let Some(played) = album.played.as_deref() {
        el.set_attr("played", played);
    }
    for g in &album.genres {
        el.push(ns_el("genres").attr("name", g.as_str()));
    }
    if !album.artist_id.is_empty() {
        el.push(
            ns_el("artists")
                .attr("id", album.artist_id.as_str())
                .attr("name", album.artist.as_str()),
        );
    }
    if let Some(rel) = item_date_xml("releaseDate", &album.release_date) {
        el.push(rel);
    }
    if let Some(orig) = item_date_xml("originalReleaseDate", &album.original_date) {
        el.push(orig);
    }
    el
}

fn song_to_map(song: &SongItem) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("id".into(), song.id.clone().into());
    if !song.parent.is_empty() {
        obj.insert("parent".into(), song.parent.clone().into());
    }
    obj.insert("isDir".into(), false.into());
    obj.insert("title".into(), song.title.clone().into());
    obj.insert("album".into(), song.album.clone().into());
    obj.insert("artist".into(), song.artist.clone().into());
    if song.track > 0 {
        obj.insert("track".into(), song.track.into());
    }
    if song.year > 0 {
        obj.insert("year".into(), song.year.into());
    }
    if !song.genre.is_empty() {
        obj.insert("genre".into(), song.genre.clone().into());
    }
    obj.insert("coverArt".into(), song.cover_art.clone().into());
    obj.insert("size".into(), song.size.into());
    obj.insert("contentType".into(), song.content_type.clone().into());
    obj.insert("suffix".into(), song.suffix.clone().into());
    obj.insert("duration".into(), song.duration.into());
    obj.insert("bitRate".into(), song.bit_rate.into());
    obj.insert("path".into(), song.path.clone().into());
    if song.disc_number > 0 {
        obj.insert("discNumber".into(), song.disc_number.into());
    }
    obj.insert("created".into(), song.created.clone().into());
    if !song.album_id.is_empty() {
        obj.insert("albumId".into(), song.album_id.clone().into());
    }
    if !song.artist_id.is_empty() {
        obj.insert("artistId".into(), song.artist_id.clone().into());
    }
    obj.insert("type".into(), "music".into());
    obj.insert("mediaType".into(), "song".into());
    obj.insert("isVideo".into(), false.into());
    if let Some(bit_depth) = song.bit_depth.filter(|&d| d > 0) {
        obj.insert("bitDepth".into(), bit_depth.into());
    }
    if song.sampling_rate > 0 {
        obj.insert("samplingRate".into(), song.sampling_rate.into());
    }
    if song.channel_count > 0 {
        obj.insert("channelCount".into(), song.channel_count.into());
    }
    obj.insert("displayArtist".into(), song.artist.clone().into());
    obj.insert("displayAlbumArtist".into(), song.album_artist.clone().into());
    if !song.genres.is_empty() {
        let genres: Vec<Value> = song.genres.iter().map(|g| json!({ "name": g })).collect();
        obj.insert("genres".into(), Value::Array(genres));
    }
    if !song.explicit_status.is_empty() {
        obj.insert("explicitStatus".into(), song.explicit_status.clone().into());
    }
    if !song.mbz_recording_id.is_empty() {
        obj.insert("musicBrainzId".into(), song.mbz_recording_id.clone().into());
    }
    if !song.replay_gain.is_empty() {
        let mut rg = Map::new();
        if let Some(v) = song.replay_gain.track_gain {
            rg.insert("trackGain".into(), json!(v));
        }
        if let Some(v) = song.replay_gain.track_peak {
            rg.insert("trackPeak".into(), json!(v));
        }
        if let Some(v) = song.replay_gain.album_gain {
            rg.insert("albumGain".into(), json!(v));
        }
        if let Some(v) = song.replay_gain.album_peak {
            rg.insert("albumPeak".into(), json!(v));
        }
        obj.insert("replayGain".into(), Value::Object(rg));
    } else {
        obj.insert("replayGain".into(), Value::Object(Map::new()));
    }
    if let Some(bpm) = song.bpm.filter(|&b| b > 0) {
        obj.insert("bpm".into(), bpm.into());
    }
    if !song.comment.is_empty() {
        obj.insert("comment".into(), song.comment.clone().into());
    }
    if !song.sort_name.is_empty() {
        obj.insert("sortName".into(), song.sort_name.clone().into());
    }
    if !song.artist_id.is_empty() {
        obj.insert(
            "artists".into(),
            json!([{ "id": song.artist_id, "name": song.artist }]),
        );
    }
    if let Some(starred) = song.starred.as_deref() {
        obj.insert("starred".into(), starred.into());
    }
    if song.user_rating > 0 {
        obj.insert("userRating".into(), song.user_rating.into());
    }
    if song.play_count > 0 {
        obj.insert("playCount".into(), song.play_count.into());
    }
    if let Some(played) = song.played.as_deref() {
        obj.insert("played".into(), played.into());
    }
    obj
}

fn song_to_json(song: &SongItem) -> Value {
    Value::Object(song_to_map(song))
}

fn song_to_xml(tag: &str, song: &SongItem) -> XElement {
    let mut el = ns_el(tag).attr("id", song.id.as_str());
    if !song.parent.is_empty() {
        el.set_attr("parent", song.parent.as_str());
    }
    el.set_attr("isDir", "false");
    el.set_attr("title", song.title.as_str());
    el.set_attr("album", song.album.as_str());
    el.set_attr("artist", song.artist.as_str());
    if song.track > 0 {
        el.set_attr("track", song.track);
    }
    if song.year > 0 {
        el.set_attr("year", song.year);
    }
    if !song.genre.is_empty() {
        el.set_attr("genre", song.genre.as_str());
    }
    el.set_attr("coverArt", song.cover_art.as_str());
    el.set_attr("size", song.size);
    el.set_attr("contentType", song.content_type.as_str());
    el.set_attr("suffix", song.suffix.as_str());
    el.set_attr("duration", song.duration);
    el.set_attr("bitRate", song.bit_rate);
    el.set_attr("path", song.path.as_str());
    if song.disc_number > 0 {
        el.set_attr("discNumber", song.disc_number);
    }
    el.set_attr("created", song.created.as_str());
    if !song.album_id.is_empty() {
        el.set_attr("albumId", song.album_id.as_str());
    }
    if !song.artist_id.is_empty() {
        el.set_attr("artistId", song.artist_id.as_str());
    }
    el.set_attr("type", "music");
    el.set_attr("mediaType", "song");
    el.set_attr("isVideo", "false");
    if let Some(bit_depth) = song.bit_depth.filter(|&d| d > 0) {
        el.set_attr("bitDepth", bit_depth);
    }
    if song.sampling_rate > 0 {
        el.set_attr("samplingRate", song.sampling_rate);
    }
    if song.channel_count > 0 {
        el.set_attr("channelCount", song.channel_count);
    }
    el.set_attr("displayArtist", song.artist.as_str());
    el.set_attr("displayAlbumArtist", song.album_artist.as_str());
    if !song.explicit_status.is_empty() {
        el.set_attr("explicitStatus", song.explicit_status.as_str());
    }
    if !song.mbz_recording_id.is_empty() {
        el.set_attr("musicBrainzId", song.mbz_recording_id.as_str());
    }
    if let Some(bpm) = song.bpm.filter(|&b| b > 0) {
        el.set_attr("bpm", bpm);
    }
    if !song.comment.is_empty() {
        el.set_attr("comment", song.comment.as_str());
    }
    if !song.sort_name.is_empty() {
        el.set_attr("sortName", song.sort_name.as_str());
    }
    if let Some(starred) = song.starred.as_deref() {
        el.set_attr("starred", starred);
    }
    if song.user_rating > 0 {
        el.set_attr("userRating", song.user_rating);
    }
    if song.play_count > 0 {
        el.set_attr("playCount", song.play_count);
    }
    if let Some(played) = song.played.as_deref() {
        el.set_attr("played", played);
    }
    for g in &song.genres {
        el.push(ns_el("genres").attr("name", g.as_str()));
    }
    if !song.artist_id.is_empty() {
        el.push(
            ns_el("artists")
                .attr("id", song.artist_id.as_str())
                .attr("name", song.artist.as_str()),
        );
    }
    let mut rg = ns_el("replayGain");
    if let Some(v) = song.replay_gain.track_gain {
        rg.set_attr("trackGain", v.to_string());
    }
    if let Some(v) = song.replay_gain.track_peak {
        rg.set_attr("trackPeak", v.to_string());
    }
    if let Some(v) = song.replay_gain.album_gain {
        rg.set_attr("albumGain", v.to_string());
    }
    if let Some(v) = song.replay_gain.album_peak {
        rg.set_attr("albumPeak", v.to_string());
    }
    el.push(rg);
    el
}

fn user_to_json(user: &UserSummary) -> Value {
    let mut obj = Map::new();
    obj.insert("username".into(), user.username.clone().into());
    if !user.email.is_empty() {
        obj.insert("email".into(), user.email.clone().into());
    }
    obj.insert("scrobblingEnabled".into(), user.roles.scrobbling_enabled.into());
    obj.insert("maxBitRate".into(), user.roles.max_bit_rate.into());
    obj.insert("adminRole".into(), user.is_admin.into());
    obj.insert("settingsRole".into(), user.is_admin.into());
    obj.insert("downloadRole".into(), user.roles.download_role.into());
    obj.insert("uploadRole".into(), user.roles.upload_role.into());
    obj.insert("playlistRole".into(), user.roles.playlist_role.into());
    obj.insert("coverArtRole".into(), user.roles.cover_art_role.into());
    obj.insert("commentRole".into(), user.roles.comment_role.into());
    obj.insert("podcastRole".into(), user.roles.podcast_role.into());
    obj.insert("streamRole".into(), user.roles.stream_role.into());
    obj.insert("jukeboxRole".into(), user.roles.jukebox_role.into());
    obj.insert("shareRole".into(), user.roles.share_role.into());
    obj.insert(
        "videoConversionRole".into(),
        user.roles.video_conversion_role.into(),
    );
    obj.insert("folder".into(), json!(user.library_ids));
    Value::Object(obj)
}

fn user_to_xml(user: &UserSummary) -> XElement {
    let mut el = ns_el("user").attr("username", user.username.as_str());
    if !user.email.is_empty() {
        el.set_attr("email", user.email.as_str());
    }
    el.set_attr("scrobblingEnabled", bool_str(user.roles.scrobbling_enabled));
    el.set_attr("maxBitRate", user.roles.max_bit_rate);
    el.set_attr("adminRole", bool_str(user.is_admin));
    el.set_attr("settingsRole", bool_str(user.is_admin));
    el.set_attr("downloadRole", bool_str(user.roles.download_role));
    el.set_attr("uploadRole", bool_str(user.roles.upload_role));
    el.set_attr("playlistRole", bool_str(user.roles.playlist_role));
    el.set_attr("coverArtRole", bool_str(user.roles.cover_art_role));
    el.set_attr("commentRole", bool_str(user.roles.comment_role));
    el.set_attr("podcastRole", bool_str(user.roles.podcast_role));
    el.set_attr("streamRole", bool_str(user.roles.stream_role));
    el.set_attr("jukeboxRole", bool_str(user.roles.jukebox_role));
    el.set_attr("shareRole", bool_str(user.roles.share_role));
    el.set_attr("videoConversionRole", bool_str(user.roles.video_conversion_role));
    for folder_id in &user.library_ids {
        el.push(ns_el("folder").text(folder_id.to_string()));
    }
    el
}

fn bool_str(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

fn parse_item_date(raw: &str) -> Option<Value> {
    let (y, m, d) = split_date_parts(raw)?;
    let mut obj = Map::new();
    obj.insert("year".into(), y.into());
    if let Some(m) = m {
        obj.insert("month".into(), m.into());
    }
    if let Some(d) = d {
        obj.insert("day".into(), d.into());
    }
    Some(Value::Object(obj))
}

fn item_date_xml(tag: &str, raw: &str) -> Option<XElement> {
    let (y, m, d) = split_date_parts(raw)?;
    let mut el = ns_el(tag).attr("year", y);
    if let Some(m) = m {
        el.set_attr("month", m);
    }
    if let Some(d) = d {
        el.set_attr("day", d);
    }
    Some(el)
}

fn split_date_parts(raw: &str) -> Option<(i64, Option<i64>, Option<i64>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('-');
    let year: i64 = parts.next()?.parse().ok().filter(|&y| y > 0)?;
    let month: Option<i64> = parts
        .next()
        .and_then(|p| p.parse().ok())
        .filter(|&m| (1..=12).contains(&m));
    let day: Option<i64> = parts
        .next()
        .and_then(|p| p.get(..2).unwrap_or(p).parse().ok())
        .filter(|&d| (1..=31).contains(&d));
    Some((year, month, day))
}
