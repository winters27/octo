//! The run ledger: `edit_run` and `edit_file` rows, read and written inside the library
//! database's own transactions. While an item is `intent`, its `before` holds the values the
//! file had and its `after` the values being set; once it is `done`, `after` holds what the file
//! reads back.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::service::{FileSummary, RunSummary, TrashedSong};

/// How long a finished run stays listed and can be put back.
pub const KEEP_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// How many failed, skipped or changed-since songs a run view lists.
pub const LISTED: usize = 100;

pub mod run_state {
    pub const QUEUED: &str = "queued";
    pub const RUNNING: &str = "running";
    pub const DONE: &str = "done";
    pub const CANCELLED: &str = "cancelled";
    pub const INTERRUPTED: &str = "interrupted";
    pub const PARTIAL: &str = "partial";
}

pub mod file_state {
    pub const QUEUED: &str = "queued";
    pub const INTENT: &str = "intent";
    pub const DONE: &str = "done";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
    pub const SKIPPED: &str = "skipped";
}

pub mod role {
    pub const SONG: &str = "song";
    pub const POOL: &str = "pool";
    pub const MEMBER_COPY: &str = "member_copy";
}

pub mod run_kind {
    pub const EDIT: &str = "edit";
    pub const UNDO: &str = "undo";
    pub const REMOVE: &str = "remove";
    pub const APP: &str = "app";
    /// An app's `joinAlbum` in Octo mode: one song takes the lead song's album tags.
    pub const APP_JOIN: &str = "app_join";
    /// An app's `cover` in Octo mode: an art run that puts a found cover inside one song.
    pub const APP_COVER: &str = "app_cover";
    pub const MERGE: &str = "merge";
    pub const SPLIT: &str = "split";
    pub const MATCH: &str = "match";
}

/// `edit_file.error_kind` values the runs write.
pub mod error_kind {
    pub const CHANGED_SINCE: &str = "changed_since";
    pub const CHANGED_OUTSIDE: &str = "changed_outside";
    pub const STALE: &str = "stale";
    pub const MISSING: &str = "missing";
    pub const READ_ONLY: &str = "read_only";
    pub const COPY_CHANGED: &str = "copy_changed";
    pub const POOL_FAILED: &str = "pool_failed";
    pub const WRITE: &str = "write";
    pub const PURGED: &str = "purged";
    pub const TRASHED: &str = "trashed";
    pub const UNREADABLE: &str = "unreadable";
    pub const MEMORY: &str = "memory";
    pub const OUTSIDE_LINK: &str = "outside_link";
    pub const PLAYING: &str = "playing";
    pub const NOT_IN_TRASH: &str = "not_in_trash";
    pub const PLACE_TAKEN: &str = "place_taken";
    pub const NOT_SUPPORTED: &str = "not_supported";
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRow {
    pub run: String,
    pub kind: String,
    pub state: String,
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

impl RunRow {
    /// Whether the run will not write another file.
    pub fn ended(&self) -> bool {
        matches!(
            self.state.as_str(),
            run_state::DONE | run_state::CANCELLED | run_state::PARTIAL | run_state::INTERRUPTED
        )
    }
}

const RUN_COLUMNS: &str = "run, kind, state, label, started_by, target_run, set_json, total, big, stop, \
     created_at, started_at, finished_at, undone_by";

fn run_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run: row.get(0)?,
        kind: row.get(1)?,
        state: row.get(2)?,
        label: row.get(3)?,
        started_by: row.get(4)?,
        target_run: row.get(5)?,
        set_json: row.get(6)?,
        total: row.get(7)?,
        big: row.get::<_, i64>(8)? != 0,
        stop: row.get::<_, i64>(9)? != 0,
        created_at: row.get(10)?,
        started_at: row.get(11)?,
        finished_at: row.get(12)?,
        undone_by: row.get(13)?,
    })
}

