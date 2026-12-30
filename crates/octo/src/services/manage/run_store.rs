//! `edit_run` and `edit_file` rows: one run per change a person starts, one file row per file it
//! touches. Every function works on the connection it is given, inside a read or a write the
//! caller opened. A file's intent and backup steps (`file_intent`, `file_step`) must commit in a
//! durable write (`WriteOptions { durable: true }`) before the file itself is touched.

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};

macro_rules! text_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<$name> {
                match text {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

text_enum!(RunKind {
    Edit => "edit",
    Undo => "undo",
    Remove => "remove",
    Cover => "cover",
    ArtistImage => "artist_image",
    Merge => "merge",
    Split => "split",
    Match => "match",
    App => "app",
    AppJoin => "app_join",
    AppCover => "app_cover",
});

text_enum!(RunState {
    Queued => "queued",
    Running => "running",
    Done => "done",
    Cancelled => "cancelled",
    Interrupted => "interrupted",
    Partial => "partial",
});

text_enum!(FileState {
    Queued => "queued",
    Intent => "intent",
    Done => "done",
    Failed => "failed",
    Cancelled => "cancelled",
    Skipped => "skipped",
});

text_enum!(FileRole {
    Song => "song",
    Pool => "pool",
    MemberCopy => "member_copy",
});

text_enum!(FileTarget {
    Library => "library",
    Pool => "pool",
});

impl RunState {
    /// A run that has not finished: it shows in the active and queued lists.
    pub fn is_open(self) -> bool {
        matches!(self, RunState::Queued | RunState::Running | RunState::Interrupted)
    }
}

/// A run as it is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    pub run: String,
    pub kind: RunKind,
    pub label: String,
    pub started_by: String,
    pub target_run: Option<String>,
    pub set_json: Option<String>,
    pub total: i64,
    pub big: bool,
    pub created_at: i64,
}

/// One file row as a run is frozen. `group_of` names an earlier entry of the same insert (its
/// index in the slice): the pool row a member copy is copied from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    pub role: FileRole,
    pub sk: Option<i64>,
    pub song_id: Option<String>,
    pub lib: Option<i64>,
    pub rel_path: Option<Vec<u8>>,
    pub target: FileTarget,
    pub group_of: Option<usize>,
    pub stamp: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub run: String,
    pub kind: RunKind,
    pub state: RunState,
    pub label: String,
    pub started_by: String,
    pub target_run: Option<String>,
    pub set_json: Option<String>,
    pub total: i64,
    pub big: bool,
    pub stop: bool,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub undone_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub pk: i64,
    pub run: String,
    pub seq: i64,
    pub role: FileRole,
    pub sk: Option<i64>,
    pub song_id: Option<String>,
    pub lib: Option<i64>,
    pub rel_path: Option<Vec<u8>>,
    pub target: FileTarget,
    pub group_item: Option<i64>,
    pub stamp: Option<String>,
    pub state: FileState,
    pub tier: Option<String>,
    pub step: Option<String>,
    pub old_dev: Option<i64>,
    pub old_ino: Option<i64>,
    pub new_dev: Option<i64>,
    pub new_ino: Option<i64>,
    pub size: Option<i64>,
    pub repoint: Option<String>,
    pub notify: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub message: Option<String>,
    pub error_kind: Option<String>,
    pub trash_path: Option<Vec<u8>>,
    pub changed: bool,
    pub at: Option<i64>,
    /// The tag journal's intent for this file, as JSON (written by the edit journal).
    pub intent: Option<String>,
    /// The file row an Undo row reverses.
    pub undo_of: Option<i64>,
}

/// A run's file rows counted by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCounts {
    pub total: i64,
    pub queued: i64,
    pub intent: i64,
    pub done: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    /// Done rows whose file really changed.
    pub changed: i64,
}

/// One finished change of one song, newest first in [`history_of`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub run: String,
    pub kind: RunKind,
    pub label: String,
    pub started_by: String,
    pub at: Option<i64>,
    pub before: Option<String>,
    pub after: Option<String>,
}

const RUN_COLUMNS: &str = "run, kind, state, label, started_by, target_run, set_json, total, big, stop, \
     created_at, started_at, finished_at, undone_by";

const FILE_COLUMNS: &str = "pk, run, seq, role, sk, song_id, lib, rel_path, target, group_item, stamp, state, \
     tier, step, old_dev, old_ino, new_dev, new_ino, size, repoint, notify, \"before\", \"after\", message, \
     error_kind, trash_path, changed, at, intent, undo_of";

