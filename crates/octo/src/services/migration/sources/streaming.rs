//! What streaming services hand over as files: Spotify's account and streaming history exports,
//! Google Takeout for YouTube Music, and the CSV files of tools like TuneMyMusic and Exportify.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::Value;

use super::fetch::{number, text};
use super::{BundleBuilder, counted, dates, expand_zip_files, names_list, parse_csv_records};
use crate::services::imports::{FileList, ImportFileReader};
use crate::services::migration::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourceKind, SourcePlayEvent, SourcePlaylist,
    SourceTrack,
};
use crate::services::migration::normalizer::{clean_streaming_title, clean_youtube_track};
use crate::services::migration::reader::MigrationError;

/// A play Spotify cut off before this was a skip, the same line the scrobble services draw.
const SHORTEST_PLAY_MS: i64 = 30_000;
const YOUTUBE_ID_LEN: usize = 11;

type Files = [(String, Vec<u8>)];

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn stem(path: &str) -> &str {
    let name = base_name(path);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// Says which files gave nothing, so a list that isn't there is never a surprise later.
pub(super) fn report_unread(b: &mut BundleBuilder, unread: &[String]) {
    if !unread.is_empty() {
        b.warn(format!(
            "Octo found no songs it could read in {}: {}.",
            if unread.len() == 1 {
                "this file"
            } else {
                "these files"
            },
            names_list(unread)
        ));
    }
}

pub(super) fn extract_spotify_or_csv_files(
    files: &Files,
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(kind, format!("{} Export", kind.display_name()));
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;
    let mut history = SpotifyHistory::default();
    let mut unread = Vec::new();

    for (name, bytes) in &expanded {
        let lower = base_name(name).to_lowercase();
        let is_json = lower.ends_with(".json");
        if is_json && (lower.contains("streaminghistory") || lower.contains("streaming_history")) {
            if !history.read(bytes, &mut b) {
                unread.push(base_name(name).to_string());
            }
            continue;
        }
        let library = is_json && lower == "yourlibrary.json";
        match ImportFileReader::read(name, bytes) {
            Ok(lists) => {
                let mut liked_days = LikedDays::read(bytes, &lower);
                let liked_file = library || lower.contains("liked");
                for list in lists {
                    let liked = liked_file || list.name.eq_ignore_ascii_case("Liked Songs");
                    add_list(&mut b, kind, list, liked.then_some(&mut liked_days));
                }
            }
            Err(_) if library || wanted(files, name, &lower) => {
                unread.push(base_name(name).to_string());
            }
            Err(_) => {}
        }
        if library {
            read_spotify_saved(bytes, &mut b);
        }
    }
    history.report(&mut b);
    report_unread(&mut b, &unread);

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "No tracks found in that {} export. Drop a TuneMyMusic CSV, Exportify CSV, or Privacy Export ZIP.",
            kind.display_name()
        )));
    }
    Ok(b.finish())
}

/// Whether a file that can't be read is worth a word: one the person picked, or one that holds
/// playlists by its name. The rest of an export is account details.
fn wanted(files: &Files, name: &str, lower: &str) -> bool {
    files.iter().any(|(picked, _)| picked == name) || lower.starts_with("playlist") || lower.ends_with(".csv")
}

fn add_list(b: &mut BundleBuilder, kind: SourceKind, list: FileList, mut liked: Option<&mut LikedDays>) {
    let mut track_indices = Vec::with_capacity(list.tracks.len());
    for song in list.tracks {
        let day = liked.as_mut().and_then(|days| days.take(&song.title));
        let idx = b.intern_track(SourceTrack {
            title: clean_streaming_title(&song.title),
            artist: song.artist,
            album: song.album,
            duration_secs: song.seconds,
            isrc: song.isrc,
            ..Default::default()
        });
        if liked.is_some() {
            b.bundle.annotations.push(SourceAnnotation {
                track_idx: idx,
                starred: true,
                starred_utc: day,
                ..Default::default()
            });
        }
        track_indices.push(idx);
    }
    if track_indices.is_empty() {
        return;
    }
    b.bundle.playlists.push(SourcePlaylist {
        source_playlist_id: format!("{}-{}", kind.id(), b.bundle.playlists.len()),
        name: list.name,
        comment: format!("Imported from {}", kind.display_name()),
        track_indices,
        ..Default::default()
    });
}

/// The days songs were liked, from the "Added At" column Exportify writes, by title in order.
#[derive(Default)]
struct LikedDays(HashMap<String, VecDeque<String>>);