/// One file of a run as freeze writes it. `group` names the index, in the same list, of the pool
/// item a member copy belongs to; `group_pk` names it by key when it is not in the list (a put
/// back of a copy whose pool file was left as it was). Pool and member-copy items carry their
/// absolute path in `rel_path`; song items carry the path under their library's root.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewItem {
    pub role: &'static str,
    pub sk: Option<i64>,
    pub song_id: Option<String>,
    pub lib: Option<i64>,
    pub rel_path: Option<Vec<u8>>,
    pub target: &'static str,
    pub group: Option<usize>,
    pub group_pk: Option<i64>,
    pub stamp: Option<String>,
    pub undo_of: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ItemRow {
    pub pk: i64,
    pub run: String,
    pub seq: i64,
    pub role: String,
    pub sk: Option<i64>,
    pub song_id: Option<String>,
    pub lib: Option<i64>,
    pub rel_path: Option<Vec<u8>>,
    pub target: String,
    pub group_item: Option<i64>,
    pub stamp: Option<String>,
    pub state: String,
    pub tier: Option<String>,
    pub step: Option<String>,
    pub new_dev: Option<i64>,
    pub new_ino: Option<i64>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub message: Option<String>,
    pub error_kind: Option<String>,
    pub trash_path: Option<Vec<u8>>,
    pub changed: bool,
    pub undo_of: Option<i64>,
}

impl ItemRow {
    pub fn before_map(&self) -> Map<String, Value> {
        object_of(self.before.as_deref())
    }

    pub fn after_map(&self) -> Map<String, Value> {
        object_of(self.after.as_deref())
    }
}

/// A stored JSON object; anything else reads as empty.
pub fn object_of(text: Option<&str>) -> Map<String, Value> {
    match text.and_then(|text| serde_json::from_str::<Value>(text).ok()) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

const ITEM_COLUMNS: &str = "pk, run, seq, role, sk, song_id, lib, rel_path, target, group_item, stamp, state, \
     tier, step, new_dev, new_ino, before, after, message, error_kind, trash_path, changed, undo_of";

fn item_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRow> {
    Ok(ItemRow {
        pk: row.get(0)?,
        run: row.get(1)?,
        seq: row.get(2)?,
        role: row.get(3)?,
        sk: row.get(4)?,
        song_id: row.get(5)?,
        lib: row.get(6)?,
        rel_path: row.get(7)?,
        target: row.get(8)?,
        group_item: row.get(9)?,
        stamp: row.get(10)?,
        state: row.get(11)?,
        tier: row.get(12)?,
        step: row.get(13)?,
        new_dev: row.get(14)?,
        new_ino: row.get(15)?,
        before: row.get(16)?,
        after: row.get(17)?,
        message: row.get(18)?,
        error_kind: row.get(19)?,
        trash_path: row.get(20)?,
        changed: row.get::<_, i64>(21)? != 0,
        undo_of: row.get(22)?,
    })
}

/// Writes a run and its items; answers each item's `pk`, in the list's order.
pub fn insert_run(conn: &Connection, run: &RunRow, items: &[NewItem]) -> rusqlite::Result<Vec<i64>> {
    conn.execute(
        &format!("INSERT INTO edit_run ({RUN_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"),
        params![
            run.run,
            run.kind,
            run.state,
            run.label,
            run.started_by,
            run.target_run,
            run.set_json,
            run.total,
            i64::from(run.big),
            i64::from(run.stop),
            run.created_at,
            run.started_at,
            run.finished_at,
            run.undone_by,
        ],
    )?;
    let mut statement = conn.prepare(
        "INSERT INTO edit_file (run, seq, role, sk, song_id, lib, rel_path, target, group_item, stamp, \
         state, undo_of) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', ?11)",
    )?;
    let mut pks: Vec<i64> = Vec::with_capacity(items.len());
    for (seq, item) in items.iter().enumerate() {
        let group = item.group.and_then(|at| pks.get(at).copied()).or(item.group_pk);
        statement.execute(params![
            run.run,
            seq as i64,
            item.role,
            item.sk,
            item.song_id,
            item.lib,
            item.rel_path,
            item.target,
            group,
            item.stamp,
            item.undo_of,
        ])?;
        pks.push(conn.last_insert_rowid());
    }
    Ok(pks)
}

pub fn run(conn: &Connection, run: &str) -> rusqlite::Result<Option<RunRow>> {
    conn.query_row(
        &format!("SELECT {RUN_COLUMNS} FROM edit_run WHERE run = ?1"),
        [run],
        run_row,
    )
    .optional()
}

/// Runs in any of `states`, oldest first.
pub fn runs_in(conn: &Connection, states: &[&str]) -> rusqlite::Result<Vec<RunRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM edit_run WHERE state IN (SELECT value FROM json_each(?1)) ORDER BY created_at, run"
    ))?;
    let states = Value::from(states.to_vec()).to_string();
    statement.query_map([states], run_row)?.collect()
}

