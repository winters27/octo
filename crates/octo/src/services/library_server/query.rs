//! Read-pool query engine over Octo's own `library.db`.
//!
//! Every SQLite query executes inside `Store::read(...)` on the blocking reader pool, never on a
//! Tokio worker thread. All entity lookups resolve both live IDs and historical aliases
//! (`song_alias`, `album_alias`, `artist_alias`), filter strictly to present, in-root rows, and
//! enforce per-user library grants (`LibraryScope`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use octo_library::LibPath;
use octo_store::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::controllers::subsonic::media::content_type_for_file;
use crate::services::accounts::Principal;
use crate::services::own_library::cover_v;
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::user_data::{ItemType, UserAnnotation};

use super::os_fields::{self, AlbumOs, Credit, SongOs};

mod covers;
pub(super) mod search;

pub use covers::{CoverSource, CoverTarget};
use search::Wanted;

/// Articles ignored when grouping artists and folders into alphabetical index buckets.
pub const IGNORED_ARTICLES: &str = "The El La Los Las Le Les Os As O A";

/// Errors from reading `library.db`.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("Library database is not ready yet")]
    StoreUnavailable,
    #[error("Library database read failed: {0}")]
    Store(#[from] StoreError),
}

/// Which `library.lib` IDs a caller is permitted to view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryScope {
    /// System principal with no `musicFolderId` filter: every library is visible.
    All,
    /// Explicit allowed library IDs (may be empty, in which case every query yields nothing).
    Only(Vec<i64>),
}

impl LibraryScope {
    /// Builds the effective scope from the authenticated principal and an optional `musicFolderId`
    /// request parameter.
    pub fn for_principal(principal: &Principal, music_folder_id: Option<i64>) -> Self {
        match principal {
            Principal::System => match music_folder_id {
                Some(id) if id > 0 => LibraryScope::Only(vec![id]),
                _ => LibraryScope::All,
            },
            Principal::User(user) => {
                if let Some(req_id) = music_folder_id {
                    if req_id > 0 && user.library_ids.contains(&req_id) {
                        LibraryScope::Only(vec![req_id])
                    } else {
                        LibraryScope::Only(Vec::new())
                    }
                } else {
                    let mut ids: Vec<i64> = user.library_ids.iter().copied().filter(|id| *id > 0).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    LibraryScope::Only(ids)
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, LibraryScope::Only(ids) if ids.is_empty())
    }

    /// Returns a SQL predicate restricting `<alias>.lib` to this scope, or `None` when empty. The
    /// unary plus keeps SQLite from reading a whole library by index where the query names the
    /// rows it wants more narrowly.
    pub(super) fn sql_clause(&self, alias: &str) -> Option<String> {
        match self {
            LibraryScope::All => Some("1 = 1".to_string()),
            LibraryScope::Only(ids) if ids.is_empty() => None,
            LibraryScope::Only(ids) => {
                let list = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
                Some(format!("+{alias}.lib IN ({list})"))
            }
        }
    }
}

/// A music folder row (`library` table).
#[derive(Debug, Clone)]
pub struct MusicFolderItem {
    pub id: i64,
    pub name: String,
}

/// A folder entry returned in `getIndexes` or `getMusicDirectory`.
#[derive(Debug, Clone)]
pub struct FolderItem {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub mtime_ms: i64,
}

/// A directory listing returned by `getMusicDirectory`.
#[derive(Debug, Clone)]
pub struct DirectoryListing {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub child_folders: Vec<DirectoryChildFolder>,
    pub child_songs: Vec<SongItem>,
}

/// A child directory entry inside `getMusicDirectory` (either a subfolder or an album under an
/// artist fallback).
#[derive(Debug, Clone)]
pub struct DirectoryChildFolder {
    pub id: String,
    pub title: String,
    pub parent: Option<String>,
    pub album: Option<String>,
    pub artist: Option<String>,
    pub cover_art: Option<String>,
    pub year: Option<i64>,
    pub genre: Option<String>,
    pub created: Option<String>,
}

/// A genre entry with song and album counts.
#[derive(Debug, Clone)]
pub struct GenreItem {
    pub name: String,
    pub song_count: i64,
    pub album_count: i64,
}

/// An artist entry for `getArtists`, `getArtist`, and search results.
#[derive(Debug, Clone)]
pub struct ArtistItem {
    pub id: String,
    pub name: String,
    pub cover_art: String,
    pub album_count: i64,
    pub sort_name: String,
    pub order_name: String,
    pub mbz_artist_id: String,
    pub average_rating: Option<f64>,
    pub starred: Option<String>,
    pub user_rating: i32,
    pub play_count: i64,
    pub played: Option<String>,
}

impl ArtistItem {
    pub fn apply_annotation(&mut self, ann: &UserAnnotation) {
        self.starred = if ann.starred {
            ann.starred_utc.clone()
        } else {
            None
        };
        self.user_rating = ann.rating;
        self.play_count = ann.play_count;
        self.played = ann.last_played_utc.clone();
    }
}

/// Full artist detail (`getArtist`).
#[derive(Debug, Clone)]
pub struct ArtistDetail {
    pub artist: ArtistItem,
    pub albums: Vec<AlbumItem>,
}

/// An album entry for `getAlbum`, `getArtist`, `getAlbumList`, `getAlbumList2`, and search.
#[derive(Debug, Clone)]
pub struct AlbumItem {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub artist_id: String,
    pub cover_art: String,
    pub song_count: i64,
    pub duration: i64,
    pub created: String,
    pub year: i64,
    pub genre: String,
    pub genres: Vec<String>,
    pub compilation: bool,
    pub explicit_status: String,
    pub mbz_album_id: String,
    pub sort_name: String,
    pub release_date: String,
    pub original_date: String,
    pub starred: Option<String>,
    pub user_rating: i32,
    pub play_count: i64,
    pub played: Option<String>,
    /// Album artists, album-level tags and disc subtitles for the OpenSubsonic fields.
    pub os: AlbumOs,
}

impl AlbumItem {
    pub fn apply_annotation(&mut self, ann: &UserAnnotation) {
        self.starred = if ann.starred {
            ann.starred_utc.clone()
        } else {
            None
        };
        self.user_rating = ann.rating;
        self.play_count = ann.play_count;
        self.played = ann.last_played_utc.clone();
    }
}

/// Full album detail (`getAlbum`).
#[derive(Debug, Clone)]
pub struct AlbumDetail {
    pub album: AlbumItem,
    pub songs: Vec<SongItem>,
}

/// ReplayGain values for a song.
#[derive(Debug, Clone, Default)]
pub struct ReplayGainItem {
    pub track_gain: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_gain: Option<f64>,
    pub album_peak: Option<f64>,
}

impl ReplayGainItem {
    pub fn is_empty(&self) -> bool {
        self.track_gain.is_none()
            && self.track_peak.is_none()
            && self.album_gain.is_none()
            && self.album_peak.is_none()
    }
}

/// A song entry with full Subsonic and OpenSubsonic metadata.
#[derive(Debug, Clone)]
pub struct SongItem {
    pub id: String,
    pub parent: String,
    pub title: String,
    pub album: String,
    pub artist: String,
    pub album_artist: String,
    pub track: i64,
    pub disc_number: i64,
    pub year: i64,
    pub genre: String,
    pub genres: Vec<String>,
    pub cover_art: String,
    pub size: i64,
    pub content_type: String,
    pub suffix: String,
    pub duration: i64,
    pub bit_rate: i64,
    pub bit_depth: Option<i64>,
    pub sampling_rate: i64,
    pub channel_count: i64,
    pub path: String,
    pub created: String,
    pub album_id: String,
    pub artist_id: String,
    pub explicit_status: String,
    pub mbz_recording_id: String,
    pub replay_gain: ReplayGainItem,
    pub bpm: Option<i64>,
    pub comment: String,
    pub sort_name: String,
    pub compilation: bool,
    pub starred: Option<String>,
    pub user_rating: i32,
    pub play_count: i64,
    pub played: Option<String>,
    /// Every credit and the song tags for the OpenSubsonic fields.
    pub os: SongOs,
}

impl SongItem {
    pub fn apply_annotation(&mut self, ann: &UserAnnotation) {
        self.starred = if ann.starred {
            ann.starred_utc.clone()
        } else {
            None
        };
        self.user_rating = ann.rating;
        self.play_count = ann.play_count;
        self.played = ann.last_played_utc.clone();
    }
}

/// Lightweight summary of a single local song for playlist list views (`getPlaylists`).
#[derive(Debug, Clone)]
pub struct SongSummary {
    pub duration: i64,
    pub cover_art: String,
}

/// Lightweight aggregate of a manual playlist whose tracks are all local songs.
#[derive(Debug, Clone, Default)]
pub struct LocalPlaylistSummary {
    pub song_count: usize,
    pub duration: i64,
    pub first_cover_art: Option<String>,
}

/// Resolved song on disk for streaming, downloading, cover extraction, and local lyrics.
#[derive(Debug, Clone)]
pub struct ResolvedSongFile {
    pub path: PathBuf,
    pub song: SongItem,
    pub lyrics: String,
    pub raw_lyrics: Option<String>,
}

/// Indexes payload (`getIndexes`).
#[derive(Debug, Clone)]
pub struct IndexesResult {
    pub last_modified_ms: i64,
    pub buckets: Vec<(String, Vec<FolderItem>)>,
    pub root_songs: Vec<SongItem>,
}

/// Grouped artists payload (`getArtists`).
#[derive(Debug, Clone, Default)]
pub struct ArtistsResult {
    pub last_modified_ms: i64,
    pub buckets: Vec<(String, Vec<ArtistItem>)>,
}

/// Search results (`search`, `search2`, `search3`).
#[derive(Debug, Clone, Default)]
pub struct SearchResults {
    pub artists: Vec<ArtistItem>,
    pub albums: Vec<AlbumItem>,
    pub songs: Vec<SongItem>,
}

/// Sort modes for `getAlbumList` / `getAlbumList2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumListSort {
    Newest,
    Recent,
    Frequent,
    Highest,
    Random,
    AlphabeticalByName,
    AlphabeticalByArtist,
    ByYear,
    ByGenre,
    Starred,
}

impl AlbumListSort {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "newest" => Some(Self::Newest),
            "recent" => Some(Self::Recent),
            "frequent" => Some(Self::Frequent),
            "highest" => Some(Self::Highest),
            "random" => Some(Self::Random),
            "alphabeticalbyname" => Some(Self::AlphabeticalByName),
            "alphabeticalbyartist" => Some(Self::AlphabeticalByArtist),
            "byyear" => Some(Self::ByYear),
            "bygenre" => Some(Self::ByGenre),
            "starred" => Some(Self::Starred),
            _ => None,
        }
    }
}

