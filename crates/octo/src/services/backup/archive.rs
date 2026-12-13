//! ZIP archive creation, strict path/size/checksum verification, and SQLite integrity checks
//! for Octo backups and staged restores.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::error::BackupError;
use super::registry::is_excluded_rel_path;

/// Current JSON manifest schema version inside backup archives.
pub const MANIFEST_FORMAT_VERSION: u32 = 1;
/// Hard ceiling on total uncompressed bytes extracted from an untrusted archive (2 GiB).
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Hard ceiling on ZIP entries accepted from an untrusted archive.
pub const MAX_ARCHIVE_ENTRIES: usize = 50_000;

/// The largest encrypted backup the Backup & restore page takes back (512 MiB).
pub const MAX_BACKUP_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

/// Metadata stored at `manifest.json` inside every encrypted backup archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    pub format_version: u32,
    pub octo_version: String,
    #[serde(with = "octo_core::json::datetime::utc")]
    pub created_utc: DateTime<Utc>,
    pub databases: Vec<BackupDbEntry>,
    pub files: Vec<BackupFileEntry>,
    #[serde(default)]
    pub env_overridden_keys: Vec<String>,
    /// Every config file and folder the backup would have held had it been there, so a restore
    /// knows a missing one was missing. None in backups made before Octo wrote this down, which
    /// also left out many files ([`super::restore::LOOKED_FOR_BEFORE_IT_WAS_WRITTEN`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub looked_for: Option<Vec<String>>,
}

/// Refuses a backup no restore would accept, before anyone relies on it.
pub fn check_restorable(manifest: &BackupManifest) -> Result<(), BackupError> {
    let sizes = || {
        let databases = manifest
            .databases
            .iter()
            .map(|d| (d.filename.as_str(), d.size_bytes));
        let files = manifest.files.iter().map(|f| (f.path.as_str(), f.size_bytes));
        databases.chain(files)
    };
    let total: u64 = sizes().map(|(_, bytes)| bytes).sum();
    if total > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
        let (largest, bytes) = sizes().max_by_key(|(_, bytes)| *bytes).unwrap_or_default();
        return Err(BackupError::TooLarge(format!(
            "it holds {} MB and Octo can restore at most {} MB. The largest part is {largest} ({} MB)",
            total / (1024 * 1024),
            MAX_ARCHIVE_UNCOMPRESSED_BYTES / (1024 * 1024),
            bytes / (1024 * 1024),
        )));
    }
    let count = sizes().count() + 1;
    if count > MAX_ARCHIVE_ENTRIES {
        return Err(BackupError::TooLarge(format!(
            "it holds {count} files and Octo can restore at most {MAX_ARCHIVE_ENTRIES}"
        )));
    }
    Ok(())
}

/// Refuses an encrypted backup the Backup & restore page would not take back.
pub fn check_uploadable(bytes: usize) -> Result<(), BackupError> {
    if bytes > MAX_BACKUP_UPLOAD_BYTES {
        return Err(BackupError::TooLarge(format!(
            "the file is {} MB and Octo can restore at most {} MB",
            bytes / (1024 * 1024),
            MAX_BACKUP_UPLOAD_BYTES / (1024 * 1024),
        )));
    }
    Ok(())
}

/// One snapshotted SQLite database recorded in a backup or snapshot manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupDbEntry {
    pub name: String,
    pub filename: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub schema_version: u32,
}

/// One configuration or state file recorded in a backup manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileEntry {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Computes lowercase hex SHA-256 and exact byte length of a file on disk.
pub fn sha256_file(path: &Path) -> Result<(String, u64), BackupError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), total))
}

/// Builds an immutable SQLite `file:` URI so opening a WAL-mode database snapshot read-only
/// never creates `-shm` or `-wal` sidecar files in the staging or snapshot directory.
fn sqlite_immutable_uri(path: &Path) -> String {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let slashes = stripped.replace('\\', "/");
    let with_leading_slash = if slashes.starts_with('/') {
        slashes
    } else {
        format!("/{slashes}")
    };
    let mut encoded = String::with_capacity(with_leading_slash.len() + 24);
    encoded.push_str("file://");
    for ch in with_leading_slash.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?immutable=1");
    encoded
}

/// Opens a SQLite database file read-only (`immutable=1`), verifies `PRAGMA integrity_check`
/// returns `"ok"`, and returns its `meta.schema_version` (or `0` if no `meta` table exists).
pub fn verify_sqlite_integrity(path: &Path) -> Result<u32, BackupError> {
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
    let uri = sqlite_immutable_uri(path);
    let conn = Connection::open_with_flags(&uri, flags)
        .map_err(|e| BackupError::DatabaseCorrupt(format!("{}: {e}", file_label(path))))?;
    let mut stmt = conn
        .prepare("PRAGMA integrity_check")
        .map_err(|e| BackupError::DatabaseCorrupt(format!("{}: {e}", file_label(path))))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| BackupError::DatabaseCorrupt(format!("{}: {e}", file_label(path))))?
        .collect::<rusqlite::Result<Vec<String>>>()
        .map_err(|e| BackupError::DatabaseCorrupt(format!("{}: {e}", file_label(path))))?;
    if rows != ["ok"] {
        let detail = rows.join("; ");
        return Err(BackupError::DatabaseCorrupt(format!(
            "{}: {detail}",
            file_label(path)
        )));
    }

    let schema_version = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Ok(schema_version)
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Validates that a single filename (such as `library.db`) is safe and not excluded.
pub fn validate_db_filename(filename: &str) -> Result<(), BackupError> {
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
        || filename == "."
        || filename == ".."
        || is_excluded_rel_path(filename)
    {
        return Err(BackupError::InvalidArchive(format!(
            "unsafe database filename '{filename}'"
        )));
    }
    Ok(())
}

