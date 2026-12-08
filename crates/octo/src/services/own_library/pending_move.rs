//! Octo's own moves and replacements, recorded before the files move. An intent names the rows it
//! carries by key, so they keep their ids whatever a pass sees in between; settling it reads where
//! the files are now and moves only the rows whose files moved.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use octo_library::LibPath;
use octo_library::read::ReadError;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::error::LibraryError;
use super::id_authority::{self, IdKind};
use super::id_moves::{self, Origin, Unit};
use super::kinds::{MoveKind, SongRef, Taint, WrittenKind};
use super::meta::{self, WitnessSet};
use super::rows::{self, TaintWrite};
use super::scanner::{ReadFile, ReaderSet};
use super::seam_types::FsStat;

/// One recorded move or replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub pk: i64,
    pub lib: i64,
    pub kind: MoveKind,
    pub from: LibPath,
    pub to: LibPath,
    /// The rows the intent carries, by key.
    pub sks: Vec<i64>,
    /// The pass counter when the intent was recorded; rows a pass inserts later carry at least it.
    pub pass_mark: i64,
    pub at_utc: i64,
    /// The library the `to` path is in; `None` is `lib`.
    pub to_lib: Option<i64>,
    /// A known replacement's rows and where their files were; `None` on a plain move or
    /// replacement. The first is the row that keeps its id.
    pub sources: Option<Vec<Source>>,
}

impl Intent {
    /// The library the `to` path is in.
    pub fn to_library(&self) -> i64 {
        self.to_lib.unwrap_or(self.lib)
    }

    /// The `id_merge` origin of this intent's settle.
    pub fn origin(&self) -> String {
        match self.kind {
            MoveKind::Move => format!("move:{}", self.pk),
            MoveKind::Replace => format!("replace:{}", self.pk),
        }
    }
}

/// One row a known replacement takes over, with the library and path its file had. Stored as
/// JSON in `pending_move.sources`; the path keeps its bytes through `LibPath`'s own encoding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub lib: i64,
    pub sk: i64,
    pub path: LibPath,
}

fn sources_text(sources: &[Source]) -> Result<String, LibraryError> {
    serde_json::to_string(sources).map_err(|error| LibraryError::Stored {
        key: "pending_move.sources".to_owned(),
        reason: error.to_string(),
    })
}

fn sources_from(pk: i64, text: &str) -> Result<Vec<Source>, LibraryError> {
    serde_json::from_str(text).map_err(|error| LibraryError::Stored {
        key: format!("pending_move {pk} sources"),
        reason: error.to_string(),
    })
}

/// Paths a library's open intents hold: a pass neither marks them missing nor gives them a row.
/// A held folder holds every path under it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    paths: BTreeSet<LibPath>,
}

impl Held {
    pub fn contains(&self, path: &LibPath) -> bool {
        self.paths
            .iter()
            .any(|held| path == held || path.starts_with(held))
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Why an intent was not recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginRefused {
    /// The library's root cannot move or be a target.
    Root,
    /// A move or replacement onto its own path; a tag write is `replaced`.
    SamePath,
    /// The target lies inside the source.
    IntoItself,
    /// A present song is at the target, or under it.
    Occupied,
    /// A replacement names no present song at its old path.
    NoRow,
}

impl BeginRefused {
    pub fn line(self) -> &'static str {
        match self {
            BeginRefused::Root => "the library's folder itself cannot move",
            BeginRefused::SamePath => "the source and the target are the same path",
            BeginRefused::IntoItself => "the target lies inside the source",
            BeginRefused::Occupied => "a song is already at the target",
            BeginRefused::NoRow => "no song is at the old path",
        }
    }
}

/// What a settle did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Rows that took their new paths, as they are now.
    pub moved: Vec<SongRef>,
    /// Rows whose file is still at its old path; they stay where they are.
    pub stayed: usize,
    /// Rows that are gone, or no longer under the move's source.
    pub skipped: usize,
    /// Rows found at neither path, or whose paths could not be judged.
    pub unresolved: usize,
    /// Rows that changed between the settle's look and its write.
    pub changed: usize,
    /// Whether the intent is still recorded.
    pub kept: bool,
    /// The intent was settled already by another call.
    pub already: bool,
}