/// Runs that ended (or were interrupted) at or after `since`, newest first.
pub fn recent(conn: &Connection, since: i64) -> rusqlite::Result<Vec<RunRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {RUN_COLUMNS} FROM edit_run
         WHERE state IN ('done', 'cancelled', 'partial', 'interrupted') AND coalesce(finished_at, created_at) >= ?1
         ORDER BY coalesce(finished_at, created_at) DESC, run LIMIT 200"
    ))?;
    statement.query_map([since], run_row)?.collect()
}

pub fn item(conn: &Connection, pk: i64) -> rusqlite::Result<Option<ItemRow>> {
    conn.query_row(
        &format!("SELECT {ITEM_COLUMNS} FROM edit_file WHERE pk = ?1"),
        [pk],
        item_row,
    )
    .optional()
}

/// The run's next item to write, in freeze order.
pub fn next_queued(conn: &Connection, run: &str) -> rusqlite::Result<Option<ItemRow>> {
    conn.query_row(
        &format!(
            "SELECT {ITEM_COLUMNS} FROM edit_file WHERE run = ?1 AND state = 'queued' ORDER BY seq LIMIT 1"
        ),
        [run],
        item_row,
    )
    .optional()
}

/// [`next_queued`], passing over the items in `skip` (items set aside on a closed root). An
/// empty `skip` is [`next_queued`] itself.
pub fn next_queued_skipping(conn: &Connection, run: &str, skip: &[i64]) -> rusqlite::Result<Option<ItemRow>> {
    if skip.is_empty() {
        return next_queued(conn, run);
    }
    let skip = Value::from(skip.to_vec()).to_string();
    conn.query_row(
        &format!(
            "SELECT {ITEM_COLUMNS} FROM edit_file WHERE run = ?1 AND state = 'queued'
               AND pk NOT IN (SELECT value FROM json_each(?2)) ORDER BY seq LIMIT 1"
        ),
        params![run, skip],
        item_row,
    )
    .optional()
}

/// The member copies of a pool item.
pub fn group_copies(conn: &Connection, pool_pk: i64) -> rusqlite::Result<Vec<ItemRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM edit_file WHERE group_item = ?1 AND role = 'member_copy' ORDER BY seq"
    ))?;
    statement.query_map([pool_pk], item_row)?.collect()
}

/// Every item a stop left mid-write whose journal record recovery closed, oldest first. An item
/// whose record is still open (recovery could not finish or put back its file) is left as it is,
/// so its backups and record stay for the next start.
pub fn intent_items(conn: &Connection) -> rusqlite::Result<Vec<ItemRow>> {
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM edit_file WHERE state = 'intent' AND intent IS NULL ORDER BY pk"
    ))?;
    statement.query_map([], item_row)?.collect()
}

/// How an item ended.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemEnd {
    Done {
        changed: bool,
        before: Option<Value>,
        after: Option<Value>,
        message: Option<String>,
        error_kind: Option<&'static str>,
        trash_path: Option<Vec<u8>>,
    },
    Failed {
        message: String,
        error_kind: &'static str,
    },
    Skipped {
        message: String,
        error_kind: &'static str,
    },
    Cancelled,
    /// Back in the queue: nothing of it reached the file (or the file was put back as it was).
    Queued,
}

