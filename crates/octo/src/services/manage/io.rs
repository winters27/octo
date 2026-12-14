//! The file side of runs, behind [`RunIo`] so the engine's tests drive it over a test library.
//! [`LiveIo`] writes through the placement gate and the tag funnel (`tag_commit::commit_tags`),
//! under the run's stop, memory guard, origin and (for a big run) batch hold.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use octo_library::LibPath;
use octo_library::read::Extractor;
use octo_media::tags::{TagError, TagFile};
use octo_store::WriteOptions;
use rusqlite::Connection;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::copies::{self, Group};
use super::edit_journal::EditJournal;
use super::ledger::{self, ItemEnd, ItemRow, error_kind, role};
use super::mem_room::{MemGuard, MemRoom, MemShort, NOT_ENOUGH_MEMORY};
use super::pool_trash::{self, PoolRemoved};
use super::remove::{self, Moved};
use super::rules_sql::ListKind;
use super::run_store::RunKind;
use super::runs::words;
use super::service::{ManageClock, ManageParts};
use super::tag_write::{self, SetField, TagValues};
use crate::services::family::pool::FamilyPool;
use crate::services::gate::gated_fs::{self, FileStat, GatedFsError, PassSet, Target};
use crate::services::gate::tag_commit::{self, CommitError, Committed, RunScope, SaveGuard, TagCommitEnv};
use crate::services::gate::{
    Exit, GateCancel, GateParts, LoopOutcome, Park, TargetSet, WakeTicket, kept_words,
};
use crate::services::library::own_library_api::LibraryStore;
use crate::services::own_library::id_moves::Origin;
use crate::services::own_library::ingest::{Ingest, IngestError};
use crate::services::own_library::kinds::SongRef;
use crate::services::own_library::report::{self, BatchHold, Held};
use crate::services::own_library::seam_types::FsStat;
use crate::services::own_library::service::OwnLibraryService;

/// Commits more rows in the same transaction as a batch's door commit.
pub type Also = Box<dyn FnOnce(&Connection) -> rusqlite::Result<()> + Send>;

/// Turns a merge, split or match plan into one file's `set`, from the file's own values; `None`
/// leaves the file as it is.
pub type PlanSets = Arc<dyn Fn(RunKind, &Value, Option<i64>, &TagValues) -> Option<Value> + Send + Sync>;

/// One chosen song, before freeze.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongAt {
    pub sk: i64,
    pub id: String,
    pub lib: i64,
    pub rel: LibPath,
    pub abs: PathBuf,
}

/// A chosen song as freeze writes it: a file of its own, or a pool file with its members' copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expanded {
    Song(SongAt),
    Group { song: SongAt, group: Group },
}

/// What a file's write does.
#[derive(Clone)]
pub enum Job {
    /// Writes the run's checked `set`.
    Edit { set: Value },
    /// Writes what a plan asks of this file, worked out from the file's own values.
    Plan {
        kind: RunKind,
        plan: Value,
        sets: PlanSets,
    },
    /// Puts back an edit: the values before it, only when the file still holds every value the
    /// edit wrote.
    Undo {
        before: Map<String, Value>,
        after: Map<String, Value>,
    },
    /// Moves the file to its library's trash; a Family pool file goes to the members' trash for
    /// every member (`pool_trash`).
    Remove,
    /// Moves the file back from `trash` (relative to the library's root). For a pool file, `pool`
    /// is what its removal took away, and the members are linked back.
    Restore {
        trash: LibPath,
        pool: Option<PoolRemoved>,
    },
}

impl Job {
    /// Whether the job writes tags (a batch can hold its door commit).
    pub fn writes_tags(&self) -> bool {
        matches!(self, Job::Edit { .. } | Job::Plan { .. } | Job::Undo { .. })
    }
}

/// A library song's place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub lib: i64,
    pub root: PathBuf,
    pub rel: LibPath,
}

/// One file's write.
#[derive(Clone)]
pub struct FileTask {
    pub run: String,
    pub item: ItemRow,
    pub job: Job,
    /// The file the write opens.
    pub abs: PathBuf,
    /// A library song's place; None for pool files and members' copies.
    pub place: Option<Place>,
    /// A member copy's pool file, for the check that the copy is still the same audio.
    pub pool: Option<PathBuf>,
    /// The size and time the song's row has for the file; another means it changed since.
    pub expect: Option<(u64, i64)>,
    pub batch: Option<Arc<BatchHold>>,
    pub stop: CancellationToken,
}

/// How a file's write ended.
#[derive(Clone, Debug, PartialEq)]
pub enum FileOutcome {
    Done {
        changed: bool,
        before: Option<Value>,
        after: Option<Value>,
        message: Option<String>,
        trash: Option<Vec<u8>>,
    },
    Failed {
        message: String,
        kind: &'static str,
    },
    Skipped {
        message: String,
        kind: &'static str,
    },
    /// The library's folder is read-only.
    ReadOnly,
    Cancelled,
    /// Not tried: Octo is stopping, or the library's store is not open. The item stays queued.
    NotNow,
    /// Not tried: a root the file needs is closed now. The item stays queued and the worker
    /// moves on; `ticket` fires when the gate opens the root again (None in tests, which wake
    /// the engine themselves).
    Waiting {
        target: Target,
        why: Waits,
        ticket: Option<Reopen>,
    },
}

/// Why an item or a look waits on a closed root.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Waits {
    /// The Family members' folder, with Family off.
    Family,
    /// A folder whose disk is not reachable now.
    Folder,
}

/// Why a closed `target` waits: the pool's folder with Family off waits for Family, any other
/// closed root for its folder.
pub fn waits_of(target: Target, family_on: bool) -> Waits {
    if target == Target::Pool && !family_on {
        Waits::Family
    } else {
        Waits::Folder
    }
}

/// The gate's ticket for a closed root, shared so a [`FileOutcome`] stays `Clone`. Two are equal
/// only when they are the same ticket.
#[derive(Clone, Debug)]
pub struct Reopen(pub Arc<Park<()>>);

impl Reopen {
    pub fn new(ticket: WakeTicket) -> Reopen {
        Reopen(Arc::new(Park::new((), ticket)))
    }
}

