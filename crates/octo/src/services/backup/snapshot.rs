//! Consistent on-box SQLite snapshots under `<config_dir>/backups/` with atomic staging,
//! integrity verification, and post-success retention pruning.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::archive::{BackupDbEntry, MANIFEST_FORMAT_VERSION, sha256_file, verify_sqlite_integrity};
use super::error::BackupError;
use super::registry::{RegisteredStore, StoreSource};

/// Subdirectory under `<config_dir>` holding on-box SQLite snapshots.
pub const BACKUPS_DIR_NAME: &str = "backups";

/// Why an on-box snapshot was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotReason {
    Scheduled,
    PreMigration,
    PostMigration,
    Manual,
}

/// Metadata written to `manifest.json` inside each completed on-box snapshot directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotManifest {
    pub format_version: u32,
    pub octo_version: String,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub created_utc: DateTime<Utc>,
    pub reason: SnapshotReason,
    pub databases: Vec<BackupDbEntry>,
}

/// Summary of one completed on-box snapshot returned by the admin API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInfo {
    pub id: String,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub created_utc: DateTime<Utc>,
    pub reason: SnapshotReason,
    pub total_bytes: u64,
    pub database_count: usize,
    pub databases: Vec<BackupDbEntry>,
}

/// Snapshots every registered SQLite store into `dest_dir`, runs `PRAGMA integrity_check`, and
/// computes SHA-256 and schema version for each snapshot file. Missing databases (for example,
/// when OwnLibrary has never been enabled) are skipped cleanly.
pub async fn snapshot_registered_stores(
    stores: &[RegisteredStore],
    dest_dir: &Path,
) -> Result<Vec<BackupDbEntry>, BackupError> {
    std::fs::create_dir_all(dest_dir)?;
    let mut entries = Vec::new();

    for store in stores {
        let dest_path = dest_dir.join(&store.filename);
        let snapshotted = match &store.source {
            StoreSource::Live {
                get_store,
                fallback_path,
            } => {
                if let Some(live) = get_store()
                    && live.status().state.is_usable()
                {
                    live.snapshot(&dest_path)
                        .await
                        .map_err(|e| BackupError::Store(format!("{}: {e}", store.name)))?;
                    true
                } else {
                    let resolved = octo_store::resolve_live_generation_path(fallback_path);
                    if resolved.is_file() {
                        let src = resolved;
                        let dst = dest_path.clone();
                        let name = store.name.clone();
                        tokio::task::spawn_blocking(move || octo_store::snapshot_file(&src, &dst))
                            .await
                            .map_err(|e| BackupError::Store(format!("{name}: {e}")))?
                            .map_err(|e| BackupError::Store(format!("{name}: {e}")))?;
                        true
                    } else {
                        false
                    }
                }
            }
            StoreSource::PathOnly(path) => {
                let resolved = octo_store::resolve_live_generation_path(path);
                if resolved.is_file() {
                    let src = resolved;
                    let dst = dest_path.clone();
                    let name = store.name.clone();
                    tokio::task::spawn_blocking(move || octo_store::snapshot_file(&src, &dst))
                        .await
                        .map_err(|e| BackupError::Store(format!("{name}: {e}")))?
                        .map_err(|e| BackupError::Store(format!("{name}: {e}")))?;
                    true
                } else {
                    false
                }
            }
        };

        if !snapshotted {
            continue;
        }

        let check_path = dest_path.clone();
        let (schema_version, sha256, size_bytes) = tokio::task::spawn_blocking(move || {
            let schema_version = verify_sqlite_integrity(&check_path)?;
            let (sha256, size_bytes) = sha256_file(&check_path)?;
            Ok::<_, BackupError>((schema_version, sha256, size_bytes))
        })
        .await
        .map_err(|e| BackupError::Io(e.to_string()))??;

        entries.push(BackupDbEntry {
            name: store.name.clone(),
            filename: store.filename.clone(),
            size_bytes,
            sha256,
            schema_version,
        });
    }

    Ok(entries)
}

/// Removes any leftover `.tmp-*` staging directories inside `<config_dir>/backups/`.
pub fn clean_stale_snapshot_temps(config_dir: &Path) {
    let backups_dir = config_dir.join(BACKUPS_DIR_NAME);
    let Ok(entries) = std::fs::read_dir(&backups_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".tmp-") {
            let path = entry.path();
            if path.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&path) {
                    warn!(
                        "could not clean stale snapshot staging dir {}: {e}",
                        path.display()
                    );
                }
            } else if let Err(e) = std::fs::remove_file(&path) {
                warn!(
                    "could not clean stale snapshot staging file {}: {e}",
                    path.display()
                );
            }
        }
    }
}

