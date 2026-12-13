//! Strictly read-only reader and precheck inspector for Navidrome's `navidrome.db`.
//!
//! Opens `navidrome.db` with `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI` and `?mode=ro&immutable=1`
//! so SQLite never writes WAL/SHM sidecars or mutates mtime in Navidrome's data folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, NaiveDateTime};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::aes_gcm::{
    DEFAULT_NAVIDROME_KEY, NAVIDROME_KEY_SUM_PROPERTY, decrypt_navidrome_password, navidrome_key_sum,
};
use super::model::SourceKind;
use super::passwords::{
    UnusableUsername, UserPasswordOutcome, not_carried, plan_passwords_without_accounts, unusable_usernames,
};
use super::preflight::{
    MusicFilesPreflight, PreflightInput, PreflightLibraryRoot, PreflightSampleTrack,
    probe_music_files_preflight,
};
use crate::services::manage::rules::{RULES_MAX_BYTES, RULES_MAX_DEPTH, RULES_MAX_ITEMS, Rules};
use crate::services::own_library::card::grouped;

/// Minimum Navidrome goose migration number Octo supports migrating from (Navidrome 0.52+).
/// Older databases are refused with a clear upgrade prompt.
pub const MIN_NAVIDROME_MIGRATION: i64 = 20240101000000;

/// Error returned while inspecting or running a Navidrome migration.
#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    UnsupportedVersion(String),
    #[error("Could not open Navidrome database read-only: {0}")]
    OpenFailed(String),
    #[error("Migration failed: {0}")]
    Failed(String),
}