/// One of the intent's rows as it is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowNow {
    pub sk: i64,
    /// `rel_path`, or `last_rel_path` for a missing row.
    pub path: LibPath,
    pub generation: i64,
}

/// What a settle found for one row, judged from the disk before the write.
#[derive(Debug)]
pub enum RowPlan {
    /// The row's file is at its new path with this stat.
    Move {
        sk: i64,
        generation: i64,
        from: LibPath,
        to: LibPath,
        stat: FsStat,
    },
    /// The replacement file was read at the new path.
    Replace {
        sk: i64,
        generation: i64,
        from: LibPath,
        file: ReadFile,
    },
    /// The replacement file is at the new path and cannot be read, for good.
    ReplaceUnreadable {
        sk: i64,
        generation: i64,
        from: LibPath,
        to: LibPath,
        stat: FsStat,
        error: ReadError,
    },
    /// The row's file is still at its old path.
    Stay,
    /// The row is gone, or no longer under the source.
    Skip,
    /// Nothing at either path, or a path that could not be judged.
    Unresolved,
}

const INTENT_COLUMNS: &str = "pk, lib, kind, from_path, to_path, sks, pass_mark, at_utc, to_lib, sources";

struct RawIntent {
    pk: i64,
    lib: i64,
    kind: MoveKind,
    from: Vec<u8>,
    to: Vec<u8>,
    sks: String,
    pass_mark: i64,
    at_utc: i64,
    to_lib: Option<i64>,
    sources: Option<String>,
}

fn read_intent(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawIntent> {
    Ok(RawIntent {
        pk: row.get(0)?,
        lib: row.get(1)?,
        kind: row.get(2)?,
        from: row.get(3)?,
        to: row.get(4)?,
        sks: row.get(5)?,
        pass_mark: row.get(6)?,
        at_utc: row.get(7)?,
        to_lib: row.get(8)?,
        sources: row.get(9)?,
    })
}

impl RawIntent {
    fn into_intent(self) -> Result<Intent, LibraryError> {
        let sks: Vec<i64> = serde_json::from_str(&self.sks).map_err(|error| LibraryError::Stored {
            key: format!("pending_move {}", self.pk),
            reason: error.to_string(),
        })?;
        let sources = match &self.sources {
            Some(text) => Some(sources_from(self.pk, text)?),
            None => None,
        };
        Ok(Intent {
            pk: self.pk,
            lib: self.lib,
            kind: self.kind,
            from: LibPath::from_bytes(self.from),
            to: LibPath::from_bytes(self.to),
            sks,
            pass_mark: self.pass_mark,
            at_utc: self.at_utc,
            to_lib: self.to_lib,
            sources,
        })
    }
}

/// The present row at `path`, with its generation.
pub(crate) fn present_row(conn: &Connection, lib: i64, path: &[u8]) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.query_row(
        "SELECT sk, generation FROM song WHERE lib = ?1 AND rel_path = ?2",
        params![lib, path],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// The pass counter now; 0 before the first pass.
pub(crate) fn pass_counter(conn: &Connection) -> Result<i64, LibraryError> {
    Ok(meta::get_i64(conn, meta::keys::PASS_COUNTER)?.unwrap_or(0))
}

/// Records that Octo wrote the file at `path`, with the library's proof counter now.
pub(crate) fn mark_written(
    conn: &Connection,
    lib: i64,
    path: &LibPath,
    now_ms: i64,
) -> Result<(), LibraryError> {
    let epoch = meta::get_i64(conn, &meta::keys::proof_epoch(lib))?.unwrap_or(0);
    conn.execute(
        "INSERT INTO octo_written (lib, rel_path, proof_epoch, kind, at_utc) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(lib, rel_path) DO UPDATE SET
             proof_epoch = excluded.proof_epoch, kind = excluded.kind, at_utc = excluded.at_utc",
        params![lib, path.as_bytes(), epoch, WrittenKind::Placed, now_ms],
    )?;
    Ok(())
}

fn unmark_written(conn: &Connection, lib: i64, path: &LibPath) -> Result<(), LibraryError> {
    conn.execute(
        "DELETE FROM octo_written WHERE lib = ?1 AND rel_path = ?2",
        params![lib, path.as_bytes()],
    )?;
    Ok(())
}

/// Removes the witness at `path`, if the library holds one there.
pub(crate) fn drop_witness(conn: &Connection, lib: i64, path: &LibPath) -> Result<(), LibraryError> {
    if let Some(WitnessSet::List(mut list)) = meta::witnesses(conn, lib)? {
        let before = list.len();
        list.retain(|witness| &witness.path != path);
        if list.len() != before {
            meta::set_witnesses(conn, lib, &WitnessSet::List(list))?;
        }
    }
    Ok(())
}

/// A witness at `from` follows its file to `to` when the stat after the move still equals it;
/// otherwise it could never stat fine again, so it goes.
fn carry_witness(
    conn: &Connection,
    lib: i64,
    from: &LibPath,
    to: &LibPath,
    stat: &FsStat,
) -> Result<(), LibraryError> {
    let Some(WitnessSet::List(mut list)) = meta::witnesses(conn, lib)? else {
        return Ok(());
    };
    let Some(at) = list.iter().position(|witness| &witness.path == from) else {
        return Ok(());
    };
    if list[at].size == stored_size(stat) && list[at].mtime_ns == stat.mtime_ns {
        list[at].path = to.clone();
    } else {
        list.remove(at);
    }
    meta::set_witnesses(conn, lib, &WitnessSet::List(list))
}

/// A file size as the store keeps it.
pub(crate) fn stored_size(stat: &FsStat) -> i64 {
    i64::try_from(stat.size).unwrap_or(i64::MAX)
}

/// The byte bounds of every path strictly under `dir`: from `dir/` up to, not including, `dir0`
/// (`0` is the byte after `/`).
fn under_bounds(dir: &LibPath) -> (Vec<u8>, Vec<u8>) {
    let mut low = dir.as_bytes().to_vec();
    let mut high = low.clone();
    low.push(b'/');
    high.push(b'0');
    (low, high)
}

/// Whether a present row is at `path` or under it.
fn occupied(conn: &Connection, lib: i64, path: &LibPath) -> rusqlite::Result<bool> {
    let (low, high) = under_bounds(path);
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path = ?2)
             OR EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path >= ?3 AND rel_path < ?4)",
        params![lib, path.as_bytes(), low, high],
        |row| row.get(0),
    )
}