impl LikedDays {
    fn read(bytes: &[u8], lower_name: &str) -> Self {
        let mut days = Self::default();
        if !lower_name.ends_with(".csv") {
            return days;
        }
        let content = String::from_utf8_lossy(bytes);
        let mut rows = parse_csv_records(content.trim_start_matches('\u{feff}')).into_iter();
        let header: Vec<String> = rows
            .next()
            .unwrap_or_default()
            .iter()
            .map(|cell| cell.trim().to_lowercase())
            .collect();
        let column = |name: &str| header.iter().position(|cell| cell == name);
        let (Some(title), Some(added)) = (column("track name"), column("added at")) else {
            return days;
        };
        for row in rows {
            if let (Some(title), Some(day)) =
                (row.get(title), row.get(added).and_then(|day| dates::kept(day)))
            {
                days.0
                    .entry(title.trim().to_lowercase())
                    .or_default()
                    .push_back(day);
            }
        }
        days
    }

    fn take(&mut self, title: &str) -> Option<String> {
        self.0.get_mut(&title.trim().to_lowercase())?.pop_front()
    }
}

/// The saved albums and followed artists in Spotify's `YourLibrary.json`, as stars.
fn read_spotify_saved(bytes: &[u8], b: &mut BundleBuilder) {
    let Ok(root) = serde_json::from_slice::<Value>(bytes) else {
        return;
    };
    let rows = |key: &str| {
        root.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let starred = SourceAnnotation {
        starred: true,
        ..Default::default()
    };
    for album in rows("albums") {
        if let Some(title) = text(&album, "album") {
            let kind = AnnotationKind::Album {
                title,
                album_artist: text(&album, "artist").unwrap_or_default(),
                year: None,
            };
            b.mark_item(&text(&album, "uri").unwrap_or_default(), kind, starred.clone());
        }
    }
    for artist in rows("artists") {
        if let Some(name) = text(&artist, "name") {
            let id = text(&artist, "uri").unwrap_or_default();
            b.mark_item(&id, AnnotationKind::Artist { name }, starred.clone());
        }
    }
}

/// Spotify's plays. The account export and the extended one overlap by a year, so a play of the
/// same song that ended in the same minute counts once.
#[derive(Default)]
struct SpotifyHistory {
    seen: HashSet<(String, String, i64)>,
    skips: usize,
    dateless: usize,
}

impl SpotifyHistory {
    fn read(&mut self, bytes: &[u8], b: &mut BundleBuilder) -> bool {
        let Ok(Value::Array(plays)) = serde_json::from_slice::<Value>(bytes) else {
            return false;
        };
        for play in &plays {
            let either = |short: &str, long: &str| text(play, short).or_else(|| text(play, long));
            let (Some(title), Some(artist)) = (
                either("trackName", "master_metadata_track_name"),
                either("artistName", "master_metadata_album_artist_name"),
            ) else {
                continue;
            };
            let length = number(play, "msPlayed").or_else(|| number(play, "ms_played"));
            if length.unwrap_or(0) < SHORTEST_PLAY_MS {
                self.skips += 1;
                continue;
            }
            let Some(ended) = either("endTime", "ts").and_then(|raw| dates::parse(&raw)) else {
                self.dateless += 1;
                continue;
            };
            let minute = ended.timestamp() / 60;
            if !self
                .seen
                .insert((artist.to_lowercase(), title.to_lowercase(), minute))
            {
                continue;
            }
            let track_idx = b.intern_track(SourceTrack {
                title,
                artist,
                album: text(play, "master_metadata_album_album_name"),
                ..Default::default()
            });
            b.bundle.play_events.push(SourcePlayEvent {
                username: None,
                track_idx,
                played_utc: crate::services::user_data::format_utc(ended),
            });
        }
        true
    }

    fn report(&self, b: &mut BundleBuilder) {
        if self.skips > 0 {
            b.warn(format!(
                "{} of less than 30 seconds {} left out as skipped.",
                counted(self.skips, "Spotify play", "Spotify plays"),
                if self.skips == 1 { "is" } else { "are" }
            ));
        }
        if self.dateless > 0 {
            b.warn(format!(
                "{} without a readable date {} left out.",
                counted(self.dateless, "Spotify play", "Spotify plays"),
                if self.dateless == 1 { "is" } else { "are" }
            ));
        }
    }
}

/// "Watched" as Takeout writes it before a title, in the account's language.
fn strip_takeout_watch_prefix(title: &str) -> &str {
    for prefix in [
        "Watched ",
        "Regard\u{00e9} ",
        "Vous avez regard\u{00e9} ",
        "Angesehen: ",
        "Visto ",
        "Has visto ",
        "Assistiu a ",
        "Bekeken: ",
        "\u{8996}\u{8074}\u{3057}\u{307e}\u{3057}\u{305f}: ",
        "\u{c2dc}\u{ccad}\u{d568}: ",
        "\u{041f}\u{0440}\u{043e}\u{0441}\u{043c}\u{043e}\u{0442}\u{0440}\u{0435}\u{043d}\u{043e}: ",
    ] {
        if let Some(rest) = title.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    title.trim()
}

fn is_video_id(raw: &str) -> bool {
    raw.len() == YOUTUBE_ID_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The video a watch history entry's link leads to.
fn video_in_link(link: &str) -> Option<String> {
    let (_, rest) = link.split_once("v=")?;
    let id: String = rest.chars().take(YOUTUBE_ID_LEN).collect();
    is_video_id(&id).then_some(id)
}

/// One of Takeout's CSV files. Its column names follow the account's language, so the columns
/// are told by what is in them: a video's id comes first.
enum TakeoutCsv {
    /// The songs saved in YouTube Music: id, title, album, then the artists.
    Library(Vec<TakeoutSong>),
    /// A playlist: ids and the days they were added.
    Playlist(Vec<String>),
}

struct TakeoutSong {
    video_id: Option<String>,
    title: String,
    album: Option<String>,
    artist: String,
}

impl TakeoutCsv {
    fn read(bytes: &[u8]) -> Option<Self> {
        let content = String::from_utf8_lossy(bytes);
        let mut rows = parse_csv_records(content.trim_start_matches('\u{feff}'));
        if rows.len() < 2 {
            return None;
        }
        let header: Vec<String> = rows
            .remove(0)
            .iter()
            .map(|cell| cell.trim().to_lowercase())
            .collect();
        rows.retain(|row| row.iter().any(|cell| !cell.trim().is_empty()));
        let cell = |row: &[String], at: usize| {
            row.get(at)
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty())
        };
        if rows
            .iter()
            .all(|row| cell(row, 0).is_some_and(|id| is_video_id(&id)))
        {
            return Some(if header.len() >= 4 {
                Self::Library(
                    rows.iter()
                        .filter_map(|row| {
                            Some(TakeoutSong {
                                video_id: cell(row, 0),
                                title: cell(row, 1)?,
                                album: cell(row, 2),
                                artist: cell(row, 3).unwrap_or_default(),
                            })
                        })
                        .collect(),
                )
            } else {
                Self::Playlist(rows.iter().filter_map(|row| cell(row, 0)).collect())
            });
        }
        let column = |name: &str| header.iter().position(|cell| cell.starts_with(name));
        let (title, artist) = (column("song title")?, column("artist name")?);
        let album = column("album title");
        Some(Self::Library(
            rows.iter()
                .filter_map(|row| {
                    Some(TakeoutSong {
                        video_id: None,
                        title: cell(row, title)?,
                        album: album.and_then(|at| cell(row, at)),
                        artist: cell(row, artist).unwrap_or_default(),
                    })
                })
                .collect(),
        ))
    }
}

pub(super) fn extract_youtube_files(files: &Files) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(SourceKind::YoutubeMusic, "YouTube Music Export");
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;
    let mut videos: HashMap<String, usize> = HashMap::new();
    let mut playlists: Vec<(String, Vec<String>)> = Vec::new();
    let mut unread = Vec::new();

    for (name, bytes) in &expanded {
        let base = base_name(name);
        let lower = base.to_lowercase();
        if lower.ends_with(".html") {
            b.warn(format!(
                "{base} is a web page Octo can't read, so your plays aren't in this move. Ask Google Takeout for the history as JSON instead of HTML."
            ));
            continue;
        }
        let named_history = lower.contains("watch-history");
        if lower.ends_with(".json") && read_watch_history(bytes, named_history, &mut b, &mut videos) {
            continue;
        }
        if lower.ends_with(".csv") {
            match TakeoutCsv::read(bytes) {
                Some(TakeoutCsv::Library(songs)) => {
                    read_takeout_library(songs, &mut b, &mut videos);
                    continue;
                }
                Some(TakeoutCsv::Playlist(ids)) => {
                    let title = stem(name).trim_end_matches("-videos").to_string();
                    playlists.push((title, ids));
                    continue;
                }
                None => {}
            }
        }
        match ImportFileReader::read(name, bytes) {
            Ok(lists) => {
                let liked = lower.contains("library-songs") || lower.contains("liked");
                for list in lists {
                    add_youtube_list(&mut b, list, liked);
                }
            }
            Err(_) if named_history || files.iter().any(|(picked, _)| picked == name) => {
                unread.push(base.to_string());
            }
            Err(_) => {}
        }
    }
    add_takeout_playlists(&mut b, playlists, &videos);
    report_unread(&mut b, &unread);

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(
            "No YouTube Music songs found in those files. Drop a TuneMyMusic CSV, or from Google Takeout \"music library songs.csv\" and the watch history as JSON. Takeout writes the history as HTML unless you pick JSON.".to_string(),
        ));
    }
    Ok(b.finish())
}

