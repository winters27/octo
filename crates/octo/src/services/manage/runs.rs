//! Manage runs. Starting a change freezes it: one `edit_run` row and one `edit_file` row per file,
//! in one durable commit. The worker (`worker.rs`) then writes the files one at a time. Stop,
//! Put back (Undo), Finish and Keep act on those rows; a start-up after a stop turns a run that
//! was working into `interrupted` and settles each file that was mid-write from the file itself.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, SecondsFormat};
use octo_library::LibPath;
use octo_store::WriteOptions;
use parking_lot::Mutex;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::art;
use super::artist_images;
use super::catalog::{sort_keys, walk_keys};
use super::claims::Claims;
use super::edit_journal::EditJournal;
use super::errors::{ManageError, octo_code};
use super::io::{Also, Expanded, LiveIo, PlanSets, RunIo, Saved, SongAt, Waits, holds, pick_keys, to_value};
use super::ledger::{
    self, Counts, ItemEnd, ItemRow, Listing, NewItem, RunRow, error_kind, role, run_kind, run_state,
};
use super::paging::{ListCtx, bind_playlists, seed_of};
use super::pool_trash;
use super::remove;
use super::rules::{RuleUse, Rules, check_use};
use super::rules_sql::{CompileInput, ListKind, compile};
use super::run_store::{self, RunKind};
use super::selection::{Selection, Viewer, read_rules};
use super::service::{
    FileSummary, ManageClock, ManageParts, ManageService, RunSummary, TrashedSong, manage_admin,
};
use super::tag_write::{self, ALBUM_KEYS};
use super::worker::Pending;
use crate::services::accounts::Principal;
use crate::services::gate::gated_fs::{FileStat, Target};
use crate::services::gate::tag_commit::{TagCommitEnv, new_run_id};
use crate::services::library::own_library_api::LibraryStore;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::report::{Held, fs_stat};

/// A run of more than this many files is big: one big run works at a time.
pub const BIG_RUN: usize = 50;
/// A big run commits its door commits every this many files...
pub const BATCH_FILES: usize = 50;
/// ...or every this many milliseconds, whichever comes first.
pub const BATCH_MS: i64 = 250;
/// The most runs waiting to start.
pub const QUEUE_LIMIT: usize = 20;
/// How long a finished run shows in the recent runs list. Put back has no age limit: it needs only
/// what the run saved (the trashed files, the values before), which stays until Empty trash.
pub const KEEP_DAYS: i64 = 30;
/// How long finished `edit_run` rows and merge-picture backups are retained before pruning.
pub const RETENTION_DAYS: i64 = 90;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const PRUNE_INTERVAL_MS: i64 = DAY_MS;

/// The words of runs and their files.
pub mod words {
    pub const STAMP: &str = "This file changed since you opened it";
    pub const READ_ONLY: &str = "This library is read-only, so Octo can't change its files";
    pub const DIVERGED: &str = "This member's copy has changed; left as it is.";
    pub const POOL_FAILED: &str = "The shared file couldn't be changed, so this copy was left as it is.";
    pub const CHANGED_OUTSIDE: &str = "Changed outside Octo during an edit";
    pub const CHANGED_SINCE: &str = "Changed since this change, so Octo left it as it is.";
    pub const SHORTLY: &str = "Octo will show this change shortly";
    pub const MISSING: &str = "This song's file is missing.";
    pub const TRASHED: &str = "This song is in the library's trash.";
    pub const UNREADABLE: &str = "Octo can't read this song's file.";
    pub const NO_LIBRARY: &str = "This song's library is not open right now.";
    pub const NOT_READY: &str = "Octo's library is not open yet.";
    pub const NOT_SUPPORTED: &str = "Octo can't make this kind of change to this file.";
    pub const RUN_BUSY: &str = "That change is still running. Try again when it ends.";
    pub const QUEUE_FULL: &str = "Octo has too many changes waiting. Try again when one finishes.";
    pub const RUN_NOT_FOUND: &str = "That change was not found.";
    pub const SONG_NOT_FOUND: &str = "Song not found";
    pub const ALREADY_PUT_BACK: &str = "That change was already put back.";
    pub const NOTHING_TO_PUT_BACK: &str = "Nothing in that change can be put back.";
    pub const NOTHING_TO_FINISH: &str = "Nothing in that change is left to do.";
    pub const KEEP_ONLY_INTERRUPTED: &str = "Only a change that was interrupted can be kept as it is.";
    pub const SAVED_GONE: &str = "The saved copy is gone, so this can't be undone.";
    /// A put back of a merge whose artist pictures could not be moved back.
    pub const PICTURE_NOT_PUT_BACK: &str =
        "The songs are being put back, but the artist picture could not be.";
    /// A put-back item whose trashed file is no longer in the trash.
    pub const NOT_IN_TRASH: &str = SAVED_GONE;
    pub const PLACE_TAKEN: &str = "Another file is now at this song's place, so it was left in the trash.";
    pub const TRASH_TAKEN: &str = "Another file is already in the trash at this song's place.";
    pub const NO_SET: &str = "Choose at least one tag to change.";
    pub const SET_UNREADABLE: &str = "The changes could not be read.";
    pub const NOTHING_CHOSEN: &str = "Choose at least one song.";
    pub const SONGS_OR_ALBUMS: &str = "Choose songs or albums to change.";
    pub const STAGE_STARTED: &str = "That change was already started.";
    pub const NOT_ADMIN: &str = "Only an admin can change the library.";
    pub const ITEM_NUMBER: &str = "Each item must be a number.";
    pub const KEEP_NOT_FOUND: &str = "The copy to keep is no longer in the library.";
    pub const KEEP_IS_REMOVED: &str = "The copy to keep can't also go to the trash.";
    pub const LEAD_UNREADABLE: &str = "Octo can't read the album's tags from the song it joins onto.";
    pub const NOT_IN_APP_TRASH: &str = "That file is no longer in the trash.";
    pub const NO_FAMILY_TRASH: &str = "Family isn't on, so there is no shared trash.";
    pub const FAMILY_OFF: &str = "Family isn't on, so Octo can't move this shared song.";
    /// A run whose files left wait for Family's folder (`getManageRun(s)`' `waiting`).
    pub const WAITING_FAMILY: &str = "Waiting for Family to be turned back on.";
    /// A run whose files left wait for a folder whose disk is not reachable now.
    pub const WAITING_FOLDER: &str = "Waiting for its folder to be reachable again.";

    /// The words of a wait on a closed root.
    pub fn waiting(why: crate::services::manage::io::Waits) -> &'static str {
        match why {
            crate::services::manage::io::Waits::Family => WAITING_FAMILY,
            crate::services::manage::io::Waits::Folder => WAITING_FOLDER,
        }
    }

    /// The one line of a put back some of whose items had no saved copy left.
    pub fn not_put_back(count: i64) -> String {
        if count == 1 {
            return "1 could not be put back because its saved copy is gone.".to_string();
        }
        format!("{count} could not be put back because their saved copy is gone.")
    }

    /// A put back of a shared song whose members left the family.
    pub fn not_linked_back(count: usize) -> String {
        if count == 1 {
            return "Not linked back into 1 library that is gone.".to_string();
        }
        format!("Not linked back into {count} libraries that are gone.")
    }

    /// A put back of a shared song into members' libraries that are stopped now: the file is
    /// back in their folders and shows once each library starts.
    pub fn waiting_for_start(count: usize) -> String {
        if count == 1 {
            return "Will appear in 1 library once it starts.".to_string();
        }
        format!("Will appear in {count} libraries once they start.")
    }

    /// A put back some of whose songs wait for Family, which keeps their members' folders, to
    /// be turned on again. They are part of the run and go back then.
    pub fn waits_for_family(count: usize) -> String {
        if count == 1 {
            return "1 waits for Family to be turned back on.".to_string();
        }
        format!("{count} wait for Family to be turned back on.")
    }

    /// A put back some of whose songs wait for their folder (a disk that is not reachable now).
    /// They are part of the run and go back once it is.
    pub fn waits_for_folder(count: usize) -> String {
        if count == 1 {
            return "1 waits for its folder to be reachable again.".to_string();
        }
        format!("{count} wait for their folder to be reachable again.")
    }

    /// A put back of a shared song that one or more members' libraries refused.
    pub fn not_linked(count: usize) -> String {
        if count == 1 {
            return "Octo couldn't link this song back into 1 library.".to_string();
        }
        format!("Octo couldn't link this song back into {count} libraries.")
    }

    pub fn keep_label(count: usize) -> String {
        format!("Keep one copy, move {} to the trash", songs(count))
    }

    pub fn join_label(count: usize) -> String {
        format!("Join {} to one album", songs(count))
    }

    /// "1 song", "12 songs", "1,200 songs".
    pub fn songs(count: usize) -> String {
        if count == 1 {
            return "1 song".to_string();
        }
        let digits = count.to_string();
        let mut grouped = String::new();
        for (at, digit) in digits.chars().enumerate() {
            if at > 0 && (digits.len() - at).is_multiple_of(3) {
                grouped.push(',');
            }
            grouped.push(digit);
        }
        format!("{grouped} songs")
    }

    pub fn change_label(count: usize) -> String {
        format!("Change {}", songs(count))
    }

    pub fn remove_label(count: usize) -> String {
        format!("Move {} to the trash", songs(count))
    }

    pub fn put_back_label(count: usize) -> String {
        format!("Put back {}", songs(count))
    }
}

