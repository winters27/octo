//! Real Own-Server multi-store cluster harness (`library.db`, `accounts.db` + `accounts.key`,
//! `userdata.db`, `BackupService`, `LibraryQuery`, and controllable UTC `DstClock`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use octo::services::accounts::{ACCOUNTS_DB, ACCOUNTS_KEY_FILE, AccountService};
use octo::services::backup::{
    BackupRegistry, BackupSeams, BackupService, RestoreResult, RestoreSeams, ScryptParams, StoreSource,
    apply_pending_restore_if_ready,
};
use octo::services::library_server::query::LibraryQuery;
use octo::services::own_library::schema as lib_schema;
use octo::services::own_library::service::LIBRARY_DB;
use octo::services::user_data::{USERDATA_DB, UserDataService};
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, ServerMode, SettingsStore};
use octo_store::Store;
use parking_lot::Mutex;
use rusqlite::{Connection, params};

/// Fast scrypt work factors for DST (`N = 1024, r = 8, p = 1`, matching `ScryptParams::FAST_TEST`).
pub const FAST_SCRYPT: ScryptParams = ScryptParams {
    log_n: 10,
    r: 8,
    p: 1,
};

/// Deterministic controllable UTC clock shared across `AccountService`, `UserDataService`,
/// and `BackupService`.
#[derive(Clone)]
pub struct DstClock {
    now: Arc<Mutex<DateTime<Utc>>>,
}

impl DstClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        Self {
            now: Arc::new(Mutex::new(start)),
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }

    pub fn advance(&self, delta: TimeDelta) {
        let mut guard = self.now.lock();
        *guard += delta;
    }

    pub fn rewind(&self, delta: TimeDelta) {
        let mut guard = self.now.lock();
        *guard -= delta;
    }

    pub fn to_clock(&self) -> Clock {
        let shared = Arc::clone(&self.now);
        Clock::new(move || *shared.lock())
    }
}

/// Real Own-Server multi-DB cluster rooted at an isolated `<config_dir>`.
pub struct DstCluster {
    pub config_dir: PathBuf,
    pub music_dir: PathBuf,
    pub clock: DstClock,
    pub settings: Arc<SettingsStore>,
    pub library: Store,
    pub accounts: Arc<AccountService>,
    pub user_data: Arc<UserDataService>,
    pub backup: Arc<BackupService>,
    pub backup_seams: Arc<BackupSeams>,
}

/// Song insertion parameters for synthetic library catalog writes.
pub struct NewCatalogSong<'a> {
    pub id: &'a str,
    pub lib: i64,
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub genre: &'a str,
    pub year: i64,
    pub explicit_status: &'a str,
    pub rel_path: &'a str,
    pub suffix: &'a str,
    pub bit_rate: i64,
}

impl DstCluster {
    pub async fn open(config_dir: PathBuf, music_dir: PathBuf, clock: DstClock) -> Self {
        std::fs::create_dir_all(&config_dir).expect("create config_dir");
        std::fs::create_dir_all(&music_dir).expect("create music_dir");

        let mut app_settings = AppSettings::default();
        app_settings.server.mode = ServerMode::Octo;
        app_settings.backup.keep_snapshots = 4;
        let settings = Arc::new(SettingsStore::for_tests(app_settings));

        let lib_path = config_dir.join(LIBRARY_DB);
        let library = Store::open(&lib_path, lib_schema::schema()).expect("open library.db");
        library.opened().await.expect("library.db opened");

        let accounts = AccountService::new(&config_dir, clock.to_clock());
        accounts.open_store().await.expect("open accounts.db");

        let user_data = UserDataService::new(&config_dir, clock.to_clock());
        user_data.open_store().await.expect("open userdata.db");

        let backup_seams = Arc::new(BackupSeams::default());
        let backup = build_backup_service(
            &config_dir,
            &settings,
            &clock,
            library.clone(),
            Arc::clone(&accounts),
            Arc::clone(&user_data),
            Arc::clone(&backup_seams),
        );

        Self {
            config_dir,
            music_dir,
            clock,
            settings,
            library,
            accounts,
            user_data,
            backup,
            backup_seams,
        }
    }

    pub fn query(&self) -> LibraryQuery {
        LibraryQuery::new(self.library.clone())
    }