/// Filters for `getAlbumList` / `getAlbumList2`.
#[derive(Debug, Clone)]
pub struct AlbumListQuery {
    pub sort: AlbumListSort,
    pub size: usize,
    pub offset: usize,
    pub from_year: Option<i64>,
    pub to_year: Option<i64>,
    pub genre: Option<String>,
    /// The order of a random list: the same seed pages through the same order.
    pub seed: u64,
}

/// Filters for `getRandomSongs`.
#[derive(Debug, Clone)]
pub struct RandomSongsQuery {
    pub size: usize,
    pub genre: Option<String>,
    pub from_year: Option<i64>,
    pub to_year: Option<i64>,
}

/// Parameters for `search` / `search2` / `search3`.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub query: String,
    pub artist_count: usize,
    pub artist_offset: usize,
    pub album_count: usize,
    pub album_offset: usize,
    pub song_count: usize,
    pub song_offset: usize,
}

/// Joins a relative `LibPath` (forward-slash separated bytes) onto a library root `Path`.
pub fn join_lib_path(root: &Path, rel: &LibPath) -> PathBuf {
    let mut out = root.to_path_buf();
    for component in rel.components() {
        out.push(LibPath::from_bytes(component).to_os_string());
    }
    out
}

/// Converts a raw `library.root` BLOB to a `PathBuf`.
fn root_from_blob(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(LibPath::from_bytes(bytes).to_os_string())
}

/// Formats millisecond UTC timestamps as Subsonic ISO-8601 UTC (`2026-01-02T03:04:05Z`).
pub fn format_ms_utc(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Strips leading ignored articles and computes the Subsonic index bucket (`"A"`..=`"Z"` or `"#"`).
pub fn index_letter(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed.split_once(' ') {
        Some((first, rest))
            if !rest.trim().is_empty()
                && IGNORED_ARTICLES
                    .split(' ')
                    .any(|article| article.eq_ignore_ascii_case(first)) =>
        {
            first_letter(rest)
        }
        _ => first_letter(trimmed),
    }
}

/// The index bucket of a name whose article is already gone.
fn first_letter(name: &str) -> String {
    match name.trim_start().chars().next() {
        Some(ch) if ch.is_ascii_alphabetic() => ch.to_ascii_uppercase().to_string(),
        _ => "#".to_string(),
    }
}

/// Sorts index buckets as `A`..=`Z`, with `#` last.
fn sort_index_buckets<T>(map: BTreeMap<String, Vec<T>>) -> Vec<(String, Vec<T>)> {
    let mut out = Vec::with_capacity(map.len());
    let mut hash_bucket = None;
    for (key, items) in map {
        if key == "#" {
            hash_bucket = Some((key, items));
        } else {
            out.push((key, items));
        }
    }
    if let Some(bucket) = hash_bucket {
        out.push(bucket);
    }
    out
}

/// When the libraries of `scope` last changed. Every song that comes, changes or goes has its
/// album written again, so the albums' times tell it.
fn last_change_ms(conn: &Connection, scope: &LibraryScope) -> rusqlite::Result<i64> {
    let held = match scope {
        LibraryScope::All => "1 = 1".to_string(),
        LibraryScope::Only(ids) => format!(
            "lib IN ({})",
            ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
        ),
    };
    conn.query_row(
        &format!(
            "SELECT COALESCE(MAX(at), 0) FROM (
                 SELECT (SELECT MAX(updated_utc) FROM album WHERE lib = library.lib) AS at
                 FROM library WHERE {held}
                 UNION ALL
                 SELECT (SELECT MAX(missing_since) FROM album WHERE lib = library.lib)
                 FROM library WHERE {held})"
        ),
        [],
        |row| row.get(0),
    )
}

/// `album_count` for an artist row `ar`: the albums it is the album artist of, together with the
/// albums holding a song it sings on, each counted once. Two indexed halves joined by `UNION`, so
/// an artist's count reads only its own albums and songs, never every album in the library. The
/// album artist index is named because `album_lib` looks as good to a planner without statistics,
/// and one library holds every album.
pub(crate) fn artist_album_count_sql(a_lib: &str, s_lib: &str) -> String {
    format!(
        "(SELECT COUNT(*) FROM (
             SELECT a.ak FROM album a INDEXED BY album_album_artist
             WHERE a.album_artist_id = ar.id AND a.missing_since IS NULL AND {a_lib}
             UNION
             SELECT a.ak FROM song_artist sa
             JOIN song s ON s.sk = sa.sk
             JOIN album a ON a.ak = s.album_fk
             WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist')
               AND s.missing_since IS NULL AND s.outside_root = 0
               AND s.rel_path IS NOT NULL AND {s_lib}
               AND a.missing_since IS NULL AND {a_lib}
         )) AS album_count"
    )
}

/// Escapes `%`, `_`, and `\` for a SQLite `LIKE ... ESCAPE '\'` pattern.
fn like_contains(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len() + 2);
    escaped.push('%');
    for ch in raw.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

/// Read-pool query facade over an open `octo_store::Store` for `library.db`.
#[derive(Clone)]
pub struct LibraryQuery {
    store: Store,
}