fn refuse(code: i32, octo: &'static str, words: &str) -> ManageError {
    ManageError::new(code, octo, words)
}

fn not_found() -> ManageError {
    refuse(70, octo_code::RUN_NOT_FOUND, words::RUN_NOT_FOUND)
}

fn busy() -> ManageError {
    refuse(10, octo_code::RUN_BUSY, words::RUN_BUSY)
}

fn not_ready() -> ManageError {
    refuse(0, octo_code::NOT_OCTO, words::NOT_READY)
}

/// `edit_run.kind` of a run kind.
pub fn kind_name(kind: RunKind) -> &'static str {
    match kind {
        RunKind::Edit => run_kind::EDIT,
        RunKind::Undo => run_kind::UNDO,
        RunKind::Remove => run_kind::REMOVE,
        RunKind::Cover => "cover",
        RunKind::ArtistImage => "artist_image",
        RunKind::Merge => run_kind::MERGE,
        RunKind::Split => run_kind::SPLIT,
        RunKind::Match => run_kind::MATCH,
        RunKind::App => run_kind::APP,
        RunKind::AppJoin => run_kind::APP_JOIN,
        RunKind::AppCover => run_kind::APP_COVER,
    }
}

/// The run kind of an `edit_run.kind` whose files are planned one by one.
pub fn kind_of(name: &str) -> Option<RunKind> {
    match name {
        run_kind::MERGE => Some(RunKind::Merge),
        run_kind::SPLIT => Some(RunKind::Split),
        run_kind::MATCH => Some(RunKind::Match),
        _ => None,
    }
}

fn role_name(role: &str) -> &'static str {
    match role {
        role::POOL => role::POOL,
        role::MEMBER_COPY => role::MEMBER_COPY,
        _ => role::SONG,
    }
}

fn target_name(target: &str) -> &'static str {
    if target == "pool" { "pool" } else { "library" }
}

/// A time in milliseconds as the player shows it.
pub fn iso(ms: Option<i64>) -> Option<String> {
    ms.and_then(DateTime::from_timestamp_millis)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// The engine's parts.
pub struct EngineParts {
    pub library: LibraryStore,
    pub io: Arc<dyn RunIo>,
    pub clock: Arc<dyn ManageClock>,
    pub data_dir: Option<PathBuf>,
    /// Ends every wait of every run when Octo stops.
    pub lifetime: CancellationToken,
}

impl EngineParts {
    pub fn live(parts: &ManageParts) -> EngineParts {
        let lifetime = CancellationToken::new();
        EngineParts {
            library: Arc::clone(&parts.library),
            io: Arc::new(LiveIo::new(parts, lifetime.clone())),
            clock: Arc::clone(&parts.clock),
            data_dir: Some(parts.data_dir.clone()),
            lifetime,
        }
    }
}

/// Runs waiting or working, in order.
#[derive(Default)]
pub(super) struct Queue {
    pub(super) small: VecDeque<String>,
    pub(super) big: VecDeque<String>,
    pub(super) big_now: Option<String>,
}

/// An item set aside because a root it needs is closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ParkedItem {
    pub(super) run: String,
    pub(super) target: Target,
    pub(super) why: Waits,
}

/// What waits on closed roots. Nothing here holds the worker: the worker skips these items and
/// runs, and the one watcher per root wakes them when the gate opens it again.
#[derive(Default)]
pub(super) struct Parked {
    /// Items whose last try found a root closed.
    pub(super) items: HashMap<i64, ParkedItem>,
    /// Runs all of whose files left wait, with the roots they wait on.
    pub(super) runs: HashMap<String, HashSet<Target>>,
    /// Roots one watcher task waits on now.
    pub(super) watching: HashSet<Target>,
}

pub struct RunEngine {
    pub(super) library: LibraryStore,
    pub(super) io: Arc<dyn RunIo>,
    pub(super) clock: Arc<dyn ManageClock>,
    pub(super) data_dir: Option<PathBuf>,
    pub(super) lifetime: CancellationToken,
    pub(super) claims: Claims,
    pub(super) queue: Mutex<Queue>,
    pub(super) stops: Mutex<HashMap<String, Arc<CancellationToken>>>,
    pub(super) pending: Mutex<Option<Pending>>,
    pub(super) unrecorded: Mutex<Vec<(i64, ItemEnd)>>,
    /// The item being written now.
    pub(super) current: Mutex<Option<i64>>,
    /// One step at a time: the worker's steps and an Undo's batch commit never overlap.
    pub(super) turn: tokio::sync::Mutex<()>,
    #[allow(
        clippy::disallowed_types,
        reason = "wakes the one worker task; same reviewed use as own_library/report.rs"
    )]
    pub(super) wake: tokio::sync::Notify,
    /// Items and runs waiting on closed roots (`worker.rs`).
    pub(super) parked: Mutex<Parked>,
    /// The engine itself, for the watcher tasks that wake it.
    pub(super) me: Weak<RunEngine>,
    pub(super) plan_sets: OnceLock<PlanSets>,
    last_prune_ms: AtomicI64,
    hooks: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

/// A change over songs, before its songs are read.
pub struct SongRun {
    /// The staged run id, when the selection was staged.
    pub run_id: Option<String>,
    pub kind: &'static str,
    pub label: String,
    pub by: String,
    /// `edit_run.set_json`: an edit's checked set, or a plan.
    pub set: Option<Value>,
    pub songs: Vec<String>,
    /// Song id to the stamp the admin saw.
    pub stamps: BTreeMap<String, String>,
    /// Whether a Family pool song becomes its pool file and the members' copies. A remove run
    /// takes the pool file alone: its item moves the members' copies itself (`pool_trash`).
    pub groups: bool,
}

/// A run as the merge, split and match actions and the app actions start it.
pub struct StartRun {
    pub kind: RunKind,
    pub label: String,
    pub by: String,
    pub run_id: Option<String>,
    pub set: Value,
    pub songs: Vec<String>,
    pub stamps: HashMap<String, String>,
}

/// Checks run again inside the write that freezes a run; a refusal leaves nothing written.
type Guard = Box<dyn FnOnce(&Connection) -> rusqlite::Result<Option<ManageError>> + Send>;

struct Freeze {
    run: Option<String>,
    kind: &'static str,
    label: String,
    by: String,
    target_run: Option<String>,
    set_json: Option<String>,
    items: Vec<NewItem>,
    also: Option<Also>,
    guard: Option<Guard>,
}

/// `getManageRun`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunView {
    pub run_id: String,
    pub kind: String,
    pub label: String,
    pub state: String,
    pub total: i64,
    pub done: i64,
    pub changed: i64,
    pub failed_count: i64,
    pub failed: Vec<Value>,
    pub cancelled_count: i64,
    pub skipped_count: i64,
    pub skipped: Vec<Value>,
    pub skipped_changed_since_count: i64,
    pub changed_since: Vec<Value>,
    pub undoable: bool,
    pub moved_ids: Vec<Value>,
    /// For a put back some of whose items had no saved copy left: one line with their count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// While every file the run has left waits on a closed root: why, in one line
    /// ([`words::WAITING_FAMILY`], [`words::WAITING_FOLDER`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// The answer to a put back: the new run, and the one line naming how many items could not be