/// Lists all completed on-box snapshots under `<config_dir>/backups/`, newest first.
/// Ignores hidden `.tmp-*` staging directories and directories without a valid `manifest.json`.
pub fn list_snapshots(config_dir: &Path) -> Vec<SnapshotInfo> {
    let backups_dir = config_dir.join(BACKUPS_DIR_NAME);
    let Ok(entries) = std::fs::read_dir(&backups_dir) else {
        return Vec::new();
    };
    let mut snapshots = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') {
            continue;
        }
        let manifest_path = path.join("manifest.json");
        let Ok(bytes) = std::fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<SnapshotManifest>(&bytes) else {
            continue;
        };
        let total_bytes = manifest.databases.iter().map(|d| d.size_bytes).sum();
        let database_count = manifest.databases.len();
        snapshots.push(SnapshotInfo {
            id,
            created_utc: manifest.created_utc,
            reason: manifest.reason,
            total_bytes,
            database_count,
            databases: manifest.databases,
        });
    }
    snapshots.sort_by(|a, b| b.created_utc.cmp(&a.created_utc).then_with(|| b.id.cmp(&a.id)));
    snapshots
}

/// Takes a consistent on-box snapshot of all registered SQLite databases, stages it atomically
/// under `.tmp-<uuid>`, renames it into `<config_dir>/backups/<YYYY-MM-DD-HHMMSS>`, and only
/// AFTER rename succeeds prunes older snapshots beyond `keep_snapshots`.
pub async fn take_snapshot(
    config_dir: &Path,
    stores: &[RegisteredStore],
    reason: SnapshotReason,
    keep_snapshots: usize,
    now: DateTime<Utc>,
    fail_before_rename: bool,
) -> Result<SnapshotInfo, BackupError> {
    let backups_dir = config_dir.join(BACKUPS_DIR_NAME);
    std::fs::create_dir_all(&backups_dir)?;
    clean_stale_snapshot_temps(config_dir);

    let temp_dir = backups_dir.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&temp_dir)?;

    let databases = match snapshot_registered_stores(stores, &temp_dir).await {
        Ok(dbs) => dbs,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return Err(err);
        }
    };

    let now = super::normalize_utc(now);
    let manifest = SnapshotManifest {
        format_version: MANIFEST_FORMAT_VERSION,
        octo_version: octo_core::VERSION.to_string(),
        created_utc: now,
        reason,
        databases: databases.clone(),
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| BackupError::Io(format!("could not serialize snapshot manifest: {e}")))?;
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(temp_dir.join("manifest.json"))?;
        f.write_all(&manifest_bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(err.into());
    }

    if fail_before_rename {
        return Err(BackupError::Io(
            "simulated crash before snapshot rename".to_string(),
        ));
    }

    let final_id = unique_snapshot_dir_name(&backups_dir, now);
    let final_dir = backups_dir.join(&final_id);
    if let Err(err) = std::fs::rename(&temp_dir, &final_dir) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(err.into());
    }
    sync_dir(&backups_dir);

    // Retention pruning runs ONLY after the new snapshot is atomically in place.
    prune_old_snapshots(config_dir, keep_snapshots.max(1));

    let total_bytes = databases.iter().map(|d| d.size_bytes).sum();
    Ok(SnapshotInfo {
        id: final_id,
        created_utc: now,
        reason,
        total_bytes,
        database_count: databases.len(),
        databases,
    })
}

fn unique_snapshot_dir_name(backups_dir: &Path, now: DateTime<Utc>) -> String {
    let base = now.format("%Y-%m-%d-%H%M%S").to_string();
    if !backups_dir.join(&base).exists() {
        return base;
    }
    for n in 1u32.. {
        let candidate = format!("{base}-{n}");
        if !backups_dir.join(&candidate).exists() {
            return candidate;
        }
    }
    base
}

fn prune_old_snapshots(config_dir: &Path, keep: usize) {
    let snapshots = list_snapshots(config_dir);
    if snapshots.len() <= keep {
        return;
    }
    let backups_dir = config_dir.join(BACKUPS_DIR_NAME);
    for old in snapshots.into_iter().skip(keep) {
        let path: PathBuf = backups_dir.join(&old.id);
        if let Err(e) = std::fs::remove_dir_all(&path) {
            warn!("could not prune old snapshot {}: {e}", path.display());
        }
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(folder) = File::open(dir) {
        let _ = folder.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}
