//! SQLite persistence for Octo accounts, library assignments, and API keys (`accounts.db`).

use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use octo_store::{Migration, Schema, Store, StoreError};
use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::error::AccountError;

/// SQLite filename inside `<config_dir>`.
pub const ACCOUNTS_DB: &str = "accounts.db";

const MIGRATIONS: &[Migration] = &[
    Migration {
        to_version: 1,
        sql: "
        CREATE TABLE user (
            uk INTEGER PRIMARY KEY AUTOINCREMENT,
            id TEXT NOT NULL UNIQUE,
            username TEXT NOT NULL UNIQUE COLLATE NOCASE,
            display_name TEXT NOT NULL DEFAULT '',
            email TEXT NOT NULL DEFAULT '',
            is_admin INTEGER NOT NULL DEFAULT 0,
            disabled INTEGER NOT NULL DEFAULT 0,
            sealed_password TEXT NOT NULL,
            password_epoch INTEGER NOT NULL DEFAULT 1,
            roles_json TEXT NOT NULL,
            created_utc TEXT NOT NULL,
            updated_utc TEXT NOT NULL,
            last_login_utc TEXT
        );
        CREATE TABLE user_library (
            uk INTEGER NOT NULL REFERENCES user(uk) ON DELETE CASCADE,
            library_id INTEGER NOT NULL,
            PRIMARY KEY (uk, library_id)
        );
        CREATE TABLE api_key (
            id TEXT PRIMARY KEY,
            uk INTEGER NOT NULL REFERENCES user(uk) ON DELETE CASCADE,
            label TEXT NOT NULL,
            key_hash TEXT NOT NULL UNIQUE,
            key_prefix TEXT NOT NULL,
            created_utc TEXT NOT NULL,
            last_used_utc TEXT,
            revoked_utc TEXT
        );
        CREATE INDEX idx_api_key_uk ON api_key(uk);
    ",
    },
    Migration {
        to_version: 2,
        sql: "
        CREATE TABLE setting (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        ) STRICT;
    ",
    },
];

pub const ACCOUNTS_SCHEMA: Schema = Schema {
    version: 2,
    min_reader_version: 1,
    migrations: MIGRATIONS,
};

/// Per-user Subsonic/OpenSubsonic capability flags stored in `user.roles_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UserRoles {
    pub download_role: bool,
    pub upload_role: bool,
    pub playlist_role: bool,
    pub cover_art_role: bool,
    pub comment_role: bool,
    pub podcast_role: bool,
    pub stream_role: bool,
    pub jukebox_role: bool,
    pub share_role: bool,
    pub video_conversion_role: bool,
    pub scrobbling_enabled: bool,
    pub max_bit_rate: i32,
}

impl Default for UserRoles {
    fn default() -> Self {
        Self {
            download_role: true,
            upload_role: false,
            playlist_role: true,
            cover_art_role: true,
            comment_role: false,
            podcast_role: false,
            stream_role: true,
            jukebox_role: false,
            share_role: true,
            video_conversion_role: false,
            scrobbling_enabled: true,
            max_bit_rate: 0,
        }
    }
}

/// Safe public representation of a user account (never contains `sealed_password`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSummary {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub disabled: bool,
    pub roles: UserRoles,
    pub library_ids: Vec<i64>,
    pub api_key_count: usize,
    pub created_utc: String,
    pub updated_utc: String,
    pub last_login_utc: Option<String>,
}

/// Internal full database record for authentication and mutation checks.
#[derive(Debug, Clone)]
pub struct UserRecord {
    pub uk: i64,
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub disabled: bool,
    pub sealed_password: String,
    pub password_epoch: i64,
    pub roles: UserRoles,
    pub library_ids: Vec<i64>,
    pub api_key_count: usize,
    pub created_utc: String,
    pub updated_utc: String,
    pub last_login_utc: Option<String>,
}