/// put back because their saved copy is gone (None when every item could).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutBack {
    pub run: String,
    pub words: Option<String>,
}

/// One run in `getManageRuns`. (Needs attention's interrupted runs are the service's
/// `RunSummary`.)
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunListEntry {
    pub run_id: String,
    pub kind: String,
    pub label: String,
    pub total: i64,
    pub done: i64,
    pub started_by: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub state: String,
    /// As [`RunView::waiting`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// `getManageRuns`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunList {
    pub active: Option<RunListEntry>,
    pub queued: Vec<RunListEntry>,
    pub recent: Vec<RunListEntry>,
}

fn summary(row: &RunRow, counts: &Counts) -> RunListEntry {
    RunListEntry {
        run_id: row.run.clone(),
        kind: row.kind.clone(),
        label: row.label.clone(),
        total: counts.total,
        done: counts.total - counts.open,
        started_by: row.started_by.clone(),
        started_at: iso(row.started_at),
        finished_at: iso(row.finished_at),
        state: row.state.clone(),
        waiting: None,
    }
}

/// Whether a run can be put back now. Age plays no part: an item whose saved copy is gone fails
/// on its own with [`words::SAVED_GONE`], and the others are put back.
pub fn undoable(row: &RunRow, counts: &Counts) -> bool {
    row.ended() && row.kind != run_kind::UNDO && row.undone_by.is_none() && counts.changed > 0
}

/// How many items of `run` failed because their saved copy was gone.
fn saved_gone_count(conn: &Connection, run: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM edit_file WHERE run = ?1 AND state = 'failed' AND message = ?2",
        rusqlite::params![run, words::SAVED_GONE],
        |row| row.get(0),
    )
}

/// A chosen song's row.
struct SongFound {
    sk: i64,
    id: String,
    lib: i64,
    rel: Vec<u8>,
}

fn songs_by_id(conn: &Connection, ids: &[String]) -> rusqlite::Result<Vec<SongFound>> {
    let mut statement = conn.prepare(
        "SELECT sk, id, lib, coalesce(rel_path, last_rel_path) FROM song
         WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY lib, coalesce(rel_path, last_rel_path)",
    )?;
    let ids = Value::from(ids.to_vec()).to_string();
    statement
        .query_map([ids], |row| {
            Ok(SongFound {
                sk: row.get(0)?,
                id: row.get(1)?,
                lib: row.get(2)?,
                rel: row.get(3)?,
            })
        })?
        .collect()
}

fn present_songs_of_albums(conn: &Connection, albums: &[String]) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT id FROM song WHERE album_id IN (SELECT value FROM json_each(?1)) AND rel_path IS NOT NULL
         ORDER BY album_id, disc_number, track_number, rel_path",
    )?;
    let albums = Value::from(albums.to_vec()).to_string();
    statement.query_map([albums], |row| row.get(0))?.collect()
}

/// Whether item `pk` is a song still in its library's trash.
fn still_trashed(conn: &Connection, pk: i64) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT count(*) FROM edit_file f JOIN edit_run r ON r.run = f.run
         WHERE f.pk = ?1 AND r.kind = 'remove' AND f.state = 'done' AND f.changed = 1 AND f.trash_path IS NOT NULL
           AND coalesce(f.error_kind, '') <> 'purged'
           AND NOT EXISTS (SELECT 1 FROM edit_file u WHERE u.undo_of = f.pk AND u.state = 'done' AND u.changed = 1)",
        params![pk],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| count > 0)
}

/// How many of `pks` (each once) name a file a remove run moved to the trash that is no longer
/// there: emptied, or put back.
fn out_of_trash(conn: &Connection, pks: &[i64]) -> rusqlite::Result<u64> {
    let mut gone = 0;
    for &pk in pks {
        let moved: i64 = conn.query_row(
            "SELECT count(*) FROM edit_file f JOIN edit_run r ON r.run = f.run
             WHERE f.pk = ?1 AND r.kind = 'remove' AND f.state = 'done' AND f.changed = 1",
            params![pk],
            |row| row.get(0),
        )?;
        if moved > 0 && !still_trashed(conn, pk)? {
            gone += 1;
        }
    }
    Ok(gone)
}

/// Finish's checks and changes, in one write: a stopped or interrupted run that was not put back
/// queues the files it did not reach. Answers how many are queued and whether the run is big.
pub(super) fn finish_rows(
    conn: &Connection,
    run: &str,
    now_ms: i64,
) -> rusqlite::Result<Result<(i64, bool), ManageError>> {
    let Some(row) = ledger::run(conn, run)? else {
        return Ok(Err(not_found()));
    };
    match row.state.as_str() {
        run_state::INTERRUPTED | run_state::CANCELLED => {}
        run_state::QUEUED | run_state::RUNNING => return Ok(Err(busy())),
        _ => return Ok(Err(refuse(10, octo_code::RUN_BUSY, words::NOTHING_TO_FINISH))),
    }
    if row.undone_by.is_some() {
        return Ok(Err(refuse(10, octo_code::RUN_BUSY, words::ALREADY_PUT_BACK)));
    }
    let queued = ledger::requeue(conn, run, now_ms)?;
    ledger::set_stop(conn, run, false)?;
    let state = if queued > 0 {
        run_state::QUEUED
    } else {
        run_state::DONE
    };
    ledger::set_run_state(conn, run, state, now_ms)?;
    Ok(Ok((queued, row.big)))
}

/// Keep's checks and changes, in one write: an interrupted run's open items end `cancelled` and
/// the run is `partial`. Answers false for a run already kept.
pub(super) fn keep_rows(
    conn: &Connection,
    run: &str,
    now_ms: i64,
) -> rusqlite::Result<Result<bool, ManageError>> {
    let Some(row) = ledger::run(conn, run)? else {
        return Ok(Err(not_found()));
    };
    match row.state.as_str() {
        run_state::PARTIAL => return Ok(Ok(false)),
        run_state::INTERRUPTED => {}
        run_state::QUEUED | run_state::RUNNING => return Ok(Err(busy())),
        _ => return Ok(Err(refuse(10, octo_code::RUN_BUSY, words::KEEP_ONLY_INTERRUPTED))),
    }
    ledger::keep(conn, run, now_ms)?;
    ledger::set_run_state(conn, run, run_state::PARTIAL, now_ms)?;
    Ok(Ok(true))
}

/// A put back's checks again, inside the write that freezes it: the target run still ended, a
/// whole put back still the first, and each of `pks` still waiting to be put back (no other put
/// back took it since it was read). Answers the refusal, if any.
pub(super) fn undo_guard(
    conn: &Connection,
    target: &str,
    whole: bool,
    pks: &[i64],
) -> rusqlite::Result<Option<ManageError>> {
    let Some(row) = ledger::run(conn, target)? else {
        return Ok(Some(not_found()));
    };
    if !row.ended() {
        return Ok(Some(busy()));
    }
    if whole && row.undone_by.is_some() {
        return Ok(Some(refuse(10, octo_code::RUN_BUSY, words::ALREADY_PUT_BACK)));
    }
    let waiting: HashSet<i64> = ledger::undo_targets(conn, target, Some(pks))?
        .into_iter()
        .map(|item| item.pk)
        .collect();
    if pks.iter().any(|pk| !waiting.contains(pk)) {
        return Ok(Some(refuse(10, octo_code::RUN_BUSY, words::NOTHING_TO_PUT_BACK)));
    }
    Ok(None)
}

