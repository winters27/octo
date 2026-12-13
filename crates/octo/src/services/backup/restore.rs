//! Encrypted backup preview, atomic restore staging, and crash-safe startup restore apply
//! with full automatic rollback on mid-swap failure.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::archive::{BackupDbEntry, BackupManifest, extract_and_verify_zip, verify_extracted_dir};
use super::crypto;
use super::error::BackupError;
use crate::services::config_folder::{self, Entry, InBackup};
use crate::services::soulseek::stream_choices;
use crate::services::state_file;

/// Staged restore directory under `<config_dir>`.
pub const PENDING_RESTORE_DIR: &str = "pending-restore";
/// Marker written inside `pending-restore/` once staging and verification complete.
pub const READY_MARKER_FILE: &str = "ready.json";
/// Durable journal written inside `pending-restore/` right before Phase A begins so a hard crash
/// (`SIGKILL` / power loss) mid-Phase-A or mid-Phase-B resumes idempotently on next startup.
pub const APPLYING_JOURNAL_FILE: &str = "applying.json";
/// Outcome notice written under `<config_dir>` after startup applies or rolls back a restore.
pub const RESTORE_RESULT_FILE: &str = "restore-result.json";

/// What every backup looked for before backups wrote it down. Never add to it: a file these
/// backups could not hold stays as it is on the server they are restored to.
pub const LOOKED_FOR_BEFORE_IT_WAS_WRITTEN: &[&str] = &[
    "settings.json",
    "layout-caps.json",
    "accounts.key",
    "family.key",
    "family.json",
    "family-requests.json",
    "family-saved.json",
    "family-playlists.json",
    "family-pool.json",
    "external-ids.json",
    "soulseek-holds.json",
    "rejected-peers.json",
    "bad-copies.json",
    "downloads-history.json",
    "notice-queue.json",
    "recent-placements.json",
    "gate-parked.json",
    "album-walks.json",
    "album-hearts.json",
    "mornye-check.json",
    "list-changed.json",
    "library-actions.json",
    "tag-edits.json",
    "edit-written-v2.json",
    "upgrades.json",
    "quality-upgrade.json",
    "review-sweep.json",
    "youtube-check.json",
    "identity-sweep.json",
    "lidarr-pending.json",
    "album-rules.json",
    "keep-ready.json",
    "apple-store.json",
    "lastfm-radio-state.json",
    "artist-countries.json",
    "generated-playlists.json",
    "animated-art.json",
    "chart-countries.json",
    "genre-names.json",
    "itunes-masters.json",
    "lastfm-key.json",
    "trash-folders.json",
    "playlist-folders.json",
    "imports-likes.json",
    "open-music-graph-overlay.json",
    "places.bin",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyingJournal {
    before_restore_dir: String,
}

/// Read-only summary returned by `POST /api/admin/backup/restore/preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestorePreview {
    pub format_version: u32,
    pub octo_version: String,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub created_utc: DateTime<Utc>,
    pub database_count: usize,
    pub file_count: usize,
    pub total_bytes: u64,
    pub databases: Vec<BackupDbEntry>,
    pub files: Vec<String>,
    pub has_family_key: bool,
    pub env_overridden_keys: Vec<String>,
    pub current_env_overridden_keys: Vec<String>,
    /// Made by an Octo that left out many files people care about, such as imported lists: those
    /// stay on this server as they are.
    #[serde(default)]
    pub older_and_partial: bool,
}

/// Summary persisted in `pending-restore/ready.json` for a staged restore awaiting restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StagedRestoreInfo {
    #[serde(with = "octo_core::json::datetime::utc")]
    pub staged_utc: DateTime<Utc>,
    pub octo_version: String,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub backup_created_utc: DateTime<Utc>,
    pub database_count: usize,
    pub file_count: usize,
    pub total_bytes: u64,
    pub has_family_key: bool,
    pub env_overridden_keys: Vec<String>,
}

/// Startup restore outcome written to `<config_dir>/restore-result.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub ok: bool,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub applied_utc: DateTime<Utc>,
    pub before_restore_dir: Option<String>,
    pub restored_databases: usize,
    pub restored_files: usize,
    #[serde(default)]
    pub env_overridden_keys: Vec<String>,
    pub error: Option<String>,
}

