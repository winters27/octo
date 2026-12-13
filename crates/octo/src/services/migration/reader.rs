//! Strictly read-only reader and precheck inspector for Navidrome's `navidrome.db`.
//!
//! Opens `navidrome.db` with `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI` and `?mode=ro&immutable=1`
//! so SQLite never writes WAL/SHM sidecars or mutates mtime in Navidrome's data folder.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::DateTime;
use md5::{Digest as _, Md5};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::aes_gcm::{
    DEFAULT_NAVIDROME_KEY, NAVIDROME_KEY_SUM_PROPERTY, decrypt_navidrome_password, navidrome_key_sum,
};
use super::artist_pictures::artist_picture;
use super::model::SourceKind;
use super::nd_tables::{NdTables, Unreadable, in_their_order};
use super::passwords::{
    UnusableUsername, UserPasswordOutcome, not_carried, plan_passwords_without_accounts, unusable_usernames,
};
use super::preflight::{
    MusicFilesPreflight, PreflightInput, PreflightLibraryRoot, PreflightSampleTrack,
    probe_music_files_preflight,
};
use crate::services::manage::rules::{
    Field, RULES_MAX_BYTES, RULES_MAX_DEPTH, RULES_MAX_ITEMS, Rules, sorts_songs,
};
use crate::services::own_library::card::grouped;
use crate::services::playlist_files::nsp;
use crate::services::user_data::format_utc;

/// Minimum Navidrome goose migration number Octo supports migrating from (Navidrome 0.52+).
/// Older databases are refused with a clear upgrade prompt.
pub const MIN_NAVIDROME_MIGRATION: i64 = 20240101000000;