impl RunEngine {
    #[allow(
        clippy::disallowed_types,
        reason = "builds the worker's Notify; same reviewed use as own_library/report.rs"
    )]
    pub fn new(parts: EngineParts) -> Arc<RunEngine> {
        Arc::new_cyclic(|me| RunEngine {
            me: me.clone(),
            parked: Mutex::new(Parked::default()),
            library: parts.library,
            io: parts.io,
            clock: parts.clock,
            data_dir: parts.data_dir,
            lifetime: parts.lifetime,
            claims: Claims::default(),
            queue: Mutex::new(Queue::default()),
            stops: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            unrecorded: Mutex::new(Vec::new()),
            current: Mutex::new(None),
            turn: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            plan_sets: OnceLock::new(),
            last_prune_ms: AtomicI64::new(i64::MIN),
            hooks: Mutex::new(Vec::new()),
        })
    }

    /// How merge, split and match runs work out each file's `set`. Only the first call counts.
    pub fn set_plan_sets(&self, sets: PlanSets) {
        let _ = self.plan_sets.set(sets);
    }

    /// `hook` runs after any run changes state or any batch commits.
    pub fn on_change(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.hooks.lock().push(hook);
    }

    pub(super) fn changed(&self) {
        let hooks = self.hooks.lock().clone();
        for hook in hooks {
            hook();
        }
    }

    /// The shared stop handle of `run`, allowing identity-checked removal when a turn ends.
    pub(super) fn stop_handle(&self, run: &str) -> Arc<CancellationToken> {
        Arc::clone(
            self.stops
                .lock()
                .entry(run.to_string())
                .or_insert_with(|| Arc::new(self.lifetime.child_token())),
        )
    }

    /// Number of per-run stop tokens currently tracked in memory.
    pub fn stops_len(&self) -> usize {
        self.stops.lock().len()
    }

    /// The stop of `run`: a child of Octo's lifetime, so a shutdown ends its waits too.
    pub fn stop_token(&self, run: &str) -> CancellationToken {
        (*self.stop_handle(run)).clone()
    }

    /// Removes `run`'s stop token only when the stored entry matches `token` by identity,
    /// preserving any fresh token installed by a concurrent Finish.
    pub(super) fn remove_stop_if(&self, run: &str, token: &Arc<CancellationToken>) {
        let mut stops = self.stops.lock();
        if stops.get(run).is_some_and(|current| Arc::ptr_eq(current, token)) {
            stops.remove(run);
        }
    }

    /// Prunes expired finished runs (`edit_run` / `edit_file`), saved cover backups, expired
    /// `merge-picture/` folders, and empty `<data>/edit-runs/<run>/` directories at most once
    /// every 24 hours.
    pub async fn prune_if_due(&self) -> usize {
        let now_ms = self.clock.now_ms();
        let last = self.last_prune_ms.load(Ordering::Relaxed);
        if last != i64::MIN && now_ms.saturating_sub(last) < PRUNE_INTERVAL_MS {
            return 0;
        }
        let cutoff_ms = now_ms.saturating_sub(RETENTION_DAYS * DAY_MS);
        let Ok((purged, open)) = self
            .write(move |conn| {
                let purged = run_store::purge_older_than_ids(conn, cutoff_ms)?;
                let open: HashSet<String> = run_store::open_runs(conn)?
                    .into_iter()
                    .map(|row| row.run)
                    .collect();
                Ok((purged, open))
            })
            .await
        else {
            return 0;
        };
        self.last_prune_ms.store(now_ms, Ordering::Relaxed);
        let purged_count = purged.len();
        if let Some(data) = self.data_dir.clone() {
            let now_sys = u64::try_from(now_ms)
                .map(|ms| UNIX_EPOCH + Duration::from_millis(ms))
                .unwrap_or_else(|_| SystemTime::now());
            let _ = tokio::task::spawn_blocking(move || {
                art::prune_saved(&data, now_sys);
                artist_images::prune_merge_pictures(&data, &purged, &open, now_sys, RETENTION_DAYS as u64);
            })
            .await;
        }
        purged_count
    }

    pub(super) fn enqueue(&self, run: &str, big: bool) {
        {
            let mut queue = self.queue.lock();
            let known = queue
                .small
                .iter()
                .chain(queue.big.iter())
                .any(|queued| queued == run)
                || queue.big_now.as_deref() == Some(run);
            if !known {
                if big {
                    queue.big.push_back(run.to_string());
                } else {
                    queue.small.push_back(run.to_string());
                }
            }
        }
        self.wake.notify_one();
    }

    pub(super) fn drop_run(&self, run: &str) {
        {
            let mut queue = self.queue.lock();
            queue.small.retain(|queued| queued != run);
            queue.big.retain(|queued| queued != run);
            if queue.big_now.as_deref() == Some(run) {
                queue.big_now = None;
            }
        }
        self.stops.lock().remove(run);
        self.unpark_run(run);
    }

    /// Forgets what of `run` waits on a closed root.
    pub(super) fn unpark_run(&self, run: &str) {
        let mut parked = self.parked.lock();
        parked.runs.remove(run);
        parked.items.retain(|_, item| item.run != run);
    }

    /// The gate opened `target` again: every item and run that waited on it is tried again, and
    /// the worker wakes.
    pub fn wake_target(&self, target: Target) {
        {
            let mut parked = self.parked.lock();
            parked.items.retain(|_, item| item.target != target);
            parked.runs.retain(|_, waits| !waits.contains(&target));
            parked.watching.remove(&target);
        }
        self.changed();
        self.wake.notify_one();
    }

    /// Why `run` waits, in the words `getManageRun(s)` show: None while it works or is queued.
    pub fn waiting_words(&self, run: &str) -> Option<String> {
        let parked = self.parked.lock();
        parked.runs.get(run)?;
        let family = parked
            .items
            .values()
            .any(|item| item.run == run && item.why == Waits::Family);
        Some(words::waiting(if family { Waits::Family } else { Waits::Folder }).to_string())
    }

    pub(super) async fn read<T, F>(&self, work: F) -> Result<T, ManageError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let store = (self.library)().ok_or_else(not_ready)?;
        store
            .read(work)
            .await
            .map_err(|error| refuse(0, octo_code::NOT_OCTO, &error.to_string()))
    }

    /// A durable write.
    pub(super) async fn write<T, F>(&self, work: F) -> Result<T, ManageError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let store = (self.library)().ok_or_else(not_ready)?;
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                let conn: &Connection = ctx;
                Ok(work(conn)?)
            })
            .await
            .map_err(|error| refuse(0, octo_code::NOT_OCTO, &error.to_string()))
    }

    /// A staged run id already started: by `by`, its id; by someone else, refused.
    pub async fn existing(&self, run: &str, by: &str) -> Result<Option<String>, ManageError> {
        let wanted = run.to_string();
        match self.read(move |conn| ledger::run(conn, &wanted)).await? {
            None => Ok(None),
            Some(row) if row.started_by == by => Ok(Some(row.run)),
            Some(_) => Err(refuse(10, octo_code::STAGE_STARTED, words::STAGE_STARTED)),
        }
    }

    /// Freezes a change over `start.songs`.
    pub async fn start_songs(&self, start: SongRun) -> Result<String, ManageError> {
        if start.songs.is_empty() {
            return Err(refuse(10, octo_code::BAD_PARAM, words::NOTHING_CHOSEN));
        }
        let ids = start.songs.clone();
        let found = self.read(move |conn| songs_by_id(conn, &ids)).await?;
        if found.is_empty() {
            return Err(refuse(70, octo_code::NOT_FOUND, words::SONG_NOT_FOUND));
        }
        let songs: Vec<SongAt> = found
            .into_iter()
            .map(|song| {
                let rel = LibPath::from_bytes(song.rel);
                let abs = self
                    .io
                    .root_of(song.lib)
                    .map_or_else(PathBuf::new, |root| remove::abs_of(&root, &rel));
                SongAt {
                    sk: song.sk,
                    id: song.id,
                    lib: song.lib,
                    rel,
                    abs,
                }
            })
            .collect();
        let expanded = if start.groups {
            self.io.expand(songs, true).await
        } else {
            songs.into_iter().map(Expanded::Song).collect()
        };
        let mut items = Vec::new();
        let mut pools: HashSet<PathBuf> = HashSet::new();
        for expanded in expanded {
            match expanded {
                Expanded::Song(song) => items.push(NewItem {
                    role: role::SONG,
                    sk: Some(song.sk),
                    stamp: start.stamps.get(&song.id).cloned(),
                    song_id: Some(song.id),
                    lib: Some(song.lib),
                    rel_path: Some(song.rel.into_bytes()),
                    target: "library",
                    ..NewItem::default()
                }),
                Expanded::Group { song, group } => {
                    if !pools.insert(group.pool.clone()) {
                        continue;
                    }
                    let at = items.len();
                    items.push(NewItem {
                        role: role::POOL,
                        sk: Some(song.sk),
                        stamp: start.stamps.get(&song.id).cloned(),
                        song_id: Some(song.id),
                        lib: Some(song.lib),
                        rel_path: Some(group.pool.as_os_str().as_encoded_bytes().to_vec()),
                        target: "pool",
                        ..NewItem::default()
                    });
                    if start.kind == run_kind::REMOVE {
                        continue;
                    }
                    for copy in group.copies {
                        items.push(NewItem {
                            role: role::MEMBER_COPY,
                            rel_path: Some(copy.as_os_str().as_encoded_bytes().to_vec()),
                            target: "library",
                            group: Some(at),
                            ..NewItem::default()
                        });
                    }
                }
            }
        }
        self.freeze(Freeze {
            run: start.run_id,
            kind: start.kind,
            label: start.label,
            by: start.by,
            target_run: None,
            set_json: start.set.map(|set| set.to_string()),
            items,
            also: None,
            guard: None,
        })
        .await
    }

    async fn freeze(&self, freeze: Freeze) -> Result<String, ManageError> {
        if freeze.items.is_empty() {
            return Err(refuse(10, octo_code::BAD_PARAM, words::NOTHING_CHOSEN));
        }
        let run = freeze.run.unwrap_or_else(new_run_id);
        let big = freeze.items.len() > BIG_RUN;
        let row = RunRow {
            run: run.clone(),
            kind: freeze.kind.to_string(),
            state: run_state::QUEUED.to_string(),
            label: freeze.label,
            started_by: freeze.by,
            target_run: freeze.target_run,
            set_json: freeze.set_json,
            total: freeze.items.len() as i64,
            big,
            stop: false,
            created_at: self.clock.now_ms(),
            started_at: None,
            finished_at: None,
            undone_by: None,
        };
        let (items, also, guard) = (freeze.items, freeze.also, freeze.guard);
        let fresh = self
            .write(move |conn| {
                if let Some(found) = ledger::run(conn, &row.run)? {
                    return Ok(if found.started_by == row.started_by {
                        Ok(false)
                    } else {
                        Err(refuse(10, octo_code::STAGE_STARTED, words::STAGE_STARTED))
                    });
                }
                if let Some(guard) = guard
                    && let Some(refused) = guard(conn)?
                {
                    return Ok(Err(refused));
                }
                let waiting: i64 = conn.query_row(
                    "SELECT count(*) FROM edit_run WHERE state = 'queued'",
                    [],
                    |found| found.get(0),
                )?;
                if usize::try_from(waiting).unwrap_or(usize::MAX) >= QUEUE_LIMIT {
                    return Ok(Err(refuse(10, octo_code::RUN_BUSY, words::QUEUE_FULL)));
                }
                ledger::insert_run(conn, &row, &items)?;
                if let Some(also) = also {
                    also(conn)?;
                }
                Ok(Ok(true))
            })
            .await??;
        if fresh {
            self.enqueue(&run, big);
            self.changed();
        }
        Ok(run)
    }

    /// Stop: the file being written finishes, every file not reached yet is left unchanged.
    /// Answers how many files the run left unchanged. A run that already ended answers its count
    /// and stays as it is.
    ///
    /// The run's stop fires first, so a write about to start is never begun and the one in flight
    /// ends its waits. Then the worker's turn is taken: the file being written ends and the run's
    /// open batch commits before the run is marked stopped, so its counts and Put back see every
    /// file it wrote.
    pub async fn cancel(&self, run: &str) -> Result<i64, ManageError> {
        self.stop_token(run).cancel();
        // A run set aside on a closed root holds nothing: its items are only skipped, so the turn
        // comes at once. The run leaves the parked set under the turn, so a step that sets one of
        // its items aside has already ended and none is set aside after.
        let turn = self.turn.lock().await;
        self.unpark_run(run);
        self.flush_run(run).await;
        let (wanted, now) = (run.to_string(), self.clock.now_ms());
        let stopped = self
            .write(move |conn| {
                let Some(row) = ledger::run(conn, &wanted)? else {
                    return Ok(None);
                };
                let stopping = !row.ended();
                let was_interrupted = row.state == run_state::INTERRUPTED;
                if stopping {
                    ledger::set_stop(conn, &wanted, true)?;
                    ledger::cancel_remaining(conn, &wanted, None, now)?;
                    ledger::set_run_state(conn, &wanted, run_state::CANCELLED, now)?;
                }
                Ok(Some((
                    ledger::counts(conn, &wanted)?.cancelled,
                    stopping,
                    was_interrupted,
                )))
            })
            .await;
        drop(turn);
        let found = match stopped {
            Ok(found) => found,
            Err(error) => {
                self.stops.lock().remove(run);
                return Err(error);
            }
        };
        let Some((unchanged, stopping, was_interrupted)) = found else {
            self.stops.lock().remove(run);
            return Err(not_found());
        };
        if !stopping || was_interrupted {
            self.stops.lock().remove(run);
        }
        self.settle_kept(run).await;
        self.changed();
        self.wake.notify_one();
        Ok(unchanged)
    }

    /// Finish: a stopped or interrupted run writes the files it did not reach. It takes the
    /// worker's turn, and its checks and changes are one write, so it never overlaps a file being
    /// written, a Stop, a Keep or another Finish of the run.
    pub async fn finish(&self, run: &str) -> Result<(), ManageError> {
        let _turn = self.turn.lock().await;
        let (wanted, now) = (run.to_string(), self.clock.now_ms());
        let (queued, big) = self.write(move |conn| finish_rows(conn, &wanted, now)).await??;
        self.stops.lock().remove(run);
        if queued > 0 {
            self.enqueue(run, big);
        }
        self.changed();
        Ok(())
    }

    /// Keep: an interrupted run stays as it is; the files it did not reach are left unchanged.
    /// Its checks and changes are one write, so a Finish or a put back between them cannot be
    /// undone by it.
    pub async fn keep(&self, run: &str) -> Result<(), ManageError> {
        let (wanted, now) = (run.to_string(), self.clock.now_ms());
        let kept = self.write(move |conn| keep_rows(conn, &wanted, now)).await??;
        if !kept {
            return Ok(());
        }
        self.settle_kept(run).await;
        self.changed();
        Ok(())
    }

    /// Put back (Undo) `target`, or only its items `only`: a new `undo` run whose files go back
    /// to their values before the change, or back from the trash. An interrupted run's files not
    /// reached stay as they are.
    pub async fn undo(&self, target: &str, only: Option<Vec<i64>>, by: &str) -> Result<String, ManageError> {
        self.undo_counted(target, only, by)
            .await
            .map(|put_back| put_back.run)
    }

    /// [`RunEngine::undo`], answering also how many items could not be put back because their
    /// saved copy (the trashed file) is gone. Those items are part of the new run, already
    /// failed with [`words::SAVED_GONE`]; when every item's saved copy is gone, nothing starts and
    /// the answer is the `saved_gone` refusal. Items whose folder is closed now (Family off, a disk
    /// not reachable) are queued as usual and the answer counts them by why they wait.
    pub async fn undo_counted(
        &self,
        target: &str,
        only: Option<Vec<i64>>,
        by: &str,
    ) -> Result<PutBack, ManageError> {
        // Every file the target wrote is recorded before its items are read.
        {
            let _turn = self.turn.lock().await;
            self.flush().await;
        }
        let wanted = target.to_string();
        let row = self
            .read(move |conn| ledger::run(conn, &wanted))
            .await?
            .ok_or_else(not_found)?;
        if !row.ended() {
            return Err(busy());
        }
        if row.kind == run_kind::UNDO {
            return Err(refuse(10, octo_code::RUN_BUSY, words::NOTHING_TO_PUT_BACK));
        }
        // A whole run is put back once; a file left as it was then is put back by naming it.
        if only.is_none() && row.undone_by.is_some() {
            return Err(refuse(10, octo_code::RUN_BUSY, words::ALREADY_PUT_BACK));
        }
        let (wanted, picked) = (target.to_string(), only.clone());
        let targets: Vec<ItemRow> = self
            .read(move |conn| ledger::undo_targets(conn, &wanted, picked.as_deref()))
            .await?;
        if targets.is_empty() {
            return Err(refuse(10, octo_code::RUN_BUSY, words::NOTHING_TO_PUT_BACK));
        }
        // A song a remove run trashed comes back only from the trash: one no longer there has no
        // saved copy. A shared pool file is looked for by its own put back. One whose folder is
        // closed now is queued and waits in the worker; the answer says why, right away.
        let mut gone: Vec<i64> = Vec::new();
        let (mut wait_family, mut wait_folder) = (0usize, 0usize);
        if row.kind == run_kind::REMOVE {
            for item in &targets {
                if let (Some(lib), Some(trash), false) =
                    (item.lib, item.trash_path.clone(), item.role == role::POOL)
                {
                    match self.io.in_trash(lib, LibPath::from_bytes(trash)).await {
                        Saved::There => {}
                        Saved::Gone => gone.push(item.pk),
                        Saved::WaitsForFamily => wait_family += 1,
                        Saved::WaitsForFolder => wait_folder += 1,
                    }
                }
            }
            if gone.len() == targets.len() {
                return Err(refuse(70, octo_code::SAVED_GONE, words::SAVED_GONE));
            }
        }
        // A copy follows its pool file's put-back item when the pool file is put back too, else
        // the pool file's item in the target run.
        let at: HashMap<i64, usize> = targets
            .iter()
            .enumerate()
            .map(|(index, item)| (item.pk, index))
            .collect();
        let items: Vec<NewItem> = targets
            .iter()
            .map(|item| NewItem {
                role: role_name(&item.role),
                sk: item.sk,
                song_id: item.song_id.clone(),
                lib: item.lib,
                rel_path: item.rel_path.clone(),
                target: target_name(&item.target),
                group: item.group_item.and_then(|pool| at.get(&pool).copied()),
                group_pk: item.group_item.filter(|pool| !at.contains_key(pool)),
                stamp: None,
                undo_of: Some(item.pk),
            })
            .collect();
        let run = new_run_id();
        let whole = only.is_none();
        let (target_run, undo_run, now) = (target.to_string(), run.clone(), self.clock.now_ms());
        let gone_count = gone.len() as i64;
        let gone_json = Value::from(gone).to_string();
        let (guarded, frozen_pks): (String, Vec<i64>) =
            (target.to_string(), targets.iter().map(|item| item.pk).collect());
        let guard: Guard = Box::new(move |conn: &Connection| undo_guard(conn, &guarded, whole, &frozen_pks));
        let also: Also = Box::new(move |conn: &Connection| {
            if whole {
                ledger::set_undone_by(conn, &target_run, &undo_run)?;
            }
            // Only a whole put back ends an interrupted run: putting back named files leaves the
            // rest of it for Finish or Keep. The state is read in this write, after the checks.
            let interrupted =
                ledger::run(conn, &target_run)?.is_some_and(|row| row.state == run_state::INTERRUPTED);
            if whole && interrupted {
                ledger::keep(conn, &target_run, now)?;
                ledger::set_run_state(conn, &target_run, run_state::CANCELLED, now)?;
            }
            conn.execute(
                "UPDATE edit_file SET state = 'failed', message = ?2, error_kind = ?3, at = ?4
                 WHERE run = ?1 AND undo_of IN (SELECT value FROM json_each(?5))",
                params![
                    undo_run,
                    words::SAVED_GONE,
                    error_kind::NOT_IN_TRASH,
                    now,
                    gone_json
                ],
            )?;
            Ok(())
        });
        let run = self
            .freeze(Freeze {
                run: Some(run),
                kind: run_kind::UNDO,
                label: words::put_back_label(targets.len()),
                by: by.to_string(),
                target_run: Some(target.to_string()),
                set_json: None,
                items,
                also: Some(also),
                guard: Some(guard),
            })
            .await?;
        // What the run did outside its files (a merge's artist pictures) goes back with a whole
        // put back; a put back of named files leaves it.
        let outside = if whole {
            self.io.run_undone(target, &row.kind).await
        } else {
            None
        };
        let mut said: Vec<String> = Vec::new();
        if gone_count > 0 {
            said.push(words::not_put_back(gone_count));
        }
        if wait_family > 0 {
            said.push(words::waits_for_family(wait_family));
        }
        if wait_folder > 0 {
            said.push(words::waits_for_folder(wait_folder));
        }
        said.extend(outside);
        Ok(PutBack {
            run,
            words: (!said.is_empty()).then(|| said.join(" ")),
        })
    }

    pub async fn view(&self, run: &str) -> Result<RunView, ManageError> {
        let wanted = run.to_string();
        let found = self
            .read(move |conn| {
                let Some(row) = ledger::run(conn, &wanted)? else {
                    return Ok(None);
                };
                let counts = ledger::counts(conn, &wanted)?;
                let failed = ledger::listed(conn, &wanted, Listing::Failed)?;
                let skipped = ledger::listed(conn, &wanted, Listing::Skipped)?;
                let since = ledger::listed(conn, &wanted, Listing::ChangedSince)?;
                let moved = ledger::moved_ids(conn, &wanted)?;
                let gone = saved_gone_count(conn, &wanted)?;
                Ok(Some((row, counts, failed, skipped, since, moved, gone)))
            })
            .await?;
        let (row, counts, failed, skipped, changed_since, moved_ids, gone) = found.ok_or_else(not_found)?;
        Ok(RunView {
            waiting: self.waiting_words(&row.run),
            undoable: undoable(&row, &counts),
            note: (row.kind == run_kind::UNDO && gone > 0).then(|| words::not_put_back(gone)),
            run_id: row.run,
            kind: row.kind,
            label: row.label,
            state: row.state,
            total: counts.total,
            done: counts.total - counts.open,
            changed: counts.changed,
            failed_count: counts.failed,
            failed,
            cancelled_count: counts.cancelled,
            skipped_count: counts.skipped,
            skipped,
            skipped_changed_since_count: counts.changed_since,
            changed_since,
            moved_ids,
        })
    }

    pub async fn list(&self) -> Result<RunList, ManageError> {
        let since = self.clock.now_ms() - KEEP_DAYS * DAY_MS;
        let (running, queued, recent) = self
            .read(move |conn| {
                let with_counts = |rows: Vec<RunRow>| -> rusqlite::Result<Vec<RunListEntry>> {
                    rows.iter()
                        .map(|row| ledger::counts(conn, &row.run).map(|counts| summary(row, &counts)))
                        .collect()
                };
                Ok((
                    with_counts(ledger::runs_in(conn, &[run_state::RUNNING])?)?,
                    with_counts(ledger::runs_in(conn, &[run_state::QUEUED])?)?,
                    with_counts(ledger::recent(conn, since)?)?,
                ))
            })
            .await?;
        // More than one run can be running while one waits on a closed root: the one working now
        // is `active`, and a run that waits leads the queued ones, its `waiting` line saying why.
        let mut running: Vec<RunListEntry> = running
            .into_iter()
            .map(|entry| RunListEntry {
                waiting: self.waiting_words(&entry.run_id),
                ..entry
            })
            .collect();
        let lead = running
            .iter()
            .position(|entry| entry.waiting.is_none())
            .unwrap_or(0);
        let active = (!running.is_empty()).then(|| running.remove(lead));
        running.extend(queued);
        Ok(RunList {
            active,
            queued: running,
            recent,
        })
    }

    /// Start-up: a run that was working becomes `interrupted`; each file that was mid-write is
    /// settled from the file itself, after the tag funnel finished it or put its backup back: a
    /// file that still holds its values before goes back to the queue, one that does not is
    /// `done`, one that cannot be read fails as changed outside. Queued runs wait again.
    pub async fn recover_at_start(&self) {
        let now = self.clock.now_ms();
        let interrupted = self
            .write(move |conn| {
                for row in ledger::runs_in(conn, &[run_state::RUNNING])? {
                    ledger::set_run_state(conn, &row.run, run_state::INTERRUPTED, now)?;
                }
                Ok(())
            })
            .await;
        if let Err(error) = interrupted {
            tracing::warn!("Octo could not mark interrupted changes: {}", error.message);
        }
        self.io.recover().await;
        let intents = self.read(ledger::intent_items).await.unwrap_or_default();
        for item in intents {
            self.settle_intent(item).await;
        }
        let queued = self
            .read(|conn| ledger::runs_in(conn, &[run_state::QUEUED]))
            .await
            .unwrap_or_default();
        for row in queued {
            self.enqueue(&row.run, row.big);
        }
        self.changed();
    }

    async fn settle_intent(&self, item: ItemRow) {
        let before = item.before_map();
        let place = self.place_of(&item);
        let outside = || ItemEnd::Failed {
            message: words::CHANGED_OUTSIDE.to_string(),
            error_kind: error_kind::CHANGED_OUTSIDE,
        };
        let end = match &place {
            None => outside(),
            Some((abs, _)) => match self.io.read_now(abs.clone()).await {
                // Its folder is closed (or Octo is stopping): the item keeps its record for the
                // next start, never read as changed outside.
                Err(message) if message == words::NOT_READY => {
                    tracing::warn!(
                        "Octo left edit item {} for the next start: its folder is not open",
                        item.pk
                    );
                    return;
                }
                Err(_) => outside(),
                Ok(now) if holds(&now, &before) => ItemEnd::Queued,
                Ok(now) => ItemEnd::Done {
                    changed: true,
                    before: None,
                    after: Some(to_value(&pick_keys(&now, before.keys()))),
                    message: None,
                    error_kind: None,
                    trash_path: None,
                },
            },
        };
        let (pk, now) = (item.pk, self.clock.now_ms());
        // A written library song's row takes the file under the run's origin, with its item.
        if let (ItemEnd::Done { .. }, Some((_, Some(place)))) = (&end, &place) {
            let held = vec![Held {
                lib: place.lib,
                rel: place.rel.clone(),
                before: fs_stat(&FileStat::from_metadata(None)),
            }];
            let closing = end.clone();
            let also: Also = Box::new(move |conn: &Connection| {
                ledger::finish_item(conn, pk, &closing, now)?;
                EditJournal::finish_in(conn, pk)
            });
            if self
                .io
                .commit_batch(place.lib, held, Origin::run(&item.run), also)
                .await
                .is_ok()
            {
                return;
            }
        }
        let settled = self
            .write(move |conn| {
                ledger::finish_item(conn, pk, &end, now)?;
                EditJournal::finish_in(conn, pk)
            })
            .await;
        if let Err(error) = settled {
            tracing::warn!("Octo could not settle edit item {pk}: {}", error.message);
        }
    }

    /// Deletes trashed songs for good. Items no longer in the trash are passed. Answers how many
    /// of the requested items are out of the trash once the work is over, read from the rows as
    /// they end, so a repeat of the same request (or work the gate ran twice) answers the same
    /// count as the first.
    pub async fn purge(&self, items: &[i64]) -> Result<u64, ManageError> {
        let mut seen = HashSet::new();
        let wanted: Vec<i64> = items.iter().copied().filter(|pk| seen.insert(*pk)).collect();
        for &pk in &wanted {
            let found = self
                .read(move |conn| Ok((ledger::item(conn, pk)?, still_trashed(conn, pk)?)))
                .await?;
            let (Some(item), true) = found else {
                continue;
            };
            let deleted = if item.role == role::POOL {
                match pool_trash::removed_of(&item.before_map()) {
                    Some(removed) => self.io.purge_pool(removed).await,
                    None => continue,
                }
            } else {
                let (Some((_, Some(place))), Some(trash)) = (self.place_of(&item), item.trash_path.clone())
                else {
                    continue;
                };
                self.io
                    .purge(place, LibPath::from_bytes(trash), item.song_id.clone())
                    .await
            };
            if deleted.is_err() {
                continue;
            }
            let now = self.clock.now_ms();
            self.write(move |conn| ledger::mark_purged(conn, pk, now)).await?;
        }
        self.changed();
        self.read(move |conn| out_of_trash(conn, &wanted)).await
    }

    /// Whether song `id` is in the library with its file in place.
    pub async fn song_present(&self, id: &str) -> Result<bool, ManageError> {
        let wanted = id.to_string();
        self.read(move |conn| {
            conn.query_row(
                "SELECT count(*) FROM song WHERE id = ?1 AND rel_path IS NOT NULL AND missing_since IS NULL",
                [wanted],
                |row| row.get::<_, i64>(0),
            )
        })
        .await
        .map(|count| count > 0)
    }

    /// The album tags of song `lead` as its file reads now, as an edit's `set`: every key of
    /// [`ALBUM_KEYS`], a tag the file lacks as `null` (which clears it on the songs that join).
    pub async fn album_set_of(&self, lead: &str) -> Result<Value, ManageError> {
        let ids = vec![lead.to_string()];
        let found = self.read(move |conn| songs_by_id(conn, &ids)).await?;
        let song = found
            .into_iter()
            .next()
            .ok_or_else(|| refuse(70, octo_code::NOT_FOUND, words::SONG_NOT_FOUND))?;
        let root = self
            .io
            .root_of(song.lib)
            .ok_or_else(|| refuse(0, octo_code::NOT_OCTO, words::NO_LIBRARY))?;
        let abs = remove::abs_of(&root, &LibPath::from_bytes(song.rel));
        let values = self
            .io
            .read_now(abs)
            .await
            .map_err(|_| refuse(0, octo_code::NOT_FOUND, words::LEAD_UNREADABLE))?;
        let mut set = serde_json::Map::new();
        for key in ALBUM_KEYS {
            set.insert(key.to_string(), values.get(key).cloned().unwrap_or(Value::Null));
        }
        Ok(Value::Object(set))
    }

    /// The one remove path `manageRemove` and `remove_songs` share. With `keep`, the run's note
    /// names the kept copy, which may not be among `songs` and must be in the library; what the
    /// run moves to the trash passes its marks to it (`remove::keep_marks`).
    pub async fn start_remove(
        &self,
        by: &str,
        run_id: Option<String>,
        songs: Vec<String>,
        stamps: BTreeMap<String, String>,
        keep: Option<String>,
    ) -> Result<String, ManageError> {
        let mut seen = HashSet::new();
        let songs: Vec<String> = songs.into_iter().filter(|id| seen.insert(id.clone())).collect();
        if let Some(kept) = &keep {
            if songs.contains(kept) {
                return Err(refuse(10, octo_code::BAD_PARAM, words::KEEP_IS_REMOVED));
            }
            if !self.song_present(kept).await? {
                return Err(refuse(70, octo_code::NOT_FOUND, words::KEEP_NOT_FOUND));
            }
        }
        let label = match keep {
            Some(_) => words::keep_label(songs.len()),
            None => words::remove_label(songs.len()),
        };
        self.start_songs(SongRun {
            run_id,
            kind: run_kind::REMOVE,
            label,
            by: by.to_string(),
            set: keep.as_deref().map(remove::keep_marks::note),
            songs,
            stamps,
            groups: true,
        })
        .await
    }

    /// An `edit` run giving each of `moving` (less `lead` and repeats) the album tags of song
    /// `lead` as its file reads now: album, album artist, year, original date, genre,
    /// compilation and label, the tags a join of a split album sets.
    pub async fn start_join(&self, by: &str, lead: &str, moving: Vec<String>) -> Result<String, ManageError> {
        let mut seen = HashSet::new();
        let moving: Vec<String> = moving
            .into_iter()
            .filter(|id| id != lead && seen.insert(id.clone()))
            .collect();
        if moving.is_empty() {
            return Err(refuse(10, octo_code::BAD_PARAM, words::NOTHING_CHOSEN));
        }
        let read = self.album_set_of(lead).await?;
        let fields = tag_write::parse_set(ListKind::Song, &read)?;
        let set = tag_write::set_to_value(&fields);
        self.start_songs(SongRun {
            run_id: None,
            kind: run_kind::EDIT,
            label: words::join_label(moving.len()),
            by: by.to_string(),
            set: Some(set),
            songs: moving,
            stamps: BTreeMap::new(),
            groups: true,
        })
        .await
    }
}