impl LibraryQuery {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `getMusicFolders`
    pub async fn list_music_folders(&self, scope: LibraryScope) -> Result<Vec<MusicFolderItem>, QueryError> {
        let Some(where_lib) = scope.sql_clause("library") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let sql = format!("SELECT lib, name FROM library WHERE {where_lib} ORDER BY lib ASC");
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(MusicFolderItem {
                            id: row.get(0)?,
                            name: row.get(1)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?)
    }

    /// Counts present folders and albums (for `getScanStatus` and admin status).
    pub async fn library_counts(&self, scope: LibraryScope) -> Result<(i64, i64), QueryError> {
        let Some(folder_lib) = scope.sql_clause("folder") else {
            return Ok((0, 0));
        };
        let Some(album_lib) = scope.sql_clause("album") else {
            return Ok((0, 0));
        };
        Ok(self
            .store
            .read(move |conn| {
                let folder_sql =
                    format!("SELECT COUNT(*) FROM folder WHERE missing_since IS NULL AND {folder_lib}");
                let album_sql =
                    format!("SELECT COUNT(*) FROM album WHERE missing_since IS NULL AND {album_lib}");
                let folders: i64 = conn.query_row(&folder_sql, [], |r| r.get(0))?;
                let albums: i64 = conn.query_row(&album_sql, [], |r| r.get(0))?;
                Ok((folders, albums))
            })
            .await?)
    }

    /// Total non-missing album and artist counts across the built-in Octo library for dashboard telemetry.
    pub async fn album_and_artist_counts(&self) -> Result<(i64, i64), QueryError> {
        Ok(self
            .store
            .read(|conn| {
                let albums: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM album WHERE missing_since IS NULL",
                    [],
                    |r| r.get(0),
                )?;
                let artists: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM artist WHERE missing_since IS NULL",
                    [],
                    |r| r.get(0),
                )?;
                Ok((albums, artists))
            })
            .await?)
    }

    /// `getIndexes`
    pub async fn get_indexes(&self, scope: LibraryScope) -> Result<IndexesResult, QueryError> {
        let Some(f_lib) = scope.sql_clause("f") else {
            return Ok(IndexesResult {
                last_modified_ms: 0,
                buckets: Vec::new(),
                root_songs: Vec::new(),
            });
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(IndexesResult {
                last_modified_ms: 0,
                buckets: Vec::new(),
                root_songs: Vec::new(),
            });
        };
        Ok(self
            .store
            .read(move |conn| {
                let last_modified_ms = last_change_ms(conn, &scope)?;

                // Top-level directories directly under each library root folder (`rel_path = x''`).
                let folder_sql = format!(
                    "SELECT f.id, f.rel_path, p.id, f.mtime_ns
                     FROM folder f
                     JOIN folder p ON p.fk = f.parent_fk
                     WHERE f.missing_since IS NULL
                       AND p.missing_since IS NULL
                       AND p.rel_path = x''
                       AND {f_lib}
                     ORDER BY LOWER(CAST(f.rel_path AS TEXT)) ASC"
                );
                let mut stmt = conn.prepare(&folder_sql)?;
                let folders = stmt
                    .query_map([], |row| {
                        let id: String = row.get(0)?;
                        let rel = LibPath::from_bytes(row.get::<_, Vec<u8>>(1)?);
                        let name = String::from_utf8_lossy(rel.file_name()).into_owned();
                        let parent: Option<String> = row.get(2)?;
                        let mtime_ns: i64 = row.get(3)?;
                        Ok(FolderItem {
                            id,
                            name,
                            parent,
                            mtime_ms: mtime_ns.div_euclid(1_000_000),
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                let mut grouped: BTreeMap<String, Vec<FolderItem>> = BTreeMap::new();
                for folder in folders {
                    let letter = index_letter(&folder.name);
                    grouped.entry(letter).or_default().push(folder);
                }

                // Songs sitting directly in a library's root folder.
                let root_song_sql = format!(
                    "SELECT {SONG_SELECT_COLS}
                     {SONG_FROM_SQL}
                     WHERE s.missing_since IS NULL AND s.outside_root = 0
                       AND s.folder_fk IN (SELECT fk FROM folder WHERE rel_path = x'') AND {s_lib}
                     ORDER BY s.disc_number ASC, s.track_number ASC, LOWER(s.title) ASC"
                );
                let root_songs = query_songs(conn, &root_song_sql, [])?;

                Ok(IndexesResult {
                    last_modified_ms,
                    buckets: sort_index_buckets(grouped),
                    root_songs,
                })
            })
            .await?)
    }

    /// `getMusicDirectory`: resolves a folder ID first, then falls back to album ID or artist ID
    /// (including aliases).
    pub async fn get_music_directory(
        &self,
        id: String,
        scope: LibraryScope,
    ) -> Result<Option<DirectoryListing>, QueryError> {
        let Some(f_lib) = scope.sql_clause("f") else {
            return Ok(None);
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| {
                // 1. Folder match
                let folder_row: Option<(i64, String, Vec<u8>, Option<String>, String)> = conn
                    .query_row(
                        &format!(
                            "SELECT f.fk, f.id, f.rel_path, p.id, l.name
                             FROM folder f
                             JOIN library l ON l.lib = f.lib
                             LEFT JOIN folder p ON p.fk = f.parent_fk
                             WHERE f.id = ?1 AND f.missing_since IS NULL AND {f_lib}"
                        ),
                        [&id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )
                    .optional()?;

                if let Some((fk, folder_id, rel_bytes, parent_id, lib_name)) = folder_row {
                    let rel = LibPath::from_bytes(rel_bytes);
                    let name = if rel.is_root() {
                        lib_name
                    } else {
                        String::from_utf8_lossy(rel.file_name()).into_owned()
                    };

                    let mut child_stmt = conn.prepare(&format!(
                        "SELECT f.id, f.rel_path, f.lib, f.cover_v
                         FROM folder f
                         WHERE f.parent_fk = ?1 AND f.missing_since IS NULL AND {f_lib}
                         ORDER BY LOWER(CAST(f.rel_path AS TEXT)) ASC"
                    ))?;
                    let child_folders = child_stmt
                        .query_map([fk], |row| {
                            let cid: String = row.get(0)?;
                            let crel = LibPath::from_bytes(row.get::<_, Vec<u8>>(1)?);
                            let cname = String::from_utf8_lossy(crel.file_name()).into_owned();
                            let cover_art = match row.get::<_, Option<String>>(3)? {
                                Some(version) => Some(format!("{cid}_{version}")),
                                None => covers::id_under(conn, row.get(2)?, &crel)?,
                            };
                            Ok(DirectoryChildFolder {
                                id: cid,
                                title: cname,
                                parent: Some(folder_id.clone()),
                                album: None,
                                artist: None,
                                cover_art,
                                year: None,
                                genre: None,
                                created: None,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;

                    let song_sql = format!(
                        "SELECT {SONG_SELECT_COLS}
                         {SONG_FROM_SQL}
                         WHERE s.folder_fk = ?1 AND s.missing_since IS NULL
                           AND s.outside_root = 0 AND s.rel_path IS NOT NULL AND {s_lib}
                         ORDER BY s.disc_number ASC, s.track_number ASC, LOWER(s.title) ASC"
                    );
                    let child_songs = query_songs(conn, &song_sql, [fk])?;
                    return Ok(Some(DirectoryListing {
                        id: folder_id,
                        name,
                        parent: parent_id,
                        child_folders,
                        child_songs,
                    }));
                }

                // 2. Album fallback (live or alias)
                if let Some(detail) = load_album_detail(conn, &id, &a_lib, &s_lib)? {
                    return Ok(Some(DirectoryListing {
                        id: detail.album.id,
                        name: detail.album.name,
                        parent: (!detail.album.artist_id.is_empty()).then_some(detail.album.artist_id),
                        child_folders: Vec::new(),
                        child_songs: detail.songs,
                    }));
                }

                // 3. Artist fallback (live or alias)
                if let Some(detail) = load_artist_detail(conn, &id, &a_lib, &s_lib)? {
                    let artist_id = detail.artist.id.clone();
                    let child_folders = detail
                        .albums
                        .into_iter()
                        .map(|al| DirectoryChildFolder {
                            title: os_fields::full_name(&al),
                            album: Some(os_fields::full_name(&al)),
                            id: al.id,
                            parent: Some(artist_id.clone()),
                            artist: Some(al.artist),
                            cover_art: Some(al.cover_art),
                            year: (al.year > 0).then_some(al.year),
                            genre: (!al.genre.is_empty()).then_some(al.genre),
                            created: Some(al.created),
                        })
                        .collect();
                    return Ok(Some(DirectoryListing {
                        id: detail.artist.id,
                        name: detail.artist.name,
                        parent: None,
                        child_folders,
                        child_songs: Vec::new(),
                    }));
                }

                Ok(None)
            })
            .await?)
    }

    /// `getGenres`
    pub async fn get_genres(&self, scope: LibraryScope) -> Result<Vec<GenreItem>, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let sql = format!(
                    "SELECT name, song_count, album_count
                     FROM (
                         SELECT g.name AS name,
                                (SELECT COUNT(DISTINCT sg.sk)
                                 FROM song_genre sg
                                 JOIN song s INDEXED BY song_present ON s.sk = sg.sk
                                 WHERE sg.gk = g.gk
                                   AND s.missing_since IS NULL AND s.outside_root = 0
                                   AND {s_lib}) AS song_count,
                                (SELECT COUNT(DISTINCT ag.ak)
                                 FROM album_genre ag
                                 JOIN album a ON a.ak = ag.ak
                                 WHERE ag.gk = g.gk
                                   AND a.missing_since IS NULL AND {a_lib}) AS album_count
                         FROM genre g
                     )
                     WHERE song_count > 0 OR album_count > 0
                     ORDER BY LOWER(name) ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(GenreItem {
                            name: row.get(0)?,
                            song_count: row.get(1)?,
                            album_count: row.get(2)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?)
    }

    /// `getArtists`: the artists an album or a song names as its album artist, as Navidrome lists
    /// them. An artist credited only on songs is found by search, by `getArtist` and from its
    /// songs. `album_count` counts what `getArtist` shows, albums it sings on included.
    pub async fn get_artists(&self, scope: LibraryScope) -> Result<ArtistsResult, QueryError> {
        let (Some(s_lib), Some(a_lib)) = (scope.sql_clause("s"), scope.sql_clause("a")) else {
            return Ok(ArtistsResult::default());
        };
        Ok(self
            .store
            .read(move |conn| {
                let sql = format!(
                    "WITH shown(rk, id) AS MATERIALIZED (
                         SELECT ar.rk, ar.id FROM artist ar
                         WHERE ar.missing_since IS NULL AND (
                             EXISTS (SELECT 1 FROM album a INDEXED BY album_album_artist
                                     WHERE a.album_artist_id = ar.id AND a.missing_since IS NULL AND {a_lib})
                             OR EXISTS (SELECT 1 FROM song_artist sa
                                        JOIN song s INDEXED BY song_present ON s.sk = sa.sk
                                        WHERE sa.rk = ar.rk AND sa.role = 'albumartist'
                                          AND s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib})
                         )
                     ),
                     counts(rk, albums) AS MATERIALIZED (
                         SELECT rk, COUNT(*) FROM (
                             SELECT shown.rk AS rk, a.ak AS ak
                             FROM shown CROSS JOIN album a INDEXED BY album_album_artist
                             WHERE a.album_artist_id = shown.id AND a.missing_since IS NULL AND {a_lib}
                             UNION
                             SELECT shown.rk, s.album_fk
                             FROM shown
                             CROSS JOIN song_artist sa INDEXED BY song_artist_artist
                             CROSS JOIN song s INDEXED BY song_present
                             WHERE sa.rk = shown.rk AND sa.role IN ('albumartist', 'artist') AND s.sk = sa.sk
                               AND s.missing_since IS NULL AND s.outside_root = 0
                               AND s.album_fk IS NOT NULL AND {s_lib}
                         ) GROUP BY rk
                     )
                     SELECT ar.id, ar.name, {ARTIST_SORT_NAME}, ar.order_artist_name, ar.mbz_artist_id,
                            COALESCE(counts.albums, 0) AS album_count
                     FROM shown CROSS JOIN artist ar ON ar.rk = shown.rk
                     LEFT JOIN counts ON counts.rk = shown.rk
                     ORDER BY LOWER(COALESCE(NULLIF(ar.order_artist_name, ''), ar.name)) ASC, ar.rk ASC"
                );
                let mut stmt = conn.prepare(&sql)?;
                let artists = stmt
                    .query_map([], |row| {
                        let id: String = row.get(0)?;
                        let name: String = row.get(1)?;
                        let sort_name: String = row.get(2)?;
                        let order_name: String = row.get(3)?;
                        let mbz_artist_id: String = row.get(4)?;
                        let album_count: i64 = row.get(5)?;
                        Ok(ArtistItem {
                            cover_art: format!("ar-{id}"),
                            id,
                            name,
                            album_count,
                            sort_name,
                            order_name,
                            mbz_artist_id,
                            average_rating: None,
                            starred: None,
                            user_rating: 0,
                            play_count: 0,
                            played: None,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;

                let mut grouped: BTreeMap<String, Vec<ArtistItem>> = BTreeMap::new();
                for artist in artists {
                    let letter = if artist.order_name.is_empty() {
                        index_letter(&artist.name)
                    } else {
                        first_letter(&artist.order_name)
                    };
                    grouped.entry(letter).or_default().push(artist);
                }
                Ok(ArtistsResult {
                    last_modified_ms: last_change_ms(conn, &scope)?,
                    buckets: sort_index_buckets(grouped),
                })
            })
            .await?)
    }

    /// `getArtist` (resolving both live IDs and `artist_alias`).
    pub async fn get_artist(
        &self,
        id: String,
        scope: LibraryScope,
    ) -> Result<Option<ArtistDetail>, QueryError> {
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(None);
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| load_artist_detail(conn, &id, &a_lib, &s_lib))
            .await?)
    }

    /// `getAlbum` (resolving both live IDs and `album_alias`).
    pub async fn get_album(
        &self,
        id: String,
        scope: LibraryScope,
    ) -> Result<Option<AlbumDetail>, QueryError> {
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(None);
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| load_album_detail(conn, &id, &a_lib, &s_lib))
            .await?)
    }

    /// `getSong` (resolving both live IDs and `song_alias`).
    pub async fn get_song(&self, id: String, scope: LibraryScope) -> Result<Option<SongItem>, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| {
                let Some(resolved) = id_authority::resolve(conn, IdKind::Song, &id)? else {
                    return Ok(None);
                };
                let sql = format!(
                    "SELECT {SONG_SELECT_COLS}
                     {SONG_FROM_SQL}
                     WHERE s.sk = ?1 AND s.missing_since IS NULL
                       AND s.outside_root = 0 AND s.rel_path IS NOT NULL AND {s_lib}"
                );
                let mut songs = query_songs(conn, &sql, [resolved.key])?;
                Ok(songs.pop())
            })
            .await?)
    }

    /// `getAlbumList` / `getAlbumList2`.
    pub async fn get_album_list(
        &self,
        q: AlbumListQuery,
        scope: LibraryScope,
    ) -> Result<Vec<AlbumItem>, QueryError> {
        if q.sort == AlbumListSort::Starred || q.size == 0 {
            return Ok(Vec::new());
        }
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let limit = q.size.min(500) as i64;
                let offset = q.offset as i64;
                match q.sort {
                    AlbumListSort::ByYear => {
                        let from = q.from_year.unwrap_or(0);
                        let to = q.to_year.unwrap_or(9999);
                        let (lo, hi, dir) = if from <= to {
                            (from, to, "ASC")
                        } else {
                            (to, from, "DESC")
                        };
                        let sql = format!(
                            "SELECT a.ak
                             FROM album a
                             WHERE a.missing_since IS NULL AND {a_lib}
                               AND ({ALBUM_FIRST_YEAR} BETWEEN ?1 AND ?2 OR {ALBUM_YEAR} BETWEEN ?1 AND ?2)
                             ORDER BY {ALBUM_YEAR_ORDER} {dir}, a.release_date {dir}, LOWER(a.name) ASC, a.ak ASC
                             LIMIT ?3 OFFSET ?4"
                        );
                        let keys = query_keys(conn, &sql, params![lo, hi, limit, offset])?;
                        albums_by_keys(conn, &keys)
                    }
                    AlbumListSort::ByGenre => {
                        let genre = q.genre.unwrap_or_default();
                        if genre.trim().is_empty() {
                            return Ok(Vec::new());
                        }
                        let sql = format!(
                            "SELECT a.ak
                             FROM album a
                             WHERE a.missing_since IS NULL AND {a_lib}
                               AND (LOWER(a.genre) = LOWER(?1) OR a.ak IN (
                                   SELECT ag.ak FROM genre g JOIN album_genre ag ON ag.gk = g.gk
                                   WHERE LOWER(g.name) = LOWER(?1)))
                             ORDER BY LOWER(COALESCE(NULLIF(a.order_album_name, ''), a.name)) ASC, a.ak ASC
                             LIMIT ?2 OFFSET ?3"
                        );
                        let keys = query_keys(conn, &sql, params![genre.trim(), limit, offset])?;
                        albums_by_keys(conn, &keys)
                    }
                    AlbumListSort::Random => {
                        let sql =
                            format!("SELECT a.ak FROM album a WHERE a.missing_since IS NULL AND {a_lib}");
                        let mut keys = query_keys(conn, &sql, [])?;
                        keys.sort_by_key(|ak| (shuffled(q.seed, *ak), *ak));
                        let page: Vec<i64> = keys
                            .into_iter()
                            .skip(q.offset)
                            .take(q.size.min(500))
                            .collect();
                        albums_by_keys(conn, &page)
                    }
                    other => {
                        let newest = format!("{ALBUM_ADDED} DESC, a.ak DESC");
                        let order = match other {
                            AlbumListSort::Newest => newest.as_str(),
                            AlbumListSort::Recent | AlbumListSort::Frequent => {
                                "a.updated_utc DESC, a.ak DESC"
                            }
                            AlbumListSort::Highest | AlbumListSort::AlphabeticalByName => {
                                "LOWER(COALESCE(NULLIF(a.order_album_name, ''), a.name)) ASC, a.ak ASC"
                            }
                            AlbumListSort::AlphabeticalByArtist => {
                                "a.compilation ASC, \
                                 LOWER(COALESCE(NULLIF(a.order_album_artist_name, ''), a.album_artist)) ASC, \
                                 LOWER(COALESCE(NULLIF(a.order_album_name, ''), a.name)) ASC, a.ak ASC"
                            }
                            AlbumListSort::Random
                            | AlbumListSort::ByYear
                            | AlbumListSort::ByGenre
                            | AlbumListSort::Starred => {
                                unreachable!()
                            }
                        };
                        let sql = format!(
                            "SELECT a.ak
                             FROM album a
                             WHERE a.missing_since IS NULL AND {a_lib}
                             ORDER BY {order}
                             LIMIT ?1 OFFSET ?2"
                        );
                        let keys = query_keys(conn, &sql, params![limit, offset])?;
                        albums_by_keys(conn, &keys)
                    }
                }
            })
            .await?)
    }

    /// `getRandomSongs`
    pub async fn get_random_songs(
        &self,
        q: RandomSongsQuery,
        scope: LibraryScope,
    ) -> Result<Vec<SongItem>, QueryError> {
        if q.size == 0 {
            return Ok(Vec::new());
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let limit = q.size.min(500) as i64;
                let mut clauses = vec![
                    "s.missing_since IS NULL".to_string(),
                    "s.outside_root = 0".to_string(),
                    s_lib,
                ];
                let mut values: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(genre) = q.genre.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
                    let idx = values.len() + 1;
                    clauses.push(format!(
                        "(LOWER(s.genre) = LOWER(?{idx}) OR s.sk IN (
                            SELECT sg.sk FROM genre g JOIN song_genre sg ON sg.gk = g.gk
                            WHERE LOWER(g.name) = LOWER(?{idx})
                        ))"
                    ));
                    values.push(rusqlite::types::Value::Text(genre.to_string()));
                }
                if let Some(from) = q.from_year {
                    let idx = values.len() + 1;
                    clauses.push(format!("s.year >= ?{idx}"));
                    values.push(rusqlite::types::Value::Integer(from));
                }
                if let Some(to) = q.to_year {
                    let idx = values.len() + 1;
                    clauses.push(format!("s.year <= ?{idx}"));
                    values.push(rusqlite::types::Value::Integer(to));
                }
                let limit_idx = values.len() + 1;
                values.push(rusqlite::types::Value::Integer(limit));
                let sql = format!(
                    "SELECT s.sk FROM song s INDEXED BY song_present
                     WHERE {}
                     ORDER BY RANDOM()
                     LIMIT ?{limit_idx}",
                    clauses.join(" AND ")
                );
                let keys = query_keys(conn, &sql, rusqlite::params_from_iter(values))?;
                songs_by_keys(conn, &keys)
            })
            .await?)
    }

    /// `getSongsByGenre`
    pub async fn get_songs_by_genre(
        &self,
        genre: String,
        count: usize,
        offset: usize,
        scope: LibraryScope,
    ) -> Result<Vec<SongItem>, QueryError> {
        let genre = genre.trim().to_string();
        if genre.is_empty() || count == 0 {
            return Ok(Vec::new());
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let limit = count.min(500) as i64;
                let offset = offset as i64;
                let sql = format!(
                    "SELECT s.sk FROM song s INDEXED BY song_present
                     WHERE s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib}
                       AND (LOWER(s.genre) = LOWER(?1) OR s.sk IN (
                           SELECT sg.sk FROM genre g JOIN song_genre sg ON sg.gk = g.gk
                           WHERE LOWER(g.name) = LOWER(?1)))
                     ORDER BY s.sk ASC
                     LIMIT ?2 OFFSET ?3"
                );
                let keys = query_keys(conn, &sql, params![genre, limit, offset])?;
                songs_by_keys(conn, &keys)
            })
            .await?)
    }

    /// `search` / `search2` / `search3`.
    ///
    /// Handles both real text queries ([`search::find`]) and Symfonium's empty or literal `""`
    /// full-sync pagination query.
    pub async fn search(&self, q: SearchQuery, scope: LibraryScope) -> Result<SearchResults, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(SearchResults::default());
        };
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(SearchResults::default());
        };
        Ok(self
            .store
            .read(move |conn| {
                let clean = q.query.trim().trim_matches('"').trim().to_string();
                let artist_limit = q.artist_count.min(500) as i64;
                let artist_offset = q.artist_offset as i64;
                let album_limit = q.album_count.min(500) as i64;
                let album_offset = q.album_offset as i64;
                let song_limit = q.song_count.min(500) as i64;
                let song_offset = q.song_offset as i64;

                let album_count = artist_album_count_sql(&a_lib, &s_lib);
                if clean.is_empty() {
                    let artists = if artist_limit > 0 {
                        let sql = format!(
                            "SELECT ar.id, ar.name, {ARTIST_SORT_NAME}, ar.order_artist_name, ar.mbz_artist_id,
                                    {album_count}
                             FROM artist ar
                             WHERE ar.missing_since IS NULL
                               AND EXISTS (
                                   SELECT 1 FROM song_artist sa
                                   JOIN song s ON s.sk = sa.sk
                                   WHERE sa.rk = ar.rk
                                     AND s.missing_since IS NULL AND s.outside_root = 0
                                     AND s.rel_path IS NOT NULL AND {s_lib}
                               )
                             ORDER BY ar.rk ASC
                             LIMIT ?1 OFFSET ?2"
                        );
                        query_artists(conn, &sql, params![artist_limit, artist_offset])?
                    } else {
                        Vec::new()
                    };

                    let albums = if album_limit > 0 {
                        let sql = format!(
                            "SELECT {ALBUM_SELECT_COLS}
                             FROM album a
                             WHERE a.missing_since IS NULL AND {a_lib}
                             ORDER BY a.ak ASC
                             LIMIT ?1 OFFSET ?2"
                        );
                        query_albums(conn, &sql, params![album_limit, album_offset])?
                    } else {
                        Vec::new()
                    };

                    let songs = if song_limit > 0 {
                        let sql = format!(
                            "SELECT s.sk FROM song s INDEXED BY song_present
                             WHERE s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib}
                             ORDER BY s.sk ASC
                             LIMIT ?1 OFFSET ?2"
                        );
                        let keys = query_keys(conn, &sql, params![song_limit, song_offset])?;
                        songs_by_keys(conn, &keys)?
                    } else {
                        Vec::new()
                    };

                    return Ok(SearchResults {
                        artists,
                        albums,
                        songs,
                    });
                }

                let find = |wanted, limit, offset| search::find(conn, wanted, &clean, &scope, limit, offset);
                let artists = find(Wanted::Artist, artist_limit, artist_offset)?;
                let artists_sql = format!(
                    "SELECT ar.id, ar.name, {ARTIST_SORT_NAME}, ar.order_artist_name, ar.mbz_artist_id,
                            {album_count}
                     FROM json_each(?1) k CROSS JOIN artist ar ON ar.rk = k.value
                     ORDER BY k.key"
                );
                Ok(SearchResults {
                    artists: query_artists(conn, &artists_sql, [keys_json(&artists)])?,
                    albums: albums_by_keys(conn, &find(Wanted::Album, album_limit, album_offset)?)?,
                    songs: songs_by_keys(conn, &find(Wanted::Song, song_limit, song_offset)?)?,
                })
            })
            .await?)
    }

    /// Resolves a song ID (live or alias) to its full disk path and row metadata.
    pub async fn resolve_song_file(
        &self,
        id: String,
        scope: LibraryScope,
    ) -> Result<Option<ResolvedSongFile>, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| {
                let Some(resolved) = id_authority::resolve(conn, IdKind::Song, &id)? else {
                    return Ok(None);
                };
                load_resolved_song_by_sk(conn, resolved.key, &s_lib)
            })
            .await?)
    }

    /// Looks up a song by artist and title (case-insensitive) for legacy `getLyrics`.
    pub async fn find_song_file_by_artist_title(
        &self,
        artist: String,
        title: String,
        scope: LibraryScope,
    ) -> Result<Option<ResolvedSongFile>, QueryError> {
        let artist = artist.trim().to_string();
        let title = title.trim().to_string();
        if title.is_empty() {
            return Ok(None);
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| {
                let sk: Option<i64> = if artist.is_empty() {
                    conn.query_row(
                        &format!(
                            "SELECT s.sk FROM song s
                             WHERE s.missing_since IS NULL AND s.outside_root = 0
                               AND s.rel_path IS NOT NULL AND {s_lib}
                               AND LOWER(s.title) = LOWER(?1)
                             ORDER BY s.sk ASC LIMIT 1"
                        ),
                        [&title],
                        |row| row.get(0),
                    )
                    .optional()?
                } else {
                    conn.query_row(
                        &format!(
                            "SELECT s.sk FROM song s
                             WHERE s.missing_since IS NULL AND s.outside_root = 0
                               AND s.rel_path IS NOT NULL AND {s_lib}
                               AND LOWER(s.title) = LOWER(?1)
                               AND (LOWER(s.artist) = LOWER(?2) OR LOWER(s.album_artist) = LOWER(?2))
                             ORDER BY s.sk ASC LIMIT 1"
                        ),
                        params![title, artist],
                        |row| row.get(0),
                    )
                    .optional()?
                };
                match sk {
                    Some(sk) => load_resolved_song_by_sk(conn, sk, &s_lib),
                    None => Ok(None),
                }
            })
            .await?)
    }

    /// Resolves a `getCoverArt` ID (handling optional `mf-` / `al-` / `ar-` / `dc-` prefixes and `_<tag>`
    /// cache-busting suffixes) to an embedded-art audio path and/or folder sidecar images.
    pub async fn resolve_cover_target(
        &self,
        raw_id: String,
        scope: LibraryScope,
    ) -> Result<Option<CoverTarget>, QueryError> {
        let raw_id = raw_id.trim().to_string();
        if raw_id.is_empty() {
            return Ok(None);
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(None);
        };
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(None);
        };
        let Some(f_lib) = scope.sql_clause("f") else {
            return Ok(None);
        };
        Ok(self
            .store
            .read(move |conn| {
                let (kind_hint, body) = if let Some(rest) = raw_id.strip_prefix("mf-") {
                    (Some("mf"), rest)
                } else if let Some(rest) = raw_id.strip_prefix("al-") {
                    (Some("al"), rest)
                } else if let Some(rest) = raw_id.strip_prefix("ar-") {
                    (Some("ar"), rest)
                } else if let Some(rest) = raw_id.strip_prefix("dc-") {
                    (Some("dc"), rest)
                } else {
                    (None, raw_id.as_str())
                };

                // Try exact candidate first, then strip a trailing `_<tag>` cache suffix.
                let mut candidates = vec![body.to_string()];
                if let Some((base, _)) = body.rsplit_once('_')
                    && !base.is_empty()
                {
                    candidates.push(base.to_string());
                }

                for candidate in &candidates {
                    let mut found = match kind_hint {
                        Some("mf") | None => covers::of_song(conn, candidate, &s_lib)?,
                        Some("dc") => covers::of_disc(conn, candidate, &a_lib)?,
                        _ => None,
                    };
                    if found.is_none() && matches!(kind_hint, Some("al") | None) {
                        found = covers::of_album(conn, candidate, &a_lib)?;
                    }
                    if found.is_none() && matches!(kind_hint, Some("ar") | None) {
                        found = covers::of_artist(conn, candidate, &a_lib, &s_lib)?;
                    }
                    if found.is_none() && kind_hint.is_none() {
                        found = covers::of_folder(conn, candidate, &f_lib)?;
                    }
                    if found.is_some() {
                        return Ok(found);
                    }
                }
                Ok(None)
            })
            .await?)
    }

    /// Loads every present song in `scope` (used by the Smart Playlist rule engine).
    pub async fn list_all_songs(&self, scope: LibraryScope) -> Result<Vec<SongItem>, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let sql = format!(
                    "SELECT {SONG_SELECT_COLS}
                     {SONG_FROM_SQL}
                     WHERE s.missing_since IS NULL AND s.outside_root = 0
                       AND s.rel_path IS NOT NULL AND {s_lib}
                     ORDER BY s.sk ASC"
                );
                query_songs(conn, &sql, [])
            })
            .await?)
    }

    /// Hydrates a list of song IDs (resolving both live IDs and aliases) in caller order.
    pub async fn get_songs_by_ids(
        &self,
        ids: Vec<String>,
        scope: LibraryScope,
    ) -> Result<Vec<SongItem>, QueryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let keys = visible_songs(conn, &ids, &s_lib)?;
                let unique: BTreeSet<i64> = keys.iter().map(|(_, sk)| *sk).collect();
                let unique: Vec<i64> = unique.into_iter().collect();
                let songs: HashMap<i64, SongItem> = unique
                    .iter()
                    .copied()
                    .zip(songs_by_keys(conn, &unique)?)
                    .collect();
                Ok(keys.iter().filter_map(|(_, sk)| songs.get(sk).cloned()).collect())
            })
            .await?)
    }

    /// The songs `ids` name, by the id each was asked for under, which may be an old one.
    pub async fn songs_by_asked_id(
        &self,
        ids: Vec<String>,
        scope: LibraryScope,
    ) -> Result<HashMap<String, SongItem>, QueryError> {
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(HashMap::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let unique: Vec<String> = ids
                    .into_iter()
                    .collect::<BTreeSet<String>>()
                    .into_iter()
                    .collect();
                let found = visible_songs(conn, &unique, &s_lib)?;
                let keys: Vec<i64> = found
                    .iter()
                    .map(|(_, sk)| *sk)
                    .collect::<BTreeSet<i64>>()
                    .into_iter()
                    .collect();
                let songs: HashMap<i64, SongItem> =
                    keys.iter().copied().zip(songs_by_keys(conn, &keys)?).collect();
                Ok(found
                    .into_iter()
                    .filter_map(|(place, sk)| Some((unique[place].clone(), songs.get(&sk)?.clone())))
                    .collect())
            })
            .await?)
    }

    /// Summarizes an ordered list of local song IDs (preserving duplicates and resolving aliases)
    /// using SQL `COUNT(*)` / `SUM(duration)` and fetching only the first resolved track's cover.
    pub async fn summarize_local_playlist_tracks(
        &self,
        ids: &[String],
        scope: LibraryScope,
    ) -> Result<LocalPlaylistSummary, QueryError> {
        if ids.is_empty() {
            return Ok(LocalPlaylistSummary::default());
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(LocalPlaylistSummary::default());
        };
        let ids_json = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_string());
        Ok(self
            .store
            .read(move |conn| {
                let agg_sql = format!(
                    "WITH wanted(ord, req_id) AS (
                         SELECT CAST(key AS INTEGER), value FROM json_each(?1)
                     ),
                     resolved AS (
                         SELECT w.ord, COALESCE(s_direct.sk, sa.sk) AS sk
                         FROM wanted w
                         LEFT JOIN song s_direct ON s_direct.id = w.req_id
                         LEFT JOIN song_alias sa ON s_direct.sk IS NULL AND sa.id = w.req_id
                     )
                     SELECT COUNT(*), COALESCE(SUM(CAST(ROUND(MAX(s.duration, 0)) AS INTEGER)), 0)
                     FROM resolved r
                     JOIN song s ON s.sk = r.sk
                     WHERE s.missing_since IS NULL AND s.outside_root = 0
                       AND s.rel_path IS NOT NULL AND {s_lib}"
                );
                let (count, duration): (i64, i64) =
                    conn.query_row(&agg_sql, [&ids_json], |row| Ok((row.get(0)?, row.get(1)?)))?;
                let first_cover_art = if count > 0 {
                    let cover_sql = format!(
                        "WITH wanted(ord, req_id) AS (
                             SELECT CAST(key AS INTEGER), value FROM json_each(?1)
                         ),
                         resolved AS (
                             SELECT w.ord, COALESCE(s_direct.sk, sa.sk) AS sk
                             FROM wanted w
                             LEFT JOIN song s_direct ON s_direct.id = w.req_id
                             LEFT JOIN song_alias sa ON s_direct.sk IS NULL AND sa.id = w.req_id
                         )
                         SELECT s.id, s.cover_v
                         FROM resolved r
                         JOIN song s ON s.sk = r.sk
                         WHERE s.missing_since IS NULL AND s.outside_root = 0
                           AND s.rel_path IS NOT NULL AND {s_lib}
                         ORDER BY r.ord ASC
                         LIMIT 1"
                    );
                    conn.query_row(&cover_sql, [&ids_json], |row| {
                        let id: String = row.get(0)?;
                        let cover_v: Option<String> = row.get(1)?;
                        Ok(cover_v::versioned("mf", &id, cover_v.as_deref()))
                    })
                    .optional()?
                } else {
                    None
                };
                Ok(LocalPlaylistSummary {
                    song_count: usize::try_from(count.max(0)).unwrap_or(0),
                    duration: duration.max(0),
                    first_cover_art,
                })
            })
            .await?)
    }

    /// Resolves duration and cover art for a set of local song IDs without hydrating full
    /// `SongItem` structs or loading genres/annotations.
    pub async fn summarize_songs_by_ids(
        &self,
        ids: Vec<String>,
        scope: LibraryScope,
    ) -> Result<HashMap<String, SongSummary>, QueryError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(HashMap::new());
        };
        let mut unique: Vec<String> = Vec::with_capacity(ids.len());
        let mut seen: HashSet<String> = HashSet::with_capacity(ids.len());
        for id in ids {
            if seen.insert(id.clone()) {
                unique.push(id);
            }
        }
        let ids_json = serde_json::to_string(&unique).unwrap_or_else(|_| "[]".to_string());
        Ok(self
            .store
            .read(move |conn| {
                let sql = format!(
                    "WITH wanted(req_id) AS (
                         SELECT value FROM json_each(?1)
                     ),
                     resolved AS (
                         SELECT w.req_id, COALESCE(s_direct.sk, sa.sk) AS sk
                         FROM wanted w
                         LEFT JOIN song s_direct ON s_direct.id = w.req_id
                         LEFT JOIN song_alias sa ON s_direct.sk IS NULL AND sa.id = w.req_id
                     )
                     SELECT r.req_id, s.id, s.duration, s.cover_v
                     FROM resolved r
                     JOIN song s ON s.sk = r.sk
                     WHERE s.missing_since IS NULL AND s.outside_root = 0
                       AND s.rel_path IS NOT NULL AND {s_lib}"
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut out = HashMap::new();
                let mut rows = stmt.query([&ids_json])?;
                while let Some(row) = rows.next()? {
                    let req_id: String = row.get(0)?;
                    let live_id: String = row.get(1)?;
                    let duration_f: f64 = row.get(2)?;
                    let cover_v: Option<String> = row.get(3)?;
                    out.insert(
                        req_id,
                        SongSummary {
                            duration: (duration_f.round() as i64).max(0),
                            cover_art: cover_v::versioned("mf", &live_id, cover_v.as_deref()),
                        },
                    );
                }
                Ok(out)
            })
            .await?)
    }

    /// Hydrates a list of album IDs (resolving both live IDs and aliases) in caller order.
    pub async fn get_albums_by_ids(
        &self,
        ids: Vec<String>,
        scope: LibraryScope,
    ) -> Result<Vec<AlbumItem>, QueryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let keys: Vec<i64> = visible_albums(conn, &ids, &a_lib)?
                    .into_iter()
                    .map(|(_, ak)| ak)
                    .collect();
                albums_by_keys(conn, &keys)
            })
            .await?)
    }

    /// One page of the albums `ids` name, in their order, each once and with its place in `ids`:
    /// only the page's rows are read.
    pub async fn album_page(
        &self,
        ids: Vec<String>,
        offset: usize,
        size: usize,
        scope: LibraryScope,
    ) -> Result<Vec<(usize, AlbumItem)>, QueryError> {
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let mut seen = HashSet::new();
                let page: Vec<(usize, i64)> = visible_albums(conn, &ids, &a_lib)?
                    .into_iter()
                    .filter(|(_, ak)| seen.insert(*ak))
                    .skip(offset)
                    .take(size)
                    .collect();
                let keys: Vec<i64> = page.iter().map(|(_, ak)| *ak).collect();
                let albums = albums_by_keys(conn, &keys)?;
                Ok(page.into_iter().map(|(place, _)| place).zip(albums).collect())
            })
            .await?)
    }

    /// Hydrates a list of artist IDs (resolving both live IDs and aliases) in caller order.
    pub async fn get_artists_by_ids(
        &self,
        ids: Vec<String>,
        scope: LibraryScope,
    ) -> Result<Vec<ArtistItem>, QueryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if let Some(detail) = load_artist_detail(conn, &id, &a_lib, &s_lib)? {
                        out.push(detail.artist);
                    }
                }
                Ok(out)
            })
            .await?)
    }

    /// Resolves any live or historical alias ID to its canonical `(ItemType, live_id)` so stars,
    /// ratings, and scrobbles always land on the current live entity ID.
    pub async fn resolve_entity_id(
        &self,
        id: String,
        kind_hint: Option<ItemType>,
    ) -> Result<Option<(ItemType, String)>, QueryError> {
        Ok(self
            .store
            .read(move |conn| {
                let order: &[ItemType] = match kind_hint {
                    Some(ItemType::Song) => &[ItemType::Song, ItemType::Album, ItemType::Artist],
                    Some(ItemType::Album) => &[ItemType::Album, ItemType::Song, ItemType::Artist],
                    Some(ItemType::Artist) => &[ItemType::Artist, ItemType::Album, ItemType::Song],
                    None => &[ItemType::Song, ItemType::Album, ItemType::Artist],
                };
                for &kind in order {
                    let id_kind = match kind {
                        ItemType::Song => IdKind::Song,
                        ItemType::Album => IdKind::Album,
                        ItemType::Artist => IdKind::Artist,
                    };
                    if let Some(resolved) = id_authority::resolve(conn, id_kind, &id)? {
                        return Ok(Some((kind, resolved.live_id)));
                    }
                }
                Ok(None)
            })
            .await?)
    }

    /// Returns ordered canonical song IDs belonging to an album (live or alias ID).
    pub async fn get_album_song_ids(
        &self,
        album_id: String,
        scope: LibraryScope,
    ) -> Result<Vec<String>, QueryError> {
        let Some(a_lib) = scope.sql_clause("a") else {
            return Ok(Vec::new());
        };
        let Some(s_lib) = scope.sql_clause("s") else {
            return Ok(Vec::new());
        };
        Ok(self
            .store
            .read(move |conn| {
                let Some(detail) = load_album_detail(conn, &album_id, &a_lib, &s_lib)? else {
                    return Ok(Vec::new());
                };
                Ok(detail.songs.into_iter().map(|s| s.id).collect())
            })
            .await?)
    }
}

