//! One library root's passes: requests merged into one pending pass, a pass at a time, each
//! pass listing, diffing (by path, then by size, time and name), reading on the pass's slots with
//! results committed in batches of 500 under the generation guard, then one reconcile; the
//! reread trickle (racy rows, parse-deadline retries, stale keys); the quick-scan, hold and probe
//! timers.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "scanner worker wake and settings watch; holds no gate lock"
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use octo_core::settings::OwnLibrarySettings;
use octo_library::LibPath;
use octo_library::facts::SongFacts;
use octo_library::ids::IdSource;
use octo_library::matcher::Branch;
use octo_library::read::{
    Container, DeriveInput, Deriver, Extractor, RawRead, ReadError, StoredRaw, extract_key,
};
use octo_library::rules::{LibraryRules, NavidromeSettings, NavidromeVersion, table_for};
use octo_store::{RowError, Store, StoreError};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use super::clock::Clock;
use super::error::LibraryError;
use super::id_moves::{self, Origin, Unit};
use super::kinds::{IdOrigin, PassKind, PassPhase, ReadErrorKind, Taint};
use super::meta::{self, LastWholePass, MAX_WITNESS_RESERVE, MAX_WITNESSES, Witness, WitnessSet};
use super::pending_move;
use super::proof::{self, Proof, ProofCounts};
use super::reconcile::{self, ReconcileInput, ReconcileOutput};
use super::rows::{self, NewSong, TaintWrite};
use super::seam::{RootSeam, is_not_found};
use super::seam_types::{FsStat, SeamError, SlotClass, from_stored};
use super::skips::SkipRules;
use super::state::{LibraryStateCell, Mounted, PassEnd, PassNow};
use super::timer::Timer;
use super::upkeep;
use super::walk::{self, Listing, WalkStop};
use super::witness_copy::WitnessTracker;
use crate::services::gate::file_lock::{FileKey, file_locks};

/// How long the upkeep waits after a failed write before it goes on.
const UPKEEP_RETRY: Duration = Duration::from_secs(30);
/// Rows per read batch.
pub const BATCH: usize = 500;
/// Rows one reread pass takes; it queues another when more are due.
pub const REREAD_CAP: usize = 500;

/// How an album's dates are set (Navidrome 0.64.2 and 0.65.0 differ).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumDates {
    /// 0.64.2: `created_utc` is the oldest song's birth time.
    OldestBirth,
    /// 0.65.0: `created_utc` is the oldest song's creation, `birth_utc` the oldest birth.
    OldestCreatedAndBirth,
}

/// What a pass of one root reads with: the extractor, the derivation, the library's Navidrome
/// settings, rules and version, its skips, and where the root sits in Navidrome's library.
pub struct ReaderSet {
    pub extractor: Arc<dyn Extractor>,
    pub deriver: Arc<dyn Deriver>,
    pub settings: NavidromeSettings,
    pub rules: LibraryRules,
    pub version: Option<NavidromeVersion>,
    pub skips: SkipRules,
    pub navidrome_library_id: i64,
    pub navidrome_prefix: LibPath,
    pub derive_key: String,
    pub album_dates: AlbumDates,
    /// Whether commits through this reader set record id moves and pair with Octo's matcher
    /// tiers: true when the server started in Octo mode. A Navidrome-mode library keeps
    /// Navidrome's rules and records nothing.
    pub octo_ids: bool,
}

impl std::fmt::Debug for ReaderSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReaderSet")
            .field("version", &self.version)
            .field("derive_key", &self.derive_key)
            .field("octo_ids", &self.octo_ids)
            .finish_non_exhaustive()
    }
}

impl ReaderSet {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        extractor: Arc<dyn Extractor>,
        deriver: Arc<dyn Deriver>,
        settings: NavidromeSettings,
        rules: LibraryRules,
        version: Option<NavidromeVersion>,
        skips: SkipRules,
        navidrome_library_id: i64,
        navidrome_prefix: LibPath,
    ) -> ReaderSet {
        let derive_key = deriver.derive_key(&settings, &rules);
        let table_version = table_for(version)
            .table()
            .map_or(octo_library::rules::RULE_TABLES[0].version, |t| t.version);
        let album_dates = if table_version >= NavidromeVersion::new(0, 65, 0) {
            AlbumDates::OldestCreatedAndBirth
        } else {
            AlbumDates::OldestBirth
        };
        ReaderSet {
            extractor,
            deriver,
            settings,
            rules,
            version,
            skips,
            navidrome_library_id,
            navidrome_prefix,
            derive_key,
            album_dates,
            octo_ids: version.is_none(),
        }
    }

    /// The same readers with the startup mode's answer for [`ReaderSet::octo_ids`].
    #[must_use]
    pub fn with_octo_ids(mut self, on: bool) -> ReaderSet {
        self.octo_ids = on;
        self
    }

    pub fn navidrome_path(&self, path: &LibPath) -> LibPath {
        if self.navidrome_prefix.is_root() {
            path.clone()
        } else {
            self.navidrome_prefix.join(path)
        }
    }

    /// The extract key the current reader gives this file name.
    pub fn extract_key_for(&self, path: &LibPath) -> Option<String> {
        let container = self.extractor.container_of(path)?;
        Some(extract_key(container, self.extractor.extract_version(container)))
    }

    fn derive(&self, raw: &RawRead, path: &LibPath) -> Result<SongFacts, ReadError> {
        self.deriver.derive(
            &DeriveInput {
                raw,
                navidrome_path: &self.navidrome_path(path),
                navidrome_library_id: self.navidrome_library_id,
            },
            &self.settings,
            &self.rules,
        )
    }
}

/// One file read (or taken from a stored read) and derived.
#[derive(Clone, Debug)]
pub struct ReadFile {
    pub lib: i64,
    pub path: LibPath,
    /// The stat the read was taken at.
    pub stat: FsStat,
    pub raw: RawRead,
    pub stored: StoredRaw,
    pub facts: SongFacts,
    pub extract_key: String,
    pub derive_key: String,
    pub read_at_ms: i64,
    pub racy: bool,
    /// Taken from a stored read (the size, time and name match, a derive-key change) with no
    /// file read.
    pub reused: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ReadFailure {
    /// The root did not answer (or the open failed: `Io`).
    #[error(transparent)]
    Seam(SeamError),
    /// The handle or the path stat'd differently after the read.
    #[error("the file changed while it was read")]
    Unstable,
    /// Size 0: waits for the next pass.
    #[error("the file is empty")]
    Empty,
    #[error(transparent)]
    Read(ReadError),
}

fn same_file(a: &FsStat, b: &FsStat) -> bool {
    a.size == b.size
        && a.mtime_ns == b.mtime_ns
        && a.ctime_ns == b.ctime_ns
        && a.dev == b.dev
        && a.ino == b.ino
}

/// The racy rule: a modification time within the window of the read, or after it.
pub fn is_racy(mtime_ns: i64, read_at_ms: i64, window: Duration) -> bool {
    let window_ms = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
    mtime_ns.div_euclid(1_000_000) >= read_at_ms.saturating_sub(window_ms)
}

/// When a racy row may be read again: the window after its read and after its modification
/// time, except that a time more than the window ahead of the read (a share with a wrong clock)
/// is waited out from the read time only.
pub fn racy_due_ms(mtime_ns: i64, read_at_ms: i64, window: Duration) -> i64 {
    let window_ms = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
    let mtime_ms = mtime_ns.div_euclid(1_000_000);
    if mtime_ms - read_at_ms > window_ms {
        read_at_ms + window_ms
    } else {
        read_at_ms.max(mtime_ms) + window_ms
    }
}

enum Job {
    Open(std::io::Error),
    Done {
        read: Result<RawRead, ReadError>,
        expired: bool,
        handle_after: std::io::Result<FsStat>,
        path_after: std::io::Result<FsStat>,
    },
}

/// Reads one file through the seam's counted handle on `class` slots, re-states the
/// handle and the path after, sets `read_at` and `racy`, derives and so gives
/// the track PID.
pub async fn read_one(
    seam: &RootSeam,
    readers: &ReaderSet,
    class: SlotClass,
    lib: i64,
    path: &LibPath,
    stat: FsStat,
) -> Result<ReadFile, ReadFailure> {
    if stat.size == 0 {
        return Err(ReadFailure::Empty);
    }
    if seam.reads_stopped() {
        return Err(ReadFailure::Read(ReadError::transient(
            "reading stopped after four reads never finished",
        )));
    }
    let Some(container) = readers.extractor.container_of(path) else {
        return Err(ReadFailure::Read(ReadError::permanent(
            "not a file Navidrome reads",
        )));
    };
    let key = extract_key(container, readers.extractor.extract_version(container));
    let extractor = Arc::clone(&readers.extractor);
    let job_path = path.clone();
    let job = seam
        .run(class, true, move |ctx| {
            let mut file = match ctx.open(&job_path) {
                Ok(file) => file,
                Err(error) => return Job::Open(error),
            };
            // The extractor reads the tags (and feeds ffprobe) from this handle; an in-place tag
            // write of the same file waits until the read is done.
            let header = file_locks().shared_blocking(FileKey {
                dev: stat.dev,
                ino: stat.ino,
            });
            let read = extractor.extract(&mut file, &job_path, stat.size, ctx.budget());
            drop(header);
            let expired = ctx.budget().expired();
            let handle_after = file.stat();
            let path_after = ctx.stat(&job_path);
            Job::Done {
                read,
                expired,
                handle_after,
                path_after,
            }
        })
        .await;
    let (read, expired, handle_after, path_after) = match job {
        Ok(Job::Done {
            read,
            expired,
            handle_after,
            path_after,
        }) => (read, expired, handle_after, path_after),
        Ok(Job::Open(error)) => return Err(ReadFailure::Seam(SeamError::Io(error))),
        Err(SeamError::ParseDeadline) => return Err(ReadFailure::Read(ReadError::deadline())),
        Err(SeamError::Panicked) => {
            return Err(ReadFailure::Read(ReadError::transient(
                "the read failed unexpectedly",
            )));
        }
        Err(other) => return Err(ReadFailure::Seam(other)),
    };
    if expired {
        return Err(ReadFailure::Read(ReadError::deadline()));
    }
    let raw = read.map_err(ReadFailure::Read)?;
    let stable = matches!(&handle_after, Ok(after) if same_file(after, &stat))
        && matches!(&path_after, Ok(after) if same_file(after, &stat));
    if !stable {
        return Err(ReadFailure::Unstable);
    }
    let read_at_ms = seam.clock().now_ms();
    let racy = is_racy(stat.mtime_ns, read_at_ms, seam.config().racy_window);
    let facts = readers.derive(&raw, path).map_err(ReadFailure::Read)?;
    let stored = raw.stored();
    Ok(ReadFile {
        lib,
        path: path.clone(),
        stat,
        raw,
        stored,
        facts,
        extract_key: key,
        derive_key: readers.derive_key.clone(),
        read_at_ms,
        racy,
        reused: false,
    })
}

/// A file taken from a stored read, with no file read: the size, time and name match, a derive-key change,
/// a pending file of an earlier attempt of the pass.
pub fn rederive(
    readers: &ReaderSet,
    lib: i64,
    path: &LibPath,
    stat: FsStat,
    raw: RawRead,
    extract_key: String,
    read_at_ms: i64,
    racy: bool,
) -> Result<ReadFile, ReadError> {
    let facts = readers.derive(&raw, path)?;
    let stored = raw.stored();
    Ok(ReadFile {
        lib,
        path: path.clone(),
        stat,
        raw,
        stored,
        facts,
        extract_key,
        derive_key: readers.derive_key.clone(),
        read_at_ms,
        racy,
        reused: true,
    })
}

/// What `accept-root` asks of a whole pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AcceptMode {
    #[default]
    No,
    /// Run the pass and show its counts; accept nothing.
    Preview,
    /// Run the pass; if it does not prove by itself, its listing becomes the library.
    Apply,
}

/// How a watcher pass leaves its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMark {
    /// Fired at the cap: the window stays open.
    Open,
    /// Fired after the quiet wait: the window closes.
    Closes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassRequest {
    Whole {
        full: bool,
        accept: AcceptMode,
    },
    Watcher {
        targets: BTreeSet<LibPath>,
        window: WindowMark,
    },
    Reread,
}

#[derive(Default)]
struct Pending {
    whole: Option<(bool, AcceptMode)>,
    watcher: Option<(BTreeSet<LibPath>, WindowMark)>,
    reread: bool,
    /// A whole pass took over a watcher request that closes the window.
    closes_window: bool,
}

impl Pending {
    fn add(&mut self, request: PassRequest) {
        match request {
            PassRequest::Whole { full, accept } => {
                let (was_full, was_accept) = self.whole.unwrap_or((false, AcceptMode::No));
                self.whole = Some((full || was_full, accept.max(was_accept)));
            }
            PassRequest::Watcher { targets, window } => {
                let entry = self.watcher.get_or_insert_with(|| (BTreeSet::new(), window));
                entry.0.extend(targets);
                entry.1 = window;
            }
            PassRequest::Reread => self.reread = true,
        }
    }