/// What a selection names, once read.
enum Picked {
    Started(String),
    Songs {
        run_id: Option<String>,
        songs: Vec<String>,
        stamps: BTreeMap<String, String>,
    },
}

impl ManageService {
    /// Hands the engine its journal and the funnel's setup, then settles what a stop left and
    /// starts the worker. The app calls it once in Octo mode, after the library store opens.
    pub fn start_runs(&self, journal: Arc<EditJournal>, env: Arc<TagCommitEnv>, stopping: CancellationToken) {
        self.engine.io.start(journal, env);
        let engine = Arc::clone(&self.engine);
        tokio::spawn(async move {
            engine.recover_at_start().await;
            engine.prune_if_due().await;
            engine.run(stopping).await;
        });
    }

    /// Starts a merge, split, match or app action run.
    pub async fn start_run(&self, start: StartRun) -> Result<String, ManageError> {
        let kind = kind_name(start.kind);
        if kind_of(kind).is_some() && self.engine.plan_sets.get().is_none() {
            return Err(not_ready());
        }
        if let Some(run) = &start.run_id
            && let Some(started) = self.engine.existing(run, &start.by).await?
        {
            return Ok(started);
        }
        self.engine
            .start_songs(SongRun {
                run_id: start.run_id,
                kind,
                label: start.label,
                by: start.by,
                set: Some(start.set),
                songs: start.songs,
                stamps: start.stamps.into_iter().collect(),
                groups: true,
            })
            .await
    }