/// Optional credentials/secrets supplied during precheck or import.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MigrationOptions {
    pub db_path: String,
    pub password_key: Option<String>,
    pub admin_username: Option<String>,
    pub admin_password: Option<String>,
    pub last_fm_api_key: Option<String>,
    pub last_fm_secret: Option<String>,
    pub switch_to_octo_mode: bool,
    pub path_prefix_from: Option<String>,
    pub path_prefix_to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationCounts {
    pub users: usize,
    pub libraries: usize,
    pub user_library_grants: usize,
    pub songs: usize,
    pub albums: usize,
    pub artists: usize,
    pub annotations: usize,
    pub playlists: usize,
    pub smart_playlists: usize,
    pub play_queues: usize,
    pub bookmarks: usize,
    pub shares: usize,
    pub internet_radios: usize,
    pub player_caps: usize,
    pub last_fm_sessions: usize,
    pub listen_brainz_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationPreview {
    pub db_path: String,
    pub schema_version: i64,
    pub supported: bool,
    pub counts: MigrationCounts,
    pub custom_password_key_required: bool,
    pub password_key_verified: bool,
    /// The people whose password can't be carried and who have no Octo password to keep: the
    /// move won't switch to Octo mode until a password is set for each of them.
    pub users_needing_password_reset: Vec<String>,
    /// What the move does with each person's password, by name.
    pub password_outcomes: Vec<UserPasswordOutcome>,
    /// Navidrome usernames Octo can't make accounts for, with why: the move refuses until they
    /// are renamed in Navidrome.
    pub unusable_usernames: Vec<UnusableUsername>,
    pub needs_last_fm_keys: bool,
    pub last_fm_users: Vec<String>,
    pub listen_brainz_users: Vec<String>,
    pub warnings: Vec<String>,
    pub rollback_notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub music_files: Option<MusicFilesPreflight>,
}

/// In-memory snapshot extracted read-only from `navidrome.db`.
#[derive(Debug, Clone)]
pub struct NavidromeSnapshot {
    pub schema_version: i64,
    pub libraries: Vec<NdMigLibrary>,
    pub users: Vec<NdMigUser>,
    pub user_libraries: Vec<(String, i64)>,
    pub songs: Vec<NdMigSong>,
    pub albums: Vec<NdMigAlbum>,
    pub artists: Vec<NdMigArtist>,
    pub annotations: Vec<NdMigAnnotation>,
    pub playlists: Vec<NdMigPlaylist>,
    pub play_queues: Vec<NdMigPlayQueue>,
    pub bookmarks: Vec<NdMigBookmark>,
    pub shares: Vec<NdMigShare>,
    pub radios: Vec<NdMigRadio>,
    pub player_caps: Vec<NdMigPlayerCap>,
    pub last_fm_sessions: Vec<(String, String)>,
    pub listen_brainz_tokens: Vec<(String, String)>,
    /// True when a non-empty `-wal` sidecar existed beside `navidrome.db` and was replayed from a
    /// private temporary copy so uncommitted Navidrome writes were not lost.
    pub had_uncommitted_wal: bool,
    /// Navidrome's `PasswordsEncryptedKey` property: present only when its passwords are
    /// encrypted with a custom `PasswordEncryptionKey` (see [`super::aes_gcm::navidrome_key_sum`]).
    pub password_key_sum: Option<String>,
}

impl NavidromeSnapshot {
    /// The key entered for this database: Some(true) when it matches Navidrome's recorded custom
    /// key, Some(false) when Navidrome recorded a different one, None when nothing tells.
    pub fn entered_key_matches(&self, password_key: Option<&str>) -> Option<bool> {
        let recorded = self.password_key_sum.as_deref()?;
        let entered = password_key.map(str::trim).filter(|s| !s.is_empty())?;
        Some(navidrome_key_sum(entered).eq_ignore_ascii_case(recorded))
    }
}

#[derive(Debug, Clone)]
pub struct NdMigLibrary {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub pid_album: String,
    pub pid_track: String,
}

#[derive(Debug, Clone)]
pub struct NdMigUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub raw_password: String,
    pub decrypted_password: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigSong {
    pub id: String,
    pub library_id: i64,
    pub path: String,
    pub album_id: String,
    pub artist_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<i32>,
    pub missing: bool,
    /// When Navidrome added the song, in Unix milliseconds.
    pub added_ms: Option<i64>,
    pub birth_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NdMigAlbum {
    pub id: String,
    pub name: String,
    pub album_artist: String,
    pub missing: bool,
    pub added_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NdMigArtist {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct NdMigAnnotation {
    pub user_id: String,
    pub username: String,
    pub item_type: String,
    pub item_id: String,
    pub starred: bool,
    pub starred_at: Option<String>,
    pub rating: i32,
    pub play_count: i64,
    pub play_date: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigPlaylist {
    pub id: String,
    pub owner_username: String,
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub rules_json: Option<String>,
    pub song_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigPlayQueue {
    pub username: String,
    pub current_id: Option<String>,
    pub position_ms: i64,
    pub changed_by: String,
    pub song_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigBookmark {
    pub username: String,
    pub song_id: String,
    pub position_ms: i64,
    pub comment: String,
}

#[derive(Debug, Clone)]
pub struct NdMigShare {
    pub id: String,
    pub username: String,
    pub description: String,
    pub resource_ids: Vec<String>,
    pub expires_at: Option<String>,
    pub visit_count: i64,
    pub downloadable: bool,
}

#[derive(Debug, Clone)]
pub struct NdMigRadio {
    pub id: String,
    pub name: String,
    pub stream_url: String,
    pub home_page_url: String,
}

#[derive(Debug, Clone)]
pub struct NdMigPlayerCap {
    pub username: String,
    pub client: String,
    pub max_bit_rate: i32,
    pub transcoding_format: String,
}

/// RAII wrapper around a private temporary copy of `navidrome.db` (plus optional `-wal`/`-shm`
/// sidecars) so Octo never writes to Navidrome's directory while still replaying uncommitted WAL
/// frames faithfully and avoiding `immutable=1` data loss or non-ASCII URI encoding bugs.
/// Field order is load-bearing: `conn` drops before `_temp_dir` so SQLite closes its file handles
/// prior to temporary directory removal.
struct SnapshotHandle {
    conn: Connection,
    _temp_dir: Option<tempfile::TempDir>,
    had_uncommitted_wal: bool,
}

fn encode_sqlite_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for byte in raw.bytes() {
        match byte {
            b'?' => encoded.push_str("%3F"),
            b'#' => encoded.push_str("%23"),
            b'%' => encoded.push_str("%25"),
            b' ' => encoded.push_str("%20"),
            0x80..=0xFF => encoded.push_str(&format!("%{byte:02X}")),
            _ => encoded.push(byte as char),
        }
    }
    encoded.push_str("?mode=ro");
    encoded
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    std::path::PathBuf::from(os)
}

fn open_snapshot(path: &Path) -> Result<SnapshotHandle, MigrationError> {
    if !path.is_file() {
        return Err(MigrationError::InvalidInput(format!(
            "Navidrome database file not found at '{}'.",
            path.display()
        )));
    }
    const MAX_SQLITE_COPY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
    let meta = std::fs::metadata(path)
        .map_err(|e| MigrationError::OpenFailed(format!("Could not stat '{}': {e}", path.display())))?;
    if meta.len() > MAX_SQLITE_COPY_BYTES {
        return Err(MigrationError::InvalidInput(format!(
            "Database '{}' exceeds the 2 GiB safety limit.",
            path.display()
        )));
    }
    let mut magic = [0u8; 16];
    {
        use std::io::Read as _;
        let mut f = std::fs::File::open(path)
            .map_err(|e| MigrationError::OpenFailed(format!("Could not open '{}': {e}", path.display())))?;
        if f.read_exact(&mut magic).is_err() || &magic != b"SQLite format 3\0" {
            return Err(MigrationError::InvalidInput(format!(
                "'{}' is not a valid SQLite 3 database file.",
                path.display()
            )));
        }
    }
    let wal_src = sibling_with_suffix(path, "-wal");
    let shm_src = sibling_with_suffix(path, "-shm");
    let journal_src = sibling_with_suffix(path, "-journal");
    let had_uncommitted_wal = std::fs::metadata(&wal_src).is_ok_and(|m| m.len() > 0);

    if let Ok(tmp_dir) = tempfile::Builder::new().prefix("octo-nd-mig-").tempdir() {
        let tmp_db = tmp_dir.path().join("navidrome.db");
        if std::fs::copy(path, &tmp_db).is_ok() {
            if wal_src.is_file() {
                let _ = std::fs::copy(&wal_src, tmp_dir.path().join("navidrome.db-wal"));
            }
            if shm_src.is_file() {
                let _ = std::fs::copy(&shm_src, tmp_dir.path().join("navidrome.db-shm"));
            }
            if journal_src.is_file() {
                let _ = std::fs::copy(&journal_src, tmp_dir.path().join("navidrome.db-journal"));
            }
            let flags = if had_uncommitted_wal || journal_src.is_file() {
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
            };
            if let Ok(conn) = Connection::open_with_flags(&tmp_db, flags) {
                return Ok(SnapshotHandle {
                    conn,
                    _temp_dir: Some(tmp_dir),
                    had_uncommitted_wal,
                });
            }
        }
    }

    let uri = encode_sqlite_uri(path);
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn =
        Connection::open_with_flags(&uri, flags).map_err(|e| MigrationError::OpenFailed(e.to_string()))?;
    Ok(SnapshotHandle {
        conn,
        _temp_dir: None,
        had_uncommitted_wal,
    })
}

/// Opens `navidrome.db` read-only with proper UTF-8 URI percent-encoding (no `immutable=1`).
pub fn open_readonly(path: &Path) -> Result<Connection, MigrationError> {
    if !path.is_file() {
        return Err(MigrationError::InvalidInput(format!(
            "Navidrome database file not found at '{}'.",
            path.display()
        )));
    }
    let uri = encode_sqlite_uri(path);
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(&uri, flags).map_err(|e| MigrationError::OpenFailed(e.to_string()))
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

fn column_or_null(cols: &HashSet<String>, name: &'static str) -> &'static str {
    if cols.contains(name) { name } else { "NULL" }
}

/// A Navidrome time as Unix milliseconds: text with or without an offset, or a Unix number of
/// seconds, milliseconds, microseconds or nanoseconds. Empty, zero and unreadable times, and any
/// before 1970 (Go's zero time is year 1), answer None.
pub(super) fn navidrome_ms(value: ValueRef<'_>) -> Option<i64> {
    let ms = match value {
        ValueRef::Integer(n) => match n.unsigned_abs() {
            ..100_000_000_000 => n.saturating_mul(1_000),
            ..100_000_000_000_000 => n,
            ..100_000_000_000_000_000 => n / 1_000,
            _ => n / 1_000_000,
        },
        ValueRef::Text(raw) => {
            let text = std::str::from_utf8(raw).ok()?.trim();
            DateTime::parse_from_rfc3339(text)
                .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f%:z"))
                .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z"))
                .or_else(|_| DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f %z %Z"))
                .map(|at| at.timestamp_millis())
                .or_else(|_| {
                    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
                        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f"))
                        .map(|at| at.and_utc().timestamp_millis())
                })
                .ok()?
        }
        ValueRef::Null | ValueRef::Real(_) | ValueRef::Blob(_) => return None,
    };
    (ms > 0).then_some(ms)
}

fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let sql = format!("PRAGMA table_info({table})");
    if let Ok(mut stmt) = conn.prepare(&sql)
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1))
    {
        for col in rows.flatten() {
            cols.insert(col.to_ascii_lowercase());
        }
    }
    cols
}

fn read_schema_version(conn: &Connection) -> Result<i64, MigrationError> {
    if !table_exists(conn, "goose_db_version") {
        return Err(MigrationError::InvalidInput(
            "This file does not look like a Navidrome database (missing goose_db_version table).".to_string(),
        ));
    }
    let ver: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version_id), 0) FROM goose_db_version WHERE is_applied = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MigrationError::Failed(format!("Could not read schema version: {e}")))?;
    Ok(ver)
}

fn read_password_key_sum(conn: &Connection) -> Option<String> {
    if !table_exists(conn, "property") {
        return None;
    }
    conn.query_row(
        "SELECT value FROM property WHERE id = ?1",
        [NAVIDROME_KEY_SUM_PROPERTY],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .map(|sum| sum.trim().to_string())
    .filter(|sum| !sum.is_empty())
}

/// Reads the full Navidrome database read-only into memory.
pub fn read_navidrome_snapshot(
    path: &Path,
    password_key: Option<&str>,
) -> Result<NavidromeSnapshot, MigrationError> {
    let handle = open_snapshot(path)?;
    let conn = &handle.conn;
    let had_uncommitted_wal = handle.had_uncommitted_wal;
    let schema_version = read_schema_version(conn)?;
    if schema_version < MIN_NAVIDROME_MIGRATION {
        return Err(MigrationError::UnsupportedVersion(format!(
            "Navidrome database schema ({schema_version}) is older than Octo's supported migration floor ({MIN_NAVIDROME_MIGRATION}): update Navidrome, let it finish a scan, then move."
        )));
    }

    let entered_key = password_key.map(str::trim).filter(|s| !s.is_empty());
    let password_key_sum = read_password_key_sum(conn);

    // 1. Libraries
    let mut libraries = Vec::new();
    if table_exists(conn, "library") {
        let cols = table_columns(conn, "library");
        let pid_album_col = if cols.contains("pid_album") {
            "COALESCE(pid_album, '')"
        } else {
            "''"
        };
        let pid_track_col = if cols.contains("pid_track") {
            "COALESCE(pid_track, '')"
        } else {
            "''"
        };
        let sql = format!(
            "SELECT id, COALESCE(name, 'Music Library'), COALESCE(path, ''), {pid_album_col}, {pid_track_col}
             FROM library ORDER BY id ASC"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| MigrationError::Failed(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(NdMigLibrary {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    path: r.get(2)?,
                    pid_album: r.get(3)?,
                    pid_track: r.get(4)?,
                })
            })
            .map_err(|e| MigrationError::Failed(e.to_string()))?;
        for row in rows.flatten() {
            libraries.push(row);
        }
    }

    // 2. Users
    let mut users = Vec::new();
    let mut user_id_to_name: HashMap<String, String> = HashMap::new();
    if table_exists(conn, "user") {
        let mut stmt = conn
            .prepare(
                "SELECT id, user_name, COALESCE(name, ''), COALESCE(email, ''),
                        COALESCE(is_admin, 0), COALESCE(password, '')
                 FROM user ORDER BY user_name ASC",
            )
            .map_err(|e| MigrationError::Failed(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                let id: String = r.get(0)?;
                let username: String = r.get(1)?;
                let display_name: String = r.get(2)?;
                let email: String = r.get(3)?;
                let is_admin: i64 = r.get(4)?;
                let raw_password: String = r.get(5)?;
                Ok((id, username, display_name, email, is_admin != 0, raw_password))
            })
            .map_err(|e| MigrationError::Failed(e.to_string()))?;
        for (id, username, display_name, email, is_admin, raw_password) in rows.flatten() {
            if username.trim().is_empty() {
                continue;
            }
            let decrypted_password = entered_key
                .and_then(|key| decrypt_navidrome_password(&raw_password, key))
                .or_else(|| decrypt_navidrome_password(&raw_password, DEFAULT_NAVIDROME_KEY));
            user_id_to_name.insert(id.clone(), username.clone());
            users.push(NdMigUser {
                id,
                username,
                display_name,
                email,
                is_admin,
                raw_password,
                decrypted_password,
            });
        }
    }

    // 3. User-library grants
    let mut user_libraries = Vec::new();
    let grants_table = ["user_library", "library_user"]
        .into_iter()
        .find(|name| table_exists(conn, name));
    if let Some(grants_table) = grants_table
        && let Ok(mut stmt) = conn.prepare(&format!("SELECT user_id, library_id FROM {grants_table}"))
        && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
    {
        for row in rows.flatten() {
            user_libraries.push(row);
        }
    }

    // 4. Media files, albums, artists (for alias mapping)
    let mut songs = Vec::new();
    if table_exists(conn, "media_file") {
        let cols = table_columns(conn, "media_file");
        let lib_col = if cols.contains("library_id") {
            "COALESCE(library_id, 1)"
        } else {
            "1"
        };
        let title_col = if cols.contains("title") {
            "COALESCE(title, '')"
        } else {
            "''"
        };
        let artist_col = if cols.contains("artist") {
            "COALESCE(artist, '')"
        } else {
            "''"
        };
        let album_col = if cols.contains("album") {
            "COALESCE(album, '')"
        } else {
            "''"
        };
        let duration_col = if cols.contains("duration") {
            "CAST(ROUND(duration) AS INTEGER)"
        } else {
            "NULL"
        };
        let missing_col = if cols.contains("missing") {
            "COALESCE(missing, 0)"
        } else {
            "0"
        };
        let added_col = column_or_null(&cols, "created_at");
        let birth_col = column_or_null(&cols, "birth_time");
        let sql = format!(
            "SELECT id, {lib_col}, COALESCE(path, ''), COALESCE(album_id, ''), COALESCE(artist_id, ''),
                    {title_col}, {artist_col}, {album_col}, {duration_col}, {missing_col},
                    {added_col}, {birth_col}
             FROM media_file"
        );
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok(NdMigSong {
                    id: r.get(0)?,
                    library_id: r.get(1)?,
                    path: r.get(2)?,
                    album_id: r.get(3)?,
                    artist_id: r.get(4)?,
                    title: r.get(5)?,
                    artist: r.get(6)?,
                    album: r.get(7)?,
                    duration_secs: r.get::<_, Option<i32>>(8)?.filter(|&d| d > 0),
                    missing: r.get::<_, i64>(9)? != 0,
                    added_ms: navidrome_ms(r.get_ref(10)?),
                    birth_ms: navidrome_ms(r.get_ref(11)?),
                })
            })
        {
            for row in rows.flatten() {
                songs.push(row);
            }
        }
    }

    let mut albums = Vec::new();
    if table_exists(conn, "album") {
        let cols = table_columns(conn, "album");
        let missing_col = if cols.contains("missing") {
            "COALESCE(missing, 0)"
        } else {
            "0"
        };
        let added_col = column_or_null(&cols, "created_at");
        let sql = format!(
            "SELECT id, COALESCE(name, ''), COALESCE(album_artist, ''), {missing_col}, {added_col} FROM album"
        );
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok(NdMigAlbum {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    album_artist: r.get(2)?,
                    missing: r.get::<_, i64>(3)? != 0,
                    added_ms: navidrome_ms(r.get_ref(4)?),
                })
            })
        {
            for row in rows.flatten() {
                albums.push(row);
            }
        }
    }

    let mut artists = Vec::new();
    if table_exists(conn, "artist")
        && let Ok(mut stmt) = conn.prepare("SELECT id, COALESCE(name, '') FROM artist")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok(NdMigArtist {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })
    {
        for row in rows.flatten() {
            artists.push(row);
        }
    }

    // 5. Annotations (stars, ratings, play counts)
    let mut annotations = Vec::new();
    if table_exists(conn, "annotation")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT user_id, item_type, item_id, COALESCE(starred, 0), starred_at,
                    COALESCE(rating, 0), COALESCE(play_count, 0), play_date
             FROM annotation",
        )
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i32>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })
    {
        for (user_id, item_type, item_id, starred, starred_at, rating, play_count, play_date) in
            rows.flatten()
        {
            let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                continue;
            };
            let normalized_type = match item_type.trim().to_ascii_lowercase().as_str() {
                "media_file" | "song" => "song",
                "album" => "album",
                "artist" => "artist",
                _ => continue,
            };
            annotations.push(NdMigAnnotation {
                user_id,
                username,
                item_type: normalized_type.to_string(),
                item_id,
                starred,
                starred_at: starred_at.filter(|s| !s.trim().is_empty()),
                rating: rating.clamp(0, 5),
                play_count: play_count.max(0),
                play_date: play_date.filter(|s| !s.trim().is_empty()),
            });
        }
    }

    // 6. Playlists (manual + smart)
    let mut playlists = Vec::new();
    if table_exists(conn, "playlist") {
        let cols = table_columns(conn, "playlist");
        let rules_col = if cols.contains("rules") { "rules" } else { "NULL" };
        let sql = format!(
            "SELECT id, COALESCE(owner_id, ''), COALESCE(name, ''), COALESCE(comment, ''),
                    COALESCE(public, 0), {rules_col}
             FROM playlist ORDER BY id ASC"
        );
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
        {
            for (id, owner_id, name, comment, public, rules_raw) in rows.flatten() {
                let owner_username = user_id_to_name
                    .get(&owner_id)
                    .cloned()
                    .or_else(|| {
                        users
                            .iter()
                            .find(|u| u.is_admin)
                            .or_else(|| users.first())
                            .map(|u| u.username.clone())
                    })
                    .unwrap_or_else(|| "admin".to_string());
                let mut song_ids = Vec::new();
                if table_exists(conn, "playlist_tracks")
                    && let Ok(mut tstmt) = conn.prepare(
                        "SELECT media_file_id FROM playlist_tracks WHERE playlist_id = ?1 ORDER BY id ASC",
                    )
                    && let Ok(trows) = tstmt.query_map([&id], |r| r.get::<_, String>(0))
                {
                    for sid in trows.flatten() {
                        song_ids.push(sid);
                    }
                }
                let rules_json = rules_raw
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "null" && s != "{}");
                playlists.push(NdMigPlaylist {
                    id,
                    owner_username,
                    name,
                    comment,
                    public,
                    rules_json,
                    song_ids,
                });
            }
        }
    }

    // 7. Play queues
    let mut play_queues = Vec::new();
    if table_exists(conn, "playqueue")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT user_id, COALESCE(current, ''), COALESCE(position, 0),
                    COALESCE(changed_by, ''), COALESCE(items, '')
             FROM playqueue",
        )
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
    {
        for (user_id, current, pos, changed_by, items_raw) in rows.flatten() {
            let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                continue;
            };
            let song_ids: Vec<String> = items_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if song_ids.is_empty() {
                continue;
            }
            play_queues.push(NdMigPlayQueue {
                username,
                current_id: (!current.trim().is_empty()).then_some(current),
                position_ms: pos.max(0),
                changed_by,
                song_ids,
            });
        }
    }

    // 8. Bookmarks
    let mut bookmarks = Vec::new();
    if table_exists(conn, "bookmark")
        && let Ok(mut stmt) = conn
            .prepare("SELECT user_id, item_id, COALESCE(position, 0), COALESCE(comment, '') FROM bookmark")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
    {
        for (user_id, song_id, pos, comment) in rows.flatten() {
            let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                continue;
            };
            bookmarks.push(NdMigBookmark {
                username,
                song_id,
                position_ms: pos.max(0),
                comment,
            });
        }
    }

    // 9. Shares (select resource_type when present and expand album/artist/playlist shares to song IDs)
    let mut shares = Vec::new();
    if table_exists(conn, "share") {
        let cols = table_columns(conn, "share");
        let type_col = if cols.contains("resource_type") {
            "COALESCE(resource_type, 'song')"
        } else {
            "'song'"
        };
        let sql = format!(
            "SELECT id, COALESCE(user_id, ''), COALESCE(description, ''), COALESCE(resource_ids, ''),
                    expires_at, COALESCE(visit_count, 0), COALESCE(downloadable, 1), {type_col}
             FROM share"
        );
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)? != 0,
                    r.get::<_, String>(7)?,
                ))
            })
        {
            for (id, user_id, description, ids_raw, expires_at, visit_count, downloadable, res_type) in
                rows.flatten()
            {
                let username = user_id_to_name
                    .get(&user_id)
                    .cloned()
                    .or_else(|| {
                        users
                            .iter()
                            .find(|u| u.is_admin)
                            .or_else(|| users.first())
                            .map(|u| u.username.clone())
                    })
                    .unwrap_or_else(|| "admin".to_string());
                let raw_ids: Vec<String> = ids_raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let resource_ids = match res_type.trim().to_ascii_lowercase().as_str() {
                    "album" => songs
                        .iter()
                        .filter(|s| !s.missing && raw_ids.iter().any(|aid| aid == &s.album_id))
                        .map(|s| s.id.clone())
                        .collect(),
                    "artist" => songs
                        .iter()
                        .filter(|s| !s.missing && raw_ids.iter().any(|aid| aid == &s.artist_id))
                        .map(|s| s.id.clone())
                        .collect(),
                    "playlist" => {
                        let mut expanded = Vec::new();
                        for pid in &raw_ids {
                            if let Some(pl) = playlists.iter().find(|p| &p.id == pid) {
                                expanded.extend(pl.song_ids.iter().cloned());
                            }
                        }
                        expanded
                    }
                    _ => raw_ids,
                };
                shares.push(NdMigShare {
                    id,
                    username,
                    description,
                    resource_ids,
                    expires_at: expires_at.filter(|s| !s.trim().is_empty()),
                    visit_count: visit_count.max(0),
                    downloadable,
                });
            }
        }
    }

    // 10. Internet Radio
    let mut radios = Vec::new();
    if table_exists(conn, "radio")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT id, COALESCE(name, ''), COALESCE(stream_url, ''), COALESCE(home_page_url, '') FROM radio",
        )
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok(NdMigRadio {
                id: r.get(0)?,
                name: r.get(1)?,
                stream_url: r.get(2)?,
                home_page_url: r.get(3)?,
            })
        })
    {
        for row in rows.flatten() {
            if !row.name.trim().is_empty() && !row.stream_url.trim().is_empty() {
                radios.push(row);
            }
        }
    }

    // 11. Per-player bitrate caps & transcoding target formats
    let mut player_caps = Vec::new();
    if table_exists(conn, "player") {
        let pcols = table_columns(conn, "player");
        let has_transcoding = pcols.contains("transcoding_id") && table_exists(conn, "transcoding");
        let sql = if has_transcoding {
            "SELECT COALESCE(p.user_id, ''), COALESCE(p.client, ''), COALESCE(p.max_bit_rate, 0),
                    COALESCE(t.target_format, '')
             FROM player p
             LEFT JOIN transcoding t ON t.id = p.transcoding_id
             WHERE p.max_bit_rate > 0 OR COALESCE(t.target_format, '') != ''"
        } else {
            "SELECT COALESCE(user_id, ''), COALESCE(client, ''), COALESCE(max_bit_rate, 0), ''
             FROM player WHERE max_bit_rate > 0"
        };
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i32>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
        {
            for (user_id, client, max_bit_rate, transcoding_format) in rows.flatten() {
                let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                    continue;
                };
                if !client.trim().is_empty() && (max_bit_rate > 0 || !transcoding_format.trim().is_empty()) {
                    player_caps.push(NdMigPlayerCap {
                        username,
                        client,
                        max_bit_rate: max_bit_rate.max(0),
                        transcoding_format: transcoding_format.trim().to_string(),
                    });
                }
            }
        }
    }

    // 12. Scrobbler links from user_props
    let mut last_fm_sessions = Vec::new();
    let mut listen_brainz_tokens = Vec::new();
    if table_exists(conn, "user_props")
        && let Ok(mut stmt) = conn.prepare("SELECT user_id, key, COALESCE(value, '') FROM user_props")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
    {
        for (user_id, key, val) in rows.flatten() {
            let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                continue;
            };
            let cleaned = val.trim().trim_matches('"').to_string();
            if cleaned.is_empty() {
                continue;
            }
            match key.trim().to_ascii_lowercase().as_str() {
                "lastfm_session_key" | "lastfm.session_key" => last_fm_sessions.push((username, cleaned)),
                "listenbrainz_token" | "listenbrainz.token" => listen_brainz_tokens.push((username, cleaned)),
                _ => {}
            }
        }
    }

    Ok(NavidromeSnapshot {
        schema_version,
        libraries,
        users,
        user_libraries,
        songs,
        albums,
        artists,
        annotations,
        playlists,
        play_queues,
        bookmarks,
        shares,
        radios,
        player_caps,
        last_fm_sessions,
        listen_brainz_tokens,
        had_uncommitted_wal,
        password_key_sum,
    })
}