fn text_of<T>(row: &Row<'_>, index: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;
    parse(&text).ok_or(rusqlite::Error::InvalidColumnType(index, text, Type::Text))
}

fn run_row(row: &Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run: row.get(0)?,
        kind: text_of(row, 1, RunKind::parse)?,
        state: text_of(row, 2, RunState::parse)?,
        label: row.get(3)?,
        started_by: row.get(4)?,
        target_run: row.get(5)?,
        set_json: row.get(6)?,
        total: row.get(7)?,
        big: row.get::<_, i64>(8)? == 1,
        stop: row.get::<_, i64>(9)? == 1,
        created_at: row.get(10)?,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
        undone_by: row.get(13)?,
    })
}

fn file_row(row: &Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        pk: row.get(0)?,
        run: row.get(1)?,
        seq: row.get(2)?,
        role: text_of(row, 3, FileRole::parse)?,
        sk: row.get(4)?,
        song_id: row.get(5)?,
        lib: row.get(6)?,
        rel_path: row.get(7)?,
        target: text_of(row, 8, FileTarget::parse)?,
        group_item: row.get(9)?,
        stamp: row.get(10)?,
        state: text_of(row, 11, FileState::parse)?,
        tier: row.get(12)?,
        step: row.get(13)?,
        old_dev: row.get(14)?,
        old_ino: row.get(15)?,
        new_dev: row.get(16)?,
        new_ino: row.get(17)?,
        size: row.get(18)?,
        repoint: row.get(19)?,
        notify: row.get(20)?,
        before: row.get(21)?,
        after: row.get(22)?,
        message: row.get(23)?,
        error_kind: row.get(24)?,
        trash_path: row.get(25)?,
        changed: row.get::<_, i64>(26)? == 1,
        at: row.get(27)?,
        intent: row.get(28)?,
        undo_of: row.get(29)?,
    })
}

/// Adds a run in `queued`.
pub fn insert_run(conn: &Connection, run: &NewRun) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, target_run, set_json, total, big, created_at)
         VALUES (?1, ?2, 'queued', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            run.run,
            run.kind.as_str(),
            run.label,
            run.started_by,
            run.target_run,
            run.set_json,
            run.total,
            i64::from(run.big),
            run.created_at,
        ],
    )?;
    Ok(())
}

/// Adds a run's file rows in `queued`, `seq` counting from 0 in slice order. Answers the new
/// keys in the same order.
pub fn insert_files(conn: &Connection, run: &str, files: &[NewFile]) -> rusqlite::Result<Vec<i64>> {
    let mut statement = conn.prepare(
        "INSERT INTO edit_file (run, seq, role, sk, song_id, lib, rel_path, target, group_item, stamp, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued')",
    )?;
    let mut keys: Vec<i64> = Vec::with_capacity(files.len());
    for (seq, file) in files.iter().enumerate() {
        let group_item = match file.group_of {
            Some(index) => Some(*keys.get(index).ok_or(rusqlite::Error::InvalidQuery)?),
            None => None,
        };
        statement.execute(params![
            run,
            i64::try_from(seq).unwrap_or(i64::MAX),
            file.role.as_str(),
            file.sk,
            file.song_id,
            file.lib,
            file.rel_path,
            file.target.as_str(),
            group_item,
            file.stamp,
        ])?;
        keys.push(conn.last_insert_rowid());
    }
    Ok(keys)
}

pub fn get_run(conn: &Connection, run: &str) -> rusqlite::Result<Option<RunRow>> {
    conn.query_row(
        &format!("SELECT {RUN_COLUMNS} FROM edit_run WHERE run = ?1"),
        [run],
        run_row,
    )
    .optional()
}

/// Moves a run to `state`. The first move to `running` sets `started_at`; `done`, `cancelled`
/// and `partial` set `finished_at`; `queued` and `running` clear it. False: no such run.
pub fn set_state(conn: &Connection, run: &str, state: RunState, now_ms: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_run SET
             state = ?2,
             started_at = CASE WHEN ?2 = 'running' THEN coalesce(started_at, ?3) ELSE started_at END,
             finished_at = CASE
                 WHEN ?2 IN ('done', 'cancelled', 'partial') THEN ?3
                 WHEN ?2 IN ('queued', 'running') THEN NULL
                 ELSE finished_at
             END
         WHERE run = ?1",
        params![run, state.as_str(), now_ms],
    )?;
    Ok(changed == 1)
}