/// Test seams for verifying crash recovery and mid-swap rollback behavior.
#[derive(Default)]
pub struct RestoreSeams {
    /// When `Some(n)`, simulate an I/O failure once `n` restored databases/files have been moved
    /// into `<config_dir>` during startup apply, exercising automatic rollback.
    pub fail_after_moves: Option<usize>,
}

/// Decrypts, extracts into an isolated temporary folder, verifies checksums and SQLite integrity,
/// and returns a preview without touching `<config_dir>`.
pub fn preview_encrypted_backup(
    bytes: &[u8],
    passphrase: &str,
    current_env_overridden_keys: Vec<String>,
) -> Result<RestorePreview, BackupError> {
    let plaintext = crypto::decrypt(bytes, passphrase)?;
    let temp = tempfile::tempdir()?;
    let manifest = extract_and_verify_zip(&plaintext, temp.path())?;

    let db_bytes: u64 = manifest.databases.iter().map(|d| d.size_bytes).sum();
    let file_bytes: u64 = manifest.files.iter().map(|f| f.size_bytes).sum();
    let has_family_key = manifest
        .files
        .iter()
        .any(|f| f.path.eq_ignore_ascii_case("family.key"));
    let files = manifest.files.iter().map(|f| f.path.clone()).collect();

    Ok(RestorePreview {
        format_version: manifest.format_version,
        octo_version: manifest.octo_version,
        created_utc: manifest.created_utc,
        database_count: manifest.databases.len(),
        file_count: manifest.files.len(),
        total_bytes: db_bytes.saturating_add(file_bytes),
        databases: manifest.databases,
        files,
        has_family_key,
        env_overridden_keys: manifest.env_overridden_keys,
        current_env_overridden_keys,
        older_and_partial: manifest.looked_for.is_none(),
    })
}

/// The config files a restore of `manifest` takes the place of: the ones it holds, and the ones it
/// looked for and did not find, which the restored server must not have either.
fn files_replaced_by(manifest: &BackupManifest) -> Vec<String> {
    let mut replaced: Vec<String> = manifest.files.iter().map(|entry| entry.path.clone()).collect();
    let looked_for: Vec<&str> = match &manifest.looked_for {
        Some(names) => names
            .iter()
            .filter_map(|name| config_folder::entry(name))
            .filter(|entry| entry.is_kept() && !entry.folder)
            .map(|entry| entry.name)
            .collect(),
        None => LOOKED_FOR_BEFORE_IT_WAS_WRITTEN.to_vec(),
    };
    for name in looked_for {
        if !replaced.iter().any(|path| path == name) {
            replaced.push(name.to_string());
        }
    }
    replaced
}

fn is_secret(rel_path: &str) -> bool {
    config_folder::entry(&rel_path.to_ascii_lowercase())
        .is_some_and(|Entry { in_backup, .. }| *in_backup == InBackup::KeptSecret)
}

/// Decrypts, verifies, and atomically stages an encrypted backup into `<config_dir>/pending-restore/`
/// so the next startup applies it cleanly before any store or settings file is opened.
pub fn stage_encrypted_backup(
    config_dir: &Path,
    bytes: &[u8],
    passphrase: &str,
    now: DateTime<Utc>,
) -> Result<StagedRestoreInfo, BackupError> {
    let plaintext = crypto::decrypt(bytes, passphrase)?;
    std::fs::create_dir_all(config_dir)?;
    clean_stale_staging_temps(config_dir);

    let temp_dir = config_dir.join(format!(".pending-restore-tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&temp_dir)?;

    let manifest = match extract_and_verify_zip(&plaintext, &temp_dir) {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&temp_dir);
            return Err(err);
        }
    };

    let db_bytes: u64 = manifest.databases.iter().map(|d| d.size_bytes).sum();
    let file_bytes: u64 = manifest.files.iter().map(|f| f.size_bytes).sum();
    let has_family_key = manifest
        .files
        .iter()
        .any(|f| f.path.eq_ignore_ascii_case("family.key"));

    let info = StagedRestoreInfo {
        staged_utc: super::normalize_utc(now),
        octo_version: manifest.octo_version,
        backup_created_utc: super::normalize_utc(manifest.created_utc),
        database_count: manifest.databases.len(),
        file_count: manifest.files.len(),
        total_bytes: db_bytes.saturating_add(file_bytes),
        has_family_key,
        env_overridden_keys: manifest.env_overridden_keys,
    };

    let ready_bytes = serde_json::to_vec_pretty(&info)
        .map_err(|e| BackupError::Io(format!("could not serialize ready marker: {e}")))?;
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(temp_dir.join(READY_MARKER_FILE))?;
        file.write_all(&ready_bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(err.into());
    }

    let pending_dir = config_dir.join(PENDING_RESTORE_DIR);
    if pending_dir.exists()
        && let Err(err) = std::fs::remove_dir_all(&pending_dir)
    {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&temp_dir, &pending_dir) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(err.into());
    }
    sync_dir(config_dir);

    Ok(info)
}