/// What a smart playlist's playlist rules are checked against: one entry per Navidrome playlist.
#[derive(Debug, Clone)]
pub struct NdPlaylistRef {
    pub owner_username: String,
    pub public: bool,
    /// The playlist has rules of its own.
    pub smart: bool,
    /// Its rules name another smart playlist.
    pub uses_smart: bool,
}

/// One playlist's place among the others, for [`convert_navidrome_smart_rules`].
pub struct NdRulesContext<'a> {
    pub playlist_id: &'a str,
    pub owner_username: &'a str,
    pub playlists: &'a HashMap<String, NdPlaylistRef>,
}

/// Navidrome fields with no Octo column: a rule naming one would match other songs, so the
/// playlist comes in as a regular one instead.
const ND_FIELDS_WITHOUT_OCTO: &[&str] = &[
    "filepath",
    "path",
    "size",
    "datemodified",
    "dateloved",
    "originalyear",
    "originaldate",
    "releaseyear",
    "releasedate",
    "sorttitle",
    "sortalbum",
    "sortartist",
    "sortalbumartist",
    "library_id",
    "albumplaycount",
    "albumlastplayed",
    "albumdateloved",
    "artistplaycount",
    "artistlastplayed",
    "artistdateloved",
    "mbz_album_id",
    "mbz_album_artist_id",
    "mbz_artist_id",
    "mbz_release_track_id",
    "mbz_release_group_id",
    "lyrics",
];