/// Asks a run to stop between files (or clears the ask).
pub fn set_stop(conn: &Connection, run: &str, stop: bool) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_run SET stop = ?2 WHERE run = ?1",
        params![run, i64::from(stop)],
    )?;
    Ok(changed == 1)
}

/// Records the Undo run that undid `run`.
pub fn set_undone_by(conn: &Connection, run: &str, undo_run: &str) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_run SET undone_by = ?2 WHERE run = ?1",
        params![run, undo_run],
    )?;
    Ok(changed == 1)
}

/// A file is about to be written: its tier, first step and the values read back before.
/// Commit durably before touching the file.
pub fn file_intent(
    conn: &Connection,
    pk: i64,
    tier: &str,
    step: &str,
    before: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_file SET state = 'intent', tier = ?2, step = ?3, \"before\" = ?4, at = ?5 WHERE pk = ?1",
        params![pk, tier, step, before, now_ms],
    )?;
    Ok(changed == 1)
}

/// The next step of a file being written. Commit durably.
pub fn file_step(conn: &Connection, pk: i64, step: &str, now_ms: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_file SET step = ?2, at = ?3 WHERE pk = ?1",
        params![pk, step, now_ms],
    )?;
    Ok(changed == 1)
}

/// A file's change is in: the values read back after it, and whether anything changed.
pub fn file_done(
    conn: &Connection,
    pk: i64,
    after: Option<&str>,
    changed: bool,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let updated = conn.execute(
        "UPDATE edit_file SET state = 'done', \"after\" = ?2, changed = ?3, at = ?4 WHERE pk = ?1",
        params![pk, after, i64::from(changed), now_ms],
    )?;
    Ok(updated == 1)
}

pub fn file_failed(
    conn: &Connection,
    pk: i64,
    error_kind: &str,
    message: &str,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_file SET state = 'failed', error_kind = ?2, message = ?3, at = ?4 WHERE pk = ?1",
        params![pk, error_kind, message, now_ms],
    )?;
    Ok(changed == 1)
}

/// A file left as it was on purpose (a member copy that differs, a song changed since).
pub fn file_skipped(conn: &Connection, pk: i64, message: &str, now_ms: i64) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE edit_file SET state = 'skipped', message = ?2, at = ?3 WHERE pk = ?1",
        params![pk, message, now_ms],
    )?;
    Ok(changed == 1)
}

/// Marks every file of `run` not yet started as `cancelled`. Answers how many.
pub fn file_cancelled(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_file SET state = 'cancelled', at = ?2 WHERE run = ?1 AND state = 'queued'",
        params![run, now_ms],
    )
}

/// Puts a cancelled run's cancelled files back in the queue and the run with them.
pub fn requeue_cancelled(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<usize> {
    let files = conn.execute(
        "UPDATE edit_file SET state = 'queued', at = ?2 WHERE run = ?1 AND state = 'cancelled'",
        params![run, now_ms],
    )?;
    conn.execute(
        "UPDATE edit_run SET state = 'queued', stop = 0, finished_at = NULL WHERE run = ?1",
        [run],
    )?;
    Ok(files)
}

/// Keeps an interrupted run as it stands: its unstarted files are cancelled and the run is
/// `partial`.
pub fn keep_partial(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<bool> {
    file_cancelled(conn, run, now_ms)?;
    set_state(conn, run, RunState::Partial, now_ms)
}

pub fn get_file(conn: &Connection, pk: i64) -> rusqlite::Result<Option<FileRow>> {
    conn.query_row(
        &format!("SELECT {FILE_COLUMNS} FROM edit_file WHERE pk = ?1"),
        [pk],
        file_row,
    )
    .optional()
}

/// A run's files in `seq` order, after `after_seq`, at most `limit`.
pub fn files_of(
    conn: &Connection,
    run: &str,
    after_seq: Option<i64>,
    limit: usize,
) -> rusqlite::Result<Vec<FileRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {FILE_COLUMNS} FROM edit_file WHERE run = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3"
    ))?;
    let rows = statement.query_map(
        params![
            run,
            after_seq.unwrap_or(-1),
            i64::try_from(limit).unwrap_or(i64::MAX)
        ],
        file_row,
    )?;
    rows.collect()
}