/// Takeout names the file in the account's language, so one with another name counts when its
/// entries lead to videos. Answers whether it was a watch history.
fn read_watch_history(
    bytes: &[u8],
    named_history: bool,
    b: &mut BundleBuilder,
    videos: &mut HashMap<String, usize>,
) -> bool {
    let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let mut is_history = named_history;
    for entry in &entries {
        let video = text(entry, "titleUrl").and_then(|link| video_in_link(&link));
        if video.is_none() && !named_history {
            continue;
        }
        is_history = true;
        let header = text(entry, "header").unwrap_or_default();
        let channel = entry
            .pointer("/subtitles/0/name")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !header.eq_ignore_ascii_case("YouTube Music") && !channel.ends_with(" - Topic") {
            continue;
        }
        let known = video.as_ref().and_then(|id| videos.get(id)).copied();
        let track_idx = match known {
            Some(idx) => idx,
            None => {
                let full = text(entry, "title").unwrap_or_default();
                let (artist, title) = clean_youtube_track(strip_takeout_watch_prefix(&full), channel);
                if title.is_empty() {
                    continue;
                }
                b.intern_track(SourceTrack {
                    title,
                    artist,
                    ..Default::default()
                })
            }
        };
        if let Some(id) = video {
            videos.insert(id, track_idx);
        }
        if let Some(played_utc) = text(entry, "time").and_then(|raw| dates::kept(&raw)) {
            b.bundle.play_events.push(SourcePlayEvent {
                username: None,
                track_idx,
                played_utc,
            });
        }
    }
    is_history
}