    /// Every id `rules` pick in the viewer's libraries, in the list's order: the same query
    /// `ManageService::list` pages through, read to the end. `walk_keys` reads through the store
    /// itself (and sets the annotation and id-set scopes), so it runs here, outside any store
    /// closure.
    async fn rule_ids(
        &self,
        viewer: &Viewer,
        kind: ListKind,
        rules: &Rules,
    ) -> Result<Vec<String>, ManageError> {
        check_use(rules, RuleUse::ManageList { admin: viewer.admin })?;
        let sort = sort_keys(kind, None, rules)?;
        let store = (self.parts.library)().ok_or_else(not_ready)?;
        let ctx = ListCtx {
            library: &store,
            user_data: &self.parts.user_data,
            accounts: &self.parts.accounts,
        };
        let now_ms = self.now_ms();
        let playlists = bind_playlists(
            ctx,
            &viewer.user,
            rules,
            None,
            viewer.scope.libs.as_deref(),
            now_ms,
        )
        .await?;
        let compiled = Arc::new(compile(&CompileInput {
            kind,
            rules,
            sort: &sort,
            scope: &viewer.scope,
            owner: &viewer.user,
            now_ms,
            playlists: &playlists,
            seed: seed_of(None)?,
        })?);
        Ok(walk_keys(ctx, &viewer.user, &compiled, None)
            .await?
            .into_iter()
            .map(|hit| hit.id)
            .collect())
    }