    fn take(&mut self) -> Option<PassRequest> {
        if let Some((full, accept)) = self.whole.take() {
            // A whole pass covers every watcher target; the window mark carries.
            if let Some((_, WindowMark::Closes)) = self.watcher.take() {
                self.closes_window = true;
            }
            return Some(PassRequest::Whole { full, accept });
        }
        if let Some((targets, window)) = self.watcher.take() {
            return Some(PassRequest::Watcher { targets, window });
        }
        if std::mem::take(&mut self.reread) {
            return Some(PassRequest::Reread);
        }
        None
    }

    fn is_empty(&self) -> bool {
        self.whole.is_none() && self.watcher.is_none() && !self.reread
    }
}

/// What a phase hook tells the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookAction {
    Continue,
    /// Stop here as a restart would: what is committed stays, the pass stays unfinished.
    Stop,
}

pub type PhaseHook = Arc<dyn Fn(PassPhase) -> Pin<Box<dyn Future<Output = HookAction> + Send>> + Send + Sync>;

/// What the library's owner runs around passes: before a whole pass lists, and after every
/// pass, inside the loop (the next pass waits for it).
#[async_trait::async_trait]
pub trait PassHooks: Send + Sync {
    /// Any listing pass begins: before it records its start and before it reads the paths the
    /// library's open moves and replacements hold.
    async fn pass_starting(&self) {}
    /// A whole pass begins; the value comes back to `pass_done` with that pass.
    async fn whole_starting(&self) -> Option<i64>;
    /// A pass ended or stopped; `whole_mark` is what `whole_starting` gave a whole pass.
    async fn pass_done(
        &self,
        request: &PassRequest,
        result: &Result<PassOutcome, PassError>,
        whole_mark: Option<i64>,
    );
}

