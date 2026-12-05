//! Octo's own moves and replacements, recorded before the files move. An intent names the rows it
//! carries by key, so they keep their ids whatever a pass sees in between; settling it reads where
//! the files are now and moves only the rows whose files moved.

use std::collections::HashSet;

use octo_library::LibPath;
use octo_library::read::ReadError;
use rusqlite::{Connection, OptionalExtension, params};

use super::error::LibraryError;
use super::id_authority::{self, IdKind};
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

const INTENT_COLUMNS: &str = "pk, lib, kind, from_path, to_path, sks, pass_mark, at_utc";

struct RawIntent {
    pk: i64,
    lib: i64,
    kind: MoveKind,
    from: Vec<u8>,
    to: Vec<u8>,
    sks: String,
    pass_mark: i64,
    at_utc: i64,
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
    })
}

impl RawIntent {
    fn into_intent(self) -> Result<Intent, LibraryError> {
        let sks: Vec<i64> = serde_json::from_str(&self.sks).map_err(|error| LibraryError::Stored {
            key: format!("pending_move {}", self.pk),
            reason: error.to_string(),
        })?;
        Ok(Intent {
            pk: self.pk,
            lib: self.lib,
            kind: self.kind,
            from: LibPath::from_bytes(self.from),
            to: LibPath::from_bytes(self.to),
            sks,
            pass_mark: self.pass_mark,
            at_utc: self.at_utc,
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

/// A library's intents, oldest first.
pub fn load_all(conn: &Connection, lib: i64) -> Result<Vec<Intent>, LibraryError> {
    let mut statement = conn.prepare(&format!(
        "SELECT {INTENT_COLUMNS} FROM pending_move WHERE lib = ?1 ORDER BY pk"
    ))?;
    let raw = statement
        .query_map([lib], read_intent)?
        .collect::<rusqlite::Result<Vec<RawIntent>>>()?;
    raw.into_iter().map(RawIntent::into_intent).collect()
}

/// The newest intent's key in the library; 0 when there is none.
pub fn max_pk(conn: &Connection, lib: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT coalesce(max(pk), 0) FROM pending_move WHERE lib = ?1",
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
/// their claim on `to`. Answers the album of a row that left the path.
fn take_path(
    conn: &Connection,
    intent: &Intent,
    sk: i64,
    to: &LibPath,
    now_ms: i64,
) -> Result<Option<i64>, LibraryError> {
    let mut left_album = None;
    if let Some((holder, _)) = present_row(conn, intent.lib, to.as_bytes())?
        && holder != sk
    {
        left_album = album_of(conn, holder)?;
        if inserted_since(conn, holder, intent.pass_mark)? {
            id_authority::merge_into(conn, IdKind::Song, holder, sk)?;
        } else {
            rows::mark_missing(conn, holder, now_ms)?;
        }
    }
    conn.execute(
        "UPDATE song SET claim_released = 1
         WHERE lib = ?1 AND last_rel_path = ?2 AND missing_since IS NOT NULL
             AND claim_released = 0 AND sk != ?3",
        params![intent.lib, to.as_bytes(), sk],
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
                albums.extend(take_path(conn, intent, *sk, to, now_ms)?);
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
                albums.extend(take_path(conn, intent, *sk, &file.path, now_ms)?);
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
                albums.extend(take_path(conn, intent, *sk, to, now_ms)?);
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
    if !songs.is_empty() || !albums.is_empty() {
        rows::refresh_albums(conn, readers, intent.lib, &songs, &albums, now_ms)?;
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

/// After a proven whole pass: the library's intents up to `mark` that no call in flight holds go.
pub fn drop_unresolved(
    conn: &Connection,
    lib: i64,
    mark: i64,
    live: &HashSet<i64>,
) -> Result<usize, LibraryError> {
    let mut statement = conn.prepare("SELECT pk FROM pending_move WHERE lib = ?1 AND pk <= ?2")?;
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