/// Fields Navidrome and Octo name alike.
const ND_SAME_FIELDS: &[&str] = &[
    "title",
    "artist",
    "albumartist",
    "album",
    "genre",
    "year",
    "date",
    "loved",
    "rating",
    "playcount",
    "lastplayed",
    "duration",
    "bitrate",
    "samplerate",
    "bitdepth",
    "channels",
    "compilation",
    "haslyrics",
    "bpm",
    "comment",
    "explicitstatus",
    "albumloved",
    "albumrating",
    "artistloved",
    "artistrating",
];

/// Navidrome field, Octo field.
const ND_RENAMED_FIELDS: &[(&str, &str)] = &[
    ("dateadded", "added"),
    ("albumdateadded", "albumadded"),
    ("filetype", "suffix"),
    ("hascoverart", "hascover"),
    ("tracknumber", "track"),
    ("discnumber", "disc"),
    ("mbz_recording_id", "mbid"),
];

/// Each playlist's owner, sharing and whether its rules lean on another smart playlist.
pub fn nd_playlist_refs(playlists: &[NdMigPlaylist]) -> HashMap<String, NdPlaylistRef> {
    let smart: HashSet<&str> = playlists
        .iter()
        .filter(|playlist| playlist.rules_json.is_some())
        .map(|playlist| playlist.id.as_str())
        .collect();
    playlists
        .iter()
        .map(|playlist| {
            let uses_smart = playlist.rules_json.as_deref().is_some_and(|raw| {
                nd_playlist_targets(raw)
                    .iter()
                    .any(|target| smart.contains(target.as_str()))
            });
            (
                playlist.id.clone(),
                NdPlaylistRef {
                    owner_username: playlist.owner_username.clone(),
                    public: playlist.public,
                    smart: playlist.rules_json.is_some(),
                    uses_smart,
                },
            )
        })
        .collect()
}