    /// Graceful shutdown + fresh reopen of all 3 SQLite stores and services from disk.
    pub async fn graceful_restart(self) -> Self {
        let config_dir = self.config_dir.clone();
        let music_dir = self.music_dir.clone();
        let clock = self.clock.clone();
        self.user_data.close().await;
        self.accounts.close().await;
        self.library.close().await;
        drop(self);
        Self::open(config_dir, music_dir, clock).await
    }

    /// Abrupt crash simulation: drops all services WITHOUT graceful `close()` so SQLite WAL
    /// frames, lock handles, and caches undergo real crash recovery on reopen.
    pub async fn abrupt_crash_restart(self) -> Self {
        let config_dir = self.config_dir.clone();
        let music_dir = self.music_dir.clone();
        let clock = self.clock.clone();
        // Close only the background writer handle via Drop (no explicit checkpoint/close).
        drop(self);
        // Yield briefly so OS/background threads release handles before reopening.
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        Self::open(config_dir, music_dir, clock).await
    }

    /// Graceful close -> synchronous startup restore hook -> reopen fresh cluster from disk.
    pub async fn reboot_with_restore(self, seams: Option<&RestoreSeams>) -> (Self, Option<RestoreResult>) {
        let config_dir = self.config_dir.clone();
        let music_dir = self.music_dir.clone();
        let clock = self.clock.clone();
        self.user_data.close().await;
        self.accounts.close().await;
        self.library.close().await;
        drop(self);
        let result = apply_pending_restore_if_ready(&config_dir, seams);
        let reopened = Self::open(config_dir, music_dir, clock).await;
        (reopened, result)
    }

    /// Ensures a library row exists in `library.db`.
    pub async fn ensure_library(&self, lib: i64, name: &str, root: &Path) {
        let name_owned = name.to_string();
        let root_bytes = root.to_string_lossy().as_bytes().to_vec();
        let now_ms = self.clock.now().timestamp_millis();
        self.library
            .write(move |ctx| {
                ctx.execute(
                    "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (?1, ?1, x'', ?2, ?3, ?4)",
                    params![lib, name_owned, root_bytes, now_ms],
                )?;
                Ok(())
            })
            .await
            .expect("ensure_library write");
    }

    /// Inserts a complete artist + album + folder + song row into `library.db` (and creates a
    /// tiny placeholder audio file on disk so file-resolution and streaming paths succeed).
    pub async fn insert_song(&self, spec: NewCatalogSong<'_>) {
        let lib_root = self.music_dir.join(format!("lib-{}", spec.lib));
        let disk_path = lib_root.join(spec.rel_path);
        if let Some(parent) = disk_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&disk_path, b"ID3\x03\x00\x00\x00\x00\x00\x00DST_AUDIO_PAYLOAD");

        let lib = spec.lib;
        let id = spec.id.to_string();
        let title = spec.title.to_string();
        let artist = spec.artist.to_string();
        let album = spec.album.to_string();
        let genre = spec.genre.to_string();
        let year = spec.year;
        let explicit_status = spec.explicit_status.to_string();
        let rel_path = spec.rel_path.to_string();
        let suffix = spec.suffix.to_string();
        let bit_rate = spec.bit_rate;
        let now_ms = self.clock.now().timestamp_millis();
        let artist_id = format!("ar-{lib}-{}", short_key(&artist));
        let album_id = format!("al-{lib}-{}", short_key(&album));
        let folder_rel = Path::new(&rel_path)
            .parent()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let folder_id = format!("fl-{lib}-{}", short_key(&folder_rel));
        let root_bytes = lib_root.to_string_lossy().as_bytes().to_vec();

