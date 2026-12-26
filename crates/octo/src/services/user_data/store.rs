//! SQLite persistence for Octo user data (`userdata.db`): stars, ratings, play counts,
//! scrobble history, manual and smart playlists, play queues, bookmarks, shares, internet
//! radio stations, and per-player bitrate caps.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, SecondsFormat, Utc};
use octo_store::{Migration, Schema, Store, StoreError};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::error::UserDataError;
use super::smart::{SmartPlaylistRules, validate_rules};
use super::utc::{earlier_utc, later_utc, stored_utc};
use crate::services::connect::place::{PLACE_MAX_AGE_MS, PLACES_MAX, PlaceOp, StoredPlace};
use crate::services::manage::item_pictures::{PictureOf, Shown};
use crate::services::manage::rules::{
    RULES_MAX_BYTES, RuleError, RuleUse, Rules, check_use, validate, words,
};

/// SQLite filename inside `<config_dir>`.
pub const USERDATA_DB: &str = "userdata.db";

const MIGRATIONS: &[Migration] = &[
    Migration {
        to_version: 1,
        sql: "
        CREATE TABLE annotation (
            username TEXT NOT NULL COLLATE NOCASE,
            item_type TEXT NOT NULL CHECK (item_type IN ('song','album','artist')),
            item_id TEXT NOT NULL,
            starred INTEGER NOT NULL DEFAULT 0,
            starred_utc TEXT,
            rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
            play_count INTEGER NOT NULL DEFAULT 0,
            last_played_utc TEXT,
            PRIMARY KEY (username, item_type, item_id)
        );
        CREATE INDEX idx_annotation_user_type ON annotation(username, item_type);

        CREATE TABLE scrobble_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username TEXT NOT NULL COLLATE NOCASE,
            song_id TEXT NOT NULL,
            played_utc TEXT NOT NULL
        );
        CREATE INDEX idx_scrobble_history_user ON scrobble_history(username, played_utc DESC);

        CREATE TABLE playlist (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL COLLATE NOCASE,
            name TEXT NOT NULL,
            comment TEXT NOT NULL DEFAULT '',
            public INTEGER NOT NULL DEFAULT 0,
            rules_json TEXT,
            created_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL
        );
        CREATE INDEX idx_playlist_owner ON playlist(owner);

        CREATE TABLE playlist_track (
            playlist_id TEXT NOT NULL REFERENCES playlist(id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            song_id TEXT NOT NULL,
            added_utc TEXT NOT NULL,
            PRIMARY KEY (playlist_id, position)
        );

        CREATE TABLE play_queue (
            username TEXT PRIMARY KEY COLLATE NOCASE,
            current_id TEXT,
            current_index INTEGER,
            position_ms INTEGER NOT NULL DEFAULT 0,
            changed_by TEXT NOT NULL DEFAULT '',
            changed_utc TEXT NOT NULL,
            song_ids_json TEXT NOT NULL
        );

        CREATE TABLE bookmark (
            username TEXT NOT NULL COLLATE NOCASE,
            song_id TEXT NOT NULL,
            position_ms INTEGER NOT NULL DEFAULT 0,
            comment TEXT NOT NULL DEFAULT '',
            created_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL,
            PRIMARY KEY (username, song_id)
        );

        CREATE TABLE share (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL COLLATE NOCASE,
            description TEXT NOT NULL DEFAULT '',
            entry_ids_json TEXT NOT NULL,
            expires_utc TEXT,
            visit_count INTEGER NOT NULL DEFAULT 0,
            created_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL,
            downloadable INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX idx_share_owner ON share(owner);

        CREATE TABLE internet_radio (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            stream_url TEXT NOT NULL,
            homepage_url TEXT NOT NULL DEFAULT '',
            created_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL
        );

        CREATE TABLE player_cap (
            username TEXT NOT NULL COLLATE NOCASE,
            client_name TEXT NOT NULL COLLATE NOCASE,
            max_bit_rate INTEGER NOT NULL DEFAULT 0,
            format TEXT NOT NULL DEFAULT '',
            updated_utc TEXT NOT NULL,
            PRIMARY KEY (username, client_name)
        );
    ",
    },
    Migration {
        to_version: 2,
        sql: "
        CREATE TABLE external_track (
            ext_id TEXT PRIMARY KEY,
            track_key TEXT NOT NULL,
            title TEXT NOT NULL,
            artist TEXT NOT NULL,
            album TEXT NOT NULL DEFAULT '',
            duration_secs INTEGER,
            isrc TEXT,
            spotify_uri TEXT,
            youtube_video_id TEXT,
            source_kind TEXT NOT NULL,
            bound_song_id TEXT,
            bound_utc TEXT,
            created_utc TEXT NOT NULL
        );
        CREATE INDEX idx_external_track_unbound ON external_track(track_key) WHERE bound_song_id IS NULL;

        CREATE TABLE pending_favorite (
            username TEXT NOT NULL COLLATE NOCASE,
            ext_id TEXT NOT NULL REFERENCES external_track(ext_id) ON DELETE CASCADE,
            starred INTEGER NOT NULL DEFAULT 1,
            rating INTEGER NOT NULL DEFAULT 0 CHECK (rating BETWEEN 0 AND 5),
            starred_utc TEXT NOT NULL,
            PRIMARY KEY (username, ext_id)
        );
        CREATE INDEX idx_pending_favorite_user ON pending_favorite(username);

        CREATE TABLE migration_job (
            job_id TEXT PRIMARY KEY,
            source_kind TEXT NOT NULL,
            source_label TEXT NOT NULL,
            status TEXT NOT NULL,
            phase TEXT NOT NULL,
            total_items INTEGER NOT NULL DEFAULT 0,
            processed_items INTEGER NOT NULL DEFAULT 0,
            pre_snapshot_id TEXT,
            report_json TEXT,
            started_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL,
            finished_utc TEXT
        );

        CREATE TABLE migration_item_error (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id TEXT NOT NULL REFERENCES migration_job(job_id) ON DELETE CASCADE,
            phase TEXT NOT NULL,
            item_key TEXT NOT NULL,
            item_label TEXT NOT NULL,
            error_message TEXT NOT NULL
        );
        CREATE INDEX idx_migration_item_error_job ON migration_item_error(job_id);
    ",
    },
    Migration {
        to_version: 3,
        sql: "
        CREATE INDEX idx_annotation_rating ON annotation(username, item_type, rating, item_id);
        CREATE INDEX idx_annotation_play_count ON annotation(username, item_type, play_count, item_id);
        CREATE INDEX idx_annotation_last_played ON annotation(username, item_type, last_played_utc, item_id);
        CREATE INDEX idx_annotation_starred ON annotation(username, item_type, starred, item_id);
        CREATE INDEX idx_scrobble_history_song ON scrobble_history(song_id);
        CREATE INDEX idx_playlist_track_song ON playlist_track(song_id);
        CREATE INDEX idx_external_track_bound_song ON external_track(bound_song_id);
        CREATE INDEX idx_annotation_item ON annotation(item_type, item_id);
        CREATE INDEX idx_bookmark_song ON bookmark(song_id);

        CREATE TABLE carry_log (
            seq INTEGER NOT NULL,
            user TEXT NOT NULL,
            item_type TEXT NOT NULL,
            old_row TEXT,
            new_row TEXT,
            PRIMARY KEY (seq, user, item_type)
        ) STRICT;
    ",
    },
    Migration {
        to_version: 4,
        sql: super::wanted_store::WANTED_V4_SQL,
    },
    Migration {
        to_version: 5,
        sql: super::wanted_store::WANTED_V5_SQL,
    },
    Migration {
        to_version: 6,
        sql: "
        ALTER TABLE external_track ADD COLUMN source_path TEXT;
        ALTER TABLE external_track ADD COLUMN source_roots_json TEXT;
        ALTER TABLE external_track ADD COLUMN path_prefix_from TEXT;
        ALTER TABLE external_track ADD COLUMN path_prefix_to TEXT;
        ALTER TABLE pending_favorite ADD COLUMN play_count INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE pending_favorite ADD COLUMN last_played_utc TEXT;
        CREATE TABLE pending_source_alias (
            source_kind TEXT NOT NULL,
            item_type TEXT NOT NULL CHECK (item_type IN ('song', 'album', 'artist')),
            source_id TEXT NOT NULL,
            library_id INTEGER NOT NULL DEFAULT 1,
            rel_path TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL DEFAULT '',
            artist TEXT NOT NULL DEFAULT '',
            album TEXT NOT NULL DEFAULT '',
            duration_secs INTEGER,
            bound_id TEXT,
            bound_utc TEXT,
            created_utc TEXT NOT NULL,
            PRIMARY KEY (source_kind, item_type, source_id)
        );
        CREATE INDEX idx_pending_source_alias_unbound ON pending_source_alias(item_type) WHERE bound_id IS NULL;
    ",
    },
    Migration {
        to_version: 7,
        sql: crate::services::playlist_files::store::PLAYLIST_FILE_V7_SQL,
    },
    Migration {
        to_version: 8,
        sql: "
        ALTER TABLE pending_source_alias ADD COLUMN added_ms INTEGER;
        ALTER TABLE pending_source_alias ADD COLUMN birth_ms INTEGER;
        ALTER TABLE pending_source_alias ADD COLUMN missing_there INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE pending_source_alias ADD COLUMN in_album TEXT;
        ALTER TABLE pending_source_alias ADD COLUMN by_artist TEXT;
        ALTER TABLE share ADD COLUMN last_visited_utc TEXT;
        CREATE INDEX idx_pending_source_alias_dates ON pending_source_alias(item_type)
            WHERE added_ms IS NOT NULL OR birth_ms IS NOT NULL;

        CREATE TABLE moved_state (
            source_kind TEXT NOT NULL,
            kind TEXT NOT NULL,
            owner TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
            source_id TEXT NOT NULL,
            theirs TEXT NOT NULL,
            ours TEXT NOT NULL,
            PRIMARY KEY (source_kind, kind, owner, source_id)
        ) WITHOUT ROWID;
    ",
    },
    Migration {
        to_version: 9,
        sql: super::utc::ONE_DATE_FORMAT_SQL,
    },
    Migration {
        to_version: 10,
        sql: "
        CREATE TABLE connect_place (
            username TEXT NOT NULL COLLATE NOCASE,
            device_id TEXT NOT NULL,
            name TEXT NOT NULL,
            platform TEXT NOT NULL,
            session INTEGER NOT NULL,
            played_ms INTEGER NOT NULL,
            saved_ms INTEGER NOT NULL,
            position_ms INTEGER NOT NULL,
            place_json TEXT NOT NULL,
            PRIMARY KEY (username, device_id)
        );
    ",
    },
];

pub const USERDATA_SCHEMA: Schema = Schema {
    version: 10,
    min_reader_version: 1,
    migrations: MIGRATIONS,
};

/// Entity type for rows in the `annotation` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemType {
    Song,
    Album,
    Artist,
}

impl ItemType {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemType::Song => "song",
            ItemType::Album => "album",
            ItemType::Artist => "artist",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "song" => Some(ItemType::Song),
            "album" => Some(ItemType::Album),
            "artist" => Some(ItemType::Artist),
            _ => None,
        }
    }
}

/// Per-user star, rating, play count, and last played timestamp for one library entity.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserAnnotation {
    pub item_id: String,
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i32,
    pub play_count: i64,
    pub last_played_utc: Option<String>,
}

/// An annotation column a list leads its sort with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnColumn {
    Rating,
    PlayCount,
    LastPlayed,
    Starred,
}

impl AnnColumn {
    /// The `annotation` column; `octo_ann` reads the same name.
    pub fn column(self) -> &'static str {
        match self {
            AnnColumn::Rating => "rating",
            AnnColumn::PlayCount => "play_count",
            AnnColumn::LastPlayed => "last_played_utc",
            AnnColumn::Starred => "starred",
        }
    }

    /// The index the walk reads the column through.
    pub fn index(self) -> &'static str {
        match self {
            AnnColumn::Rating => "idx_annotation_rating",
            AnnColumn::PlayCount => "idx_annotation_play_count",
            AnnColumn::LastPlayed => "idx_annotation_last_played",
            AnnColumn::Starred => "idx_annotation_starred",
        }
    }

    /// The rows that count as annotated for the column; every other item reads as 0, or as
    /// never for a time.
    fn annotated(self) -> &'static str {
        match self {
            AnnColumn::Rating => "rating > 0",
            AnnColumn::PlayCount => "play_count > 0",
            AnnColumn::LastPlayed => "last_played_utc IS NOT NULL AND last_played_utc <> ''",
            AnnColumn::Starred => "starred = 1",
        }
    }
}

/// One annotation value: a number, or the text of a time.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnnValue {
    Int(i64),
    Text(String),
}

impl rusqlite::ToSql for AnnValue {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        Ok(match self {
            AnnValue::Int(number) => rusqlite::types::ToSqlOutput::from(*number),
            AnnValue::Text(text) => rusqlite::types::ToSqlOutput::from(text.as_str()),
        })
    }
}

/// How many of one person's items hold one annotation value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnGroup {
    pub value: AnnValue,
    pub count: u64,
}

/// Persisted manual or smart playlist row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistRecord {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub rules_json: Option<String>,
    pub created_utc: String,
    pub updated_utc: String,
    pub song_ids: Vec<String>,
}

impl PlaylistRecord {
    pub fn is_smart(&self) -> bool {
        self.rules_json.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn parsed_rules(&self) -> Option<SmartPlaylistRules> {
        self.rules_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<SmartPlaylistRules>(raw).ok())
    }

    /// A smart playlist's rules in the widened shape (the first form reads into it too);
    /// `None` for a manual playlist.
    pub fn rules(&self) -> Option<Result<Rules, RuleError>> {
        self.rules_json
            .as_deref()
            .filter(|raw| !raw.trim().is_empty())
            .map(Rules::parse)
    }
}

/// Persisted per-user play queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayQueueRecord {
    pub username: String,
    pub current_id: Option<String>,
    pub current_index: Option<i64>,
    pub position_ms: i64,
    pub changed_by: String,
    pub changed_utc: String,
    pub song_ids: Vec<String>,
}

/// One `connect_place` row as read; its columns win over the same fields in `place_json`.
struct PlaceColumns {
    device_id: String,
    name: String,
    platform: String,
    session: i64,
    played_ms: i64,
    saved_ms: i64,
    position_ms: i64,
    place_json: String,
}

impl PlaceColumns {
    fn into_place(self) -> Option<StoredPlace> {
        let mut place: StoredPlace = serde_json::from_str(&self.place_json).ok()?;
        place.base_device_id = self.device_id;
        place.name = self.name;
        place.platform = self.platform;
        place.session = self.session;
        place.played_ms = self.played_ms;
        place.saved_ms = self.saved_ms;
        place.position_ms = u64::try_from(self.position_ms).unwrap_or(0);
        Some(place)
    }
}

/// Persisted per-user bookmark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookmarkRecord {
    pub username: String,
    pub song_id: String,
    pub position_ms: i64,
    pub comment: String,
    pub created_utc: String,
    pub updated_utc: String,
}

/// Persisted public share record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareRecord {
    pub id: String,
    pub owner: String,
    pub description: String,
    pub entry_ids: Vec<String>,
    pub expires_utc: Option<String>,
    pub visit_count: i64,
    pub created_utc: String,
    pub updated_utc: String,
    pub downloadable: bool,
    /// When somebody last opened the link.
    pub last_visited_utc: Option<String>,
}

impl ShareRecord {
    pub fn is_expired_at(&self, now: DateTime<Utc>) -> bool {
        let Some(raw) = self.expires_utc.as_deref() else {
            return false;
        };
        DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&Utc) <= now)
            .unwrap_or(false)
    }
}

/// Persisted internet radio station record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InternetRadioRecord {
    pub id: String,
    pub name: String,
    pub stream_url: String,
    pub homepage_url: String,
    pub created_utc: String,
    pub updated_utc: String,
    #[serde(skip)]
    pub picture: Option<Shown>,
}

/// Persisted per-player bitrate and format ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerCapRecord {
    pub username: String,
    pub client_name: String,
    pub max_bit_rate: i32,
    pub format: String,
    pub updated_utc: String,
}

/// Patch fields for `updatePlaylist`.
#[derive(Debug, Clone, Default)]
pub struct UpdatePlaylistPatch {
    pub name: Option<String>,
    pub comment: Option<String>,
    pub public: Option<bool>,
    pub add_song_ids: Vec<String>,
    pub remove_indexes: Vec<usize>,
}

/// What one person's cached annotations were read at: the process, the count of changes that
/// touched everyone, and this person's own count. Equal versions mean equal annotation rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnnotationVersion {
    pub boot: u64,
    pub all: u64,
    pub user: u64,
}

/// What a read that uses playlists was made at: the process and the count of playlist writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PlaylistVersion {
    pub boot: u64,
    pub count: u64,
}

/// A playlist as every-owner lists show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub id: String,
    pub owner: String,
    pub name: String,
    pub comment: String,
    pub public: bool,
    pub smart: bool,
    pub song_count: i64,
    pub updated_utc: String,
}

/// Change counts kept in memory for the life of the process.
struct Versions {
    boot: u64,
    all: AtomicU64,
    playlists: AtomicU64,
    users: Mutex<HashMap<String, u64>>,
}

impl Versions {
    fn new() -> Versions {
        Versions {
            boot: rand::random::<u64>(),
            all: AtomicU64::new(0),
            playlists: AtomicU64::new(0),
            users: Mutex::new(HashMap::new()),
        }
    }

    /// The key a person's count is kept under: the `annotation.username` collation (`NOCASE`
    /// folds ASCII only).
    fn key(username: &str) -> String {
        username.trim().to_ascii_lowercase()
    }

    fn bump_user(&self, username: &str) {
        *self.users.lock().entry(Self::key(username)).or_insert(0) += 1;
    }

    fn remove_user(&self, username: &str) {
        self.users.lock().remove(&Self::key(username));
    }
}

/// Bumps when dropped, so the bump lands after the write the function made.
struct AfterWrite<'a> {
    versions: &'a Versions,
    user: Option<String>,
    everyone: bool,
    playlists: bool,
}