pub fn run_counts(conn: &Connection, run: &str) -> rusqlite::Result<RunCounts> {
    conn.query_row(
        "SELECT count(*),
                coalesce(sum(state = 'queued'), 0),
                coalesce(sum(state = 'intent'), 0),
                coalesce(sum(state = 'done'), 0),
                coalesce(sum(state = 'failed'), 0),
                coalesce(sum(state = 'cancelled'), 0),
                coalesce(sum(state = 'skipped'), 0),
                coalesce(sum(state = 'done' AND changed = 1), 0)
         FROM edit_file WHERE run = ?1",
        [run],
        |row| {
            Ok(RunCounts {
                total: row.get(0)?,
                queued: row.get(1)?,
                intent: row.get(2)?,
                done: row.get(3)?,
                failed: row.get(4)?,
                cancelled: row.get(5)?,
                skipped: row.get(6)?,
                changed: row.get(7)?,
            })
        },
    )
}

/// Runs created at or after `since_ms`, newest first, at most `limit`.
pub fn recent_runs(conn: &Connection, since_ms: i64, limit: usize) -> rusqlite::Result<Vec<RunRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM edit_run WHERE created_at >= ?1 ORDER BY created_at DESC, run DESC LIMIT ?2"
    ))?;
    let rows = statement.query_map(
        params![since_ms, i64::try_from(limit).unwrap_or(i64::MAX)],
        run_row,
    )?;
    rows.collect()
}

/// Queued, running and interrupted runs, oldest first.
pub fn open_runs(conn: &Connection) -> rusqlite::Result<Vec<RunRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM edit_run WHERE state IN ('queued', 'running', 'interrupted')
         ORDER BY created_at, run"
    ))?;
    let rows = statement.query_map([], run_row)?;
    rows.collect()
}

/// At start-up nothing is running: a run left `running` by a stop or a crash is `interrupted`.
pub fn interrupted_at_boot(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_run SET state = 'interrupted' WHERE state = 'running'",
        [],
    )
}

/// The finished changes of one song, newest first, at most `limit`.
pub fn history_of(conn: &Connection, sk: i64, limit: usize) -> rusqlite::Result<Vec<HistoryEntry>> {
    let mut statement = conn.prepare(
        "SELECT r.run, r.kind, r.label, r.started_by, f.at, f.\"before\", f.\"after\"
         FROM edit_file f JOIN edit_run r ON r.run = f.run
         WHERE f.sk = ?1 AND f.state = 'done' AND f.changed = 1
         ORDER BY f.at DESC, f.pk DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![sk, i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
        Ok(HistoryEntry {
            run: row.get(0)?,
            kind: text_of(row, 1, RunKind::parse)?,
            label: row.get(2)?,
            started_by: row.get(3)?,
            at: row.get(4)?,
            before: row.get(5)?,
            after: row.get(6)?,
        })
    })?;
    rows.collect()
}

/// Drops finished runs (`done`, `cancelled`, `partial`) that finished before `before_ms`, with
/// their files, returning the purged run ids. A run with a file still in the trash (moved there
/// and not put back or emptied) or an open journal record stays whatever its age.
pub fn purge_older_than_ids(conn: &Connection, before_ms: i64) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT run FROM edit_run WHERE state IN ('done', 'cancelled', 'partial') AND finished_at < ?1
           AND NOT EXISTS (SELECT 1 FROM edit_file f WHERE f.run = edit_run.run AND f.intent IS NOT NULL)
           AND NOT EXISTS (
             SELECT 1 FROM edit_file f
             WHERE f.run = edit_run.run AND f.trash_path IS NOT NULL AND f.state = 'done'
               AND coalesce(f.error_kind, '') <> 'purged'
               AND NOT EXISTS (SELECT 1 FROM edit_file u WHERE u.undo_of = f.pk
                                 AND (u.state = 'done' OR (u.state = 'failed' AND u.error_kind = 'not_in_trash'))))",
    )?;
    let ids: Vec<String> = stmt
        .query_map([before_ms], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut drop_children =
        conn.prepare("DELETE FROM edit_file WHERE run = ?1 AND group_item IS NOT NULL")?;
    let mut drop_run = conn.prepare("DELETE FROM edit_run WHERE run = ?1")?;
    for id in &ids {
        drop_children.execute([id])?;
        drop_run.execute([id])?;
    }
    Ok(ids)
}

/// Drops finished runs (`done`, `cancelled`, `partial`) that finished before `before_ms`, with
/// their files. A run with a file still in the trash (moved there and not put back) stays
/// whatever its age: its rows are how Put back and Empty trash find the file. An open journal
/// record also keeps its run until recovery closes it. Answers how many runs.
pub fn purge_older_than(conn: &Connection, before_ms: i64) -> rusqlite::Result<usize> {
    purge_older_than_ids(conn, before_ms).map(|ids| ids.len())
}
