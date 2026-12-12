//! The store's named values: rules, versions, counters, witnesses and held absences, and the
//! library rows they belong to.

use std::path::{Path, PathBuf};

use octo_library::LibPath;
use octo_library::read::Container;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::error::LibraryError;

pub mod keys {
    use octo_library::read::Container;

    pub const DERIVE_VERSION: &str = "derive_version";
    pub const ORACLE_WASM_SHA256: &str = "oracle_wasm_sha256";
    /// The Navidrome settings read in Navidrome mode.
    pub const NAVIDROME_SETTINGS: &str = "navidrome_rules";
    pub const NAVIDROME_VERSION: &str = "navidrome_version";
    pub const PASS_COUNTER: &str = "pass_counter";
    /// Present while no adoption reads `pairing` (Octo mode): no pairing row is written.
    pub const PAIRING_OFF: &str = "pairing_off";
    /// Unique identifier for this store file; a freshly rebuilt store gets a fresh UUID.
    pub const STORE_ID: &str = "store_id";

    pub fn witnesses(lib: i64) -> String {
        format!("witnesses:{lib}")
    }

    pub fn witness_reserve(lib: i64) -> String {
        format!("witness_reserve:{lib}")
    }

    /// The library's album and track rules with their sources.
    pub fn rules(lib: i64) -> String {
        format!("rules:{lib}")
    }

    pub fn held(lib: i64) -> String {
        format!("held:{lib}")
    }

    pub fn unreadable_new(lib: i64) -> String {
        format!("unreadable_new:{lib}")
    }

    pub fn proof_epoch(lib: i64) -> String {
        format!("proof_epoch:{lib}")
    }

    pub fn last_whole_pass(lib: i64) -> String {
        format!("last_whole_pass:{lib}")
    }

    pub fn extract_version(container: Container) -> String {
        format!("extract_version:{}", container.name())
    }
}

pub fn get(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
        .optional()
}

pub fn set(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn get_json<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>, LibraryError> {
    match get(conn, key)? {
        None => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| LibraryError::Stored {
                key: key.to_owned(),
                reason: error.to_string(),
            }),
    }
}

pub fn set_json<T: Serialize + ?Sized>(conn: &Connection, key: &str, value: &T) -> Result<(), LibraryError> {
    let text = serde_json::to_string(value).map_err(|error| LibraryError::Stored {
        key: key.to_owned(),
        reason: error.to_string(),
    })?;
    Ok(set(conn, key, &text)?)
}

pub fn get_i64(conn: &Connection, key: &str) -> Result<Option<i64>, LibraryError> {
    match get(conn, key)? {
        None => Ok(None),
        Some(text) => text.parse().map(Some).map_err(|_| LibraryError::Stored {
            key: key.to_owned(),
            reason: format!("{text:?} is not a number"),
        }),
    }
}

fn bump(conn: &Connection, key: &str) -> Result<i64, LibraryError> {
    let next = get_i64(conn, key)?.unwrap_or(0) + 1;
    set(conn, key, &next.to_string())?;
    Ok(next)
}

/// The next pass number, counted over every library; the first is 1.
pub fn next_pass(conn: &Connection) -> Result<i64, LibraryError> {
    bump(conn, keys::PASS_COUNTER)
}

/// Moves a library's proof counter, as every proven whole pass does.
pub fn bump_proof_epoch(conn: &Connection, lib: i64) -> Result<i64, LibraryError> {
    bump(conn, &keys::proof_epoch(lib))
}

/// A file that proves the mount when it stats with this size and time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Witness {
    pub path: LibPath,
    pub size: i64,
    pub mtime_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WitnessSet {
    /// The store holds no present row.
    NoneFlag,
    List(Vec<Witness>),
}

/// The stored text of the `none` flag; a trigger replaces it when a present row arrives.
pub const NONE_FLAG_TEXT: &str = r#"{"none":true}"#;

pub const MAX_WITNESSES: usize = 8;
pub const MAX_WITNESS_RESERVE: usize = 24;

/// Reads the store's unique identifier when present.
pub fn store_id(conn: &Connection) -> rusqlite::Result<Option<String>> {
    get(conn, keys::STORE_ID)
}

/// Returns the store's unique identifier, generating and storing a fresh UUID when absent.
pub fn ensure_store_id(conn: &Connection) -> rusqlite::Result<String> {
    if let Some(existing) = store_id(conn)?
        && !existing.trim().is_empty()
    {
        return Ok(existing);
    }
    let fresh = uuid::Uuid::new_v4().to_string();
    set(conn, keys::STORE_ID, &fresh)?;
    Ok(fresh)
}