/// The present rows a move of `from` carries: the row at `from`, else every present row under it.
fn rows_under(conn: &Connection, lib: i64, from: &LibPath) -> rusqlite::Result<Vec<i64>> {
    if let Some((sk, _)) = present_row(conn, lib, from.as_bytes())? {
        return Ok(vec![sk]);
    }
    let (low, high) = under_bounds(from);
    let mut statement =
        conn.prepare("SELECT sk FROM song WHERE lib = ?1 AND rel_path >= ?2 AND rel_path < ?3 ORDER BY sk")?;
    let sks = statement
        .query_map(params![lib, low, high], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(sks)
}

/// Records an intent, or says why not. Nothing is written when it is refused.
pub fn begin(
    conn: &Connection,
    lib: i64,
    kind: MoveKind,
    from: &LibPath,
    to: &LibPath,
    now_ms: i64,
) -> Result<Result<Intent, BeginRefused>, LibraryError> {
    if from.is_root() || to.is_root() {
        return Ok(Err(BeginRefused::Root));
    }
    if from == to {
        return Ok(Err(BeginRefused::SamePath));
    }
    if to.starts_with(from) {
        return Ok(Err(BeginRefused::IntoItself));
    }
    if occupied(conn, lib, to)? {
        return Ok(Err(BeginRefused::Occupied));
    }
    let sks = match kind {
        MoveKind::Move => rows_under(conn, lib, from)?,
        MoveKind::Replace => match present_row(conn, lib, from.as_bytes())? {
            Some((sk, _)) => vec![sk],
            None => return Ok(Err(BeginRefused::NoRow)),
        },
    };
    let pass_mark = pass_counter(conn)?;
    let sks_text = serde_json::to_string(&sks).map_err(|error| LibraryError::Stored {
        key: "pending_move.sks".to_owned(),
        reason: error.to_string(),
    })?;
    conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            lib,
            sks_text,
            from.as_bytes(),
            to.as_bytes(),
            kind,
            pass_mark,
            now_ms
        ],
    )?;
    Ok(Ok(Intent {
        pk: conn.last_insert_rowid(),
        lib,
        kind,
        from: from.clone(),
        to: to.clone(),
        sks,
        pass_mark,
        at_utc: now_ms,
        to_lib: None,
        sources: None,
    }))
}