/// The card's counts for `accept-root`: "N files here, K of M known songs found".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RootCounts {
    pub files_here: u64,
    pub known_found: u64,
    pub known: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PassOutcome {
    pub end: PassEnd,
    pub proof: String,
    pub listed: u64,
    pub read: u64,
    pub reused: u64,
    pub inserted: u64,
    pub revived: u64,
    pub branches: Vec<Branch>,
    pub marked: u64,
    pub held: u64,
    pub purged: u64,
    pub accepted: bool,
    pub root: RootCounts,
    /// An apply that found other counts than the admin confirmed ran as a preview; these are
    /// the counts it found.
    pub accept_mismatch: Option<RootCounts>,
    pub unreadable: Vec<(LibPath, String)>,
    pub raw_cut: Vec<LibPath>,
    /// Files still wait for a whole pass to judge their PID group's absences.
    pub unfinished: bool,
    /// A whole proof pass is asked for (watcher witnesses gone, held absences).
    pub ask_whole: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum PassError {
    /// The root stopped answering; nothing was marked and the pass stays unfinished.
    #[error("the music folder stopped answering: {0}")]
    Seam(SeamError),
    #[error("the pass was stopped")]
    Stopped,
    #[error(transparent)]
    Store(StoreError),
    #[error(transparent)]
    Library(LibraryError),
}

/// What a scanner is built from; one per library root.
pub struct ScanDeps {
    pub lib: i64,
    pub store: Store,
    pub state: LibraryStateCell,
    pub clock: Arc<dyn Clock>,
    pub timer: Arc<dyn Timer>,
    pub seam: Arc<RootSeam>,
    pub readers: Arc<ReaderSet>,
    pub ids: Box<dyn IdSource>,
    /// Ids held outside the store (the id registry's).
    pub reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub settings: watch::Receiver<OwnLibrarySettings>,
}

struct Timers {
    /// Timer time the last whole pass ended (or the scanner started).
    last_whole_end: Duration,
    hold_due: Option<Duration>,
    probe_due: Option<Duration>,
    /// Witnesses the probe found back, until a pass ends proven.
    asked: BTreeSet<LibPath>,
    probe_turn: usize,
}

struct Inner {
    lib: i64,
    store: Store,
    state: LibraryStateCell,
    clock: Arc<dyn Clock>,
    timer: Arc<dyn Timer>,
    seam: Arc<RootSeam>,
    readers: Mutex<Arc<ReaderSet>>,
    ids: Arc<Mutex<Box<dyn IdSource>>>,
    reserved: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    settings: Mutex<watch::Receiver<OwnLibrarySettings>>,
    pending: Mutex<Pending>,
    wake: Notify,
    /// The first whole pass after start closes a watcher window left open by a restart.
    whole_since_start: AtomicBool,
    hook: Mutex<Option<PhaseHook>>,
    hooks: Mutex<Option<Arc<dyn PassHooks>>>,
    /// What `whole_starting` gave the whole pass running now.
    whole_mark: Mutex<Option<i64>>,
    /// The counts an asked-for apply must still find.
    accept_expect: Mutex<Option<RootCounts>>,
    timers: Mutex<Timers>,
    /// New files whose parse ran past its deadline, read once more by the next reread pass.
    retry_new: Mutex<BTreeMap<LibPath, FsStat>>,
    /// Set while the last listing pass is the library's first scan: the songs it finds count as
    /// added when their files were made, not now.
    first_scan: AtomicBool,
    /// Shared witness tracker for durable copy updates and Octo-change sequencing.
    witness_tracker: Mutex<Option<Arc<WitnessTracker>>>,
    /// Called after every commit this scanner makes.
    after_commit: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Runs between a batch's rows commit and its album refresh commit.
    #[cfg(test)]
    between_commits: Mutex<Option<PhaseHook>>,
}

/// One library root's scanner; `Clone` shares it.
#[derive(Clone)]
pub struct Scanner {
    inner: Arc<Inner>,
}

/// The meta key of a root's open watcher window: `{"first_pass": n}`.
pub fn watch_window_key(lib: i64) -> String {
    format!("watch_window:{lib}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct WatchWindow {
    pub first_pass: i64,
}

/// A row as the diff reads it.
#[derive(Clone, Debug)]
pub struct KnownRow {
    pub sk: i64,
    pub path: Option<LibPath>,
    pub size: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub dev: i64,
    pub ino: i64,
    pub extract_key: String,
    pub derive_key: String,
    pub racy: bool,
    pub read_at: Option<i64>,
    pub error_kind: Option<ReadErrorKind>,
    pub taint: Option<Taint>,
    pub taint_pass: Option<i64>,
    pub track_pid: String,
    pub raw_cut: bool,
    pub has_raw: bool,
    pub generation: i64,
}

const KNOWN_ROW_COLS: &str = "sk, rel_path, size, mtime_ns, ctime_ns, dev, ino, extract_key, derive_key, racy, \
     read_at, read_error_kind, taint, taint_pass, track_pid, raw_cut, raw IS NOT NULL, generation";

fn map_known_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<KnownRow> {
    Ok(KnownRow {
        sk: row.get(0)?,
        path: row.get::<_, Option<Vec<u8>>>(1)?.map(LibPath::from_bytes),
        size: row.get(2)?,
        mtime_ns: row.get(3)?,
        ctime_ns: row.get(4)?,
        dev: row.get(5)?,
        ino: row.get(6)?,
        extract_key: row.get(7)?,
        derive_key: row.get(8)?,
        racy: row.get(9)?,
        read_at: row.get(10)?,
        error_kind: row.get(11)?,
        taint: row.get(12)?,
        taint_pass: row.get(13)?,
        track_pid: row.get(14)?,
        raw_cut: row.get(15)?,
        has_raw: row.get(16)?,
        generation: row.get(17)?,
    })
}

fn known_rows(conn: &Connection, lib: i64) -> rusqlite::Result<Vec<KnownRow>> {
    let mut statement = conn.prepare(&format!("SELECT {KNOWN_ROW_COLS} FROM song WHERE lib = ?1"))?;
    let rows = statement.query_map([lib], map_known_row)?;
    rows.collect()
}

fn collapse_targets(targets: &[LibPath]) -> Vec<LibPath> {
    let mut sorted: Vec<LibPath> = targets.to_vec();
    sorted.sort_by(|a, b| a.as_bytes().len().cmp(&b.as_bytes().len()).then_with(|| a.cmp(b)));
    let mut kept: Vec<LibPath> = Vec::with_capacity(sorted.len());
    for target in sorted {
        if !kept.iter().any(|ancestor| target.starts_with(ancestor)) {
            kept.push(target);
        }
    }
    kept
}

pub(crate) fn known_rows_scoped(
    conn: &Connection,
    lib: i64,
    targets: &[LibPath],
) -> rusqlite::Result<(Vec<KnownRow>, BTreeSet<String>)> {
    if targets.is_empty() || targets.iter().any(LibPath::is_root) {
        let all = known_rows(conn, lib)?;
        let mut missing_pids = BTreeSet::new();
        for row in &all {
            if row.path.is_none() && !row.track_pid.is_empty() {
                missing_pids.insert(row.track_pid.clone());
            }
        }
        return Ok((all, missing_pids));
    }

    let collapsed = collapse_targets(targets);
    let mut by_sk: BTreeMap<i64, KnownRow> = BTreeMap::new();
    let mut exact_stmt = conn.prepare(&format!(
        "SELECT {KNOWN_ROW_COLS} FROM song WHERE lib = ?1 AND rel_path = ?2"
    ))?;
    let mut prefix_stmt = conn.prepare(&format!(
        "SELECT {KNOWN_ROW_COLS} FROM song WHERE lib = ?1 AND rel_path IS NOT NULL AND rel_path >= ?2 AND rel_path < ?3"
    ))?;
    for target in &collapsed {
        let raw = target.as_bytes();
        for row in exact_stmt.query_map(params![lib, raw], map_known_row)? {
            let row = row?;
            by_sk.insert(row.sk, row);
        }
        let mut lower = Vec::with_capacity(raw.len() + 1);
        lower.extend_from_slice(raw);
        lower.push(b'/');
        let mut upper = Vec::with_capacity(raw.len() + 1);
        upper.extend_from_slice(raw);
        upper.push(b'/' + 1);
        for row in prefix_stmt.query_map(params![lib, lower.as_slice(), upper.as_slice()], map_known_row)? {
            let row = row?;
            by_sk.insert(row.sk, row);
        }
    }

    let mut missing_stmt = conn.prepare(
        "SELECT DISTINCT track_pid FROM song WHERE lib = ?1 AND rel_path IS NULL AND track_pid <> ''",
    )?;
    let missing_pids: BTreeSet<String> = missing_stmt
        .query_map([lib], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;

    Ok((by_sk.into_values().collect(), missing_pids))
}

pub fn reread_candidates(
    conn: &Connection,
    lib: i64,
    now_ms: i64,
    window: Duration,
    readers: &ReaderSet,
    limit: usize,
) -> rusqlite::Result<Vec<(KnownRow, bool)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let window_ms = i64::try_from(window.as_millis()).unwrap_or(i64::MAX);
    let racy_read_cutoff = now_ms.saturating_sub(window_ms);
    let mut picked: Vec<(KnownRow, bool)> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();

    {
        let mut stmt = conn.prepare(&format!(
            "SELECT {KNOWN_ROW_COLS} FROM song
             WHERE lib = ?1 AND rel_path IS NOT NULL AND racy = 1
               AND read_at IS NOT NULL AND read_at <= ?2"
        ))?;
        let mut rows = stmt.query_map(params![lib, racy_read_cutoff], map_known_row)?;
        while let Some(row) = rows.next().transpose()? {
            let due = row
                .read_at
                .is_some_and(|read_at| now_ms >= racy_due_ms(row.mtime_ns, read_at, window));
            if due && seen.insert(row.sk) {
                picked.push((row, true));
                if picked.len() >= limit {
                    return Ok(picked);
                }
            }
        }
    }

    {
        let mut stmt = conn.prepare(&format!(
            "SELECT {KNOWN_ROW_COLS} FROM song
             WHERE lib = ?1 AND rel_path IS NOT NULL AND read_error_kind = 'deadline'"
        ))?;
        let mut rows = stmt.query_map([lib], map_known_row)?;
        while let Some(row) = rows.next().transpose()? {
            if seen.insert(row.sk) {
                picked.push((row, true));
                if picked.len() >= limit {
                    return Ok(picked);
                }
            }
        }
    }

    {
        let valid_keys: [String; 12] =
            Container::ALL.map(|c| extract_key(c, readers.extractor.extract_version(c)));
        let mut stmt = conn.prepare(&format!(
            "SELECT {KNOWN_ROW_COLS} FROM song
             WHERE lib = ?1 AND rel_path IS NOT NULL AND raw IS NOT NULL
               AND (
                 (derive_key <> ?2 AND read_error_kind IS NULL)
                 OR extract_key NOT IN (?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
               )"
        ))?;
        let mut rows = stmt.query_map(
            params![
                lib,
                &readers.derive_key,
                &valid_keys[0],
                &valid_keys[1],
                &valid_keys[2],
                &valid_keys[3],
                &valid_keys[4],
                &valid_keys[5],
                &valid_keys[6],
                &valid_keys[7],
                &valid_keys[8],
                &valid_keys[9],
                &valid_keys[10],
                &valid_keys[11],
            ],
            map_known_row,
        )?;
        while let Some(row) = rows.next().transpose()? {
            if seen.contains(&row.sk) {
                continue;
            }
            let Some(path) = row.path.as_ref() else {
                continue;
            };
            let extract_stale = readers
                .extract_key_for(path)
                .is_some_and(|key| row.has_raw && key != row.extract_key);
            let derive_stale =
                row.has_raw && row.derive_key != readers.derive_key && row.error_kind.is_none();
            if extract_stale {
                seen.insert(row.sk);
                picked.push((row, true));
            } else if derive_stale {
                let raw_cut = row.raw_cut;
                seen.insert(row.sk);
                picked.push((row, raw_cut));
            }
            if picked.len() >= limit {
                return Ok(picked);
            }
        }
    }

    Ok(picked)
}

/// The taint a re-read in place writes: a file changed at its row's own path leaves the proof
/// set as `seen` with pass `-1` (an in-place re-read), which an unproven pass does not turn
/// `unproven` (so a retag of every file outside is proven again by the next pass when most rows
/// match, while a single leftover file on a bare mount never proves by itself); an `unproven` row
/// stays so.
fn in_place_taint(row: &KnownRow) -> TaintWrite {
    if row.taint == Some(Taint::Unproven) {
        TaintWrite::Keep
    } else {
        TaintWrite::Set(Taint::Seen, -1)
    }
}

#[derive(Clone, Debug)]
enum Target {
    /// A present row whose file changed (or is racy, or failed transiently), read in place.
    Update {
        sk: i64,
        generation: i64,
        taint: TaintWrite,
        /// A racy row's one re-read: the row is clean after it whatever its time.
        clear_racy: bool,
    },
    /// A present row whose derive key is stale: derived again from its stored read.
    Rederive { sk: i64, generation: i64 },
    /// A path no present row holds (a missing row's claim on it is checked at commit).
    New,
    /// A new path that is an absent row's file by size, time and name: its stored read is taken.
    Reuse { from: i64 },
}

impl Target {
    /// The row this read writes when the row exists before the commit. A reuse takes an absent
    /// row's stored read into a new row (`commit_one` inserts it), so it has none: the new row
    /// joins the unit through `add_new`.
    fn row_key(&self) -> Option<i64> {
        match self {
            Target::Update { sk, .. } | Target::Rederive { sk, .. } => Some(*sk),
            Target::Reuse { .. } | Target::New => None,
        }
    }
}

#[derive(Clone, Debug)]
struct ReadJob {
    path: LibPath,
    stat: FsStat,
    target: Target,
}

#[derive(Default)]
struct BatchOut {
    touched: BTreeSet<i64>,
    inserted: BTreeSet<i64>,
    revived: BTreeSet<i64>,
    pending: Vec<ReadFile>,
    unreadable: Vec<(LibPath, String)>,
    raw_cut: Vec<LibPath>,
    deadline_new: Vec<(LibPath, FsStat)>,
    read: u64,
    reused: u64,
    /// Rows the current batch wrote, for its album refresh.
    batch_touched: Vec<i64>,
}

impl BatchOut {
    fn touch(&mut self, sk: i64) {
        self.touched.insert(sk);
        self.batch_touched.push(sk);
    }
}

/// The meta key a batch's rows commit sets and its album refresh commit clears.
pub fn album_refresh_pending_key(lib: i64) -> String {
    format!("album_refresh_pending:{lib}")
}

/// Finishes a batch whose rows commit landed and whose album refresh commit never ran: every
/// present song of `lib` has its album refreshed, the album moves are recorded as the refresh
/// commit records them (Octo mode), and the mark is cleared. Answers whether there was one.
pub fn recover_album_refresh(
    conn: &Connection,
    readers: &ReaderSet,
    lib: i64,
    now_ms: i64,
) -> Result<bool, LibraryError> {
    let key = album_refresh_pending_key(lib);
    if meta::get(conn, &key)?.is_none() {
        return Ok(false);
    }
    let songs: Vec<i64> = conn
        .prepare("SELECT sk FROM song WHERE lib = ?1 AND rel_path IS NOT NULL ORDER BY sk")?
        .query_map([lib], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    let mut unit = Unit::new();
    if readers.octo_ids {
        unit.add(conn, &songs)?;
    }
    rows::refresh_albums_without_artist_prune(conn, readers, lib, &songs, &[], now_ms)?;
    if readers.octo_ids {
        let recorded = id_moves::record(conn, &unit, now_ms)?;
        id_moves::emptied_albums(conn, &recorded.album_from, &Origin::scan(), now_ms)?;
    }
    conn.execute("DELETE FROM meta WHERE key = ?1", [&key])?;
    Ok(true)
}

/// Runs a closure in one write transaction; a library error other than SQL rolls it back and
/// comes out as itself.
pub(crate) async fn write_lib<T, F>(store: &Store, durable: bool, f: F) -> Result<T, PassError>
where
    F: FnOnce(&Connection) -> Result<T, LibraryError> + Send + 'static,
    T: Send + 'static,
{
    let slot: Arc<Mutex<Option<LibraryError>>> = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&slot);
    let run = move |ctx: &mut octo_store::WriteCtx<'_>| -> Result<T, StoreError> {
        let conn: &Connection = ctx;
        match f(conn) {
            Ok(value) => Ok(value),
            Err(LibraryError::Sql(error)) => Err(StoreError::Sql(error)),
            Err(other) => {
                *keep.lock() = Some(other);
                Err(StoreError::Refused("a library rule refused the write".to_owned()))
            }
        }
    };
    let result = store.write_with(octo_store::WriteOptions { durable }, run).await;
    match result {
        Ok(value) => Ok(value),
        Err(error) => match slot.lock().take() {
            Some(own) => Err(PassError::Library(own)),
            None => Err(PassError::Store(error)),
        },
    }
}

fn row_error(error: LibraryError) -> RowError {
    match error {
        LibraryError::Sql(error) => RowError::Sql(error),
        other => RowError::Own(other.to_string()),
    }
}

impl Scanner {
    pub fn new(deps: ScanDeps) -> Scanner {
        let now = deps.timer.now();
        Scanner {
            inner: Arc::new(Inner {
                lib: deps.lib,
                store: deps.store,
                state: deps.state,
                clock: deps.clock,
                timer: deps.timer,
                seam: deps.seam,
                readers: Mutex::new(deps.readers),
                ids: Arc::new(Mutex::new(deps.ids)),
                reserved: deps.reserved,
                settings: Mutex::new(deps.settings),
                pending: Mutex::new(Pending::default()),
                wake: Notify::new(),
                whole_since_start: AtomicBool::new(false),
                hook: Mutex::new(None),
                hooks: Mutex::new(None),
                whole_mark: Mutex::new(None),
                accept_expect: Mutex::new(None),
                timers: Mutex::new(Timers {
                    last_whole_end: now,
                    hold_due: None,
                    probe_due: None,
                    asked: BTreeSet::new(),
                    probe_turn: 0,
                }),
                retry_new: Mutex::new(BTreeMap::new()),
                first_scan: AtomicBool::new(false),
                witness_tracker: Mutex::new(None),
                after_commit: Mutex::new(None),
                #[cfg(test)]
                between_commits: Mutex::new(None),
            }),
        }
    }

    /// Attaches the service's shared [`WitnessTracker`].
    pub fn set_witness_tracker(&self, tracker: Option<Arc<WitnessTracker>>) {
        *self.inner.witness_tracker.lock() = tracker;
    }

    /// `hook` runs after every commit this scanner makes (the carry worker's wake).
    pub fn set_after_commit(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.inner.after_commit.lock() = Some(hook);
    }

    /// `hook` runs between each batch's rows commit and its album refresh commit; `Stop` ends
    /// the pass there as a restart would.
    #[cfg(test)]
    pub fn set_between_commits_hook(&self, hook: Option<PhaseHook>) {
        *self.inner.between_commits.lock() = hook;
    }

    fn witness_tracker(&self) -> Option<Arc<WitnessTracker>> {
        self.inner.witness_tracker.lock().clone()
    }

    pub fn lib(&self) -> i64 {
        self.inner.lib
    }

    pub fn seam(&self) -> &Arc<RootSeam> {
        &self.inner.seam
    }

    pub fn readers(&self) -> Arc<ReaderSet> {
        Arc::clone(&self.inner.readers.lock())
    }

    /// Passes started after this read with these readers (settings, rules or version changed).
    pub fn set_readers(&self, readers: Arc<ReaderSet>) {
        *self.inner.readers.lock() = readers;
        self.request(PassRequest::Reread);
    }

    fn settings(&self) -> OwnLibrarySettings {
        self.inner.settings.lock().borrow().clone()
    }

    pub fn set_phase_hook(&self, hook: Option<PhaseHook>) {
        *self.inner.hook.lock() = hook;
    }

    pub fn set_pass_hooks(&self, hooks: Option<Arc<dyn PassHooks>>) {
        *self.inner.hooks.lock() = hooks;
    }

    /// Asks for an accept-root pass that applies only while the root shows `expect`, the counts
    /// the admin confirmed; any other counts make it a preview (`PassOutcome::accept_mismatch`).
    pub fn request_accept(&self, expect: RootCounts) {
        *self.inner.accept_expect.lock() = Some(expect);
        self.request(PassRequest::Whole {
            full: false,
            accept: AcceptMode::Apply,
        });
    }

    /// Merges a request into the one pending pass (whole wins, watcher targets union).
    pub fn request(&self, request: PassRequest) {
        self.inner.pending.lock().add(request);
        self.inner.wake.notify_one();
    }

    pub fn has_pending(&self) -> bool {
        !self.inner.pending.lock().is_empty()
    }

    async fn hook(&self, phase: PassPhase) -> HookAction {
        let hook = self.inner.hook.lock().clone();
        match hook {
            Some(hook) => hook(phase).await,
            None => HookAction::Continue,
        }
    }

    fn set_phase(&self, phase: PassPhase) {
        self.inner.state.update(|state| {
            if let Some(pass) = &mut state.pass {
                pass.phase = phase;
            }
        });
    }

    fn committed(&self) {
        self.inner.state.update(|state| state.commits += 1);
        let hook = self.inner.after_commit.lock().clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The loop of one root, with the library's upkeep beside it, until `cancel`.
    pub async fn run(&self, cancel: CancellationToken) {
        tokio::join!(self.keep_up(&cancel), self.run_passes(&cancel));
    }

    /// Brings the library up to date; one that fails is tried again after [`UPKEEP_RETRY`].
    async fn keep_up(&self, cancel: &CancellationToken) {
        let work = async {
            while let Err(error) = upkeep::run(&self.inner.store, &|| self.committed()).await {
                tracing::warn!("own library: search and covers are not up to date yet: {error}");
                tokio::time::sleep(UPKEEP_RETRY).await;
            }
        };
        tokio::select! {
            () = cancel.cancelled() => {}
            () = work => {}
        }
    }

    /// Runs pending passes one at a time, and the quick-scan, hold, reread and probe timers,
    /// until `cancel`.
    async fn run_passes(&self, cancel: &CancellationToken) {
        // A start runs one whole pass; it closes a watcher window a restart left open.
        self.request(PassRequest::Whole {
            full: false,
            accept: AcceptMode::No,
        });
        // The breaker can open from any caller (ingest, a probe) while the loop sleeps; the
        // loop then plans its timers again, so the probe runs with nothing waiting.
        let mut seam_status = self.inner.seam.subscribe_status();
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let next = self.inner.pending.lock().take();
            if let Some(request) = next {
                let outcome = self.run_pass(request, cancel).await;
                self.after_pass(&outcome);
                continue;
            }
            let (at, what) = self.next_timer().await;
            let sleep = match at {
                Some(at) => self.inner.timer.sleep_until(at),
                None => Box::pin(std::future::pending()),
            };
            let breaker_now = self.inner.seam.breaker();
            tokio::select! {
                () = cancel.cancelled() => return,
                () = self.inner.wake.notified() => {}
                // The status guard ends inside this future, so none is held while a timer's work awaits.
                still_open = async {
                    seam_status.wait_for(|status| status.breaker != breaker_now).await.is_ok()
                } => {
                    if !still_open {
                        return;
                    }
                }
                () = sleep => self.on_timer(what).await,
            }
        }
    }

    fn after_pass(&self, outcome: &Result<PassOutcome, PassError>) {
        let now = self.inner.timer.now();
        let settings = self.settings();
        let mut timers = self.inner.timers.lock();
        match outcome {
            Ok(done) => {
                if done.end.kind == PassKind::Whole {
                    timers.last_whole_end = now;
                    if done.end.proven {
                        timers.asked.clear();
                        timers.hold_due = None;
                    }
                }
                if done.held > 0 {
                    timers.hold_due = Some(now + settings.effective_proof_retry());
                }
                if done.ask_whole {
                    drop(timers);
                    self.request(PassRequest::Whole {
                        full: false,
                        accept: AcceptMode::No,
                    });
                }
            }
            Err(PassError::Seam(_)) => {
                timers.probe_due = Some(now + settings.effective_proof_retry());
            }
            Err(error) => {
                tracing::warn!("own library: pass stopped: {error}");
            }
        }
    }

    async fn next_timer(&self) -> (Option<Duration>, TimerKind) {
        let settings = self.settings();
        let now = self.inner.timer.now();
        let mut best: (Option<Duration>, TimerKind) = (None, TimerKind::Quick);
        let mut consider = |at: Duration, kind: TimerKind| {
            if best.0.is_none_or(|current| at < current) {
                best = (Some(at), kind);
            }
        };
        {
            let timers = self.inner.timers.lock();
            if let Some(interval) = settings.effective_quick_scan() {
                consider(timers.last_whole_end + interval, TimerKind::Quick);
            }
            if let Some(at) = timers.hold_due {
                consider(at, TimerKind::Hold);
            }
            let probing =
                self.inner.seam.breaker().is_some() || self.inner.state.get().mounted == Mounted::Unproven;
            if probing {
                let at = timers.probe_due.unwrap_or(now + settings.effective_proof_retry());
                consider(at, TimerKind::Probe);
            }
        }
        if let Some(due_ms) = self.next_reread_due().await {
            let wait_ms = (due_ms - self.inner.clock.now_ms()).max(0);
            consider(now + Duration::from_millis(wait_ms as u64), TimerKind::Reread);
        }
        best
    }

    async fn next_reread_due(&self) -> Option<i64> {
        let lib = self.inner.lib;
        let window = self.inner.seam.config().racy_window;
        let rows = self
            .inner
            .store
            .read(move |conn| {
                let mut statement = conn.prepare_cached(
                    "SELECT mtime_ns, read_at FROM song
                     WHERE lib = ?1 AND rel_path IS NOT NULL AND racy = 1 AND read_at IS NOT NULL",
                )?;
                let rows = statement
                    .query_map([lib], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let deadline: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path IS NOT NULL
                         AND read_error_kind = 'deadline')",
                    [lib],
                    |row| row.get(0),
                )?;
                Ok((rows, deadline))
            })
            .await
            .ok()?;
        let (racy, deadline) = rows;
        let mut due = racy
            .iter()
            .map(|(mtime, read_at)| racy_due_ms(*mtime, *read_at, window))
            .min();
        if deadline || !self.inner.retry_new.lock().is_empty() {
            due = Some(self.inner.clock.now_ms());
        }
        due
    }

    async fn on_timer(&self, what: TimerKind) {
        match what {
            TimerKind::Quick | TimerKind::Hold => {
                self.inner.timers.lock().hold_due = None;
                if what == TimerKind::Quick {
                    self.inner.timers.lock().last_whole_end = self.inner.timer.now();
                }
                self.request(PassRequest::Whole {
                    full: false,
                    accept: AcceptMode::No,
                });
            }
            TimerKind::Reread => self.request(PassRequest::Reread),
            TimerKind::Probe => {
                let settings = self.settings();
                self.inner.timers.lock().probe_due =
                    Some(self.inner.timer.now() + settings.effective_proof_retry());
                self.probe().await;
            }
        }
    }

    /// One probe: with the breaker open, a call of the kind that opened it (a witness's
    /// first block, a witness's stat, or the root's listing; with no witness, the same kind of
    /// call on the root); its answer in time closes the breaker and a whole pass follows. On an
    /// unproven root with witnesses, a witness back at its size and time asks one proof pass.
    pub async fn probe(&self) {
        let lib = self.inner.lib;
        let stored = self
            .inner
            .store
            .read(move |conn| Ok(meta::witnesses(conn, lib).ok().flatten()))
            .await
            .ok()
            .flatten();
        let list = match &stored {
            Some(WitnessSet::List(list)) if !list.is_empty() => list.clone(),
            _ => Vec::new(),
        };
        let turn = {
            let mut timers = self.inner.timers.lock();
            timers.probe_turn += 1;
            timers.probe_turn
        };
        let witness = (!list.is_empty()).then(|| list[turn % list.len()].clone());
        let seam = &self.inner.seam;
        if let Some(kind) = seam.breaker() {
            let root = LibPath::root();
            let _ = match (kind, &witness) {
                (super::seam_types::CallKind::Read, Some(w)) => {
                    seam.read_block(SlotClass::Probe, &w.path).await.map(|_| ())
                }
                (super::seam_types::CallKind::Stat, Some(w)) => {
                    seam.stat(SlotClass::Probe, &w.path).await.map(|_| ())
                }
                (super::seam_types::CallKind::Stat, None) => {
                    seam.stat(SlotClass::Probe, &root).await.map(|_| ())
                }
                (super::seam_types::CallKind::Read, None) => self.probe_first_file().await,
                (super::seam_types::CallKind::List, _) => {
                    seam.list(SlotClass::Probe, &root).await.map(|_| ())
                }
            };
            if seam.breaker().is_none() {
                self.request(PassRequest::Whole {
                    full: false,
                    accept: AcceptMode::No,
                });
            }
            return;
        }
        if self.inner.state.get().mounted != Mounted::Unproven {
            return;
        }
        let Some(witness) = witness else {
            return;
        };
        if self.inner.timers.lock().asked.contains(&witness.path) {
            return;
        }
        if let Ok(stat) = seam.stat(SlotClass::Probe, &witness.path).await
            && i64::try_from(stat.size).ok() == Some(witness.size)
            && stat.mtime_ns == witness.mtime_ns
        {
            self.inner.timers.lock().asked.insert(witness.path.clone());
            self.request(PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            });
        }
    }

    /// With no witness stored: the first audio file within three folder levels of the root,
    /// one block read.
    async fn probe_first_file(&self) -> Result<(), SeamError> {
        let seam = &self.inner.seam;
        let skips = self.readers().skips.clone();
        let mut level = vec![LibPath::root()];
        for _ in 0..3 {
            let mut next = Vec::new();
            for dir in &level {
                let mut entries = seam.list(SlotClass::Probe, dir).await?;
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                for entry in entries {
                    let path = dir.join(&entry.name);
                    match entry.kind {
                        Some(super::seam_types::FsKind::File) if skips.is_audio(&path) => {
                            seam.read_block(SlotClass::Probe, &path).await?;
                            return Ok(());
                        }
                        Some(super::seam_types::FsKind::Dir) => next.push(path),
                        _ => {}
                    }
                }
            }
            level = next;
        }
        Ok(())
    }

    /// Runs one pass now (the loop calls it; tests call it directly), then the pass hooks.
    pub async fn run_pass(
        &self,
        request: PassRequest,
        cancel: &CancellationToken,
    ) -> Result<PassOutcome, PassError> {
        let asked = request.clone();
        let result = match request {
            PassRequest::Reread => self.reread_pass(cancel).await,
            other => self.listing_pass(other, cancel).await,
        };
        self.inner.state.update(|state| state.pass = None);
        let mark = self.inner.whole_mark.lock().take();
        let hooks = self.inner.hooks.lock().clone();
        if let Some(hooks) = hooks {
            hooks.pass_done(&asked, &result, mark).await;
        }
        result
    }

    async fn root_proven(&self) -> Result<bool, PassError> {
        let lib = self.inner.lib;
        let last: Option<LastWholePass> = self
            .inner
            .store
            .read(move |conn| {
                Ok(meta::get_json(conn, &meta::keys::last_whole_pass(lib))
                    .ok()
                    .flatten())
            })
            .await
            .map_err(PassError::Store)?;
        Ok(last.is_some_and(|last| last.proven) && self.inner.state.get().mounted == Mounted::Proven)
    }

    /// The nearest existing folder of each changed path, nested targets dropped.
    async fn resolve_targets(&self, paths: &BTreeSet<LibPath>) -> Result<Vec<LibPath>, PassError> {
        let mut resolved = BTreeSet::new();
        for path in paths {
            let mut at = path.clone();
            loop {
                if at.is_root() {
                    resolved.insert(at);
                    break;
                }
                match self.inner.seam.stat(SlotClass::Pass, &at).await {
                    Ok(stat) if stat.kind == super::seam_types::FsKind::Dir => {
                        resolved.insert(at);
                        break;
                    }
                    Ok(_) => {}
                    Err(error) if is_not_found(&error) => {}
                    Err(SeamError::Io(_)) => {}
                    Err(other) => return Err(PassError::Seam(other)),
                }
                at = at.parent().unwrap_or_else(LibPath::root);
            }
        }
        let all: Vec<LibPath> = resolved.into_iter().collect();
        Ok(all
            .iter()
            .filter(|target| {
                !all.iter()
                    .any(|other| other != *target && (other.is_root() || target.starts_with(other)))
            })
            .cloned()
            .collect())
    }

    async fn listing_pass(
        &self,
        request: PassRequest,
        cancel: &CancellationToken,
    ) -> Result<PassOutcome, PassError> {
        let lib = self.inner.lib;
        let readers = self.readers();
        let settings = self.settings();
        let (requested, full, mut accept, mut targets, window) = match request {
            PassRequest::Whole { full, accept } => {
                (PassKind::Whole, full, accept, vec![LibPath::root()], None)
            }
            PassRequest::Watcher { targets, window } => {
                let resolved = self.resolve_targets(&targets).await?;
                (PassKind::Watcher, false, AcceptMode::No, resolved, Some(window))
            }
            PassRequest::Reread => unreachable!("reread passes do not list"),
        };
        let root_proven = self.root_proven().await?;
        let targets_root = targets.iter().any(LibPath::is_root);
        let mut kind = proof::effective_kind(requested, root_proven, targets_root);
        let now = self.inner.clock.now_ms();
        let first_whole = kind == PassKind::Whole && !self.inner.whole_since_start.load(Ordering::SeqCst);

        // Open moves and replacements nothing holds any more are settled before this pass reads
        // the paths the rest hold.
        let starting = self.inner.hooks.lock().clone();
        if let Some(hooks) = starting {
            hooks.pass_starting().await;
        }

        // A batch whose rows commit landed without its album refresh commit (a stop or a crash
        // between the two) is finished before this pass reads anything, so a later batch's
        // refresh can never clear its mark first.
        {
            let readers = Arc::clone(&readers);
            write_lib(&self.inner.store, false, move |conn| {
                recover_album_refresh(conn, &readers, lib, now)
            })
            .await?;
        }

        // Begin: adopt an unfinished pass, or take the next number.
        let begun = {
            let window_key = watch_window_key(lib);
            let kind_now = kind;
            write_lib(&self.inner.store, false, move |conn| {
                begin(conn, lib, kind_now, now, &window_key)
            })
            .await?
        };
        self.committed();
        if begun.resumed {
            kind = PassKind::Whole;
        }
        if kind == PassKind::Whole {
            targets = vec![LibPath::root()];
            let hooks = self.inner.hooks.lock().clone();
            if let Some(hooks) = hooks {
                let mark = hooks.whole_starting().await;
                *self.inner.whole_mark.lock() = mark;
            }
        }
        let pass = begun.pass;
        let floor = begun.floor;
        let first_scan = kind == PassKind::Whole
            && self
                .inner
                .store
                .read(move |conn| rows::holds_no_earlier_pass(conn, lib, pass))
                .await
                .map_err(PassError::Store)?;
        self.inner.first_scan.store(first_scan, Ordering::SeqCst);
        self.inner.state.update(|state| {
            state.pass = Some(PassNow {
                lib,
                pass,
                kind,
                phase: PassPhase::Listing,
                started_ms: now,
                listed: 0,
                to_read: 0,
                read: 0,
            });
        });
        if self.hook(PassPhase::Listing).await == HookAction::Stop {
            return Err(PassError::Stopped);
        }

        // Capture the Octo-change sequence before listing so reconcile knows if Octo modified
        // any library file while this pass walked and read.
        let listing_seq = self.witness_tracker().map_or(0, |t| t.seq());

        // Listing.
        let mount_facts = self.mount_facts().await;
        let mut walk_skips = readers.skips.clone();
        if walk_skips.watch
            && let Some(ref facts) = mount_facts
            && !facts.supports_local_watch()
        {
            tracing::debug!(
                "own library: skipping per-folder watches on {} mount",
                facts.fs_type
            );
            walk_skips.watch = false;
        }
        let state = self.inner.state.clone();
        let on_files = move |count: u64| {
            state.update(|s| {
                if let Some(pass) = &mut s.pass {
                    pass.listed = count;
                }
            });
        };
        let mut listing = match walk::walk(
            &self.inner.seam,
            &walk_skips,
            &targets,
            settings.effective_scan_threads(),
            cancel,
            &on_files,
        )
        .await
        {
            Ok(listing) => listing,
            Err(WalkStop::Seam(error)) => return Err(PassError::Seam(error)),
            Err(WalkStop::Cancelled) => return Err(PassError::Stopped),
        };

        // Paths an open move or replacement holds: this pass neither marks them missing nor
        // gives them a row, and their files are no witnesses.
        let held: pending_move::Held = self
            .inner
            .store
            .read(move |conn| Ok(pending_move::held_paths(conn, lib)))
            .await
            .map_err(PassError::Store)?
            .map_err(PassError::Library)?;
        // Whether the root listed any file at all, held ones included.
        let any_file = !listing.files.is_empty();
        listing.files.retain(|path, _| !held.contains(path));

        let scoped_watcher =
            kind == PassKind::Watcher && !targets.is_empty() && !targets.iter().any(LibPath::is_root);
        let (known, mut missing_pids) = if scoped_watcher {
            let scoped_targets = targets.clone();
            self.inner
                .store
                .read(move |conn| known_rows_scoped(conn, lib, &scoped_targets))
                .await
                .map_err(PassError::Store)?
        } else {
            let all = self
                .inner
                .store
                .read(move |conn| known_rows(conn, lib))
                .await
                .map_err(PassError::Store)?;
            (all, BTreeSet::new())
        };
        let in_scope = |path: &LibPath| proof::under_any(path, &targets);
        let mut by_path: BTreeMap<LibPath, &KnownRow> = BTreeMap::new();
        for row in &known {
            match &row.path {
                Some(path) => {
                    by_path.insert(path.clone(), row);
                }
                None => {
                    if !row.track_pid.is_empty() {
                        missing_pids.insert(row.track_pid.clone());
                    }
                }
            }
        }
        let present_at_start = by_path.len();
        let window_ms = self.inner.seam.config().racy_window;
        let now_ms = self.inner.clock.now_ms();
        let mut absent: Vec<&KnownRow> = Vec::new();
        // A held row is outside the proof altogether: not in the proof set and not counted
        // present, so a root whose every row is held proves empty instead of unproven (its
        // doors stay open and the holds can settle).
        let mut counts = ProofCounts {
            present: by_path.keys().filter(|path| !held.contains(path)).count(),
            ..ProofCounts::default()
        };
        let mut proof_hits: Vec<meta::Witness> = Vec::new();
        let mut found_paths: BTreeSet<LibPath> = BTreeSet::new();
        for (path, row) in &by_path {
            if held.contains(path) {
                continue;
            }
            if row.taint.is_none() {
                counts.proof_set += 1;
            }
            match listing.files.get(path) {
                Some(stat) => {
                    found_paths.insert(path.clone());
                    let intact =
                        i64::try_from(stat.size).ok() == Some(row.size) && stat.mtime_ns == row.mtime_ns;
                    if intact && row.taint.is_none() {
                        counts.proof_found += 1;
                        proof_hits.push(meta::Witness {
                            path: path.clone(),
                            size: row.size,
                            mtime_ns: row.mtime_ns,
                        });
                    }
                    if intact {
                        if row.taint == Some(Taint::Seen) && row.taint_pass.is_some_and(|p| p < 0) {
                            counts.in_place_found += 1;
                        } else if row.taint != Some(Taint::Unproven) {
                            counts.sound_row_found = true;
                        }
                    }
                }
                None => {
                    if in_scope(path) && !listing.under_failed(path) {
                        absent.push(row);
                    }
                }
            }
        }
        let absent_pids: BTreeSet<String> = absent
            .iter()
            .filter(|row| !row.track_pid.is_empty())
            .map(|row| row.track_pid.clone())
            .collect();
        let inodes_kept = mount_facts
            .as_ref()
            .is_some_and(|facts| facts.inodes_kept_across_renames);
        let mut jobs: Vec<ReadJob> = Vec::new();
        let new_paths: Vec<(&LibPath, &FsStat)> = listing
            .files
            .iter()
            .filter(|(path, _)| !by_path.contains_key(*path))
            .collect();
        // One absent row and one new path with the same size, time and name (and device and
        // inode where the mount keeps them), matched through one keyed map per side.
        let row_key = |row: &&KnownRow| -> Option<(i64, i64, Vec<u8>, u64, u64)> {
            let name = row.path.as_ref()?.file_name().to_vec();
            let (dev, ino) = if inodes_kept {
                (from_stored(row.dev), from_stored(row.ino))
            } else {
                (0, 0)
            };
            Some((row.size, row.mtime_ns, name, dev, ino))
        };
        let path_key = |(path, stat): &(&LibPath, &FsStat)| -> Option<(i64, i64, Vec<u8>, u64, u64)> {
            let size = i64::try_from(stat.size).ok()?;
            let (dev, ino) = if inodes_kept { (stat.dev, stat.ino) } else { (0, 0) };
            Some((size, stat.mtime_ns, path.file_name().to_vec(), dev, ino))
        };
        let mut reuse: BTreeMap<LibPath, i64> = BTreeMap::new();
        // Track absent rows that were renamed in place by case or Unicode NFC/NFD normalization
        // (e.g. `01 Track.flac` -> `01 track.flac` on Windows/macOS). On case- or normalization-
        // insensitive filesystems, `seam.stat(old_path)` still returns `Ok` for the renamed file;
        // marking these explicitly guarantees in-place pairing without duplicate rows.
        let mut case_renamed_absent: BTreeSet<i64> = BTreeSet::new();
        {
            use unicode_normalization::UnicodeNormalization;
            let fold = |p: &LibPath| -> String { p.display().nfc().collect::<String>().to_lowercase() };
            let mut absent_by_folded: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (idx, row) in absent.iter().enumerate() {
                if let Some(ref p) = row.path {
                    absent_by_folded.entry(fold(p)).or_default().push(idx);
                }
            }
            let mut new_by_folded: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (idx, (p, _)) in new_paths.iter().enumerate() {
                new_by_folded.entry(fold(p)).or_default().push(idx);
            }
            for (folded_key, absent_idxs) in absent_by_folded {
                if absent_idxs.len() != 1 {
                    continue;
                }
                let Some(new_idxs) = new_by_folded.get(&folded_key) else {
                    continue;
                };
                if new_idxs.len() != 1 {
                    continue;
                }
                let row = absent[absent_idxs[0]];
                let (new_path, new_stat) = new_paths[new_idxs[0]];
                // Confirm it is a spelling-only rename of the same file.
                case_renamed_absent.insert(row.sk);
                let same_file =
                    i64::try_from(new_stat.size).ok() == Some(row.size) && new_stat.mtime_ns == row.mtime_ns;
                if same_file
                    && row.has_raw
                    && !row.raw_cut
                    && readers.extract_key_for(new_path).as_deref() == Some(row.extract_key.as_str())
                {
                    reuse.insert(new_path.clone(), row.sk);
                    if row.taint.is_none() {
                        counts.proof_found += 1;
                        proof_hits.push(meta::Witness {
                            path: new_path.clone(),
                            size: row.size,
                            mtime_ns: row.mtime_ns,
                        });
                    }
                    if row.taint == Some(Taint::Seen) && row.taint_pass.is_some_and(|p| p < 0) {
                        counts.in_place_found += 1;
                    } else if row.taint != Some(Taint::Unproven) {
                        counts.sound_row_found = true;
                    }
                }
            }
        }
        for (row_at, path_at) in pair_once(&absent, &new_paths, row_key, path_key) {
            let row = absent[row_at];
            let (path, _) = new_paths[path_at];
            if reuse.contains_key(path) || !row.has_raw || row.raw_cut {
                continue;
            }
            if readers.extract_key_for(path).as_deref() == Some(row.extract_key.as_str()) {
                reuse.insert(path.clone(), row.sk);
                if row.taint.is_none() {
                    counts.proof_found += 1;
                    proof_hits.push(meta::Witness {
                        path: path.clone(),
                        size: row.size,
                        mtime_ns: row.mtime_ns,
                    });
                }
                if row.taint == Some(Taint::Seen) && row.taint_pass.is_some_and(|p| p < 0) {
                    counts.in_place_found += 1;
                } else if row.taint != Some(Taint::Unproven) {
                    counts.sound_row_found = true;
                }
            }
        }
        for (path, stat) in &listing.files {
            match by_path.get(path) {
                Some(row) => {
                    if stat.size == 0 {
                        continue;
                    }
                    let changed = i64::try_from(stat.size).ok() != Some(row.size)
                        || stat.mtime_ns != row.mtime_ns
                        || stat.ctime_ns != row.ctime_ns;
                    let racy_due = row.racy
                        && row
                            .read_at
                            .is_some_and(|read_at| now_ms >= racy_due_ms(row.mtime_ns, read_at, window_ms));
                    let transient = row.error_kind == Some(ReadErrorKind::Transient);
                    let never_read = !row.has_raw && row.error_kind.is_none();
                    // A reader version bump reads the container's files again on the next whole
                    // pass (the startup one included), so the reconcile sees what they now say.
                    // A file the newer reader could not read keeps its old key with its error, and
                    // is not read again until it changes.
                    let extract_stale = row.has_raw
                        && row.error_kind.is_none()
                        && readers
                            .extract_key_for(path)
                            .is_some_and(|key| key != row.extract_key);
                    if changed || racy_due || transient || never_read || extract_stale {
                        jobs.push(ReadJob {
                            path: path.clone(),
                            stat: *stat,
                            target: Target::Update {
                                sk: row.sk,
                                generation: row.generation,
                                taint: in_place_taint(row),
                                clear_racy: racy_due && !changed,
                            },
                        });
                    } else if row.derive_key != readers.derive_key && row.error_kind.is_none() {
                        jobs.push(ReadJob {
                            path: path.clone(),
                            stat: *stat,
                            target: if row.raw_cut {
                                Target::Update {
                                    sk: row.sk,
                                    generation: row.generation,
                                    taint: TaintWrite::Keep,
                                    clear_racy: false,
                                }
                            } else {
                                Target::Rederive {
                                    sk: row.sk,
                                    generation: row.generation,
                                }
                            },
                        });
                    }
                }
                None => {
                    if stat.size == 0 {
                        continue;
                    }
                    let target = match reuse.get(path) {
                        Some(from) => Target::Reuse { from: *from },
                        None => Target::New,
                    };
                    jobs.push(ReadJob {
                        path: path.clone(),
                        stat: *stat,
                        target,
                    });
                }
            }
        }
        let shared_pids: BTreeSet<String> = missing_pids.union(&absent_pids).cloned().collect();

        // Reading.
        self.set_phase(PassPhase::Reading);
        let to_read = jobs.len() as u64;
        self.inner.state.update(|s| {
            if let Some(p) = &mut s.pass {
                p.to_read = to_read;
            }
        });
        if self.hook(PassPhase::Reading).await == HookAction::Stop {
            return Err(PassError::Stopped);
        }
        let out = self
            .read_and_commit(pass, jobs, &readers, &settings, Arc::new(shared_pids), cancel)
            .await?;

        // Reconcile.
        self.set_phase(PassPhase::Reconciling);
        if self.hook(PassPhase::Reconciling).await == HookAction::Stop {
            return Err(PassError::Stopped);
        }
        let earlier = self.earlier_pending(pass, &listing, &out, &readers).await?;
        let mut pending = out.pending.clone();
        pending.extend(earlier);
        pending.sort_by(|a, b| a.path.cmp(&b.path));
        pending.dedup_by(|a, b| a.path == b.path);
        pending.retain(|file| !held.contains(&file.path));

        let mut confirmed: Vec<(i64, i64)> = Vec::new();
        for row in &absent {
            let path = row.path.as_ref().expect("present rows have a path");
            if case_renamed_absent.contains(&row.sk) {
                confirmed.push((row.sk, row.generation));
                continue;
            }
            match self.inner.seam.stat(SlotClass::Pass, path).await {
                Err(error) if is_not_found(&error) => confirmed.push((row.sk, row.generation)),
                Ok(_) => {
                    // On case-insensitive or NFC/NFD-insensitive filesystems, `stat(old_path)` can
                    // resolve to a renamed spelling. If the on-disk canonical file name differs
                    // from `path`'s file name, the old spelling is genuinely absent.
                    if let Ok(Some(canon)) = self.inner.seam.canonical_path(SlotClass::Pass, path).await
                        && let Some(actual_name) = canon.file_name()
                        && actual_name.as_encoded_bytes() != path.file_name()
                    {
                        confirmed.push((row.sk, row.generation));
                    }
                }
                Err(SeamError::Io(_)) => {}
                Err(other) => return Err(PassError::Seam(other)),
            }
        }
        let proof = if kind == PassKind::Whole {
            let hits = proof::spread(&proof_hits);
            let recheck = if hits.is_empty() {
                None
            } else {
                Some(
                    proof::restat(&self.inner.seam, &hits)
                        .await
                        .map_err(PassError::Seam)?
                        > 0,
                )
            };
            // Every present row held and nothing listed, held files included: the root may be
            // gone (an unmounted share lists nothing), so the empty listing proves nothing.
            if present_at_start > 0 && counts.present == 0 && !any_file {
                Proof::Unproven
            } else {
                proof::decide_whole(&counts, recheck)
            }
        } else {
            let stored = self
                .inner
                .store
                .read(move |conn| Ok(meta::witnesses(conn, lib).ok().flatten()))
                .await
                .map_err(PassError::Store)?;
            let check = proof::check_witnesses(&self.inner.seam, stored.as_ref())
                .await
                .map_err(PassError::Seam)?;
            proof::decide_watcher(&check)
        };
        let closes_window = match window {
            Some(WindowMark::Closes) => true,
            Some(WindowMark::Open) => false,
            None => std::mem::take(&mut self.inner.pending.lock().closes_window) || first_whole,
        };
        let opens_window = window == Some(WindowMark::Open);
        let root_now = RootCounts {
            files_here: listing.files.len() as u64,
            known_found: counts.proof_found as u64,
            known: counts.proof_set as u64,
        };
        let mut accept_mismatch = None;
        if accept == AcceptMode::Apply {
            let expect = self.inner.accept_expect.lock().take();
            if let Some(expect) = expect
                && expect != root_now
            {
                accept = AcceptMode::Preview;
                accept_mismatch = Some(root_now);
            }
        }
        let tracker = self.witness_tracker();
        let inherited_matched = tracker.as_ref().is_some_and(|t| {
            t.snapshot().inherited.iter().any(|w| {
                listing
                    .files
                    .get(&w.path)
                    .is_some_and(|stat| proof::witness_matches_stat(w, stat.size, stat.mtime_ns))
            })
        });
        let hook_changes_since_listing = tracker.as_ref().is_some_and(|t| t.seq() != listing_seq);

        let effective_proof_will_prove = kind == PassKind::Whole
            && (proof.proven()
                || (accept == AcceptMode::Apply && matches!(proof, Proof::Unproven | Proof::ProvenEmpty)));

        let (restated_witnesses, restated_reserve) =
            if effective_proof_will_prove && hook_changes_since_listing {
                let mut candidates: Vec<Witness> = tracker
                    .as_ref()
                    .map(|t| {
                        let snap = t.snapshot();
                        snap.witnesses.into_iter().chain(snap.reserve).collect()
                    })
                    .unwrap_or_default();
                for (path, stat) in &listing.files {
                    if let Ok(size) = i64::try_from(stat.size)
                        && size > 0
                        && stat.mtime_ns != 0
                        && !candidates.iter().any(|w| w.path == *path)
                    {
                        candidates.push(Witness {
                            path: path.clone(),
                            size,
                            mtime_ns: stat.mtime_ns,
                        });
                    }
                }
                let spread_candidates = proof::spread_n(&candidates, MAX_WITNESSES + MAX_WITNESS_RESERVE);
                let surviving = proof::restat_matching(&self.inner.seam, &spread_candidates)
                    .await
                    .map_err(PassError::Seam)?;
                let primary: Vec<Witness> = surviving.iter().take(MAX_WITNESSES).cloned().collect();
                let reserve: Vec<Witness> = surviving
                    .into_iter()
                    .skip(primary.len())
                    .take(MAX_WITNESS_RESERVE)
                    .collect();
                (Some(primary), Some(reserve))
            } else {
                (None, None)
            };

        let prepared_copy = if effective_proof_will_prove && let Some(tracker) = &tracker {
            let listed_sound: Vec<Witness> = listing
                .files
                .iter()
                .filter_map(|(path, stat)| {
                    let size = i64::try_from(stat.size).ok()?;
                    (size > 0 && stat.mtime_ns != 0).then(|| Witness {
                        path: path.clone(),
                        size,
                        mtime_ns: stat.mtime_ns,
                    })
                })
                .collect();
            let prospective_has_rows = !listed_sound.is_empty() || present_at_start > confirmed.len();
            let prospective_witnesses = if !prospective_has_rows {
                Vec::new()
            } else if let Some(restated) = &restated_witnesses
                && !restated.is_empty()
            {
                restated.clone()
            } else {
                proof::spread(&listed_sound)
            };
            let prospective_drop_inherited = proof == Proof::Proven
                || accept == AcceptMode::Apply
                || (proof == Proof::ProvenEmpty && prospective_has_rows && inherited_matched);
            match tracker.prepare_commit(
                prospective_has_rows,
                Some(prospective_witnesses),
                prospective_drop_inherited,
            ) {
                Ok(prepared) => Some(prepared),
                Err(io_err) => {
                    let store_err = self
                        .inner
                        .store
                        .write_failed("WITNESS_COPY_WRITE", io_err.to_string());
                    return Err(PassError::Store(store_err));
                }
            }
        } else {
            None
        };

        let input = ReconcileInput {
            lib,
            pass,
            kind,
            floor,
            now_ms: self.inner.clock.now_ms(),
            proof,
            accept,
            full,
            present_at_start,
            confirmed_absent: confirmed,
            pending,
            listed: listing.files.keys().cloned().collect(),
            folders: listing.folders.clone(),
            scope: targets.clone(),
            failed: listing.failed.iter().cloned().collect(),
            // Batch commits already refreshed albums for every song written in this pass;
            // reconcile::apply will refresh any songs it moves/inserts/marks/purges and prune
            // missing artists once at pass end.
            touched: Vec::new(),
            readers: Arc::clone(&readers),
            ids: Arc::clone(&self.inner.ids),
            reserved: Arc::clone(&self.inner.reserved),
            closes_window,
            opens_window,
            hook_changes_since_listing,
            restated_witnesses,
            restated_reserve,
            inherited_matched,
            held,
        };
        let output: ReconcileOutput = write_lib(&self.inner.store, false, move |conn| {
            let output = reconcile::apply(conn, &input)?;
            if first_scan && output.inserted > 0 {
                rows::date_pass_by_files(conn, lib, pass)?;
            }
            Ok(output)
        })
        .await?;
        upkeep::name_genres_if_asked(&self.inner.store).await?;
        self.committed();
        if let Some(tracker) = &tracker {
            if let Some(mut prepared) = prepared_copy {
                prepared.copy.has_rows = output.present_rows > 0;
                if let Some(witness_set) = &output.witnesses {
                    prepared.copy.witnesses = match witness_set {
                        WitnessSet::NoneFlag => Vec::new(),
                        WitnessSet::List(list) => list.clone(),
                    };
                }
                if output.drop_inherited {
                    prepared.copy.inherited.clear();
                }
                tracker.finish_commit(prepared, Some(output.reserve.clone()), output.proven);
            } else if kind == PassKind::Whole && output.proven {
                tracker.clear_baseline();
            }
        }
        if kind == PassKind::Whole {
            self.inner.whole_since_start.store(true, Ordering::SeqCst);
        }
        let ended_ms = self.inner.clock.now_ms();
        let end = PassEnd {
            lib,
            pass,
            kind,
            ended_ms,
            proven: output.proven,
        };
        let counts_now = self.counts().await?;
        let proven_now = output.proven;
        let end_for_state = end.clone();
        let epoch = output.proof_epoch;
        let held = output.held;
        self.inner.state.update(|state| {
            if kind == PassKind::Whole {
                state.mounted = if proven_now {
                    Mounted::Proven
                } else {
                    Mounted::Unproven
                };
            }
            state.last_pass = Some(end_for_state);
            state.counts = counts_now;
            state.held = held;
            if let Some(epoch) = epoch {
                state.proof_epoch = epoch;
            }
        });
        tracing::info!(
            "own library: {} pass {pass} ended: listed {}, read {}, marked {}, held {}, {}",
            kind.name(),
            listing.files.len(),
            out.read,
            output.marked,
            output.held,
            if output.proven { "proven" } else { "not proven" }
        );
        if !out.deadline_new.is_empty() {
            self.inner
                .retry_new
                .lock()
                .extend(out.deadline_new.iter().cloned());
            self.request(PassRequest::Reread);
        }
        Ok(PassOutcome {
            end,
            proof: format!("{proof:?}"),
            listed: listing.files.len() as u64,
            read: out.read,
            reused: out.reused,
            inserted: (out.inserted.len() + output.inserted) as u64,
            revived: out.revived.len() as u64,
            branches: output.branches,
            marked: output.marked,
            held: output.held,
            purged: output.purged,
            accepted: output.accepted,
            root: root_now,
            accept_mismatch,
            unreadable: out.unreadable,
            raw_cut: out.raw_cut,
            unfinished: output.unfinished,
            ask_whole: proof == Proof::NotJudged,
        })
    }

    async fn mount_facts(&self) -> Option<super::seam_types::MountFacts> {
        let seam = Arc::clone(&self.inner.seam);
        seam.run(SlotClass::Pass, false, |ctx| ctx.mount_facts())
            .await
            .ok()
            .and_then(Result::ok)
    }

    async fn counts(&self) -> Result<super::state::Counts, PassError> {
        let lib = self.inner.lib;
        self.inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT
                         COALESCE(SUM(rel_path IS NOT NULL), 0),
                         COALESCE(SUM(rel_path IS NULL), 0),
                         COALESCE(SUM(taint IS NOT NULL AND rel_path IS NOT NULL), 0),
                         COALESCE(SUM(read_error_kind IS NOT NULL AND rel_path IS NOT NULL), 0)
                     FROM song WHERE lib = ?1",
                    [lib],
                    |row| {
                        Ok(super::state::Counts {
                            present: row.get::<_, i64>(0)? as u64,
                            missing: row.get::<_, i64>(1)? as u64,
                            tainted: row.get::<_, i64>(2)? as u64,
                            unreadable: row.get::<_, i64>(3)? as u64,
                        })
                    },
                )
            })
            .await
            .map_err(PassError::Store)
    }

    /// Pending files an earlier attempt of this pass stored, whose file is still listed with
    /// the same stat, taken from their stored read.
    async fn earlier_pending(
        &self,
        pass: i64,
        listing: &Listing,
        out: &BatchOut,
        readers: &ReaderSet,
    ) -> Result<Vec<ReadFile>, PassError> {
        let lib = self.inner.lib;
        let rows: Vec<(
            LibPath,
            i64,
            i64,
            i64,
            String,
            Option<String>,
            Option<String>,
            i64,
        )> = self
            .inner
            .store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT rel_path, size, mtime_ns, ctime_ns, extract_key, raw, raw_lyrics, raw_cut
                     FROM pass_pending WHERE lib = ?1 AND pass = ?2",
                )?;
                let rows = statement
                    .query_map(params![lib, pass], |row| {
                        Ok((
                            LibPath::from_bytes(row.get::<_, Vec<u8>>(0)?),
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                            row.get(7)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .map_err(PassError::Store)?;
        let in_memory: BTreeSet<&LibPath> = out.pending.iter().map(|file| &file.path).collect();
        let mut files = Vec::new();
        for (path, size, mtime, ctime, key, raw, lyrics, cut) in rows {
            if in_memory.contains(&path) || cut != 0 {
                continue;
            }
            let Some(stat) = listing.files.get(&path) else {
                continue;
            };
            if i64::try_from(stat.size).ok() != Some(size) || stat.mtime_ns != mtime || stat.ctime_ns != ctime
            {
                continue;
            }
            let Some(read) = raw
                .as_deref()
                .and_then(|raw| RawRead::from_stored(raw, lyrics.as_deref()))
            else {
                continue;
            };
            let now = self.inner.clock.now_ms();
            let racy = is_racy(stat.mtime_ns, now, self.inner.seam.config().racy_window);
            if let Ok(file) = rederive(readers, lib, &path, *stat, read, key, now, racy) {
                files.push(file);
            }
        }
        Ok(files)
    }

    async fn stored_read(&self, sk: i64) -> Result<Option<(RawRead, String)>, PassError> {
        self.inner
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT raw, raw_lyrics, extract_key FROM song WHERE sk = ?1 AND raw_cut = 0",
                    [sk],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
            })
            .await
            .map_err(PassError::Store)
            .map(|found| {
                found.and_then(|(raw, lyrics, key)| {
                    raw.as_deref()
                        .and_then(|raw| RawRead::from_stored(raw, lyrics.as_deref()))
                        .map(|read| (read, key))
                })
            })
    }

    async fn do_job(
        &self,
        job: ReadJob,
        readers: Arc<ReaderSet>,
    ) -> (ReadJob, Result<ReadFile, ReadFailure>) {
        let lib = self.inner.lib;
        let stored_from = match &job.target {
            Target::Reuse { from } => Some(*from),
            Target::Rederive { sk, .. } => Some(*sk),
            _ => None,
        };
        if let Some(sk) = stored_from
            && let Ok(Some((read, key))) = self.stored_read(sk).await
        {
            let now = self.inner.clock.now_ms();
            let racy = is_racy(job.stat.mtime_ns, now, self.inner.seam.config().racy_window);
            let result =
                rederive(&readers, lib, &job.path, job.stat, read, key, now, racy).map_err(ReadFailure::Read);
            return (job, result);
        }
        let result = read_one(
            &self.inner.seam,
            &readers,
            SlotClass::Pass,
            lib,
            &job.path,
            job.stat,
        )
        .await;
        (job, result)
    }

    async fn read_and_commit(
        &self,
        pass: i64,
        jobs: Vec<ReadJob>,
        readers: &Arc<ReaderSet>,
        settings: &OwnLibrarySettings,
        shared_pids: Arc<BTreeSet<String>>,
        cancel: &CancellationToken,
    ) -> Result<BatchOut, PassError> {
        // Results commit in listing order whatever order the reads finish in, so rows are keyed
        // in path order and a pass over the same tree writes the same rows.
        let threads = settings.effective_scan_threads().max(1);
        let mut queue: VecDeque<(usize, ReadJob)> = jobs.into_iter().enumerate().collect();
        let total = queue.len();
        let mut retried: BTreeSet<LibPath> = BTreeSet::new();
        let mut running = FuturesUnordered::new();
        let mut finished: BTreeMap<usize, (ReadJob, Result<ReadFile, ReadFailure>)> = BTreeMap::new();
        let mut next_commit = 0usize;
        let mut batches_committed = 0usize;
        let out = Arc::new(Mutex::new(BatchOut::default()));
        let mut stop: Option<SeamError> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(PassError::Stopped);
            }
            if stop.is_none() {
                while running.len() < threads {
                    let Some((index, job)) = queue.pop_front() else {
                        break;
                    };
                    let readers = Arc::clone(readers);
                    running.push(async move { (index, self.do_job(job, readers).await) });
                }
            }
            let Some((index, (job, result))) = running.next().await else {
                break;
            };
            match result {
                Err(ReadFailure::Seam(error)) if !matches!(error, SeamError::Io(_)) => {
                    // The root stopped answering: no more reads start; the ones running finish.
                    stop.get_or_insert(error);
                }
                Err(ReadFailure::Unstable) if retried.insert(job.path.clone()) => {
                    // Read once more at the stat the file has now.
                    match self.inner.seam.stat(SlotClass::Pass, &job.path).await {
                        Ok(stat) => queue.push_back((index, ReadJob { stat, ..job })),
                        Err(error) if is_not_found(&error) || matches!(error, SeamError::Io(_)) => {
                            finished.insert(index, (job, Err(ReadFailure::Unstable)));
                            self.inner.state.note_read_finished(self.inner.lib, pass);
                        }
                        Err(error) => {
                            stop.get_or_insert(error);
                        }
                    }
                }
                result => {
                    finished.insert(index, (job, result));
                    self.inner.state.note_read_finished(self.inner.lib, pass);
                }
            }
            let ready = (next_commit..total)
                .take_while(|i| finished.contains_key(i))
                .count();
            // Progressive micro-batch ramp (25 -> 100 -> 500) so the first playable albums appear
            // immediately during large cold scans while steady-state commits stay large and fast.
            let commit_threshold = match batches_committed {
                0 => 25,
                1 => 100,
                _ => BATCH,
            };
            if ready >= commit_threshold {
                let batch: Vec<_> = (next_commit..next_commit + ready)
                    .map(|i| finished.remove(&i).expect("ready"))
                    .collect();
                next_commit += ready;
                self.commit_batch(pass, batch, readers, &shared_pids, &out)
                    .await?;
                batches_committed += 1;
            }
        }
        // Everything read commits in order, up to the first read the stop left undone.
        let ready = (next_commit..total)
            .take_while(|i| finished.contains_key(i))
            .count();
        if ready > 0 {
            let batch: Vec<_> = (next_commit..next_commit + ready)
                .map(|i| finished.remove(&i).expect("ready"))
                .collect();
            self.commit_batch(pass, batch, readers, &shared_pids, &out)
                .await?;
        }
        if let Some(error) = stop {
            return Err(PassError::Seam(error));
        }
        let taken = std::mem::take(&mut *out.lock());
        Ok(taken)
    }

    async fn commit_batch(
        &self,
        pass: i64,
        batch: Vec<(ReadJob, Result<ReadFile, ReadFailure>)>,
        readers: &Arc<ReaderSet>,
        shared_pids: &Arc<BTreeSet<String>>,
        out: &Arc<Mutex<BatchOut>>,
    ) -> Result<(), PassError> {
        let lib = self.inner.lib;
        let now = self.inner.clock.now_ms();
        let count = batch.len() as u64;
        let batch_has_insert = batch
            .iter()
            .any(|(job, result)| result.is_ok() && matches!(job.target, Target::New | Target::Reuse { .. }));
        let tracker = self.witness_tracker();
        let prepared_batch = if batch_has_insert
            && let Some(tracker) = &tracker
            && !tracker.snapshot().has_rows
        {
            match tracker.prepare_commit(true, None, false) {
                Ok(prepared) => Some(prepared),
                Err(io_err) => {
                    let store_err = self
                        .inner
                        .store
                        .write_failed("WITNESS_COPY_WRITE", io_err.to_string());
                    return Err(PassError::Store(store_err));
                }
            }
        } else {
            None
        };
        let ids = Arc::clone(&self.inner.ids);
        let reserved = Arc::clone(&self.inner.reserved);
        let pids = Arc::clone(shared_pids);
        let sink = Arc::clone(out);
        let octo_ids = readers.octo_ids;
        let first_scan = self.inner.first_scan.load(Ordering::SeqCst);
        let pending_key = album_refresh_pending_key(lib);
        // Set once one row of this batch has committed: the album refresh commit below clears
        // it, so a mark left behind means the refresh never ran.
        let mut marked = false;
        // The rows commit: each row's credit moves are compared inside the savepoint that
        // writes its links.
        let outcome = self
            .inner
            .store
            .write_rows(batch, move |sp, (job, result)| {
                let conn: &Connection = sp;
                let mut unit = Unit::new();
                let mark_now = !marked;
                let mut write = || -> Result<(), LibraryError> {
                    if mark_now {
                        meta::set(conn, &pending_key, "1")?;
                    }
                    if octo_ids && let Some(sk) = job.target.row_key() {
                        unit.add(conn, &[sk])?;
                    }
                    let mark = sink.lock().batch_touched.len();
                    commit_one(
                        conn,
                        lib,
                        pass,
                        now,
                        first_scan,
                        job,
                        result,
                        &pids,
                        &ids,
                        reserved.as_ref(),
                        &sink,
                    )?;
                    if octo_ids {
                        let wrote: Vec<i64> = sink.lock().batch_touched[mark..].to_vec();
                        for sk in wrote {
                            unit.add_new(sk);
                        }
                        id_moves::record(conn, &unit, now)?;
                    }
                    Ok(())
                };
                let written = write().map_err(row_error);
                if written.is_ok() {
                    marked = true;
                }
                written
            })
            .await
            .map_err(PassError::Store)?;
        for failure in &outcome.failed {
            tracing::warn!("own library: a read result was not written: {:?}", failure.error);
        }
        self.committed();
        if let (Some(tracker), Some(prepared)) = (&tracker, prepared_batch) {
            tracker.finish_commit(prepared, None, false);
        }
        #[cfg(test)]
        {
            let hook = self.inner.between_commits.lock().clone();
            if let Some(hook) = hook
                && hook(PassPhase::Reading).await == HookAction::Stop
            {
                return Err(PassError::Stopped);
            }
        }
        // The album refresh commit: its album moves are compared inside it, and an album it
        // leaves with no present songs merges at its end. It clears the rows commit's mark.
        let touched: Vec<i64> = std::mem::take(&mut out.lock().batch_touched);
        let readers_for_albums = Arc::clone(readers);
        let clear_key = album_refresh_pending_key(lib);
        write_lib(&self.inner.store, false, move |conn| {
            let mut unit = Unit::new();
            if octo_ids {
                unit.add(conn, &touched)?;
            }
            rows::refresh_albums_without_artist_prune(conn, &readers_for_albums, lib, &touched, &[], now)?;
            if first_scan {
                rows::date_albums_by_songs(conn, &touched)?;
            }
            if octo_ids {
                let recorded = id_moves::record(conn, &unit, now)?;
                id_moves::emptied_albums(conn, &recorded.album_from, &Origin::scan(), now)?;
            }
            conn.execute("DELETE FROM meta WHERE key = ?1", [&clear_key])?;
            Ok(())
        })
        .await?;
        self.committed();
        self.inner.state.update(|state| {
            if let Some(p) = &mut state.pass {
                p.read += count;
            }
        });
        Ok(())
    }

    /// A reread pass: racy rows past their window, parse-deadline retries, stale
    /// derive keys (derived again with no read; cut reads are read), stale extract keys, and new
    /// files whose parse ran past its deadline; at most [`REREAD_CAP`] rows, then it queues
    /// another. It judges no absence and lists no folder.
    async fn reread_pass(&self, cancel: &CancellationToken) -> Result<PassOutcome, PassError> {
        let lib = self.inner.lib;
        let readers = self.readers();
        let settings = self.settings();
        let now_ms = self.inner.clock.now_ms();
        let window = self.inner.seam.config().racy_window;
        let pass = write_lib(&self.inner.store, false, meta::next_pass).await?;
        self.committed();
        self.inner.state.update(|state| {
            state.pass = Some(PassNow {
                lib,
                pass,
                kind: PassKind::Reread,
                phase: PassPhase::Reading,
                started_ms: now_ms,
                listed: 0,
                to_read: 0,
                read: 0,
            });
        });
        let readers_for_query = Arc::clone(&readers);
        let mut picked = self
            .inner
            .store
            .read(move |conn| {
                reread_candidates(conn, lib, now_ms, window, &readers_for_query, REREAD_CAP + 1)
            })
            .await
            .map_err(PassError::Store)?;
        let more = picked.len() > REREAD_CAP;
        picked.truncate(REREAD_CAP);
        let retry_new: Vec<(LibPath, FsStat)> = std::mem::take(&mut *self.inner.retry_new.lock())
            .into_iter()
            .collect();
        let mut jobs = Vec::new();
        for (row, read) in &picked {
            let path = row.path.clone().expect("present");
            let stat = match self.inner.seam.stat(SlotClass::Pass, &path).await {
                Ok(stat) => stat,
                Err(error) if is_not_found(&error) => continue,
                Err(SeamError::Io(_)) => continue,
                Err(other) => return Err(PassError::Seam(other)),
            };
            let target = if *read {
                let racy_due = row.racy
                    && row
                        .read_at
                        .is_some_and(|read_at| now_ms >= racy_due_ms(row.mtime_ns, read_at, window));
                Target::Update {
                    sk: row.sk,
                    generation: row.generation,
                    taint: in_place_taint(row),
                    clear_racy: racy_due,
                }
            } else {
                Target::Rederive {
                    sk: row.sk,
                    generation: row.generation,
                }
            };
            jobs.push(ReadJob { path, stat, target });
        }
        for (path, _) in &retry_new {
            match self.inner.seam.stat(SlotClass::Pass, path).await {
                Ok(stat) => jobs.push(ReadJob {
                    path: path.clone(),
                    stat,
                    target: Target::New,
                }),
                Err(error) if is_not_found(&error) || matches!(error, SeamError::Io(_)) => {}
                Err(other) => return Err(PassError::Seam(other)),
            }
        }
        let deadline_rows: Vec<(i64, LibPath)> = picked
            .iter()
            .filter(|(row, _)| row.error_kind == Some(ReadErrorKind::Deadline))
            .filter_map(|(row, _)| row.path.clone().map(|path| (row.sk, path)))
            .collect();
        let retried_new: BTreeSet<LibPath> = retry_new.iter().map(|(path, _)| path.clone()).collect();
        let lib_pids = self
            .inner
            .store
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT DISTINCT track_pid FROM song WHERE lib = ?1 AND rel_path IS NULL")?;
                let pids = statement
                    .query_map([lib], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?;
                Ok(pids)
            })
            .await
            .map_err(PassError::Store)?;
        let mut out = self
            .read_and_commit(pass, jobs, &readers, &settings, Arc::new(lib_pids), cancel)
            .await?;
        // A second deadline is stored as permanent; a new file that runs out again is reported.
        let lasting: Vec<(LibPath, FsStat)> = std::mem::take(&mut out.deadline_new);
        for (path, _) in &lasting {
            if retried_new.contains(path) {
                out.unreadable.push((path.clone(), ReadError::deadline().reason));
            }
        }
        if !deadline_rows.is_empty() {
            let flipped = write_lib(&self.inner.store, false, move |conn| {
                let mut flipped = Vec::new();
                for (sk, path) in deadline_rows {
                    let changed = conn.execute(
                        "UPDATE song SET read_error_kind = 'permanent'
                         WHERE sk = ?1 AND read_error_kind = 'deadline'",
                        [sk],
                    )?;
                    if changed > 0 {
                        flipped.push(path);
                    }
                }
                Ok(flipped)
            })
            .await?;
            for path in flipped {
                out.unreadable.push((path, ReadError::deadline().reason));
            }
            self.committed();
        }
        // A racy row is read once more, then clean: one whose re-read did not land (gone,
        // failed) is clean too, so the trickle never spins on it.
        let reread: Vec<i64> = picked
            .iter()
            .filter(|(row, _)| row.racy)
            .map(|(row, _)| row.sk)
            .collect();
        if !reread.is_empty() {
            write_lib(&self.inner.store, false, move |conn| {
                for sk in reread {
                    conn.execute("UPDATE song SET racy = 0 WHERE sk = ?1", [sk])?;
                }
                Ok(())
            })
            .await?;
            self.committed();
        }
        if more {
            self.request(PassRequest::Reread);
        }
        let ended_ms = self.inner.clock.now_ms();
        let end = PassEnd {
            lib,
            pass,
            kind: PassKind::Reread,
            ended_ms,
            proven: false,
        };
        let counts_now = self.counts().await?;
        let end_for_state = end.clone();
        self.inner.state.update(|state| {
            state.last_pass = Some(end_for_state);
            state.counts = counts_now;
        });
        Ok(PassOutcome {
            end,
            proof: "NotJudged".to_owned(),
            listed: 0,
            read: out.read,
            reused: out.reused,
            inserted: out.inserted.len() as u64,
            revived: out.revived.len() as u64,
            branches: Vec::new(),
            marked: 0,
            held: 0,
            purged: 0,
            accepted: false,
            root: RootCounts::default(),
            accept_mismatch: None,
            unreadable: out.unreadable,
            raw_cut: out.raw_cut,
            unfinished: false,
            ask_whole: false,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimerKind {
    Quick,
    Hold,
    Reread,
    Probe,
}

/// A pass's number and how far back "created in the current pass" reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Begun {
    pub pass: i64,
    pub floor: i64,
    pub resumed: bool,
}

/// Opens a pass: the oldest unfinished pass of the root is adopted (its pending files
/// re-pointed to it, the others' rows dropped), else the next number is taken; the open
/// watcher window's first pass, if any, is copied into `pass_open`.
pub fn begin(
    conn: &Connection,
    lib: i64,
    kind: PassKind,
    now_ms: i64,
    window_key: &str,
) -> Result<Begun, LibraryError> {
    let window: Option<WatchWindow> = meta::get_json(conn, window_key)?;
    let window_first = window.map(|w| w.first_pass);
    let unfinished: Vec<(i64, Option<i64>)> = conn
        .prepare("SELECT pass, window_first_pass FROM pass_open WHERE lib = ?1 ORDER BY pass")?
        .query_map([lib], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some((oldest, stored_window)) = unfinished.first().copied() {
        for (other, _) in unfinished.iter().skip(1) {
            conn.execute(
                "UPDATE OR IGNORE pass_pending SET pass = ?1 WHERE lib = ?2 AND pass = ?3",
                params![oldest, lib, other],
            )?;
            conn.execute(
                "DELETE FROM pass_open WHERE lib = ?1 AND pass = ?2",
                params![lib, other],
            )?;
        }
        let window_first = [stored_window, window_first].into_iter().flatten().min();
        conn.execute(
            "UPDATE pass_open SET kind = 'whole', started_utc = ?1, window_first_pass = ?2
             WHERE lib = ?3 AND pass = ?4",
            params![now_ms, window_first, lib, oldest],
        )?;
        let floor = window_first.map_or(oldest, |first| first.min(oldest));
        return Ok(Begun {
            pass: oldest,
            floor,
            resumed: true,
        });
    }
    let pass = meta::next_pass(conn)?;
    conn.execute(
        "INSERT INTO pass_open (lib, pass, kind, started_utc, window_first_pass) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![lib, pass, kind, now_ms, window_first],
    )?;
    let floor = window_first.map_or(pass, |first| first.min(pass));
    Ok(Begun {
        pass,
        floor,
        resumed: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn commit_one(
    conn: &Connection,
    lib: i64,
    pass: i64,
    now: i64,
    first_scan: bool,
    job: &ReadJob,
    result: &Result<ReadFile, ReadFailure>,
    shared_pids: &BTreeSet<String>,
    ids: &Mutex<Box<dyn IdSource>>,
    reserved: &(dyn Fn(&str) -> bool + Send + Sync),
    out: &Mutex<BatchOut>,
) -> Result<(), LibraryError> {
    let generation_of = |sk: i64| -> Result<Option<(i64, bool)>, LibraryError> {
        Ok(conn
            .query_row(
                "SELECT generation, rel_path IS NOT NULL FROM song WHERE sk = ?1",
                [sk],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    };
    let file = match result {
        Ok(file) => file,
        Err(failure) => {
            let mut out = out.lock();
            match (failure, &job.target) {
                (ReadFailure::Read(error), Target::Update { sk, generation, .. })
                | (ReadFailure::Read(error), Target::Rederive { sk, generation }) => {
                    if generation_of(*sk)? != Some((*generation, true)) {
                        return Ok(());
                    }
                    match error.class {
                        octo_library::read::ErrorClass::Transient if !error.parse_deadline => {
                            rows::note_transient(conn, *sk, error)?;
                        }
                        _ => {
                            rows::record_read_error(conn, *sk, &job.path, &job.stat, error, now)?;
                            if !error.parse_deadline {
                                out.unreadable.push((job.path.clone(), error.reason.clone()));
                            }
                        }
                    }
                }
                (ReadFailure::Read(error), _) => {
                    if error.parse_deadline {
                        out.deadline_new.push((job.path.clone(), job.stat));
                    } else if error.class == octo_library::read::ErrorClass::Permanent {
                        out.unreadable.push((job.path.clone(), error.reason.clone()));
                    }
                }
                (ReadFailure::Seam(SeamError::Io(error)), Target::Update { sk, generation, .. })
                    if error.kind() != std::io::ErrorKind::NotFound
                        && generation_of(*sk)? == Some((*generation, true)) =>
                {
                    rows::note_transient(conn, *sk, &ReadError::transient(error.to_string()))?;
                }
                _ => {}
            }
            return Ok(());
        }
    };
    let mut out = out.lock();
    if file.stored.raw_cut {
        out.raw_cut.push(file.path.clone());
    }
    if file.reused {
        out.reused += 1;
    } else {
        out.read += 1;
    }
    match &job.target {
        Target::Update {
            sk,
            generation,
            taint,
            clear_racy,
        } => {
            if generation_of(*sk)? != Some((*generation, true)) {
                return Ok(());
            }
            let (id, pid_before, key_before): (String, String, String) = conn
                .query_row(
                    "SELECT id, track_pid, derive_key FROM song WHERE sk = ?1",
                    [*sk],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?
                .ok_or(LibraryError::Changed)?;
            if *clear_racy && file.racy {
                let mut clean = file.clone();
                clean.racy = false;
                rows::take_file(conn, *sk, &clean, now, *taint)?;
            } else {
                rows::take_file(conn, *sk, file, now, *taint)?;
            }
            // The same path read again under another track PID keeps its id; a PID moved by a
            // rule change (another derive key) moves every row and is not recorded.
            if !pid_before.is_empty() && pid_before != file.facts.track_pid && key_before == file.derive_key {
                rows::record_pairing(conn, *sk, Some(&job.path), &file.path, &id, pass, now)?;
            }
            out.touch(*sk);
        }
        Target::Rederive { sk, generation } => {
            if generation_of(*sk)? != Some((*generation, true)) {
                return Ok(());
            }
            rows::take_file(conn, *sk, file, now, TaintWrite::Keep)?;
            out.touch(*sk);
        }
        Target::New | Target::Reuse { .. } => {
            let occupied: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM song WHERE lib = ?1 AND rel_path = ?2)",
                params![lib, file.path.as_bytes()],
                |row| row.get(0),
            )?;
            if occupied {
                return Ok(());
            }
            if let Some(sk) = rows::revive_candidate(conn, lib, &file.path)? {
                let id: String =
                    conn.query_row("SELECT id FROM song WHERE sk = ?1", [sk], |row| row.get(0))?;
                rows::take_file(conn, sk, file, now, TaintWrite::Set(Taint::Seen, pass))?;
                rows::record_pairing(conn, sk, Some(&file.path), &file.path, &id, pass, now)?;
                out.revived.insert(sk);
                out.touch(sk);
                return Ok(());
            }
            let pid = &file.facts.track_pid;
            if !pid.is_empty() && shared_pids.contains(pid) {
                store_pending(conn, lib, pass, file)?;
                out.pending.push(file.clone());
                return Ok(());
            }
            let id = {
                let mut source = ids.lock();
                rows::mint_song_id(conn, reserved, source.as_mut())?
            };
            let sk = rows::insert_song(
                conn,
                lib,
                file,
                NewSong {
                    id: &id,
                    id_source: IdOrigin::Minted,
                    created_pass: Some(pass),
                    now_ms: if first_scan {
                        rows::file_made_ms(&file.stat, now)
                    } else {
                        now
                    },
                    taint: TaintWrite::Set(Taint::Seen, pass),
                },
            )?;
            out.inserted.insert(sk);
            out.touch(sk);
        }
    }
    Ok(())
}

/// Keeps a pending file for the reconcile, and for the resumed pass after a restart.
pub fn store_pending(conn: &Connection, lib: i64, pass: i64, file: &ReadFile) -> Result<(), LibraryError> {
    conn.execute(
        "INSERT INTO pass_pending (lib, pass, rel_path, size, mtime_ns, ctime_ns, dev, ino,
             extract_key, extract_source, derive_key, raw, raw_cut, raw_lyrics, track_pid)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(lib, pass, rel_path) DO UPDATE SET size = excluded.size,
             mtime_ns = excluded.mtime_ns, ctime_ns = excluded.ctime_ns, dev = excluded.dev,
             ino = excluded.ino, extract_key = excluded.extract_key,
             extract_source = excluded.extract_source, derive_key = excluded.derive_key,
             raw = excluded.raw, raw_cut = excluded.raw_cut, raw_lyrics = excluded.raw_lyrics,
             track_pid = excluded.track_pid",
        params![
            lib,
            pass,
            file.path.as_bytes(),
            i64::try_from(file.stat.size).unwrap_or(i64::MAX),
            file.stat.mtime_ns,
            file.stat.ctime_ns,
            super::seam_types::to_stored(file.stat.dev),
            super::seam_types::to_stored(file.stat.ino),
            file.extract_key,
            file.raw.source.name(),
            file.derive_key,
            file.stored.raw,
            i64::from(file.stored.raw_cut),
            file.stored.raw_lyrics,
            file.facts.track_pid,
        ],
    )?;
    Ok(())
}

/// Pairs each left item with the one right item of the same key, where that key belongs to
/// exactly one item on each side; an item with no key is never paired. Each key is computed once
/// per item, so the cost grows with the two lengths added, never multiplied.
pub(crate) fn pair_once<L, R, K: Hash + Eq>(
    left: &[L],
    right: &[R],
    mut left_key: impl FnMut(&L) -> Option<K>,
    mut right_key: impl FnMut(&R) -> Option<K>,
) -> Vec<(usize, usize)> {
    let mut sides: HashMap<K, (usize, usize, usize, usize)> = HashMap::new();
    for (at, item) in left.iter().enumerate() {
        if let Some(key) = left_key(item) {
            let entry = sides.entry(key).or_insert((0, 0, 0, 0));
            entry.0 += 1;
            entry.1 = at;
        }
    }
    for (at, item) in right.iter().enumerate() {
        if let Some(key) = right_key(item) {
            let entry = sides.entry(key).or_insert((0, 0, 0, 0));
            entry.2 += 1;
            entry.3 = at;
        }
    }
    let mut pairs: Vec<(usize, usize)> = sides
        .into_values()
        .filter(|(lefts, _, rights, _)| *lefts == 1 && *rights == 1)
        .map(|(_, left_at, _, right_at)| (left_at, right_at))
        .collect();
    pairs.sort_unstable();
    pairs
}

#[cfg(test)]
#[path = "scanner_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mount_proof_tests.rs"]
mod mount_proof_tests;
