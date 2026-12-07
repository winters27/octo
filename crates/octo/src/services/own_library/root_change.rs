//! A new root for the library: how the old and new folders relate, whether the files
//! agree, and the re-base of every stored path in one durable write. Rows outside a narrower root
//! are parked in a library of their own, flagged `outside_root`: never missing, never served,
//! never listed by a pass. A root that holds them again takes them back with their ids.

use std::path::{Path, PathBuf};

use octo_library::LibPath;
use octo_library::ids::folder_id;
use rusqlite::{Connection, OptionalExtension, params};

use super::error::LibraryError;
use super::id_authority::{IdKind, merge_into};
use super::meta::{self, WitnessSet};
use super::rows;
use super::scanner::ReaderSet;
use super::seam::RootSeam;
use super::seam_types::{SeamError, SlotClass};

/// The meta key of the library the root is.
pub const MAIN_LIBRARY: &str = "main_library";
/// The meta key of the parked libraries, a JSON list of their keys.
pub const PARKED_LIBRARIES: &str = "parked_libraries";
/// Files a judgment stats.
pub const PROBES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Relation {
    Same,
    /// The new root holds the old one at this path: every stored path gains it.
    OldInsideNew(LibPath),
    /// The new root is this path inside the old one: paths under it lose it, the rest are parked.
    NewInsideOld(LibPath),
    Unrelated,
}

/// How two roots relate by their names.
pub fn relation(old: &Path, new: &Path) -> Relation {
    if old == new {
        return Relation::Same;
    }
    if let Ok(inside) = old.strip_prefix(new) {
        return Relation::OldInsideNew(LibPath::from_os(inside.as_os_str()));
    }
    if let Ok(inside) = new.strip_prefix(old) {
        return Relation::NewInsideOld(LibPath::from_os(inside.as_os_str()));
    }
    Relation::Unrelated
}

impl Relation {
    /// Where a stored path lies under the new root; `None` outside it.
    pub fn map(&self, path: &LibPath) -> Option<LibPath> {
        match self {
            Relation::Same | Relation::Unrelated => Some(path.clone()),
            Relation::OldInsideNew(above) => Some(above.join(path)),
            Relation::NewInsideOld(below) => path.strip_prefix(below),
        }
    }
}

/// A file the store knows, with the size and time it had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub path: LibPath,
    pub size: i64,
    pub mtime_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judged {
    Fits(Relation),
    NoneFits,
    CannotTell(String),
}