impl PartialEq for Reopen {
    fn eq(&self, other: &Reopen) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl FileOutcome {
    pub fn failed(message: &str, kind: &'static str) -> FileOutcome {
        FileOutcome::Failed {
            message: message.to_string(),
            kind,
        }
    }

    /// The item's end; None for [`FileOutcome::NotNow`] and [`FileOutcome::Waiting`].
    pub fn end(&self) -> Option<ItemEnd> {
        Some(match self {
            FileOutcome::Done {
                changed,
                before,
                after,
                message,
                trash,
            } => ItemEnd::Done {
                changed: *changed,
                before: before.clone(),
                after: after.clone(),
                message: message.clone(),
                error_kind: None,
                trash_path: trash.clone(),
            },
            FileOutcome::Failed { message, kind } => ItemEnd::Failed {
                message: message.clone(),
                error_kind: kind,
            },
            FileOutcome::Skipped { message, kind } => ItemEnd::Skipped {
                message: message.clone(),
                error_kind: kind,
            },
            FileOutcome::ReadOnly => ItemEnd::Failed {
                message: words::READ_ONLY.to_string(),
                error_kind: error_kind::READ_ONLY,
            },
            FileOutcome::Cancelled => ItemEnd::Cancelled,
            FileOutcome::NotNow | FileOutcome::Waiting { .. } => return None,
        })
    }
}

#[async_trait]
pub trait RunIo: Send + Sync + 'static {
    /// The root folder of running library `lib`.
    fn root_of(&self, lib: i64) -> Option<PathBuf>;
    /// Hands over the run journal and the funnel's setup, once, before the first write.
    fn start(&self, _journal: Arc<EditJournal>, _env: Arc<TagCommitEnv>) {}
    /// Each song as freeze writes it; with `groups`, a Family pool song becomes its pool file and
    /// the members' copies.
    async fn expand(&self, songs: Vec<SongAt>, groups: bool) -> Vec<Expanded>;
    async fn work(&self, task: FileTask) -> FileOutcome;
    /// Commits `held` door commits of library `lib` in one commit, with `also` in it.
    async fn commit_batch(&self, lib: i64, held: Vec<Held>, origin: Origin, also: Also)
    -> Result<(), String>;
    /// After a batch commit: the backups of its items are no longer needed.
    async fn settle(&self, run: &str, pks: &[i64]);
    /// A batched item that ended outside a batch commit (its write changed nothing, or no batch
    /// was open): the journal lets its hold go, and its backups when the write finished.
    async fn settle_one(&self, _run: &str, _pk: i64) {}
    /// Finishes or puts back every tag write a stop left open.
    async fn recover(&self);
    /// The tag values of the file at `abs` as they read now.
    async fn read_now(&self, abs: PathBuf) -> Result<TagValues, String>;
    /// Deletes a trashed file for good and purges its row.
    async fn purge(&self, place: Place, trash: LibPath, song_id: Option<String>) -> Result<(), String>;
    /// Deletes a trashed pool file and the members' trashed copies for good, and purges the
    /// members' rows of it.
    async fn purge_pool(&self, _removed: PoolRemoved) -> Result<(), String> {
        Err(words::NOT_SUPPORTED.to_string())
    }
    /// Whether the file a remove run moved to `trash` (relative to library `lib`'s root) is still
    /// there, looked at once and never waiting ([`check_trash`]). A library that cannot be looked
    /// at now answers [`Saved::There`]: the item's own put back then says what happened.
    async fn in_trash(&self, _lib: i64, _trash: LibPath) -> Saved {
        Saved::There
    }
    /// A whole put back of run `target` of `kind` was started: what the run did outside its
    /// files goes back now (a merge's artist pictures). Answers words for the put back when that
    /// could not be done.
    async fn run_undone(&self, _target: &str, _kind: &str) -> Option<String> {
        None
    }
    /// Rings the carry worker after the engine queued merge rows itself.
    fn wake_carry(&self) {}
}

/// What a tag job asks of one file.
pub enum Fields {
    Write(Vec<SetField>),
    /// The file already holds what the job asks.
    Nothing,
    /// An Undo found a value the edit wrote changed since.
    ChangedSince,
    Refused(String),
}

/// The fields `job` writes into a file whose values are `current`. A put back writes the values
/// the file held before, also those past the table's limits (`tag_write::parse_restore`).
pub fn fields_for(job: &Job, sk: Option<i64>, current: &TagValues) -> Fields {
    let (set, restore) = match job {
        Job::Edit { set } => (set.clone(), false),
        Job::Plan { kind, plan, sets } => match sets(*kind, plan, sk, current) {
            Some(set) => (set, false),
            None => return Fields::Nothing,
        },
        Job::Undo { before, after } => match undo_set(current, before, after) {
            Some(set) if set.is_empty() => return Fields::Nothing,
            Some(set) => (Value::Object(set), true),
            None => return Fields::ChangedSince,
        },
        Job::Remove | Job::Restore { .. } => return Fields::Nothing,
    };
    let parsed = if restore {
        tag_write::parse_restore(ListKind::Song, &set)
    } else {
        tag_write::parse_set(ListKind::Song, &set)
    };
    match parsed {
        Ok(fields) if fields.is_empty() => Fields::Nothing,
        Ok(mut fields) => {
            if let Job::Undo { before, .. } = job {
                tag_write::restore_recording_date(&mut fields, before);
            }
            Fields::Write(fields)
        }
        Err(error) => Fields::Refused(error.message),
    }
}

/// An Undo's `set`: each field the edit wrote goes back to its value before. A file that already
/// holds every value from before is put back already, and its set is empty. None when the file
/// holds neither the values the edit wrote nor the ones from before. A field the edit left as
/// it was is not written.
pub fn undo_set(
    current: &TagValues,
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    if holds(current, before) {
        return Some(Map::new());
    }
    let mut set = Map::new();
    for (key, wrote) in after {
        let now = current.get(key).unwrap_or(&Value::Null);
        if !same_value(now, wrote) {
            return None;
        }
        let was = before.get(key).cloned().unwrap_or(Value::Null);
        if !same_value(&was, wrote) {
            set.insert(key.clone(), was);
        }
    }
    Some(set)
}

/// Two tag values are the same when equal, or when both are empty (`null`, `""` or `[]`).
pub fn same_value(a: &Value, b: &Value) -> bool {
    (blank(a) && blank(b)) || a == b
}