pub fn finish_item(conn: &Connection, pk: i64, end: &ItemEnd, now_ms: i64) -> rusqlite::Result<()> {
    match end {
        ItemEnd::Done {
            changed,
            before,
            after,
            message,
            error_kind,
            trash_path,
        } => {
            conn.execute(
                "UPDATE edit_file SET state = 'done', changed = ?2, before = coalesce(?3, before), after = ?4,
                     message = ?5, error_kind = ?6, trash_path = coalesce(?7, trash_path), step = NULL, at = ?8
                 WHERE pk = ?1",
                params![
                    pk,
                    i64::from(*changed),
                    before.as_ref().map(Value::to_string),
                    after.as_ref().map(Value::to_string),
                    message,
                    error_kind,
                    trash_path,
                    now_ms,
                ],
            )?;
        }
        ItemEnd::Failed { message, error_kind } => {
            conn.execute(
                "UPDATE edit_file SET state = 'failed', message = ?2, error_kind = ?3, step = NULL, at = ?4 WHERE pk = ?1",
                params![pk, message, error_kind, now_ms],
            )?;
        }
        ItemEnd::Skipped { message, error_kind } => {
            conn.execute(
                "UPDATE edit_file SET state = 'skipped', message = ?2, error_kind = ?3, step = NULL, at = ?4 WHERE pk = ?1",
                params![pk, message, error_kind, now_ms],
            )?;
        }
        ItemEnd::Cancelled => {
            conn.execute(
                "UPDATE edit_file SET state = 'cancelled', step = NULL, at = ?2 WHERE pk = ?1",
                params![pk, now_ms],
            )?;
        }
        ItemEnd::Queued => {
            conn.execute(
                "UPDATE edit_file SET state = 'queued', tier = NULL, step = NULL, at = ?2 WHERE pk = ?1",
                params![pk, now_ms],
            )?;
        }
    }
    Ok(())
}

/// Records, before a write starts, what the file holds and what is being set.
pub fn record_plan(conn: &Connection, pk: i64, before: &Value, setting: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE edit_file SET before = ?2, after = ?3 WHERE pk = ?1",
        params![pk, before.to_string(), setting.to_string()],
    )?;
    Ok(())
}

pub fn set_run_state(conn: &Connection, run: &str, state: &str, now_ms: i64) -> rusqlite::Result<()> {
    let ends = matches!(state, run_state::DONE | run_state::CANCELLED | run_state::PARTIAL);
    conn.execute(
        "UPDATE edit_run SET state = ?2,
             started_at = CASE WHEN ?2 = 'running' THEN coalesce(started_at, ?3) ELSE started_at END,
             finished_at = CASE WHEN ?4 THEN ?3 WHEN ?2 IN ('queued', 'running') THEN NULL ELSE finished_at END
         WHERE run = ?1",
        params![run, state, now_ms, ends],
    )?;
    Ok(())
}

pub fn set_stop(conn: &Connection, run: &str, stop: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE edit_run SET stop = ?2 WHERE run = ?1",
        params![run, i64::from(stop)],
    )?;
    Ok(())
}

pub fn set_undone_by(conn: &Connection, run: &str, by: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE edit_run SET undone_by = ?2 WHERE run = ?1",
        params![run, by],
    )?;
    Ok(())
}

/// Every queued item of `run` but `except` (the one being written now) becomes `cancelled`;
/// answers how many.
pub fn cancel_remaining(
    conn: &Connection,
    run: &str,
    except: Option<i64>,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_file SET state = 'cancelled', at = ?2 WHERE run = ?1 AND state = 'queued' AND pk <> ?3",
        params![run, now_ms, except.unwrap_or(-1)],
    )
}