/// Removes a staged restore awaiting restart. Returns `true` if one was present.
pub fn cancel_staged_restore(config_dir: &Path) -> Result<bool, BackupError> {
    let pending_dir = config_dir.join(PENDING_RESTORE_DIR);
    if !pending_dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&pending_dir)?;
    Ok(true)
}

/// Returns metadata about a staged restore if `pending-restore/ready.json` exists and parses.
pub fn staged_restore_info(config_dir: &Path) -> Option<StagedRestoreInfo> {
    let path = config_dir.join(PENDING_RESTORE_DIR).join(READY_MARKER_FILE);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Reads the persisted startup restore outcome notice, if any.
pub fn read_restore_result(config_dir: &Path) -> Option<RestoreResult> {
    let path = config_dir.join(RESTORE_RESULT_FILE);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Deletes the persisted startup restore outcome notice. Returns `true` if one existed.
pub fn dismiss_restore_result(config_dir: &Path) -> Result<bool, BackupError> {
    let path = config_dir.join(RESTORE_RESULT_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Synchronous startup hook run BEFORE `SettingsStore::load` or any SQLite store opens.
///
/// If `<config_dir>/pending-restore/ready.json` exists, re-verifies every checksum and database
/// integrity, moves all live target files and SQLite files/sidecars into
/// `<config_dir>/before-restore-<YYYY-MM-DD-HHMMSS>/`, moves the restored files into place, and
/// automatically rolls everything back if any move fails.
pub fn apply_pending_restore_if_ready(
    config_dir: &Path,
    seams: Option<&RestoreSeams>,
) -> Option<RestoreResult> {
    clean_stale_staging_temps(config_dir);

    let pending_dir = config_dir.join(PENDING_RESTORE_DIR);
    if !pending_dir.exists() {
        return None;
    }

    let ready_marker = pending_dir.join(READY_MARKER_FILE);
    if !ready_marker.is_file() {
        // Incomplete stage from an interrupted process: clean up without touching live data.
        let _ = std::fs::remove_dir_all(&pending_dir);
        return None;
    }

    let now = super::normalize_utc(Utc::now());
    let manifest = match verify_extracted_dir(&pending_dir) {
        Ok(manifest) => manifest,
        Err(err) => {
            let reason = format!("staged backup failed verification: {err}");
            quarantine_failed_pending(config_dir, &pending_dir, now);
            let result = RestoreResult {
                ok: false,
                applied_utc: now,
                before_restore_dir: None,
                restored_databases: 0,
                restored_files: 0,
                env_overridden_keys: Vec::new(),
                error: Some(reason),
            };
            persist_restore_result(config_dir, &result);
            return Some(result);
        }
    };

    let journal_path = pending_dir.join(APPLYING_JOURNAL_FILE);
    let existing_before_name = std::fs::read_to_string(&journal_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<ApplyingJournal>(&raw).ok())
        .map(|j| j.before_restore_dir)
        .filter(|name| !name.is_empty() && !name.contains('/') && !name.contains('\\'));

    let before_name = existing_before_name.unwrap_or_else(|| {
        unique_dir_name(
            config_dir,
            &format!("before-restore-{}", now.format("%Y-%m-%d-%H%M%S")),
        )
    });
    let before_dir = config_dir.join(&before_name);
    if let Err(err) = std::fs::create_dir_all(&before_dir) {
        let reason = format!("could not create pre-restore backup directory: {err}");
        quarantine_failed_pending(config_dir, &pending_dir, now);
        let result = RestoreResult {
            ok: false,
            applied_utc: now,
            before_restore_dir: None,
            restored_databases: 0,
            restored_files: 0,
            env_overridden_keys: manifest.env_overridden_keys,
            error: Some(reason),
        };
        persist_restore_result(config_dir, &result);
        return Some(result);
    }

    // Persist the pre-restore directory name before Phase A moves any live files so a hard
    // `SIGKILL` mid-Phase-A or mid-Phase-B resumes cleanly on the next startup without losing
    // the original pre-restore backup or tearing `pending-restore/`.
    if !journal_path.is_file() {
        let journal = ApplyingJournal {
            before_restore_dir: before_name.clone(),
        };
        if let Ok(json) = serde_json::to_string(&journal)
            && let Err(err) = state_file::save_atomic(&journal_path, &json)
        {
            let reason = format!("could not persist restore journal: {err}");
            let _ = std::fs::remove_dir_all(&before_dir);
            quarantine_failed_pending(config_dir, &pending_dir, now);
            let result = RestoreResult {
                ok: false,
                applied_utc: now,
                before_restore_dir: None,
                restored_databases: 0,
                restored_files: 0,
                env_overridden_keys: manifest.env_overridden_keys,
                error: Some(reason),
            };
            persist_restore_result(config_dir, &result);
            return Some(result);
        }
        sync_dir(&pending_dir);
    }

    let mut placed_new: Vec<PathBuf> = Vec::new();
    let mut moves_done: usize = 0;

    let swap_outcome = (|| -> std::io::Result<()> {
        // Phase A (idempotent): move all existing live SQLite databases (manifest-listed AND all
        // known Octo stores so unlisted live DBs never mix with restored state) plus WAL/SHM/
        // journal/lock/generation sidecars and durable config/key files into `before-restore-<ts>/`.
        // If a previous boot crashed after saving an original into `before_dir`, never overwrite
        // that saved original with a partially-placed file from the interrupted attempt.
        let mut db_names: Vec<String> = manifest.databases.iter().map(|d| d.filename.clone()).collect();
        for known_db in ["library.db", "accounts.db", "userdata.db"] {
            if !db_names.iter().any(|n| n.eq_ignore_ascii_case(known_db)) {
                db_names.push(known_db.to_string());
            }
        }
        let mut db_sidecars = Vec::new();
        for db_name in &db_names {
            for name in collect_db_and_sidecar_names(config_dir, db_name) {
                if !db_sidecars.contains(&name) {
                    db_sidecars.push(name);
                }
            }
        }
        for name in db_sidecars {
            let live_path = config_dir.join(&name);
            if live_path.exists() {
                let backup_path = before_dir.join(&name);
                if backup_path.exists() {
                    std::fs::remove_file(&live_path)?;
                } else {
                    std::fs::rename(&live_path, &backup_path)?;
                }
            }
        }

        for rel_path in files_replaced_by(&manifest) {
            let live_path = config_dir.join(&rel_path);
            if live_path.exists() {
                let backup_path = before_dir.join(&rel_path);
                if backup_path.exists() {
                    std::fs::remove_file(&live_path)?;
                } else {
                    if let Some(parent) = backup_path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::rename(&live_path, &backup_path)?;
                }
            }
        }
        sync_dir(&before_dir);
        sync_dir(config_dir);

        // Phase B (crash-safe & resumable): copy each staged database and file into a sibling temp
        // file, fsync, and atomically rename into `<config_dir>/`. Keeping `pending-restore/`
        // completely intact guarantees that a `SIGKILL` at any point can cleanly resume on next boot.
        for db in &manifest.databases {
            check_fault_seam(moves_done, seams)?;
            let src = pending_dir.join("databases").join(&db.filename);
            let dst = config_dir.join(&db.filename);
            copy_sync_and_rename(&src, &dst, false, None)?;
            placed_new.push(dst);
            moves_done += 1;
        }

        for entry in &manifest.files {
            check_fault_seam(moves_done, seams)?;
            let src = pending_dir.join("files").join(&entry.path);
            let dst = config_dir.join(&entry.path);
            let renew: Option<Renew> =
                (entry.path == stream_choices::CHOICES_FILE).then_some(stream_choices::with_new_epoch);
            copy_sync_and_rename(&src, &dst, is_secret(&entry.path), renew)?;
            placed_new.push(dst);
            moves_done += 1;
        }

        Ok(())
    })();

    if let Err(err) = swap_outcome {
        // Automatic rollback: remove newly placed files (and any stray restore temps) and move
        // every original file in `before_dir` back into `config_dir`.
        for placed in placed_new.iter().rev() {
            let _ = std::fs::remove_file(placed);
        }
        for db in &manifest.databases {
            let _ = std::fs::remove_file(config_dir.join(format!("{}.restore-tmp", db.filename)));
        }
        for entry in &manifest.files {
            let dst = config_dir.join(&entry.path);
            let _ = std::fs::remove_file(&dst);
            let _ = std::fs::remove_file(restore_temp_path(&dst));
        }
        restore_tree_from_before_dir(&before_dir, config_dir);
        let _ = std::fs::remove_dir_all(&before_dir);
        quarantine_failed_pending(config_dir, &pending_dir, now);
        sync_dir(config_dir);

        let result = RestoreResult {
            ok: false,
            applied_utc: now,
            before_restore_dir: None,
            restored_databases: 0,
            restored_files: 0,
            env_overridden_keys: manifest.env_overridden_keys,
            error: Some(format!("restore failed and was rolled back cleanly: {err}")),
        };
        persist_restore_result(config_dir, &result);
        return Some(result);
    }

    sync_dir(config_dir);
    let result = RestoreResult {
        ok: true,
        applied_utc: now,
        before_restore_dir: Some(before_name),
        restored_databases: manifest.databases.len(),
        restored_files: manifest.files.len(),
        env_overridden_keys: manifest.env_overridden_keys,
        error: None,
    };
    persist_restore_result(config_dir, &result);
    // Remove `ready.json` and `applying.json` FIRST so even if antivirus/OS locks prevent
    // `remove_dir_all(&pending_dir)` on Windows, the next startup never re-triggers a restore.
    let _ = std::fs::remove_file(&ready_marker);
    let _ = std::fs::remove_file(&journal_path);
    sync_dir(&pending_dir);
    if let Err(e) = std::fs::remove_dir_all(&pending_dir) {
        warn!(
            "could not remove applied pending-restore directory {}: {e}",
            pending_dir.display()
        );
    }
    sync_dir(config_dir);
    Some(result)
}

fn restore_temp_path(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".restore-tmp");
    dst.with_file_name(name)
}

/// What a restored file's contents become, when they may not come back just as they were.
type Renew = fn(Vec<u8>) -> Vec<u8>;

fn copy_sync_and_rename(
    src: &Path,
    dst: &Path,
    private_permissions: bool,
    renew: Option<Renew>,
) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = restore_temp_path(dst);
    let _ = std::fs::remove_file(&tmp);
    {
        let mut writer = File::create(&tmp)?;
        if private_permissions {
            enforce_private_permissions(&tmp)?;
        }
        match renew {
            Some(renew) => writer.write_all(&renew(std::fs::read(src)?))?,
            None => {
                std::io::copy(&mut File::open(src)?, &mut writer)?;
            }
        }
        writer.sync_all()?;
    }
    std::fs::rename(&tmp, dst)?;
    if let Some(parent) = dst.parent() {
        sync_dir(parent);
    }
    Ok(())
}

fn restore_tree_from_before_dir(before_dir: &Path, config_dir: &Path) {
    fn walk(base: &Path, current: &Path, config_dir: &Path) {
        let Ok(entries) = std::fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                walk(base, &path, config_dir);
                continue;
            }
            if let Ok(rel) = path.strip_prefix(base) {
                let target = config_dir.join(rel);
                if let Some(parent) = target.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(rollback_err) = std::fs::rename(&path, &target) {
                    warn!(
                        "restore rollback could not restore {} from {}: {rollback_err}",
                        target.display(),
                        path.display()
                    );
                }
            }
        }
    }
    walk(before_dir, before_dir, config_dir);
}