fn blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(values) => values.is_empty(),
        _ => false,
    }
}

/// Whether `now` still holds every value of `before` (a write was put back, or never reached the
/// file). The whole recording date kept beside the year is not a value of its own.
pub fn holds(now: &TagValues, before: &Map<String, Value>) -> bool {
    before
        .iter()
        .filter(|(key, _)| key.as_str() != tag_write::RECORDING_DATE)
        .all(|(key, was)| same_value(now.get(key).unwrap_or(&Value::Null), was))
}

pub fn to_value(values: &TagValues) -> Value {
    Value::Object(
        values
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

/// The values of `keys` in `values`.
pub fn pick_keys<'a>(values: &TagValues, keys: impl Iterator<Item = &'a String>) -> TagValues {
    keys.filter_map(|key| values.get(key).map(|value| (key.clone(), value.clone())))
        .collect::<BTreeMap<_, _>>()
}

const EROFS: i32 = 30;

pub fn is_read_only(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::ReadOnlyFilesystem || error.raw_os_error() == Some(EROFS)
}

fn system_error(error: &GatedFsError) -> Option<&io::Error> {
    match error {
        GatedFsError::RootFile(root) => Some(&root.source),
        GatedFsError::UnrootedIo { source, .. } => Some(source),
        _ => None,
    }
}

/// A gate refusal that clears once the gate hands out fresh passes.
pub fn retry(error: &GatedFsError) -> bool {
    error.is_stale() || error.is_needs_gate()
}

/// What a look at a trashed file says: `Ok(false)` only when the file is not found. A refusal the
/// gate retries goes back to the gate, so a stale pass or a root that needs the gate is never read
/// as gone; any other error answers that the file is there, and the item's own put back then says
/// what happened.
pub fn trash_look(looked: Result<(), GatedFsError>) -> Result<bool, GatedFsError> {
    match looked {
        Ok(()) => Ok(true),
        Err(error) if retry(&error) => Err(error),
        Err(error) => Ok(!error.is_not_found()),
    }
}

/// What one look at a trashed file found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrashLook {
    /// The file is there, or Octo cannot tell ([`trash_look`]); the item's own put back then says
    /// what happened.
    There,
    /// The file is not found: its saved copy is gone.
    Gone,
    /// A root the look needs is closed now: the Family pool's folder (Family off, or its disk not
    /// reachable) or the music folder.
    Closed(Target),
}

/// What one try of a gated call answered.
pub enum Tried<T> {
    Done(T),
    /// A root the call needs is closed now; the ticket fires when the gate opens it again.
    Closed(Target, WakeTicket),
    /// The call's cancel fired (a run's stop, or Octo stopping), or the gate was taken back.
    Stopped,
    /// The call failed on a healthy disk.
    Failed(anyhow::Error),
}

/// Runs `work` once on a blocking thread under fresh passes for `targets`, as
/// `tag_commit::on_passes` does, but never parks: a closed root answers [`Tried::Closed`] at once,
/// so neither the engine's turn nor a request is ever held on a disk or on Family. A stale pass
/// or an undeclared root is still re-checked inside the gate's `outer_loop`. `cancel` ends the
/// try: a run's stop (a child of Octo's lifetime, so it ends on either) or the lifetime itself.
/// Every gate call under `services/manage` goes through here (`runs_tests`'
/// `no_manage_code_parks_on_the_gate`).
pub async fn try_on_passes<T, F>(
    parts: &GateParts,
    targets: TargetSet,
    cancel: &CancellationToken,
    work: F,
) -> Tried<T>
where
    T: Send + 'static,
    F: Fn(&PassSet) -> Result<T, GatedFsError> + Send + Sync + 'static,
{
    let work = Arc::new(work);
    let gate = Arc::clone(&parts.gate);
    let gate_cancel = GateCancel::none().with_run(cancel.clone());
    gate.clone()
        .run_root(|mut unlocked| async move {
            let mut state = ();
            let outcome = gate
                .outer_loop(
                    &mut unlocked,
                    targets,
                    &gate_cancel,
                    &mut state,
                    |locks, passes, _| {
                        let child = passes.for_child();
                        let work = Arc::clone(&work);
                        Box::pin(async move {
                            let _share = locks.write_share().await;
                            gated_fs::run_blocking(move || work(&child))
                                .await
                                .map_err(|error| match error {
                                    GatedFsError::Stale(target) => Exit::Stale(target),
                                    GatedFsError::NeedsGate(target) => Exit::NeedsGate(target),
                                    other => Exit::Judge(other.into_anyhow()),
                                })
                        })
                    },
                )
                .await;
            match outcome {
                LoopOutcome::Done(value) => Tried::Done(value),
                LoopOutcome::GateClosed(wait) => Tried::Closed(wait.target, wait.ticket),
                LoopOutcome::JudgedError(error) => Tried::Failed(error),
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => Tried::Stopped,
            }
        })
        .await
}

/// Looks once whether the trashed file at `trashed` is there, under fresh passes for `targets`
/// ([`try_on_passes`]): a closed root answers [`TrashLook::Closed`] at once, so a request that
/// asks never waits on a disk or on Family. A judged error, a shutdown or a gate taken back
/// answers [`TrashLook::There`]: the item is queued and its own put back says what happened.
pub async fn check_trash(
    parts: &GateParts,
    targets: TargetSet,
    cancel: &CancellationToken,
    trashed: PathBuf,
) -> TrashLook {
    let looked = try_on_passes(parts, targets, cancel, move |passes| {
        trash_look(gated_fs::lstat(passes, trashed.as_path()).map(|_| ()))
    })
    .await;
    match looked {
        Tried::Done(true) => TrashLook::There,
        Tried::Done(false) => TrashLook::Gone,
        Tried::Closed(target, _) => TrashLook::Closed(target),
        Tried::Stopped | Tried::Failed(_) => TrashLook::There,
    }
}

/// What a put back's look at a song's saved copy says for the song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    /// Put it back now (or let its own put back say what happened).
    There,
    /// Its saved copy is gone: it fails with [`words::SAVED_GONE`] and is never worked.
    Gone,
    /// It waits for Family to be turned on again: it is queued, and the worker sets it aside
    /// ([`FileOutcome::Waiting`]) and goes on with other work until the gate opens the folder.
    WaitsForFamily,
    /// It waits for its folder (a disk) to be reachable again; queued the same way.
    WaitsForFolder,
}