/// The queued member copies of pool item `pool_pk` fail with the same words.
pub fn fail_copies(conn: &Connection, pool_pk: i64, message: &str, now_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_file SET state = 'failed', message = ?2, error_kind = 'pool_failed', at = ?3
         WHERE group_item = ?1 AND role = 'member_copy' AND state = 'queued'",
        params![pool_pk, message, now_ms],
    )
}

/// Every queued item of `run` fails with the same words; answers how many.
pub fn fail_remaining(
    conn: &Connection,
    run: &str,
    message: &str,
    error_kind: &str,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_file SET state = 'failed', message = ?2, error_kind = ?3, at = ?4
         WHERE run = ?1 AND state = 'queued'",
        params![run, message, error_kind, now_ms],
    )
}

/// Every cancelled item of `run` goes back in the queue; answers how many are queued now.
pub fn requeue(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<i64> {
    conn.execute(
        "UPDATE edit_file SET state = 'queued', message = NULL, error_kind = NULL, at = ?2
         WHERE run = ?1 AND state = 'cancelled'",
        params![run, now_ms],
    )?;
    conn.query_row(
        "SELECT count(*) FROM edit_file WHERE run = ?1 AND state = 'queued'",
        [run],
        |row| row.get(0),
    )
}

/// Keep: every unfinished item of `run` ends `cancelled`.
pub fn keep(conn: &Connection, run: &str, now_ms: i64) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE edit_file SET state = 'cancelled', tier = NULL, step = NULL, at = ?2
         WHERE run = ?1 AND state IN ('queued', 'intent')",
        params![run, now_ms],
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub total: i64,
    pub done: i64,
    pub changed: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub skipped: i64,
    pub changed_since: i64,
    pub open: i64,
}

pub fn counts(conn: &Connection, run: &str) -> rusqlite::Result<Counts> {
    conn.query_row(
        "SELECT count(*),
                coalesce(sum(state = 'done'), 0),
                coalesce(sum(state = 'done' AND changed = 1), 0),
                coalesce(sum(state = 'failed'), 0),
                coalesce(sum(state = 'cancelled'), 0),
                coalesce(sum(state = 'skipped'), 0),
                coalesce(sum(error_kind = 'changed_since'), 0),
                coalesce(sum(state IN ('queued', 'intent')), 0)
         FROM edit_file WHERE run = ?1",
        [run],
        |row| {
            Ok(Counts {
                total: row.get(0)?,
                done: row.get(1)?,
                changed: row.get(2)?,
                failed: row.get(3)?,
                cancelled: row.get(4)?,
                skipped: row.get(5)?,
                changed_since: row.get(6)?,
                open: row.get(7)?,
            })
        },
    )
}

/// Which items a run view lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    Failed,
    Skipped,
    ChangedSince,
}

/// Up to [`LISTED`] items of `run` as the player lists them: `{id, title, path, message}`.
pub fn listed(conn: &Connection, run: &str, which: Listing) -> rusqlite::Result<Vec<Value>> {
    let filter = match which {
        Listing::Failed => "f.state = 'failed'",
        Listing::Skipped => "f.state = 'skipped'",
        Listing::ChangedSince => "f.error_kind = 'changed_since'",
    };
    let mut statement = conn.prepare(&format!(
        "SELECT f.song_id, s.title, f.rel_path, f.message
         FROM edit_file f LEFT JOIN song s ON s.sk = f.sk
         WHERE f.run = ?1 AND {filter} ORDER BY f.seq LIMIT {LISTED}"
    ))?;
    statement
        .query_map([run], |row| {
            let id: Option<String> = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            let path: Option<Vec<u8>> = row.get(2)?;
            let message: Option<String> = row.get(3)?;
            let mut entry = Map::new();
            if let Some(id) = id {
                entry.insert("id".into(), json!(id));
            }
            if let Some(title) = title.filter(|t| !t.is_empty()) {
                entry.insert("title".into(), json!(title));
            }
            if let Some(path) = path {
                entry.insert("path".into(), json!(String::from_utf8_lossy(&path)));
            }
            entry.insert("message".into(), json!(message.unwrap_or_default()));
            Ok(Value::Object(entry))
        })?
        .collect()
}