impl UserRecord {
    pub fn to_summary(&self) -> UserSummary {
        UserSummary {
            id: self.id.clone(),
            username: self.username.clone(),
            display_name: self.display_name.clone(),
            email: self.email.clone(),
            is_admin: self.is_admin,
            disabled: self.disabled,
            roles: self.roles.clone(),
            library_ids: self.library_ids.clone(),
            api_key_count: self.api_key_count,
            created_utc: self.created_utc.clone(),
            updated_utc: self.updated_utc.clone(),
            last_login_utc: self.last_login_utc.clone(),
        }
    }
}

/// Public API key metadata returned by list endpoints (never exposes hash or raw secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyInfo {
    pub id: String,
    pub label: String,
    pub key_prefix: String,
    pub created_utc: String,
    pub last_used_utc: Option<String>,
    pub revoked_utc: Option<String>,
}

/// Returned once when a new API key is created; includes the plaintext `raw_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedApiKey {
    pub id: String,
    pub label: String,
    pub key_prefix: String,
    pub created_utc: String,
    pub last_used_utc: Option<String>,
    pub revoked_utc: Option<String>,
    pub raw_key: String,
}

/// Record returned when looking up an active API key during authentication.
#[derive(Debug, Clone)]
pub struct ApiKeyMatch {
    pub key_id: String,
    pub last_used_utc: Option<String>,
    pub user: UserRecord,
}

/// Fields for creating a new user row.
#[derive(Debug, Clone)]
pub struct NewUserRow {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub sealed_password: String,
    pub roles: UserRoles,
    pub library_ids: Vec<i64>,
    pub now_utc: String,
}

/// Fields for updating an existing user row.
#[derive(Debug, Clone, Default)]
pub struct UpdateUserPatch {
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub is_admin: Option<bool>,
    pub disabled: Option<bool>,
    pub sealed_password: Option<String>,
    pub roles: Option<UserRoles>,
    pub library_ids: Option<Vec<i64>>,
}

/// Outcome of an update, reporting whether dashboard sessions should be revoked.
#[derive(Debug, Clone)]
pub struct UpdatedUserOutcome {
    pub summary: UserSummary,
    pub revoke_sessions: bool,
}

/// Lazy `octo_store::Store` handle for `<config_dir>/accounts.db`.
pub struct AccountStore {
    db_path: PathBuf,
    live: RwLock<Option<Store>>,
    open_lock: Mutex<()>,
    /// Cached `(username, sealed_password)` of the first active admin for synchronous
    /// `NavidromeIdentityService::get_scan_auth()` lookups in Octo mode.
    cached_first_admin: RwLock<Option<(String, String)>>,
}

impl AccountStore {
    /// Constructs a handle pointing at `<config_dir>/accounts.db`. Does not touch disk until
    /// [`Self::ensure_open`] or [`Self::open_if_present`] is called.
    pub fn new(config_dir: &Path) -> Self {
        Self {
            db_path: crate::services::config_folder::at(config_dir, ACCOUNTS_DB),
            live: RwLock::new(None),
            open_lock: Mutex::new(()),
            cached_first_admin: RwLock::new(None),
        }
    }

    /// Returns the cached `(username, sealed_password)` of the first active admin, if loaded.
    pub fn cached_first_admin(&self) -> Option<(String, String)> {
        self.cached_first_admin.read().clone()
    }

