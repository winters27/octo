//! Backup, on-box SQLite snapshot, and encrypted restore service.
//!
//! - On-box snapshots live under `<config_dir>/backups/<YYYY-MM-DD-HHMMSS>/` and keep the newest
//!   `Backup:KeepSnapshots` completed snapshots (default 7), pruned only after a new snapshot lands.
//! - Encrypted backups combine the config files and folders
//!   [`config_folder`](crate::services::config_folder) keeps with a consistent snapshot of every
//!   registered SQLite store, in a verified deflate ZIP encrypted with RFC 7914 scrypt +
//!   ChaCha20-Poly1305 AEAD. The files are copied first: one that says what was already given to a
//!   database never knows more than the database beside it.
//! - Restores decrypt and verify into `<config_dir>/pending-restore/` and are applied synchronously
//!   on the next startup BEFORE `SettingsStore::load` or any SQLite database opens, with full
//!   automatic rollback on failure.

pub mod archive;
pub mod crypto;
pub mod error;
pub mod registry;
pub mod restore;
pub mod snapshot;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Timelike, Utc};
use octo_core::common::Clock;
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

pub use archive::{BackupDbEntry, BackupFileEntry, BackupManifest, MANIFEST_FORMAT_VERSION};
pub use crypto::ScryptParams;
pub use error::BackupError;
pub use registry::{BackupRegistry, RegisteredStore, StoreSource, is_excluded_rel_path};
pub use restore::{
    RestorePreview, RestoreResult, RestoreSeams, StagedRestoreInfo, apply_pending_restore_if_ready,
};
pub use snapshot::{SnapshotInfo, SnapshotReason};

/// Truncates a UTC timestamp to 100ns ticks so in-memory values match JSON round-trips
/// serialized through `octo_core::json::datetime::utc` (7 fractional digits) on Linux.
pub(crate) fn normalize_utc(dt: DateTime<Utc>) -> DateTime<Utc> {
    dt.with_nanosecond((dt.nanosecond() / 100) * 100).unwrap_or(dt)
}

/// Default polling cadence for the background snapshot worker.
const WORKER_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Test seams for `BackupService`.
#[derive(Default)]
pub struct BackupSeams {
    /// When `true`, fail a snapshot right before its atomic directory rename so tests can verify
    /// that existing snapshots remain untouched and `.tmp-*` dirs are cleaned up on the next run.
    pub fail_snapshot_before_rename: AtomicBool,
    /// Optional shorter poll interval for the background snapshot worker in tests.
    pub worker_check_interval: Option<Duration>,
}

/// Current backup subsystem status returned by `GET /api/admin/backup/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    pub snapshot_enabled: bool,
    pub snapshot_interval_hours: u64,
    pub keep_snapshots: usize,
    pub busy: bool,
    pub snapshots: Vec<SnapshotInfo>,
    pub staged_restore: Option<StagedRestoreInfo>,
    pub last_restore_result: Option<RestoreResult>,
    pub last_error: Option<String>,
    pub env_overridden_keys: Vec<String>,
}

/// RAII guard that clears `busy` on drop even across panics or early returns.
struct BusyGuard {
    flag: Arc<AtomicBool>,
}

impl BusyGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> Result<Self, BackupError> {
        if flag
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(BackupError::Busy);
        }
        Ok(Self {
            flag: Arc::clone(flag),
        })
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Coordinates on-box SQLite snapshots, encrypted backup downloads, and staged restores.
pub struct BackupService {
    config_dir: PathBuf,
    settings: Arc<SettingsStore>,
    registry: Arc<BackupRegistry>,
    clock: Clock,
    scrypt_params: ScryptParams,
    busy: Arc<AtomicBool>,
    last_error: Mutex<Option<String>>,
    post_migration_done: Mutex<HashSet<(String, u32)>>,
    seams: Arc<BackupSeams>,
}

impl BackupService {
    pub fn new(
        config_dir: PathBuf,
        settings: Arc<SettingsStore>,
        registry: Arc<BackupRegistry>,
        clock: Clock,
    ) -> Arc<Self> {
        Self::new_with(
            config_dir,
            settings,
            registry,
            clock,
            ScryptParams::PRODUCTION,
            Arc::new(BackupSeams::default()),
        )
    }

