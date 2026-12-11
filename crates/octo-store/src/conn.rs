//! Opening SQLite connections, the schema and its migrations, and copies of the file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::ffi::ErrorCode;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::store::StoreError;

pub(crate) const BUSY: Duration = Duration::from_secs(5);
const DETAIL_CHARS: usize = 500;

/// The table the store keeps its versions in, made before any migration.
pub(crate) const META_DDL: &str =
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL) STRICT";

/// The library database's schema: its version, the oldest version that can still read a file written at it, and
/// the migrations that bring a file from version 0 up to it.
#[derive(Debug, Clone, Copy)]
pub struct Schema {
    pub version: u32,
    pub min_reader_version: u32,
    pub migrations: &'static [Migration],
}

/// SQL that brings a file from `to_version - 1` to `to_version`.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub to_version: u32,
    pub sql: &'static str,
}

impl Schema {
    pub(crate) fn validate(&self) -> Result<(), StoreError> {
        if self.version == 0 {
            return Err(StoreError::Schema("the version must be 1 or more".to_string()));
        }
        if self.min_reader_version == 0 || self.min_reader_version > self.version {
            return Err(StoreError::Schema(format!(
                "min_reader_version {} must be between 1 and the version {}",
                self.min_reader_version, self.version
            )));
        }
        for (place, migration) in self.migrations.iter().enumerate() {
            if usize::try_from(migration.to_version).ok() != Some(place + 1) {
                return Err(StoreError::Schema(format!(
                    "migrations must go to 1, 2, 3 and on in order; place {} goes to {}",
                    place + 1,
                    migration.to_version
                )));
            }
        }
        if usize::try_from(self.version).ok() != Some(self.migrations.len()) {
            return Err(StoreError::Schema(format!(
                "version {} needs {} migrations, not {}",
                self.version,
                self.version,
                self.migrations.len()
            )));
        }
        Ok(())
    }
}

/// Why the writer connection did not open.
#[derive(Debug)]
pub(crate) enum OpenFail {
    Corrupt(String),
    TooNew {
        file_version: u32,
        min_reader_version: u32,
    },
    Failed(String),
}

pub(crate) struct Opened {
    pub(crate) schema_version: u32,
    pub(crate) migrated_from: Option<u32>,
    pub(crate) mode: String,
}

fn fail(e: rusqlite::Error) -> OpenFail {
    match e.sqlite_error_code() {
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => OpenFail::Corrupt(e.to_string()),
        _ => OpenFail::Failed(e.to_string()),
    }
}

fn open_raw(db: &Path, vfs: Option<&str>, flags: OpenFlags) -> rusqlite::Result<Connection> {
    match vfs {
        Some(vfs) => Connection::open_with_flags_and_vfs(db, flags, vfs),
        None => Connection::open_with_flags(db, flags),
    }
}

/// The writer: WAL, `synchronous=NORMAL`, foreign keys on, checked, migrated (after a copy to `before` when the file
/// holds an older version). `exclusive` holds SQLite's locks for the connection's life, for a folder that takes no
/// locks (set before WAL, so the WAL index lives in memory). It closes with no checkpoint of its own: the writer
/// thread checkpoints only on a clean close, so a server that was taken over leaves the old generation as it is.
/// `checked` skips `quick_check` for a copy `check_copy` has just passed.
pub(crate) fn open_writer(
    db: &Path,
    before: &Path,
    vfs: Option<&str>,
    exclusive: bool,
    checked: bool,
    schema: &Schema,
) -> Result<(Connection, Opened), OpenFail> {
    let flags =
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = open_raw(db, vfs, flags).map_err(fail)?;
    conn.busy_timeout(BUSY).map_err(fail)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(fail)?;
    if exclusive {
        let _: String = conn
            .query_row("PRAGMA locking_mode = EXCLUSIVE", [], |row| row.get(0))
            .map_err(fail)?;
    }
    let journal: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(fail)?;
    if !journal.eq_ignore_ascii_case("wal") {
        return Err(OpenFail::Failed(format!(
            "the library database stayed in {journal} mode"
        )));
    }
    conn.pragma_update(None, "synchronous", "NORMAL").map_err(fail)?;
    conn.pragma_update(None, "foreign_keys", true).map_err(fail)?;
    let _ = conn.pragma_update(None, "cache_size", -65_536i64);
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "mmap_size", 268_435_456i64);
    let _ = conn.pragma_update(None, "wal_autocheckpoint", 4000i64);
    if !checked {
        check(&conn)?;
    }
    let (schema_version, migrated_from) = migrate(&mut conn, before, schema)?;
    let locking: String = conn
        .query_row("PRAGMA locking_mode", [], |row| row.get(0))
        .map_err(fail)?;
    let mode = format!("{}, {}", journal.to_lowercase(), locking.to_lowercase());
    Ok((
        conn,
        Opened {
            schema_version,
            migrated_from,
            mode,
        },
    ))
}

/// A reader: the same file, `query_only`, closed with no checkpoint (the readers close after the writer, and the
/// last connection to close would otherwise checkpoint the log the writer left).
pub(crate) fn open_reader(db: &Path, vfs: Option<&str>) -> rusqlite::Result<Connection> {
    let conn = open_raw(
        db,
        vfs,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "query_only", true)?;
    let _ = conn.pragma_update(None, "cache_size", -32_768i64);
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "mmap_size", 268_435_456i64);
    Ok(conn)
}