/// [`Saved`] of a look: a closed root waits as [`waits_of`] says.
pub fn saved_of(look: TrashLook, family_on: bool) -> Saved {
    match look {
        TrashLook::There => Saved::There,
        TrashLook::Gone => Saved::Gone,
        TrashLook::Closed(target) => match waits_of(target, family_on) {
            Waits::Family => Saved::WaitsForFamily,
            Waits::Folder => Saved::WaitsForFolder,
        },
    }
}

/// The pool's members' folder, when the setting names one. An empty members path reads as `/`
/// (`octo-core/src/settings/family.rs:138-139`), which names no folder, so it never matches the
/// main library's paths.
pub fn members_root_of(family: &FamilyPool) -> Option<String> {
    let root = family.members_root();
    names_folder(&root).then_some(root)
}

/// Whether a members' folder setting names a folder: not empty and not `/`.
pub fn names_folder(root: &str) -> bool {
    !root.is_empty() && root != "/"
}

/// The roots a call on `path` declares: a run's roots ([`run_targets`]), and the pool's too for
/// a path under the members' folder, Family on or off. The call never reaches a root it did not
/// declare, so with Family off a member's file finds the pool's folder closed up front.
pub fn trash_targets(family: Option<&FamilyPool>, path: &std::path::Path) -> TargetSet {
    if family
        .and_then(members_root_of)
        .is_some_and(|root| path.starts_with(root))
    {
        TargetSet::both()
    } else {
        run_targets(family)
    }
}

/// The roots one file's write declares: both for a pool file, else [`trash_targets`] of the
/// file (and of a member copy's pool file).
pub fn task_targets(family: Option<&FamilyPool>, task: &FileTask) -> TargetSet {
    if task.item.role == role::POOL {
        return TargetSet::both();
    }
    let mut paths = std::iter::once(task.abs.as_path()).chain(task.pool.as_deref());
    if paths.any(|path| trash_targets(family, path) == TargetSet::both()) {
        TargetSet::both()
    } else {
        run_targets(family)
    }
}

/// [`RunIo::in_trash`]'s whole look, over `family` as [`LiveIo`] holds it.
pub async fn look_in_trash(
    parts: &GateParts,
    family: Option<&FamilyPool>,
    cancel: &CancellationToken,
    trashed: PathBuf,
) -> Saved {
    let look = check_trash(parts, trash_targets(family, &trashed), cancel, trashed).await;
    saved_of(look, family.is_some_and(FamilyPool::active))
}

/// The roots a run's file calls need: both when Family is on (a member's library lives under the
/// pool's folder), else the music root.
pub fn run_targets(family: Option<&FamilyPool>) -> TargetSet {
    if family.is_some_and(FamilyPool::active) {
        TargetSet::both()
    } else {
        TargetSet::music_root()
    }
}

/// A file call that failed, as the item's end; Err for a refusal the gate retries.
pub fn gate_failure(error: GatedFsError) -> Result<FileOutcome, GatedFsError> {
    if retry(&error) {
        return Err(error);
    }
    if system_error(&error).is_some_and(is_read_only) {
        return Ok(FileOutcome::ReadOnly);
    }
    if let Some(why) = system_error(&error).and_then(kept_words) {
        return Ok(FileOutcome::failed(why, error_kind::NOT_SUPPORTED));
    }
    if error.is_not_found() {
        return Ok(FileOutcome::failed(words::MISSING, error_kind::MISSING));
    }
    Ok(FileOutcome::Failed {
        message: error.to_string(),
        kind: error_kind::WRITE,
    })
}

/// The end of a tag write whose commit answered `error`. A file that was written while the library
/// did not take the change yet is done, and keeps the edit's `before` and, as `after`, what
/// `read_back` reads from the file now, or `setting` when it can't be read, so Undo compares with
/// the values the writer saved. `short` is why the memory guard refused, if it did; `stopped`
/// whether the run's stop fired.
pub fn commit_end(
    error: CommitError,
    short: Option<MemShort>,
    stopped: bool,
    before: Value,
    setting: Value,
    read_back: impl FnOnce() -> Option<Value>,
) -> Result<FileOutcome, GatedFsError> {
    let error = match error {
        CommitError::Gate(gate) => return gate_failure(gate),
        saved @ CommitError::SavedNotListed(_) => {
            return Ok(FileOutcome::Done {
                changed: true,
                before: Some(before),
                after: Some(read_back().unwrap_or(setting)),
                message: Some(saved.to_string()),
                trash: None,
            });
        }
        other => other,
    };
    match short {
        Some(MemShort::NoRoom) => return Ok(FileOutcome::failed(NOT_ENOUGH_MEMORY, error_kind::MEMORY)),
        Some(MemShort::Stopped) => return Ok(FileOutcome::Cancelled),
        None => {}
    }
    if stopped && matches!(error, CommitError::NotSafe(_)) {
        return Ok(FileOutcome::Cancelled);
    }
    let io_error = match &error {
        CommitError::Io(source) => Some(source),
        CommitError::Tags(TagError::Io(source)) => Some(source),
        _ => None,
    };
    if io_error.is_some_and(is_read_only) {
        return Ok(FileOutcome::ReadOnly);
    }
    let kind = match error {
        CommitError::OutsideLink => error_kind::OUTSIDE_LINK,
        CommitError::Playing => error_kind::PLAYING,
        CommitError::Kept(_) => error_kind::NOT_SUPPORTED,
        _ => error_kind::WRITE,
    };
    Ok(FileOutcome::Failed {
        message: error.to_string(),
        kind,
    })
}

/// The live file side.
pub struct LiveIo {
    own: Arc<OwnLibraryService>,
    family: Option<Arc<FamilyPool>>,
    library: LibraryStore,
    room: MemRoom,
    clock: Arc<dyn ManageClock>,
    lifetime: CancellationToken,
    journal: OnceLock<Arc<EditJournal>>,
    env: OnceLock<Arc<TagCommitEnv>>,
    /// Octo's data folder (artist pictures and run folders).
    data: PathBuf,
}