/// Records a known replacement: the file Octo is about to put at `to` in library `to_lib`
/// replaces every song in `sks`, which may sit in other libraries. The oldest song keeps its id
/// and the others merge into it at the settle. Nothing is written when it is refused.
pub fn begin_known(
    conn: &Connection,
    to_lib: i64,
    sks: &[i64],
    to: &LibPath,
    now_ms: i64,
) -> Result<Result<Intent, BeginRefused>, LibraryError> {
    if to.is_root() {
        return Ok(Err(BeginRefused::Root));
    }
    let mut seen = BTreeSet::new();
    let mut found: Vec<(i64, i64, Source)> = Vec::new();
    for sk in sks {
        if !seen.insert(*sk) {
            continue;
        }
        let row: Option<(i64, Option<Vec<u8>>, i64)> = conn
            .query_row(
                "SELECT lib, rel_path, created_utc FROM song WHERE sk = ?1",
                [sk],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((lib, Some(path), created)) = row else {
            return Ok(Err(BeginRefused::NoRow));
        };
        let path = LibPath::from_bytes(path);
        if lib == to_lib && &path == to {
            return Ok(Err(BeginRefused::SamePath));
        }
        found.push((created, *sk, Source { lib, sk: *sk, path }));
    }
    if found.is_empty() {
        return Ok(Err(BeginRefused::NoRow));
    }
    if let Some((holder, _)) = present_row(conn, to_lib, to.as_bytes())?
        && !seen.contains(&holder)
    {
        return Ok(Err(BeginRefused::Occupied));
    }
    found.sort_by_key(|(created, sk, _)| (*created, *sk));
    let sources: Vec<Source> = found.into_iter().map(|(_, _, source)| source).collect();
    let kept = sources[0].clone();
    let sks: Vec<i64> = sources.iter().map(|source| source.sk).collect();
    let pass_mark = pass_counter(conn)?;
    let sks_text = serde_json::to_string(&sks).map_err(|error| LibraryError::Stored {
        key: "pending_move.sks".to_owned(),
        reason: error.to_string(),
    })?;
    conn.execute(
        "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc, to_lib, sources)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            kept.lib,
            sks_text,
            kept.path.as_bytes(),
            to.as_bytes(),
            MoveKind::Replace,
            pass_mark,
            now_ms,
            to_lib,
            sources_text(&sources)?
        ],
    )?;
    Ok(Ok(Intent {
        pk: conn.last_insert_rowid(),
        lib: kept.lib,
        kind: MoveKind::Replace,
        from: kept.path,
        to: to.clone(),
        sks,
        pass_mark,
        at_utc: now_ms,
        to_lib: Some(to_lib),
        sources: Some(sources),
    }))
}

pub fn load(conn: &Connection, pk: i64) -> Result<Option<Intent>, LibraryError> {
    let raw = conn
        .query_row(
            &format!("SELECT {INTENT_COLUMNS} FROM pending_move WHERE pk = ?1"),
            [pk],
            read_intent,
        )
        .optional()?;
    raw.map(RawIntent::into_intent).transpose()
}

/// The intents whose `to` path is in the library, oldest first.
pub fn load_all(conn: &Connection, lib: i64) -> Result<Vec<Intent>, LibraryError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {INTENT_COLUMNS} FROM pending_move WHERE coalesce(to_lib, lib) = ?1 ORDER BY pk"
    ))?;
    let raw = statement
        .query_map([lib], read_intent)?
        .collect::<rusqlite::Result<Vec<RawIntent>>>()?;
    raw.into_iter().map(RawIntent::into_intent).collect()
}