// ---------------------------------------------------------------------------------------
// Internal SQL helpers (executed inside `Store::read` closures)
// ---------------------------------------------------------------------------------------

/// The newest and oldest year of an album `a`: the years its songs first came out, else the
/// years of this release.
macro_rules! album_year {
    () => {
        "COALESCE(NULLIF(a.max_original_year, 0), a.max_year)"
    };
}
pub(super) const ALBUM_YEAR: &str = album_year!();
pub(super) const ALBUM_FIRST_YEAR: &str = "COALESCE(NULLIF(a.min_original_year, 0), a.min_year)";
/// What albums sort by under a year, the whole original date when they have one.
pub(super) const ALBUM_YEAR_ORDER: &str = "COALESCE(NULLIF(a.original_date, ''), CAST(a.max_year AS TEXT))";

macro_rules! recently_added_by {
    () => {
        "(SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.recently_added_by') END \
          FROM meta WHERE key = 'navidrome_rules')"
    };
}
macro_rules! album_added {
    () => {
        concat!(
            "CASE ",
            recently_added_by!(),
            " WHEN 'birth' THEN COALESCE((SELECT MIN(b.birth_utc) FROM song b \
                  WHERE b.album_fk = a.ak AND b.rel_path IS NOT NULL), a.created_utc) \
              WHEN 'modtime' THEN COALESCE((SELECT MAX(m.mtime_ns) / 1000000 FROM song m \
                  WHERE m.album_fk = a.ak AND m.rel_path IS NOT NULL), a.created_utc) \
              ELSE a.created_utc END"
        )
    };
}
macro_rules! song_added {
    () => {
        concat!(
            "CASE ",
            recently_added_by!(),
            " WHEN 'birth' THEN s.birth_utc WHEN 'modtime' THEN s.mtime_ns / 1000000 \
              ELSE s.created_utc END"
        )
    };
}
/// Whether names carry their subtitle and their album version (Navidrome's `AppendSubtitle` and
/// `AppendAlbumVersion`, on unless turned off).
macro_rules! shown_names {
    () => {
        "COALESCE((SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.append_subtitle') END \
                   FROM meta WHERE key = 'navidrome_rules'), 1), \
         COALESCE((SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.append_album_version') END \
                   FROM meta WHERE key = 'navidrome_rules'), 1)"
    };
}
/// When an album `a` counts as added, in milliseconds, by Navidrome's `RecentlyAddedBy` the
/// library was given.
pub(super) const ALBUM_ADDED: &str = album_added!();
/// [`ALBUM_ADDED`] for a song `s`.
pub(super) const SONG_ADDED: &str = song_added!();