    async fn refresh_first_admin(&self, store: &Store) {
        if let Ok(first) = store
            .read(|conn| {
                conn.query_row(
                    "SELECT username, sealed_password
                     FROM user
                     WHERE is_admin = 1 AND disabled = 0
                     ORDER BY uk ASC
                     LIMIT 1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
            })
            .await
        {
            *self.cached_first_admin.write() = first;
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.db_path.clone()
    }

    /// Returns the currently open `octo_store::Store`, if opened yet (for `BackupRegistry`).
    pub fn live_store(&self) -> Option<Store> {
        self.live.read().clone()
    }

    /// Returns `true` if `accounts.db` is already open or exists on disk.
    pub fn exists_or_open(&self) -> bool {
        self.live.read().is_some() || self.db_path.exists()
    }

    /// Opens `accounts.db` lazily and waits until the store is usable.
    pub async fn ensure_open(&self) -> Result<Store, AccountError> {
        let mut just_opened = false;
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
                    let opened = Store::open(&self.db_path, ACCOUNTS_SCHEMA)?;
                    *self.live.write() = Some(opened.clone());
                    just_opened = true;
                    opened
                }
            }
        };
        store.opened().await?;
        if just_opened {
            self.refresh_first_admin(&store).await;
        }
        Ok(store)
    }

    /// Cleanly closes `accounts.db` if it was opened.
    pub async fn close(&self) {
        *self.cached_first_admin.write() = None;
        let store = self.live.write().take();
        if let Some(store) = store {
            store.close().await;
        }
    }

    /// The keeper: the account whose marks Octo's library workers read and keep. Chosen once (the
    /// active admin named `preferred`, else the active admin with the lowest key) and kept in
    /// `setting`, so it stays the same across restarts for as long as it is an active admin.
    pub async fn keeper(&self, preferred: Option<String>) -> Result<Option<String>, AccountError> {
        let store = self.ensure_open().await?;
        let chosen = store
            .write(move |tx| {
                let active = |name: &str| -> rusqlite::Result<Option<String>> {
                    tx.query_row(
                        "SELECT username FROM user WHERE username = ?1 AND is_admin = 1 AND disabled = 0",
                        [name],
                        |row| row.get(0),
                    )
                    .optional()
                };
                let kept: Option<String> = tx
                    .query_row("SELECT value FROM setting WHERE key = 'keeper'", [], |row| row.get(0))
                    .optional()?;
                if let Some(kept) = kept.as_deref()
                    && let Some(name) = active(kept)?
                {
                    return Ok(Some(name));
                }
                let mut chosen = match preferred.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
                    Some(name) => active(name)?,
                    None => None,
                };
                if chosen.is_none() {
                    chosen = tx
                        .query_row(
                            "SELECT username FROM user WHERE is_admin = 1 AND disabled = 0 ORDER BY uk LIMIT 1",
                            [],
                            |row| row.get(0),
                        )
                        .optional()?;
                }
                if let Some(name) = &chosen {
                    tx.execute(
                        "INSERT INTO setting (key, value) VALUES ('keeper', ?1)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [name],
                    )?;
                }
                Ok(chosen)
            })
            .await?;
        Ok(chosen)
    }

    pub async fn user_count(&self) -> Result<usize, AccountError> {
        let store = self.ensure_open().await?;
        let count = store
            .read(|conn| conn.query_row("SELECT COUNT(*) FROM user", [], |row| row.get::<_, i64>(0)))
            .await?;
        Ok(count.max(0) as usize)
    }

    /// Atomically inserts the first owner account only if `user` has zero rows.
    pub async fn bootstrap_owner(&self, row: NewUserRow) -> Result<UserSummary, AccountError> {
        let store = self.ensure_open().await?;
        let outcome = store
            .write(move |tx| {
                let count: i64 = tx.query_row("SELECT COUNT(*) FROM user", [], |r| r.get(0))?;
                if count > 0 {
                    return Ok(Err(AccountError::AlreadyBootstrapped));
                }
                let summary = insert_user_in_tx(tx, &row)?;
                Ok(Ok(summary))
            })
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn create_user(&self, row: NewUserRow) -> Result<UserSummary, AccountError> {
        let store = self.ensure_open().await?;
        let username_for_err = row.username.clone();
        let outcome = store
            .write(move |tx| {
                let exists: Option<i64> = tx
                    .query_row(
                        "SELECT uk FROM user WHERE username = ?1",
                        params![row.username],
                        |r| r.get(0),
                    )
                    .optional()?;
                if exists.is_some() {
                    return Ok(Err(AccountError::UsernameTaken(row.username.clone())));
                }
                let summary = insert_user_in_tx(tx, &row)?;
                Ok(Ok(summary))
            })
            .await;
        let res = map_write_outcome(outcome, &username_for_err);
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn list_users(&self) -> Result<Vec<UserSummary>, AccountError> {
        let store = self.ensure_open().await?;
        let users = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT uk, id, username, display_name, email, is_admin, disabled,
                            sealed_password, password_epoch, roles_json,
                            created_utc, updated_utc, last_login_utc
                     FROM user
                     ORDER BY uk ASC",
                )?;
                let mut rows = stmt.query([])?;
                let mut records = Vec::new();
                while let Some(row) = rows.next()? {
                    records.push(read_user_row_base(row)?);
                }
                drop(rows);
                drop(stmt);
                let mut summaries = Vec::with_capacity(records.len());
                for mut rec in records {
                    hydrate_user_relations(conn, &mut rec)?;
                    summaries.push(rec.to_summary());
                }
                Ok(summaries)
            })
            .await?;
        Ok(users)
    }

    pub async fn get_by_id(&self, id: &str) -> Result<Option<UserRecord>, AccountError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let record = store
            .read(move |conn| load_user_by_column(conn, "id", &id))
            .await?;
        Ok(record)
    }

    pub async fn get_by_username(&self, username: &str) -> Result<Option<UserRecord>, AccountError> {
        let store = self.ensure_open().await?;
        let username = username.to_string();
        let record = store
            .read(move |conn| load_user_by_column(conn, "username", &username))
            .await?;
        Ok(record)
    }

    pub async fn update_user_by_id(
        &self,
        id: &str,
        patch: UpdateUserPatch,
        now_utc: String,
    ) -> Result<UpdatedUserOutcome, AccountError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let outcome = store
            .write(move |tx| update_user_in_tx(tx, "id", &id, patch, &now_utc))
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn update_user_by_username(
        &self,
        username: &str,
        patch: UpdateUserPatch,
        now_utc: String,
    ) -> Result<UpdatedUserOutcome, AccountError> {
        let store = self.ensure_open().await?;
        let username = username.to_string();
        let outcome = store
            .write(move |tx| update_user_in_tx(tx, "username", &username, patch, &now_utc))
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn set_password_by_id(
        &self,
        id: &str,
        sealed_password: String,
        now_utc: String,
    ) -> Result<String, AccountError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let outcome = store
            .write(move |tx| set_password_in_tx(tx, "id", &id, &sealed_password, &now_utc))
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn set_password_by_username(
        &self,
        username: &str,
        sealed_password: String,
        now_utc: String,
    ) -> Result<String, AccountError> {
        let store = self.ensure_open().await?;
        let username = username.to_string();
        let outcome = store
            .write(move |tx| set_password_in_tx(tx, "username", &username, &sealed_password, &now_utc))
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn delete_user_by_id(&self, id: &str) -> Result<String, AccountError> {
        let store = self.ensure_open().await?;
        let id = id.to_string();
        let outcome = store.write(move |tx| delete_user_in_tx(tx, "id", &id)).await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn delete_user_by_username(&self, username: &str) -> Result<String, AccountError> {
        let store = self.ensure_open().await?;
        let username = username.to_string();
        let outcome = store
            .write(move |tx| delete_user_in_tx(tx, "username", &username))
            .await;
        let res = map_write_outcome(outcome, "");
        if res.is_ok() {
            self.refresh_first_admin(&store).await;
        }
        res
    }

    pub async fn remove_library_grant_from_all_users(&self, library_id: i64) -> Result<usize, AccountError> {
        let store = self.ensure_open().await?;
        let deleted = store
            .write(move |tx| {
                let n = tx.execute(
                    "DELETE FROM user_library WHERE library_id = ?1",
                    params![library_id],
                )?;
                Ok(n)
            })
            .await?;
        Ok(deleted)
    }

    pub async fn touch_last_login(&self, uk: i64, now_utc: String) -> Result<(), AccountError> {
        let store = self.ensure_open().await?;
        store
            .write(move |tx| {
                tx.execute(
                    "UPDATE user SET last_login_utc = ?1 WHERE uk = ?2",
                    params![now_utc, uk],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyInfo>, AccountError> {
        let store = self.ensure_open().await?;
        let user_id = user_id.to_string();
        let res = store
            .read(move |conn| {
                let uk: Option<i64> = conn
                    .query_row("SELECT uk FROM user WHERE id = ?1", params![user_id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                let Some(uk) = uk else {
                    return Ok(None);
                };
                let mut stmt = conn.prepare(
                    "SELECT id, label, key_prefix, created_utc, last_used_utc, revoked_utc
                     FROM api_key
                     WHERE uk = ?1
                     ORDER BY created_utc DESC, id ASC",
                )?;
                let mut rows = stmt.query(params![uk])?;
                let mut keys = Vec::new();
                while let Some(row) = rows.next()? {
                    keys.push(ApiKeyInfo {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        key_prefix: row.get(2)?,
                        created_utc: row.get(3)?,
                        last_used_utc: row.get(4)?,
                        revoked_utc: row.get(5)?,
                    });
                }
                Ok(Some(keys))
            })
            .await?;
        res.ok_or(AccountError::NotFound)
    }

    pub async fn create_api_key(
        &self,
        user_id: &str,
        key_id: String,
        label: String,
        key_hash: String,
        key_prefix: String,
        raw_key: String,
        now_utc: String,
    ) -> Result<CreatedApiKey, AccountError> {
        let store = self.ensure_open().await?;
        let user_id = user_id.to_string();
        let outcome = store
            .write(move |tx| {
                let uk: Option<i64> = tx
                    .query_row("SELECT uk FROM user WHERE id = ?1", params![user_id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                let Some(uk) = uk else {
                    return Ok(Err(AccountError::NotFound));
                };
                tx.execute(
                    "INSERT INTO api_key (id, uk, label, key_hash, key_prefix, created_utc, last_used_utc, revoked_utc)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
                    params![key_id, uk, label, key_hash, key_prefix, now_utc],
                )?;
                Ok(Ok(CreatedApiKey {
                    id: key_id,
                    label,
                    key_prefix,
                    created_utc: now_utc,
                    last_used_utc: None,
                    revoked_utc: None,
                    raw_key,
                }))
            })
            .await;
        map_write_outcome(outcome, "")
    }

    pub async fn revoke_api_key(
        &self,
        user_id: &str,
        key_id: &str,
        now_utc: String,
    ) -> Result<(), AccountError> {
        let store = self.ensure_open().await?;
        let user_id = user_id.to_string();
        let key_id = key_id.to_string();
        let outcome = store
            .write(move |tx| {
                let uk: Option<i64> = tx
                    .query_row("SELECT uk FROM user WHERE id = ?1", params![user_id], |r| {
                        r.get(0)
                    })
                    .optional()?;
                let Some(uk) = uk else {
                    return Ok(Err(AccountError::NotFound));
                };
                let changed = tx.execute(
                    "UPDATE api_key SET revoked_utc = COALESCE(revoked_utc, ?1) WHERE id = ?2 AND uk = ?3",
                    params![now_utc, key_id, uk],
                )?;
                if changed == 0 {
                    return Ok(Err(AccountError::ApiKeyNotFound));
                }
                Ok(Ok(()))
            })
            .await;
        map_write_outcome(outcome, "")
    }

    pub async fn find_active_api_key(&self, raw_key: &str) -> Result<Option<ApiKeyMatch>, AccountError> {
        let store = self.ensure_open().await?;
        let key_hash = hash_api_key(raw_key);
        let found = store
            .read(move |conn| {
                let row = conn
                    .query_row(
                        "SELECT k.id, k.last_used_utc,
                                u.uk, u.id, u.username, u.display_name, u.email, u.is_admin, u.disabled,
                                u.sealed_password, u.password_epoch, u.roles_json,
                                u.created_utc, u.updated_utc, u.last_login_utc
                         FROM api_key k
                         JOIN user u ON u.uk = k.uk
                         WHERE k.key_hash = ?1 AND k.revoked_utc IS NULL",
                        params![key_hash],
                        |r| {
                            let key_id: String = r.get(0)?;
                            let last_used_utc: Option<String> = r.get(1)?;
                            let roles_json: String = r.get(11)?;
                            let roles: UserRoles = serde_json::from_str(&roles_json).unwrap_or_default();
                            let user = UserRecord {
                                uk: r.get(2)?,
                                id: r.get(3)?,
                                username: r.get(4)?,
                                display_name: r.get(5)?,
                                email: r.get(6)?,
                                is_admin: r.get::<_, i64>(7)? != 0,
                                disabled: r.get::<_, i64>(8)? != 0,
                                sealed_password: r.get(9)?,
                                password_epoch: r.get(10)?,
                                roles,
                                library_ids: Vec::new(),
                                api_key_count: 0,
                                created_utc: r.get(12)?,
                                updated_utc: r.get(13)?,
                                last_login_utc: r.get(14)?,
                            };
                            Ok(ApiKeyMatch {
                                key_id,
                                last_used_utc,
                                user,
                            })
                        },
                    )
                    .optional()?;
                match row {
                    Some(mut matched) => {
                        hydrate_user_relations(conn, &mut matched.user)?;
                        Ok(Some(matched))
                    }
                    None => Ok(None),
                }
            })
            .await?;
        Ok(found)
    }

    pub async fn touch_api_key_used(&self, key_id: &str, now_utc: String) -> Result<(), AccountError> {
        let store = self.ensure_open().await?;
        let key_id = key_id.to_string();
        store
            .write(move |tx| {
                tx.execute(
                    "UPDATE api_key SET last_used_utc = ?1 WHERE id = ?2",
                    params![now_utc, key_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

/// SHA-256 hex digest of an API key.
pub fn hash_api_key(raw_key: &str) -> String {
    hex::encode(Sha256::digest(raw_key.as_bytes()))
}

/// Formats a UTC timestamp in canonical RFC 3339 format (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn normalize_library_ids(ids: &[i64]) -> Vec<i64> {
    let mut out: Vec<i64> = ids.iter().copied().filter(|id| *id > 0).collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn insert_user_in_tx(conn: &Connection, row: &NewUserRow) -> Result<UserSummary, StoreError> {
    let roles_json = serde_json::to_string(&row.roles).unwrap_or_else(|_| "{}".to_string());
    let library_ids = normalize_library_ids(&row.library_ids);
    conn.execute(
        "INSERT INTO user (
            id, username, display_name, email, is_admin, disabled,
            sealed_password, password_epoch, roles_json,
            created_utc, updated_utc, last_login_utc
        ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, 1, ?7, ?8, ?9, NULL)",
        params![
            row.id,
            row.username,
            row.display_name,
            row.email,
            if row.is_admin { 1i64 } else { 0i64 },
            row.sealed_password,
            roles_json,
            row.now_utc,
            row.now_utc,
        ],
    )?;
    let uk = conn.last_insert_rowid();
    for lib_id in &library_ids {
        conn.execute(
            "INSERT INTO user_library (uk, library_id) VALUES (?1, ?2)",
            params![uk, lib_id],
        )?;
    }
    Ok(UserSummary {
        id: row.id.clone(),
        username: row.username.clone(),
        display_name: row.display_name.clone(),
        email: row.email.clone(),
        is_admin: row.is_admin,
        disabled: false,
        roles: row.roles.clone(),
        library_ids,
        api_key_count: 0,
        created_utc: row.now_utc.clone(),
        updated_utc: row.now_utc.clone(),
        last_login_utc: None,
    })
}

fn read_user_row_base(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
    let roles_json: String = row.get(9)?;
    let roles: UserRoles = serde_json::from_str(&roles_json).unwrap_or_default();
    Ok(UserRecord {
        uk: row.get(0)?,
        id: row.get(1)?,
        username: row.get(2)?,
        display_name: row.get(3)?,
        email: row.get(4)?,
        is_admin: row.get::<_, i64>(5)? != 0,
        disabled: row.get::<_, i64>(6)? != 0,
        sealed_password: row.get(7)?,
        password_epoch: row.get(8)?,
        roles,
        library_ids: Vec::new(),
        api_key_count: 0,
        created_utc: row.get(10)?,
        updated_utc: row.get(11)?,
        last_login_utc: row.get(12)?,
    })
}

fn hydrate_user_relations(conn: &Connection, user: &mut UserRecord) -> rusqlite::Result<()> {
    let mut stmt =
        conn.prepare("SELECT library_id FROM user_library WHERE uk = ?1 ORDER BY library_id ASC")?;
    let libs: Vec<i64> = stmt
        .query_map(params![user.uk], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Preserve empty library_ids verbatim (fail-closed) so revoking or deleting a restricted
    // user's sole library never silently escalates them into shared library 1.
    user.library_ids = libs;

    let key_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM api_key WHERE uk = ?1 AND revoked_utc IS NULL",
        params![user.uk],
        |r| r.get(0),
    )?;
    user.api_key_count = key_count.max(0) as usize;
    Ok(())
}

fn load_user_by_column(
    conn: &Connection,
    column: &'static str,
    value: &str,
) -> rusqlite::Result<Option<UserRecord>> {
    let sql = match column {
        "id" => {
            "SELECT uk, id, username, display_name, email, is_admin, disabled,
                    sealed_password, password_epoch, roles_json,
                    created_utc, updated_utc, last_login_utc
             FROM user WHERE id = ?1"
        }
        _ => {
            "SELECT uk, id, username, display_name, email, is_admin, disabled,
                    sealed_password, password_epoch, roles_json,
                    created_utc, updated_utc, last_login_utc
             FROM user WHERE username = ?1"
        }
    };
    let rec = conn
        .query_row(sql, params![value], read_user_row_base)
        .optional()?;
    match rec {
        Some(mut user) => {
            hydrate_user_relations(conn, &mut user)?;
            Ok(Some(user))
        }
        None => Ok(None),
    }
}

fn count_active_admins(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM user WHERE is_admin = 1 AND disabled = 0",
        [],
        |r| r.get(0),
    )
}

fn update_user_in_tx(
    conn: &Connection,
    column: &'static str,
    lookup: &str,
    patch: UpdateUserPatch,
    now_utc: &str,
) -> Result<Result<UpdatedUserOutcome, AccountError>, StoreError> {
    let Some(mut existing) = load_user_by_column(conn, column, lookup)? else {
        return Ok(Err(AccountError::NotFound));
    };

    let was_active_admin = existing.is_admin && !existing.disabled;
    let new_is_admin = patch.is_admin.unwrap_or(existing.is_admin);
    let new_disabled = patch.disabled.unwrap_or(existing.disabled);
    let now_active_admin = new_is_admin && !new_disabled;

    if was_active_admin && !now_active_admin && count_active_admins(conn)? <= 1 {
        return Ok(Err(AccountError::LastAdmin(
            "Cannot demote or disable the last active administrator.".to_string(),
        )));
    }

    let new_display_name = patch.display_name.unwrap_or(existing.display_name);
    let new_email = patch.email.unwrap_or(existing.email);
    let new_roles = patch.roles.unwrap_or(existing.roles);
    let password_changed = patch.sealed_password.is_some();
    let newly_disabled = new_disabled && !existing.disabled;
    let demoted = !new_is_admin && existing.is_admin;
    let bump_epoch = password_changed || newly_disabled;
    let new_sealed = patch.sealed_password.unwrap_or(existing.sealed_password);
    let new_epoch = if bump_epoch {
        existing.password_epoch.saturating_add(1)
    } else {
        existing.password_epoch
    };
    let roles_json = serde_json::to_string(&new_roles).unwrap_or_else(|_| "{}".to_string());

    conn.execute(
        "UPDATE user
         SET display_name = ?1,
             email = ?2,
             is_admin = ?3,
             disabled = ?4,
             sealed_password = ?5,
             password_epoch = ?6,
             roles_json = ?7,
             updated_utc = ?8
         WHERE uk = ?9",
        params![
            new_display_name,
            new_email,
            if new_is_admin { 1i64 } else { 0i64 },
            if new_disabled { 1i64 } else { 0i64 },
            new_sealed,
            new_epoch,
            roles_json,
            now_utc,
            existing.uk,
        ],
    )?;

    let new_library_ids = if let Some(libs) = patch.library_ids {
        let libs = normalize_library_ids(&libs);
        conn.execute("DELETE FROM user_library WHERE uk = ?1", params![existing.uk])?;
        for lib_id in &libs {
            conn.execute(
                "INSERT INTO user_library (uk, library_id) VALUES (?1, ?2)",
                params![existing.uk, lib_id],
            )?;
        }
        libs
    } else {
        existing.library_ids
    };

    existing.display_name = new_display_name;
    existing.email = new_email;
    existing.is_admin = new_is_admin;
    existing.disabled = new_disabled;
    existing.sealed_password = new_sealed;
    existing.password_epoch = new_epoch;
    existing.roles = new_roles;
    existing.library_ids = new_library_ids;
    existing.updated_utc = now_utc.to_string();

    Ok(Ok(UpdatedUserOutcome {
        summary: existing.to_summary(),
        revoke_sessions: demoted || newly_disabled || password_changed,
    }))
}

fn set_password_in_tx(
    conn: &Connection,
    column: &'static str,
    lookup: &str,
    sealed_password: &str,
    now_utc: &str,
) -> Result<Result<String, AccountError>, StoreError> {
    let Some(existing) = load_user_by_column(conn, column, lookup)? else {
        return Ok(Err(AccountError::NotFound));
    };
    conn.execute(
        "UPDATE user
         SET sealed_password = ?1,
             password_epoch = password_epoch + 1,
             updated_utc = ?2
         WHERE uk = ?3",
        params![sealed_password, now_utc, existing.uk],
    )?;
    Ok(Ok(existing.username))
}

fn delete_user_in_tx(
    conn: &Connection,
    column: &'static str,
    lookup: &str,
) -> Result<Result<String, AccountError>, StoreError> {
    let Some(existing) = load_user_by_column(conn, column, lookup)? else {
        return Ok(Err(AccountError::NotFound));
    };
    if existing.is_admin && !existing.disabled && count_active_admins(conn)? <= 1 {
        return Ok(Err(AccountError::LastAdmin(
            "Cannot delete the last active administrator.".to_string(),
        )));
    }
    conn.execute("DELETE FROM user WHERE uk = ?1", params![existing.uk])?;
    Ok(Ok(existing.username))
}

fn map_write_outcome<T>(
    outcome: Result<Result<T, AccountError>, StoreError>,
    conflict_username: &str,
) -> Result<T, AccountError> {
    match outcome {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(err)) => Err(err),
        Err(StoreError::Sql(sql_err))
            if sql_err.sqlite_error_code() == Some(rusqlite::ffi::ErrorCode::ConstraintViolation)
                && !conflict_username.is_empty() =>
        {
            Err(AccountError::UsernameTaken(conflict_username.to_string()))
        }
        Err(store_err) => Err(AccountError::from(store_err)),
    }
}