impl Drop for AfterWrite<'_> {
    fn drop(&mut self) {
        if let Some(user) = &self.user {
            self.versions.bump_user(user);
        }
        if self.everyone {
            self.versions.all.fetch_add(1, Ordering::SeqCst);
        }
        if self.playlists {
            self.versions.playlists.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Lazy `octo_store::Store` handle for `<config_dir>/userdata.db`.
pub struct UserDataStore {
    db_path: PathBuf,
    live: RwLock<Option<Store>>,
    open_lock: Mutex<()>,
    versions: Versions,
}

impl UserDataStore {
    /// Creates a handle pointing at `<config_dir>/userdata.db`. Does not touch disk until
    /// [`Self::ensure_open`] or a write runs (zero extra files in clean Navidrome mode).
    pub fn new(config_dir: &Path) -> Self {
        Self {
            db_path: crate::services::config_folder::at(config_dir, USERDATA_DB),
            live: RwLock::new(None),
            open_lock: Mutex::new(()),
            versions: Versions::new(),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.db_path.clone()
    }

    /// The folder `userdata.db` is in, where the pictures of playlists and stations are too.
    pub fn data_dir(&self) -> PathBuf {
        self.db_path.parent().map(Path::to_path_buf).unwrap_or_default()
    }

    async fn drop_pictures(&self, kind: PictureOf, ids: Vec<String>) {
        let data = self.data_dir();
        let dropped = tokio::task::spawn_blocking(move || {
            for id in ids {
                if let Err(error) = kind.remove(&data, &id) {
                    tracing::warn!("The picture of {id} could not be deleted: {error}");
                }
            }
        });
        let _ = dropped.await;
    }

    /// Whose playlist `id` is and whether it is public; None when there is none.
    pub async fn playlist_owner(&self, id: &str) -> Result<Option<(String, bool)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let id = id.to_string();
        Ok(store
            .read(move |conn| {
                conn.query_row("SELECT owner, public FROM playlist WHERE id = ?1", [&id], |row| {
                    Ok((row.get(0)?, row.get::<_, i64>(1)? != 0))
                })
                .optional()
            })
            .await?)
    }

    /// Returns the live `octo_store::Store` if already opened (for `BackupRegistry`).
    pub fn live_store(&self) -> Option<Store> {
        self.live.read().clone()
    }

    /// Returns `true` if `userdata.db` is open in memory or already exists on disk.
    pub fn exists_or_open(&self) -> bool {
        self.live.read().is_some() || self.db_path.exists()
    }

    /// Opens `userdata.db` (creating parent directory and running migrations) and waits until
    /// the store is ready.
    pub async fn ensure_open(&self) -> Result<Store, UserDataError> {
        let store = {
            if let Some(existing) = self.live.read().clone() {
                existing
            } else {
                let _guard = self.open_lock.lock();
                if let Some(existing) = self.live.read().clone() {
                    existing
                } else {
                    if let Some(parent) = self.db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)?;
                    }
                    let opened = Store::open(&self.db_path, USERDATA_SCHEMA)?;
                    *self.live.write() = Some(opened.clone());
                    opened
                }
            }
        };
        store.opened().await?;
        Ok(store)
    }

    /// Cleanly closes `userdata.db` if it was opened.
    pub async fn close(&self) {
        let store = self.live.write().take();
        if let Some(store) = store {
            store.close().await;
        }
    }

    /// Number of usernames currently tracked in the in-memory annotation version table.
    pub fn tracked_annotation_users_len(&self) -> usize {
        self.versions.users.lock().len()
    }

    /// The version of `username`'s annotation rows.
    pub fn annotation_version(&self, username: &str) -> AnnotationVersion {
        AnnotationVersion {
            boot: self.versions.boot,
            all: self.versions.all.load(Ordering::SeqCst),
            user: self
                .versions
                .users
                .lock()
                .get(&Versions::key(username))
                .copied()
                .unwrap_or(0),
        }
    }

    /// The version of every playlist and playlist entry.
    pub fn playlist_version(&self) -> PlaylistVersion {
        PlaylistVersion {
            boot: self.versions.boot,
            count: self.versions.playlists.load(Ordering::SeqCst),
        }
    }

    /// Call after a write outside this store changed `username`'s annotation rows.
    pub fn annotation_changed(&self, username: &str) {
        self.versions.bump_user(username);
    }

    /// Call after a write outside this store changed annotation rows of people it did not name.
    pub fn annotations_changed_for_everyone(&self) {
        self.versions.all.fetch_add(1, Ordering::SeqCst);
    }

    /// Call after a write outside this store changed a playlist or its entries.
    pub fn playlists_changed(&self) {
        self.versions.playlists.fetch_add(1, Ordering::SeqCst);
    }

    fn after_user(&self, username: &str) -> AfterWrite<'_> {
        AfterWrite {
            versions: &self.versions,
            user: Some(username.to_string()),
            everyone: false,
            playlists: false,
        }
    }

    fn after_everyone(&self, playlists: bool) -> AfterWrite<'_> {
        AfterWrite {
            versions: &self.versions,
            user: None,
            everyone: true,
            playlists,
        }
    }

    fn after_playlists(&self) -> AfterWrite<'_> {
        AfterWrite {
            versions: &self.versions,
            user: None,
            everyone: false,
            playlists: true,
        }
    }

    /// Every annotation row of `username`, for a rules read's snapshot.
    pub async fn annotations_for_user(
        &self,
        username: &str,
    ) -> Result<Vec<(ItemType, UserAnnotation)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_type, item_id, starred, starred_utc, rating, play_count, last_played_utc
                     FROM annotation WHERE username = ?1",
                )?;
                let rows = stmt
                    .query_map([&username], |row| {
                        let kind = match row.get::<_, String>(0)?.as_str() {
                            "album" => ItemType::Album,
                            "artist" => ItemType::Artist,
                            _ => ItemType::Song,
                        };
                        Ok((
                            kind,
                            UserAnnotation {
                                item_id: row.get(1)?,
                                starred: row.get::<_, i64>(2)? != 0,
                                starred_utc: row.get(3)?,
                                rating: row.get(4)?,
                                play_count: row.get(5)?,
                                last_played_utc: row.get(6)?,
                            },
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows)
    }

    // -------------------------------------------------------------------------
    // Annotations: stars, ratings, play counts, scrobbles
    // -------------------------------------------------------------------------

    /// Sets or clears `starred` on one or more `(ItemType, canonical_id)` pairs for `username`.
    pub async fn set_starred(
        &self,
        username: &str,
        items: &[(ItemType, String)],
        starred: bool,
        now_utc: &str,
    ) -> Result<(), UserDataError> {
        let _changed = self.after_user(username);
        if items.is_empty() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let items: Vec<(String, String)> = items
            .iter()
            .map(|(t, id)| (t.as_str().to_string(), id.clone()))
            .collect();
        let starred_flag: i64 = if starred { 1 } else { 0 };
        let starred_ts = if starred { Some(now_utc.to_string()) } else { None };
        store
            .write(move |tx| {
                for (item_type, item_id) in items {
                    if starred_flag == 1 {
                        tx.execute(
                            "INSERT INTO annotation (username, item_type, item_id, starred, starred_utc)
                             VALUES (?1, ?2, ?3, 1, ?4)
                             ON CONFLICT(username, item_type, item_id) DO UPDATE SET
                                 starred = 1,
                                 starred_utc = COALESCE(annotation.starred_utc, excluded.starred_utc)",
                            params![username, item_type, item_id, starred_ts],
                        )?;
                    } else {
                        tx.execute(
                            "UPDATE annotation
                             SET starred = 0, starred_utc = NULL
                             WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
                            params![username, item_type, item_id],
                        )?;
                    }
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Sets rating (`0..=5`, where `0` clears rating) for one `(ItemType, canonical_id)`.
    pub async fn set_rating(
        &self,
        username: &str,
        item_type: ItemType,
        item_id: &str,
        rating: i32,
    ) -> Result<(), UserDataError> {
        let _changed = self.after_user(username);
        if !(0..=5).contains(&rating) {
            return Err(UserDataError::InvalidInput(
                "Rating must be between 0 and 5.".to_string(),
            ));
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let item_type_str = item_type.as_str().to_string();
        let item_id = item_id.to_string();
        let rated_utc = format_utc(Utc::now());
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO annotation (username, item_type, item_id, rating, rated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(username, item_type, item_id) DO UPDATE SET
                         rating = excluded.rating,
                         rated_utc = excluded.rated_utc",
                    params![username, item_type_str, item_id, rating, rated_utc],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// When `username` gave each rating they gave, as `(item type, item id, time)`.
    pub async fn rated_times_for_user(
        &self,
        username: &str,
    ) -> Result<Vec<(ItemType, String, String)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        Ok(store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_type, item_id, rated_utc FROM annotation
                     WHERE username = ?1 AND rated_utc IS NOT NULL",
                )?;
                let rows = stmt.query_map([&username], |row| {
                    let kind = match row.get::<_, String>(0)?.as_str() {
                        "album" => ItemType::Album,
                        "artist" => ItemType::Artist,
                        _ => ItemType::Song,
                    };
                    Ok((kind, row.get(1)?, row.get(2)?))
                })?;
                rows.collect()
            })
            .await?)
    }

    /// Every rated song's average rating over everyone who rated it, in hundredths (Navidrome's
    /// `average_rating`, rounded to two decimals).
    pub async fn average_song_ratings(&self) -> Result<HashMap<String, i64>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(HashMap::new());
        }
        let store = self.ensure_open().await?;
        Ok(store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_id, CAST(round(avg(rating) * 100) AS INTEGER) FROM annotation
                     WHERE item_type = 'song' AND rating > 0 GROUP BY item_id",
                )?;
                let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
                rows.collect()
            })
            .await?)
    }

    /// Records a completed scrobble: increments `play_count` and sets `last_played_utc` on the
    /// song, rolls up onto its album and artist (when non-empty), and appends `scrobble_history`.
    pub async fn record_scrobble(
        &self,
        username: &str,
        song_id: &str,
        album_id: Option<&str>,
        artist_ids: &[String],
        played_utc: &str,
    ) -> Result<(), UserDataError> {
        let _changed = self.after_user(username);
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let song_id = song_id.to_string();
        let album_id = album_id.filter(|s| !s.is_empty()).map(str::to_string);
        let artist_ids: BTreeSet<String> = artist_ids.iter().filter(|s| !s.is_empty()).cloned().collect();
        let played_utc = stored_utc(played_utc).unwrap_or_else(|| format_utc(Utc::now()));
        store
            .write(move |tx| {
                bump_play_count(tx, &username, "song", &song_id, &played_utc)?;
                if let Some(aid) = album_id.as_deref() {
                    bump_play_count(tx, &username, "album", aid, &played_utc)?;
                }
                for rid in &artist_ids {
                    bump_play_count(tx, &username, "artist", rid, &played_utc)?;
                }
                tx.execute(
                    "INSERT INTO scrobble_history (username, song_id, played_utc)
                     VALUES (?1, ?2, ?3)",
                    params![username, song_id, played_utc],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Atomically upserts one or more song annotations (`starred`, `starred_utc`, `rating`,
    /// `play_count`, `last_played_utc`) in a single SQLite transaction without touching
    /// `scrobble_history` or resetting `play_count`.
    pub async fn upsert_annotations_batch(
        &self,
        username: &str,
        item_type: ItemType,
        annotations: &[UserAnnotation],
    ) -> Result<usize, UserDataError> {
        let _changed = self.after_user(username);
        if annotations.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let item_type_str = item_type.as_str().to_string();
        let batch = annotations.to_vec();
        let written = store
            .write(move |tx| {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO annotation (
                         username, item_type, item_id, starred, starred_utc,
                         rating, play_count, last_played_utc
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(username, item_type, item_id) DO UPDATE SET
                         starred = excluded.starred,
                         starred_utc = excluded.starred_utc,
                         rating = excluded.rating,
                         play_count = excluded.play_count,
                         last_played_utc = excluded.last_played_utc",
                )?;
                for ann in &batch {
                    stmt.execute(params![
                        username,
                        item_type_str,
                        ann.item_id,
                        if ann.starred { 1i64 } else { 0i64 },
                        ann.starred_utc.as_deref().and_then(stored_utc),
                        ann.rating.clamp(0, 5),
                        ann.play_count.max(0),
                        ann.last_played_utc.as_deref().and_then(stored_utc),
                    ])?;
                }
                Ok(batch.len())
            })
            .await?;
        Ok(written)
    }

    /// The values `username` gave `column` on items of `item_type`, with how many items hold
    /// each, in sort order from the column's index. `after` starts past a value; `inclusive`
    /// keeps that value itself. Only annotated rows count.
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is one part of the walk step it reads"
    )]
    pub async fn annotation_groups(
        &self,
        username: &str,
        item_type: ItemType,
        column: AnnColumn,
        desc: bool,
        after: Option<&AnnValue>,
        inclusive: bool,
        limit: usize,
    ) -> Result<Vec<AnnGroup>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let sql = annotation_groups_sql(column, desc, after.map(|_| inclusive));
        let username = username.trim().to_string();
        let item_type = item_type.as_str().to_string();
        let after = after.cloned();
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let groups = store
            .read(move |conn| {
                let mut stmt = conn.prepare_cached(&sql)?;
                let rows = match &after {
                    Some(after) => stmt
                        .query_map(params![username, item_type, after, limit], read_ann_group)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                    None => stmt
                        .query_map(params![username, item_type, limit], read_ann_group)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                };
                Ok(rows)
            })
            .await?;
        Ok(groups)
    }

    /// Every item of `item_type` that `username` gave a `column` value from `first` to
    /// `last` (either order), as `(value, item id)` in index order.
    pub async fn annotation_ids(
        &self,
        username: &str,
        item_type: ItemType,
        column: AnnColumn,
        first: &AnnValue,
        last: &AnnValue,
    ) -> Result<Vec<(AnnValue, String)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let sql = annotation_ids_sql(column);
        let username = username.trim().to_string();
        let item_type = item_type.as_str().to_string();
        let (low, high) = if first <= last {
            (first.clone(), last.clone())
        } else {
            (last.clone(), first.clone())
        };
        let ids = store
            .read(move |conn| {
                let mut stmt = conn.prepare_cached(&sql)?;
                let rows = stmt
                    .query_map(params![username, item_type, low, high], |row| {
                        Ok((read_ann_value(row, 0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(ids)
    }

    /// The ids of `item_type` items that `username` gave `column` the value `value`, by id
    /// (descending when `desc`), after `after_id`, at most `limit`.
    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is one part of the walk step it reads"
    )]
    pub async fn annotation_group_ids(
        &self,
        username: &str,
        item_type: ItemType,
        column: AnnColumn,
        value: &AnnValue,
        after_id: Option<&str>,
        desc: bool,
        limit: usize,
    ) -> Result<Vec<String>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let sql = annotation_group_ids_sql(column, desc, after_id.is_some());
        let username = username.trim().to_string();
        let item_type = item_type.as_str().to_string();
        let value = value.clone();
        let after_id = after_id.map(str::to_string);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let ids = store
            .read(move |conn| {
                let mut stmt = conn.prepare_cached(&sql)?;
                let read = |row: &rusqlite::Row<'_>| row.get::<_, String>(0);
                let rows = match &after_id {
                    Some(after_id) => stmt
                        .query_map(params![username, item_type, value, after_id, limit], read)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                    None => stmt
                        .query_map(params![username, item_type, value, limit], read)?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                };
                Ok(rows)
            })
            .await?;
        Ok(ids)
    }

    /// A manual playlist's songs in order, each outside entry read as the library song it is
    /// bound to. `None` when there is no such playlist or it is a smart one.
    pub async fn playlist_song_ids_bound(&self, id: &str) -> Result<Option<Vec<String>>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let found = store
            .read(move |conn| {
                let rules: Option<Option<String>> = conn
                    .query_row("SELECT rules_json FROM playlist WHERE id = ?1", [&id], |row| {
                        row.get(0)
                    })
                    .optional()?;
                let Some(rules) = rules else {
                    return Ok(None);
                };
                if rules.as_deref().is_some_and(|raw| !raw.trim().is_empty()) {
                    return Ok(None);
                }
                let mut stmt = conn.prepare_cached(BOUND_PLAYLIST_SQL)?;
                let ids = stmt
                    .query_map([&id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(Some(ids))
            })
            .await?;
        Ok(found)
    }

    /// Loads all annotations for `(username, item_type)` as a map keyed by `item_id`.
    pub async fn annotations_map(
        &self,
        username: &str,
        item_type: ItemType,
    ) -> Result<HashMap<String, UserAnnotation>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(HashMap::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let item_type_str = item_type.as_str().to_string();
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                     FROM annotation
                     WHERE username = ?1 AND item_type = ?2",
                )?;
                let mut map = HashMap::new();
                let mut q = stmt.query(params![username, item_type_str])?;
                while let Some(row) = q.next()? {
                    let ann = read_annotation_row(row)?;
                    map.insert(ann.item_id.clone(), ann);
                }
                Ok(map)
            })
            .await?;
        Ok(rows)
    }

    /// Loads one annotation for `(username, item_type, item_id)`.
    pub async fn get_annotation(
        &self,
        username: &str,
        item_type: ItemType,
        item_id: &str,
    ) -> Result<Option<UserAnnotation>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let item_type_str = item_type.as_str().to_string();
        let item_id = item_id.to_string();
        let row = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                     FROM annotation
                     WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
                    params![username, item_type_str, item_id],
                    read_annotation_row,
                )
                .optional()
            })
            .await?;
        Ok(row)
    }

    /// Returns starred item IDs for `(username, item_type)` ordered by most recently starred first.
    pub async fn starred_ids(
        &self,
        username: &str,
        item_type: ItemType,
    ) -> Result<Vec<UserAnnotation>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let item_type_str = item_type.as_str().to_string();
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                     FROM annotation
                     WHERE username = ?1 AND item_type = ?2 AND starred = 1
                     ORDER BY COALESCE(starred_utc, '') DESC, item_id ASC",
                )?;
                let list = stmt
                    .query_map(params![username, item_type_str], read_annotation_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    /// Returns album annotations sorted for `getAlbumList` / `getAlbumList2` user sort modes:
    /// `"starred"`, `"frequent"`, `"recent"`, or `"highest"`.
    pub async fn ranked_album_annotations(
        &self,
        username: &str,
        mode: &str,
    ) -> Result<Vec<UserAnnotation>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let sql = match mode {
            "starred" => {
                "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                 FROM annotation
                 WHERE username = ?1 AND item_type = 'album' AND starred = 1
                 ORDER BY COALESCE(starred_utc, '') DESC, item_id ASC"
            }
            "frequent" => {
                "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                 FROM annotation
                 WHERE username = ?1 AND item_type = 'album' AND play_count > 0
                 ORDER BY play_count DESC, COALESCE(last_played_utc, '') DESC, item_id ASC"
            }
            "recent" => {
                "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                 FROM annotation
                 WHERE username = ?1 AND item_type = 'album' AND last_played_utc IS NOT NULL
                 ORDER BY last_played_utc DESC, item_id ASC"
            }
            "highest" => {
                "SELECT item_id, starred, starred_utc, rating, play_count, last_played_utc
                 FROM annotation
                 WHERE username = ?1 AND item_type = 'album' AND rating > 0
                 ORDER BY rating DESC, play_count DESC, item_id ASC"
            }
            _ => return Ok(Vec::new()),
        };
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(sql)?;
                let list = stmt
                    .query_map(params![username], read_annotation_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    /// Carries over album annotations whenever `library.db` records an `album_moved(from_id, to_id)`.
    /// Merges earlier `starred_utc`, higher `rating`, summed `play_count`, and later
    /// `last_played_utc` onto `to_id`, then removes the superseded `from_id` row.
    pub async fn carry_over_album_moved(&self, library_store: &Store) -> Result<usize, UserDataError> {
        let _changed = self.after_everyone(false);
        if !self.exists_or_open() {
            return Ok(0);
        }
        let raw_moves: Vec<(String, String)> = library_store
            .read(|conn| {
                let mut stmt =
                    conn.prepare("SELECT from_id, to_id FROM album_moved ORDER BY at_utc ASC, rowid ASC")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        if raw_moves.is_empty() {
            return Ok(0);
        }
        let mut forward: HashMap<String, String> = HashMap::new();
        for (from_id, to_id) in raw_moves {
            if from_id != to_id {
                forward.insert(from_id, to_id);
            }
        }
        let mut resolved: Vec<(String, String)> = Vec::new();
        for from_id in forward.keys() {
            let mut cur = from_id.as_str();
            let mut visited = HashSet::new();
            visited.insert(cur);
            while let Some(next) = forward.get(cur) {
                if !visited.insert(next.as_str()) {
                    break;
                }
                cur = next.as_str();
            }
            if cur != from_id.as_str() {
                resolved.push((from_id.clone(), cur.to_string()));
            }
        }
        if resolved.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let merged = store
            .write(move |tx| {
                let mut count = 0usize;
                for (from_id, to_id) in resolved {
                    let mut stmt = tx.prepare(
                        "SELECT username, starred, starred_utc, rating, play_count, last_played_utc, rated_utc
                         FROM annotation
                         WHERE item_type = 'album' AND item_id = ?1",
                    )?;
                    let rows: Vec<(String, AnnotationCells)> = stmt
                        .query_map([&from_id], |r| Ok((r.get(0)?, AnnotationCells::read(r, 1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    drop(stmt);

                    for (user, from) in rows {
                        let joined = match AnnotationCells::of(tx, &user, "album", &to_id)? {
                            Some(to) => AnnotationCells {
                                play_count: from.play_count.saturating_add(to.play_count),
                                ..from.joined(to)
                            },
                            None => from,
                        };
                        joined.put(tx, &user, "album", &to_id)?;
                        tx.execute(
                            "DELETE FROM annotation
                             WHERE username = ?1 AND item_type = 'album' AND item_id = ?2",
                            params![&user, &from_id],
                        )?;
                        count += 1;
                    }
                }
                Ok(count)
            })
            .await?;
        Ok(merged)
    }

    // -------------------------------------------------------------------------
    // Playlists (manual & smart)
    // -------------------------------------------------------------------------

    /// Lists playlists visible to `username` (own playlists + public playlists). If `is_admin`
    /// and `target_username` is passed, filters to that owner (plus public).
    pub async fn list_visible_playlists(
        &self,
        username: &str,
        filter_owner: Option<&str>,
    ) -> Result<Vec<PlaylistRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let filter_owner = filter_owner.map(|s| s.trim().to_string());
        let list = store
            .read(move |conn| {
                let mut rows = Vec::new();
                if let Some(owner) = filter_owner {
                    let mut stmt = conn.prepare(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist
                         WHERE owner = ?1 OR public = 1
                         ORDER BY LOWER(name) ASC, id ASC",
                    )?;
                    let mut q = stmt.query(params![owner])?;
                    while let Some(r) = q.next()? {
                        rows.push(read_playlist_base(r)?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist
                         WHERE owner = ?1 OR public = 1
                         ORDER BY LOWER(name) ASC, id ASC",
                    )?;
                    let mut q = stmt.query(params![username])?;
                    while let Some(r) = q.next()? {
                        rows.push(read_playlist_base(r)?);
                    }
                }
                for pl in &mut rows {
                    if !pl.is_smart() {
                        pl.song_ids = load_playlist_track_ids(conn, &pl.id)?;
                    }
                }
                Ok(rows)
            })
            .await?;
        Ok(list)
    }

    /// Lists all smart playlists (admin API).
    pub async fn list_smart_playlists(&self) -> Result<Vec<PlaylistRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let list = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                     FROM playlist
                     WHERE rules_json IS NOT NULL AND TRIM(rules_json) != ''
                     ORDER BY LOWER(name) ASC, id ASC",
                )?;
                let rows = stmt
                    .query_map([], read_playlist_base)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(list)
    }

    /// Every playlist of every owner, with its owner, smart flag and entry count.
    pub async fn list_all_playlists(&self) -> Result<Vec<PlaylistSummary>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let list = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT p.id, p.owner, p.name, p.comment, p.public,
                            p.rules_json IS NOT NULL AND TRIM(p.rules_json) != '',
                            (SELECT count(*) FROM playlist_track t WHERE t.playlist_id = p.id),
                            p.updated_utc
                     FROM playlist p
                     ORDER BY p.owner COLLATE NOCASE, LOWER(p.name), p.id",
                )?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(PlaylistSummary {
                            id: row.get(0)?,
                            owner: row.get(1)?,
                            name: row.get(2)?,
                            comment: row.get(3)?,
                            public: row.get::<_, i64>(4)? != 0,
                            smart: row.get::<_, i64>(5)? != 0,
                            song_count: row.get(6)?,
                            updated_utc: row.get(7)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(list)
    }

    /// A new, empty, private manual playlist owned by `owner`.
    pub async fn create_playlist_for(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        self.create_manual_playlist(owner, name, comment, false, Vec::new(), now_utc)
            .await
    }

    /// Gives a playlist to `owner`. False when there is no such playlist.
    pub async fn set_playlist_owner(
        &self,
        id: &str,
        owner: &str,
        now_utc: &str,
    ) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let (id, owner, now) = (id.to_string(), owner.trim().to_string(), now_utc.to_string());
        let changed = store
            .write(move |tx| {
                Ok(tx.execute(
                    "UPDATE playlist SET owner = ?2, updated_utc = ?3 WHERE id = ?1",
                    params![id, owner, now],
                )? > 0)
            })
            .await?;
        Ok(changed)
    }

    /// A playlist's song ids in order, or None when there is no such playlist.
    pub async fn playlist_entries(&self, id: &str) -> Result<Option<Vec<String>>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let found = store
            .read(move |conn| {
                let known = conn
                    .query_row("SELECT 1 FROM playlist WHERE id = ?1", [&id], |_| Ok(()))
                    .optional()?
                    .is_some();
                if !known {
                    return Ok(None);
                }
                Ok(Some(load_playlist_track_ids(conn, &id)?))
            })
            .await?;
        Ok(found)
    }

    /// Adds songs at the end of a manual playlist. False when there is no such manual playlist (a
    /// smart playlist's songs come from its rules and are never added by hand).
    pub async fn append_playlist_tracks(
        &self,
        id: &str,
        song_ids: Vec<String>,
        now_utc: &str,
    ) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let (id, now) = (id.to_string(), now_utc.to_string());
        let changed = store
            .write(move |tx| {
                let Some(next) = tx
                    .query_row(
                        "SELECT (SELECT coalesce(max(position) + 1, 0) FROM playlist_track WHERE playlist_id = ?1)
                         FROM playlist
                         WHERE id = ?1 AND (rules_json IS NULL OR TRIM(rules_json) = '')",
                        [&id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                else {
                    return Ok(false);
                };
                for (offset, song_id) in song_ids.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![id, next + offset as i64, song_id, now],
                    )?;
                }
                tx.execute("UPDATE playlist SET updated_utc = ?2 WHERE id = ?1", params![id, now])?;
                Ok(true)
            })
            .await?;
        Ok(changed)
    }

    /// Removes the entries at `positions` (0-based) in one write and closes the gaps. False when
    /// there is no such playlist or a position is past its end (then nothing changes).
    pub async fn remove_playlist_positions(
        &self,
        id: &str,
        positions: &[usize],
        now_utc: &str,
    ) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let (id, now) = (id.to_string(), now_utc.to_string());
        let drop: std::collections::BTreeSet<usize> = positions.iter().copied().collect();
        let changed = store
            .write(move |tx| {
                let Some(mut entries) = playlist_rows(tx, &id)? else {
                    return Ok(false);
                };
                if drop.iter().any(|position| *position >= entries.len()) {
                    return Ok(false);
                }
                let mut index = 0usize;
                entries.retain(|_| {
                    let keep = !drop.contains(&index);
                    index += 1;
                    keep
                });
                rewrite_playlist_rows(tx, &id, &entries, &now)?;
                Ok(true)
            })
            .await?;
        Ok(changed)
    }

    /// Moves the entry at `from` so it sits before the entry now at `before` (both 0-based;
    /// `before` equal to the length moves it to the end), every entry between shifting by one.
    pub async fn move_playlist_track(
        &self,
        id: &str,
        from: usize,
        before: usize,
        now_utc: &str,
    ) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let (id, now) = (id.to_string(), now_utc.to_string());
        let changed = store
            .write(move |tx| {
                let Some(mut entries) = playlist_rows(tx, &id)? else {
                    return Ok(false);
                };
                if from >= entries.len() || before > entries.len() {
                    return Ok(false);
                }
                let moved = entries.remove(from);
                let at = if before > from { before - 1 } else { before };
                entries.insert(at, moved);
                rewrite_playlist_rows(tx, &id, &entries, &now)?;
                Ok(true)
            })
            .await?;
        Ok(changed)
    }

    /// Sets a playlist's comment. False when there is no such playlist.
    pub async fn set_playlist_comment(
        &self,
        id: &str,
        comment: &str,
        now_utc: &str,
    ) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let (id, comment, now) = (id.to_string(), comment.to_string(), now_utc.to_string());
        let changed = store
            .write(move |tx| {
                Ok(tx.execute(
                    "UPDATE playlist SET comment = ?2, updated_utc = ?3 WHERE id = ?1",
                    params![id, comment, now],
                )? > 0)
            })
            .await?;
        Ok(changed)
    }

    /// Deletes a playlist whoever owns it (Octo's own workers). False when there was none.
    pub async fn delete_playlist_any(&self, id: &str) -> Result<bool, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let gone = id.to_string();
        let id = gone.clone();
        let changed = store
            .write(move |tx| Ok(tx.execute("DELETE FROM playlist WHERE id = ?1", [&id])? > 0))
            .await?;
        if changed {
            self.drop_pictures(PictureOf::Playlist, vec![gone]).await;
        }
        Ok(changed)
    }

    /// Loads one playlist by ID (with track IDs for manual playlists).
    pub async fn get_playlist(&self, id: &str) -> Result<Option<PlaylistRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let found = store
            .read(move |conn| {
                let pl = conn
                    .query_row(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist WHERE id = ?1",
                        [&id],
                        read_playlist_base,
                    )
                    .optional()?;
                match pl {
                    Some(mut pl) => {
                        if !pl.is_smart() {
                            pl.song_ids = load_playlist_track_ids(conn, &pl.id)?;
                        }
                        Ok(Some(pl))
                    }
                    None => Ok(None),
                }
            })
            .await?;
        Ok(found)
    }

    /// Distinct owners of manual public playlists (`public = 1 AND rules_json IS NULL`) that
    /// contain any ID in `candidate_ids`, either directly via `playlist_track.song_id` or through
    /// an `external_track` whose `bound_song_id` matches.
    pub async fn public_playlist_owners_for_songs(
        &self,
        candidate_ids: &[String],
    ) -> Result<Vec<String>, UserDataError> {
        let ids: Vec<String> = candidate_ids
            .iter()
            .map(|id| id.trim())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect();
        if ids.is_empty() || !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let json_ids = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
        let owners = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT DISTINCT p.owner
                     FROM playlist_track pt
                     JOIN playlist p ON p.id = pt.playlist_id
                     WHERE p.public = 1 AND p.rules_json IS NULL
                       AND pt.song_id IN (SELECT value FROM json_each(?1))
                     UNION
                     SELECT DISTINCT p.owner
                     FROM external_track et
                     JOIN playlist_track pt ON pt.song_id = et.ext_id
                     JOIN playlist p ON p.id = pt.playlist_id
                     WHERE p.public = 1 AND p.rules_json IS NULL
                       AND et.bound_song_id IN (SELECT value FROM json_each(?1))",
                )?;
                let rows = stmt
                    .query_map([&json_ids], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(owners)
    }

    /// Whether any ID in `candidate_ids` appears on at least one manual public playlist
    /// (`public = 1 AND rules_json IS NULL`), either directly via `playlist_track.song_id` or
    /// through an `external_track` whose `bound_song_id` matches.
    pub async fn song_on_public_playlist(&self, candidate_ids: &[String]) -> Result<bool, UserDataError> {
        Ok(!self
            .public_playlist_owners_for_songs(candidate_ids)
            .await?
            .is_empty())
    }

    /// Creates a new manual playlist with optional initial `song_ids`.
    pub async fn create_manual_playlist(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        song_ids: Vec<String>,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(UserDataError::InvalidInput(
                "Playlist name cannot be empty.".to_string(),
            ));
        }
        let store = self.ensure_open().await?;
        let id = generate_id("pl");
        let owner = owner.trim().to_string();
        let name = trimmed.to_string();
        let comment = comment.to_string();
        let now = now_utc.to_string();
        let pub_flag: i64 = if public { 1 } else { 0 };
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)",
                    params![id, owner, name, comment, pub_flag, now, now],
                )?;
                for (pos, sid) in song_ids.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![id, pos as i64, sid, now],
                    )?;
                }
                Ok(PlaylistRecord {
                    id,
                    owner,
                    name,
                    comment,
                    public,
                    rules_json: None,
                    created_utc: now.clone(),
                    updated_utc: now,
                    song_ids,
                })
            })
            .await?;
        Ok(rec)
    }

    /// Replaces the track list of an existing manual playlist (`createPlaylist?playlistId=...`).
    pub async fn replace_manual_playlist_tracks(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        new_name: Option<String>,
        song_ids: Vec<String>,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let caller = caller.trim().to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let Some(mut pl) = tx
                    .query_row(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist WHERE id = ?1",
                        [&id],
                        read_playlist_base,
                    )
                    .optional()?
                else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !is_admin && !pl.owner.eq_ignore_ascii_case(&caller) {
                    return Ok(Err(UserDataError::Forbidden));
                }
                if pl.is_smart() {
                    return Ok(Err(UserDataError::SmartPlaylistImmutable));
                }
                if crate::services::playlist_files::store::synced_from_file(tx, &id)? {
                    return Ok(Err(crate::services::playlist_files::store::synced_refusal()));
                }
                if let Some(n) = new_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
                    pl.name = n;
                }
                tx.execute(
                    "UPDATE playlist SET name = ?1, updated_utc = ?2 WHERE id = ?3",
                    params![pl.name, now, id],
                )?;
                tx.execute("DELETE FROM playlist_track WHERE playlist_id = ?1", [&id])?;
                for (pos, sid) in song_ids.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![id, pos as i64, sid, now],
                    )?;
                }
                pl.updated_utc = now;
                pl.song_ids = song_ids;
                Ok(Ok(pl))
            })
            .await;
        flatten_write_result(outcome)
    }

    /// Updates a manual playlist's metadata and/or tracks (`updatePlaylist`).
    /// Refuses manual track mutation on smart playlists.
    pub async fn update_playlist(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        patch: UpdatePlaylistPatch,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let caller = caller.trim().to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let Some(mut pl) = tx
                    .query_row(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist WHERE id = ?1",
                        [&id],
                        read_playlist_base,
                    )
                    .optional()?
                else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !is_admin && !pl.owner.eq_ignore_ascii_case(&caller) {
                    return Ok(Err(UserDataError::Forbidden));
                }
                let mutates_tracks = !patch.add_song_ids.is_empty() || !patch.remove_indexes.is_empty();
                if pl.is_smart() && mutates_tracks {
                    return Ok(Err(UserDataError::SmartPlaylistImmutable));
                }
                if mutates_tracks && crate::services::playlist_files::store::synced_from_file(tx, &id)? {
                    return Ok(Err(crate::services::playlist_files::store::synced_refusal()));
                }
                if let Some(name) = patch.name {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        pl.name = trimmed.to_string();
                    }
                }
                if let Some(comment) = patch.comment {
                    pl.comment = comment;
                }
                if let Some(public) = patch.public {
                    pl.public = public;
                }
                tx.execute(
                    "UPDATE playlist
                     SET name = ?1, comment = ?2, public = ?3, updated_utc = ?4
                     WHERE id = ?5",
                    params![pl.name, pl.comment, if pl.public { 1i64 } else { 0i64 }, now, id],
                )?;
                if !pl.is_smart() {
                    let mut tracks = load_playlist_track_ids(tx, &id)?;
                    if !patch.remove_indexes.is_empty() {
                        let remove_set: HashSet<usize> = patch.remove_indexes.into_iter().collect();
                        let mut kept = Vec::with_capacity(tracks.len());
                        for (idx, sid) in tracks.into_iter().enumerate() {
                            if !remove_set.contains(&idx) {
                                kept.push(sid);
                            }
                        }
                        tracks = kept;
                    }
                    tracks.extend(patch.add_song_ids);
                    if mutates_tracks {
                        tx.execute("DELETE FROM playlist_track WHERE playlist_id = ?1", [&id])?;
                        for (pos, sid) in tracks.iter().enumerate() {
                            tx.execute(
                                "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc)
                                 VALUES (?1, ?2, ?3, ?4)",
                                params![id, pos as i64, sid, now],
                            )?;
                        }
                    }
                    pl.song_ids = tracks;
                }
                pl.updated_utc = now;
                Ok(Ok(pl))
            })
            .await;
        flatten_write_result(outcome)
    }

    /// Creates a new smart playlist backed by `rules`.
    pub async fn create_smart_playlist(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        rules: &SmartPlaylistRules,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(UserDataError::InvalidInput(
                "Smart playlist name cannot be empty.".to_string(),
            ));
        }
        validate_rules(rules)?;
        let rules_json = serde_json::to_string(rules)
            .map_err(|e| UserDataError::InvalidInput(format!("Invalid rules JSON: {e}")))?;
        let store = self.ensure_open().await?;
        let id = generate_id("sp");
        let owner = owner.trim().to_string();
        let name = trimmed.to_string();
        let comment = comment.to_string();
        let now = now_utc.to_string();
        let pub_flag: i64 = if public { 1 } else { 0 };
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![id, owner, name, comment, pub_flag, rules_json, now, now],
                )?;
                Ok(PlaylistRecord {
                    id,
                    owner,
                    name,
                    comment,
                    public,
                    rules_json: Some(rules_json),
                    created_utc: now.clone(),
                    updated_utc: now,
                    song_ids: Vec::new(),
                })
            })
            .await?;
        Ok(rec)
    }

    /// Updates an existing smart playlist (metadata and/or rules).
    pub async fn update_smart_playlist(
        &self,
        id: &str,
        name: Option<String>,
        comment: Option<String>,
        public: Option<bool>,
        rules: Option<SmartPlaylistRules>,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let serialized_rules = match rules {
            Some(ref r) => {
                validate_rules(r)?;
                Some(
                    serde_json::to_string(r)
                        .map_err(|e| UserDataError::InvalidInput(format!("Invalid rules JSON: {e}")))?,
                )
            }
            None => None,
        };
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let Some(mut pl) = tx
                    .query_row(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist WHERE id = ?1",
                        [&id],
                        read_playlist_base,
                    )
                    .optional()?
                else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !pl.is_smart() {
                    return Ok(Err(UserDataError::NotFound));
                }
                if let Some(n) = name {
                    let trimmed = n.trim();
                    if trimmed.is_empty() {
                        return Ok(Err(UserDataError::InvalidInput(
                            "Smart playlist name cannot be empty.".to_string(),
                        )));
                    }
                    pl.name = trimmed.to_string();
                }
                if let Some(c) = comment {
                    pl.comment = c;
                }
                if let Some(p) = public {
                    pl.public = p;
                }
                if let Some(rj) = serialized_rules {
                    pl.rules_json = Some(rj);
                }
                tx.execute(
                    "UPDATE playlist
                     SET name = ?1, comment = ?2, public = ?3, rules_json = ?4, updated_utc = ?5
                     WHERE id = ?6",
                    params![
                        pl.name,
                        pl.comment,
                        if pl.public { 1i64 } else { 0i64 },
                        pl.rules_json,
                        now,
                        id
                    ],
                )?;
                pl.updated_utc = now;
                Ok(Ok(pl))
            })
            .await;
        flatten_write_result(outcome)
    }

    /// Creates a smart playlist from widened rules, checked by the one checker and as a saved
    /// playlist's rules.
    pub async fn create_smart_playlist_rules(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        rules: &Rules,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(UserDataError::InvalidInput(
                "Smart playlist name cannot be empty.".to_string(),
            ));
        }
        let rules_json = saved_rules_json(rules)?;
        let store = self.ensure_open().await?;
        let id = generate_id("sp");
        let owner = owner.trim().to_string();
        let name = trimmed.to_string();
        let comment = comment.to_string();
        let now = now_utc.to_string();
        let pub_flag: i64 = if public { 1 } else { 0 };
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![id, owner, name, comment, pub_flag, rules_json, now, now],
                )?;
                Ok(PlaylistRecord {
                    id,
                    owner,
                    name,
                    comment,
                    public,
                    rules_json: Some(rules_json),
                    created_utc: now.clone(),
                    updated_utc: now,
                    song_ids: Vec::new(),
                })
            })
            .await?;
        Ok(rec)
    }

    /// Updates a smart playlist's name, comment, sharing and (when given) its widened rules.
    pub async fn update_smart_playlist_rules(
        &self,
        id: &str,
        name: Option<String>,
        comment: Option<String>,
        public: Option<bool>,
        rules: Option<&Rules>,
        now_utc: &str,
    ) -> Result<PlaylistRecord, UserDataError> {
        let _changed = self.after_playlists();
        let serialized_rules = match rules {
            Some(rules) => Some(saved_rules_json(rules)?),
            None => None,
        };
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let Some(mut pl) = tx
                    .query_row(
                        "SELECT id, owner, name, comment, public, rules_json, created_utc, updated_utc
                         FROM playlist WHERE id = ?1",
                        [&id],
                        read_playlist_base,
                    )
                    .optional()?
                else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !pl.is_smart() {
                    return Ok(Err(UserDataError::NotFound));
                }
                if let Some(n) = name {
                    let trimmed = n.trim();
                    if trimmed.is_empty() {
                        return Ok(Err(UserDataError::InvalidInput(
                            "Smart playlist name cannot be empty.".to_string(),
                        )));
                    }
                    pl.name = trimmed.to_string();
                }
                if let Some(c) = comment {
                    pl.comment = c;
                }
                if let Some(p) = public {
                    pl.public = p;
                }
                if let Some(rj) = serialized_rules {
                    pl.rules_json = Some(rj);
                }
                tx.execute(
                    "UPDATE playlist
                     SET name = ?1, comment = ?2, public = ?3, rules_json = ?4, updated_utc = ?5
                     WHERE id = ?6",
                    params![
                        pl.name,
                        pl.comment,
                        if pl.public { 1i64 } else { 0i64 },
                        pl.rules_json,
                        now,
                        id
                    ],
                )?;
                pl.updated_utc = now;
                Ok(Ok(pl))
            })
            .await;
        flatten_write_result(outcome)
    }

    /// Deletes a playlist if caller is the owner or an admin (else `UserDataError::Forbidden`).
    pub async fn delete_playlist(&self, id: &str, caller: &str, is_admin: bool) -> Result<(), UserDataError> {
        let _changed = self.after_playlists();
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let caller = caller.trim().to_string();
        let outcome = store
            .write(move |tx| {
                let owner: Option<String> = tx
                    .query_row("SELECT owner FROM playlist WHERE id = ?1", [&id], |r| r.get(0))
                    .optional()?;
                let Some(owner) = owner else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !is_admin && !owner.eq_ignore_ascii_case(&caller) {
                    return Ok(Err(UserDataError::Forbidden));
                }
                tx.execute("DELETE FROM playlist WHERE id = ?1", [&id])?;
                Ok(Ok(id))
            })
            .await;
        let gone = flatten_write_result(outcome)?;
        self.drop_pictures(PictureOf::Playlist, vec![gone]).await;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Play queues
    // -------------------------------------------------------------------------

    pub async fn get_play_queue(&self, username: &str) -> Result<Option<PlayQueueRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let found = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT username, current_id, current_index, position_ms, changed_by, changed_utc, song_ids_json
                     FROM play_queue WHERE username = ?1",
                    [&username],
                    |r| {
                        let ids_json: String = r.get(6)?;
                        let song_ids: Vec<String> = serde_json::from_str(&ids_json).unwrap_or_default();
                        Ok(PlayQueueRecord {
                            username: r.get(0)?,
                            current_id: r.get(1)?,
                            current_index: r.get(2)?,
                            position_ms: r.get(3)?,
                            changed_by: r.get(4)?,
                            changed_utc: r.get(5)?,
                            song_ids,
                        })
                    },
                )
                .optional()
            })
            .await?;
        Ok(found)
    }

    pub async fn save_play_queue(&self, record: PlayQueueRecord) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let ids_json = serde_json::to_string(&record.song_ids).unwrap_or_else(|_| "[]".to_string());
        store
            .write(move |tx| {
                if record.song_ids.is_empty() {
                    tx.execute("DELETE FROM play_queue WHERE username = ?1", [&record.username])?;
                } else {
                    tx.execute(
                        "INSERT INTO play_queue (
                            username, current_id, current_index, position_ms,
                            changed_by, changed_utc, song_ids_json
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(username) DO UPDATE SET
                             current_id = excluded.current_id,
                             current_index = excluded.current_index,
                             position_ms = excluded.position_ms,
                             changed_by = excluded.changed_by,
                             changed_utc = excluded.changed_utc,
                             song_ids_json = excluded.song_ids_json",
                        params![
                            record.username,
                            record.current_id,
                            record.current_index,
                            record.position_ms,
                            record.changed_by,
                            record.changed_utc,
                            ids_json
                        ],
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Applies one change to a person's Connect places. A place is written only over an older
    /// one, and a written place prunes the person to the newest eight played in the last 30
    /// days. With `follow_play_queue`, a written place whose song is the person's saved play
    /// queue's song also moves that queue's position, and nothing else of it.
    pub async fn apply_place(&self, op: &PlaceOp, follow_play_queue: bool) -> Result<(), UserDataError> {
        let place_json = match op {
            PlaceOp::Put { place, .. } => {
                serde_json::to_string(place).map_err(|error| UserDataError::Store(error.to_string()))?
            }
            _ => String::new(),
        };
        let store = self.ensure_open().await?;
        let op = op.clone();
        store
            .write(move |tx| {
                let moved = match &op {
                    PlaceOp::Put { username, place } => {
                        let written = tx.execute(
                            "INSERT INTO connect_place (
                                username, device_id, name, platform, session,
                                played_ms, saved_ms, position_ms, place_json
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                             ON CONFLICT(username, device_id) DO UPDATE SET
                                 name = excluded.name,
                                 platform = excluded.platform,
                                 session = excluded.session,
                                 played_ms = excluded.played_ms,
                                 saved_ms = excluded.saved_ms,
                                 position_ms = excluded.position_ms,
                                 place_json = excluded.place_json
                             WHERE excluded.saved_ms >= connect_place.saved_ms",
                            params![
                                username,
                                place.base_device_id,
                                place.name,
                                place.platform,
                                place.session,
                                place.played_ms,
                                place.saved_ms,
                                i64::try_from(place.position_ms).unwrap_or(i64::MAX),
                                place_json
                            ],
                        )?;
                        tx.execute(
                            "DELETE FROM connect_place WHERE username = ?1 AND (
                                 played_ms < ?2 OR device_id NOT IN (
                                     SELECT device_id FROM connect_place WHERE username = ?1
                                     ORDER BY played_ms DESC LIMIT ?3
                                 )
                             )",
                            params![username, place.saved_ms - PLACE_MAX_AGE_MS, PLACES_MAX as i64],
                        )?;
                        (written > 0).then(|| {
                            (
                                username.clone(),
                                place.current.track_id.clone(),
                                place.position_ms,
                            )
                        })
                    }
                    PlaceOp::Position {
                        username,
                        base_device_id,
                        track_id,
                        position_ms,
                        saved_ms,
                        played_ms,
                    } => {
                        let written = tx.execute(
                            "UPDATE connect_place SET position_ms = ?3, saved_ms = ?4, played_ms = ?5
                             WHERE username = ?1 AND device_id = ?2 AND saved_ms <= ?4",
                            params![
                                username,
                                base_device_id,
                                i64::try_from(*position_ms).unwrap_or(i64::MAX),
                                saved_ms,
                                played_ms
                            ],
                        )?;
                        (written > 0).then(|| (username.clone(), track_id.clone(), *position_ms))
                    }
                    PlaceOp::Delete {
                        username,
                        base_device_id,
                    } => {
                        tx.execute(
                            "DELETE FROM connect_place WHERE username = ?1 AND device_id = ?2",
                            params![username, base_device_id],
                        )?;
                        None
                    }
                    PlaceOp::Purge { username } => {
                        tx.execute("DELETE FROM connect_place WHERE username = ?1", [username])?;
                        None
                    }
                };
                if follow_play_queue && let Some((username, Some(track_id), position_ms)) = moved {
                    tx.execute(
                        "UPDATE play_queue SET position_ms = ?3 WHERE username = ?1 AND current_id = ?2",
                        params![username, track_id, i64::try_from(position_ms).unwrap_or(i64::MAX)],
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// A person's stored Connect places; none when `userdata.db` was never made.
    pub async fn places(&self, username: &str) -> Result<Vec<StoredPlace>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let rows = store
            .read(move |conn| {
                conn.prepare(
                    "SELECT device_id, name, platform, session, played_ms, saved_ms, position_ms, place_json
                     FROM connect_place WHERE username = ?1",
                )?
                .query_map([&username], |r| {
                    Ok(PlaceColumns {
                        device_id: r.get(0)?,
                        name: r.get(1)?,
                        platform: r.get(2)?,
                        session: r.get(3)?,
                        played_ms: r.get(4)?,
                        saved_ms: r.get(5)?,
                        position_ms: r.get(6)?,
                        place_json: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<PlaceColumns>>>()
            })
            .await?;
        Ok(rows.into_iter().filter_map(PlaceColumns::into_place).collect())
    }

    // -------------------------------------------------------------------------
    // Bookmarks
    // -------------------------------------------------------------------------

    pub async fn list_bookmarks(&self, username: &str) -> Result<Vec<BookmarkRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let list = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT username, song_id, position_ms, comment, created_utc, updated_utc
                     FROM bookmark
                     WHERE username = ?1
                     ORDER BY updated_utc DESC, song_id ASC",
                )?;
                let rows = stmt
                    .query_map([&username], |r| {
                        Ok(BookmarkRecord {
                            username: r.get(0)?,
                            song_id: r.get(1)?,
                            position_ms: r.get(2)?,
                            comment: r.get(3)?,
                            created_utc: r.get(4)?,
                            updated_utc: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        Ok(list)
    }

    pub async fn upsert_bookmark(
        &self,
        username: &str,
        song_id: &str,
        position_ms: i64,
        comment: &str,
        now_utc: &str,
    ) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let song_id = song_id.to_string();
        let comment = comment.to_string();
        let now = now_utc.to_string();
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO bookmark (username, song_id, position_ms, comment, created_utc, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                     ON CONFLICT(username, song_id) DO UPDATE SET
                         position_ms = excluded.position_ms,
                         comment = excluded.comment,
                         updated_utc = excluded.updated_utc",
                    params![username, song_id, position_ms.max(0), comment, now],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn delete_bookmark(&self, username: &str, song_id: &str) -> Result<(), UserDataError> {
        if !self.exists_or_open() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let song_id = song_id.to_string();
        store
            .write(move |tx| {
                tx.execute(
                    "DELETE FROM bookmark WHERE username = ?1 AND song_id = ?2",
                    params![username, song_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Shares
    // -------------------------------------------------------------------------

    pub async fn list_shares(
        &self,
        username: &str,
        is_admin: bool,
    ) -> Result<Vec<ShareRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let rows = store
            .read(move |conn| {
                if is_admin {
                    let mut stmt = conn.prepare(
                        "SELECT id, owner, description, entry_ids_json, expires_utc,
                                visit_count, created_utc, updated_utc, downloadable, last_visited_utc
                         FROM share
                         ORDER BY created_utc DESC, id ASC",
                    )?;
                    let list = stmt
                        .query_map([], read_share_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(list)
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, owner, description, entry_ids_json, expires_utc,
                                visit_count, created_utc, updated_utc, downloadable, last_visited_utc
                         FROM share
                         WHERE owner = ?1
                         ORDER BY created_utc DESC, id ASC",
                    )?;
                    let list = stmt
                        .query_map([&username], read_share_row)?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    Ok(list)
                }
            })
            .await?;
        Ok(rows)
    }

    pub async fn get_share(&self, id: &str) -> Result<Option<ShareRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let found = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT id, owner, description, entry_ids_json, expires_utc,
                            visit_count, created_utc, updated_utc, downloadable, last_visited_utc
                     FROM share WHERE id = ?1",
                    [&id],
                    read_share_row,
                )
                .optional()
            })
            .await?;
        Ok(found)
    }

    pub async fn create_share(
        &self,
        owner: &str,
        description: &str,
        entry_ids: Vec<String>,
        expires_utc: Option<String>,
        downloadable: bool,
        now_utc: &str,
    ) -> Result<ShareRecord, UserDataError> {
        if entry_ids.is_empty() {
            return Err(UserDataError::InvalidInput(
                "A share must include at least one item.".to_string(),
            ));
        }
        let store = self.ensure_open().await?;
        let id = generate_share_id();
        let owner = owner.trim().to_string();
        let description = description.to_string();
        let ids_json = serde_json::to_string(&entry_ids).unwrap_or_else(|_| "[]".to_string());
        let now = now_utc.to_string();
        let dl_flag: i64 = if downloadable { 1 } else { 0 };
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO share (
                        id, owner, description, entry_ids_json, expires_utc,
                        visit_count, created_utc, updated_utc, downloadable
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6, ?7)",
                    params![id, owner, description, ids_json, expires_utc, now, dl_flag],
                )?;
                Ok(ShareRecord {
                    id,
                    owner,
                    description,
                    entry_ids,
                    expires_utc,
                    visit_count: 0,
                    created_utc: now.clone(),
                    updated_utc: now,
                    downloadable,
                    last_visited_utc: None,
                })
            })
            .await?;
        Ok(rec)
    }

    pub async fn update_share(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        description: Option<String>,
        expires_utc: Option<Option<String>>,
        downloadable: Option<bool>,
        now_utc: &str,
    ) -> Result<ShareRecord, UserDataError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let caller = caller.trim().to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let Some(mut rec) = tx
                    .query_row(
                        "SELECT id, owner, description, entry_ids_json, expires_utc,
                                visit_count, created_utc, updated_utc, downloadable, last_visited_utc
                         FROM share WHERE id = ?1",
                        [&id],
                        read_share_row,
                    )
                    .optional()?
                else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !is_admin && !rec.owner.eq_ignore_ascii_case(&caller) {
                    return Ok(Err(UserDataError::Forbidden));
                }
                if let Some(desc) = description {
                    rec.description = desc;
                }
                if let Some(exp) = expires_utc {
                    rec.expires_utc = exp;
                }
                if let Some(flag) = downloadable {
                    rec.downloadable = flag;
                }
                tx.execute(
                    "UPDATE share SET description = ?1, expires_utc = ?2, downloadable = ?3,
                     updated_utc = ?4 WHERE id = ?5",
                    params![
                        rec.description,
                        rec.expires_utc,
                        i64::from(rec.downloadable),
                        now,
                        id
                    ],
                )?;
                rec.updated_utc = now;
                Ok(Ok(rec))
            })
            .await;
        flatten_write_result(outcome)
    }

    pub async fn delete_share(&self, id: &str, caller: &str, is_admin: bool) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let caller = caller.trim().to_string();
        let outcome = store
            .write(move |tx| {
                let owner: Option<String> = tx
                    .query_row("SELECT owner FROM share WHERE id = ?1", [&id], |r| r.get(0))
                    .optional()?;
                let Some(owner) = owner else {
                    return Ok(Err(UserDataError::NotFound));
                };
                if !is_admin && !owner.eq_ignore_ascii_case(&caller) {
                    return Ok(Err(UserDataError::Forbidden));
                }
                tx.execute("DELETE FROM share WHERE id = ?1", [&id])?;
                Ok(Ok(()))
            })
            .await;
        flatten_write_result(outcome)
    }

    /// Permanently deletes all user-owned rows from `userdata.db` (annotations, scrobble history,
    /// playlists + playlist tracks, play queue, bookmarks, shares, and player caps) when an account
    /// is deleted so a later user with the same username can never inherit private data.
    pub async fn purge_user(&self, username: &str) -> Result<(), UserDataError> {
        let _changed = self.after_everyone(true);
        self.versions.remove_user(username);
        if !self.exists_or_open() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        if username.is_empty() {
            return Ok(());
        }
        let gone = store
            .write(move |tx| {
                tx.execute("DELETE FROM annotation WHERE username = ?1", [&username])?;
                tx.execute("DELETE FROM scrobble_history WHERE username = ?1", [&username])?;
                tx.execute(
                    "DELETE FROM playlist_track WHERE playlist_id IN (SELECT id FROM playlist WHERE owner = ?1)",
                    [&username],
                )?;
                let gone = tx
                    .prepare("DELETE FROM playlist WHERE owner = ?1 RETURNING id")?
                    .query_map([&username], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                tx.execute("DELETE FROM play_queue WHERE username = ?1", [&username])?;
                tx.execute("DELETE FROM bookmark WHERE username = ?1", [&username])?;
                tx.execute("DELETE FROM share WHERE owner = ?1", [&username])?;
                tx.execute("DELETE FROM player_cap WHERE username = ?1", [&username])?;
                tx.execute("DELETE FROM pending_favorite WHERE username = ?1", [&username])?;
                tx.execute("DELETE FROM moved_state WHERE owner = ?1", [&username])?;
                tx.execute("DELETE FROM connect_place WHERE username = ?1", [&username])?;
                super::wanted_store::purge(tx, &username)?;
                Ok(gone)
            })
            .await?;
        self.drop_pictures(PictureOf::Playlist, gone).await;
        Ok(())
    }

    pub async fn increment_share_visit(&self, id: &str, now_utc: &str) -> Result<(), UserDataError> {
        if !self.exists_or_open() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let (id, now) = (id.to_string(), now_utc.to_string());
        store
            .write(move |tx| {
                tx.execute(
                    "UPDATE share SET visit_count = visit_count + 1, last_visited_utc = ?2 WHERE id = ?1",
                    [&id, &now],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internet radio stations
    // -------------------------------------------------------------------------

    pub async fn list_internet_radios(&self) -> Result<Vec<InternetRadioRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let data = self.data_dir();
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, name, stream_url, homepage_url, created_utc, updated_utc
                     FROM internet_radio
                     ORDER BY LOWER(name) ASC, id ASC",
                )?;
                let list = stmt
                    .query_map([], |r| {
                        let id: String = r.get(0)?;
                        Ok(InternetRadioRecord {
                            picture: PictureOf::Station.shown(&data, &id),
                            id,
                            name: r.get(1)?,
                            stream_url: r.get(2)?,
                            homepage_url: r.get(3)?,
                            created_utc: r.get(4)?,
                            updated_utc: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    pub async fn create_internet_radio(
        &self,
        name: &str,
        stream_url: &str,
        homepage_url: &str,
        now_utc: &str,
    ) -> Result<InternetRadioRecord, UserDataError> {
        let name = name.trim();
        let stream_url = stream_url.trim();
        let homepage_url = homepage_url.trim();
        validate_internet_radio_fields(name, stream_url, homepage_url)?;
        let store = self.ensure_open().await?;
        let id = generate_id("ir");
        let name = name.to_string();
        let stream_url = stream_url.to_string();
        let homepage_url = homepage_url.to_string();
        let now = now_utc.to_string();
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO internet_radio (id, name, stream_url, homepage_url, created_utc, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![id, name, stream_url, homepage_url, now],
                )?;
                Ok(InternetRadioRecord {
                    id,
                    name,
                    stream_url,
                    homepage_url,
                    created_utc: now.clone(),
                    updated_utc: now,
                    picture: None,
                })
            })
            .await?;
        Ok(rec)
    }

    pub async fn update_internet_radio(
        &self,
        id: &str,
        name: &str,
        stream_url: &str,
        homepage_url: &str,
        now_utc: &str,
    ) -> Result<(), UserDataError> {
        let name = name.trim();
        let stream_url = stream_url.trim();
        let homepage_url = homepage_url.trim();
        validate_internet_radio_fields(name, stream_url, homepage_url)?;
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let name = name.to_string();
        let stream_url = stream_url.to_string();
        let homepage_url = homepage_url.to_string();
        let now = now_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let changed = tx.execute(
                    "UPDATE internet_radio
                     SET name = ?1, stream_url = ?2, homepage_url = ?3, updated_utc = ?4
                     WHERE id = ?5",
                    params![name, stream_url, homepage_url, now, id],
                )?;
                if changed == 0 {
                    return Ok(Err(UserDataError::NotFound));
                }
                Ok(Ok(()))
            })
            .await;
        flatten_write_result(outcome)
    }

    pub async fn delete_internet_radio(&self, id: &str) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let outcome = store
            .write(move |tx| {
                let changed = tx.execute("DELETE FROM internet_radio WHERE id = ?1", [&id])?;
                if changed == 0 {
                    return Ok(Err(UserDataError::NotFound));
                }
                Ok(Ok(id))
            })
            .await;
        let gone = flatten_write_result(outcome)?;
        self.drop_pictures(PictureOf::Station, vec![gone]).await;
        Ok(())
    }
}

fn is_http_url(raw: &str) -> bool {
    url::Url::parse(raw)
        .ok()
        .is_some_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
}

fn validate_internet_radio_fields(
    name: &str,
    stream_url: &str,
    homepage_url: &str,
) -> Result<(), UserDataError> {
    if name.is_empty() || stream_url.is_empty() {
        return Err(UserDataError::InvalidInput(
            "Station name and streamUrl are required.".to_string(),
        ));
    }
    if !is_http_url(stream_url) {
        return Err(UserDataError::InvalidInput(
            "streamUrl must be an http:// or https:// address.".to_string(),
        ));
    }
    if !homepage_url.is_empty() && !is_http_url(homepage_url) {
        return Err(UserDataError::InvalidInput(
            "homepageUrl must be an http:// or https:// address.".to_string(),
        ));
    }
    Ok(())
}

impl UserDataStore {
    // -------------------------------------------------------------------------
    // Per-player bitrate / format caps
    // -------------------------------------------------------------------------

    pub async fn list_player_caps(&self) -> Result<Vec<PlayerCapRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let rows = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT username, client_name, max_bit_rate, format, updated_utc
                     FROM player_cap
                     ORDER BY LOWER(username) ASC, LOWER(client_name) ASC",
                )?;
                let list = stmt
                    .query_map([], |r| {
                        Ok(PlayerCapRecord {
                            username: r.get(0)?,
                            client_name: r.get(1)?,
                            max_bit_rate: r.get(2)?,
                            format: r.get(3)?,
                            updated_utc: r.get(4)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    pub async fn get_player_cap(
        &self,
        username: &str,
        client_name: &str,
    ) -> Result<Option<PlayerCapRecord>, UserDataError> {
        if !self.exists_or_open() || username.trim().is_empty() || client_name.trim().is_empty() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let client_name = client_name.trim().to_string();
        let row = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT username, client_name, max_bit_rate, format, updated_utc
                     FROM player_cap
                     WHERE username = ?1 AND client_name = ?2",
                    params![username, client_name],
                    |r| {
                        Ok(PlayerCapRecord {
                            username: r.get(0)?,
                            client_name: r.get(1)?,
                            max_bit_rate: r.get(2)?,
                            format: r.get(3)?,
                            updated_utc: r.get(4)?,
                        })
                    },
                )
                .optional()
            })
            .await?;
        Ok(row)
    }

    pub async fn upsert_player_cap(
        &self,
        username: &str,
        client_name: &str,
        max_bit_rate: i32,
        format: &str,
        now_utc: &str,
    ) -> Result<PlayerCapRecord, UserDataError> {
        let username = username.trim();
        let client_name = client_name.trim();
        if username.is_empty() || client_name.is_empty() {
            return Err(UserDataError::InvalidInput(
                "username and clientName are required.".to_string(),
            ));
        }
        let store = self.ensure_open().await?;
        let username = username.to_string();
        let client_name = client_name.to_string();
        let format = format.trim().to_ascii_lowercase();
        let max_bit_rate = max_bit_rate.max(0);
        let now = now_utc.to_string();
        let rec = store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO player_cap (username, client_name, max_bit_rate, format, updated_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(username, client_name) DO UPDATE SET
                         max_bit_rate = excluded.max_bit_rate,
                         format = excluded.format,
                         updated_utc = excluded.updated_utc",
                    params![username, client_name, max_bit_rate, format, now],
                )?;
                Ok(PlayerCapRecord {
                    username,
                    client_name,
                    max_bit_rate,
                    format,
                    updated_utc: now,
                })
            })
            .await?;
        Ok(rec)
    }

    pub async fn delete_player_cap(&self, username: &str, client_name: &str) -> Result<bool, UserDataError> {
        if !self.exists_or_open() {
            return Ok(false);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let client_name = client_name.trim().to_string();
        let deleted = store
            .write(move |tx| {
                let n = tx.execute(
                    "DELETE FROM player_cap WHERE username = ?1 AND client_name = ?2",
                    params![username, client_name],
                )?;
                Ok(n > 0)
            })
            .await?;
        Ok(deleted)
    }

    pub async fn upsert_external_tracks(
        &self,
        tracks: &[ExternalTrackRecord],
    ) -> Result<usize, UserDataError> {
        if tracks.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let batch = tracks.to_vec();
        let inserted = store
            .write(move |tx| {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO external_track (
                         ext_id, track_key, title, artist, album, duration_secs,
                         isrc, spotify_uri, youtube_video_id, source_kind,
                         bound_song_id, bound_utc, created_utc,
                         source_path, source_roots_json, path_prefix_from, path_prefix_to
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                     ON CONFLICT(ext_id) DO UPDATE SET
                         youtube_video_id = COALESCE(external_track.youtube_video_id, excluded.youtube_video_id),
                         isrc = COALESCE(external_track.isrc, excluded.isrc),
                         spotify_uri = COALESCE(external_track.spotify_uri, excluded.spotify_uri),
                         bound_song_id = COALESCE(external_track.bound_song_id, excluded.bound_song_id),
                         bound_utc = COALESCE(external_track.bound_utc, excluded.bound_utc),
                         source_path = CASE
                             WHEN external_track.bound_song_id IS NULL THEN COALESCE(excluded.source_path, external_track.source_path)
                             ELSE COALESCE(external_track.source_path, excluded.source_path)
                         END,
                         source_roots_json = CASE
                             WHEN external_track.bound_song_id IS NULL THEN COALESCE(excluded.source_roots_json, external_track.source_roots_json)
                             ELSE COALESCE(external_track.source_roots_json, excluded.source_roots_json)
                         END,
                         path_prefix_from = CASE
                             WHEN external_track.bound_song_id IS NULL THEN COALESCE(excluded.path_prefix_from, external_track.path_prefix_from)
                             ELSE COALESCE(external_track.path_prefix_from, excluded.path_prefix_from)
                         END,
                         path_prefix_to = CASE
                             WHEN external_track.bound_song_id IS NULL AND excluded.path_prefix_from IS NOT NULL THEN excluded.path_prefix_to
                             WHEN external_track.bound_song_id IS NULL THEN external_track.path_prefix_to
                             ELSE COALESCE(external_track.path_prefix_to, excluded.path_prefix_to)
                         END",
                )?;
                let mut count = 0usize;
                for tr in &batch {
                    stmt.execute(params![
                        tr.ext_id,
                        tr.track_key,
                        tr.title,
                        tr.artist,
                        tr.album,
                        tr.duration_secs,
                        tr.isrc,
                        tr.spotify_uri,
                        tr.youtube_video_id,
                        tr.source_kind,
                        tr.bound_song_id,
                        tr.bound_utc,
                        tr.created_utc,
                        tr.source_path,
                        tr.source_roots_json,
                        tr.path_prefix_from,
                        tr.path_prefix_to,
                    ])?;
                    count += 1;
                }
                Ok(count)
            })
            .await?;
        Ok(inserted)
    }

    pub async fn get_external_tracks_by_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, ExternalTrackRecord>, UserDataError> {
        if ids.is_empty() || !self.exists_or_open() {
            return Ok(HashMap::new());
        }
        let store = self.ensure_open().await?;
        let unique: Vec<String> = {
            let mut seen = HashSet::new();
            ids.iter()
                .filter(|id| seen.insert((*id).clone()))
                .cloned()
                .collect()
        };
        let rows = store
            .read(move |conn| {
                let mut map = HashMap::new();
                for chunk in unique.chunks(500) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let sql = format!(
                        "SELECT ext_id, track_key, title, artist, album, duration_secs,
                                isrc, spotify_uri, youtube_video_id, source_kind,
                                bound_song_id, bound_utc, created_utc,
                                source_path, source_roots_json, path_prefix_from, path_prefix_to
                         FROM external_track WHERE ext_id IN ({placeholders})"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    let iter =
                        stmt.query_map(rusqlite::params_from_iter(chunk.iter()), read_external_track_row)?;
                    for row in iter {
                        let rec = row?;
                        map.insert(rec.ext_id.clone(), rec);
                    }
                }
                Ok(map)
            })
            .await?;
        Ok(rows)
    }

    pub async fn get_external_track(
        &self,
        ext_id: &str,
    ) -> Result<Option<ExternalTrackRecord>, UserDataError> {
        if !self.exists_or_open() || ext_id.trim().is_empty() {
            return Ok(None);
        }
        let store = self.ensure_open().await?;
        let ext_id = ext_id.trim().to_string();
        let row = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT ext_id, track_key, title, artist, album, duration_secs,
                            isrc, spotify_uri, youtube_video_id, source_kind,
                            bound_song_id, bound_utc, created_utc,
                            source_path, source_roots_json, path_prefix_from, path_prefix_to
                     FROM external_track WHERE ext_id = ?1",
                    [&ext_id],
                    read_external_track_row,
                )
                .optional()
            })
            .await?;
        Ok(row)
    }

    pub async fn list_unbound_external_tracks(&self) -> Result<Vec<ExternalTrackRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let rows = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT ext_id, track_key, title, artist, album, duration_secs,
                            isrc, spotify_uri, youtube_video_id, source_kind,
                            bound_song_id, bound_utc, created_utc,
                            source_path, source_roots_json, path_prefix_from, path_prefix_to
                     FROM external_track
                     WHERE bound_song_id IS NULL
                     ORDER BY created_utc ASC",
                )?;
                let list = stmt
                    .query_map([], read_external_track_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    pub async fn upsert_pending_annotation(
        &self,
        username: &str,
        ext_id: &str,
        starred: bool,
        rating: i32,
        play_count: i64,
        starred_utc: Option<&str>,
        last_played_utc: Option<&str>,
    ) -> Result<(), UserDataError> {
        let rating = rating.clamp(0, 5);
        let play_count = play_count.max(0);
        let last_played = last_played_utc.and_then(stored_utc);
        if !starred && rating == 0 && play_count == 0 && last_played.is_none() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let ext_id = ext_id.trim().to_string();
        let starred_flag: i64 = if starred { 1 } else { 0 };
        let starred_ts = if starred {
            starred_utc.and_then(stored_utc).unwrap_or_default()
        } else {
            String::new()
        };
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO pending_favorite (
                         username, ext_id, starred, rating, starred_utc, play_count, last_played_utc
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(username, ext_id) DO UPDATE SET
                         starred = MAX(pending_favorite.starred, excluded.starred),
                         rating = CASE
                             WHEN pending_favorite.rating > 0 THEN pending_favorite.rating
                             ELSE excluded.rating
                         END,
                         play_count = MAX(pending_favorite.play_count, excluded.play_count),
                         starred_utc = COALESCE(NULLIF(pending_favorite.starred_utc, ''), excluded.starred_utc),
                         last_played_utc = COALESCE(
                             MAX(pending_favorite.last_played_utc, excluded.last_played_utc),
                             pending_favorite.last_played_utc,
                             excluded.last_played_utc
                         )",
                    params![
                        username,
                        ext_id,
                        starred_flag,
                        rating,
                        starred_ts,
                        play_count,
                        last_played,
                    ],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn upsert_pending_favorite(
        &self,
        username: &str,
        ext_id: &str,
        rating: i32,
        starred_utc: &str,
    ) -> Result<(), UserDataError> {
        self.upsert_pending_annotation(username, ext_id, true, rating, 0, Some(starred_utc), None)
            .await
    }

    /// Clears `starred` on a pending favorite, deleting the row ONLY when it also has no rating
    /// or play count so ratings and play history survive unstarring until local acquisition lands.
    pub async fn unstar_pending_favorite(&self, username: &str, ext_id: &str) -> Result<bool, UserDataError> {
        if !self.exists_or_open() {
            return Ok(false);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let ext_id = ext_id.trim().to_string();
        let touched = store
            .write(move |tx| {
                let updated = tx.execute(
                    "UPDATE pending_favorite SET starred = 0 WHERE username = ?1 AND ext_id = ?2",
                    params![username, ext_id],
                )?;
                tx.execute(
                    "DELETE FROM pending_favorite
                     WHERE username = ?1 AND ext_id = ?2 AND starred = 0 AND rating = 0 AND play_count = 0",
                    params![username, ext_id],
                )?;
                Ok(updated > 0)
            })
            .await?;
        Ok(touched)
    }

    pub async fn delete_pending_favorite(&self, username: &str, ext_id: &str) -> Result<bool, UserDataError> {
        if !self.exists_or_open() {
            return Ok(false);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let ext_id = ext_id.trim().to_string();
        let deleted = store
            .write(move |tx| {
                let n = tx.execute(
                    "DELETE FROM pending_favorite WHERE username = ?1 AND ext_id = ?2",
                    params![username, ext_id],
                )?;
                Ok(n > 0)
            })
            .await?;
        Ok(deleted)
    }

    pub async fn set_pending_favorite_rating(
        &self,
        username: &str,
        ext_id: &str,
        rating: i32,
        now_utc: &str,
    ) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let ext_id = ext_id.trim().to_string();
        let rating = rating.clamp(0, 5);
        let ts = now_utc.to_string();
        store
            .write(move |tx| {
                let updated = tx.execute(
                    "UPDATE pending_favorite SET rating = ?1 WHERE username = ?2 AND ext_id = ?3",
                    params![rating, username, ext_id],
                )?;
                if updated == 0 && rating > 0 {
                    tx.execute(
                        "INSERT INTO pending_favorite (username, ext_id, starred, rating, starred_utc)
                         VALUES (?1, ?2, 0, ?3, ?4)
                         ON CONFLICT(username, ext_id) DO UPDATE SET rating = excluded.rating",
                        params![username, ext_id, rating, ts],
                    )?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn list_pending_favorites(
        &self,
        username: &str,
    ) -> Result<Vec<PendingFavoriteRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT e.ext_id, e.track_key, e.title, e.artist, e.album, e.duration_secs,
                            e.isrc, e.spotify_uri, e.youtube_video_id, e.source_kind,
                            e.bound_song_id, e.bound_utc, e.created_utc,
                            e.source_path, e.source_roots_json, e.path_prefix_from, e.path_prefix_to,
                            p.rating, p.starred_utc
                     FROM pending_favorite p
                     JOIN external_track e ON e.ext_id = p.ext_id
                     WHERE p.username = ?1 AND p.starred != 0 AND e.bound_song_id IS NULL
                     ORDER BY p.starred_utc DESC",
                )?;
                let list = stmt
                    .query_map([&username], |r| {
                        Ok(PendingFavoriteRecord {
                            track: read_external_track_row(r)?,
                            rating: r.get(17)?,
                            starred_utc: r.get(18)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    /// Returns all pending favorite/rating states for `username` keyed by `ext_id`, including
    /// unstarred entries that still carry a 1-5 rating, so `getSong` and `getPlaylist` reflect
    /// `userRating` immediately while `getStarred` continues to show only starred rows.
    pub async fn list_pending_favorite_states(
        &self,
        username: &str,
    ) -> Result<HashMap<String, (Option<String>, i32)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(HashMap::new());
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let map = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT ext_id, starred, rating, starred_utc
                     FROM pending_favorite
                     WHERE username = ?1",
                )?;
                let mut out = HashMap::new();
                let mut rows = stmt.query([&username])?;
                while let Some(r) = rows.next()? {
                    let ext_id: String = r.get(0)?;
                    let starred: i32 = r.get(1)?;
                    let rating: i32 = r.get(2)?;
                    let starred_utc: String = r.get(3)?;
                    let starred_opt = if starred != 0 { Some(starred_utc) } else { None };
                    out.insert(ext_id, (starred_opt, rating));
                }
                Ok(out)
            })
            .await?;
        Ok(map)
    }

    /// Atomically promotes an unbound `external_track` to an owned `library.db` `song.id`:
    /// upgrades matching `playlist_track` rows in place (deduplicating any playlist that
    /// already holds `song_id`), bumps `playlist.updated_utc`, and promotes matching
    /// `pending_favorite` rows into `annotation` before removing them.
    ///
    /// When `allowed_users` is `Some(users)`, only playlists owned by those users and
    /// `pending_favorite` rows for those users are upgraded. `external_track.bound_song_id` is
    /// only set globally when `mark_globally_bound` is true (every active user has access to the
    /// song's library) AND no other user still references `ext_id`, preventing private Family
    /// library files from poisoning global bindings.
    pub async fn bind_external_track_scoped(
        &self,
        ext_id: &str,
        song_id: &str,
        allowed_users: Option<&[String]>,
        mark_globally_bound: bool,
        bound_utc: &str,
    ) -> Result<BindExternalOutcome, UserDataError> {
        if !self.exists_or_open() {
            return Ok(BindExternalOutcome::default());
        }
        let store = self.ensure_open().await?;
        let ext_id = ext_id.trim().to_string();
        let song_id = song_id.trim().to_string();
        let now = bound_utc.to_string();
        let scoped_users: Option<Vec<String>> = allowed_users.map(|u| u.to_vec());
        let _changed = self.after_everyone(true);
        let out = store
            .write(move |tx| {
                let is_unbound: bool = tx
                    .query_row(
                        "SELECT bound_song_id IS NULL FROM external_track WHERE ext_id = ?1",
                        [&ext_id],
                        |r| r.get::<_, bool>(0),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !is_unbound {
                    return Ok(BindExternalOutcome::default());
                }

                let mut favorites_promoted = 0usize;

                if let Some(users) = &scoped_users {
                    if users.is_empty() {
                        return Ok(BindExternalOutcome::default());
                    }
                    let ph_from_3 = (0..users.len())
                        .map(|i| format!("?{}", i + 3))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let ph_from_2 = (0..users.len())
                        .map(|i| format!("?{}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");

                    // Remove duplicate ext_id entries in playlists owned by allowed_users
                    // that already contain `song_id`.
                    let dedup_sql = format!(
                        "DELETE FROM playlist_track
                         WHERE song_id = ?1
                           AND playlist_id IN (
                               SELECT id FROM playlist WHERE owner IN ({ph_from_3})
                           )
                           AND playlist_id IN (
                               SELECT playlist_id FROM playlist_track WHERE song_id = ?2
                           )"
                    );
                    let mut dedup_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(users.len() + 2);
                    dedup_params.push(&ext_id);
                    dedup_params.push(&song_id);
                    for u in users {
                        dedup_params.push(u);
                    }
                    tx.execute(&dedup_sql, rusqlite::params_from_iter(dedup_params))?;

                    let touch_sql = format!(
                        "UPDATE playlist
                         SET updated_utc = ?1
                         WHERE owner IN ({ph_from_3})
                           AND id IN (SELECT DISTINCT playlist_id FROM playlist_track WHERE song_id = ?2)"
                    );
                    let mut touch_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(users.len() + 2);
                    touch_params.push(&now);
                    touch_params.push(&ext_id);
                    for u in users {
                        touch_params.push(u);
                    }
                    let playlists_touched =
                        tx.execute(&touch_sql, rusqlite::params_from_iter(touch_params))?;

                    let upgrade_sql = format!(
                        "UPDATE playlist_track
                         SET song_id = ?1
                         WHERE song_id = ?2
                           AND playlist_id IN (SELECT id FROM playlist WHERE owner IN ({ph_from_3}))"
                    );
                    let mut up_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(users.len() + 2);
                    up_params.push(&song_id);
                    up_params.push(&ext_id);
                    for u in users {
                        up_params.push(u);
                    }
                    let playlist_entries_upgraded =
                        tx.execute(&upgrade_sql, rusqlite::params_from_iter(up_params))?;

                    let pend_sql = format!(
                        "SELECT username, starred, rating, starred_utc, play_count, last_played_utc
                         FROM pending_favorite
                         WHERE ext_id = ?1 AND username IN ({ph_from_2})"
                    );
                    let mut pend_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(users.len() + 1);
                    pend_params.push(&ext_id);
                    for u in users {
                        pend_params.push(u);
                    }
                    let pending_rows: Vec<(String, bool, i32, String, i64, Option<String>)> = {
                        let mut stmt = tx.prepare(&pend_sql)?;
                        let mapped = stmt.query_map(rusqlite::params_from_iter(pend_params), |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)? != 0,
                                r.get::<_, i32>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, i64>(4)?,
                                r.get::<_, Option<String>>(5)?,
                            ))
                        })?;
                        mapped.collect::<rusqlite::Result<Vec<_>>>()?
                    };
                    for (user, starred, rating, starred_utc, play_count, last_played_utc) in &pending_rows {
                        promote_pending_annotation(
                            tx,
                            user,
                            &song_id,
                            *starred,
                            *rating,
                            starred_utc,
                            *play_count,
                            last_played_utc.as_deref(),
                        )?;
                        favorites_promoted += 1;
                    }
                    let del_pend_sql = format!(
                        "DELETE FROM pending_favorite WHERE ext_id = ?1 AND username IN ({ph_from_2})"
                    );
                    let mut del_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(users.len() + 1);
                    del_params.push(&ext_id);
                    for u in users {
                        del_params.push(u);
                    }
                    tx.execute(&del_pend_sql, rusqlite::params_from_iter(del_params))?;

                    let mut marked_global = false;
                    if mark_globally_bound {
                        let remaining_refs: i64 = tx.query_row(
                            "SELECT
                                (SELECT COUNT(*) FROM playlist_track WHERE song_id = ?1)
                                + (SELECT COUNT(*) FROM pending_favorite WHERE ext_id = ?1)",
                            [&ext_id],
                            |r| r.get(0),
                        )?;
                        if remaining_refs == 0 {
                            tx.execute(
                                "UPDATE external_track
                                 SET bound_song_id = ?1, bound_utc = ?2
                                 WHERE ext_id = ?3 AND bound_song_id IS NULL",
                                params![song_id, now, ext_id],
                            )?;
                            marked_global = true;
                        }
                    }
                    let did_work = marked_global || playlist_entries_upgraded > 0 || favorites_promoted > 0;
                    return Ok(BindExternalOutcome {
                        bound: did_work,
                        playlist_entries_upgraded,
                        playlists_touched,
                        favorites_promoted,
                    });
                }

                // Unscoped global bind (all users / single-tenant).
                let updated_ext = tx.execute(
                    "UPDATE external_track
                     SET bound_song_id = ?1, bound_utc = ?2
                     WHERE ext_id = ?3 AND bound_song_id IS NULL",
                    params![song_id, now, ext_id],
                )?;
                if updated_ext == 0 {
                    return Ok(BindExternalOutcome::default());
                }
                tx.execute(
                    "DELETE FROM playlist_track
                     WHERE song_id = ?1
                       AND playlist_id IN (SELECT playlist_id FROM playlist_track WHERE song_id = ?2)",
                    params![ext_id, song_id],
                )?;
                let playlists_touched = tx.execute(
                    "UPDATE playlist
                     SET updated_utc = ?1
                     WHERE id IN (SELECT DISTINCT playlist_id FROM playlist_track WHERE song_id = ?2)",
                    params![now, ext_id],
                )?;
                let playlist_entries_upgraded = tx.execute(
                    "UPDATE playlist_track SET song_id = ?1 WHERE song_id = ?2",
                    params![song_id, ext_id],
                )?;
                let pending_rows: Vec<(String, bool, i32, String, i64, Option<String>)> = {
                    let mut stmt = tx.prepare(
                        "SELECT username, starred, rating, starred_utc, play_count, last_played_utc
                         FROM pending_favorite WHERE ext_id = ?1",
                    )?;
                    let mapped = stmt.query_map([&ext_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? != 0,
                            r.get::<_, i32>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })?;
                    mapped.collect::<rusqlite::Result<Vec<_>>>()?
                };
                for (user, starred, rating, starred_utc, play_count, last_played_utc) in pending_rows {
                    promote_pending_annotation(
                        tx,
                        &user,
                        &song_id,
                        starred,
                        rating,
                        &starred_utc,
                        play_count,
                        last_played_utc.as_deref(),
                    )?;
                    favorites_promoted += 1;
                }
                tx.execute("DELETE FROM pending_favorite WHERE ext_id = ?1", [&ext_id])?;
                Ok(BindExternalOutcome {
                    bound: true,
                    playlist_entries_upgraded,
                    playlists_touched,
                    favorites_promoted,
                })
            })
            .await?;
        Ok(out)
    }

    pub async fn bind_external_track(
        &self,
        ext_id: &str,
        song_id: &str,
        bound_utc: &str,
    ) -> Result<BindExternalOutcome, UserDataError> {
        self.bind_external_track_scoped(ext_id, song_id, None, true, bound_utc)
            .await
    }

    pub async fn hybrid_progress(&self) -> Result<HybridProgress, UserDataError> {
        if !self.exists_or_open() {
            return Ok(HybridProgress::default());
        }
        let store = self.ensure_open().await?;
        let progress = store
            .read(|conn| {
                let (owned, streaming): (i64, i64) = conn.query_row(
                    "SELECT
                        COALESCE(SUM(CASE WHEN bound_song_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN bound_song_id IS NULL THEN 1 ELSE 0 END), 0)
                     FROM external_track",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let pending_favorites: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pending_favorite p
                     JOIN external_track e ON e.ext_id = p.ext_id
                     WHERE e.bound_song_id IS NULL AND (p.starred != 0 OR p.rating > 0)",
                    [],
                    |r| r.get(0),
                )?;
                Ok(HybridProgress {
                    owned_count: owned.max(0) as usize,
                    streaming_count: streaming.max(0) as usize,
                    pending_favorites: pending_favorites.max(0) as usize,
                })
            })
            .await?;
        Ok(progress)
    }

    pub async fn record_migration_job(
        &self,
        job: MigrationJobRecord,
        errors: &[MigrationJobItemError],
    ) -> Result<(), UserDataError> {
        let store = self.ensure_open().await?;
        let errs = errors.to_vec();
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO migration_job (
                         job_id, source_kind, source_label, status, phase,
                         total_items, processed_items, pre_snapshot_id, report_json,
                         started_utc, updated_utc, finished_utc
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(job_id) DO UPDATE SET
                         status = excluded.status,
                         phase = excluded.phase,
                         total_items = excluded.total_items,
                         processed_items = excluded.processed_items,
                         pre_snapshot_id = COALESCE(excluded.pre_snapshot_id, migration_job.pre_snapshot_id),
                         report_json = COALESCE(excluded.report_json, migration_job.report_json),
                         updated_utc = excluded.updated_utc,
                         finished_utc = excluded.finished_utc",
                    params![
                        job.job_id,
                        job.source_kind,
                        job.source_label,
                        job.status,
                        job.phase,
                        job.total_items as i64,
                        job.processed_items as i64,
                        job.pre_snapshot_id,
                        job.report_json,
                        job.started_utc,
                        job.updated_utc,
                        job.finished_utc,
                    ],
                )?;
                if !errs.is_empty() {
                    let mut stmt = tx.prepare_cached(
                        "INSERT INTO migration_item_error (job_id, phase, item_key, item_label, error_message)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?;
                    for e in &errs {
                        stmt.execute(params![
                            job.job_id,
                            e.phase,
                            e.item_key,
                            e.item_label,
                            e.error_message,
                        ])?;
                    }
                }
                tx.execute(
                    "DELETE FROM migration_job
                     WHERE job_id NOT IN (
                         SELECT job_id FROM migration_job
                         ORDER BY started_utc DESC, rowid DESC
                         LIMIT 50
                     )",
                    [],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn list_migration_jobs(&self, limit: usize) -> Result<Vec<MigrationJobRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let lim = limit.clamp(1, 50) as i64;
        let rows = store
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT job_id, source_kind, source_label, status, phase,
                            total_items, processed_items, pre_snapshot_id, report_json,
                            started_utc, updated_utc, finished_utc
                     FROM migration_job
                     ORDER BY started_utc DESC
                     LIMIT ?1",
                )?;
                let list = stmt
                    .query_map([lim], |r| {
                        Ok(MigrationJobRecord {
                            job_id: r.get(0)?,
                            source_kind: r.get(1)?,
                            source_label: r.get(2)?,
                            status: r.get(3)?,
                            phase: r.get(4)?,
                            total_items: r.get::<_, i64>(5)?.max(0) as usize,
                            processed_items: r.get::<_, i64>(6)?.max(0) as usize,
                            pre_snapshot_id: r.get(7)?,
                            report_json: r.get(8)?,
                            started_utc: r.get(9)?,
                            updated_utc: r.get(10)?,
                            finished_utc: r.get(11)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    pub async fn insert_scrobble_history_dedup(
        &self,
        username: &str,
        events: &[(String, String)],
    ) -> Result<usize, UserDataError> {
        if events.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let username = username.trim().to_string();
        let batch: Vec<(String, String)> = events
            .iter()
            .filter_map(|(song_id, played)| Some((song_id.clone(), stored_utc(played)?)))
            .collect();
        let inserted = store
            .write(move |tx| Ok(PlaySet::read(tx, &username)?.add(tx, &batch)?))
            .await?;
        Ok(inserted)
    }

    pub async fn upsert_pending_source_aliases(
        &self,
        aliases: &[PendingSourceAliasRecord],
    ) -> Result<usize, UserDataError> {
        if aliases.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let batch = aliases.to_vec();
        let written = store
            .write(move |tx| {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO pending_source_alias (
                         source_kind, item_type, source_id, library_id, rel_path,
                         title, artist, album, duration_secs, bound_id, bound_utc, created_utc
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(source_kind, item_type, source_id) DO UPDATE SET
                         library_id = excluded.library_id,
                         rel_path = excluded.rel_path,
                         title = excluded.title,
                         artist = excluded.artist,
                         album = excluded.album,
                         duration_secs = excluded.duration_secs
                     WHERE pending_source_alias.bound_id IS NULL",
                )?;
                let mut count = 0usize;
                for alias in &batch {
                    count += stmt.execute(params![
                        alias.source_kind,
                        alias.item_type.as_str(),
                        alias.source_id,
                        alias.library_id,
                        alias.rel_path,
                        alias.title,
                        alias.artist,
                        alias.album,
                        alias.duration_secs,
                        alias.bound_id,
                        alias.bound_utc,
                        alias.created_utc,
                    ])?;
                }
                Ok(count)
            })
            .await?;
        Ok(written)
    }

    /// Stages the dates the old server added items on, for aliases already stored. A bound alias
    /// takes them too, so a move run again brings the dates an earlier one left behind.
    pub async fn stage_source_dates(&self, dates: &[StagedSourceDates]) -> Result<usize, UserDataError> {
        if dates.is_empty() {
            return Ok(0);
        }
        let store = self.ensure_open().await?;
        let batch = dates.to_vec();
        let staged = store
            .write(move |tx| {
                let mut stmt = tx.prepare_cached(
                    "UPDATE pending_source_alias SET added_ms = ?4, birth_ms = ?5
                     WHERE source_kind = ?1 AND item_type = ?2 AND source_id = ?3",
                )?;
                let mut count = 0usize;
                for item in &batch {
                    count += stmt.execute(params![
                        item.source_kind,
                        item.item_type.as_str(),
                        item.source_id,
                        item.added_ms,
                        item.birth_ms,
                    ])?;
                }
                Ok(count)
            })
            .await?;
        Ok(staged)
    }

    /// The staged dates whose alias has found its Octo item, each with that item's id.
    pub async fn list_bound_source_dates(&self) -> Result<Vec<(StagedSourceDates, String)>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let rows = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT source_kind, item_type, source_id, added_ms, birth_ms, bound_id
                     FROM pending_source_alias
                     WHERE (added_ms IS NOT NULL OR birth_ms IS NOT NULL) AND bound_id IS NOT NULL
                     ORDER BY source_kind ASC, item_type ASC, source_id ASC",
                )?;
                let list = stmt
                    .query_map([], |row| {
                        let raw_type: String = row.get(1)?;
                        Ok((
                            StagedSourceDates {
                                source_kind: row.get(0)?,
                                item_type: ItemType::parse(&raw_type).unwrap_or(ItemType::Song),
                                source_id: row.get(2)?,
                                added_ms: row.get(3)?,
                                birth_ms: row.get(4)?,
                            },
                            row.get(5)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    /// Clears staged dates now on their Octo items. Dates staged again since they were read stay.
    pub async fn clear_source_dates(&self, dates: &[StagedSourceDates]) -> Result<(), UserDataError> {
        if dates.is_empty() {
            return Ok(());
        }
        let store = self.ensure_open().await?;
        let batch = dates.to_vec();
        store
            .write(move |tx| {
                let mut stmt = tx.prepare_cached(
                    "UPDATE pending_source_alias SET added_ms = NULL, birth_ms = NULL
                     WHERE source_kind = ?1 AND item_type = ?2 AND source_id = ?3
                       AND added_ms IS ?4 AND birth_ms IS ?5",
                )?;
                for item in &batch {
                    stmt.execute(params![
                        item.source_kind,
                        item.item_type.as_str(),
                        item.source_id,
                        item.added_ms,
                        item.birth_ms,
                    ])?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn list_unbound_source_aliases(&self) -> Result<Vec<PendingSourceAliasRecord>, UserDataError> {
        if !self.exists_or_open() {
            return Ok(Vec::new());
        }
        let store = self.ensure_open().await?;
        let rows = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT source_kind, item_type, source_id, library_id, rel_path,
                            title, artist, album, duration_secs, bound_id, bound_utc, created_utc
                     FROM pending_source_alias
                     WHERE bound_id IS NULL
                     ORDER BY created_utc ASC, source_kind ASC, item_type ASC, source_id ASC",
                )?;
                let list = stmt
                    .query_map([], read_pending_source_alias_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(list)
            })
            .await?;
        Ok(rows)
    }

    pub async fn rekey_migrated_entities(
        &self,
        bindings: &[(String, ItemType, String, String)],
        bound_utc: &str,
    ) -> Result<RekeyOutcome, UserDataError> {
        if bindings.is_empty() || !self.exists_or_open() {
            return Ok(RekeyOutcome::default());
        }
        let _changed = self.after_everyone(true);
        let store = self.ensure_open().await?;
        let batch = bindings.to_vec();
        let now = bound_utc.to_string();
        let outcome = store
            .write(move |tx| {
                let mut out = RekeyOutcome::default();
                let plan = resolve_rekey_plan(&batch);
                let mut mark_stmt = tx.prepare_cached(
                    "UPDATE pending_source_alias
                     SET bound_id = ?1, bound_utc = ?2
                     WHERE source_kind = ?3 AND item_type = ?4 AND source_id = ?5
                       AND bound_id IS NULL",
                )?;

                for (source_kind, item_type, old_id, new_id) in &batch {
                    let target_id = if let Some(resolved) = plan
                        .resolved_by_type
                        .get(item_type)
                        .and_then(|m| m.get(old_id))
                    {
                        Some(resolved.as_str())
                    } else if plan
                        .directed_by_type
                        .get(item_type)
                        .is_some_and(|m| m.contains_key(old_id))
                    {
                        None
                    } else if old_id == new_id {
                        Some(new_id.as_str())
                    } else {
                        None
                    };
                    if let Some(final_new_id) = target_id {
                        out.aliases_marked += mark_stmt.execute(params![
                            final_new_id,
                            now,
                            source_kind,
                            item_type.as_str(),
                            old_id,
                        ])?;
                    }
                }
                drop(mark_stmt);

                for (item_type, old_id, new_id) in &plan.dedup_rekeys {
                    let kind_str = item_type.as_str();
                    let old_anns: Vec<(String, AnnotationCells)> = {
                        let mut stmt = tx.prepare_cached(
                            "SELECT username, starred, starred_utc, rating, play_count, last_played_utc, rated_utc
                             FROM annotation
                             WHERE item_type = ?1 AND item_id = ?2",
                        )?;
                        let mapped = stmt.query_map(params![kind_str, old_id], |r| {
                            Ok((r.get(0)?, AnnotationCells::read(r, 1)?))
                        })?;
                        mapped.collect::<rusqlite::Result<Vec<_>>>()?
                    };

                    for (user, old) in old_anns {
                        let joined = match AnnotationCells::of(tx, &user, kind_str, new_id)? {
                            Some(new) => old.joined(new),
                            None => old,
                        };
                        joined.put(tx, &user, kind_str, new_id)?;
                        tx.execute(
                            "DELETE FROM annotation
                             WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
                            params![&user, kind_str, old_id],
                        )?;
                        out.annotations_rekeyed += 1;
                    }

                    if *item_type == ItemType::Song {
                        let deduped = tx.execute(
                            "DELETE FROM playlist_track
                             WHERE song_id = ?1
                               AND playlist_id IN (SELECT playlist_id FROM playlist_track WHERE song_id = ?2)",
                            params![old_id, new_id],
                        )?;
                        let updated_pl = tx.execute(
                            "UPDATE playlist_track SET song_id = ?1 WHERE song_id = ?2",
                            params![new_id, old_id],
                        )?;
                        out.playlist_entries_rekeyed += deduped + updated_pl;

                        tx.execute(
                            "INSERT OR IGNORE INTO bookmark (
                                 username, song_id, position_ms, comment, created_utc, updated_utc
                             )
                             SELECT username, ?1, position_ms, comment, created_utc, updated_utc
                             FROM bookmark
                             WHERE song_id = ?2",
                            params![new_id, old_id],
                        )?;
                        let moved_bm = tx.execute("DELETE FROM bookmark WHERE song_id = ?1", [old_id])?;
                        out.bookmarks_rekeyed += moved_bm;

                        let moved_scrobbles = tx.execute(
                            "UPDATE scrobble_history SET song_id = ?1 WHERE song_id = ?2",
                            params![new_id, old_id],
                        )?;
                        out.scrobbles_rekeyed += moved_scrobbles;
                    }
                }

                if !plan.song_rekey_map.is_empty() {
                    let queues: Vec<(String, Option<String>, String)> = {
                        let mut stmt =
                            tx.prepare("SELECT username, current_id, song_ids_json FROM play_queue")?;
                        let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
                        mapped.collect::<rusqlite::Result<Vec<_>>>()?
                    };
                    for (username, current_id, song_ids_json) in queues {
                        let mut changed = false;
                        let new_current = match current_id {
                            Some(cid) => match plan.song_rekey_map.get(&cid) {
                                Some(mapped) => {
                                    changed = true;
                                    Some(mapped.clone())
                                }
                                None => Some(cid),
                            },
                            None => None,
                        };
                        let mut song_ids: Vec<String> =
                            serde_json::from_str(&song_ids_json).unwrap_or_default();
                        for sid in &mut song_ids {
                            if let Some(mapped) = plan.song_rekey_map.get(sid.as_str()) {
                                *sid = mapped.clone();
                                changed = true;
                            }
                        }
                        if changed {
                            let rewritten_json =
                                serde_json::to_string(&song_ids).unwrap_or_else(|_| "[]".to_string());
                            tx.execute(
                                "UPDATE play_queue
                                 SET current_id = ?1, song_ids_json = ?2
                                 WHERE username = ?3",
                                params![new_current, rewritten_json, username],
                            )?;
                            out.play_queues_rekeyed += 1;
                        }
                    }
                }

                if !plan.any_rekey_map.is_empty() {
                    let shares: Vec<(String, String)> = {
                        let mut stmt = tx.prepare("SELECT id, entry_ids_json FROM share")?;
                        let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                        mapped.collect::<rusqlite::Result<Vec<_>>>()?
                    };
                    for (share_id, entry_ids_json) in shares {
                        let entry_ids: Vec<String> =
                            serde_json::from_str(&entry_ids_json).unwrap_or_default();
                        let mut changed = false;
                        let mut landed: HashMap<&str, &str> = HashMap::with_capacity(entry_ids.len());
                        let mut rewritten = Vec::with_capacity(entry_ids.len());
                        for eid in &entry_ids {
                            let target = match plan.any_rekey_map.get(eid.as_str()) {
                                Some(mapped) => {
                                    changed = true;
                                    mapped.as_str()
                                }
                                None => eid.as_str(),
                            };
                            if *landed.entry(target).or_insert(eid) == eid.as_str() {
                                rewritten.push(target.to_string());
                            }
                        }
                        if changed {
                            let rewritten_json =
                                serde_json::to_string(&rewritten).unwrap_or_else(|_| "[]".to_string());
                            tx.execute(
                                "UPDATE share
                                 SET entry_ids_json = ?1
                                 WHERE id = ?2",
                                params![rewritten_json, share_id],
                            )?;
                            out.shares_rekeyed += 1;
                        }
                    }
                }

                Ok(out)
            })
            .await?;
        Ok(outcome)
    }
}

struct ResolvedRekeyPlan {
    directed_by_type: HashMap<ItemType, HashMap<String, String>>,
    resolved_by_type: HashMap<ItemType, HashMap<String, String>>,
    dedup_rekeys: Vec<(ItemType, String, String)>,
    song_rekey_map: HashMap<String, String>,
    any_rekey_map: HashMap<String, String>,
}

fn resolve_rekey_plan(batch: &[(String, ItemType, String, String)]) -> ResolvedRekeyPlan {
    let mut directed_by_type: HashMap<ItemType, HashMap<String, String>> = HashMap::new();
    let mut order_by_type: HashMap<ItemType, Vec<String>> = HashMap::new();

    for (_, item_type, old_id, new_id) in batch {
        if old_id != new_id {
            let directed = directed_by_type.entry(*item_type).or_default();
            if !directed.contains_key(old_id) {
                directed.insert(old_id.clone(), new_id.clone());
                order_by_type.entry(*item_type).or_default().push(old_id.clone());
            }
        }
    }

    let mut resolved_by_type: HashMap<ItemType, HashMap<String, String>> = HashMap::new();
    let mut dedup_rekeys: Vec<(ItemType, String, String)> = Vec::new();
    let mut song_rekey_map: HashMap<String, String> = HashMap::new();
    let mut any_rekey_map: HashMap<String, String> = HashMap::new();
    let mut ambiguous_share_ids: HashSet<String> = HashSet::new();

    for item_type in [ItemType::Song, ItemType::Album, ItemType::Artist] {
        let Some(directed) = directed_by_type.get(&item_type) else {
            continue;
        };
        let Some(ordered_starts) = order_by_type.get(&item_type) else {
            continue;
        };
        let mut resolved_map: HashMap<String, String> = HashMap::new();
        for start in ordered_starts {
            let mut visited: HashSet<&str> = HashSet::new();
            visited.insert(start.as_str());
            let mut cur = start.as_str();
            let mut has_cycle = false;
            while let Some(next) = directed.get(cur) {
                if !visited.insert(next.as_str()) {
                    has_cycle = true;
                    break;
                }
                cur = next.as_str();
            }
            if !has_cycle && cur != start.as_str() {
                let final_new = cur.to_string();
                resolved_map.insert(start.clone(), final_new.clone());
                dedup_rekeys.push((item_type, start.clone(), final_new.clone()));
                if item_type == ItemType::Song {
                    song_rekey_map.insert(start.clone(), final_new.clone());
                }
                if !ambiguous_share_ids.contains(start) {
                    if let Some(existing) = any_rekey_map.get(start) {
                        if existing != &final_new {
                            any_rekey_map.remove(start);
                            ambiguous_share_ids.insert(start.clone());
                        }
                    } else {
                        any_rekey_map.insert(start.clone(), final_new);
                    }
                }
            }
        }
        if !resolved_map.is_empty() {
            resolved_by_type.insert(item_type, resolved_map);
        }
    }

    ResolvedRekeyPlan {
        directed_by_type,
        resolved_by_type,
        dedup_rekeys,
        song_rekey_map,
        any_rekey_map,
    }
}

/// Durable metadata for an imported/streaming track awaiting local acquisition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalTrackRecord {
    pub ext_id: String,
    pub track_key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<i32>,
    pub isrc: Option<String>,
    pub spotify_uri: Option<String>,
    pub youtube_video_id: Option<String>,
    pub source_kind: String,
    pub bound_song_id: Option<String>,
    pub bound_utc: Option<String>,
    pub created_utc: String,
    pub source_path: Option<String>,
    pub source_roots_json: Option<String>,
    pub path_prefix_from: Option<String>,
    pub path_prefix_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSourceAliasRecord {
    pub source_kind: String,
    pub item_type: ItemType,
    pub source_id: String,
    pub library_id: i64,
    pub rel_path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: Option<i32>,
    pub bound_id: Option<String>,
    pub bound_utc: Option<String>,
    pub created_utc: String,
}

/// When the old server added an item and when its file was born, in Unix milliseconds, kept on
/// its alias until they are on the Octo item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSourceDates {
    pub source_kind: String,
    pub item_type: ItemType,
    pub source_id: String,
    pub added_ms: Option<i64>,
    pub birth_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RekeyOutcome {
    pub annotations_rekeyed: usize,
    pub playlist_entries_rekeyed: usize,
    pub bookmarks_rekeyed: usize,
    pub play_queues_rekeyed: usize,
    pub shares_rekeyed: usize,
    pub scrobbles_rekeyed: usize,
    pub aliases_marked: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingFavoriteRecord {
    pub track: ExternalTrackRecord,
    pub rating: i32,
    pub starred_utc: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindExternalOutcome {
    pub bound: bool,
    pub playlist_entries_upgraded: usize,
    pub playlists_touched: usize,
    pub favorites_promoted: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HybridProgress {
    pub owned_count: usize,
    pub streaming_count: usize,
    pub pending_favorites: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationJobRecord {
    pub job_id: String,
    pub source_kind: String,
    pub source_label: String,
    pub status: String,
    pub phase: String,
    pub total_items: usize,
    pub processed_items: usize,
    pub pre_snapshot_id: Option<String>,
    pub report_json: Option<String>,
    pub started_utc: String,
    pub updated_utc: String,
    pub finished_utc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationJobItemError {
    pub phase: String,
    pub item_key: String,
    pub item_label: String,
    pub error_message: String,
}

fn read_external_track_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ExternalTrackRecord> {
    Ok(ExternalTrackRecord {
        ext_id: row.get(0)?,
        track_key: row.get(1)?,
        title: row.get(2)?,
        artist: row.get(3)?,
        album: row.get(4)?,
        duration_secs: row.get(5)?,
        isrc: row.get(6)?,
        spotify_uri: row.get(7)?,
        youtube_video_id: row.get(8)?,
        source_kind: row.get(9)?,
        bound_song_id: row.get(10)?,
        bound_utc: row.get(11)?,
        created_utc: row.get(12)?,
        source_path: row.get(13)?,
        source_roots_json: row.get(14)?,
        path_prefix_from: row.get(15)?,
        path_prefix_to: row.get(16)?,
    })
}

fn read_pending_source_alias_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingSourceAliasRecord> {
    let raw_type: String = row.get(1)?;
    let item_type = ItemType::parse(&raw_type).unwrap_or(ItemType::Song);
    Ok(PendingSourceAliasRecord {
        source_kind: row.get(0)?,
        item_type,
        source_id: row.get(2)?,
        library_id: row.get(3)?,
        rel_path: row.get(4)?,
        title: row.get(5)?,
        artist: row.get(6)?,
        album: row.get(7)?,
        duration_secs: row.get(8)?,
        bound_id: row.get(9)?,
        bound_utc: row.get(10)?,
        created_utc: row.get(11)?,
    })
}

fn promote_pending_annotation(
    tx: &Connection,
    user: &str,
    song_id: &str,
    starred: bool,
    rating: i32,
    starred_utc: &str,
    play_count: i64,
    last_played_utc: Option<&str>,
) -> rusqlite::Result<()> {
    let starred_ts = if starred && !starred_utc.trim().is_empty() {
        Some(starred_utc)
    } else {
        None
    };
    let last_played = last_played_utc.map(str::trim).filter(|s| !s.is_empty());
    tx.execute(
        "INSERT INTO annotation (
             username, item_type, item_id, starred, starred_utc, rating, play_count, last_played_utc
         ) VALUES (?1, 'song', ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(username, item_type, item_id) DO UPDATE SET
             starred = MAX(annotation.starred, excluded.starred),
             starred_utc = CASE
                 WHEN MAX(annotation.starred, excluded.starred) != 0
                 THEN COALESCE(annotation.starred_utc, excluded.starred_utc)
                 ELSE annotation.starred_utc
             END,
             rating = CASE WHEN annotation.rating > 0 THEN annotation.rating ELSE excluded.rating END,
             play_count = MAX(annotation.play_count, excluded.play_count),
             last_played_utc = COALESCE(
                 MAX(annotation.last_played_utc, excluded.last_played_utc),
                 annotation.last_played_utc,
                 excluded.last_played_utc
             )",
        params![
            user,
            song_id,
            if starred { 1i64 } else { 0i64 },
            starred_ts,
            rating.clamp(0, 5),
            play_count.max(0),
            last_played,
        ],
    )?;
    Ok(())
}

/// Formats a UTC timestamp the one way this database writes it (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The JSON a smart playlist's widened rules are saved as, after the one checker and the
/// saved-playlist check.
pub(crate) fn saved_rules_json(rules: &Rules) -> Result<String, UserDataError> {
    validate(rules)?;
    check_use(rules, RuleUse::Saved)?;
    let json = rules.to_value().to_string();
    if json.len() > RULES_MAX_BYTES {
        return Err(RuleError::new(words::TOO_LONG).into());
    }
    Ok(json)
}

const BOUND_PLAYLIST_SQL: &str = "SELECT COALESCE(e.bound_song_id, t.song_id)
     FROM playlist_track t LEFT JOIN external_track e ON e.ext_id = t.song_id
     WHERE t.playlist_id = ?1
     ORDER BY t.position ASC";

fn read_ann_value(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<AnnValue> {
    match row.get_ref(index)? {
        rusqlite::types::ValueRef::Integer(number) => Ok(AnnValue::Int(number)),
        rusqlite::types::ValueRef::Text(text) => {
            Ok(AnnValue::Text(String::from_utf8_lossy(text).into_owned()))
        }
        other => Err(rusqlite::Error::InvalidColumnType(
            index,
            String::new(),
            other.data_type(),
        )),
    }
}

fn read_ann_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<AnnGroup> {
    Ok(AnnGroup {
        value: read_ann_value(row, 0)?,
        count: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
    })
}

/// One person's groups of a column through its index. `after`: `None` for the start,
/// `Some(inclusive)` to start at a value (`?3`); the limit is the last parameter.
pub(crate) fn annotation_groups_sql(column: AnnColumn, desc: bool, after: Option<bool>) -> String {
    let col = column.column();
    let index = column.index();
    let annotated = column.annotated();
    let dir = if desc { "DESC" } else { "ASC" };
    match after {
        None => format!(
            "SELECT {col}, count(*) FROM annotation INDEXED BY {index}
             WHERE username = ?1 AND item_type = ?2 AND {annotated}
             GROUP BY {col} ORDER BY {col} {dir} LIMIT ?3"
        ),
        Some(inclusive) => {
            let cmp = match (desc, inclusive) {
                (true, false) => "<",
                (true, true) => "<=",
                (false, false) => ">",
                (false, true) => ">=",
            };
            format!(
                "SELECT {col}, count(*) FROM annotation INDEXED BY {index}
                 WHERE username = ?1 AND item_type = ?2 AND {annotated} AND {col} {cmp} ?3
                 GROUP BY {col} ORDER BY {col} {dir} LIMIT ?4"
            )
        }
    }
}

/// One person's annotated items with a column value from `?3` to `?4`.
pub(crate) fn annotation_ids_sql(column: AnnColumn) -> String {
    let col = column.column();
    let annotated = column.annotated();
    format!(
        "SELECT {col}, item_id FROM annotation
         WHERE username = ?1 AND item_type = ?2 AND {annotated} AND {col} BETWEEN ?3 AND ?4
         ORDER BY {col} ASC, item_id ASC"
    )
}

/// One person's items with one column value (`?3`) by id; with `has_after`, past id `?4`.
pub(crate) fn annotation_group_ids_sql(column: AnnColumn, desc: bool, has_after: bool) -> String {
    let col = column.column();
    let dir = if desc { "DESC" } else { "ASC" };
    if has_after {
        let cmp = if desc { "<" } else { ">" };
        format!(
            "SELECT item_id FROM annotation
             WHERE username = ?1 AND item_type = ?2 AND {col} = ?3 AND item_id {cmp} ?4
             ORDER BY item_id {dir} LIMIT ?5"
        )
    } else {
        format!(
            "SELECT item_id FROM annotation
             WHERE username = ?1 AND item_type = ?2 AND {col} = ?3
             ORDER BY item_id {dir} LIMIT ?4"
        )
    }
}

fn generate_id(prefix: &str) -> String {
    format!("{prefix}-{}", hex::encode(rand::random::<[u8; 8]>()))
}

fn generate_share_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut out = String::with_capacity(10);
    for _ in 0..10 {
        let idx = rand::random_range(0..ALPHABET.len());
        out.push(char::from(ALPHABET[idx]));
    }
    out
}

fn bump_play_count(
    tx: &Connection,
    username: &str,
    item_type: &str,
    item_id: &str,
    played_utc: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO annotation (username, item_type, item_id, play_count, last_played_utc)
         VALUES (?1, ?2, ?3, 1, ?4)
         ON CONFLICT(username, item_type, item_id) DO UPDATE SET
             play_count = annotation.play_count + 1,
             last_played_utc = CASE
                 WHEN annotation.last_played_utc IS NULL OR excluded.last_played_utc > annotation.last_played_utc
                 THEN excluded.last_played_utc
                 ELSE annotation.last_played_utc
             END",
        params![username, item_type, item_id, played_utc],
    )?;
    Ok(())
}

fn read_annotation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserAnnotation> {
    Ok(UserAnnotation {
        item_id: row.get(0)?,
        starred: row.get::<_, i64>(1)? != 0,
        starred_utc: row.get(2)?,
        rating: row.get(3)?,
        play_count: row.get(4)?,
        last_played_utc: row.get(5)?,
    })
}

fn read_playlist_base(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlaylistRecord> {
    Ok(PlaylistRecord {
        id: row.get(0)?,
        owner: row.get(1)?,
        name: row.get(2)?,
        comment: row.get(3)?,
        public: row.get::<_, i64>(4)? != 0,
        rules_json: row.get(5)?,
        created_utc: row.get(6)?,
        updated_utc: row.get(7)?,
        song_ids: Vec::new(),
    })
}

/// A manual playlist's entries in order as `(song_id, added_utc)`, or None when there is no such
/// manual playlist (a smart playlist's entries are never moved or removed by hand).
fn playlist_rows(conn: &Connection, id: &str) -> rusqlite::Result<Option<Vec<(String, String)>>> {
    let known = conn
        .query_row(
            "SELECT 1 FROM playlist WHERE id = ?1 AND (rules_json IS NULL OR TRIM(rules_json) = '')",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !known {
        return Ok(None);
    }
    let mut stmt = conn
        .prepare("SELECT song_id, added_utc FROM playlist_track WHERE playlist_id = ?1 ORDER BY position")?;
    let rows = stmt
        .query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(rows))
}

/// Writes a playlist's entries again at positions 0, 1, 2 and so on.
fn rewrite_playlist_rows(
    conn: &Connection,
    id: &str,
    entries: &[(String, String)],
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM playlist_track WHERE playlist_id = ?1", [id])?;
    for (position, (song_id, added)) in entries.iter().enumerate() {
        conn.execute(
            "INSERT INTO playlist_track (playlist_id, position, song_id, added_utc) VALUES (?1, ?2, ?3, ?4)",
            params![id, position as i64, song_id, added],
        )?;
    }
    conn.execute(
        "UPDATE playlist SET updated_utc = ?2 WHERE id = ?1",
        params![id, now],
    )?;
    Ok(())
}

fn load_playlist_track_ids(conn: &Connection, playlist_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT song_id FROM playlist_track WHERE playlist_id = ?1 ORDER BY position ASC")?;
    let ids = stmt
        .query_map([playlist_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn read_share_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ShareRecord> {
    let ids_json: String = row.get(3)?;
    let entry_ids: Vec<String> = serde_json::from_str(&ids_json).unwrap_or_default();
    Ok(ShareRecord {
        id: row.get(0)?,
        owner: row.get(1)?,
        description: row.get(2)?,
        entry_ids,
        expires_utc: row.get(4)?,
        visit_count: row.get(5)?,
        created_utc: row.get(6)?,
        updated_utc: row.get(7)?,
        downloadable: row.get::<_, i64>(8)? != 0,
        last_visited_utc: row.get(9)?,
    })
}

/// Every dated play kept for one person, so a play already there is not added again. Two dates in
/// the same second are one play, since other services keep no finer time.
pub struct PlaySet {
    username: String,
    plays: HashSet<(String, String)>,
}

fn to_the_second(played_utc: &str) -> String {
    played_utc.get(..19).unwrap_or(played_utc).to_string()
}

impl PlaySet {
    pub fn read(conn: &Connection, username: &str) -> rusqlite::Result<PlaySet> {
        let plays = conn
            .prepare("SELECT song_id, played_utc FROM scrobble_history WHERE username = ?1")?
            .query_map([username], |row| {
                Ok((row.get(0)?, to_the_second(&row.get::<_, String>(1)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(PlaySet {
            username: username.to_string(),
            plays,
        })
    }

    /// Adds the `(song id, time)` plays that are new, and answers how many were.
    pub fn add(&mut self, conn: &Connection, plays: &[(String, String)]) -> rusqlite::Result<usize> {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO scrobble_history (username, song_id, played_utc) VALUES (?1, ?2, ?3)",
        )?;
        let mut added = 0;
        for (song_id, played_utc) in plays {
            if self.plays.insert((song_id.clone(), to_the_second(played_utc))) {
                stmt.execute(params![self.username, song_id, played_utc])?;
                added += 1;
            }
        }
        Ok(added)
    }
}

/// What one person's `annotation` row says about an item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnnotationCells {
    pub starred: bool,
    pub starred_utc: Option<String>,
    pub rating: i32,
    pub rated_utc: Option<String>,
    pub play_count: i64,
    pub last_played_utc: Option<String>,
}

impl AnnotationCells {
    /// The cells `starred, starred_utc, rating, play_count, last_played_utc, rated_utc` from
    /// column `at` on.
    fn read(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Self> {
        let date = |index: usize| -> rusqlite::Result<Option<String>> {
            Ok(row
                .get::<_, Option<String>>(index)?
                .filter(|text| !text.trim().is_empty()))
        };
        Ok(AnnotationCells {
            starred: row.get::<_, i64>(at)? != 0,
            starred_utc: date(at + 1)?,
            rating: row.get(at + 2)?,
            play_count: row.get(at + 3)?,
            last_played_utc: date(at + 4)?,
            rated_utc: date(at + 5)?,
        })
    }

    pub fn of(conn: &Connection, user: &str, kind: &str, id: &str) -> rusqlite::Result<Option<Self>> {
        conn.prepare_cached(
            "SELECT starred, starred_utc, rating, play_count, last_played_utc, rated_utc
             FROM annotation
             WHERE username = ?1 AND item_type = ?2 AND item_id = ?3",
        )?
        .query_row(params![user, kind, id], |row| Self::read(row, 0))
        .optional()
    }

    pub fn put(&self, conn: &Connection, user: &str, kind: &str, id: &str) -> rusqlite::Result<()> {
        conn.prepare_cached(
            "INSERT INTO annotation (
                 username, item_type, item_id, starred, starred_utc,
                 rating, play_count, last_played_utc, rated_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(username, item_type, item_id) DO UPDATE SET
                 starred = excluded.starred,
                 starred_utc = excluded.starred_utc,
                 rating = excluded.rating,
                 play_count = excluded.play_count,
                 last_played_utc = excluded.last_played_utc,
                 rated_utc = excluded.rated_utc",
        )?
        .execute(params![
            user,
            kind,
            id,
            i64::from(self.starred),
            self.starred_utc,
            self.rating,
            self.play_count,
            self.last_played_utc,
            self.rated_utc,
        ])?;
        Ok(())
    }

    /// Two rows that turned out to be one item's: starred if either was, since the earlier time;
    /// the higher rating with its date; the higher play count; the later play.
    pub fn joined(self, other: Self) -> Self {
        let starred = self.starred || other.starred;
        let rated_utc = match self.rating.cmp(&other.rating) {
            std::cmp::Ordering::Greater => self.rated_utc,
            std::cmp::Ordering::Less => other.rated_utc,
            std::cmp::Ordering::Equal => later_utc(self.rated_utc, other.rated_utc),
        };
        AnnotationCells {
            starred,
            starred_utc: starred
                .then(|| earlier_utc(self.starred_utc, other.starred_utc))
                .flatten(),
            rating: self.rating.max(other.rating),
            rated_utc,
            play_count: self.play_count.max(other.play_count),
            last_played_utc: later_utc(self.last_played_utc, other.last_played_utc),
        }
    }
}

fn flatten_write_result<T>(
    outcome: Result<Result<T, UserDataError>, StoreError>,
) -> Result<T, UserDataError> {
    match outcome {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(e) => Err(UserDataError::from(e)),
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    #[tokio::test]
    async fn migration_job_retains_newest_50_cascading_errors_and_purge_user_clears_version_map() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());

        store.annotation_changed("alice");
        assert!(store.versions.users.lock().contains_key("alice"));
        store.purge_user("alice").await.expect("purge user");
        assert!(
            !store.versions.users.lock().contains_key("alice"),
            "deleted user must be removed from versions.users"
        );

        for i in 0..60usize {
            let job = MigrationJobRecord {
                job_id: format!("job-{i:03}"),
                source_kind: "csv".to_string(),
                source_label: format!("Import {i}"),
                status: "done".to_string(),
                phase: "complete".to_string(),
                total_items: 1,
                processed_items: 1,
                pre_snapshot_id: None,
                report_json: None,
                started_utc: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),
                updated_utc: format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60),
                finished_utc: Some(format!("2026-01-01T00:{:02}:{:02}Z", i / 60, i % 60)),
            };
            let errs = vec![MigrationJobItemError {
                phase: "match".to_string(),
                item_key: format!("k-{i}"),
                item_label: format!("Track {i}"),
                error_message: "unmatched".to_string(),
            }];
            store
                .record_migration_job(job, &errs)
                .await
                .expect("record migration job");
        }

        let live = store.live_store().expect("store open");
        let (job_count, err_count): (i64, i64) = live
            .read(|conn| {
                let jobs: i64 = conn.query_row("SELECT COUNT(*) FROM migration_job", [], |r| r.get(0))?;
                let errs: i64 =
                    conn.query_row("SELECT COUNT(*) FROM migration_item_error", [], |r| r.get(0))?;
                Ok((jobs, errs))
            })
            .await
            .expect("counts");
        assert_eq!(job_count, 50);
        assert_eq!(err_count, 50);

        let listed = store.list_migration_jobs(50).await.expect("list jobs");
        assert_eq!(listed.len(), 50);
        assert_eq!(listed[0].job_id, "job-059");
        assert_eq!(listed[49].job_id, "job-010");
        store.close().await;
    }

    #[tokio::test]
    async fn external_track_v6_path_columns_and_pending_play_count_promote_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());

        let track = ExternalTrackRecord {
            ext_id: "ext-v6-1".to_string(),
            track_key: "key-v6-1".to_string(),
            title: "Everything In Its Right Place".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            duration_secs: Some(251),
            isrc: None,
            spotify_uri: None,
            youtube_video_id: None,
            source_kind: "plex".to_string(),
            bound_song_id: None,
            bound_utc: None,
            created_utc: "2026-12-10T00:00:00Z".to_string(),
            source_path: Some("/data/music/Radiohead/Kid A/01.flac".to_string()),
            source_roots_json: Some(r#"["/data/music"]"#.to_string()),
            path_prefix_from: Some("/data/music".to_string()),
            path_prefix_to: Some(String::new()),
        };
        store
            .upsert_external_tracks(std::slice::from_ref(&track))
            .await
            .expect("upsert");

        let update_with_nones = ExternalTrackRecord {
            source_path: None,
            source_roots_json: None,
            path_prefix_from: None,
            path_prefix_to: None,
            ..track
        };
        store
            .upsert_external_tracks(&[update_with_nones])
            .await
            .expect("conflict preserves path fields");
        let fetched = store
            .get_external_track("ext-v6-1")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(
            fetched.source_path.as_deref(),
            Some("/data/music/Radiohead/Kid A/01.flac")
        );
        assert_eq!(fetched.source_roots_json.as_deref(), Some(r#"["/data/music"]"#));
        assert_eq!(fetched.path_prefix_from.as_deref(), Some("/data/music"));
        assert_eq!(fetched.path_prefix_to.as_deref(), Some(""));

        store
            .upsert_pending_annotation(
                "alice",
                "ext-v6-1",
                false,
                0,
                19,
                None,
                Some("2026-12-09T12:00:00Z"),
            )
            .await
            .expect("play count only pending annotation");

        assert!(
            store
                .list_pending_favorites("alice")
                .await
                .expect("list")
                .is_empty(),
            "play-count-only pending row must not appear in Favorites"
        );
        let progress = store.hybrid_progress().await.expect("progress");
        assert_eq!(progress.pending_favorites, 0);

        store
            .upsert_pending_annotation(
                "alice",
                "ext-v6-1",
                true,
                4,
                7,
                Some("2026-12-08T00:00:00Z"),
                Some("2026-12-10T06:00:00Z"),
            )
            .await
            .expect("merge star and rating");
        assert_eq!(store.list_pending_favorites("alice").await.unwrap().len(), 1);
        assert_eq!(store.hybrid_progress().await.unwrap().pending_favorites, 1);

        store
            .unstar_pending_favorite("alice", "ext-v6-1")
            .await
            .expect("unstar");
        assert!(store.list_pending_favorites("alice").await.unwrap().is_empty());

        store
            .set_pending_favorite_rating("alice", "ext-v6-1", 0, "2026-12-10T07:00:00Z")
            .await
            .expect("clear rating");
        store
            .unstar_pending_favorite("alice", "ext-v6-1")
            .await
            .expect("unstar again keeps play count");

        let bound = store
            .bind_external_track("ext-v6-1", "octo-song-1", "2026-12-10T08:00:00Z")
            .await
            .expect("bind");
        assert!(bound.bound);
        assert_eq!(bound.favorites_promoted, 1);

        let ann = store
            .get_annotation("alice", ItemType::Song, "octo-song-1")
            .await
            .expect("get ann")
            .expect("promoted annotation");
        assert!(!ann.starred);
        assert_eq!(ann.rating, 0);
        assert_eq!(ann.play_count, 19);
        assert_eq!(ann.last_played_utc.as_deref(), Some("2026-12-10T06:00:00.000Z"));
        store.close().await;
    }

    #[tokio::test]
    async fn pending_source_aliases_and_atomic_rekey_merge_all_tables_idempotently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());

        let aliases = vec![
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "nd-song-1".to_string(),
                library_id: 1,
                rel_path: "Radiohead/Kid A/01.flac".to_string(),
                title: "Everything In Its Right Place".to_string(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                duration_secs: Some(251),
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "same-song-id".to_string(),
                library_id: 1,
                rel_path: "Radiohead/Kid A/02.flac".to_string(),
                title: "Kid A".to_string(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                duration_secs: Some(284),
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Album,
                source_id: "nd-album-1".to_string(),
                library_id: 1,
                rel_path: "Radiohead/Kid A".to_string(),
                title: String::new(),
                artist: "Radiohead".to_string(),
                album: "Kid A".to_string(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Artist,
                source_id: "nd-artist-1".to_string(),
                library_id: 1,
                rel_path: String::new(),
                title: String::new(),
                artist: "Radiohead".to_string(),
                album: String::new(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
        ];
        assert_eq!(store.upsert_pending_source_aliases(&aliases).await.unwrap(), 4);
        assert_eq!(store.list_unbound_source_aliases().await.unwrap().len(), 4);

        store
            .upsert_annotations_batch(
                "alice",
                ItemType::Song,
                &[
                    UserAnnotation {
                        item_id: "nd-song-1".to_string(),
                        starred: true,
                        starred_utc: Some("2026-11-01T00:00:00Z".to_string()),
                        rating: 5,
                        play_count: 14,
                        last_played_utc: Some("2026-12-01T00:00:00Z".to_string()),
                    },
                    UserAnnotation {
                        item_id: "octo-song-1".to_string(),
                        starred: false,
                        starred_utc: None,
                        rating: 3,
                        play_count: 8,
                        last_played_utc: Some("2026-12-05T00:00:00Z".to_string()),
                    },
                ],
            )
            .await
            .unwrap();
        store
            .upsert_annotations_batch(
                "alice",
                ItemType::Album,
                &[UserAnnotation {
                    item_id: "nd-album-1".to_string(),
                    starred: true,
                    starred_utc: Some("2026-11-02T00:00:00Z".to_string()),
                    rating: 4,
                    play_count: 6,
                    last_played_utc: None,
                }],
            )
            .await
            .unwrap();
        store
            .upsert_annotations_batch(
                "alice",
                ItemType::Artist,
                &[UserAnnotation {
                    item_id: "nd-artist-1".to_string(),
                    starred: true,
                    starred_utc: Some("2026-11-03T00:00:00Z".to_string()),
                    rating: 5,
                    play_count: 20,
                    last_played_utc: None,
                }],
            )
            .await
            .unwrap();

        let pl = store
            .create_manual_playlist(
                "alice",
                "Mix",
                "",
                false,
                vec![
                    "nd-song-1".to_string(),
                    "octo-song-1".to_string(),
                    "other-song".to_string(),
                ],
                "2026-12-01T00:00:00Z",
            )
            .await
            .unwrap();
        let pl2 = store
            .create_manual_playlist(
                "bob",
                "Bob Mix",
                "",
                false,
                vec!["nd-song-1".to_string()],
                "2026-12-01T00:00:00Z",
            )
            .await
            .unwrap();

        store
            .upsert_bookmark("alice", "nd-song-1", 12_000, "Old", "2026-12-01T00:00:00Z")
            .await
            .unwrap();
        store
            .upsert_bookmark("alice", "octo-song-1", 45_000, "Existing", "2026-12-02T00:00:00Z")
            .await
            .unwrap();
        store
            .upsert_bookmark("bob", "nd-song-1", 9_000, "Bob", "2026-12-01T00:00:00Z")
            .await
            .unwrap();

        store
            .save_play_queue(PlayQueueRecord {
                username: "alice".to_string(),
                current_id: Some("nd-song-1".to_string()),
                current_index: Some(0),
                position_ms: 5_000,
                changed_by: "Web".to_string(),
                changed_utc: "2026-12-01T00:00:00Z".to_string(),
                song_ids: vec!["nd-song-1".to_string(), "other-song".to_string()],
            })
            .await
            .unwrap();

        let share = store
            .create_share(
                "alice",
                "Favorites",
                vec![
                    "nd-song-1".to_string(),
                    "octo-song-1".to_string(),
                    "nd-album-1".to_string(),
                    "nd-artist-1".to_string(),
                ],
                None,
                true,
                "2026-12-01T00:00:00Z",
            )
            .await
            .unwrap();

        store
            .insert_scrobble_history_dedup(
                "alice",
                &[("nd-song-1".to_string(), "2026-12-01T10:00:00Z".to_string())],
            )
            .await
            .unwrap();

        let ann_ver_before = store.annotation_version("alice");
        let pl_ver_before = store.playlist_version();

        let bindings = vec![
            (
                "navidrome".to_string(),
                ItemType::Song,
                "nd-song-1".to_string(),
                "octo-song-1".to_string(),
            ),
            (
                "navidrome".to_string(),
                ItemType::Song,
                "same-song-id".to_string(),
                "same-song-id".to_string(),
            ),
            (
                "navidrome".to_string(),
                ItemType::Album,
                "nd-album-1".to_string(),
                "octo-album-1".to_string(),
            ),
            (
                "navidrome".to_string(),
                ItemType::Artist,
                "nd-artist-1".to_string(),
                "octo-artist-1".to_string(),
            ),
        ];

        let out = store
            .rekey_migrated_entities(&bindings, "2026-12-10T12:00:00Z")
            .await
            .expect("rekey");
        assert_eq!(out.aliases_marked, 4);
        assert_eq!(out.annotations_rekeyed, 3);
        assert_eq!(out.playlist_entries_rekeyed, 2);
        assert_eq!(out.bookmarks_rekeyed, 2);
        assert_eq!(out.play_queues_rekeyed, 1);
        assert_eq!(out.shares_rekeyed, 1);
        assert_eq!(out.scrobbles_rekeyed, 1);

        assert_ne!(store.annotation_version("alice"), ann_ver_before);
        assert_ne!(store.playlist_version(), pl_ver_before);
        assert!(store.list_unbound_source_aliases().await.unwrap().is_empty());

        assert_eq!(
            store.upsert_pending_source_aliases(&aliases).await.unwrap(),
            0,
            "re-upserting bound aliases must not erase bound_id"
        );
        assert!(store.list_unbound_source_aliases().await.unwrap().is_empty());

        let song_ann = store
            .get_annotation("alice", ItemType::Song, "octo-song-1")
            .await
            .unwrap()
            .expect("merged song annotation");
        assert!(song_ann.starred);
        assert_eq!(song_ann.starred_utc.as_deref(), Some("2026-11-01T00:00:00.000Z"));
        assert_eq!(song_ann.rating, 5);
        assert_eq!(song_ann.play_count, 14);
        assert_eq!(
            song_ann.last_played_utc.as_deref(),
            Some("2026-12-05T00:00:00.000Z")
        );
        assert!(
            store
                .get_annotation("alice", ItemType::Song, "nd-song-1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .get_annotation("alice", ItemType::Album, "octo-album-1")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .get_annotation("alice", ItemType::Artist, "octo-artist-1")
                .await
                .unwrap()
                .is_some()
        );

        let pl_after = store.get_playlist(&pl.id).await.unwrap().unwrap();
        assert_eq!(pl_after.song_ids, vec!["octo-song-1", "other-song"]);
        assert_eq!(
            pl_after.updated_utc, pl.updated_utc,
            "finding its songs is not an edit of the playlist"
        );
        let pl2_after = store.get_playlist(&pl2.id).await.unwrap().unwrap();
        assert_eq!(pl2_after.song_ids, vec!["octo-song-1"]);

        let alice_bms = store.list_bookmarks("alice").await.unwrap();
        assert_eq!(alice_bms.len(), 1);
        assert_eq!(alice_bms[0].song_id, "octo-song-1");
        assert_eq!(alice_bms[0].position_ms, 45_000);
        let bob_bms = store.list_bookmarks("bob").await.unwrap();
        assert_eq!(bob_bms.len(), 1);
        assert_eq!(bob_bms[0].song_id, "octo-song-1");
        assert_eq!(bob_bms[0].position_ms, 9_000);

        let pq = store.get_play_queue("alice").await.unwrap().unwrap();
        assert_eq!(pq.current_id.as_deref(), Some("octo-song-1"));
        assert_eq!(pq.song_ids, vec!["octo-song-1", "other-song"]);

        let share_after = store.get_share(&share.id).await.unwrap().unwrap();
        assert_eq!(
            share_after.entry_ids,
            vec!["octo-song-1", "octo-album-1", "octo-artist-1"]
        );

        let repeat = store
            .rekey_migrated_entities(&bindings, "2026-12-10T13:00:00Z")
            .await
            .expect("repeat rekey");
        assert_eq!(repeat, RekeyOutcome::default());
        assert_eq!(
            store
                .get_annotation("alice", ItemType::Song, "octo-song-1")
                .await
                .unwrap()
                .unwrap()
                .play_count,
            14
        );
        store.close().await;
    }

    #[tokio::test]
    async fn a_play_kept_in_another_format_is_not_added_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());
        let plays = |at: &[&str]| -> Vec<(String, String)> {
            at.iter().map(|at| ("s1".to_string(), at.to_string())).collect()
        };
        let first = plays(&["2025-05-01T10:20:00.532Z", "2025-05-01 11:20"]);
        assert_eq!(
            store
                .insert_scrobble_history_dedup("alice", &first)
                .await
                .unwrap(),
            2
        );
        let again = plays(&[
            "2025-05-01T10:20:00+00:00",
            "2025-05-01T11:20:00Z",
            "2025-05-01T10:20:01Z",
        ]);
        assert_eq!(
            store
                .insert_scrobble_history_dedup("alice", &again)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn rekey_migrated_entities_collapses_chains_drops_cycles_and_dedups_sources() {
        async fn run_chain_case(order_reversed: bool) {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = UserDataStore::new(dir.path());
            let aliases = vec![
                PendingSourceAliasRecord {
                    source_kind: "navidrome".to_string(),
                    item_type: ItemType::Song,
                    source_id: "id-a".to_string(),
                    library_id: 1,
                    rel_path: "a.flac".to_string(),
                    title: "A".to_string(),
                    artist: "Art".to_string(),
                    album: "Alb".to_string(),
                    duration_secs: None,
                    bound_id: None,
                    bound_utc: None,
                    created_utc: "2026-12-10T00:00:00Z".to_string(),
                },
                PendingSourceAliasRecord {
                    source_kind: "navidrome".to_string(),
                    item_type: ItemType::Song,
                    source_id: "id-b".to_string(),
                    library_id: 1,
                    rel_path: "b.flac".to_string(),
                    title: "B".to_string(),
                    artist: "Art".to_string(),
                    album: "Alb".to_string(),
                    duration_secs: None,
                    bound_id: None,
                    bound_utc: None,
                    created_utc: "2026-12-10T00:00:00Z".to_string(),
                },
            ];
            store.upsert_pending_source_aliases(&aliases).await.unwrap();
            store
                .upsert_annotations_batch(
                    "alice",
                    ItemType::Song,
                    &[
                        UserAnnotation {
                            item_id: "id-a".to_string(),
                            starred: true,
                            starred_utc: Some("2026-11-01T00:00:00Z".to_string()),
                            rating: 5,
                            play_count: 11,
                            last_played_utc: Some("2026-12-01T00:00:00Z".to_string()),
                        },
                        UserAnnotation {
                            item_id: "id-b".to_string(),
                            starred: false,
                            starred_utc: None,
                            rating: 4,
                            play_count: 27,
                            last_played_utc: Some("2026-12-05T00:00:00Z".to_string()),
                        },
                    ],
                )
                .await
                .unwrap();
            let pl = store
                .create_manual_playlist(
                    "alice",
                    "Chain Mix",
                    "",
                    false,
                    vec!["id-a".to_string(), "id-b".to_string(), "id-keep".to_string()],
                    "2026-12-01T00:00:00Z",
                )
                .await
                .unwrap();
            store
                .upsert_bookmark("alice", "id-a", 12_000, "A", "2026-12-01T00:00:00Z")
                .await
                .unwrap();
            store
                .save_play_queue(PlayQueueRecord {
                    username: "alice".to_string(),
                    current_id: Some("id-a".to_string()),
                    current_index: Some(0),
                    position_ms: 1_000,
                    changed_by: "Web".to_string(),
                    changed_utc: "2026-12-01T00:00:00Z".to_string(),
                    song_ids: vec!["id-a".to_string(), "id-b".to_string()],
                })
                .await
                .unwrap();
            let share = store
                .create_share(
                    "alice",
                    "Chain Share",
                    vec!["id-a".to_string(), "id-b".to_string()],
                    None,
                    true,
                    "2026-12-01T00:00:00Z",
                )
                .await
                .unwrap();
            store
                .insert_scrobble_history_dedup(
                    "alice",
                    &[
                        ("id-a".to_string(), "2026-12-01T01:00:00Z".to_string()),
                        ("id-b".to_string(), "2026-12-01T02:00:00Z".to_string()),
                    ],
                )
                .await
                .unwrap();

            let bindings = if order_reversed {
                vec![
                    (
                        "navidrome".to_string(),
                        ItemType::Song,
                        "id-b".to_string(),
                        "id-c".to_string(),
                    ),
                    (
                        "navidrome".to_string(),
                        ItemType::Song,
                        "id-a".to_string(),
                        "id-b".to_string(),
                    ),
                ]
            } else {
                vec![
                    (
                        "navidrome".to_string(),
                        ItemType::Song,
                        "id-a".to_string(),
                        "id-b".to_string(),
                    ),
                    (
                        "navidrome".to_string(),
                        ItemType::Song,
                        "id-b".to_string(),
                        "id-c".to_string(),
                    ),
                ]
            };

            let out = store
                .rekey_migrated_entities(&bindings, "2026-12-10T12:00:00Z")
                .await
                .expect("chain rekey");
            assert_eq!(out.aliases_marked, 2);
            assert!(store.list_unbound_source_aliases().await.unwrap().is_empty());

            let ann_c = store
                .get_annotation("alice", ItemType::Song, "id-c")
                .await
                .unwrap()
                .expect("collapsed annotation on id-c");
            assert!(ann_c.starred);
            assert_eq!(ann_c.rating, 5);
            assert_eq!(ann_c.play_count, 27);
            assert_eq!(ann_c.last_played_utc.as_deref(), Some("2026-12-05T00:00:00.000Z"));
            assert!(
                store
                    .get_annotation("alice", ItemType::Song, "id-a")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                store
                    .get_annotation("alice", ItemType::Song, "id-b")
                    .await
                    .unwrap()
                    .is_none()
            );

            let pl_after = store.get_playlist(&pl.id).await.unwrap().unwrap();
            assert_eq!(pl_after.song_ids, vec!["id-c", "id-keep"]);
            let bms = store.list_bookmarks("alice").await.unwrap();
            assert_eq!(bms.len(), 1);
            assert_eq!(bms[0].song_id, "id-c");
            let pq = store.get_play_queue("alice").await.unwrap().unwrap();
            assert_eq!(pq.current_id.as_deref(), Some("id-c"));
            assert_eq!(pq.song_ids, vec!["id-c", "id-c"]);
            let share_after = store.get_share(&share.id).await.unwrap().unwrap();
            assert_eq!(share_after.entry_ids, vec!["id-c"]);
            assert_eq!(out.scrobbles_rekeyed, 2);

            store.close().await;
        }

        run_chain_case(false).await;
        run_chain_case(true).await;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());
        let aliases = vec![
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "cyc-a".to_string(),
                library_id: 1,
                rel_path: "ca.flac".to_string(),
                title: "CA".to_string(),
                artist: "Art".to_string(),
                album: "Alb".to_string(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "cyc-b".to_string(),
                library_id: 1,
                rel_path: "cb.flac".to_string(),
                title: "CB".to_string(),
                artist: "Art".to_string(),
                album: "Alb".to_string(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "navidrome".to_string(),
                item_type: ItemType::Song,
                source_id: "dup-old".to_string(),
                library_id: 1,
                rel_path: "dup.flac".to_string(),
                title: "Dup".to_string(),
                artist: "Art".to_string(),
                album: "Alb".to_string(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
            PendingSourceAliasRecord {
                source_kind: "plex".to_string(),
                item_type: ItemType::Song,
                source_id: "dup-old".to_string(),
                library_id: 1,
                rel_path: "dup.flac".to_string(),
                title: "Dup".to_string(),
                artist: "Art".to_string(),
                album: "Alb".to_string(),
                duration_secs: None,
                bound_id: None,
                bound_utc: None,
                created_utc: "2026-12-10T00:00:00Z".to_string(),
            },
        ];
        store.upsert_pending_source_aliases(&aliases).await.unwrap();
        store
            .upsert_annotations_batch(
                "alice",
                ItemType::Song,
                &[
                    UserAnnotation {
                        item_id: "cyc-a".to_string(),
                        starred: true,
                        starred_utc: None,
                        rating: 5,
                        play_count: 9,
                        last_played_utc: None,
                    },
                    UserAnnotation {
                        item_id: "cyc-b".to_string(),
                        starred: true,
                        starred_utc: None,
                        rating: 4,
                        play_count: 7,
                        last_played_utc: None,
                    },
                    UserAnnotation {
                        item_id: "dup-old".to_string(),
                        starred: true,
                        starred_utc: None,
                        rating: 5,
                        play_count: 33,
                        last_played_utc: None,
                    },
                ],
            )
            .await
            .unwrap();
        let pl = store
            .create_manual_playlist(
                "alice",
                "Cycle Mix",
                "",
                false,
                vec!["cyc-a".to_string(), "cyc-b".to_string(), "dup-old".to_string()],
                "2026-12-01T00:00:00Z",
            )
            .await
            .unwrap();

        let bindings = vec![
            (
                "navidrome".to_string(),
                ItemType::Song,
                "cyc-a".to_string(),
                "cyc-b".to_string(),
            ),
            (
                "navidrome".to_string(),
                ItemType::Song,
                "cyc-b".to_string(),
                "cyc-a".to_string(),
            ),
            (
                "navidrome".to_string(),
                ItemType::Song,
                "dup-old".to_string(),
                "dup-first-winner".to_string(),
            ),
            (
                "plex".to_string(),
                ItemType::Song,
                "dup-old".to_string(),
                "dup-second-loser".to_string(),
            ),
        ];

        let out = store
            .rekey_migrated_entities(&bindings, "2026-12-10T14:00:00Z")
            .await
            .expect("cycle and dup rekey");
        assert_eq!(out.aliases_marked, 2);
        assert_eq!(out.annotations_rekeyed, 1);

        let cyc_a = store
            .get_annotation("alice", ItemType::Song, "cyc-a")
            .await
            .unwrap()
            .expect("cyc-a preserved untouched");
        assert_eq!(cyc_a.play_count, 9);
        let cyc_b = store
            .get_annotation("alice", ItemType::Song, "cyc-b")
            .await
            .unwrap()
            .expect("cyc-b preserved untouched");
        assert_eq!(cyc_b.play_count, 7);

        let dup_win = store
            .get_annotation("alice", ItemType::Song, "dup-first-winner")
            .await
            .unwrap()
            .expect("first binding wins for duplicate old_id");
        assert_eq!(dup_win.play_count, 33);
        assert!(
            store
                .get_annotation("alice", ItemType::Song, "dup-second-loser")
                .await
                .unwrap()
                .is_none()
        );
        let pl_after = store.get_playlist(&pl.id).await.unwrap().unwrap();
        assert_eq!(pl_after.song_ids, vec!["cyc-a", "cyc-b", "dup-first-winner"]);

        let remaining_unbound = store.list_unbound_source_aliases().await.unwrap();
        assert_eq!(remaining_unbound.len(), 2);
        assert!(remaining_unbound.iter().all(|a| a.source_id.starts_with("cyc-")));

        let live = store.live_store().expect("live store");
        let bound_ids: Vec<(String, Option<String>)> = live
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT source_kind, bound_id
                     FROM pending_source_alias
                     WHERE source_id = 'dup-old'
                     ORDER BY source_kind ASC",
                )?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .await
            .unwrap();
        assert_eq!(
            bound_ids,
            vec![
                ("navidrome".to_string(), Some("dup-first-winner".to_string())),
                ("plex".to_string(), Some("dup-first-winner".to_string())),
            ]
        );
        store.close().await;
    }

    #[tokio::test]
    async fn upsert_external_tracks_updates_path_fields_while_unbound_and_preserves_after_bind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = UserDataStore::new(dir.path());

        let initial = ExternalTrackRecord {
            ext_id: "ext-remap-1".to_string(),
            track_key: "key-remap-1".to_string(),
            title: "Idioteque".to_string(),
            artist: "Radiohead".to_string(),
            album: "Kid A".to_string(),
            duration_secs: Some(309),
            isrc: None,
            spotify_uri: None,
            youtube_video_id: None,
            source_kind: "plex".to_string(),
            bound_song_id: None,
            bound_utc: None,
            created_utc: "2026-12-10T00:00:00Z".to_string(),
            source_path: Some("/old/path/01.flac".to_string()),
            source_roots_json: Some(r#"["/old"]"#.to_string()),
            path_prefix_from: Some("/old".to_string()),
            path_prefix_to: Some("sub".to_string()),
        };
        store
            .upsert_external_tracks(std::slice::from_ref(&initial))
            .await
            .unwrap();

        let revised_unbound = ExternalTrackRecord {
            source_path: Some("/mnt/user/data/media/music/01.flac".to_string()),
            source_roots_json: Some(r#"["/mnt/user/data/media/music"]"#.to_string()),
            path_prefix_from: Some("/mnt/user/data/media/music".to_string()),
            path_prefix_to: Some(String::new()),
            ..initial.clone()
        };
        store
            .upsert_external_tracks(std::slice::from_ref(&revised_unbound))
            .await
            .unwrap();
        let after_revise = store
            .get_external_track("ext-remap-1")
            .await
            .unwrap()
            .expect("exists");
        assert_eq!(
            after_revise.source_path.as_deref(),
            Some("/mnt/user/data/media/music/01.flac")
        );
        assert_eq!(
            after_revise.source_roots_json.as_deref(),
            Some(r#"["/mnt/user/data/media/music"]"#)
        );
        assert_eq!(
            after_revise.path_prefix_from.as_deref(),
            Some("/mnt/user/data/media/music")
        );
        assert_eq!(after_revise.path_prefix_to.as_deref(), Some(""));

        let no_prefix_update = ExternalTrackRecord {
            source_path: None,
            source_roots_json: None,
            path_prefix_from: None,
            path_prefix_to: Some("ignored-without-from".to_string()),
            ..initial.clone()
        };
        store
            .upsert_external_tracks(std::slice::from_ref(&no_prefix_update))
            .await
            .unwrap();
        let kept = store
            .get_external_track("ext-remap-1")
            .await
            .unwrap()
            .expect("exists");
        assert_eq!(kept.path_prefix_to.as_deref(), Some(""));

        store
            .bind_external_track("ext-remap-1", "octo-song-9", "2026-12-10T05:00:00Z")
            .await
            .unwrap();
        let post_bind_overwrite = ExternalTrackRecord {
            source_path: Some("/should/not/overwrite.flac".to_string()),
            source_roots_json: Some(r#"["/should"]"#.to_string()),
            path_prefix_from: Some("/should".to_string()),
            path_prefix_to: Some("bad".to_string()),
            ..initial
        };
        store
            .upsert_external_tracks(std::slice::from_ref(&post_bind_overwrite))
            .await
            .unwrap();
        let final_rec = store
            .get_external_track("ext-remap-1")
            .await
            .unwrap()
            .expect("exists");
        assert_eq!(
            final_rec.source_path.as_deref(),
            Some("/mnt/user/data/media/music/01.flac")
        );
        assert_eq!(
            final_rec.path_prefix_from.as_deref(),
            Some("/mnt/user/data/media/music")
        );
        assert_eq!(final_rec.path_prefix_to.as_deref(), Some(""));
        store.close().await;
    }
}