const SONG_SELECT_COLS: &str = concat!(
    "\
    s.sk, s.id, COALESCE(f.id, ''), COALESCE(a.id, s.album_id), \
    s.title, s.album, s.artist, s.artist_id, s.album_artist, \
    s.track_number, s.disc_number, s.year, s.genre, \
    s.size, s.suffix, s.duration, s.bit_rate, s.bit_depth, s.sample_rate, s.channels, \
    s.rel_path, ",
    song_added!(),
    ", s.explicit_status, s.mbz_recording_id, \
    s.rg_track_gain, s.rg_track_peak, s.rg_album_gain, s.rg_album_peak, \
    s.bpm, s.comment, \
    CASE WHEN (SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.prefer_sort_tags') END \
               FROM meta WHERE key = 'navidrome_rules') AND s.sort_title != '' \
         THEN s.sort_title ELSE s.order_title END, \
    s.compilation, s.cover_v, s.tags, ",
    shown_names!()
);

/// The name an app sorts an artist by, of `artist ar`: the same rule as a song's and an album's.
const ARTIST_SORT_NAME: &str = "\
    CASE WHEN (SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.prefer_sort_tags') END \
               FROM meta WHERE key = 'navidrome_rules') AND ar.sort_artist_name != '' \
         THEN ar.sort_artist_name ELSE ar.order_artist_name END";