/// The source of a copy: read only through `query_only`, and closed without a checkpoint, so the copy writes nothing
/// to a generation a stopped server may still write.
pub(crate) fn open_copy_source(
    db: &Path,
    vfs: Option<&str>,
    exclusive: bool,
) -> rusqlite::Result<Connection> {
    let conn = open_raw(
        db,
        vfs,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if exclusive {
        let _: String = conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |row| row.get(0))?;
    }
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

/// The file a copy is written to: new, and used by this connection alone.
pub(crate) fn open_copy_dest(db: &Path, vfs: Option<&str>) -> rusqlite::Result<Connection> {
    let conn = open_raw(
        db,
        vfs,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY)?;
    Ok(conn)
}

/// Opens a finished copy the way the writer would and runs `quick_check` on it.
pub(crate) fn check_copy(db: &Path, vfs: Option<&str>, exclusive: bool) -> Result<(), OpenFail> {
    let conn = open_raw(
        db,
        vfs,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(fail)?;
    conn.busy_timeout(BUSY).map_err(fail)?;
    if exclusive {
        let _: String = conn
            .query_row("PRAGMA locking_mode = EXCLUSIVE", [], |row| row.get(0))
            .map_err(fail)?;
    }
    check(&conn)
}

fn check(conn: &Connection) -> Result<(), OpenFail> {
    let mut statement = conn.prepare("PRAGMA quick_check").map_err(fail)?;
    let answers = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(fail)?
        .collect::<rusqlite::Result<Vec<String>>>()
        .map_err(fail)?;
    if answers == ["ok"] {
        return Ok(());
    }
    Err(OpenFail::Corrupt(
        answers.join("; ").chars().take(DETAIL_CHARS).collect(),
    ))
}

fn meta_version(conn: &Connection, key: &str) -> Result<Option<u32>, OpenFail> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
        .optional()
        .map_err(fail)?;
    match value {
        None => Ok(None),
        Some(text) => text
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| OpenFail::Failed(format!("the library database's {key} reads {text:?}"))),
    }
}

fn set_meta(tx: &Transaction<'_>, key: &str, value: u32) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value.to_string()],
    )?;
    Ok(())
}

/// The path of the copy kept before a migration.
pub(crate) fn before_migration_path(db: &Path) -> PathBuf {
    let name = db
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    db.with_file_name(format!("{name}.before-migration"))
}

/// Brings the file up to `schema`, after a copy of it to `before` when it already holds an older version.
/// Returns `(schema_version, migrated_from)` where `migrated_from` is `Some(stored)` only when an
/// existing database (`stored > 0`) was upgraded to a newer schema version.
fn migrate(conn: &mut Connection, before: &Path, schema: &Schema) -> Result<(u32, Option<u32>), OpenFail> {
    conn.execute_batch(META_DDL).map_err(fail)?;
    let stored = meta_version(conn, "schema_version")?.unwrap_or(0);
    let min_reader = meta_version(conn, "min_reader_version")?.unwrap_or(stored);
    if stored > schema.version {
        if min_reader > schema.version {
            return Err(OpenFail::TooNew {
                file_version: stored,
                min_reader_version: min_reader,
            });
        }
        return Ok((stored, None));
    }
    if stored == schema.version {
        return Ok((stored, None));
    }
    if stored >= 1 {
        snapshot_to(conn, before).map_err(|e| {
            OpenFail::Failed(format!(
                "could not save a copy of the library database before upgrading it: {e}"
            ))
        })?;
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(fail)?;
    for migration in schema.migrations.iter().filter(|m| m.to_version > stored) {
        tx.execute_batch(migration.sql).map_err(|e| {
            OpenFail::Failed(format!(
                "schema upgrade to version {} failed: {e}",
                migration.to_version
            ))
        })?;
    }
    set_meta(&tx, "schema_version", schema.version).map_err(fail)?;
    set_meta(&tx, "min_reader_version", schema.min_reader_version).map_err(fail)?;
    tx.commit().map_err(fail)?;
    let migrated_from = (stored > 0).then_some(stored);
    Ok((schema.version, migrated_from))
}

/// Copies an on-disk SQLite database at `source` to `dest` via SQLite's online Backup API without
/// mutating or checkpointing `source`. Writes through `<dest>.tmp` and renames into place.
pub fn snapshot_file(source: &Path, dest: &Path) -> Result<u64, StoreError> {
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| StoreError::Path(format!("{} names no file", dest.display())))?;
    let tmp = dest.with_file_name(format!("{name}.tmp"));
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let src = open_copy_source(source, None, false)?;
    let result = (|| -> Result<(), StoreError> {
        let mut dst = open_copy_dest(&tmp, None)?;
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        let mut busy_retries = 0u32;
        loop {
            match backup.step(256)? {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More => {
                    busy_retries = 0;
                }
                _ => {
                    busy_retries += 1;
                    if busy_retries > 1000 {
                        return Err(StoreError::Refused(
                            "SQLite database stayed busy while taking snapshot".to_string(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        Ok(())
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    std::fs::rename(&tmp, dest)?;
    Ok(std::fs::metadata(dest)?.len())
}

/// Writes a consistent copy of the database to `dest`: `VACUUM INTO` a `.tmp` beside it, then a rename over it.
pub(crate) fn snapshot_to(conn: &Connection, dest: &Path) -> Result<u64, StoreError> {
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| StoreError::Path(format!("{} names no file", dest.display())))?;
    let tmp = dest.with_file_name(format!("{name}.tmp"));
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let tmp_text = tmp
        .to_str()
        .ok_or_else(|| StoreError::Path(format!("{} is not valid text", tmp.display())))?;
    if let Err(err) = conn.execute("VACUUM INTO ?1", [tmp_text]) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(std::fs::metadata(dest)?.len())
}