fn check_fault_seam(moves_done: usize, seams: Option<&RestoreSeams>) -> std::io::Result<()> {
    if let Some(limit) = seams.and_then(|s| s.fail_after_moves)
        && moves_done >= limit
    {
        return Err(std::io::Error::other("simulated mid-swap restore failure"));
    }
    Ok(())
}

/// Collects every file in `config_dir` belonging to SQLite database `filename` (for example
/// `library.db`): the main file, WAL/SHM/lock/owner/before-migration sidecars, `.gen` records,
/// and any numbered generation files (`library.<n>.db`, `library.<n>.db-wal`, etc.).
pub(crate) fn collect_db_and_sidecar_names(config_dir: &Path, filename: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(config_dir) else {
        return Vec::new();
    };
    let (stem, ext) = match filename.rsplit_once('.') {
        Some((s, e)) => (s, Some(e)),
        None => (filename, None),
    };
    let gen_prefix = format!("{stem}.gen");
    let numbered_prefix = format!("{stem}.");
    let numbered_ext = ext.map(|e| format!(".{e}"));

    let mut matched = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_exact_or_sidecar = name == filename
            || name == format!("{filename}-wal")
            || name == format!("{filename}-shm")
            || name == format!("{filename}.lock")
            || name == format!("{filename}.owner")
            || name.starts_with(&format!("{filename}.owner."))
            || name == format!("{filename}.before-migration")
            || name == format!("{filename}.tmp");
        let is_gen = name == gen_prefix || name.starts_with(&format!("{gen_prefix}."));
        let is_numbered_gen = name.strip_prefix(&numbered_prefix).is_some_and(|rest| {
            let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_len == 0 {
                return false;
            }
            let after_digits = &rest[digits_len..];
            match &numbered_ext {
                Some(dot_ext) => {
                    after_digits == dot_ext
                        || after_digits == format!("{dot_ext}-wal")
                        || after_digits == format!("{dot_ext}-shm")
                        || after_digits.starts_with(&format!("{dot_ext}."))
                }
                None => {
                    after_digits.is_empty()
                        || after_digits == "-wal"
                        || after_digits == "-shm"
                        || after_digits.starts_with('.')
                }
            }
        });
        if is_exact_or_sidecar || is_gen || is_numbered_gen {
            matched.push(name);
        }
    }
    matched.sort();
    matched
}