        self.library
            .write(move |ctx| {
                ctx.execute(
                    "INSERT OR IGNORE INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (?1, ?1, x'', ?2, ?3, ?4)",
                    params![lib, format!("Library {lib}"), root_bytes, now_ms],
                )?;
                ctx.execute(
                    "INSERT OR IGNORE INTO folder (id, lib, rel_path, mtime_ns)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![folder_id, lib, folder_rel.as_bytes(), now_ms],
                )?;
                let folder_fk: i64 = ctx.query_row(
                    "SELECT fk FROM folder WHERE lib = ?1 AND rel_path = ?2",
                    params![lib, folder_rel.as_bytes()],
                    |r| r.get(0),
                )?;
                ctx.execute(
                    "INSERT OR IGNORE INTO artist (id, name_key, name, sort_artist_name, order_artist_name, created_utc, updated_utc)
                     VALUES (?1, lower(?2), ?2, ?2, ?2, ?3, ?3)",
                    params![artist_id, artist, now_ms],
                )?;
                ctx.execute(
                    "INSERT OR IGNORE INTO album (id, lib, rule, name, album_artist_id, album_artist, max_year, min_year, genre, song_count, duration, size, explicit_status, created_utc, updated_utc)
                     VALUES (?1, ?2, 'default', ?3, ?4, ?5, ?6, ?6, ?7, 0, 0, 0, ?8, ?9, ?9)",
                    params![album_id, lib, album, artist_id, artist, year, genre, explicit_status, now_ms],
                )?;
                let album_fk: i64 = ctx.query_row(
                    "SELECT ak FROM album WHERE id = ?1",
                    params![album_id],
                    |r| r.get(0),
                )?;
                ctx.execute(
                    "INSERT INTO song (
                        id, id_source, lib, folder_fk, album_fk, rel_path, last_rel_path,
                        size, birth_utc, title, album, album_id, artist, artist_id,
                        album_artist, album_artist_id, track_number, disc_number,
                        year, genre, duration, bit_rate, sample_rate, channels, suffix,
                        explicit_status, created_utc, created_source, updated_utc
                    ) VALUES (
                        ?1, 'minted', ?2, ?3, ?4, ?5, ?5,
                        128, ?6, ?7, ?8, ?9, ?10, ?11,
                        ?10, ?11, 1, 1,
                        ?12, ?13, 180.0, ?14, 44100, 2, ?15,
                        ?16, ?6, 'first-sight', ?6
                    )",
                    params![
                        id,
                        lib,
                        folder_fk,
                        album_fk,
                        rel_path.as_bytes(),
                        now_ms,
                        title,
                        album,
                        album_id,
                        artist,
                        artist_id,
                        year,
                        genre,
                        bit_rate,
                        suffix,
                        explicit_status
                    ],
                )?;
                ctx.execute(
                    "UPDATE album SET song_count = song_count + 1, duration = duration + 180.0, size = size + 128 WHERE ak = ?1",
                    params![album_fk],
                )?;
                Ok(())
            })
            .await
            .expect("insert_song write");
    }

    /// Records a historical alias in `song_alias` pointing `old_id -> current_id`.
    pub async fn add_song_alias(&self, old_id: &str, current_id: &str) {
        let old = old_id.to_string();
        let cur = current_id.to_string();
        let now_ms = self.clock.now().timestamp_millis();
        self.library
            .write(move |ctx| {
                ctx.execute(
                    "INSERT OR REPLACE INTO song_alias (old_id, current_id, created_utc) VALUES (?1, ?2, ?3)",
                    params![old, cur, now_ms],
                )?;
                Ok(())
            })
            .await
            .expect("add_song_alias write");
    }

    /// Renames a song's `rel_path` in place (preserving its ID).
    pub async fn rename_song_rel_path(&self, song_id: &str, new_rel_path: &str) {
        let sid = song_id.to_string();
        let rel = new_rel_path.to_string();
        let now_ms = self.clock.now().timestamp_millis();
        self.library
            .write(move |ctx| {
                ctx.execute(
                    "UPDATE song SET rel_path = ?1, last_rel_path = ?1, updated_utc = ?2 WHERE id = ?3",
                    params![rel.as_bytes(), now_ms, sid],
                )?;
                Ok(())
            })
            .await
            .expect("rename_song_rel_path write");
    }

    /// Marks a song missing (soft-deleted) in `library.db` while keeping album counts consistent.
    pub async fn mark_song_missing(&self, song_id: &str) {
        let sid = song_id.to_string();
        let now_ms = self.clock.now().timestamp_millis();
        self.library
            .write(move |ctx| {
                let album_fk: Option<i64> = ctx
                    .query_row("SELECT album_fk FROM song WHERE id = ?1", params![sid], |r| {
                        r.get(0)
                    })
                    .ok()
                    .flatten();
                ctx.execute(
                    "UPDATE song SET rel_path = NULL, missing_since = ?1, updated_utc = ?1 WHERE id = ?2",
                    params![now_ms, sid],
                )?;
                if let Some(ak) = album_fk {
                    ctx.execute(
                        "UPDATE album SET song_count = MAX(0, song_count - 1) WHERE ak = ?1",
                        params![ak],
                    )?;
                }
                Ok(())
            })
            .await
            .expect("mark_song_missing write");
    }
}