    async fn picked(&self, viewer: &Viewer, by: &str, selection: Selection) -> Result<Picked, ManageError> {
        let kind = selection.kind;
        let (ids, exclude, rules, stamps) = match &selection.stage {
            Some(run_id) => {
                if let Some(run) = self.engine.existing(run_id, by).await? {
                    self.stages.remove(by, run_id);
                    return Ok(Picked::Started(run));
                }
                let staged = self.stages.peek(by, run_id)?;
                let rules = staged.rules.as_deref().map(read_rules).transpose()?;
                (staged.ids, staged.exclude, rules, staged.stamps)
            }
            None => (
                selection.ids,
                selection.exclude,
                selection.rules,
                selection.stamps,
            ),
        };
        let mut ids: Vec<String> = match rules {
            Some(rules) => self.rule_ids(viewer, kind, &rules).await?,
            None => ids,
        };
        let exclude: HashSet<String> = exclude.into_iter().collect();
        ids.retain(|id| !exclude.contains(id));
        let songs = if kind == ListKind::Album {
            self.engine
                .read(move |conn| present_songs_of_albums(conn, &ids))
                .await?
        } else {
            ids
        };
        Ok(Picked::Songs {
            run_id: selection.stage,
            songs,
            stamps: stamps.into_iter().collect(),
        })
    }