const SONG_FROM_SQL: &str = "\
    FROM song s \
    LEFT JOIN folder f ON f.fk = s.folder_fk \
    LEFT JOIN album a ON a.ak = s.album_fk";

const ALBUM_SELECT_COLS: &str = concat!(
    "\
    a.ak, a.id, a.name, a.album_artist, a.album_artist_id, \
    a.song_count, a.duration, ",
    album_added!(),
    ", ",
    album_year!(),
    ", a.genre, \
    a.compilation, a.explicit_status, a.mbz_album_id, \
    CASE WHEN (SELECT CASE WHEN json_valid(value) THEN json_extract(value, '$.prefer_sort_tags') END \
               FROM meta WHERE key = 'navidrome_rules') AND a.sort_album_name != '' \
         THEN a.sort_album_name ELSE a.order_album_name END, \
    a.release_date, a.original_date, a.cover_v, a.tags, a.credits, a.discs, ",
    shown_names!()
);

/// The keys a query picks, in its order; the rows are read after, by [`songs_by_keys`] or
/// [`albums_by_keys`], so a list sorts keys and not whole rows.
fn query_keys<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> rusqlite::Result<Vec<i64>> {
    conn.prepare(sql)?.query_map(params, |row| row.get(0))?.collect()
}

fn keys_json(keys: &[i64]) -> String {
    serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string())
}