/// Validates a relative path stored under `files/` in an archive.
/// Rejects excluded runtime/cache paths and any SQLite database or sidecar extension so `files/`
/// can never bypass SQLite integrity checks or overwrite verified `databases/` entries.
pub fn validate_file_rel_path(rel: &str) -> Result<(), BackupError> {
    let lower = rel.to_ascii_lowercase();
    let is_db_like = lower.ends_with(".db")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite3")
        || lower.ends_with(".db-wal")
        || lower.ends_with(".db-shm")
        || lower.ends_with(".db-journal")
        || lower.ends_with(".gen");
    if is_db_like || is_excluded_rel_path(rel) {
        return Err(BackupError::InvalidArchive(format!(
            "disallowed or unsafe file path '{rel}'"
        )));
    }
    Ok(())
}

/// Validates an archive entry path (`manifest.json`, `databases/<filename>`, or `files/<rel>`).
fn validate_archive_entry_path(name: &str) -> Result<(), BackupError> {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || name.ends_with('/')
    {
        return Err(BackupError::InvalidArchive(format!(
            "invalid archive entry path '{name}'"
        )));
    }
    if name == "manifest.json" {
        return Ok(());
    }
    if let Some(filename) = name.strip_prefix("databases/") {
        return validate_db_filename(filename);
    }
    if let Some(rel) = name.strip_prefix("files/") {
        return validate_file_rel_path(rel);
    }
    Err(BackupError::InvalidArchive(format!(
        "unexpected archive entry '{name}'"
    )))
}

/// Builds a deflate-compressed ZIP archive containing `manifest.json`, every listed database
/// under `databases/`, and every listed config file under `files/`.
pub fn build_zip_archive(staging_dir: &Path, manifest: &BackupManifest) -> Result<Vec<u8>, BackupError> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut cursor);
        let options =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        let manifest_bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|e| BackupError::Io(format!("could not serialize manifest: {e}")))?;
        zip.start_file("manifest.json", options)
            .map_err(|e| BackupError::Io(format!("could not write manifest to archive: {e}")))?;
        zip.write_all(&manifest_bytes)?;

        for db in &manifest.databases {
            validate_db_filename(&db.filename)?;
            let src = staging_dir.join("databases").join(&db.filename);
            let archive_name = format!("databases/{}", db.filename);
            zip.start_file(&archive_name, options)
                .map_err(|e| BackupError::Io(format!("could not add {archive_name}: {e}")))?;
            let mut file = File::open(&src)?;
            std::io::copy(&mut file, &mut zip)?;
        }

        for entry in &manifest.files {
            validate_file_rel_path(&entry.path)?;
            let src = staging_dir.join("files").join(&entry.path);
            let archive_name = format!("files/{}", entry.path);
            zip.start_file(&archive_name, options)
                .map_err(|e| BackupError::Io(format!("could not add {archive_name}: {e}")))?;
            let mut file = File::open(&src)?;
            std::io::copy(&mut file, &mut zip)?;
        }

        zip.finish()
            .map_err(|e| BackupError::Io(format!("could not finalize backup archive: {e}")))?;
    }
    Ok(cursor.into_inner())
}

/// Extracts `zip_bytes` into `dest_dir` with strict path, duplicate, and zip-bomb enforcement,
/// then verifies `manifest.json`, every file/database SHA-256 checksum, and `PRAGMA integrity_check`
/// on every extracted SQLite database.
pub fn extract_and_verify_zip(zip_bytes: &[u8], dest_dir: &Path) -> Result<BackupManifest, BackupError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))
        .map_err(|e| BackupError::InvalidArchive(format!("not a valid ZIP archive: {e}")))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(BackupError::InvalidArchive(format!(
            "archive contains {} entries, exceeding the {} entry limit",
            archive.len(),
            MAX_ARCHIVE_ENTRIES
        )));
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    let mut entries_to_extract: Vec<(usize, String)> = Vec::with_capacity(archive.len());
    for idx in 0..archive.len() {
        let entry = archive
            .by_index_raw(idx)
            .map_err(|e| BackupError::InvalidArchive(format!("could not read entry {idx}: {e}")))?;
        let raw_name = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(_) => {
                return Err(BackupError::InvalidArchive(
                    "archive entry has invalid UTF-8 name".to_string(),
                ));
            }
        };
        if raw_name.ends_with('/') {
            continue;
        }
        validate_archive_entry_path(&raw_name)?;
        if !seen_names.insert(raw_name.clone()) {
            return Err(BackupError::InvalidArchive(format!(
                "duplicate archive entry '{raw_name}'"
            )));
        }
        entries_to_extract.push((idx, raw_name));
    }

    std::fs::create_dir_all(dest_dir)?;
    let mut total_bytes: u64 = 0;
    let mut buf = [0u8; 64 * 1024];

    for (idx, raw_name) in entries_to_extract {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| BackupError::InvalidArchive(format!("could not open '{raw_name}': {e}")))?;

        let out_path = dest_dir.join(&raw_name);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out_file = create_private(&out_path)?;
        loop {
            let read = entry
                .read(&mut buf)
                .map_err(|e| BackupError::InvalidArchive(format!("could not extract '{raw_name}': {e}")))?;
            if read == 0 {
                break;
            }
            total_bytes = total_bytes.saturating_add(read as u64);
            if total_bytes > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
                return Err(BackupError::InvalidArchive(format!(
                    "archive uncompressed size exceeds the {} MiB limit",
                    MAX_ARCHIVE_UNCOMPRESSED_BYTES / (1024 * 1024)
                )));
            }
            out_file.write_all(&buf[..read])?;
        }
        out_file.sync_all()?;
    }

    verify_extracted_dir(dest_dir)
}