/// What every open intent holds in library `lib`: a plain intent's `from` and `to` in its own
/// library; a known replacement's source paths each in its own library and its `to` in `to_lib`.
pub fn held_paths(conn: &Connection, lib: i64) -> Result<Held, LibraryError> {
    let mut statement = conn.prepare(&format!("SELECT {INTENT_COLUMNS} FROM pending_move ORDER BY pk"))?;
    let raw = statement
        .query_map([], read_intent)?
        .collect::<rusqlite::Result<Vec<RawIntent>>>()?;
    let mut held = Held::default();
    for intent in raw.into_iter().map(RawIntent::into_intent) {
        let intent = intent?;
        match &intent.sources {
            Some(sources) => {
                for source in sources {
                    if source.lib == lib {
                        held.paths.insert(source.path.clone());
                    }
                }
            }
            None => {
                if intent.lib == lib {
                    held.paths.insert(intent.from.clone());
                }
            }
        }
        if intent.to_library() == lib {
            held.paths.insert(intent.to.clone());
        }
    }
    Ok(held)
}

/// The newest intent's key in the library; 0 when there is none.
pub fn max_pk(conn: &Connection, lib: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT coalesce(max(pk), 0) FROM pending_move WHERE coalesce(to_lib, lib) = ?1",
        [lib],
        |row| row.get(0),
    )
}

/// The intent's rows as they are now; rows that are gone are left out.
pub fn rows_now(conn: &Connection, intent: &Intent) -> rusqlite::Result<Vec<RowNow>> {
    let mut statement = conn.prepare("SELECT rel_path, last_rel_path, generation FROM song WHERE sk = ?1")?;
    let mut rows = Vec::with_capacity(intent.sks.len());
    for sk in &intent.sks {
        let found = statement
            .query_row([sk], |row| {
                let rel_path: Option<Vec<u8>> = row.get(0)?;
                let last_rel_path: Vec<u8> = row.get(1)?;
                Ok(RowNow {
                    sk: *sk,
                    path: LibPath::from_bytes(rel_path.unwrap_or(last_rel_path)),
                    generation: row.get(2)?,
                })
            })
            .optional()?;
        rows.extend(found);
    }
    Ok(rows)
}

fn holds_generation(conn: &Connection, sk: i64, generation: i64) -> rusqlite::Result<bool> {
    let now: Option<i64> = conn
        .query_row("SELECT generation FROM song WHERE sk = ?1", [sk], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(now == Some(generation))
}

fn album_of(conn: &Connection, sk: i64) -> rusqlite::Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT album_fk FROM song WHERE sk = ?1", [sk], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten())
}