    /// `manageEdit`.
    pub async fn start_edit(
        &self,
        viewer: &Viewer,
        by: &str,
        selection: Selection,
        set: &Value,
    ) -> Result<String, ManageError> {
        if selection.kind == ListKind::Artist {
            return Err(refuse(10, octo_code::BAD_PARAM, words::SONGS_OR_ALBUMS));
        }
        let fields = tag_write::parse_set(selection.kind, set)?;
        if fields.is_empty() {
            return Err(refuse(10, octo_code::SET_INVALID, words::NO_SET));
        }
        let set = tag_write::set_to_value(&fields);
        let (run_id, songs, stamps) = match self.picked(viewer, by, selection).await? {
            Picked::Started(run) => return Ok(run),
            Picked::Songs {
                run_id,
                songs,
                stamps,
            } => (run_id, songs, stamps),
        };
        let stage = run_id.clone();
        let started = self
            .engine
            .start_songs(SongRun {
                run_id,
                kind: run_kind::EDIT,
                label: words::change_label(songs.len()),
                by: by.to_string(),
                set: Some(set),
                songs,
                stamps,
                groups: true,
            })
            .await?;
        self.stage_done(by, stage.as_deref());
        Ok(started)
    }

    fn stage_done(&self, by: &str, stage: Option<&str>) {
        if let Some(stage) = stage {
            self.stages.remove(by, stage);
        }
    }

    /// `manageRemove`. A member's link to a pool song moves to that member's trash only.
    pub async fn start_remove(
        &self,
        viewer: &Viewer,
        by: &str,
        selection: Selection,
    ) -> Result<String, ManageError> {
        if selection.kind == ListKind::Artist {
            return Err(refuse(10, octo_code::BAD_PARAM, words::SONGS_OR_ALBUMS));
        }
        let (run_id, songs, stamps) = match self.picked(viewer, by, selection).await? {
            Picked::Started(run) => return Ok(run),
            Picked::Songs {
                run_id,
                songs,
                stamps,
            } => (run_id, songs, stamps),
        };
        let stage = run_id.clone();
        let started = self.engine.start_remove(by, run_id, songs, stamps, None).await?;
        self.stage_done(by, stage.as_deref());
        Ok(started)
    }

    /// Needs attention's Move to trash, and a duplicate's Keep this one (`keep`: the copy that
    /// stays). An admin's `remove` run over `ids`, on `manageRemove`'s path; answers its run id.
    pub async fn remove_songs(
        &self,
        principal: &Principal,
        ids: Vec<String>,
        keep: Option<String>,
    ) -> Result<String, ManageError> {
        let by = manage_admin(&self.parts.accounts, principal).await?;
        self.engine
            .start_remove(&by, None, ids, BTreeMap::new(), keep)
            .await
    }

    /// Needs attention's Join album: an admin's `edit` run giving each of `moving` the album
    /// tags song `lead` holds now, so they show as one album with it. Answers its run id.
    pub async fn join_album(
        &self,
        principal: &Principal,
        lead: String,
        moving: Vec<String>,
    ) -> Result<String, ManageError> {
        let by = manage_admin(&self.parts.accounts, principal).await?;
        self.engine.start_join(&by, &lead, moving).await
    }

    /// Needs attention: runs a stop interrupted, oldest first.
    pub async fn interrupted_runs(&self) -> Vec<RunSummary> {
        self.engine.read(ledger::interrupted).await.unwrap_or_default()
    }

    /// Needs attention: files that changed outside Octo while a change wrote them.
    pub async fn changed_outside(&self) -> Vec<FileSummary> {
        self.engine
            .read(ledger::changed_outside)
            .await
            .unwrap_or_default()
    }

    /// Needs attention, Trash: songs still in a library's trash, by item `pk` ascending, after
    /// item `after` (exclusive), at most `size`.
    pub async fn trashed(&self, after: Option<i64>, size: usize) -> Vec<TrashedSong> {
        self.engine
            .read(move |conn| ledger::trashed(conn, after, size))
            .await
            .unwrap_or_default()
    }

    /// Empty trash: an admin deletes the files of `items` for good and purges their rows.
    /// Answers how many of `items` are out of the trash once the work is over (`RunEngine::purge`).
    pub async fn purge_trashed(&self, principal: &Principal, items: &[i64]) -> Result<u64, ManageError> {
        manage_admin(&self.parts.accounts, principal).await?;
        self.engine.purge(items).await
    }

    /// `hook` runs after any run changes.
    pub fn on_change(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.engine.on_change(hook);
    }
}