fn build_backup_service(
    config_dir: &Path,
    settings: &Arc<SettingsStore>,
    clock: &DstClock,
    library: Store,
    accounts: Arc<AccountService>,
    user_data: Arc<UserDataService>,
    seams: Arc<BackupSeams>,
) -> Arc<BackupService> {
    let registry = Arc::new(BackupRegistry::with_defaults());
    {
        let lib = library.clone();
        let fallback_path = config_dir.join(LIBRARY_DB);
        registry.register_store(
            "library",
            LIBRARY_DB,
            StoreSource::Live {
                get_store: Arc::new(move || Some(lib.clone())),
                fallback_path,
            },
        );
    }
    {
        let accts = Arc::clone(&accounts);
        let fallback_path = accts.db_path();
        registry.register_store(
            "accounts",
            ACCOUNTS_DB,
            StoreSource::Live {
                get_store: Arc::new(move || accts.live_store()),
                fallback_path,
            },
        );
        registry.register_file(ACCOUNTS_KEY_FILE);
    }
    {
        let ud = Arc::clone(&user_data);
        let fallback_path = ud.db_path();
        registry.register_store(
            "userdata",
            USERDATA_DB,
            StoreSource::Live {
                get_store: Arc::new(move || ud.live_store()),
                fallback_path,
            },
        );
    }
    BackupService::new_with(
        config_dir.to_path_buf(),
        Arc::clone(settings),
        registry,
        clock.to_clock(),
        FAST_SCRYPT,
        seams,
    )
}

/// Runs `PRAGMA integrity_check` and `PRAGMA foreign_key_check` against a live SQLite DB path
/// (resolving any active `octo-store` generation file).
pub fn assert_sqlite_integrity(base_db_path: &Path) -> Result<(), String> {
    let resolved = octo_store::resolve_live_generation_path(base_db_path);
    if !resolved.is_file() {
        return Err(format!("database file missing: {}", resolved.display()));
    }
    let conn = Connection::open(&resolved)
        .map_err(|e| format!("open {} for integrity check: {e}", resolved.display()))?;
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("PRAGMA integrity_check failed on {}: {e}", resolved.display()))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        return Err(format!(
            "PRAGMA integrity_check failed on {}: {integrity}",
            resolved.display()
        ));
    }
    let mut fk_stmt = conn
        .prepare("PRAGMA foreign_key_check")
        .map_err(|e| format!("PRAGMA foreign_key_check prepare on {}: {e}", resolved.display()))?;
    let fk_rows: Vec<String> = fk_stmt
        .query_map([], |r| {
            let tbl: String = r.get(0)?;
            let rowid: i64 = r.get(1)?;
            let parent: String = r.get(2)?;
            Ok(format!("{tbl}#{rowid}->{parent}"))
        })
        .map_err(|e| format!("PRAGMA foreign_key_check query on {}: {e}", resolved.display()))?
        .filter_map(|r| r.ok())
        .collect();
    if !fk_rows.is_empty() {
        return Err(format!(
            "PRAGMA foreign_key_check violations on {}: {fk_rows:?}",
            resolved.display()
        ));
    }
    Ok(())
}

/// Verifies that secret key files (`accounts.key`, `family.key`) maintain mode `0600` on Unix.
pub fn assert_secret_file_permissions(config_dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for secret_name in [ACCOUNTS_KEY_FILE, "family.key"] {
            let path = config_dir.join(secret_name);
            if path.is_file() {
                let mode = std::fs::metadata(&path)
                    .map_err(|e| format!("stat {}: {e}", path.display()))?
                    .permissions()
                    .mode()
                    & 0o777;
                if mode != 0o600 {
                    return Err(format!(
                        "{} permissions drifted to {:o} (expected 0600)",
                        path.display(),
                        mode
                    ));
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = config_dir;
    }
    Ok(())
}

fn short_key(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(input.as_bytes());
    hex::encode(&digest[..6])
}