/// The newest Navidrome goose migration the move is tested against. A newer database still moves,
/// with a warning.
pub const NEWEST_TESTED_NAVIDROME_MIGRATION: i64 = 20261212190240;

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
    /// Every app each person used, the one used last first.
    pub players: Vec<NdMigPlayer>,
    pub last_fm_sessions: Vec<(String, String)>,
    pub listen_brainz_tokens: Vec<(String, String)>,
    /// Each dated play Navidrome kept.
    pub plays: Vec<NdMigPlay>,
    /// Pictures people uploaded for playlists and stations.
    pub pictures: usize,
    /// Each picture uploaded for an artist: their id and the file.
    pub artist_pictures: Vec<(String, PathBuf)>,
    /// Uploaded artist pictures whose file is not beside the database.
    pub pictures_not_there: usize,
    /// Share links to music Navidrome no longer has.
    pub dead_shares: usize,
    /// Whether this Navidrome says who may use which library.
    pub library_access_known: bool,
    /// What could not be read, one sentence each.
    pub unread: Vec<String>,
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

    /// The streaming limits to carry, one per person and app, as Octo keeps them: the limit of the
    /// device that used the app last, and whether that person's other devices had another one.
    pub fn player_caps(&self) -> Vec<(NdMigPlayerCap, bool)> {
        let mut caps: Vec<(NdMigPlayerCap, bool)> = Vec::new();
        for player in &self.players {
            let held = caps.iter_mut().find(|(cap, _)| {
                cap.username == player.username && cap.client.eq_ignore_ascii_case(&player.client)
            });
            match held {
                Some((cap, differs)) => {
                    *differs |= cap.max_bit_rate != player.max_bit_rate
                        || cap.transcoding_format != player.transcoding_format;
                }
                None => caps.push((
                    NdMigPlayerCap {
                        username: player.username.clone(),
                        client: player.client.clone(),
                        max_bit_rate: player.max_bit_rate,
                        transcoding_format: player.transcoding_format.clone(),
                    },
                    false,
                )),
            }
        }
        caps.retain(|(cap, differs)| cap.limits() || *differs);
        caps
    }

    /// What does not come across, or comes across changed, one sentence each.
    pub fn left_behind(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.schema_version > NEWEST_TESTED_NAVIDROME_MIGRATION {
            lines.push(
                "This database comes from a newer Navidrome than any this Octo was tested with. Check these numbers against Navidrome before you switch."
                    .to_string(),
            );
        }
        lines.extend(self.unread.iter().cloned());
        for (cap, differs) in self.player_caps() {
            if differs {
                lines.push(format!(
                    "{} uses {} on devices with different streaming limits. Octo keeps one limit per app, so it takes the one of the device used last.",
                    cap.username, cap.client
                ));
            }
        }
        let mut quiet: Vec<String> = self
            .players
            .iter()
            .filter(|player| !player.scrobbles)
            .map(|player| format!("{} ({})", player.username, player.client))
            .collect();
        quiet.sort();
        quiet.dedup();
        if !quiet.is_empty() {
            lines.push(format!(
                "Navidrome keeps the plays of these apps from Last.fm and ListenBrainz: {}. Octo can't turn that off for one app, so their plays will be sent.",
                quiet.join(", ")
            ));
        }
        let filtered: Vec<&str> = self
            .users
            .iter()
            .filter(|user| user.filters_scrobbles)
            .map(|user| user.username.as_str())
            .collect();
        if !filtered.is_empty() {
            lines.push(format!(
                "Navidrome keeps some songs from Last.fm and ListenBrainz for: {}. Octo has no such filter, so all their plays will be sent.",
                filtered.join(", ")
            ));
        }
        if self.dead_shares > 0 {
            lines.push(if self.dead_shares == 1 {
                "1 share link leads to nothing in Navidrome anymore, so it doesn't come across.".to_string()
            } else {
                format!(
                    "{} share links lead to nothing in Navidrome anymore, so they don't come across.",
                    grouped(self.dead_shares as u64)
                )
            });
        }
        if self.pictures_not_there > 0 {
            lines.push(if self.pictures_not_there == 1 {
                "1 artist picture you uploaded isn't beside navidrome.db, so it stays in Navidrome. Give Octo Navidrome's whole data folder and run the move again to bring it.".to_string()
            } else {
                format!(
                    "{} artist pictures you uploaded aren't beside navidrome.db, so they stay in Navidrome. Give Octo Navidrome's whole data folder and run the move again to bring them.",
                    grouped(self.pictures_not_there as u64)
                )
            });
        }
        if self.pictures > 0 {
            lines.push(format!(
                "{} uploaded for playlists or stations {} in Navidrome. Octo has no place for {} yet.",
                if self.pictures == 1 {
                    "1 picture".to_string()
                } else {
                    format!("{} pictures", grouped(self.pictures as u64))
                },
                if self.pictures == 1 { "stays" } else { "stay" },
                if self.pictures == 1 { "it" } else { "them" },
            ));
        }
        lines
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
    /// Keeps some songs from being sent to Last.fm and ListenBrainz.
    pub filters_scrobbles: bool,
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
    pub disc: i64,
    pub track: i64,
    /// When Navidrome added the song, in Unix milliseconds.
    pub added_ms: Option<i64>,
    pub birth_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct NdMigAlbum {
    pub id: String,
    pub name: String,
    pub album_artist: String,
    pub release_date: String,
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
    pub rated_at: Option<String>,
    pub play_count: i64,
    pub play_date: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NdMigPlaylist {
    pub id: String,
    pub owner_username: String,
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub rules_json: Option<String>,
    pub song_ids: Vec<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    /// The playlist file it came from, empty when it came from none.
    pub file_path: String,
    /// The file still keeps the playlist in step.
    pub follows_file: bool,
}

#[derive(Debug, Clone)]
pub struct NdMigPlayQueue {
    pub username: String,
    pub current_index: Option<usize>,
    pub position_ms: i64,
    pub changed_by: String,
    pub song_ids: Vec<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigBookmark {
    pub username: String,
    pub song_id: String,
    pub position_ms: i64,
    pub comment: String,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NdMigPlay {
    pub username: String,
    pub song_id: String,
    pub played_at: String,
}

#[derive(Debug, Clone)]
pub struct NdMigShare {
    pub id: String,
    pub username: String,
    pub description: String,
    pub resource_ids: Vec<String>,
    pub expires_at: Option<String>,
    pub visit_count: i64,
    pub last_visited_at: Option<String>,
    pub downloadable: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

/// One app on one device, as Navidrome kept its settings.
#[derive(Debug, Clone)]
pub struct NdMigPlayer {
    pub username: String,
    pub client: String,
    pub max_bit_rate: i32,
    pub transcoding_format: String,
    pub last_seen_ms: Option<i64>,
    /// Its plays are sent to Last.fm and ListenBrainz.
    pub scrobbles: bool,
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

impl NdMigPlayerCap {
    /// Whether there is a limit or a format to keep.
    pub fn limits(&self) -> bool {
        self.max_bit_rate > 0 || !self.transcoding_format.is_empty()
    }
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

/// The music folder of a Navidrome from before it had a library table (0.52), which kept the time
/// of the last scan under the folder's name.
fn music_folder_before_libraries(tables: &mut NdTables<'_>) -> Option<String> {
    tables
        .read_if_there("property", "settings", &["id"], |row| {
            Ok(row.text("id")?.strip_prefix("LastScan-").map(str::to_string))
        })
        .into_iter()
        .find(|path| !path.trim().is_empty())
}

/// The ids an album had in Navidrome 0.5x: a hash of its artist, name and release date. An upgrade
/// gives albums new ids and leaves share links on the old ones, which then open empty.
fn ids_before_the_upgrade(album: &NdMigAlbum) -> [String; 2] {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let id = |text: String| {
        let mut rest = u128::from_be_bytes(Md5::digest(text.as_bytes()).into());
        let mut id = [b'0'; 22];
        for digit in id.iter_mut().rev() {
            *digit = DIGITS[(rest % 62) as usize];
            rest /= 62;
        }
        id.iter().map(|digit| char::from(*digit)).collect()
    };
    let named = format!(
        "{}\\{}",
        album.album_artist.to_lowercase(),
        album.name.to_lowercase()
    );
    [id(format!("{named}\\{}", album.release_date)), id(named)]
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

    let mut tables = NdTables::new(conn);

    let mut libraries = tables.read_if_there(
        "library",
        "libraries",
        &["id", "name", "path", "pid_album", "pid_track"],
        |row| {
            Ok(Some(NdMigLibrary {
                id: row.number("id")?.ok_or(Unreadable)?,
                name: Some(row.text("name")?)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "Music Library".to_string()),
                path: row.text("path")?,
                pid_album: row.text("pid_album")?,
                pid_track: row.text("pid_track")?,
            }))
        },
    );
    if !tables.has("library")
        && let Some(path) = music_folder_before_libraries(&mut tables)
    {
        libraries.push(NdMigLibrary {
            id: 1,
            name: "Music Library".to_string(),
            path,
            pid_album: String::new(),
            pid_track: String::new(),
        });
    }
    libraries.sort_by_key(|library| library.id);

    let mut users = tables.read(
        "user",
        "people",
        &[
            "id",
            "user_name",
            "name",
            "email",
            "is_admin",
            "password",
            "scrobble_filter",
        ],
        |row| {
            let raw_password = row.text("password")?;
            let decrypted_password = entered_key
                .and_then(|key| decrypt_navidrome_password(&raw_password, key))
                .or_else(|| decrypt_navidrome_password(&raw_password, DEFAULT_NAVIDROME_KEY));
            Ok(Some(NdMigUser {
                id: row.needed("id")?,
                username: row.needed("user_name")?,
                display_name: row.text("name")?,
                email: row.text("email")?,
                is_admin: row.flag("is_admin")?,
                raw_password,
                decrypted_password,
                filters_scrobbles: !row.text("scrobble_filter")?.trim().is_empty(),
            }))
        },
    );
    users.sort_by(|a, b| a.username.cmp(&b.username));
    let user_id_to_name: HashMap<String, String> = users
        .iter()
        .map(|user| (user.id.clone(), user.username.clone()))
        .collect();
    let first_admin = users
        .iter()
        .find(|user| user.is_admin)
        .or_else(|| users.first())
        .map_or_else(|| "admin".to_string(), |user| user.username.clone());
    let owner_or_admin = |id: &str| {
        user_id_to_name
            .get(id)
            .cloned()
            .unwrap_or_else(|| first_admin.clone())
    };

    let grants_table = if tables.has("library_user") {
        "library_user"
    } else {
        "user_library"
    };
    let user_libraries = tables.read_if_there(
        grants_table,
        "library permissions",
        &["user_id", "library_id"],
        |row| {
            Ok(Some((
                row.needed("user_id")?,
                row.number("library_id")?.ok_or(Unreadable)?,
            )))
        },
    );

    let mut added = HashMap::new();
    let mut songs = tables.read(
        "media_file",
        "songs",
        &[
            "id",
            "library_id",
            "path",
            "album_id",
            "artist_id",
            "title",
            "artist",
            "album",
            "duration",
            "missing",
            "created_at",
            "birth_time",
            "disc_number",
            "track_number",
        ],
        |row| {
            let id = row.needed("id")?;
            added.extend(row.date_ns("created_at").map(|at| (id.clone(), at)));
            Ok(Some(NdMigSong {
                id,
                library_id: row.number("library_id")?.unwrap_or(1),
                path: row.text("path")?,
                album_id: row.text("album_id")?,
                artist_id: row.text("artist_id")?,
                title: row.text("title")?,
                artist: row.text("artist")?,
                album: row.text("album")?,
                duration_secs: row
                    .rounded("duration")?
                    .and_then(|secs| i32::try_from(secs).ok())
                    .filter(|secs| *secs > 0),
                missing: row.flag("missing")?,
                disc: row.number("disc_number")?.unwrap_or(0),
                track: row.number("track_number")?.unwrap_or(0),
                added_ms: None,
                birth_ms: row.date("birth_time"),
            }))
        },
    );
    let added = in_their_order(added);
    for song in &mut songs {
        song.added_ms = added.get(&song.id).copied();
    }

    let mut added = HashMap::new();
    let mut albums = tables.read(
        "album",
        "albums",
        &[
            "id",
            "name",
            "album_artist",
            "release_date",
            "missing",
            "created_at",
        ],
        |row| {
            let id = row.needed("id")?;
            added.extend(row.date_ns("created_at").map(|at| (id.clone(), at)));
            Ok(Some(NdMigAlbum {
                id,
                name: row.text("name")?,
                album_artist: row.text("album_artist")?,
                release_date: row.text("release_date")?,
                missing: row.flag("missing")?,
                added_ms: None,
            }))
        },
    );
    let added = in_their_order(added);
    for album in &mut albums {
        album.added_ms = added.get(&album.id).copied();
    }

    let mut pictures = 0usize;
    let mut artist_pictures = Vec::new();
    let mut pictures_not_there = 0usize;
    let artists = tables.read("artist", "artists", &["id", "name", "uploaded_image"], |row| {
        let id = row.needed("id")?;
        let name = row.text("name")?;
        let picture = row.text("uploaded_image")?;
        if !picture.trim().is_empty() {
            match artist_picture(path, picture.trim()) {
                Some(path) => artist_pictures.push((id.clone(), path)),
                None => pictures_not_there += 1,
            }
        }
        Ok(Some(NdMigArtist { id, name }))
    });

    let annotations = tables.read(
        "annotation",
        "stars, ratings and play counts",
        &[
            "user_id",
            "item_type",
            "item_id",
            "starred",
            "starred_at",
            "rating",
            "rated_at",
            "play_count",
            "play_date",
        ],
        |row| {
            let user_id = row.needed("user_id")?;
            let Some(username) = user_id_to_name.get(&user_id).cloned() else {
                return Ok(None);
            };
            let item_type = match row.text("item_type")?.trim().to_ascii_lowercase().as_str() {
                "media_file" | "song" => "song",
                "album" => "album",
                "artist" => "artist",
                _ => return Ok(None),
            };
            Ok(Some(NdMigAnnotation {
                user_id,
                username,
                item_type: item_type.to_string(),
                item_id: row.needed("item_id")?,
                starred: row.flag("starred")?,
                starred_at: row.date("starred_at").and_then(utc_text),
                rating: row.number("rating")?.unwrap_or(0).clamp(0, 5) as i32,
                rated_at: row.date("rated_at").and_then(utc_text),
                play_count: row.number("play_count")?.unwrap_or(0).max(0),
                play_date: row.date("play_date").and_then(utc_text),
            }))
        },
    );

    let mut playlist_songs: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    for (playlist, position, song) in tables.read(
        "playlist_tracks",
        "playlist songs",
        &["id", "playlist_id", "media_file_id"],
        |row| {
            Ok(Some((
                row.needed("playlist_id")?,
                row.number("id")?.ok_or(Unreadable)?,
                row.needed("media_file_id")?,
            )))
        },
    ) {
        playlist_songs.entry(playlist).or_default().push((position, song));
    }
    let mut playlists = tables.read(
        "playlist",
        "playlists",
        &[
            "id",
            "owner_id",
            "name",
            "comment",
            "public",
            "rules",
            "created_at",
            "updated_at",
            "path",
            "sync",
            "uploaded_image",
        ],
        |row| {
            let id = row.needed("id")?;
            let mut songs = playlist_songs.remove(&id).unwrap_or_default();
            songs.sort_by_key(|(position, _)| *position);
            pictures += usize::from(!row.text("uploaded_image")?.trim().is_empty());
            Ok(Some(NdMigPlaylist {
                id,
                owner_username: owner_or_admin(&row.text("owner_id")?),
                name: row.text("name")?,
                comment: row.text("comment")?,
                public: row.flag("public")?,
                rules_json: Some(row.text("rules")?.trim().to_string())
                    .filter(|rules| !rules.is_empty() && rules != "null" && rules != "{}"),
                song_ids: songs.into_iter().map(|(_, song)| song).collect(),
                created_at: row.date("created_at").and_then(utc_text),
                updated_at: row.date("updated_at").and_then(utc_text),
                file_path: row.text("path")?.trim().to_string(),
                follows_file: row.flag("sync")?,
            }))
        },
    );
    playlists.sort_by(|a, b| a.id.cmp(&b.id));

    let play_queues = tables.read(
        "playqueue",
        "play queues",
        &[
            "user_id",
            "current",
            "position",
            "changed_by",
            "items",
            "updated_at",
        ],
        |row| {
            let Some(username) = user_id_to_name.get(&row.needed("user_id")?).cloned() else {
                return Ok(None);
            };
            let song_ids = comma_list(&row.text("items")?);
            if song_ids.is_empty() {
                return Ok(None);
            }
            let current = row.text("current")?.trim().to_string();
            let current_index = song_ids.iter().position(|id| *id == current).or_else(|| {
                current
                    .parse::<usize>()
                    .ok()
                    .filter(|index| *index < song_ids.len())
            });
            Ok(Some(NdMigPlayQueue {
                username,
                current_index,
                position_ms: row.number("position")?.unwrap_or(0).max(0),
                changed_by: row.text("changed_by")?,
                song_ids,
                updated_at: row.date("updated_at").and_then(utc_text),
            }))
        },
    );

    let bookmarks = tables.read(
        "bookmark",
        "bookmarks",
        &[
            "user_id",
            "item_id",
            "item_type",
            "position",
            "comment",
            "created_at",
            "updated_at",
        ],
        |row| {
            let Some(username) = user_id_to_name.get(&row.needed("user_id")?).cloned() else {
                return Ok(None);
            };
            if !matches!(row.text("item_type")?.trim(), "" | "media_file" | "song") {
                return Ok(None);
            }
            Ok(Some(NdMigBookmark {
                username,
                song_id: row.needed("item_id")?,
                position_ms: row.number("position")?.unwrap_or(0).max(0),
                comment: row.text("comment")?,
                created_at: row.date("created_at").and_then(utc_text),
                updated_at: row.date("updated_at").and_then(utc_text),
            }))
        },
    );

    let mut dead_shares = 0usize;
    let shares = tables.read(
        "share",
        "share links",
        &[
            "id",
            "user_id",
            "description",
            "resource_ids",
            "resource_type",
            "expires_at",
            "visit_count",
            "last_visited_at",
            "downloadable",
            "created_at",
            "updated_at",
        ],
        |row| {
            let mut named = comma_list(&row.text("resource_ids")?);
            let kind = row.text("resource_type")?.trim().to_ascii_lowercase();
            if kind == "album" && !named.iter().any(|id| albums.iter().any(|album| album.id == *id)) {
                named = albums
                    .iter()
                    .filter(|album| ids_before_the_upgrade(album).iter().any(|id| named.contains(id)))
                    .map(|album| album.id.clone())
                    .collect();
            }
            let songs_of = |owner: fn(&NdMigSong) -> &String| -> Vec<String> {
                let mut found: Vec<_> = songs
                    .iter()
                    .filter(|song| !song.missing)
                    .filter_map(|song| Some((named.iter().position(|id| id == owner(song))?, song)))
                    .collect();
                found.sort_by_key(|(at, song)| {
                    (
                        *at,
                        &song.album,
                        &song.album_id,
                        song.disc,
                        song.track,
                        &song.path,
                    )
                });
                found.into_iter().map(|(_, song)| song.id.clone()).collect()
            };
            let resource_ids = match kind.as_str() {
                "album" => songs_of(|song| &song.album_id),
                "artist" => songs_of(|song| &song.artist_id),
                "playlist" => named
                    .iter()
                    .filter_map(|id| playlists.iter().find(|playlist| playlist.id == *id))
                    .flat_map(|playlist| playlist.song_ids.iter().cloned())
                    .collect(),
                _ => named,
            };
            if resource_ids.is_empty() {
                dead_shares += 1;
                return Ok(None);
            }
            Ok(Some(NdMigShare {
                id: row.needed("id")?,
                username: owner_or_admin(&row.text("user_id")?),
                description: row.text("description")?,
                resource_ids,
                expires_at: row.date("expires_at").and_then(utc_text),
                visit_count: row.number("visit_count")?.unwrap_or(0).max(0),
                last_visited_at: row.date("last_visited_at").and_then(utc_text),
                downloadable: row.number("downloadable")?.unwrap_or(1) != 0,
                created_at: row.date("created_at").and_then(utc_text),
                updated_at: row.date("updated_at").and_then(utc_text),
            }))
        },
    );

    let radios = tables.read(
        "radio",
        "radio stations",
        &["id", "name", "stream_url", "home_page_url", "uploaded_image"],
        |row| {
            pictures += usize::from(!row.text("uploaded_image")?.trim().is_empty());
            Ok(Some(NdMigRadio {
                id: row.needed("id")?,
                name: row.needed("name")?,
                stream_url: row.needed("stream_url")?,
                home_page_url: row.text("home_page_url")?,
            }))
        },
    );

    let formats: HashMap<String, String> = tables
        .read(
            "transcoding",
            "playback formats",
            &["id", "target_format"],
            |row| {
                Ok(Some((
                    row.needed("id")?,
                    row.text("target_format")?.trim().to_string(),
                )))
            },
        )
        .into_iter()
        .collect();
    let mut players = tables.read(
        "player",
        "player settings",
        &[
            "user_id",
            "user_name",
            "client",
            "max_bit_rate",
            "transcoding_id",
            "last_seen",
            "scrobble_enabled",
        ],
        |row| {
            let named = row.text("user_name")?;
            let known = user_id_to_name.get(&row.text("user_id")?).or_else(|| {
                user_id_to_name
                    .values()
                    .find(|name| name.eq_ignore_ascii_case(&named))
            });
            let Some(username) = known.cloned() else {
                return Ok(None);
            };
            let client = row.text("client")?.trim().to_string();
            if client.is_empty() {
                return Ok(None);
            }
            Ok(Some(NdMigPlayer {
                username,
                client,
                max_bit_rate: row
                    .number("max_bit_rate")?
                    .and_then(|rate| i32::try_from(rate).ok())
                    .unwrap_or(0)
                    .max(0),
                transcoding_format: formats
                    .get(&row.text("transcoding_id")?)
                    .cloned()
                    .unwrap_or_default(),
                last_seen_ms: row.date("last_seen"),
                scrobbles: row.number("scrobble_enabled")?.unwrap_or(1) != 0,
            }))
        },
    );
    players.sort_by_key(|player| std::cmp::Reverse(player.last_seen_ms));

    let mut last_fm_sessions = Vec::new();
    let mut listen_brainz_tokens = Vec::new();
    for (username, key, value) in tables.read(
        "user_props",
        "Last.fm and ListenBrainz links",
        &["user_id", "key", "value"],
        |row| {
            let Some(username) = user_id_to_name.get(&row.needed("user_id")?).cloned() else {
                return Ok(None);
            };
            let value = row.text("value")?.trim().trim_matches('"').to_string();
            Ok((!value.is_empty()).then_some((username, row.needed("key")?, value)))
        },
    ) {
        match key.trim().to_ascii_lowercase().as_str() {
            "lastfmsessionkey" | "lastfm_session_key" | "lastfm.session_key" => {
                last_fm_sessions.push((username, value));
            }
            "listenbrainzsessionkey" | "listenbrainz_token" | "listenbrainz.token" => {
                listen_brainz_tokens.push((username, value));
            }
            _ => {}
        }
    }

    let plays = tables.read_if_there(
        "scrobbles",
        "plays",
        &["user_id", "media_file_id", "submission_time"],
        |row| {
            let Some(username) = user_id_to_name.get(&row.needed("user_id")?).cloned() else {
                return Ok(None);
            };
            Ok(Some(NdMigPlay {
                username,
                song_id: row.needed("media_file_id")?,
                played_at: row.date("submission_time").and_then(utc_text).ok_or(Unreadable)?,
            }))
        },
    );

    let unread = tables.lost_lines();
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
        players,
        last_fm_sessions,
        listen_brainz_tokens,
        plays,
        pictures,
        artist_pictures,
        pictures_not_there,
        dead_shares,
        library_access_known: tables.has(grants_table),
        unread,
        had_uncommitted_wal,
        password_key_sum,
    })
}

/// Unix milliseconds as `userdata.db` keeps a date.
fn utc_text(ms: i64) -> Option<String> {
    DateTime::from_timestamp_millis(ms).map(format_utc)
}

fn comma_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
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
    if NAVIDROME_ID_FIELDS.contains(&field_name.trim().to_ascii_lowercase().as_str()) {
        return None;
    }
    let value = match op_lower.as_str() {
        "intherange" => {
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
    nsp::rule(&op_lower, field_name, &value).ok()
}

/// Navidrome fields that hold its own ids, which name nothing in Octo.
const NAVIDROME_ID_FIELDS: &[&str] = &["id", "album_id", "artist_id", "albumartist_id", "genre_id"];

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

/// Navidrome's `sort` ("-year,title", `-` and `+` prefixes) and `order` as Octo sort keys. Names
/// Navidrome has no field for are skipped, and with nothing else the songs go by title, as there.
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
        let Some(field) = nd_sort_field(name.trim()) else {
            if nsp::octo_field(name).is_none() && !name.trim().eq_ignore_ascii_case("missing") {
                continue;
            }
            return None;
        };
        let order = if descending != flip { "desc" } else { "asc" };
        keys.push(json!({ "field": field, "order": order }));
    }
    if keys.is_empty() && (flip || !text.trim().is_empty()) {
        let order = if flip && text.trim().is_empty() {
            "desc"
        } else {
            "asc"
        };
        keys.push(json!({ "field": "title", "order": order }));
    }
    Some(keys)
}

fn nd_sort_field(name: &str) -> Option<String> {
    let octo = match name.to_ascii_lowercase().as_str() {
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
        other => {
            return nsp::octo_field(other).filter(|octo| {
                Field::parse(octo).is_some_and(|field| !matches!(field, Field::Tag(_)) && sorts_songs(&field))
            });
        }
    };
    Some(octo.to_string())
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

    warnings.extend(snap.left_behind());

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
            player_caps: snap.player_caps().iter().filter(|(cap, _)| cap.limits()).count(),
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