fn clean_stale_staging_temps(config_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(config_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(".pending-restore-tmp-") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn quarantine_failed_pending(config_dir: &Path, pending_dir: &Path, now: DateTime<Utc>) {
    let failed_name = unique_dir_name(
        config_dir,
        &format!("pending-restore.failed-{}", now.format("%Y-%m-%d-%H%M%S")),
    );
    let target = config_dir.join(failed_name);
    if std::fs::rename(pending_dir, &target).is_err() {
        let _ = std::fs::remove_dir_all(pending_dir);
    }
}

fn unique_dir_name(parent: &Path, base: &str) -> String {
    if !parent.join(base).exists() {
        return base.to_string();
    }
    for n in 1u32.. {
        let candidate = format!("{base}-{n}");
        if !parent.join(&candidate).exists() {
            return candidate;
        }
    }
    base.to_string()
}

fn persist_restore_result(config_dir: &Path, result: &RestoreResult) {
    let path = config_dir.join(RESTORE_RESULT_FILE);
    if let Ok(json) = serde_json::to_string_pretty(result)
        && let Err(e) = state_file::save_atomic(&path, &json)
    {
        warn!("could not save restore-result.json: {e}");
    }
}

#[cfg(unix)]
fn enforce_private_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn enforce_private_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(folder) = File::open(dir) {
        let _ = folder.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}