impl LiveIo {
    pub fn new(parts: &ManageParts, lifetime: CancellationToken) -> LiveIo {
        LiveIo {
            own: Arc::clone(&parts.own_library),
            family: parts.family.clone(),
            library: Arc::clone(&parts.library),
            room: MemRoom::new(&parts.sys_root),
            clock: Arc::clone(&parts.clock),
            lifetime,
            journal: OnceLock::new(),
            env: OnceLock::new(),
            data: parts.data_dir.clone(),
        }
    }

    fn gate(&self) -> &GateParts {
        self.own.gate_parts()
    }

    fn family_on(&self) -> bool {
        self.family.as_deref().is_some_and(FamilyPool::active)
    }

    /// An item set aside on closed root `target`, with the gate's ticket for its reopening.
    fn waiting(&self, target: Target, ticket: WakeTicket) -> FileOutcome {
        FileOutcome::Waiting {
            target,
            why: waits_of(target, self.family_on()),
            ticket: Some(Reopen::new(ticket)),
        }
    }

    /// The words of a request refused because `target` is closed now.
    fn closed_words(&self, target: Target) -> String {
        words::waiting(waits_of(target, self.family_on())).to_string()
    }

    /// The files of a committed batch whose rows did not take: each gets its own commit, and the
    /// folders of any still left get one scoped pass, so the library shows the written tags now.
    async fn settle_misses(
        &self,
        lib: i64,
        ingest: &Ingest,
        items: Vec<(LibPath, FsStat)>,
        answers: Vec<Result<SongRef, IngestError>>,
        origin: &Origin,
    ) {
        let misses: Vec<(LibPath, FsStat)> = items
            .into_iter()
            .zip(answers)
            .filter_map(|(item, answer)| answer.is_err().then_some(item))
            .collect();
        if misses.is_empty() {
            return;
        }
        let folders = ingest.settle_batch_misses(misses, origin.clone()).await;
        if !folders.is_empty() {
            self.own.scoped_pass(lib, folders);
        }
    }
}

#[async_trait]
impl RunIo for LiveIo {
    fn root_of(&self, lib: i64) -> Option<PathBuf> {
        self.own.root_of(lib)
    }

    fn start(&self, journal: Arc<EditJournal>, env: Arc<TagCommitEnv>) {
        let _ = self.journal.set(journal);
        let _ = self.env.set(env);
    }

    async fn expand(&self, songs: Vec<SongAt>, groups: bool) -> Vec<Expanded> {
        let family = match &self.family {
            Some(family) if groups && family.active() => Arc::clone(family),
            _ => return songs.into_iter().map(Expanded::Song).collect(),
        };
        let fallback = songs.clone();
        // One try: a closed folder never holds the request that starts the run.
        let expanded = try_on_passes(self.gate(), TargetSet::both(), &self.lifetime, move |passes| {
            Ok(songs
                .iter()
                .map(|song| match copies::expand_group(passes, &family, &song.abs) {
                    Some(group) => Expanded::Group {
                        song: song.clone(),
                        group,
                    },
                    None => Expanded::Song(song.clone()),
                })
                .collect::<Vec<_>>())
        })
        .await;
        match expanded {
            Tried::Done(expanded) => expanded,
            _ => fallback.into_iter().map(Expanded::Song).collect(),
        }
    }

    async fn work(&self, task: FileTask) -> FileOutcome {
        if task.item.role == role::POOL {
            match &task.job {
                Job::Remove => return self.pool_remove(&task).await,
                Job::Restore { pool, .. } => return self.pool_restore(&task, pool.clone()).await,
                _ => {}
            }
        }
        let Some(journal) = self.journal.get().cloned() else {
            return FileOutcome::failed(words::NOT_READY, error_kind::WRITE);
        };
        let blocking = Blocking {
            own: Arc::clone(&self.own),
            family: self.family.clone(),
            library: Arc::clone(&self.library),
            journal,
            room: self.room.clone(),
            clock: Arc::clone(&self.clock),
            runtime: Handle::current(),
            extractor: tag_write::spare_extractor(),
        };
        // One try under the run's stop: a closed root sets the item aside and frees the worker,
        // and a Stop ends the try (a write already in flight finishes first).
        let (targets, stop) = (task_targets(self.family.as_deref(), &task), task.stop.clone());
        let written = try_on_passes(self.gate(), targets, &stop, move |passes| {
            blocking.write(passes, &task)
        })
        .await;
        match written {
            Tried::Done(outcome) => outcome,
            Tried::Closed(target, ticket) => self.waiting(target, ticket),
            Tried::Stopped if stop.is_cancelled() && !self.lifetime.is_cancelled() => FileOutcome::Cancelled,
            Tried::Stopped => FileOutcome::NotNow,
            Tried::Failed(error) => FileOutcome::Failed {
                message: error.to_string(),
                kind: error_kind::WRITE,
            },
        }
    }

    async fn commit_batch(
        &self,
        lib: i64,
        held: Vec<Held>,
        origin: Origin,
        also: Also,
    ) -> Result<(), String> {
        let mut by_lib: BTreeMap<i64, Vec<(LibPath, FsStat)>> = BTreeMap::new();
        for item in held {
            by_lib.entry(item.lib).or_default().push((item.rel, item.before));
        }
        let ingest = self
            .own
            .ingest_of(lib)
            .ok_or_else(|| words::NOT_READY.to_string())?;
        let items = by_lib.remove(&lib).unwrap_or_default();
        let answers = ingest
            .replaced_batch(items.clone(), origin.clone(), also)
            .await
            .map_err(|error| error.to_string())?;
        self.settle_misses(lib, &ingest, items, answers, &origin).await;
        // Hard links in other libraries: their rows follow in their own commits.
        for (other, items) in by_lib {
            if let Some(ingest) = self.own.ingest_of(other)
                && let Ok(answers) = ingest
                    .replaced_batch(items.clone(), origin.clone(), Box::new(|_: &Connection| Ok(())))
                    .await
            {
                self.settle_misses(other, &ingest, items, answers, &origin).await;
            }
        }
        Ok(())
    }

    async fn settle(&self, run: &str, pks: &[i64]) {
        if let Some(journal) = self.journal.get() {
            let _ = journal.take_held(run);
            if let Err(error) = journal.drop_backups(run, pks) {
                tracing::warn!("Octo could not remove the backups of change {run}: {error}");
            }
        }
    }

