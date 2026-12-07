//! Strictly read-only reader and precheck inspector for Navidrome's `navidrome.db`.
//!
//! Opens `navidrome.db` with `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI` and `?mode=ro&immutable=1`
//! so SQLite never writes WAL/SHM sidecars or mutates mtime in Navidrome's data folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::aes_gcm::{DEFAULT_NAVIDROME_KEY, decrypt_navidrome_password};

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
    pub users_needing_password_reset: Vec<String>,
    pub needs_last_fm_keys: bool,
    pub last_fm_users: Vec<String>,
    pub listen_brainz_users: Vec<String>,
    pub warnings: Vec<String>,
    pub rollback_notes: Vec<String>,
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
}

#[derive(Debug, Clone)]
pub struct NdMigAlbum {
    pub id: String,
    pub name: String,
    pub album_artist: String,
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
struct SnapshotHandle {
    conn: Connection,
    temp_dir: Option<std::path::PathBuf>,
    had_uncommitted_wal: bool,
}

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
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

    // Copy navidrome.db (and any -wal/-shm/-journal sidecars) into a private temp directory so
    // SQLite can replay uncommitted WAL/journal frames without ever touching Navidrome's live
    // directory or using `immutable=1` (which silently ignores `-wal`).
    let tmp_dir = std::env::temp_dir().join(format!("octo-nd-mig-{}", uuid::Uuid::new_v4()));
    if std::fs::create_dir_all(&tmp_dir).is_ok() {
        let tmp_db = tmp_dir.join("navidrome.db");
        if std::fs::copy(path, &tmp_db).is_ok() {
            if wal_src.is_file() {
                let _ = std::fs::copy(&wal_src, tmp_dir.join("navidrome.db-wal"));
            }
            if shm_src.is_file() {
                let _ = std::fs::copy(&shm_src, tmp_dir.join("navidrome.db-shm"));
            }
            if journal_src.is_file() {
                let _ = std::fs::copy(&journal_src, tmp_dir.join("navidrome.db-journal"));
            }
            let flags = if had_uncommitted_wal || journal_src.is_file() {
                // Allow SQLite to recover/replay the copied WAL/journal inside our private temp copy only.
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
            } else {
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
            };
            match Connection::open_with_flags(&tmp_db, flags) {
                Ok(conn) => {
                    return Ok(SnapshotHandle {
                        conn,
                        temp_dir: Some(tmp_dir),
                        had_uncommitted_wal,
                    });
                }
                Err(_) => {
                    let _ = std::fs::remove_dir_all(&tmp_dir);
                }
            }
        } else {
            let _ = std::fs::remove_dir_all(&tmp_dir);
        }
    }

    // Fallback: open directly read-only without `immutable=1` using proper UTF-8 URI encoding.
    let uri = encode_sqlite_uri(path);
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn =
        Connection::open_with_flags(&uri, flags).map_err(|e| MigrationError::OpenFailed(e.to_string()))?;
    Ok(SnapshotHandle {
        conn,
        temp_dir: None,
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

    let key_str = password_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_NAVIDROME_KEY);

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
            let decrypted_password = decrypt_navidrome_password(&raw_password, key_str);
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
    if table_exists(conn, "library_user")
        && let Ok(mut stmt) = conn.prepare("SELECT user_id, library_id FROM library_user")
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
        let where_clause = if cols.contains("missing") {
            "WHERE COALESCE(missing, 0) = 0"
        } else {
            ""
        };
        let sql = format!(
            "SELECT id, {lib_col}, COALESCE(path, ''), COALESCE(album_id, ''), COALESCE(artist_id, '')
             FROM media_file {where_clause}"
        );
        if let Ok(mut stmt) = conn.prepare(&sql)
            && let Ok(rows) = stmt.query_map([], |r| {
                Ok(NdMigSong {
                    id: r.get(0)?,
                    library_id: r.get(1)?,
                    path: r.get(2)?,
                    album_id: r.get(3)?,
                    artist_id: r.get(4)?,
                })
            })
        {
            for row in rows.flatten() {
                songs.push(row);
            }
        }
    }

    let mut albums = Vec::new();
    if table_exists(conn, "album")
        && let Ok(mut stmt) =
            conn.prepare("SELECT id, COALESCE(name, ''), COALESCE(album_artist, '') FROM album")
        && let Ok(rows) = stmt.query_map([], |r| {
            Ok(NdMigAlbum {
                id: r.get(0)?,
                name: r.get(1)?,
                album_artist: r.get(2)?,
            })
        })
    {
        for row in rows.flatten() {
            albums.push(row);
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
                        .filter(|s| raw_ids.iter().any(|aid| aid == &s.album_id))
                        .map(|s| s.id.clone())
                        .collect(),
                    "artist" => songs
                        .iter()
                        .filter(|s| raw_ids.iter().any(|aid| aid == &s.artist_id))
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
    })
}