    pub fn new_with(
        config_dir: PathBuf,
        settings: Arc<SettingsStore>,
        registry: Arc<BackupRegistry>,
        clock: Clock,
        scrypt_params: ScryptParams,
        seams: Arc<BackupSeams>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            settings,
            registry,
            clock,
            scrypt_params,
            busy: Arc::new(AtomicBool::new(false)),
            last_error: Mutex::new(None),
            post_migration_done: Mutex::new(HashSet::new()),
            seams,
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn registry(&self) -> &Arc<BackupRegistry> {
        &self.registry
    }

    /// Reads current backup status, available on-box snapshots, staged restore state, and any
    /// pending startup restore outcome notice.
    pub fn status(&self) -> BackupStatus {
        let cfg = self.settings.current().backup.clone();
        BackupStatus {
            snapshot_enabled: cfg.snapshot_enabled,
            snapshot_interval_hours: cfg.effective_snapshot_interval_hours(),
            keep_snapshots: cfg.effective_keep_snapshots(),
            busy: self.busy.load(Ordering::SeqCst),
            snapshots: snapshot::list_snapshots(&self.config_dir),
            staged_restore: restore::staged_restore_info(&self.config_dir),
            last_restore_result: restore::read_restore_result(&self.config_dir),
            last_error: self.last_error.lock().clone(),
            env_overridden_keys: self.settings.env_overridden_keys(),
        }
    }

    /// Takes an on-box consistent SQLite snapshot of every registered store and applies retention.
    pub async fn take_snapshot(&self, reason: SnapshotReason) -> Result<SnapshotInfo, BackupError> {
        let _guard = BusyGuard::try_acquire(&self.busy)?;
        let keep = self.settings.current().backup.effective_keep_snapshots();
        let stores = self.registry.stores();
        let now = normalize_utc(self.clock.now());
        let fail_before_rename = self.seams.fail_snapshot_before_rename.load(Ordering::SeqCst);

        match snapshot::take_snapshot(&self.config_dir, &stores, reason, keep, now, fail_before_rename).await
        {
            Ok(info) => {
                *self.last_error.lock() = None;
                Ok(info)
            }
            Err(err) => {
                *self.last_error.lock() = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Creates a verified, passphrase-encrypted backup archive of all registered SQLite stores
    /// and allowlisted configuration files/directories.
    pub async fn create_encrypted_backup(
        &self,
        passphrase: &str,
    ) -> Result<(Vec<u8>, BackupManifest), BackupError> {
        crypto::validate_passphrase(passphrase)?;
        let _guard = BusyGuard::try_acquire(&self.busy)?;

        let staging = tempfile::tempdir()?;
        let db_staging = staging.path().join("databases");
        let files_staging = staging.path().join("files");

        let config_dir = self.config_dir.clone();
        let reg_files = self.registry.files();
        let reg_dirs = self.registry.dirs();
        let looked_for = reg_files.iter().chain(&reg_dirs).cloned().collect();
        let files = tokio::task::spawn_blocking(move || {
            copy_allowlisted_files(&config_dir, &files_staging, &reg_files, &reg_dirs)
        })
        .await
        .map_err(|e| BackupError::Io(e.to_string()))??;
        let databases = snapshot::snapshot_registered_stores(&self.registry.stores(), &db_staging).await?;

        let env_overridden_keys = self.settings.env_overridden_keys();
        let created_utc = normalize_utc(self.clock.now());
        let passphrase_owned = passphrase.to_string();
        let scrypt_params = self.scrypt_params;

        let result = tokio::task::spawn_blocking(move || {
            let manifest = BackupManifest {
                format_version: MANIFEST_FORMAT_VERSION,
                octo_version: octo_core::VERSION.to_string(),
                created_utc,
                databases,
                files,
                env_overridden_keys,
                looked_for: Some(looked_for),
            };
            archive::check_restorable(&manifest)?;
            let zip_bytes = archive::build_zip_archive(staging.path(), &manifest)?;
            let encrypted = crypto::encrypt(&zip_bytes, &passphrase_owned, scrypt_params)?;
            archive::check_uploadable(encrypted.len())?;
            Ok::<_, BackupError>((encrypted, manifest))
        })
        .await
        .map_err(|e| BackupError::Io(e.to_string()))?;

        match result {
            Ok(pair) => {
                *self.last_error.lock() = None;
                Ok(pair)
            }
            Err(err) => {
                *self.last_error.lock() = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Decrypts and verifies an uploaded encrypted backup in an isolated temp folder without
    /// modifying `<config_dir>`.
    pub async fn preview_restore(
        &self,
        bytes: Vec<u8>,
        passphrase: String,
    ) -> Result<RestorePreview, BackupError> {
        let _busy = BusyGuard::try_acquire(&self.busy)?;
        let current_env = self.settings.env_overridden_keys();
        tokio::task::spawn_blocking(move || {
            restore::preview_encrypted_backup(&bytes, &passphrase, current_env)
        })
        .await
        .map_err(|e| BackupError::Io(e.to_string()))?
    }

    /// Decrypts, verifies, and stages an uploaded encrypted backup into `<config_dir>/pending-restore/`.
    pub async fn stage_restore(
        &self,
        bytes: Vec<u8>,
        passphrase: String,
    ) -> Result<StagedRestoreInfo, BackupError> {
        let _guard = BusyGuard::try_acquire(&self.busy)?;
        let config_dir = self.config_dir.clone();
        let now = normalize_utc(self.clock.now());
        let result = tokio::task::spawn_blocking(move || {
            restore::stage_encrypted_backup(&config_dir, &bytes, &passphrase, now)
        })
        .await
        .map_err(|e| BackupError::Io(e.to_string()))?;

        match result {
            Ok(info) => {
                *self.last_error.lock() = None;
                Ok(info)
            }
            Err(err) => {
                *self.last_error.lock() = Some(err.to_string());
                Err(err)
            }
        }
    }

    pub fn cancel_staged_restore(&self) -> Result<bool, BackupError> {
        let _guard = BusyGuard::try_acquire(&self.busy)?;
        restore::cancel_staged_restore(&self.config_dir)
    }

    pub fn dismiss_restore_notice(&self) -> Result<bool, BackupError> {
        restore::dismiss_restore_result(&self.config_dir)
    }

    /// Checks every registered live store for a schema upgrade (`migrated_from.is_some()`) and
    /// triggers one automatic `PostMigration` snapshot per upgraded `(store, schema_version)`.
    pub async fn check_post_migration_snapshots(&self) -> usize {
        let stores = self.registry.stores();
        let mut needed = Vec::new();
        for store in stores {
            if let StoreSource::Live { get_store, .. } = store.source
                && let Some(live) = get_store()
            {
                let status = live.status();
                if status.state.is_usable() && status.migrated_from.is_some() {
                    let key = (store.name.clone(), status.schema_version);
                    if !self.post_migration_done.lock().contains(&key) {
                        needed.push(key);
                    }
                }
            }
        }
        if needed.is_empty() {
            return 0;
        }
        match self.take_snapshot(SnapshotReason::PostMigration).await {
            Ok(info) => {
                let mut done = self.post_migration_done.lock();
                let count = needed.len();
                for key in needed {
                    done.insert(key);
                }
                info!(
                    "Took post-migration database snapshot {} ({} databases)",
                    info.id, info.database_count
                );
                count
            }
            Err(BackupError::Busy) => 0,
            Err(err) => {
                warn!("Post-migration snapshot failed: {err}");
                0
            }
        }
    }

    /// Background worker loop: cleans stale temp snapshot folders, triggers post-migration
    /// snapshots when a store upgrades, and takes scheduled snapshots according to `Backup` settings.
    pub async fn run_snapshot_worker(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        snapshot::clean_stale_snapshot_temps(&self.config_dir);
        let interval = self.seams.worker_check_interval.unwrap_or(WORKER_CHECK_INTERVAL);

        while !stopping.is_cancelled() {
            let _ = self.check_post_migration_snapshots().await;

            let cfg = self.settings.current().backup.clone();
            if cfg.snapshot_enabled {
                let snapshots = snapshot::list_snapshots(&self.config_dir);
                let due = match snapshots.first() {
                    None => true,
                    Some(newest) => {
                        let elapsed = self.clock.now() - newest.created_utc;
                        elapsed >= TimeDelta::hours(cfg.effective_snapshot_interval_hours() as i64)
                    }
                };
                if due {
                    match self.take_snapshot(SnapshotReason::Scheduled).await {
                        Ok(info) => {
                            info!(
                                "Took scheduled database snapshot {} ({} databases, {} bytes)",
                                info.id, info.database_count, info.total_bytes
                            );
                        }
                        Err(BackupError::Busy) => {}
                        Err(err) => {
                            warn!("Scheduled database snapshot failed: {err}");
                        }
                    }
                }
            }

            tokio::select! {
                () = stopping.cancelled() => break,
                () = tokio::time::sleep(interval) => {}
            }
        }
        Ok(())
    }
}

/// Copies the folders, then the files in their given order, from `config_dir` into
/// `dest_files_dir`, enforcing `is_excluded_rel_path`, skipping symlinks, and computing SHA-256 and
/// byte sizes. A file that is gone by the time it is copied is left out.
fn copy_allowlisted_files(
    config_dir: &Path,
    dest_files_dir: &Path,
    reg_files: &[String],
    reg_dirs: &[String],
) -> Result<Vec<BackupFileEntry>, BackupError> {
    std::fs::create_dir_all(dest_files_dir)?;
    let mut seen = HashSet::new();
    let mut rel_paths = Vec::new();

    for dir_rel in reg_dirs {
        if is_excluded_rel_path(dir_rel) {
            continue;
        }
        let dir_path = config_dir.join(dir_rel);
        let Ok(meta) = std::fs::symlink_metadata(&dir_path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        for child_rel in archive::collect_relative_files(&dir_path)? {
            let full_rel = format!("{dir_rel}/{child_rel}");
            if is_excluded_rel_path(&full_rel) {
                continue;
            }
            if seen.insert(full_rel.clone()) {
                rel_paths.push(full_rel);
            }
        }
    }

    for rel in reg_files {
        if is_excluded_rel_path(rel) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(config_dir.join(rel)) else {
            continue;
        };
        if meta.file_type().is_file() && seen.insert(rel.clone()) {
            rel_paths.push(rel.clone());
        }
    }

    let mut entries = Vec::with_capacity(rel_paths.len());
    for rel in rel_paths {
        let src = config_dir.join(&rel);
        let dst = dest_files_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::copy(&src, &dst) {
            Ok(_) => {}
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound => continue,
            Err(failed) => return Err(failed.into()),
        }
        let (sha256, size_bytes) = archive::sha256_file(&dst)?;
        entries.push(BackupFileEntry {
            path: rel,
            size_bytes,
            sha256,
        });
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

#[cfg(test)]
mod tests;