/// Reads the reserve witnesses kept for fast promotion when Octo removes primary witnesses.
pub fn witness_reserve(conn: &Connection, lib: i64) -> Result<Vec<Witness>, LibraryError> {
    Ok(get_json::<Vec<Witness>>(conn, &keys::witness_reserve(lib))?.unwrap_or_default())
}

/// Stores up to [`MAX_WITNESS_RESERVE`] reserve witnesses for `lib`.
pub fn set_witness_reserve(conn: &Connection, lib: i64, list: &[Witness]) -> Result<(), LibraryError> {
    let key = keys::witness_reserve(lib);
    set_json(conn, &key, &list[..list.len().min(MAX_WITNESS_RESERVE)])
}

pub fn witnesses(conn: &Connection, lib: i64) -> Result<Option<WitnessSet>, LibraryError> {
    let key = keys::witnesses(lib);
    match get(conn, &key)? {
        None => Ok(None),
        Some(text) if text == NONE_FLAG_TEXT => Ok(Some(WitnessSet::NoneFlag)),
        Some(text) => serde_json::from_str(&text)
            .map(|list| Some(WitnessSet::List(list)))
            .map_err(|error| LibraryError::Stored {
                key,
                reason: error.to_string(),
            }),
    }
}

/// Stores a library's witnesses; of a longer list, the first [`MAX_WITNESSES`] are kept (the
/// caller orders them by preference).
pub fn set_witnesses(conn: &Connection, lib: i64, set_to: &WitnessSet) -> Result<(), LibraryError> {
    let key = keys::witnesses(lib);
    match set_to {
        WitnessSet::NoneFlag => Ok(set(conn, &key, NONE_FLAG_TEXT)?),
        WitnessSet::List(list) => set_json(conn, &key, &list[..list.len().min(MAX_WITNESSES)]),
    }
}

/// Absences held until the next whole pass re-stats them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldAbsences {
    pub count: i64,
    pub since_pass: i64,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastWholePass {
    pub pass: i64,
    pub ended_ms: i64,
    pub proven: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryRow {
    pub lib: i64,
    pub navidrome_library_id: i64,
    /// The root's path inside Navidrome's library; empty when they are the same folder.
    pub navidrome_prefix: LibPath,
    pub name: String,
    pub root: PathBuf,
    pub created_utc: i64,
}

/// Adds a library; its witnesses start as the `none` flag.
pub fn create_library(
    conn: &Connection,
    name: &str,
    root: &Path,
    navidrome_library_id: i64,
    navidrome_prefix: &LibPath,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO library (navidrome_library_id, navidrome_prefix, name, root, created_utc)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            navidrome_library_id,
            navidrome_prefix.as_bytes(),
            name,
            LibPath::from_os(root.as_os_str()).into_bytes(),
            now_ms
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// The first library over the folder `root`.
pub fn library_over(conn: &Connection, root: &Path) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT lib FROM library WHERE root = ?1 ORDER BY lib LIMIT 1",
        params![LibPath::from_os(root.as_os_str()).into_bytes()],
        |row| row.get(0),
    )
    .optional()
}

pub fn library(conn: &Connection, lib: i64) -> rusqlite::Result<Option<LibraryRow>> {
    conn.query_row(
        "SELECT lib, navidrome_library_id, navidrome_prefix, name, root, created_utc
         FROM library WHERE lib = ?1",
        [lib],
        |row| {
            Ok(LibraryRow {
                lib: row.get(0)?,
                navidrome_library_id: row.get(1)?,
                navidrome_prefix: LibPath::from_bytes(row.get::<_, Vec<u8>>(2)?),
                name: row.get(3)?,
                root: PathBuf::from(LibPath::from_bytes(row.get::<_, Vec<u8>>(4)?).to_os_string()),
                created_utc: row.get(5)?,
            })
        },
    )
    .optional()
}

/// The stored reader version of a container, if any.
pub fn extract_version(conn: &Connection, container: Container) -> Result<Option<i64>, LibraryError> {
    get_i64(conn, &keys::extract_version(container))
}

/// Whether pairing rows are written: only Navidrome mode's adoption reads them.
pub fn pairing_followed(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(get(conn, keys::PAIRING_OFF)?.is_none())
}

/// Sets whether pairing rows are written. Turned off, the store also drops every pairing row it
/// holds, since nothing will read them; turned on, rows are written again from the next change.
pub fn set_pairing_followed(conn: &Connection, followed: bool) -> rusqlite::Result<()> {
    if followed {
        conn.execute("DELETE FROM meta WHERE key = ?1", [keys::PAIRING_OFF])?;
    } else {
        set(conn, keys::PAIRING_OFF, "1")?;
        conn.execute("DELETE FROM pairing", [])?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "meta_tests.rs"]
mod tests;
