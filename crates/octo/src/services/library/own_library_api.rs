//! Octo's own library behind [`LibraryApi`]: songs from `library.db`, playlists and marks from
//! `userdata.db`, people from `accounts.db`. Nothing here calls another server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::DateTime;
use futures::future::BoxFuture;
use octo_core::settings::SettingsStore;
use octo_store::Store;
use octo_subsonic::SubsonicCredential;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use tracing::warn;

use super::album_rule::{AlbumColumns, AlbumLevel};
use super::library_action_playlist_worker::{PlaylistRow, PlaylistTrackRow};
use super::library_api::{LibraryApi, LibraryKind, NOT_OPEN, not_open};
use super::navidrome_playlist_api::{PlaylistInfo, PlaylistKind, SongFacts, SongMarks, TrackFacts};
use super::navidrome_song_path_resolver::{Legs, PathSource, ResolvedSongFile, get_full_path};
use super::navidrome_song_walk::{FailureKind, PageSink, SongSort, WalkEnd, WalkFailure, WalkStep};
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::accounts::AccountService;
use crate::services::common::MusicFolder;
use crate::services::gate::{GatedFsError, PassSet, gated_fs};
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::user_data::{ItemType, UserDataService};

/// How many songs one page of the walk hands over.
const WALK_PAGE: i64 = 1000;

/// Where `library.db` is read from: the live store while Octo's library is open.
pub type LibraryStore = Arc<dyn Fn() -> Option<Store> + Send + Sync>;

/// [`LibraryStore`] for a caller that can wait while the library is opening.
pub type SettledLibraryStore = Arc<dyn Fn() -> BoxFuture<'static, Option<Store>> + Send + Sync>;

pub struct OwnLibraryParts {
    pub library: SettledLibraryStore,
    pub user_data: Arc<UserDataService>,
    pub accounts: Arc<AccountService>,
    pub settings: Arc<SettingsStore>,
    pub music_folder: MusicFolder,
}

pub struct OwnLibraryApi {
    library: SettledLibraryStore,
    user_data: Arc<UserDataService>,
    accounts: Arc<AccountService>,
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
}

/// One song row with what the answers here need.
#[derive(Debug, Clone)]
struct SongRow {
    id: String,
    lib: i64,
    root: Vec<u8>,
    rel_path: Option<Vec<u8>>,
    outside_root: bool,
    size: i64,
    mtime_ns: i64,
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    suffix: String,
    duration: f64,
    tags: String,
    explicit_status: String,
}

const SONG_COLUMNS: &str = "s.id, s.lib, l.root, s.rel_path, s.outside_root, s.size, s.mtime_ns, s.title, \
     s.artist, s.album, s.album_artist, s.suffix, s.duration, s.tags, s.explicit_status";

impl SongRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<SongRow> {
        Ok(SongRow {
            id: row.get(0)?,
            lib: row.get(1)?,
            root: row.get(2)?,
            rel_path: row.get(3)?,
            outside_root: row.get::<_, i64>(4)? != 0,
            size: row.get(5)?,
            mtime_ns: row.get(6)?,
            title: row.get(7)?,
            artist: row.get(8)?,
            album: row.get(9)?,
            album_artist: row.get(10)?,
            suffix: row.get(11)?,
            duration: row.get(12)?,
            tags: row.get(13)?,
            explicit_status: row.get(14)?,
        })
    }

    /// Present in the library at a path under its root.
    fn present(&self) -> bool {
        self.rel_path.is_some() && !self.outside_root
    }

    /// The full path of a present song.
    fn file(&self) -> Option<String> {
        let rel = self.rel_path.as_ref().filter(|_| !self.outside_root)?;
        let joined = bytes_path(&self.root).join(bytes_path(rel));
        Some(get_full_path(&joined.to_string_lossy()))
    }

    fn seconds(&self) -> Option<i32> {
        (self.duration > 0.0).then(|| self.duration.round() as i32)
    }

    fn resolved(&self, file: String, size: i64) -> ResolvedSongFile {
        ResolvedSongFile {
            navidrome_id: self.id.clone(),
            absolute_path: file,
            size_bytes: size,
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            suffix: self.suffix.clone(),
            duration_seconds: self.seconds(),
            source: PathSource::NativeApi,
            album_artist: non_empty(self.album_artist.clone()),
            raw_path: self
                .rel_path
                .as_ref()
                .map(|rel| String::from_utf8_lossy(rel).into_owned()),
            library_id: Some(self.lib),
        }
    }
}