fn songs_by_keys(conn: &Connection, keys: &[i64]) -> rusqlite::Result<Vec<SongItem>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {SONG_SELECT_COLS}
         FROM json_each(?1) k CROSS JOIN song s ON s.sk = k.value
         LEFT JOIN folder f ON f.fk = s.folder_fk
         LEFT JOIN album a ON a.ak = s.album_fk
         ORDER BY k.key"
    );
    query_songs(conn, &sql, [keys_json(keys)])
}

fn albums_by_keys(conn: &Connection, keys: &[i64]) -> rusqlite::Result<Vec<AlbumItem>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let sql = format!(
        "SELECT {ALBUM_SELECT_COLS}
         FROM json_each(?1) k CROSS JOIN album a ON a.ak = k.value
         ORDER BY k.key"
    );
    query_albums(conn, &sql, [keys_json(keys)])
}

/// The keys `ids` name, old ids too, whose row `sql` still answers, each with its place in `ids`.
fn visible(
    conn: &Connection,
    kind: IdKind,
    ids: &[String],
    sql: &str,
) -> rusqlite::Result<Vec<(usize, i64)>> {
    let mut shown = conn.prepare(sql)?;
    let mut out = Vec::with_capacity(ids.len());
    for (place, id) in ids.iter().enumerate() {
        if let Some(resolved) = id_authority::resolve(conn, kind, id)?
            && shown.exists([resolved.key])?
        {
            out.push((place, resolved.key));
        }
    }
    Ok(out)
}

fn visible_songs(conn: &Connection, ids: &[String], s_lib: &str) -> rusqlite::Result<Vec<(usize, i64)>> {
    let sql = format!(
        "SELECT 1 FROM song s WHERE s.sk = ?1 AND s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib}"
    );
    visible(conn, IdKind::Song, ids, &sql)
}

fn visible_albums(conn: &Connection, ids: &[String], a_lib: &str) -> rusqlite::Result<Vec<(usize, i64)>> {
    let sql = format!("SELECT 1 FROM album a WHERE a.ak = ?1 AND a.missing_since IS NULL AND {a_lib}");
    visible(conn, IdKind::Album, ids, &sql)
}

/// Where `key` falls in the random order of `seed`.
fn shuffled(seed: u64, key: i64) -> u64 {
    let mut x = seed ^ (key as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn read_song_row(row: &Row<'_>) -> rusqlite::Result<(i64, SongItem)> {
    let sk: i64 = row.get(0)?;
    let id: String = row.get(1)?;
    let folder_id: String = row.get(2)?;
    let album_id: String = row.get(3)?;
    let title: String = row.get(4)?;
    let album: String = row.get(5)?;
    let artist: String = row.get(6)?;
    let artist_id: String = row.get(7)?;
    let album_artist: String = row.get(8)?;
    let track: i64 = row.get(9)?;
    let disc_number: i64 = row.get(10)?;
    let year: i64 = row.get(11)?;
    let genre: String = row.get(12)?;
    let size: i64 = row.get(13)?;
    let suffix: String = row.get(14)?;
    let duration_f: f64 = row.get(15)?;
    let bit_rate: i64 = row.get(16)?;
    let bit_depth: Option<i64> = row.get(17)?;
    let sampling_rate: i64 = row.get(18)?;
    let channel_count: i64 = row.get(19)?;
    let rel_bytes: Option<Vec<u8>> = row.get(20)?;
    let created_utc: i64 = row.get(21)?;
    let explicit_status =
        crate::services::family::audio_gate::ExplicitMark::normalize_status(&row.get::<_, String>(22)?)
            .to_string();
    let mbz_recording_id: String = row.get(23)?;
    let rg_track_gain: Option<f64> = row.get(24)?;
    let rg_track_peak: Option<f64> = row.get(25)?;
    let rg_album_gain: Option<f64> = row.get(26)?;
    let rg_album_peak: Option<f64> = row.get(27)?;
    let bpm: Option<i64> = row.get(28)?;
    let comment: String = row.get(29)?;
    let sort_name: String = row.get(30)?;
    let compilation: i64 = row.get(31)?;
    let cover_v: Option<String> = row.get(32)?;
    let tags: String = row.get(33)?;
    let shown = os_fields::Shown {
        subtitles: row.get(34)?,
        album_versions: row.get(35)?,
    };

    let path = rel_bytes
        .map(|b| LibPath::from_bytes(b).display().into_owned())
        .unwrap_or_default();
    let suffix_clean = if suffix.is_empty() {
        Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
    } else {
        suffix
    };
    let content_type = content_type_for_file(&format!("track.{suffix_clean}")).to_string();
    let parent = if !album_id.is_empty() {
        album_id.clone()
    } else {
        folder_id
    };

    Ok((
        sk,
        SongItem {
            cover_art: cover_v::versioned("mf", &id, cover_v.as_deref()),
            id,
            parent,
            title,
            album,
            artist,
            album_artist,
            track,
            disc_number,
            year,
            genre,
            genres: Vec::new(),
            size,
            content_type,
            suffix: suffix_clean,
            duration: duration_f.round() as i64,
            bit_rate,
            bit_depth,
            sampling_rate,
            channel_count,
            path,
            created: format_ms_utc(created_utc),
            album_id,
            artist_id,
            explicit_status,
            mbz_recording_id,
            replay_gain: ReplayGainItem {
                track_gain: rg_track_gain,
                track_peak: rg_track_peak,
                album_gain: rg_album_gain,
                album_peak: rg_album_peak,
            },
            bpm,
            comment,
            sort_name,
            compilation: compilation != 0,
            starred: None,
            user_rating: 0,
            play_count: 0,
            played: None,
            os: SongOs {
                credits: Vec::new(),
                tags: os_fields::song_tags_of(&tags),
                shown,
                average_rating: None,
                bookmark_ms: 0,
            },
        },
    ))
}

/// Every credit of the songs with these keys, by song key, roles in byte order and each role in
/// the file's order.
fn credits_by_sk(conn: &Connection, sks: &[i64]) -> rusqlite::Result<HashMap<i64, Vec<Credit>>> {
    let mut out: HashMap<i64, Vec<Credit>> = HashMap::with_capacity(sks.len());
    for chunk in sks.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT sa.sk, sa.role, sa.sub_role, ar.id, ar.name
             FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
             WHERE sa.sk IN ({placeholders}) ORDER BY sa.sk ASC, sa.position ASC"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            out.entry(row.get(0)?).or_default().push(Credit {
                role: row.get(1)?,
                sub_role: row.get(2)?,
                id: row.get(3)?,
                name: row.get(4)?,
            });
        }
    }
    Ok(out)
}