/// A new file only its owner can read: what is unpacked holds keys and passwords, and may wait in
/// the config folder until the next start.
fn create_private(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Re-verifies an extracted backup directory (`manifest.json`, path safety, exact file set,
/// SHA-256 checksums, and `PRAGMA integrity_check` on every database).
pub fn verify_extracted_dir(dest_dir: &Path) -> Result<BackupManifest, BackupError> {
    let manifest_path = dest_dir.join("manifest.json");
    let manifest_bytes = std::fs::read(&manifest_path)
        .map_err(|_| BackupError::InvalidArchive("backup archive is missing manifest.json".to_string()))?;
    let manifest: BackupManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| BackupError::InvalidArchive(format!("manifest.json is invalid: {e}")))?;
    if manifest.format_version != MANIFEST_FORMAT_VERSION {
        return Err(BackupError::InvalidArchive(format!(
            "unsupported manifest version {}",
            manifest.format_version
        )));
    }

    let mut expected_dbs = HashSet::new();
    let mut db_paths = Vec::with_capacity(manifest.databases.len());
    for db in &manifest.databases {
        validate_db_filename(&db.filename)?;
        if !expected_dbs.insert(db.filename.clone()) {
            return Err(BackupError::InvalidArchive(format!(
                "manifest lists database '{}' more than once",
                db.filename
            )));
        }
        let path = dest_dir.join("databases").join(&db.filename);
        if !path.is_file() {
            return Err(BackupError::InvalidArchive(format!(
                "missing database '{}'",
                db.filename
            )));
        }
        let (sha256, size) = sha256_file(&path)?;
        if size != db.size_bytes || !sha256.eq_ignore_ascii_case(&db.sha256) {
            return Err(BackupError::InvalidArchive(format!(
                "checksum mismatch for database '{}'",
                db.filename
            )));
        }
        db_paths.push(path);
    }

    let mut expected_files = HashSet::new();
    for entry in &manifest.files {
        validate_file_rel_path(&entry.path)?;
        if !expected_files.insert(entry.path.clone()) {
            return Err(BackupError::InvalidArchive(format!(
                "manifest lists file '{}' more than once",
                entry.path
            )));
        }
        let path = dest_dir.join("files").join(&entry.path);
        if !path.is_file() {
            return Err(BackupError::InvalidArchive(format!(
                "missing file '{}'",
                entry.path
            )));
        }
        let (sha256, size) = sha256_file(&path)?;
        if size != entry.size_bytes || !sha256.eq_ignore_ascii_case(&entry.sha256) {
            return Err(BackupError::InvalidArchive(format!(
                "checksum mismatch for file '{}'",
                entry.path
            )));
        }
    }

    // Reject any unexpected extra files that were extracted outside the manifest.
    let db_dir = dest_dir.join("databases");
    if db_dir.is_dir() {
        for rel in collect_relative_files(&db_dir)? {
            if !expected_dbs.contains(&rel) {
                return Err(BackupError::InvalidArchive(format!(
                    "unexpected database file '{rel}' not listed in manifest"
                )));
            }
        }
    }
    let files_dir = dest_dir.join("files");
    if files_dir.is_dir() {
        for rel in collect_relative_files(&files_dir)? {
            if !expected_files.contains(&rel) {
                return Err(BackupError::InvalidArchive(format!(
                    "unexpected file '{rel}' not listed in manifest"
                )));
            }
        }
    }

    // Verify SQLite integrity after checking file lists (and with immutable=1 so no sidecar is created).
    for path in &db_paths {
        verify_sqlite_integrity(path)?;
    }

    Ok(manifest)
}

/// Recursively collects forward-slash relative file paths under `root`.
pub(crate) fn collect_relative_files(root: &Path) -> Result<Vec<String>, BackupError> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if file_type.is_dir() {
                stack.push((entry.path(), rel));
            } else if file_type.is_file() {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}