/// The ids a run moved or merged: `{kind, from, to}`.
pub fn moved_ids(conn: &Connection, run: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement =
        conn.prepare("SELECT kind, old_id, new_id FROM id_merge WHERE origin = ?1 ORDER BY seq LIMIT 1000")?;
    statement
        .query_map([run], |row| {
            Ok(json!({
                "kind": row.get::<_, String>(0)?,
                "from": row.get::<_, String>(1)?,
                "to": row.get::<_, String>(2)?,
            }))
        })?
        .collect()
}

/// The items of `target` an Undo puts back: done, changed, and not put back by an earlier Undo;
/// only `only` when given.
pub fn undo_targets(conn: &Connection, target: &str, only: Option<&[i64]>) -> rusqlite::Result<Vec<ItemRow>> {
    let only = only.map(|pks| Value::from(pks.to_vec()).to_string());
    let mut statement = conn.prepare(&format!(
        "SELECT {ITEM_COLUMNS} FROM edit_file f
         WHERE f.run = ?1 AND f.state = 'done' AND f.changed = 1
           AND coalesce(f.error_kind, '') <> 'purged'
           AND (?2 IS NULL OR f.pk IN (SELECT value FROM json_each(?2)))
           AND NOT EXISTS (SELECT 1 FROM edit_file u WHERE u.undo_of = f.pk AND u.state IN ('queued', 'intent')
                           OR (u.undo_of = f.pk AND u.state = 'done' AND u.changed = 1))
         ORDER BY f.seq"
    ))?;
    statement.query_map(params![target, only], item_row)?.collect()
}

/// A song row as the runs read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongNow {
    pub sk: i64,
    pub id: String,
    pub lib: i64,
    pub rel_path: Option<Vec<u8>>,
    pub last_rel_path: Vec<u8>,
    pub generation: i64,
    pub mtime_ns: i64,
    pub size: i64,
    pub missing: bool,
    pub missing_kind: Option<String>,
    pub read_error: bool,
}

impl SongNow {
    pub fn stamp(&self) -> String {
        stamp_of(self.generation, self.mtime_ns, self.size)
    }
}

/// The `stamp` a list row carries: it changes with every row write and every file change.
pub fn stamp_of(generation: i64, mtime_ns: i64, size: i64) -> String {
    format!("{generation}-{mtime_ns}-{size}")
}

/// The file size and time a stamp names.
pub fn stamp_file(stamp: &str) -> Option<(u64, i64)> {
    let mut parts = stamp.splitn(3, '-');
    let _generation = parts.next()?;
    let mtime_ns = parts.next()?.parse::<i64>().ok()?;
    let size = parts.next()?.parse::<u64>().ok()?;
    Some((size, mtime_ns))
}

pub fn song_now(conn: &Connection, sk: i64) -> rusqlite::Result<Option<SongNow>> {
    conn.query_row(
        "SELECT sk, id, lib, rel_path, last_rel_path, generation, mtime_ns, size, missing_since IS NOT NULL,
                missing_kind, read_error IS NOT NULL
         FROM song WHERE sk = ?1",
        [sk],
        |row| {
            Ok(SongNow {
                sk: row.get(0)?,
                id: row.get(1)?,
                lib: row.get(2)?,
                rel_path: row.get(3)?,
                last_rel_path: row.get(4)?,
                generation: row.get(5)?,
                mtime_ns: row.get(6)?,
                size: row.get(7)?,
                missing: row.get(8)?,
                missing_kind: row.get(9)?,
                read_error: row.get(10)?,
            })
        },
    )
    .optional()
}