/// A path from the bytes `library.db` keeps.
fn bytes_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).as_ref())
    }
}

/// The bytes `library.db` keeps for a relative path.
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn non_empty(text: String) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The values of one tag in the row's tag map (a JSON object of name to list of text).
fn tag_values(tags: &Value, name: &str) -> Vec<String> {
    tags.get(name)
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn tag_map(tags: &Value) -> Vec<(String, Vec<String>)> {
    match tags {
        Value::Object(map) => map
            .iter()
            .map(|(name, _)| (name.clone(), tag_values(tags, name)))
            .collect(),
        _ => Vec::new(),
    }
}

/// The size and modification time of a file, or None when it is not a file.
fn file_stat(path: &str) -> Option<(i64, i64)> {
    let metadata = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    #[cfg(unix)]
    let mtime_ns = {
        use std::os::unix::fs::MetadataExt;
        metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec()
    };
    #[cfg(not(unix))]
    let mtime_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos() as i64);
    Some((metadata.len() as i64, mtime_ns))
}

/// [`file_stat`] on a blocking thread, so a slow disk never stalls the runtime.
async fn file_stat_off_runtime(path: String) -> Option<(i64, i64)> {
    tokio::task::spawn_blocking(move || file_stat(&path))
        .await
        .ok()
        .flatten()
}