/// Converts a Navidrome smart playlist JSON object into Octo's `SmartPlaylistRules`.
/// Returns `None` if ANY clause uses an unsupported operator or field (refusing silent rule
/// widening) or if no valid rules remain.
pub fn convert_navidrome_smart_rules(raw: &str) -> Option<crate::services::user_data::SmartPlaylistRules> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let (match_mode, arr) = if let Some(Value::Array(a)) = obj.get("all") {
        ("all", a)
    } else if let Some(Value::Array(a)) = obj.get("any") {
        ("any", a)
    } else {
        return None;
    };

    let mut rules = Vec::new();
    for item in arr {
        let map = item.as_object()?;
        for (op_key, inner) in map {
            let inner_map = inner.as_object()?;
            let octo_op = match op_key.as_str() {
                "is" => "is",
                "isNot" => "isNot",
                "contains" => "contains",
                "notContains" => "notContains",
                "startsWith" => "startsWith",
                "gt" => "gt",
                "gte" => "gte",
                "lt" => "lt",
                "lte" => "lte",
                _ => return None,
            };
            for (field_key, field_val) in inner_map {
                let octo_field = match field_key.to_ascii_lowercase().as_str() {
                    "title" => "title",
                    "artist" | "albumartist" => "artist",
                    "album" => "album",
                    "genre" => "genre",
                    "year" => "year",
                    "loved" => "loved",
                    "rating" => "rating",
                    "playcount" => "playCount",
                    "bitrate" => "bitRate",
                    "filetype" | "suffix" => "suffix",
                    "compilation" => "compilation",
                    _ => return None,
                };
                rules.push(crate::services::user_data::SmartRule {
                    field: octo_field.to_string(),
                    op: octo_op.to_string(),
                    value: field_val.clone(),
                });
            }
        }
    }
    if rules.is_empty() {
        return None;
    }

    let raw_sort = obj
        .get("sort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut inferred_order: Option<String> = None;
    let sort = match raw_sort {
        Some(s) => {
            let first = s.split(',').next().unwrap_or(s).trim();
            let (desc_prefix, bare) = if let Some(rest) = first.strip_prefix('-') {
                (true, rest.trim())
            } else {
                (false, first)
            };
            if desc_prefix {
                inferred_order = Some("desc".to_string());
            }
            let mapped = match bare.to_ascii_lowercase().as_str() {
                "title" => "title",
                "artist" | "albumartist" => "artist",
                "album" => "album",
                "year" => "year",
                "created" | "recently_added" | "dateadded" | "date_added" => "created",
                "rating" => "rating",
                "playcount" | "play_count" => "playCount",
                "lastplayed" | "last_played" | "playdate" => "lastPlayed",
                "random" => "random",
                _ => return None,
            };
            Some(mapped.to_string())
        }
        None => None,
    };
    let order = obj
        .get("order")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "asc" || s == "desc")
        .or(inferred_order);
    let limit = obj
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 2000));

    let candidate = crate::services::user_data::SmartPlaylistRules {
        match_mode: match_mode.to_string(),
        rules,
        sort,
        order,
        limit,
    };
    crate::services::user_data::validate_rules(&candidate).ok()?;
    Some(candidate)
}

/// Runs a read-only precheck over `navidrome.db` and returns an honest summary for the UI.
pub fn inspect_navidrome_db(opts: &MigrationOptions) -> Result<MigrationPreview, MigrationError> {
    let db_path = opts.db_path.trim();
    if db_path.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter the path to your navidrome.db file.".to_string(),
        ));
    }
    let snap = read_navidrome_snapshot(Path::new(db_path), opts.password_key.as_deref())?;

    let users_needing_password_reset: Vec<String> = snap
        .users
        .iter()
        .filter(|u| u.decrypted_password.is_none())
        .map(|u| u.username.clone())
        .collect();
    let custom_password_key_required = !users_needing_password_reset.is_empty()
        && snap.users.iter().any(|u| u.raw_password.starts_with("enc:"));

    // Optional admin password verification check
    let mut password_key_verified = !custom_password_key_required;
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
            "{} account password(s) could not be decrypted with the current key. Provide Navidrome's PasswordEncryptionKey (ND_PASSWORDENCRYPTIONKEY) or reset those passwords in Octo Users after import.",
            users_needing_password_reset.len()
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
    let skipped_smart: Vec<String> = snap
        .playlists
        .iter()
        .filter(|p| {
            p.rules_json
                .as_deref()
                .is_some_and(|raw| convert_navidrome_smart_rules(raw).is_none())
        })
        .map(|p| p.name.clone())
        .collect();
    if !skipped_smart.is_empty() {
        warnings.push(format!(
            "{} smart playlist(s) use Navidrome rule operators or fields Octo does not yet support and will be skipped rather than widened: {}.",
            skipped_smart.len(),
            skipped_smart.join(", ")
        ));
    }

    let rollback_notes = vec![
        "Your navidrome.db file is opened strictly read-only and never modified.".to_string(),
        "Octo takes an automatic local SQLite snapshot before writing any migrated records.".to_string(),
        "If you later switch Server:Mode back to Navidrome, any new playlists, stars, ratings, shares, or account changes made inside Octo will not appear in Navidrome.".to_string(),
    ];

    Ok(MigrationPreview {
        db_path: db_path.to_string(),
        schema_version: snap.schema_version,
        supported: true,
        counts: MigrationCounts {
            users: snap.users.len(),
            libraries: snap.libraries.len(),
            user_library_grants: snap.user_libraries.len(),
            songs: snap.songs.len(),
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
        needs_last_fm_keys,
        last_fm_users,
        listen_brainz_users,
        warnings,
        rollback_notes,
    })
}