fn query_songs<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<SongItem>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, read_song_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut genres_by_sk: HashMap<i64, Vec<String>> = HashMap::with_capacity(rows.len());
    for chunk in rows.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let gsql = format!(
            "SELECT sg.sk, g.name FROM song_genre sg JOIN genre g ON g.gk = sg.gk
             WHERE sg.sk IN ({placeholders}) ORDER BY sg.sk ASC, sg.position ASC"
        );
        let mut gstmt = conn.prepare(&gsql)?;
        let id_params: Vec<rusqlite::types::Value> = chunk
            .iter()
            .map(|(sk, _)| rusqlite::types::Value::Integer(*sk))
            .collect();
        let mut mapped = gstmt.query_map(rusqlite::params_from_iter(id_params), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        while let Some(pair) = mapped.next().transpose()? {
            genres_by_sk.entry(pair.0).or_default().push(pair.1);
        }
    }

    let sks: Vec<i64> = rows.iter().map(|(sk, _)| *sk).collect();
    let mut credits = credits_by_sk(conn, &sks)?;

    let mut out = Vec::with_capacity(rows.len());
    for (sk, mut song) in rows {
        song.genres = os_fields::own_genres(&song.os.tags, genres_by_sk.remove(&sk), &song.genre);
        song.os.credits = credits.remove(&sk).unwrap_or_default();
        out.push(song);
    }
    Ok(out)
}

fn read_album_row(row: &Row<'_>) -> rusqlite::Result<(i64, AlbumItem)> {
    let ak: i64 = row.get(0)?;
    let id: String = row.get(1)?;
    let name: String = row.get(2)?;
    let artist: String = row.get(3)?;
    let artist_id: String = row.get(4)?;
    let song_count: i64 = row.get(5)?;
    let duration_f: f64 = row.get(6)?;
    let created_utc: i64 = row.get(7)?;
    let year: i64 = row.get(8)?;
    let genre: String = row.get(9)?;
    let compilation: i64 = row.get(10)?;
    let explicit_status =
        crate::services::family::audio_gate::ExplicitMark::normalize_status(&row.get::<_, String>(11)?)
            .to_string();
    let mbz_album_id: String = row.get(12)?;
    let sort_name: String = row.get(13)?;
    let release_date: String = row.get(14)?;
    let original_date: String = row.get(15)?;
    let cover_v: Option<String> = row.get(16)?;
    let tags: String = row.get(17)?;
    let credits: String = row.get(18)?;
    let discs: String = row.get(19)?;
    let shown = os_fields::Shown {
        subtitles: row.get(20)?,
        album_versions: row.get(21)?,
    };
    Ok((
        ak,
        AlbumItem {
            cover_art: cover_v::versioned("al", &id, cover_v.as_deref()),
            id,
            name,
            artist,
            artist_id,
            song_count,
            duration: duration_f.round() as i64,
            created: format_ms_utc(created_utc),
            year,
            genre,
            genres: Vec::new(),
            compilation: compilation != 0,
            explicit_status,
            mbz_album_id,
            sort_name,
            release_date,
            original_date,
            starred: None,
            user_rating: 0,
            play_count: 0,
            played: None,
            os: AlbumOs {
                album_artists: os_fields::album_artists_of(&credits),
                tags: os_fields::album_tags_of(&tags),
                discs: os_fields::discs_of(&discs),
                shown,
                average_rating: None,
            },
        },
    ))
}

fn query_albums<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<AlbumItem>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, read_album_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut genres_by_ak: HashMap<i64, Vec<String>> = HashMap::with_capacity(rows.len());
    for chunk in rows.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let gsql = format!(
            "SELECT ag.ak, g.name FROM album_genre ag JOIN genre g ON g.gk = ag.gk
             WHERE ag.ak IN ({placeholders}) ORDER BY ag.ak ASC, ag.position ASC"
        );
        let mut gstmt = conn.prepare(&gsql)?;
        let id_params: Vec<rusqlite::types::Value> = chunk
            .iter()
            .map(|(ak, _)| rusqlite::types::Value::Integer(*ak))
            .collect();
        let mut mapped = gstmt.query_map(rusqlite::params_from_iter(id_params), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        while let Some(pair) = mapped.next().transpose()? {
            genres_by_ak.entry(pair.0).or_default().push(pair.1);
        }
    }

    let mut out = Vec::with_capacity(rows.len());
    for (ak, mut album) in rows {
        album.genres = os_fields::own_genres(&album.os.tags, genres_by_ak.remove(&ak), &album.genre);
        out.push(album);
    }
    Ok(out)
}

fn query_artists<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> rusqlite::Result<Vec<ArtistItem>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params, |row| {
            let id: String = row.get(0)?;
            let name: String = row.get(1)?;
            let sort_name: String = row.get(2)?;
            let order_name: String = row.get(3)?;
            let mbz_artist_id: String = row.get(4)?;
            let album_count: i64 = row.get(5)?;
            Ok(ArtistItem {
                cover_art: format!("ar-{id}"),
                id,
                name,
                album_count,
                sort_name,
                order_name,
                mbz_artist_id,
                average_rating: None,
                starred: None,
                user_rating: 0,
                play_count: 0,
                played: None,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_album_detail(
    conn: &Connection,
    id: &str,
    a_lib: &str,
    s_lib: &str,
) -> rusqlite::Result<Option<AlbumDetail>> {
    let Some(resolved) = id_authority::resolve(conn, IdKind::Album, id)? else {
        return Ok(None);
    };
    let album_sql = format!(
        "SELECT {ALBUM_SELECT_COLS}
         FROM album a
         WHERE a.ak = ?1 AND a.missing_since IS NULL AND {a_lib}"
    );
    let mut albums = query_albums(conn, &album_sql, [resolved.key])?;
    let Some(album) = albums.pop() else {
        return Ok(None);
    };
    let songs_sql = format!(
        "SELECT {SONG_SELECT_COLS}
         {SONG_FROM_SQL}
         WHERE s.album_fk = ?1 AND s.missing_since IS NULL
           AND s.outside_root = 0 AND s.rel_path IS NOT NULL AND {s_lib}
         ORDER BY s.disc_number ASC, s.track_number ASC, LOWER(s.title) ASC, s.sk ASC"
    );
    let songs = query_songs(conn, &songs_sql, [resolved.key])?;
    Ok(Some(AlbumDetail { album, songs }))
}

fn load_artist_detail(
    conn: &Connection,
    id: &str,
    a_lib: &str,
    s_lib: &str,
) -> rusqlite::Result<Option<ArtistDetail>> {
    let Some(resolved) = id_authority::resolve(conn, IdKind::Artist, id)? else {
        return Ok(None);
    };
    let artist_row: Option<(String, String, String, String, String)> = conn
        .query_row(
            &format!(
                "SELECT ar.id, ar.name, {ARTIST_SORT_NAME}, ar.order_artist_name, ar.mbz_artist_id
                 FROM artist ar
                 WHERE ar.rk = ?1 AND ar.missing_since IS NULL"
            ),
            [resolved.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((live_id, name, sort_name, order_name, mbz_artist_id)) = artist_row else {
        return Ok(None);
    };
    // Enforce library grant: artist must have at least one present song in allowed libraries.
    let visible: bool = conn.query_row(
        &format!(
            "SELECT EXISTS (
                 SELECT 1 FROM song_artist sa
                 JOIN song s ON s.sk = sa.sk
                 WHERE sa.rk = ?1 AND s.missing_since IS NULL
                   AND s.outside_root = 0 AND s.rel_path IS NOT NULL AND {s_lib}
             )"
        ),
        [resolved.key],
        |row| row.get(0),
    )?;
    if !visible {
        return Ok(None);
    }

    let albums_sql = format!(
        "SELECT {ALBUM_SELECT_COLS}
         FROM album a
         WHERE a.missing_since IS NULL AND {a_lib}
           AND a.ak IN (
               SELECT ak FROM album WHERE album_artist_id = ?1
               UNION
               SELECT s.album_fk FROM song_artist sa
               JOIN song s INDEXED BY song_present ON s.sk = sa.sk
               WHERE sa.rk = ?2 AND sa.role IN ('albumartist', 'artist')
                 AND s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib}
           )
         ORDER BY {ALBUM_YEAR_ORDER} ASC, a.release_date ASC, LOWER(COALESCE(NULLIF(a.order_album_name, ''), a.name)) ASC, a.ak ASC"
    );
    let albums = query_albums(conn, &albums_sql, params![live_id, resolved.key])?;
    let album_count = albums.len() as i64;
    Ok(Some(ArtistDetail {
        artist: ArtistItem {
            cover_art: format!("ar-{live_id}"),
            id: live_id,
            name,
            album_count,
            sort_name,
            order_name,
            mbz_artist_id,
            average_rating: None,
            starred: None,
            user_rating: 0,
            play_count: 0,
            played: None,
        },
        albums,
    }))
}

fn load_resolved_song_by_sk(
    conn: &Connection,
    sk: i64,
    s_lib: &str,
) -> rusqlite::Result<Option<ResolvedSongFile>> {
    let song_sql = format!(
        "SELECT {SONG_SELECT_COLS}
         {SONG_FROM_SQL}
         WHERE s.sk = ?1 AND s.missing_since IS NULL
           AND s.outside_root = 0 AND s.rel_path IS NOT NULL AND {s_lib}"
    );
    let mut songs = query_songs(conn, &song_sql, [sk])?;
    let Some(song) = songs.pop() else {
        return Ok(None);
    };
    let extra: Option<(Vec<u8>, Vec<u8>, String, Option<String>)> = conn
        .query_row(
            "SELECT l.root, s.rel_path, s.lyrics, s.raw_lyrics
             FROM song s
             JOIN library l ON l.lib = s.lib
             WHERE s.sk = ?1 AND s.rel_path IS NOT NULL",
            [sk],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((root_blob, rel_blob, lyrics, raw_lyrics)) = extra else {
        return Ok(None);
    };
    let root = root_from_blob(root_blob);
    let rel = LibPath::from_bytes(rel_blob);
    let path = join_lib_path(&root, &rel);
    Ok(Some(ResolvedSongFile {
        path,
        song,
        lyrics,
        raw_lyrics,
    }))
}

#[cfg(test)]
#[path = "query_cover_v_tests.rs"]
mod cover_v_tests;