/// Whether a pass inserted row `sk` at or after pass `mark`.
fn inserted_since(conn: &Connection, sk: i64, mark: i64) -> rusqlite::Result<bool> {
    let created_pass: Option<i64> = conn
        .query_row("SELECT created_pass FROM song WHERE sk = ?1", [sk], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();
    Ok(created_pass.is_some_and(|pass| pass >= mark))
}

/// Frees `to` for row `sk`. A present row there that a pass inserted since the intent began
/// describes the file Octo moved: it merges into `sk` and its id becomes an alias. Any other
/// present row there was revived onto Octo's file and goes missing with its id. Missing rows lose
/// their claim on `to`. Answers the album of a row that left the path. Settles call
/// [`take_path_in`]; this form stays for the store-level tests.
#[cfg(test)]
fn take_path(
    conn: &Connection,
    intent: &Intent,
    sk: i64,
    to: &LibPath,
    now_ms: i64,
) -> Result<Option<i64>, LibraryError> {
    take_path_in(conn, intent.lib, intent.pass_mark, sk, to, now_ms, None, None)
}

/// [`take_path`] in library `lib`. With `unit`, the row that leaves the path is snapshotted
/// first; with `origin`, a young row's merge is queued in `id_merge`.
#[allow(clippy::too_many_arguments)]
fn take_path_in(
    conn: &Connection,
    lib: i64,
    pass_mark: i64,
    sk: i64,
    to: &LibPath,
    now_ms: i64,
    unit: Option<&mut Unit>,
    origin: Option<&str>,
) -> Result<Option<i64>, LibraryError> {
    let mut left_album = None;
    if let Some((holder, _)) = present_row(conn, lib, to.as_bytes())?
        && holder != sk
    {
        if let Some(unit) = unit {
            unit.add(conn, &[holder])?;
        }
        left_album = album_of(conn, holder)?;
        if inserted_since(conn, holder, pass_mark)? {
            match origin {
                Some(origin) => id_moves::merge_song(conn, holder, sk, origin, now_ms)?,
                None => {
                    id_authority::merge_into(conn, IdKind::Song, holder, sk)?;
                }
            }
        } else {
            rows::mark_missing(conn, holder, now_ms)?;
        }
    }
    conn.execute(
        "UPDATE song SET claim_released = 1
         WHERE lib = ?1 AND last_rel_path = ?2 AND missing_since IS NOT NULL
             AND claim_released = 0 AND sk != ?3",
        params![lib, to.as_bytes(), sk],
    )?;
    Ok(left_album)
}

/// The row's id now; `Changed` when the row is gone.
fn song_id(conn: &Connection, sk: i64) -> Result<String, LibraryError> {
    conn.query_row("SELECT id FROM song WHERE sk = ?1", [sk], |row| row.get(0))
        .optional()?
        .ok_or(LibraryError::Changed)
}

/// Applies a settle's plans in one transaction. The intent goes once every row is moved, stayed
/// or skipped; a row unresolved or changed keeps it. Every row that keeps its id across the path
/// or file change gets a pairing row.
pub fn apply(
    conn: &Connection,
    readers: &ReaderSet,
    intent: &Intent,
    plans: &[RowPlan],
    now_ms: i64,
) -> Result<Settled, LibraryError> {
    let mut settled = Settled::default();
    if load(conn, intent.pk)?.is_none() {
        settled.already = true;
        return Ok(settled);
    }
    let pass = pass_counter(conn)?;
    let mut songs = Vec::new();
    let mut albums = Vec::new();
    let origin = intent.origin();
    let octo = readers.octo_ids;
    let mut unit = if octo {
        let mut unit = Unit::new();
        unit.add(conn, &intent.sks)?;
        Some(unit)
    } else {
        None
    };
    for plan in plans {
        match plan {
            RowPlan::Move {
                sk,
                generation,
                from,
                to,
                stat,
            } => {
                if !holds_generation(conn, *sk, *generation)? {
                    settled.changed += 1;
                    continue;
                }
                albums.extend(album_of(conn, *sk)?);
                albums.extend(take_path_in(
                    conn,
                    intent.lib,
                    intent.pass_mark,
                    *sk,
                    to,
                    now_ms,
                    unit.as_mut(),
                    octo.then_some(origin.as_str()),
                )?);
                rows::move_row(conn, readers, *sk, to, stat, now_ms)?;
                carry_witness(conn, intent.lib, from, to, stat)?;
                let id = song_id(conn, *sk)?;
                rows::record_pairing(conn, *sk, Some(from), to, &id, pass, now_ms)?;
                songs.push(*sk);
            }
            RowPlan::Replace {
                sk,
                generation,
                from,
                file,
            } => {
                if !holds_generation(conn, *sk, *generation)? {
                    settled.changed += 1;
                    continue;
                }
                albums.extend(album_of(conn, *sk)?);
                albums.extend(take_path_in(
                    conn,
                    intent.lib,
                    intent.pass_mark,
                    *sk,
                    &file.path,
                    now_ms,
                    unit.as_mut(),
                    octo.then_some(origin.as_str()),
                )?);
                rows::take_file(conn, *sk, file, now_ms, TaintWrite::Set(Taint::Seen, pass))?;
                unmark_written(conn, intent.lib, from)?;
                mark_written(conn, intent.lib, &file.path, now_ms)?;
                drop_witness(conn, intent.lib, from)?;
                drop_witness(conn, intent.lib, &file.path)?;
                let id = song_id(conn, *sk)?;
                rows::record_pairing(conn, *sk, Some(from), &file.path, &id, pass, now_ms)?;
                songs.push(*sk);
            }
            RowPlan::ReplaceUnreadable {
                sk,
                generation,
                from,
                to,
                stat,
                error,
            } => {
                if !holds_generation(conn, *sk, *generation)? {
                    settled.changed += 1;
                    continue;
                }
                albums.extend(album_of(conn, *sk)?);
                albums.extend(take_path_in(
                    conn,
                    intent.lib,
                    intent.pass_mark,
                    *sk,
                    to,
                    now_ms,
                    unit.as_mut(),
                    octo.then_some(origin.as_str()),
                )?);
                rows::record_read_error(conn, *sk, to, stat, error, now_ms)?;
                unmark_written(conn, intent.lib, from)?;
                mark_written(conn, intent.lib, to, now_ms)?;
                drop_witness(conn, intent.lib, from)?;
                drop_witness(conn, intent.lib, to)?;
                let id = song_id(conn, *sk)?;
                rows::record_pairing(conn, *sk, Some(from), to, &id, pass, now_ms)?;
                songs.push(*sk);
            }
            RowPlan::Stay => settled.stayed += 1,
            RowPlan::Skip => settled.skipped += 1,
            RowPlan::Unresolved => settled.unresolved += 1,
        }
    }
    albums.sort_unstable();
    albums.dedup();
    match &unit {
        Some(unit) => {
            if !songs.is_empty() || !albums.is_empty() {
                rows::refresh_albums_without_artist_prune(
                    conn, readers, intent.lib, &songs, &albums, now_ms,
                )?;
            }
            id_moves::finish_door(conn, unit, &Origin::door(&origin), now_ms)?;
        }
        None => {
            if !songs.is_empty() || !albums.is_empty() {
                rows::refresh_albums(conn, readers, intent.lib, &songs, &albums, now_ms)?;
            }
        }
    }
    settled.kept = settled.unresolved > 0 || settled.changed > 0;
    if !settled.kept {
        conn.execute("DELETE FROM pending_move WHERE pk = ?1", [intent.pk])?;
    }
    for sk in songs {
        settled
            .moved
            .push(SongRef::load(conn, sk)?.ok_or(LibraryError::Changed)?);
    }
    Ok(settled)
}

/// A known replacement's settle, in one transaction. `file` is the read of the `to` path, or
/// `None` when nothing landed there: then the intent goes and no row changes. Otherwise every
/// source row still there must hold the generation `rows` saw; the kept row moves to `to_lib`,
/// takes the path and the file, the other rows merge into it (queued in `id_merge`), the source
/// paths lose their written marks and witnesses, the new path gains both, every library's albums
/// are refreshed (each library under its own reader set: `readers` is the destination's, `others`
/// holds the running source libraries'), and the intent goes.
pub fn apply_known(
    conn: &Connection,
    readers: &ReaderSet,
    others: &BTreeMap<i64, Arc<ReaderSet>>,
    intent: &Intent,
    rows_seen: &[RowNow],
    file: Option<&ReadFile>,
    now_ms: i64,
) -> Result<Settled, LibraryError> {
    let mut settled = Settled::default();
    if load(conn, intent.pk)?.is_none() {
        settled.already = true;
        return Ok(settled);
    }
    let sources = intent.sources.clone().unwrap_or_default();
    let Some(file) = file else {
        conn.execute("DELETE FROM pending_move WHERE pk = ?1", [intent.pk])?;
        settled.stayed = sources.len();
        return Ok(settled);
    };
    for row in rows_seen {
        if !holds_generation(conn, row.sk, row.generation)? {
            settled.changed += 1;
        }
    }
    if settled.changed > 0 {
        settled.kept = true;
        return Ok(settled);
    }
    let alive: Vec<&Source> = sources
        .iter()
        .filter(|source| rows_seen.iter().any(|row| row.sk == source.sk))
        .collect();
    let Some(kept) = alive.first().copied() else {
        conn.execute("DELETE FROM pending_move WHERE pk = ?1", [intent.pk])?;
        settled.skipped = sources.len();
        return Ok(settled);
    };
    settled.skipped = sources.len() - alive.len();
    let to_lib = intent.to_library();
    let origin = intent.origin();
    let octo = readers.octo_ids;
    let pass = pass_counter(conn)?;
    let sks: Vec<i64> = alive.iter().map(|source| source.sk).collect();
    let mut unit = if octo {
        let mut unit = Unit::new();
        unit.add(conn, &sks)?;
        Some(unit)
    } else {
        None
    };
    let mut albums: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    albums.entry(to_lib).or_default();
    for source in &alive {
        if let Some(album) = album_of(conn, source.sk)? {
            albums.entry(source.lib).or_default().insert(album);
        }
    }
    // `to` is freed in the destination first; the kept row then changes library and path in one
    // statement, so `(lib, rel_path)` stays unique, and `take_file` files it under that library.
    if let Some(album) = take_path_in(
        conn,
        to_lib,
        intent.pass_mark,
        kept.sk,
        &file.path,
        now_ms,
        unit.as_mut(),
        octo.then_some(origin.as_str()),
    )? {
        albums.entry(to_lib).or_default().insert(album);
    }
    conn.execute(
        "UPDATE song SET lib = ?1, rel_path = ?2 WHERE sk = ?3",
        params![to_lib, file.path.as_bytes(), kept.sk],
    )?;
    rows::take_file(conn, kept.sk, file, now_ms, TaintWrite::Set(Taint::Seen, pass))?;
    for source in alive.iter().skip(1) {
        if octo {
            id_moves::merge_song(conn, source.sk, kept.sk, &origin, now_ms)?;
        } else {
            id_authority::merge_into(conn, IdKind::Song, source.sk, kept.sk)?;
        }
    }
    for source in &sources {
        unmark_written(conn, source.lib, &source.path)?;
        drop_witness(conn, source.lib, &source.path)?;
    }
    mark_written(conn, to_lib, &file.path, now_ms)?;
    drop_witness(conn, to_lib, &file.path)?;
    let id = song_id(conn, kept.sk)?;
    rows::record_pairing(conn, kept.sk, Some(&kept.path), &file.path, &id, pass, now_ms)?;
    // The destination first: the kept row takes its new album before the source libraries count
    // what their albums still hold.
    let order = std::iter::once(to_lib).chain(albums.keys().copied().filter(|lib| *lib != to_lib));
    for lib in order {
        let songs: Vec<i64> = if lib == to_lib { vec![kept.sk] } else { Vec::new() };
        let touched: Vec<i64> = albums[&lib].iter().copied().collect();
        // Each library's albums follow that library's own rules.
        let lib_readers: &ReaderSet = match others.get(&lib) {
            Some(own) if lib != to_lib => own,
            _ => readers,
        };
        if octo {
            rows::refresh_albums_without_artist_prune(conn, lib_readers, lib, &songs, &touched, now_ms)?;
        } else {
            rows::refresh_albums(conn, lib_readers, lib, &songs, &touched, now_ms)?;
        }
    }
    if let Some(unit) = &unit {
        id_moves::finish_door(conn, unit, &Origin::door(&origin), now_ms)?;
    }
    conn.execute("DELETE FROM pending_move WHERE pk = ?1", [intent.pk])?;
    settled
        .moved
        .push(SongRef::load(conn, kept.sk)?.ok_or(LibraryError::Changed)?);
    Ok(settled)
}

/// After a proven whole pass: the library's intents up to `mark` that no call in flight holds go.
pub fn drop_unresolved(
    conn: &Connection,
    lib: i64,
    mark: i64,
    live: &HashSet<i64>,
) -> Result<usize, LibraryError> {
    let mut statement =
        conn.prepare("SELECT pk FROM pending_move WHERE coalesce(to_lib, lib) = ?1 AND pk <= ?2")?;
    let pks = statement
        .query_map(params![lib, mark], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    let mut dropped = 0;
    for pk in pks.into_iter().filter(|pk| !live.contains(pk)) {
        dropped += conn.execute("DELETE FROM pending_move WHERE pk = ?1", [pk])?;
    }
    Ok(dropped)
}

#[cfg(test)]
#[path = "pending_move_tests.rs"]
mod tests;