/// The witnesses, then present untainted songs spread over the library, up to [`PROBES`].
pub fn probes(conn: &Connection, lib: i64) -> Result<Vec<Probe>, LibraryError> {
    let mut out: Vec<Probe> = match meta::witnesses(conn, lib)? {
        Some(WitnessSet::List(list)) => list
            .into_iter()
            .map(|witness| Probe {
                path: witness.path,
                size: witness.size,
                mtime_ns: witness.mtime_ns,
            })
            .collect(),
        _ => Vec::new(),
    };
    out.truncate(PROBES);
    if out.len() < PROBES {
        let present: i64 = conn.query_row(
            "SELECT count(*) FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND taint IS NULL",
            [lib],
            |row| row.get(0),
        )?;
        let step = (present / PROBES as i64).max(1);
        let mut statement = conn.prepare(
            "SELECT rel_path, size, mtime_ns FROM song
             WHERE lib = ?1 AND rel_path IS NOT NULL AND taint IS NULL
             ORDER BY (sk % ?2) <> 0, sk LIMIT ?3",
        )?;
        let rows = statement
            .query_map(params![lib, step, (PROBES * 2) as i64], |row| {
                Ok(Probe {
                    path: LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                    size: row.get(1)?,
                    mtime_ns: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for probe in rows {
            if out.len() >= PROBES {
                break;
            }
            if !out.iter().any(|kept| kept.path == probe.path) {
                out.push(probe);
            }
        }
    }
    Ok(out)
}

fn mtime_matches(actual_ns: i64, expected_ns: i64) -> bool {
    if actual_ns == expected_ns {
        return true;
    }
    const NS_PER_SEC: i64 = 1_000_000_000;
    (actual_ns.rem_euclid(NS_PER_SEC) == 0 || expected_ns.rem_euclid(NS_PER_SEC) == 0)
        && actual_ns.div_euclid(NS_PER_SEC) == expected_ns.div_euclid(NS_PER_SEC)
}

/// Stats the probes on the new root where `relation` puts them: more than half at their size and
/// time fit. Two folders with no relation by name are tried as the same folder moved.
pub async fn judge(seam: &RootSeam, relation: &Relation, probes: &[Probe]) -> Judged {
    let tried = match relation {
        Relation::Unrelated => Relation::Same,
        other => other.clone(),
    };
    let (mut tested, mut intact) = (0usize, 0usize);
    for probe in probes {
        let Some(path) = tried.map(&probe.path) else {
            continue;
        };
        tested += 1;
        match seam.stat(SlotClass::Probe, &path).await {
            Ok(stat) => {
                if i64::try_from(stat.size).is_ok_and(|size| size == probe.size)
                    && mtime_matches(stat.mtime_ns, probe.mtime_ns)
                {
                    intact += 1;
                }
            }
            Err(SeamError::Wait | SeamError::TimedOut { .. }) => {
                return Judged::CannotTell(
                    "The new music folder is not answering; Octo tries again shortly.".to_owned(),
                );
            }
            Err(_) => {}
        }
    }
    if tested == 0 {
        // Nothing stored lies where the relation puts it: an empty library moves freely, and a
        // relation by name with none of its files inside stands on the names.
        return if probes.is_empty() || *relation != Relation::Unrelated {
            Judged::Fits(tried)
        } else {
            Judged::NoneFits
        };
    }
    if intact * 2 > tested {
        Judged::Fits(tried)
    } else {
        Judged::NoneFits
    }
}

#[derive(Clone, Debug)]
pub struct RebaseInput {
    pub lib: i64,
    pub relation: Relation,
    pub root: PathBuf,
    pub navidrome_library_id: i64,
    pub prefix: LibPath,
    pub now_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RebaseOutcome {
    /// Present songs whose path changed.
    pub moved: u64,
    pub parked: u64,
    pub parked_lib: Option<i64>,
    pub unparked: u64,
    pub rekeyed: u64,
}

/// A stored path column: its table, the row key, and which rows belong to the library. Only
/// root-relative columns are listed; `album.embed_art_path` holds Navidrome's path, prefix
/// included, which a re-base of Octo's root does not change.
struct PathColumn {
    table: &'static str,
    key: &'static str,
    column: &'static str,
    scope: &'static str,
}

const IN_LIB: &str = "lib = ?1";
const SONG_IN_LIB: &str = "sk IN (SELECT sk FROM song WHERE lib = ?1)";

const COLUMNS: &[PathColumn] = &[
    PathColumn {
        table: "song",
        key: "sk",
        column: "rel_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "song",
        key: "sk",
        column: "last_rel_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "folder",
        key: "fk",
        column: "rel_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "octo_written",
        key: "rowid",
        column: "rel_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "pass_pending",
        key: "rowid",
        column: "rel_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "pending_move",
        key: "pk",
        column: "from_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "pending_move",
        key: "pk",
        column: "to_path",
        scope: IN_LIB,
    },
    PathColumn {
        table: "pairing",
        key: "pk",
        column: "from_path",
        scope: SONG_IN_LIB,
    },
    PathColumn {
        table: "pairing",
        key: "pk",
        column: "to_path",
        scope: SONG_IN_LIB,
    },
];

/// Rewrites every stored path of `lib` through `map`. Two steps, so no unique index sees two
/// rows on one path mid-way: each changed path is first written behind a zero byte (no real path
/// starts with one), then the byte is taken off. A path `map` puts outside the root is dropped
/// where it is only a hint (`pass_pending`); everywhere else such rows were parked before.
fn shift_paths(
    conn: &Connection,
    lib: i64,
    map: &dyn Fn(&LibPath) -> Option<LibPath>,
) -> Result<u64, LibraryError> {
    let mut moved = 0;
    for column in COLUMNS {
        let rows: Vec<(i64, Vec<u8>)> = {
            let mut statement = conn.prepare(&format!(
                "SELECT {key}, {column} FROM {table} WHERE ({scope}) AND {column} IS NOT NULL",
                key = column.key,
                column = column.column,
                table = column.table,
                scope = column.scope,
            ))?;
            statement
                .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut update = conn.prepare(&format!(
            "UPDATE {table} SET {column} = ?1 WHERE {key} = ?2",
            table = column.table,
            column = column.column,
            key = column.key,
        ))?;
        let mut drop_row = conn.prepare(&format!(
            "DELETE FROM {table} WHERE {key} = ?1",
            table = column.table,
            key = column.key
        ))?;
        for (key, bytes) in rows {
            let path = LibPath::from_bytes(bytes);
            match map(&path) {
                Some(new) if new != path => {
                    let mut marked = Vec::with_capacity(new.as_bytes().len() + 1);
                    marked.push(0u8);
                    marked.extend_from_slice(new.as_bytes());
                    update.execute(params![marked, key])?;
                    if column.table == "song" && column.column == "rel_path" {
                        moved += 1;
                    }
                }
                Some(_) => {}
                None if column.table == "pass_pending" => {
                    drop_row.execute([key])?;
                }
                None => {}
            }
        }
        conn.execute(
            &format!(
                "UPDATE {table} SET {column} = substr({column}, 2)
                 WHERE ({scope}) AND substr({column}, 1, 1) = x'00'",
                table = column.table,
                column = column.column,
                scope = column.scope,
            ),
            [lib],
        )?;
    }
    Ok(moved)
}

/// SQL for "this path is `?2` or lies under it", with `?3` = `?2`'s length + 1 and `?4` = `?2` + `/`.
/// `COALESCE(..., 0)` keeps an empty `BLOB` (whose `substr` is `NULL` in SQLite) false under `NOT`.
fn under(column: &str) -> String {
    format!("({column} = ?2 OR COALESCE(substr({column}, 1, ?3) = ?4, 0))")
}

struct Parked {
    lib: i64,
    songs: u64,
}

/// Moves every row of `old` outside `below` into a new parked library at the old root, with the
/// old placement, so its paths and ids stay as they were; albums that lost songs are refreshed.
fn park_outside(
    conn: &Connection,
    old: &meta::LibraryRow,
    below: &LibPath,
    readers: &ReaderSet,
    now_ms: i64,
) -> Result<Parked, LibraryError> {
    let name = format!("Outside: {}", old.root.display());
    let parked = meta::create_library(
        conn,
        &name,
        &old.root,
        old.navidrome_library_id,
        &old.navidrome_prefix,
        now_ms,
    )?;
    // The parked library holds rows from the start: never the "none" flag.
    meta::set_witnesses(conn, parked, &WitnessSet::List(Vec::new()))?;
    let prefix = below.as_bytes().to_vec();
    let mut slash = prefix.clone();
    slash.push(b'/');
    let width = i64::try_from(slash.len()).expect("a path length fits");
    let song_path = "COALESCE(rel_path, last_rel_path)";
    let albums: Vec<i64> = {
        let mut statement = conn.prepare(&format!(
            "SELECT DISTINCT album_fk FROM song WHERE lib = ?1 AND album_fk IS NOT NULL AND NOT {}",
            under(song_path)
        ))?;
        statement
            .query_map(params![old.lib, prefix, width, slash], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let songs = conn.execute(
        &format!(
            "UPDATE song SET lib = ?5, outside_root = 1, album_fk = NULL, folder_fk = NULL
             WHERE lib = ?1 AND NOT {}",
            under(song_path)
        ),
        params![old.lib, prefix, width, slash, parked],
    )?;
    let folder_scope = under("rel_path");
    // Clear parent links before deleting outside folders so foreign_keys holds cleanly, and drop
    // outside folder rows rather than parking them (`folder.id` is globally unique, so parked
    // root/branch ids would collide when `rekey_folders` assigns the narrower root's new ids;
    // `unpark` already drops parked folders and rebuilds via `ensure_folder`).
    conn.execute(
        &format!(
            "UPDATE folder SET parent_fk = NULL WHERE lib = ?1 AND (rel_path = ?2 OR NOT {folder_scope})"
        ),
        params![old.lib, prefix, width, slash],
    )?;
    conn.execute(
        &format!("DELETE FROM folder WHERE lib = ?1 AND NOT {folder_scope}"),
        params![old.lib, prefix, width, slash],
    )?;
    conn.execute(
        &format!(
            "UPDATE octo_written SET lib = ?5 WHERE lib = ?1 AND NOT {}",
            under("rel_path")
        ),
        params![old.lib, prefix, width, slash, parked],
    )?;
    conn.execute(
        &format!(
            "UPDATE pending_move SET lib = ?5 WHERE lib = ?1 AND NOT {}",
            under("to_path")
        ),
        params![old.lib, prefix, width, slash, parked],
    )?;
    rows::refresh_albums(conn, readers, old.lib, &[], &albums, now_ms)?;
    let mut list: Vec<i64> = meta::get_json(conn, PARKED_LIBRARIES)?.unwrap_or_default();
    list.push(parked);
    meta::set_json(conn, PARKED_LIBRARIES, &list)?;
    Ok(Parked {
        lib: parked,
        songs: songs as u64,
    })
}

/// Takes back every parked library whose root lies under the main library's root: its songs
/// return at their path under the new root, `outside_root` cleared; a song whose path a present
/// main song holds merges into it (its id becomes an alias). Answers the songs taken back.
fn unpark(conn: &Connection, main: &meta::LibraryRow) -> Result<u64, LibraryError> {
    let parked: Vec<i64> = meta::get_json(conn, PARKED_LIBRARIES)?.unwrap_or_default();
    if parked.is_empty() {
        return Ok(0);
    }
    let mut back = 0;
    let mut kept = Vec::new();
    for lib in parked {
        let Some(row) = meta::library(conn, lib)? else {
            continue;
        };
        let Ok(inside) = row.root.strip_prefix(&main.root) else {
            kept.push(lib);
            continue;
        };
        let above = LibPath::from_os(inside.as_os_str());
        let songs: Vec<(i64, Option<Vec<u8>>, Vec<u8>)> = {
            let mut statement =
                conn.prepare("SELECT sk, rel_path, last_rel_path FROM song WHERE lib = ?1")?;
            statement
                .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (sk, rel, last) in songs {
            let last = above.join(&LibPath::from_bytes(last));
            match rel {
                Some(rel) => {
                    let path = above.join(&LibPath::from_bytes(rel));
                    let holder: Option<i64> = conn
                        .query_row(
                            "SELECT sk FROM song WHERE lib = ?1 AND rel_path = ?2",
                            params![main.lib, path.as_bytes()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(holder) = holder {
                        merge_into(conn, IdKind::Song, sk, holder)?;
                    } else {
                        let folder =
                            rows::ensure_folder(conn, main, &path.parent().unwrap_or_else(LibPath::root))?;
                        conn.execute(
                            "UPDATE song SET lib = ?1, rel_path = ?2, last_rel_path = ?2, outside_root = 0,
                                 folder_fk = ?3
                             WHERE sk = ?4",
                            params![main.lib, path.as_bytes(), folder, sk],
                        )?;
                    }
                }
                None => {
                    let holder: Option<i64> = conn
                        .query_row(
                            "SELECT sk FROM song WHERE lib = ?1 AND rel_path = ?2",
                            params![main.lib, last.as_bytes()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(holder) = holder {
                        merge_into(conn, IdKind::Song, sk, holder)?;
                    } else {
                        conn.execute(
                            "UPDATE song SET lib = ?1, last_rel_path = ?2, outside_root = 0 WHERE sk = ?3",
                            params![main.lib, last.as_bytes(), sk],
                        )?;
                    }
                }
            }
            back += 1;
        }
        let written: Vec<(i64, Vec<u8>)> = {
            let mut statement = conn.prepare("SELECT rowid, rel_path FROM octo_written WHERE lib = ?1")?;
            statement
                .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (rowid, path) in written {
            let path = above.join(&LibPath::from_bytes(path));
            conn.execute(
                "UPDATE OR IGNORE octo_written SET lib = ?1, rel_path = ?2 WHERE rowid = ?3",
                params![main.lib, path.as_bytes(), rowid],
            )?;
        }
        conn.execute("DELETE FROM octo_written WHERE lib = ?1", [lib])?;
        let moves: Vec<(i64, Vec<u8>, Vec<u8>)> = {
            let mut statement =
                conn.prepare("SELECT pk, from_path, to_path FROM pending_move WHERE lib = ?1")?;
            statement
                .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (pk, from, to) in moves {
            conn.execute(
                "UPDATE pending_move SET lib = ?1, from_path = ?2, to_path = ?3 WHERE pk = ?4",
                params![
                    main.lib,
                    above.join(&LibPath::from_bytes(from)).as_bytes(),
                    above.join(&LibPath::from_bytes(to)).as_bytes(),
                    pk
                ],
            )?;
        }
        // Parked songs carry no folder link; the main library's folders are made as songs return.
        conn.execute("DELETE FROM folder WHERE lib = ?1", [lib])?;
        conn.execute("DELETE FROM meta WHERE key = ?1", [meta::keys::witnesses(lib)])?;
        conn.execute("DELETE FROM library WHERE lib = ?1", [lib])?;
    }
    meta::set_json(conn, PARKED_LIBRARIES, &kept)?;
    Ok(back)
}

/// Gives every folder of `lib` the id its Navidrome path makes now; answers how many changed.
/// Two steps again, through a temporary id per row, since `folder.id` is unique.
fn rekey_folders(conn: &Connection, lib: i64) -> Result<u64, LibraryError> {
    let library = meta::library(conn, lib)?.ok_or(LibraryError::Changed)?;
    let rows: Vec<(i64, String, Vec<u8>)> = {
        let mut statement = conn.prepare("SELECT fk, id, rel_path FROM folder WHERE lib = ?1")?;
        statement
            .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let changed: Vec<(i64, String)> = rows
        .into_iter()
        .filter_map(|(fk, id, rel)| {
            let want = folder_id(
                library.navidrome_library_id,
                &rows::navidrome_path(&library, &LibPath::from_bytes(rel)),
            );
            (want != id).then_some((fk, want))
        })
        .collect();
    for (fk, _) in &changed {
        conn.execute("UPDATE folder SET id = 'rebase:' || fk WHERE fk = ?1", [fk])?;
    }
    for (fk, want) in &changed {
        conn.execute("UPDATE folder SET id = ?1 WHERE fk = ?2", params![want, fk])?;
    }
    Ok(changed.len() as u64)
}

fn rewrite_witnesses(conn: &Connection, lib: i64, relation: &Relation) -> Result<(), LibraryError> {
    if let Some(WitnessSet::List(list)) = meta::witnesses(conn, lib)? {
        let moved = list
            .into_iter()
            .filter_map(|mut witness| {
                witness.path = relation.map(&witness.path)?;
                Some(witness)
            })
            .collect();
        meta::set_witnesses(conn, lib, &WitnessSet::List(moved))?;
    }
    Ok(())
}

/// The whole re-base, inside one write: paths (and parking, for a narrower root), the library
/// row, the folder links above a wider root, parked libraries the root holds again, folder ids,
/// and the derive key of every song whose Navidrome path changed (re-derived from the stored
/// read, no file read).
pub fn apply(
    conn: &Connection,
    input: &RebaseInput,
    readers: &ReaderSet,
) -> Result<RebaseOutcome, LibraryError> {
    let old = meta::library(conn, input.lib)?.ok_or(LibraryError::Changed)?;
    let mut outcome = RebaseOutcome::default();
    match &input.relation {
        Relation::Same | Relation::Unrelated => {}
        Relation::OldInsideNew(above) => {
            outcome.moved = shift_paths(conn, input.lib, &|path| Some(above.join(path)))?;
        }
        Relation::NewInsideOld(below) => {
            let parked = park_outside(conn, &old, below, readers, input.now_ms)?;
            outcome.parked = parked.songs;
            outcome.parked_lib = Some(parked.lib);
            outcome.moved = shift_paths(conn, input.lib, &|path| path.strip_prefix(below))?;
        }
    }
    conn.execute(
        "UPDATE library SET root = ?1, navidrome_prefix = ?2, navidrome_library_id = ?3 WHERE lib = ?4",
        params![
            LibPath::from_os(input.root.as_os_str()).into_bytes(),
            input.prefix.as_bytes(),
            input.navidrome_library_id,
            input.lib
        ],
    )?;
    let main = meta::library(conn, input.lib)?.ok_or(LibraryError::Changed)?;
    match &input.relation {
        Relation::OldInsideNew(above) => {
            let parent = rows::ensure_folder(conn, &main, &above.parent().unwrap_or_else(LibPath::root))?;
            conn.execute(
                "UPDATE folder SET parent_fk = ?1 WHERE lib = ?2 AND rel_path = ?3",
                params![parent, input.lib, above.as_bytes()],
            )?;
        }
        Relation::NewInsideOld(_) => {
            conn.execute(
                "UPDATE folder SET parent_fk = NULL WHERE lib = ?1 AND rel_path = x''",
                [input.lib],
            )?;
        }
        Relation::Same | Relation::Unrelated => {}
    }
    rewrite_witnesses(conn, input.lib, &input.relation)?;
    outcome.unparked = unpark(conn, &main)?;
    outcome.rekeyed = rekey_folders(conn, input.lib)?;
    if outcome.rekeyed > 0 || outcome.unparked > 0 {
        conn.execute("UPDATE song SET derive_key = '' WHERE lib = ?1", [input.lib])?;
    }
    Ok(outcome)
}

#[cfg(test)]
#[path = "root_change_tests.rs"]
mod tests;