/// The playlist ids a Navidrome rule set names in `inPlaylist` or `notInPlaylist`, at any depth.
fn nd_playlist_targets(raw: &str) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            Value::Object(object) => {
                for (key, inner) in object {
                    let names_playlist =
                        key.eq_ignore_ascii_case("inPlaylist") || key.eq_ignore_ascii_case("notInPlaylist");
                    if names_playlist && let Some(id) = inner.get("id").and_then(Value::as_str) {
                        out.push(id.to_string());
                    } else {
                        walk(inner, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        walk(&value, &mut out);
    }
    out
}

/// Converts a Navidrome smart playlist's rules into Octo's rule language, or `None` when any part
/// would match differently in Octo (the playlist then comes in as a regular playlist of the songs
/// Navidrome had in it). Lowercase field and operator names; groups become `{matchMode, rules}`;
/// `inTheRange` becomes `between`; `sort` becomes a list of `{field, order}` with `order: desc`
/// flipping every key; `limit` is held to the most a smart playlist plays, and `limitPercent` is
/// kept only without a `limit` over 0, the one Navidrome uses.
pub fn convert_navidrome_smart_rules(raw: &str, ctx: &NdRulesContext<'_>) -> Option<Value> {
    if raw.len() > RULES_MAX_BYTES {
        return None;
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let top = parsed.as_object()?;
    if nd_number(top, "offset").is_some_and(|offset| offset > 0) {
        return None;
    }
    let mut items = 0usize;
    let (mode, rules) = nd_group(top, ctx, 0, &mut items)?;
    let mut out = Map::new();
    out.insert("matchMode".to_string(), json!(mode));
    out.insert("rules".to_string(), Value::Array(rules));
    let sort = nd_sort(top)?;
    if !sort.is_empty() {
        out.insert("sort".to_string(), Value::Array(sort));
    }
    if let Some(limit) = nd_number(top, "limit").filter(|limit| *limit > 0) {
        let most = crate::services::user_data::MAX_SMART_LIMIT as u64;
        out.insert("limit".to_string(), json!(limit.min(most)));
    } else if let Some(percent) = nd_number(top, "limitPercent").filter(|percent| (1..=100).contains(percent))
    {
        out.insert("limitPercent".to_string(), json!(percent));
    }
    let out = Value::Object(out);
    let rules = Rules::from_value(&out).ok()?;
    crate::services::user_data::store::saved_rules_json(&rules).ok()?;
    Some(out)
}

/// The words for a playlist that stays smart but held more songs in Navidrome than a smart
/// playlist plays: it plays the first 2,000 of them. `None` when it held 2,000 or fewer.
pub fn nd_capped_line(playlist: &NdMigPlaylist) -> Option<String> {
    let most = crate::services::user_data::MAX_SMART_LIMIT;
    (playlist.song_ids.len() > most).then(|| {
        format!(
            "{} holds the first {} of {} songs.",
            playlist.name,
            grouped(most as u64),
            grouped(playlist.song_ids.len() as u64)
        )
    })
}

/// One `all` or `any` group: its mode and its converted rules. The top group is depth 0.
fn nd_group(
    group: &Map<String, Value>,
    ctx: &NdRulesContext<'_>,
    depth: usize,
    items: &mut usize,
) -> Option<(&'static str, Vec<Value>)> {
    if depth > RULES_MAX_DEPTH {
        return None;
    }
    let (mode, entries) = nd_group_parts(group)?;
    let mut rules = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry = entry.as_object()?;
        if nd_group_parts(entry).is_some() {
            if entry.len() != 1 {
                return None;
            }
            let (inner_mode, inner_rules) = nd_group(entry, ctx, depth + 1, items)?;
            rules.push(json!({ "matchMode": inner_mode, "rules": inner_rules }));
        } else {
            rules.push(nd_rule(entry, ctx, items)?);
        }
        if *items > RULES_MAX_ITEMS {
            return None;
        }
    }
    Some((mode, rules))
}

fn nd_group_parts(group: &Map<String, Value>) -> Option<(&'static str, &Vec<Value>)> {
    group.iter().find_map(|(key, value)| {
        let list = value.as_array()?;
        if key.eq_ignore_ascii_case("all") {
            Some(("all", list))
        } else if key.eq_ignore_ascii_case("any") {
            Some(("any", list))
        } else {
            None
        }
    })
}

/// One Navidrome condition, `{"<operator>": {"<field>": <value>}}`. Each rule and each value
/// counts toward the rules limit.
fn nd_rule(entry: &Map<String, Value>, ctx: &NdRulesContext<'_>, items: &mut usize) -> Option<Value> {
    let mut parts = entry.iter();
    let (op_name, body) = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let body = body.as_object()?;
    let op_lower = op_name.to_ascii_lowercase();
    *items += 2;
    if op_lower == "inplaylist" || op_lower == "notinplaylist" {
        let target = body.get("id").and_then(Value::as_str)?;
        if !nd_playlist_allowed(target, ctx) {
            return None;
        }
        return Some(json!({ "field": "playlist", "op": op_lower, "value": target }));
    }
    let mut fields = body.iter();
    let (field_name, value) = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    let field = nd_field(field_name)?;
    let op = nd_op(&op_lower)?;
    let value = match op {
        "between" => {
            let pair = value
                .as_array()
                .filter(|pair| pair.len() == 2 && pair.iter().all(nd_scalar))?;
            *items += 1;
            Value::Array(pair.clone())
        }
        "inthelast" | "notinthelast" => {
            let days = value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse::<u64>().ok()))
                .filter(|days| *days > 0)?;
            json!(days)
        }
        _ if nd_scalar(value) => value.clone(),
        _ => return None,
    };
    Some(json!({ "field": field, "op": op, "value": value }))
}