    async fn settle_one(&self, run: &str, pk: i64) {
        if let Some(journal) = self.journal.get()
            && let Err(error) = journal.drop_held(run, pk)
        {
            tracing::warn!("Octo could not remove the backups of change {run}: {error}");
        }
    }

    async fn recover(&self) {
        if let Some(env) = self.env.get() {
            self.own.recover_tag_writes(Arc::clone(env), &self.lifetime).await;
        }
    }

    async fn read_now(&self, abs: PathBuf) -> Result<TagValues, String> {
        let extractor = tag_write::spare_extractor();
        let targets = trash_targets(self.family.as_deref(), &abs);
        let read = try_on_passes(self.gate(), targets, &self.lifetime, move |passes| {
            Ok(tag_write::read_back(passes, &*extractor, &abs))
        })
        .await;
        // A closed folder or a stop answers "not ready", which a start-up settle leaves for the
        // next start rather than reading it as a change.
        match read {
            Tried::Done(values) => values,
            Tried::Closed(..) | Tried::Stopped => Err(words::NOT_READY.to_string()),
            Tried::Failed(error) => Err(error.to_string()),
        }
    }

    async fn purge(&self, place: Place, trash: LibPath, song_id: Option<String>) -> Result<(), String> {
        let trashed = remove::abs_of(&place.root, &trash);
        // A Family member's library lives under the pool's folder, so the passes cover both roots
        // for a file there, Family on or off.
        let targets = trash_targets(self.family.as_deref(), &trashed);
        let deleted = try_on_passes(self.gate(), targets, &self.lifetime, move |passes| {
            remove::delete_trashed(passes, &trashed)
        })
        .await;
        match deleted {
            Tried::Done(()) => {}
            Tried::Closed(target, _) => return Err(self.closed_words(target)),
            Tried::Stopped => return Err(words::NOT_READY.to_string()),
            Tried::Failed(error) => return Err(error.to_string()),
        }
        if let (Some(id), Some(ingest)) = (song_id, self.own.ingest_of(place.lib)) {
            ingest.purge(&id).await.map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    async fn in_trash(&self, lib: i64, trash: LibPath) -> Saved {
        let Some(root) = self.root_of(lib) else {
            return Saved::There;
        };
        // One look that never parks: this runs inside the `manageUndo` request.
        look_in_trash(
            self.gate(),
            self.family.as_deref(),
            &self.lifetime,
            remove::abs_of(&root, &trash),
        )
        .await
    }

    async fn run_undone(&self, target: &str, kind: &str) -> Option<String> {
        if kind != ledger::run_kind::MERGE {
            return None;
        }
        let (data, run) = (self.data.clone(), target.to_string());
        match tokio::task::spawn_blocking(move || super::artist_images::put_back_merge(&data, &run)).await {
            Ok(Ok(_)) => None,
            Ok(Err(error)) => {
                tracing::warn!(
                    "manage: the artist pictures of merge {target} could not be put back: {error}"
                );
                Some(words::PICTURE_NOT_PUT_BACK.to_string())
            }
            Err(_) => Some(words::PICTURE_NOT_PUT_BACK.to_string()),
        }
    }

    async fn purge_pool(&self, removed: PoolRemoved) -> Result<(), String> {
        let Some(family) = self.family.clone() else {
            return Err(words::NO_FAMILY_TRASH.to_string());
        };
        let deleting = removed.clone();
        let deleted = try_on_passes(self.gate(), TargetSet::both(), &self.lifetime, move |passes| {
            pool_trash::delete_trashed(passes, &deleting)
        })
        .await;
        match deleted {
            Tried::Done(()) => {}
            Tried::Closed(target, _) => return Err(self.closed_words(target)),
            Tried::Stopped => return Err(words::NOT_READY.to_string()),
            Tried::Failed(error) => return Err(error.to_string()),
        }
        for link in &removed.links {
            let Some(song) = &link.song else {
                continue;
            };
            let place = pool_trash::place_of(&family, link);
            if let Some((ingest, _)) = self.own.ingest_for_path(&place) {
                ingest.purge(song).await.map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    fn wake_carry(&self) {
        self.own.wake_carry();
    }
}

impl LiveIo {
    /// Runs a pool file step once under the gate's passes over both roots, under the run's
    /// `stop`. `Err` holds the item's end when the step could not run: a closed root sets the
    /// item aside ([`FileOutcome::Waiting`]).
    #[allow(
        clippy::result_large_err,
        reason = "the error is the item's own end, handed straight to the ledger"
    )]
    async fn pool_step<T, F>(&self, stop: &CancellationToken, step: F) -> Result<T, FileOutcome>
    where
        T: Send + 'static,
        F: Fn(&PassSet) -> Result<T, GatedFsError> + Send + Sync + 'static,
    {
        let done = try_on_passes(self.gate(), TargetSet::both(), stop, move |passes| {
            match step(passes) {
                Ok(value) => Ok(Ok(value)),
                Err(error) => gate_failure(error).map(Err),
            }
        })
        .await;
        match done {
            Tried::Done(Ok(value)) => Ok(value),
            Tried::Done(Err(outcome)) => Err(outcome),
            Tried::Closed(target, ticket) => Err(self.waiting(target, ticket)),
            Tried::Stopped if stop.is_cancelled() && !self.lifetime.is_cancelled() => {
                Err(FileOutcome::Cancelled)
            }
            Tried::Stopped => Err(FileOutcome::NotNow),
            Tried::Failed(error) => Err(FileOutcome::Failed {
                message: error.to_string(),
                kind: error_kind::WRITE,
            }),
        }
    }

    /// Records, durably and before any file moves, what a pool file's removal takes away.
    async fn record_removed(&self, pk: i64, removed: &PoolRemoved) -> Result<(), String> {
        let store = (self.library)().ok_or_else(|| words::NOT_READY.to_string())?;
        let before = removed.to_before();
        store
            .write_with(WriteOptions { durable: true }, move |ctx| {
                ledger::record_plan(ctx, pk, &before, &Value::Null)?;
                Ok(())
            })
            .await
            .map_err(|error| error.to_string())
    }

    /// Remove of a Family pool file, for every member: what each member has is recorded first
    /// (a second try after a stop reads that record back), then the file and the members' own
    /// copies move to the members' trash, then the pool lets every member go and each member's
    /// library row is marked trashed.
    async fn pool_remove(&self, task: &FileTask) -> FileOutcome {
        let Some(family) = self.family.clone().filter(|family| family.active()) else {
            return FileOutcome::failed(words::FAMILY_OFF, error_kind::NOT_SUPPORTED);
        };
        let Some(pool) = task.abs.to_str().map(str::to_string) else {
            return FileOutcome::failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED);
        };
        let mut removed = match pool_trash::removed_of(&task.item.before_map()) {
            Some(removed) => removed,
            None => {
                let (reading, run) = (Arc::clone(&family), task.run.clone());
                let planned = self
                    .pool_step(&task.stop, move |passes| {
                        pool_trash::plan(&reading, &run, &pool, |place| pool_trash::copy_at(passes, place))
                    })
                    .await;
                let removed = match planned {
                    Ok(Some(removed)) => removed,
                    Ok(None) => return FileOutcome::failed(words::NOT_SUPPORTED, error_kind::NOT_SUPPORTED),
                    Err(outcome) => return outcome,
                };
                if let Err(message) = self.record_removed(task.item.pk, &removed).await {
                    return FileOutcome::Failed {
                        message,
                        kind: error_kind::WRITE,
                    };
                }
                removed
            }
        };
        let (moving, members) = (removed.clone(), Arc::clone(&family));
        match self
            .pool_step(&task.stop, move |passes| {
                pool_trash::move_out(passes, &members, &moving)
            })
            .await
        {
            Ok(Moved::Done) => {}
            Ok(Moved::Missing) => return FileOutcome::failed(words::MISSING, error_kind::MISSING),
            Ok(Moved::Taken) => return FileOutcome::failed(words::TRASH_TAKEN, error_kind::WRITE),
            Err(outcome) => return outcome,
        }
        pool_trash::let_go_all(&family, &removed).await;
        let mut late = false;
        for link in &mut removed.links {
            let place = pool_trash::place_of(&family, link);
            let Some((ingest, rel)) = self.own.ingest_for_path(&place) else {
                continue;
            };
            match ingest.removed(&rel).await {
                Ok(Some(song)) => link.song = Some(song.id),
                Ok(None) => {}
                Err(_) => late = true,
            }
        }
        FileOutcome::Done {
            changed: true,
            before: Some(removed.to_before()),
            after: None,
            message: late.then(|| words::SHORTLY.to_string()),
            trash: Some(removed.trash.clone().into_bytes()),
        }
    }

    /// Put back of a Family pool file: the file and the members' own copies move back, then
    /// every recorded member is linked again through the pool (a member who left the family is
    /// skipped and the item's words say so), and each member's library row comes back.
    async fn pool_restore(&self, task: &FileTask, removed: Option<PoolRemoved>) -> FileOutcome {
        let Some(removed) = removed else {
            return FileOutcome::failed(words::NOT_IN_TRASH, error_kind::NOT_IN_TRASH);
        };
        let Some(family) = self.family.clone().filter(|family| family.active()) else {
            return FileOutcome::failed(words::FAMILY_OFF, error_kind::NOT_SUPPORTED);
        };
        // A member's own copy comes home when they are still in the family, whether or not their
        // library is running; a member who left gets none, and their copy stays in the trash.
        let (moving, members) = (removed.clone(), Arc::clone(&family));
        let home = match self
            .pool_step(&task.stop, move |passes| {
                pool_trash::move_back(passes, &members, &moving)
            })
            .await
        {
            Ok((Moved::Done, home)) => home,
            Ok((Moved::Missing, _)) => {
                return FileOutcome::failed(words::NOT_IN_TRASH, error_kind::NOT_IN_TRASH);
            }
            Ok((Moved::Taken, _)) => return FileOutcome::failed(words::PLACE_TAKEN, error_kind::PLACE_TAKEN),
            Err(outcome) => return outcome,
        };
        let back = pool_trash::link_back(&family, &removed).await;
        pool_trash::mark_copies_home(&family, &removed, &home);
        // A stopped library reads the file when it starts; the running ones take it back now.
        let (running, stopped) =
            pool_trash::running(&family, &back.linked, |place| self.own.ingest_for_path(place));
        let mut late = false;
        for (ingest, rel) in running {
            late |= ingest.restored(&rel).await.is_err();
        }
        FileOutcome::Done {
            changed: true,
            before: None,
            after: None,
            message: pool_trash::put_back_words(&back, stopped, late),
            trash: None,
        }
    }
}

/// What a write on a blocking thread needs; cloned into the gate's closure.
#[derive(Clone)]
struct Blocking {
    own: Arc<OwnLibraryService>,
    family: Option<Arc<FamilyPool>>,
    library: LibraryStore,
    journal: Arc<EditJournal>,
    room: MemRoom,
    clock: Arc<dyn ManageClock>,
    runtime: Handle,
    extractor: Arc<dyn Extractor>,
}

impl Blocking {
    fn write(&self, passes: &PassSet, task: &FileTask) -> Result<FileOutcome, GatedFsError> {
        match &task.job {
            Job::Remove => return self.remove(passes, task),
            Job::Restore { trash, .. } => return self.restore(passes, task, trash),
            _ => {}
        }
        let abs = task.abs.as_path();
        let stat = match gated_fs::stat(passes, abs) {
            Ok(stat) => stat,
            Err(error) => return gate_failure(error),
        };
        if let Some((size, mtime_ns)) = task.expect
            && (stat.size, stat.mtime_ns) != (size, mtime_ns)
        {
            return Ok(FileOutcome::failed(words::STAMP, error_kind::STALE));
        }
        if let Some(pool) = &task.pool
            && copies::diverged(passes, pool, abs)
        {
            return Ok(FileOutcome::Skipped {
                message: words::DIVERGED.to_string(),
                kind: error_kind::COPY_CHANGED,
            });
        }
        let Ok((current, recorded)) = tag_write::read_back_dated(passes, &*self.extractor, abs) else {
            return Ok(FileOutcome::failed(words::UNREADABLE, error_kind::UNREADABLE));
        };
        let fields = match fields_for(&task.job, task.item.sk, &current) {
            Fields::Write(fields) => fields,
            Fields::Nothing => {
                return Ok(FileOutcome::Done {
                    changed: false,
                    before: None,
                    after: None,
                    message: None,
                    trash: None,
                });
            }
            Fields::ChangedSince => {
                return Ok(FileOutcome::Skipped {
                    message: words::CHANGED_SINCE.to_string(),
                    kind: error_kind::CHANGED_SINCE,
                });
            }
            Fields::Refused(message) => {
                return Ok(FileOutcome::Failed {
                    message,
                    kind: error_kind::WRITE,
                });
            }
        };
        let before = to_value(&tag_write::before_of(&current, &fields, &recorded));
        let setting = tag_write::set_to_value(&fields);
        if let Err(message) = self.record_plan(task.item.pk, &before, &setting) {
            return Ok(FileOutcome::Failed {
                message,
                kind: error_kind::WRITE,
            });
        }
        let guard = MemGuard::new(self.room.clone(), Arc::clone(&self.clock), task.stop.clone());
        let committed = {
            let _armed = self.journal.arm(&task.run, task.item.pk, task.batch.is_some());
            let save_guard: Arc<dyn SaveGuard> = guard.clone();
            let mut apply = |file: &mut TagFile| tag_write::apply_set(file, &fields);
            tag_commit::with_run_scope(
                RunScope {
                    stop: task.stop.clone(),
                },
                || {
                    tag_commit::with_save_guard(save_guard, || {
                        report::with_origin(Origin::run(&task.run), || match &task.batch {
                            Some(hold) => report::with_batch(hold, || {
                                tag_commit::commit_tags(passes, &task.run, abs, &mut apply)
                            }),
                            None => tag_commit::commit_tags(passes, &task.run, abs, &mut apply),
                        })
                    })
                },
            )
        };
        let read_after = || {
            tag_write::read_back(passes, &*self.extractor, abs)
                .ok()
                .map(|values| to_value(&tag_write::pick(&values, &fields)))
        };
        match committed {
            Ok(Committed::Unchanged) => Ok(FileOutcome::Done {
                changed: false,
                before: Some(before),
                after: Some(to_value(&tag_write::pick(&current, &fields))),
                message: None,
                trash: None,
            }),
            Ok(Committed::Written(_)) => {
                let message = if task.item.role == role::POOL {
                    self.pool_links(passes, task, &stat)
                } else {
                    None
                };
                let after = read_after().unwrap_or(setting);
                Ok(FileOutcome::Done {
                    changed: true,
                    before: Some(before),
                    after: Some(after),
                    message,
                    trash: None,
                })
            }
            Err(error) => commit_end(
                error,
                guard.short(),
                task.stop.is_cancelled(),
                before,
                setting,
                read_after,
            ),
        }
    }

    /// Records, durably and before the write, what the file holds and what is being set.
    fn record_plan(&self, pk: i64, before: &Value, setting: &Value) -> Result<(), String> {
        let store = (self.library)().ok_or_else(|| words::NOT_READY.to_string())?;
        let (before, setting) = (before.clone(), setting.clone());
        self.runtime
            .block_on(store.write_with(WriteOptions { durable: true }, move |ctx| {
                ledger::record_plan(ctx, pk, &before, &setting)?;
                Ok(())
            }))
            .map_err(|error| error.to_string())
    }

    /// Each member's link to a rewritten pool file takes the new file in its own library. The
    /// pool file itself has no library row. Answers the words to show when one did not.
    fn pool_links(&self, passes: &PassSet, task: &FileTask, before: &FileStat) -> Option<String> {
        let family = self.family.as_ref()?;
        let mut late = false;
        for link in copies::links_of(passes, family, &task.abs) {
            let Some((ingest, rel)) = self.own.ingest_for_path(&link) else {
                continue;
            };
            let replaced = self.runtime.block_on(ingest.replaced_as(
                &rel,
                report::fs_stat(before),
                Origin::run(&task.run),
            ));
            late |= replaced.is_err();
        }
        late.then(|| words::SHORTLY.to_string())
    }

    fn remove(&self, passes: &PassSet, task: &FileTask) -> Result<FileOutcome, GatedFsError> {
        let Some(place) = &task.place else {
            return Ok(FileOutcome::failed(
                words::NOT_SUPPORTED,
                error_kind::NOT_SUPPORTED,
            ));
        };
        let trash = remove::trash_rel(&task.run, &place.rel);
        match remove::settle_move(passes, &task.abs, &remove::abs_of(&place.root, &trash)) {
            Err(error) => gate_failure(error),
            Ok(Moved::Missing) => Ok(FileOutcome::failed(words::MISSING, error_kind::MISSING)),
            Ok(Moved::Taken) => Ok(FileOutcome::failed(words::TRASH_TAKEN, error_kind::WRITE)),
            Ok(Moved::Done) => {
                let committed = match self.own.ingest_of(place.lib) {
                    Some(ingest) => self.runtime.block_on(ingest.removed(&place.rel)).is_ok(),
                    None => false,
                };
                Ok(FileOutcome::Done {
                    changed: true,
                    before: None,
                    after: None,
                    message: (!committed).then(|| words::SHORTLY.to_string()),
                    trash: Some(trash.into_bytes()),
                })
            }
        }
    }

    fn restore(
        &self,
        passes: &PassSet,
        task: &FileTask,
        trash: &LibPath,
    ) -> Result<FileOutcome, GatedFsError> {
        let Some(place) = &task.place else {
            return Ok(FileOutcome::failed(
                words::NOT_SUPPORTED,
                error_kind::NOT_SUPPORTED,
            ));
        };
        match remove::settle_move(passes, &remove::abs_of(&place.root, trash), &task.abs) {
            Err(error) => gate_failure(error),
            Ok(Moved::Missing) => Ok(FileOutcome::failed(words::NOT_IN_TRASH, error_kind::NOT_IN_TRASH)),
            Ok(Moved::Taken) => Ok(FileOutcome::failed(words::PLACE_TAKEN, error_kind::PLACE_TAKEN)),
            Ok(Moved::Done) => {
                let committed = match self.own.ingest_of(place.lib) {
                    Some(ingest) => self.runtime.block_on(ingest.restored(&place.rel)).is_ok(),
                    None => false,
                };
                Ok(FileOutcome::Done {
                    changed: true,
                    before: None,
                    after: None,
                    message: (!committed).then(|| words::SHORTLY.to_string()),
                    trash: None,
                })
            }
        }
    }
}

/// The path an item's bytes name (pool files and members' copies keep their absolute path).
pub fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}