/// [`file_stat`] through the passes.
async fn gated_stat(passes: &PassSet, path: &str) -> Result<Option<(i64, i64)>, GatedFsError> {
    let child = passes.for_child();
    let probe = path.to_string();
    match gated_fs::run_blocking(move || gated_fs::stat(&child, &probe)).await {
        Ok(stat) if stat.is_file() => Ok(Some((stat.size as i64, stat.mtime_ns))),
        Ok(_) => Ok(None),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// The song an id names, through its aliases, present or not.
fn song_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<SongRow>> {
    let Some(found) = id_authority::resolve(conn, IdKind::Song, id.trim())? else {
        return Ok(None);
    };
    conn.query_row(
        &format!("SELECT {SONG_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib WHERE s.sk = ?1"),
        [found.key],
        SongRow::read,
    )
    .optional()
}

/// The present song at a full path, in whichever library holds that path.
fn song_at_path(conn: &Connection, full: &str) -> rusqlite::Result<Option<SongRow>> {
    let mut libraries = conn.prepare("SELECT lib, root FROM library")?;
    let roots = libraries
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (lib, root) in roots {
        let root = PathBuf::from(get_full_path(&bytes_path(&root).to_string_lossy()));
        let Ok(rel) = Path::new(full).strip_prefix(&root) else {
            continue;
        };
        let found = conn
            .query_row(
                &format!(
                    "SELECT {SONG_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib
                     WHERE s.lib = ?1 AND s.rel_path = ?2"
                ),
                params![lib, path_bytes(rel)],
                SongRow::read,
            )
            .optional()?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

const WALK_COLUMNS: &str = "s.sk, s.id, s.rel_path, l.root, s.size, s.suffix, s.bit_rate, s.title, s.artist, \
     s.duration, s.album, s.album_id, s.album_artist, s.tags, s.mbz_recording_id, s.lib, s.genre, s.year, \
     s.track_number, s.disc_number, s.bit_depth, s.sample_rate, s.has_cover_art, s.mbz_album_id, \
     s.mbz_release_group_id, s.catalog_num, s.created_utc, s.bpm, s.release_date, s.updated_utc, s.date, \
     s.original_date, s.sort_album_name, s.sort_album_artist_name, s.compilation";

/// One page of present songs after `after` (a song key), in key order, with their credits.
fn walk_page(conn: &Connection, after: i64) -> rusqlite::Result<Vec<(i64, LibrarySongRow)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {WALK_COLUMNS} FROM song s JOIN library l ON l.lib = s.lib
         WHERE s.sk > ?1 AND s.rel_path IS NOT NULL AND s.outside_root = 0
         ORDER BY s.sk LIMIT ?2"
    ))?;
    let mut rows = stmt
        .query_map(params![after, WALK_PAGE], library_song_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (Some(first), Some(last)) = (rows.first().map(|r| r.0), rows.last().map(|r| r.0)) else {
        return Ok(rows);
    };
    let mut credits: HashMap<(i64, String), Vec<String>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT sa.sk, sa.role, a.name FROM song_artist sa JOIN artist a ON a.rk = sa.rk
         WHERE sa.sk BETWEEN ?1 AND ?2 AND sa.role IN ('artist', 'albumartist') AND sa.sub_role = ''
         ORDER BY sa.sk, sa.role, sa.position",
    )?;
    let found = stmt.query_map(params![first, last], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for credit in found {
        let (sk, role, name) = credit?;
        credits.entry((sk, role)).or_default().push(name);
    }
    for (sk, row) in &mut rows {
        if let Some(names) = credits.remove(&(*sk, "artist".to_string())) {
            row.artists = names;
        }
        if let Some(names) = credits.remove(&(*sk, "albumartist".to_string())) {
            row.album_artists = names;
        }
    }
    Ok(rows)
}

fn library_song_row(r: &Row<'_>) -> rusqlite::Result<(i64, LibrarySongRow)> {
    let positive = |value: i64| (value > 0).then_some(value as i32);
    let sk: i64 = r.get(0)?;
    let rel: Vec<u8> = r.get(2)?;
    let root: Vec<u8> = r.get(3)?;
    let duration: f64 = r.get(9)?;
    let tags: Value = serde_json::from_str(&r.get::<_, String>(13)?).unwrap_or(Value::Null);
    let artist: String = r.get(8)?;
    let album_artist: String = r.get(12)?;
    let genre: String = r.get(16)?;
    let mut genres = tag_values(&tags, "genre");
    if genres.is_empty() && !genre.trim().is_empty() {
        genres.push(genre.trim().to_string());
    }
    let release_date: String = r.get(28)?;
    let columns = AlbumColumns {
        album: r.get(10)?,
        album_artist: album_artist.clone(),
        catalog_num: r.get(25)?,
        original_date: r.get(31)?,
        release_date: release_date.clone(),
        date: r.get(30)?,
        mbz_release_group_id: r.get(24)?,
        sort_album_name: r.get(32)?,
        sort_album_artist_name: r.get(33)?,
        compilation: r.get::<_, i64>(34)? != 0,
    };
    let row = LibrarySongRow {
        id: r.get(1)?,
        path: String::from_utf8_lossy(&rel).into_owned(),
        library_path: non_empty(String::from_utf8_lossy(&root).into_owned()),
        size: r.get(4)?,
        suffix: r.get(5)?,
        bit_rate: r.get::<_, i64>(6)? as i32,
        title: r.get(7)?,
        artist: artist.clone(),
        duration: (duration > 0.0).then(|| duration.round() as i32),
        album: non_empty(r.get(10)?),
        album_id: non_empty(r.get(11)?),
        album_artist: non_empty(album_artist.clone()),
        isrcs: tag_values(&tags, "isrc"),
        seconds: (duration > 0.0).then_some(duration),
        genres,
        year: positive(r.get(17)?),
        track: positive(r.get(18)?),
        disc: positive(r.get(19)?),
        bit_depth: r.get::<_, Option<i64>>(20)?.and_then(positive),
        sample_rate: positive(r.get(21)?),
        has_cover: r.get::<_, i64>(22)? != 0,
        recording_id: non_empty(r.get(14)?),
        release_id: non_empty(r.get(23)?),
        release_group_id: non_empty(r.get(24)?),
        barcode: tag_values(&tags, "barcode").into_iter().next(),
        labels: tag_values(&tags, "recordlabel"),
        artists: non_empty(artist).into_iter().collect(),
        album_artists: non_empty(album_artist).into_iter().collect(),
        added_utc: DateTime::from_timestamp_millis(r.get(26)?),
        bpm: r.get::<_, Option<i64>>(27)?.and_then(positive),
        library_id: Some(r.get(15)?),
        release_date: non_empty(release_date),
        album_version: tag_values(&tags, "albumversion").into_iter().next(),
        updated_at: DateTime::from_timestamp_millis(r.get(29)?).map(|at| at.to_rfc3339()),
        album_level: Arc::new(AlbumLevel::new(columns, tag_map(&tags))),
        disc_total: tag_values(&tags, "disctotal")
            .into_iter()
            .next()
            .and_then(|total| total.parse::<i32>().ok())
            .filter(|total| *total > 0),
    };
    Ok((sk, row))
}

/// A position counted from 1, as text, to an index from 0.
fn index_of(position: &str) -> Option<usize> {
    position
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|p| *p >= 1)
        .map(|p| p - 1)
}

impl OwnLibraryApi {
    pub fn new(parts: OwnLibraryParts) -> OwnLibraryApi {
        OwnLibraryApi {
            library: parts.library,
            user_data: parts.user_data,
            accounts: parts.accounts,
            settings: parts.settings,
            music_folder: parts.music_folder,
        }
    }

    /// One read of `library.db`; None when it is not open or the read failed.
    async fn read<T, F>(&self, f: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let store = (self.library)().await?;
        match store.read(f).await {
            Ok(value) => Some(value),
            Err(e) => {
                warn!("Could not read the library: {e}");
                None
            }
        }
    }

    /// The song an id names: None when the library could not be read, Some(None) when no song.
    async fn song(&self, id: &str) -> Option<Option<SongRow>> {
        let id = id.trim().to_string();
        if id.is_empty() {
            return Some(None);
        }
        self.read(move |conn| song_by_id(conn, &id)).await
    }

    /// The songs of several ids, in order.
    async fn songs(&self, ids: Vec<String>) -> Option<Vec<Option<SongRow>>> {
        self.read(move |conn| {
            ids.iter()
                .map(|id| song_by_id(conn, id))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    }

    /// An active account's name, as it is spelled in `accounts.db`.
    async fn active_user(&self, name: &str) -> Option<String> {
        match self.accounts.get_user_by_username(name.trim()).await {
            Ok(Some(user)) if !user.disabled => Some(user.username),
            Ok(_) => None,
            Err(e) => {
                warn!("Could not read the accounts: {e}");
                None
            }
        }
    }

    fn now(&self) -> String {
        self.user_data.now_utc_str()
    }
}

/// Whether `song` is present at exactly `absolute_path` and its row holds the file as it is now
/// (`stat`: the file's size and modification time). A file replaced at the same path is not
/// shown until the library has read it again.
fn proved(absolute_path: &str, stat: Option<(i64, i64)>, song: Option<SongRow>) -> bool {
    let Some(song) = song.filter(SongRow::present) else {
        return false;
    };
    let Some(file) = song.file() else {
        return false;
    };
    file == get_full_path(absolute_path) && stat == Some((song.size, song.mtime_ns))
}

#[async_trait]
impl LibraryApi for OwnLibraryApi {
    fn kind(&self) -> LibraryKind {
        LibraryKind::Octo
    }

    async fn list_playlists(&self) -> Vec<PlaylistRow> {
        match self.user_data.store().list_all_playlists().await {
            Ok(list) => list
                .into_iter()
                .map(|p| PlaylistRow {
                    id: p.id,
                    name: p.name,
                    owner: p.owner,
                })
                .collect(),
            Err(e) => {
                warn!("Could not list playlists: {e}");
                Vec::new()
            }
        }
    }

    async fn list_playlist_kinds(&self) -> Option<Vec<PlaylistKind>> {
        match self.user_data.store().list_all_playlists().await {
            Ok(list) => Some(
                list.into_iter()
                    .map(|p| PlaylistKind {
                        id: p.id,
                        name: p.name,
                        owner: p.owner,
                        smart: p.smart,
                        synced: false,
                    })
                    .collect(),
            ),
            Err(e) => {
                warn!("Could not list playlists: {e}");
                None
            }
        }
    }

    async fn list_tracks(&self, playlist_id: &str) -> Vec<PlaylistTrackRow> {
        self.read_all_tracks(playlist_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    async fn read_all_tracks(&self, playlist_id: &str) -> Result<Option<Vec<PlaylistTrackRow>>, String> {
        let entries = self
            .user_data
            .store()
            .playlist_entries(playlist_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(entries.map(|ids| {
            ids.into_iter()
                .enumerate()
                .map(|(index, media_file_id)| PlaylistTrackRow {
                    position: (index + 1).to_string(),
                    media_file_id,
                })
                .collect()
        }))
    }

    async fn read_track_facts(&self, playlist_id: &str) -> Result<Option<Vec<TrackFacts>>, String> {
        let Some(ids) = self
            .user_data
            .store()
            .playlist_entries(playlist_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let songs = self
            .songs(ids.clone())
            .await
            .ok_or_else(|| NOT_OPEN.to_string())?;
        Ok(Some(
            ids.into_iter()
                .zip(songs)
                .enumerate()
                .map(|(index, (media_file_id, song))| TrackFacts {
                    position: (index + 1).to_string(),
                    media_file_id,
                    title: song.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
                    artist: song.as_ref().map(|s| s.artist.clone()).unwrap_or_default(),
                    seconds: song.as_ref().and_then(SongRow::seconds),
                    missing: !song.as_ref().is_some_and(SongRow::present),
                })
                .collect(),
        ))
    }

    async fn playlist_info(&self, playlist_id: &str) -> Result<Option<PlaylistInfo>, String> {
        let Some(record) = self
            .user_data
            .get_playlist(playlist_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let songs = self.songs(record.song_ids.clone()).await.unwrap_or_default();
        let seconds: f64 = songs
            .iter()
            .flatten()
            .filter(|song| song.present())
            .map(|song| song.duration.max(0.0))
            .sum();
        Ok(Some(PlaylistInfo {
            smart: record.is_smart(),
            id: record.id,
            name: record.name,
            owner: record.owner,
            synced: false,
            changed: Some(record.updated_utc),
            song_count: record.song_ids.len() as i64,
            duration: seconds.round() as i64,
        }))
    }

    async fn playlist_exists(&self, playlist_id: &str) -> Result<Option<bool>, String> {
        let found = self
            .user_data
            .get_playlist(playlist_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some(found.is_some()))
    }

    async fn create_playlist(&self, name: &str, comment: Option<&str>) -> Result<Option<String>, String> {
        let Some(owner) = self.settings.marks_admin() else {
            return Err("There is no admin account to own the playlist.".to_string());
        };
        let now = self.now();
        let record = self
            .user_data
            .store()
            .create_playlist_for(&owner, name, comment.unwrap_or_default(), &now)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some(record.id))
    }

    async fn give_to(&self, playlist_id: &str, username: &str) -> bool {
        let Some(owner) = self.active_user(username).await else {
            return false;
        };
        let now = self.now();
        match self
            .user_data
            .store()
            .set_playlist_owner(playlist_id, &owner, &now)
            .await
        {
            Ok(given) => given,
            Err(e) => {
                warn!("Could not give playlist {playlist_id} to {owner}: {e}");
                false
            }
        }
    }

    async fn add_tracks(&self, playlist_id: &str, media_file_ids: &[String]) -> Result<bool, String> {
        if media_file_ids.is_empty() {
            return Ok(true);
        }
        let now = self.now();
        self.user_data
            .store()
            .append_playlist_tracks(playlist_id, media_file_ids.to_vec(), &now)
            .await
            .map_err(|e| e.to_string())
    }

    async fn remove_positions(&self, playlist_id: &str, positions: &[String]) -> Result<bool, String> {
        if positions.is_empty() {
            return Ok(true);
        }
        let Some(indexes) = positions
            .iter()
            .map(|p| index_of(p))
            .collect::<Option<Vec<usize>>>()
        else {
            return Ok(false);
        };
        let now = self.now();
        self.user_data
            .store()
            .remove_playlist_positions(playlist_id, &indexes, &now)
            .await
            .map_err(|e| e.to_string())
    }

    async fn move_track(
        &self,
        playlist_id: &str,
        position: usize,
        insert_before: usize,
    ) -> Result<bool, String> {
        if position == 0 || insert_before == 0 {
            return Ok(false);
        }
        let from = position - 1;
        let to = insert_before - 1;
        // The store places the entry before the one now at `before`; ending at `to` below `from`
        // is before the entry one further down.
        let before = if to > from { to + 1 } else { to };
        let now = self.now();
        self.user_data
            .store()
            .move_playlist_track(playlist_id, from, before, &now)
            .await
            .map_err(|e| e.to_string())
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, String> {
        self.user_data
            .store()
            .delete_playlist_any(playlist_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn set_comment(&self, playlist_id: &str, comment: &str) -> bool {
        let now = self.now();
        self.user_data
            .store()
            .set_playlist_comment(playlist_id, comment, &now)
            .await
            .unwrap_or(false)
    }

    async fn walk_songs(&self, mut visit: PageSink) -> Result<WalkEnd, (WalkFailure, bool)> {
        let mut after = 0i64;
        let mut handed = 0usize;
        loop {
            let Some(page) = self.read(move |conn| walk_page(conn, after)).await else {
                return Err((not_open().0, handed > 0));
            };
            let Some(last) = page.last().map(|(sk, _)| *sk) else {
                break;
            };
            after = last;
            handed += page.len();
            let rows: Vec<LibrarySongRow> = page.into_iter().map(|(_, row)| row).collect();
            if let Err(message) = visit(WalkStep::Page(rows)) {
                return Err((
                    WalkFailure {
                        kind: FailureKind::Unreadable(message),
                        sort: SongSort::Id,
                    },
                    true,
                ));
            }
        }
        Ok(WalkEnd {
            rows: handed,
            deep: true,
        })
    }

    async fn list_all_songs(&self) -> Result<Vec<LibrarySongRow>, (WalkFailure, bool)> {
        let rows = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink_rows = Arc::clone(&rows);
        self.walk_songs(Box::new(move |step| {
            match step {
                WalkStep::Restart => sink_rows.lock().clear(),
                WalkStep::Page(page) => sink_rows.lock().extend(page),
            }
            Ok(())
        }))
        .await?;
        let rows = std::mem::take(&mut *rows.lock());
        Ok(rows)
    }

    async fn song_facts(&self, song_id: &str) -> Result<Option<SongFacts>, String> {
        let song = self.song(song_id).await.ok_or_else(|| NOT_OPEN.to_string())?;
        Ok(song.map(|song| {
            let tags: Value = serde_json::from_str(&song.tags).unwrap_or(Value::Null);
            SongFacts {
                id: song.id.clone(),
                title: song.title.clone(),
                artist: song.artist.clone(),
                album: song.album.clone(),
                seconds: song.seconds(),
                isrcs: tag_values(&tags, "isrc"),
                explicit_status: non_empty(song.explicit_status.clone()),
                library_id: Some(song.lib),
                missing: !song.present(),
            }
        }))
    }

    async fn song_marks(&self, song_id: &str) -> Option<SongMarks> {
        let keeper = self.settings.marks_admin()?;
        let song = self.song(song_id).await??;
        match self
            .user_data
            .get_annotation(&keeper, ItemType::Song, &song.id)
            .await
        {
            Ok(found) => Some(found.map_or_else(SongMarks::default, |a| SongMarks {
                starred: a.starred,
                rating: a.rating,
                plays: a.play_count,
            })),
            Err(e) => {
                warn!("Could not read the marks on song {song_id}: {e}");
                None
            }
        }
    }

    async fn set_admin_rating(&self, song_id: &str, rating: i32) -> bool {
        let Some(keeper) = self.settings.marks_admin() else {
            return false;
        };
        let Some(Some(song)) = self.song(song_id).await else {
            return false;
        };
        self.user_data
            .set_rating(&keeper, ItemType::Song, &song.id, rating.clamp(0, 5))
            .await
            .is_ok()
    }

    async fn set_admin_starred(&self, song_id: &str, starred: bool) -> bool {
        let Some(keeper) = self.settings.marks_admin() else {
            return false;
        };
        let Some(Some(song)) = self.song(song_id).await else {
            return false;
        };
        self.user_data
            .set_starred(&keeper, &[(ItemType::Song, song.id)], starred)
            .await
            .is_ok()
    }

    async fn set_rating_as(&self, credential: &SubsonicCredential, song_id: &str, rating: i32) -> bool {
        let Some(user) = credential.user() else {
            return false;
        };
        let Some(user) = self.active_user(user).await else {
            return false;
        };
        let Some(Some(song)) = self.song(song_id).await else {
            return false;
        };
        self.user_data
            .set_rating(&user, ItemType::Song, &song.id, rating.clamp(0, 5))
            .await
            .is_ok()
    }

    async fn resolve(&self, id: &str) -> Option<ResolvedSongFile> {
        let song = self.song(id).await??;
        let file = song.file()?;
        let (size, _) = file_stat_off_runtime(file.clone()).await?;
        (size == song.size).then(|| song.resolved(file, size))
    }

    async fn resolve_legs(&self, id: &str) -> Legs {
        Legs::proven(self.resolve(id).await)
    }

    async fn resolve_guess(&self, _id: &str, _legs: &Legs) -> Option<ResolvedSongFile> {
        None
    }

    async fn song_tags(&self, id: &str) -> Option<(String, String, String)> {
        let song = self.song(id).await??;
        Some((song.title, song.artist, song.album))
    }

    async fn resolve_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        let Some(Some(song)) = self.song(id).await else {
            return Ok(None);
        };
        let Some(file) = song.file() else {
            return Ok(None);
        };
        Ok(match gated_stat(passes, &file).await? {
            Some((size, _)) if size == song.size => Some(song.resolved(file, size)),
            _ => None,
        })
    }

    async fn resolve_legs_with_pass(&self, passes: &PassSet, id: &str) -> Result<Legs, GatedFsError> {
        Ok(Legs::proven(self.resolve_with_pass(passes, id).await?))
    }

    async fn resolve_guess_with_pass(
        &self,
        _passes: &PassSet,
        _id: &str,
        _legs: &Legs,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        Ok(None)
    }

    async fn find_id_by_path(&self, _artist: &str, _title: &str, absolute_path: &str) -> Option<String> {
        let full = get_full_path(absolute_path);
        let stat = file_stat_off_runtime(full.clone()).await?;
        let lookup = full.clone();
        let song = self.read(move |conn| song_at_path(conn, &lookup)).await??;
        let id = song.id.clone();
        proved(&full, Some(stat), Some(song)).then_some(id)
    }

    async fn shows_at(&self, id: &str, absolute_path: &str) -> bool {
        self.answers_at(id, absolute_path).await == Some(true)
    }

    async fn answers_at(&self, id: &str, absolute_path: &str) -> Option<bool> {
        let song = self.song(id).await?;
        let stat = file_stat_off_runtime(get_full_path(absolute_path)).await;
        Some(proved(absolute_path, stat, song))
    }

    async fn shows_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<bool, GatedFsError> {
        Ok(self.answers_at_with_pass(passes, id, absolute_path).await? == Some(true))
    }

    async fn answers_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<Option<bool>, GatedFsError> {
        let Some(song) = self.song(id).await else {
            return Ok(None);
        };
        let stat = gated_stat(passes, &get_full_path(absolute_path)).await?;
        Ok(Some(proved(absolute_path, stat, song)))
    }

    fn verify_row(&self, row: &LibrarySongRow) -> Option<ResolvedSongFile> {
        let file = self.row_path(row)?;
        let (size, _) = file_stat(&file)?;
        (size == row.size).then(|| ResolvedSongFile {
            navidrome_id: row.id.clone(),
            absolute_path: file,
            size_bytes: size,
            title: row.title.clone(),
            artist: row.artist.clone(),
            album: row.album.clone().unwrap_or_default(),
            suffix: row.suffix.clone(),
            duration_seconds: row.duration,
            source: PathSource::NativeApi,
            album_artist: row.album_artist.clone(),
            raw_path: Some(row.path.clone()),
            library_id: row.library_id,
        })
    }

    fn verify_row_at_root(&self, row: &LibrarySongRow, root: &Path) -> Option<ResolvedSongFile> {
        super::navidrome_song_path_resolver::verify_row_in_root(row, root, |_| false)
    }

    fn row_path(&self, row: &LibrarySongRow) -> Option<String> {
        let root = row.library_path.as_deref()?;
        let full = get_full_path(&Path::new(root).join(&row.path).to_string_lossy());
        file_stat(&full).map(|_| full)
    }

    fn music_root(&self) -> String {
        self.music_folder.current_string()
    }
}