fn nd_op(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "is" => "is",
        "isnot" => "isnot",
        "contains" => "contains",
        "notcontains" => "notcontains",
        "startswith" => "startswith",
        "endswith" => "endswith",
        "gt" => "gt",
        "gte" => "gte",
        "lt" => "lt",
        "lte" => "lte",
        "before" => "before",
        "after" => "after",
        "intherange" => "between",
        "inthelast" => "inthelast",
        "notinthelast" => "notinthelast",
        _ => return None,
    })
}

/// Octo's name for a Navidrome field; any other plain name reads that tag.
fn nd_field(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || ND_FIELDS_WITHOUT_OCTO.contains(&lower.as_str()) {
        return None;
    }
    if ND_SAME_FIELDS.contains(&lower.as_str()) {
        return Some(lower);
    }
    if let Some((_, octo)) = ND_RENAMED_FIELDS
        .iter()
        .find(|(navidrome, _)| *navidrome == lower)
    {
        return Some((*octo).to_string());
    }
    lower
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        .then(|| format!("tag:{lower}"))
}

fn nd_scalar(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// A playlist rule may name another playlist of the same owner or a public one, never itself, and a
/// smart playlist only when that one names no smart playlist in turn.
fn nd_playlist_allowed(target: &str, ctx: &NdRulesContext<'_>) -> bool {
    if target == ctx.playlist_id {
        return false;
    }
    let Some(found) = ctx.playlists.get(target) else {
        return false;
    };
    (found.owner_username == ctx.owner_username || found.public) && !(found.smart && found.uses_smart)
}

/// Navidrome's `sort` ("-year,title", `-` and `+` prefixes) and `order` as Octo sort keys.
fn nd_sort(top: &Map<String, Value>) -> Option<Vec<Value>> {
    let text = match nd_key(top, "sort") {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text.as_str(),
        Some(_) => return None,
    };
    let flip = nd_key(top, "order")
        .and_then(Value::as_str)
        .is_some_and(|order| order.trim().eq_ignore_ascii_case("desc"));
    let mut keys = Vec::new();
    for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        let (descending, name) = match part.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, part.strip_prefix('+').unwrap_or(part)),
        };
        let field = nd_sort_field(name.trim())?;
        let order = if descending != flip { "desc" } else { "asc" };
        keys.push(json!({ "field": field, "order": order }));
    }
    if keys.is_empty() && flip {
        keys.push(json!({ "field": "title", "order": "desc" }));
    }
    Some(keys)
}

