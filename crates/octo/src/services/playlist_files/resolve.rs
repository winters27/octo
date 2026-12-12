//! Finding a playlist entry's song the way Navidrome's path resolver does: a relative entry is
//! joined to the playlist's folder, the path is cleaned (`.` and `..` and doubled slashes
//! removed, Go's `filepath.Clean`), the library whose root holds it is the one with the longest
//! matching root, and the song is looked up by its path inside that library: exactly, then in the
//! other Unicode form (NFC or NFD, as macOS and Linux write names differently), then ignoring
//! case. An entry written with Windows backslashes that matches nothing is tried once more with
//! slashes.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use octo_library::LibPath;
use rusqlite::{Connection, OptionalExtension, params};
use unicode_normalization::UnicodeNormalization;

/// The songs a playlist may hold: on disk, inside a library root.
const PRESENT: &str = "missing_since IS NULL AND outside_root = 0 AND rel_path IS NOT NULL";

/// A library root as text, without a trailing slash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    pub lib: i64,
    pub root: String,
}

/// A folder the scan indexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    pub lib: i64,
    pub rel: LibPath,
    pub mtime_ns: i64,
}

pub fn root_text(root: &Path) -> String {
    let text = root.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Every library and its root.
pub fn libraries(conn: &Connection) -> rusqlite::Result<Vec<Library>> {
    let mut stmt = conn.prepare("SELECT lib, root FROM library ORDER BY lib")?;
    let rows = stmt.query_map([], |row| {
        let root = LibPath::from_bytes(row.get::<_, Vec<u8>>(1)?).to_os_string();
        Ok(Library {
            lib: row.get(0)?,
            root: root_text(Path::new(&root)),
        })
    })?;
    rows.collect()
}

/// Every folder the scan indexed and has not marked missing.
pub fn folders(conn: &Connection) -> rusqlite::Result<Vec<FolderRow>> {
    let mut stmt = conn.prepare("SELECT lib, rel_path, mtime_ns FROM folder WHERE missing_since IS NULL")?;
    let rows = stmt.query_map([], |row| {
        Ok(FolderRow {
            lib: row.get(0)?,
            rel: LibPath::from_bytes(row.get::<_, Vec<u8>>(1)?),
            mtime_ns: row.get(2)?,
        })
    })?;
    rows.collect()
}

/// Go's `filepath.Clean` over `/`.
pub fn clean(path: &str) -> String {
    let rooted = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                _ if rooted => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (rooted, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// An entry's absolute path: as written when absolute, else joined to the playlist's folder.
pub fn absolute(entry: &str, folder_abs: &str) -> String {
    if entry.starts_with('/') {
        clean(entry)
    } else {
        clean(&format!("{folder_abs}/{entry}"))
    }
}

/// The library whose root holds `abs` (the longest root when roots nest) and the path inside it.
pub fn find_library<'a>(libraries: &'a [Library], abs: &str) -> Option<(&'a Library, String)> {
    libraries
        .iter()
        .filter_map(|library| {
            let inside = if library.root == "/" {
                abs.strip_prefix('/')
            } else {
                abs.strip_prefix(library.root.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
            }?;
            Some((library, inside.to_string()))
        })
        .max_by_key(|(library, _)| library.root.len())
}

/// How an entry resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Song(String),
    /// The path lies in no library.
    NotInLibrary(String),
    /// The path lies in a library but no song is there.
    NotFound(String),
}

/// The case-ignoring path maps of one playlist step, each library's built at most once for every
/// file the step resolves.
#[derive(Default)]
pub struct Folded {
    maps: parking_lot::Mutex<HashMap<i64, Arc<HashMap<String, String>>>>,
    builds: AtomicUsize,
}

impl Folded {
    /// How many library maps this step built.
    pub fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }
}

/// Song lookups: exact paths through the path index, then the step's case-ignoring map of the
/// library, built the first time an exact lookup misses.
pub struct Lookup<'c> {
    conn: &'c Connection,
    folded: Arc<Folded>,
}

fn fold(text: &str) -> String {
    text.nfc().collect::<String>().to_lowercase()
}

impl<'c> Lookup<'c> {
    pub fn new(conn: &'c Connection, folded: Arc<Folded>) -> Lookup<'c> {
        Lookup { conn, folded }
    }

    fn exact(&self, lib: i64, rel: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .prepare_cached(&format!(
                "SELECT id FROM song WHERE lib = ?1 AND rel_path = ?2 AND {PRESENT} LIMIT 1"
            ))?
            .query_row(params![lib, rel.as_bytes()], |row| row.get(0))
            .optional()
    }

    fn folded_map(&self, lib: i64) -> rusqlite::Result<Arc<HashMap<String, String>>> {
        if let Some(map) = self.folded.maps.lock().get(&lib) {
            return Ok(Arc::clone(map));
        }
        let mut map = HashMap::new();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT rel_path, id FROM song WHERE lib = ?1 AND {PRESENT} ORDER BY sk"
        ))?;
        let rows = stmt.query_map([lib], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (rel, id) = row?;
            map.entry(fold(&String::from_utf8_lossy(&rel))).or_insert(id);
        }
        let map = Arc::new(map);
        self.folded.maps.lock().insert(lib, Arc::clone(&map));
        self.folded.builds.fetch_add(1, Ordering::SeqCst);
        Ok(map)
    }

    /// The song at `rel` in library `lib`.
    pub fn song(&self, lib: i64, rel: &str) -> rusqlite::Result<Option<String>> {
        if let Some(id) = self.exact(lib, rel)? {
            return Ok(Some(id));
        }
        let nfc: String = rel.nfc().collect();
        if nfc != rel
            && let Some(id) = self.exact(lib, &nfc)?
        {
            return Ok(Some(id));
        }
        let nfd: String = rel.nfd().collect();
        if nfd != rel
            && let Some(id) = self.exact(lib, &nfd)?
        {
            return Ok(Some(id));
        }
        Ok(self.folded_map(lib)?.get(&fold(rel)).cloned())
    }
}

/// Resolves a playlist's entries in order. `folder_abs` is the playlist's folder; `folded` is the
/// step's case-ignoring maps.
pub fn resolve_entries(
    conn: &Connection,
    folded: Arc<Folded>,
    libraries: &[Library],
    folder_abs: &str,
    entries: &[String],
) -> rusqlite::Result<Vec<Resolved>> {
    let lookup = Lookup::new(conn, folded);
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut result = resolve_one(&lookup, libraries, folder_abs, entry)?;
        if !matches!(result, Resolved::Song(_)) && entry.contains('\\') {
            let slashed = entry.replace('\\', "/");
            if let Resolved::Song(id) = resolve_one(&lookup, libraries, folder_abs, &slashed)? {
                result = Resolved::Song(id);
            }
        }
        out.push(result);
    }
    Ok(out)
}

fn resolve_one(
    lookup: &Lookup<'_>,
    libraries: &[Library],
    folder_abs: &str,
    entry: &str,
) -> rusqlite::Result<Resolved> {
    let abs = absolute(entry, folder_abs);
    let Some((library, rel)) = find_library(libraries, &abs) else {
        return Ok(Resolved::NotInLibrary(abs));
    };
    Ok(match lookup.song(library.lib, &rel)? {
        Some(id) => Resolved::Song(id),
        None => Resolved::NotFound(abs),
    })
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