/// Songs a remove run moved to the trash that are still there, by `pk` ascending, `after`
/// exclusive. A row with no song id or time (a pool file) answers an empty id and time 0.
pub fn trashed(conn: &Connection, after: Option<i64>, size: usize) -> rusqlite::Result<Vec<TrashedSong>> {
    let mut statement = conn.prepare(
        "SELECT f.pk, f.run, coalesce(f.song_id, ''), coalesce(s.title, ''), coalesce(s.artist, ''),
                coalesce(s.album, ''), coalesce(f.at, 0), r.started_by
         FROM edit_file f JOIN edit_run r ON r.run = f.run LEFT JOIN song s ON s.sk = f.sk
         WHERE r.kind = 'remove' AND f.state = 'done' AND f.changed = 1 AND f.trash_path IS NOT NULL
           AND coalesce(f.error_kind, '') <> 'purged' AND f.pk > ?1
           AND NOT EXISTS (SELECT 1 FROM edit_file u WHERE u.undo_of = f.pk AND u.state = 'done' AND u.changed = 1)
           AND NOT EXISTS (SELECT 1 FROM edit_file g WHERE g.undo_of = f.pk AND g.state = 'failed'
                             AND g.error_kind = 'not_in_trash')
         ORDER BY f.pk LIMIT ?2",
    )?;
    statement
        .query_map(params![after.unwrap_or(0), size as i64], |row| {
            Ok(TrashedSong {
                pk: row.get(0)?,
                run: row.get(1)?,
                song_id: row.get(2)?,
                title: row.get(3)?,
                artist: row.get(4)?,
                album: row.get(5)?,
                removed_at: row.get(6)?,
                removed_by: row.get(7)?,
            })
        })?
        .collect()
}

/// Songs a run could not finish because they changed outside Octo during the edit, by `pk`.
pub fn changed_outside(conn: &Connection) -> rusqlite::Result<Vec<FileSummary>> {
    let mut statement = conn.prepare(
        "SELECT f.run, f.pk, f.song_id, coalesce(s.title, ''), coalesce(s.artist, ''), coalesce(f.at, 0)
         FROM edit_file f LEFT JOIN song s ON s.sk = f.sk
         WHERE f.state = 'failed' AND f.error_kind = 'changed_outside' ORDER BY f.pk",
    )?;
    statement
        .query_map([], |row| {
            Ok(FileSummary {
                run_id: row.get(0)?,
                pk: row.get(1)?,
                song_id: row.get(2)?,
                title: row.get(3)?,
                artist: row.get(4)?,
                at: row.get(5)?,
            })
        })?
        .collect()
}

/// Runs that were working when Octo stopped, oldest first, with their counts.
pub fn interrupted(conn: &Connection) -> rusqlite::Result<Vec<RunSummary>> {
    let mut statement = conn.prepare(
        "SELECT r.run, r.label, r.started_by, r.created_at,
                (SELECT count(*) FROM edit_file f WHERE f.run = r.run AND f.state IN ('done', 'failed', 'skipped')),
                (SELECT count(*) FROM edit_file f WHERE f.run = r.run)
         FROM edit_run r WHERE r.state = 'interrupted' ORDER BY r.created_at, r.run",
    )?;
    statement
        .query_map([], |row| {
            Ok(RunSummary {
                run_id: row.get(0)?,
                label: row.get(1)?,
                started_by: row.get(2)?,
                created_at: row.get(3)?,
                done: row.get::<_, i64>(4)?.max(0) as u64,
                total: row.get::<_, i64>(5)?.max(0) as u64,
            })
        })?
        .collect()
}

/// The song ids a done remove run moved to the trash: each chosen song, including one that stood
/// for a Family pool file (its `pool` item carries the chosen song's id).
pub fn removed_song_ids(conn: &Connection, run: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT song_id FROM edit_file
         WHERE run = ?1 AND state = 'done' AND changed = 1 AND role IN ('song', 'pool') AND song_id IS NOT NULL
         ORDER BY seq",
    )?;
    statement.query_map([run], |row| row.get(0))?.collect()
}

/// After a purge: the trashed file is gone for good.
pub fn mark_purged(conn: &Connection, pk: i64, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE edit_file SET error_kind = 'purged', trash_path = NULL, at = ?2 WHERE pk = ?1",
        params![pk, now_ms],
    )?;
    Ok(())
}