fn nd_sort_field(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "title" => "title",
        "album" => "album",
        "artist" => "artist",
        "albumartist" => "albumartist",
        "year" => "year",
        "duration" => "duration",
        "rating" => "rating",
        "playcount" | "play_count" => "playcount",
        "lastplayed" | "last_played" | "playdate" => "lastplayed",
        "random" => "random",
        "dateadded" | "createdat" | "created" | "recently_added" | "date_added" => "added",
        "loved" | "starred" => "loved",
        _ => return None,
    })
}

fn nd_key<'v>(object: &'v Map<String, Value>, key: &str) -> Option<&'v Value> {
    object
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

fn nd_number(object: &Map<String, Value>, key: &str) -> Option<u64> {
    nd_key(object, key).and_then(Value::as_u64)
}

/// Runs a read-only precheck over `navidrome.db` and returns an honest summary for the UI.
pub fn inspect_navidrome_db(opts: &MigrationOptions) -> Result<MigrationPreview, MigrationError> {
    inspect_navidrome_db_inner(opts, None, false)
}

pub fn inspect_navidrome_db_with_music_folder(
    opts: &MigrationOptions,
    octo_music_folder: Option<&Path>,
) -> Result<MigrationPreview, MigrationError> {
    inspect_navidrome_db_inner(opts, octo_music_folder, true)
}

fn inspect_navidrome_db_inner(
    opts: &MigrationOptions,
    octo_music_folder: Option<&Path>,
    run_preflight: bool,
) -> Result<MigrationPreview, MigrationError> {
    inspect_navidrome_snapshot(opts, octo_music_folder, run_preflight).map(|(preview, _)| preview)
}