fn read_takeout_library(songs: Vec<TakeoutSong>, b: &mut BundleBuilder, videos: &mut HashMap<String, usize>) {
    let mut track_indices = Vec::with_capacity(songs.len());
    for song in songs {
        let (artist, title) = clean_youtube_track(&song.title, &song.artist);
        let idx = b.intern_track(SourceTrack {
            title,
            artist,
            album: song.album,
            ..Default::default()
        });
        if let Some(id) = song.video_id {
            videos.insert(id, idx);
        }
        b.bundle.annotations.push(SourceAnnotation {
            track_idx: idx,
            starred: true,
            ..Default::default()
        });
        track_indices.push(idx);
    }
    push_youtube_playlist(b, "YouTube Music Library".to_string(), track_indices);
}

fn add_youtube_list(b: &mut BundleBuilder, list: FileList, liked: bool) {
    let mut track_indices = Vec::with_capacity(list.tracks.len());
    for song in list.tracks {
        let (artist, title) = clean_youtube_track(&song.title, &song.artist);
        let idx = b.intern_track(SourceTrack {
            title,
            artist,
            album: song.album,
            duration_secs: song.seconds,
            isrc: song.isrc,
            ..Default::default()
        });
        if liked {
            b.bundle.annotations.push(SourceAnnotation {
                track_idx: idx,
                starred: true,
                ..Default::default()
            });
        }
        track_indices.push(idx);
    }
    push_youtube_playlist(b, list.name, track_indices);
}

fn push_youtube_playlist(b: &mut BundleBuilder, name: String, track_indices: Vec<usize>) {
    if !track_indices.is_empty() {
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("ytfile-{}", b.bundle.playlists.len()),
            name,
            comment: "Imported from YouTube Music export".to_string(),
            track_indices,
            ..Default::default()
        });
    }
}

/// Takeout writes a playlist as video ids alone. The songs saved and watched in the same export
/// tell what most of them are.
fn add_takeout_playlists(
    b: &mut BundleBuilder,
    playlists: Vec<(String, Vec<String>)>,
    videos: &HashMap<String, usize>,
) {
    let mut unnamed = 0usize;
    let mut incomplete = Vec::new();
    for (name, ids) in playlists {
        let track_indices: Vec<usize> = ids.iter().filter_map(|id| videos.get(id).copied()).collect();
        if track_indices.len() < ids.len() {
            unnamed += ids.len() - track_indices.len();
            incomplete.push(name.clone());
        }
        push_youtube_playlist(b, name, track_indices);
    }
    if unnamed > 0 {
        b.warn(format!(
            "Google Takeout doesn't name the songs in a playlist, so {} in {} couldn't be recognized. Paste the playlist's link instead, or drop a TuneMyMusic CSV.",
            counted(unnamed, "song", "songs"),
            names_list(&incomplete)
        ));
    }
}