/// The precheck together with the snapshot it read, so password outcomes can be refined
/// against Octo's accounts (see [`super::passwords::inspect_navidrome_move`]).
pub(crate) fn inspect_navidrome_snapshot(
    opts: &MigrationOptions,
    octo_music_folder: Option<&Path>,
    run_preflight: bool,
) -> Result<(MigrationPreview, NavidromeSnapshot), MigrationError> {
    let db_path = opts.db_path.trim();
    if db_path.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter the path to your navidrome.db file.".to_string(),
        ));
    }
    let snap = read_navidrome_snapshot(Path::new(db_path), opts.password_key.as_deref())?;

    let planned = plan_passwords_without_accounts(&snap, opts.password_key.as_deref());
    let users_needing_password_reset = not_carried(&planned);
    let password_outcomes = planned.into_iter().map(|p| p.outcome).collect();
    let locked_passwords = snap
        .users
        .iter()
        .filter(|u| u.decrypted_password.is_none() && !u.raw_password.trim().is_empty())
        .count();
    let custom_password_key_required = locked_passwords > 0;

    let mut password_key_verified = !custom_password_key_required
        && snap
            .entered_key_matches(opts.password_key.as_deref())
            .unwrap_or(true);
    let mut warnings = Vec::new();
    if snap.had_uncommitted_wal {
        warnings.push(
            "Navidrome has an active WAL journal (-wal) beside navidrome.db. Octo copied and replayed it safely, but stopping Navidrome before migrating is recommended so no late writes are missed."
                .to_string(),
        );
    }
    if let (Some(admin_user), Some(admin_pass)) = (
        opts.admin_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        opts.admin_password.as_deref().filter(|s| !s.is_empty()),
    ) {
        if let Some(found) = snap
            .users
            .iter()
            .find(|u| u.username.eq_ignore_ascii_case(admin_user))
        {
            if found.decrypted_password.as_deref() == Some(admin_pass) {
                password_key_verified = true;
            } else {
                password_key_verified = false;
                warnings.push(format!(
                    "The password for '{admin_user}' did not match the decrypted value in navidrome.db. Check your PasswordEncryptionKey."
                ));
            }
        } else {
            warnings.push(format!(
                "Admin username '{admin_user}' was not found in navidrome.db."
            ));
        }
    }

    if custom_password_key_required {
        warnings.push(format!(
            "{locked_passwords} Navidrome password(s) don't unlock with the key Octo has. Enter Navidrome's PasswordEncryptionKey (ND_PASSWORDENCRYPTIONKEY), or set a password for each of those people before switching to Octo."
        ));
    }
    let unusable_usernames = unusable_usernames(&snap);
    for unusable in &unusable_usernames {
        warnings.push(format!(
            "Octo can't make an account named \"{}\": {} Rename them on Navidrome's Users page and check again; the move won't run until then.",
            unusable.username, unusable.reason
        ));
    }

    let last_fm_users: Vec<String> = snap.last_fm_sessions.iter().map(|(u, _)| u.clone()).collect();
    let listen_brainz_users: Vec<String> = snap.listen_brainz_tokens.iter().map(|(u, _)| u.clone()).collect();
    let needs_last_fm_keys = !last_fm_users.is_empty()
        && (opts
            .last_fm_api_key
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
            || opts
                .last_fm_secret
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty());
    if needs_last_fm_keys {
        warnings.push(format!(
            "{} user(s) have Last.fm sessions in Navidrome ({}). Enter Navidrome's Last.fm API key & secret or those listeners can relink Last.fm in Octo.",
            last_fm_users.len(),
            last_fm_users.join(", ")
        ));
    }

    let smart_playlists = snap.playlists.iter().filter(|p| p.rules_json.is_some()).count();
    let refs = nd_playlist_refs(&snap.playlists);
    let as_manual: Vec<String> = snap
        .playlists
        .iter()
        .filter(|p| {
            p.rules_json.as_deref().is_some_and(|raw| {
                let ctx = NdRulesContext {
                    playlist_id: &p.id,
                    owner_username: &p.owner_username,
                    playlists: &refs,
                };
                convert_navidrome_smart_rules(raw, &ctx).is_none()
            })
        })
        .map(|p| p.name.clone())
        .collect();
    if as_manual.len() == 1 {
        warnings.push(format!(
            "1 smart playlist uses Navidrome rules Octo can't read. It comes in as a regular playlist of the songs Navidrome had in it: {}.",
            as_manual[0]
        ));
    } else if as_manual.len() > 1 {
        warnings.push(format!(
            "{} smart playlists use Navidrome rules Octo can't read. They come in as regular playlists of the songs Navidrome had in them: {}.",
            as_manual.len(),
            as_manual.join(", ")
        ));
    }

    let capped: Vec<String> = snap
        .playlists
        .iter()
        .filter(|p| {
            p.rules_json.as_deref().is_some_and(|raw| {
                let ctx = NdRulesContext {
                    playlist_id: &p.id,
                    owner_username: &p.owner_username,
                    playlists: &refs,
                };
                convert_navidrome_smart_rules(raw, &ctx).is_some()
            })
        })
        .filter_map(nd_capped_line)
        .collect();
    if !capped.is_empty() {
        warnings.push(format!(
            "A smart playlist plays up to 2,000 songs. {}",
            capped.join(" ")
        ));
    }

    let rollback_notes = vec![
        "Your navidrome.db file is opened strictly read-only and never modified.".to_string(),
        "Octo takes an automatic local SQLite snapshot before writing any migrated records.".to_string(),
        "If you later switch Server:Mode back to Navidrome, any new playlists, stars, ratings, shares, or account changes made inside Octo will not appear in Navidrome.".to_string(),
    ];

    let music_files = if run_preflight {
        let pf_libs: Vec<PreflightLibraryRoot> = snap
            .libraries
            .iter()
            .map(|lib| PreflightLibraryRoot {
                id: lib.id.max(1),
                name: lib.name.clone(),
                source_path: lib.path.clone(),
            })
            .collect();
        let pf_tracks: Vec<PreflightSampleTrack> = snap
            .songs
            .iter()
            .filter(|s| !s.missing && !s.path.trim().is_empty())
            .map(|s| PreflightSampleTrack {
                library_id: s.library_id.max(1),
                path: s.path.clone(),
            })
            .collect();
        Some(probe_music_files_preflight(&PreflightInput {
            source_kind: SourceKind::Navidrome,
            octo_music_folder,
            libraries: &pf_libs,
            sample_tracks: &pf_tracks,
            path_prefix_from: opts.path_prefix_from.as_deref(),
            path_prefix_to: opts.path_prefix_to.as_deref(),
        }))
    } else {
        None
    };

    let preview = MigrationPreview {
        db_path: db_path.to_string(),
        schema_version: snap.schema_version,
        supported: true,
        counts: MigrationCounts {
            users: snap.users.len(),
            libraries: snap.libraries.len(),
            user_library_grants: snap.user_libraries.len(),
            songs: snap.songs.iter().filter(|s| !s.missing).count(),
            albums: snap.albums.len(),
            artists: snap.artists.len(),
            annotations: snap.annotations.len(),
            playlists: snap.playlists.len(),
            smart_playlists,
            play_queues: snap.play_queues.len(),
            bookmarks: snap.bookmarks.len(),
            shares: snap.shares.len(),
            internet_radios: snap.radios.len(),
            player_caps: snap.player_caps.len(),
            last_fm_sessions: snap.last_fm_sessions.len(),
            listen_brainz_tokens: snap.listen_brainz_tokens.len(),
        },
        custom_password_key_required,
        password_key_verified,
        users_needing_password_reset,
        password_outcomes,
        unusable_usernames,
        needs_last_fm_keys,
        last_fm_users,
        listen_brainz_users,
        warnings,
        rollback_notes,
        music_files,
    };
    Ok((preview, snap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_handle_removes_temp_dir_after_closing_connection() {
        let src_dir = tempfile::tempdir().expect("source temp dir");
        let db_path = src_dir.path().join("navidrome.db");
        {
            let conn = Connection::open(&db_path).expect("create db");
            conn.pragma_update(None, "journal_mode", "WAL").expect("wal");
            conn.execute_batch(
                "CREATE TABLE probe (id INTEGER PRIMARY KEY, val TEXT);
                 INSERT INTO probe (val) VALUES ('ok');",
            )
            .expect("seed db");
        }

        let handle = open_snapshot(&db_path).expect("open snapshot");
        let temp_path = handle
            ._temp_dir
            .as_ref()
            .expect("snapshot should copy into a temp dir")
            .path()
            .to_path_buf();
        assert!(temp_path.is_dir());

        let value: String = handle
            .conn
            .query_row("SELECT val FROM probe WHERE id = 1", [], |r| r.get(0))
            .expect("query snapshot");
        assert_eq!(value, "ok");

        drop(handle);
        assert!(
            !temp_path.exists(),
            "temp directory must be deleted after SnapshotHandle drops"
        );
    }
}
