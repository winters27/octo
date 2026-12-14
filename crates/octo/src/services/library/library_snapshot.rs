use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use octo_core::common::clock::Clock;
use parking_lot::Mutex;
use tracing::{debug, warn};

use super::album_ownership::LibraryAlbumIndex;
use super::album_rule::AlbumLevel;
use super::navidrome_song_walk::{
    PageSink, READER_RETRY_AFTER_DEEP, ReadAll, WalkStep, read_all_over, read_all_over_pages,
};
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::family::library_index::row_full_path;
use crate::services::family::{LibraryScope, ScopeResolver, ScopeView};
use crate::services::library::library_api::LibraryApi;
use crate::services::local::LocalSongMapping;

/// One page of the library, with how many rows Navidrome's page held; None when Navidrome could
/// not be read. Tests answer from a list.
pub type ReadPage =
    Arc<dyn Fn(i32, i32) -> BoxFuture<'static, Option<(Vec<LibrarySongRow>, usize)>> + Send + Sync>;

type Reading = Shared<BoxFuture<'static, Option<Read>>>;

/// What the scan of the library looked like at one moment: whether one is running, when the last
/// one finished, and how many folders it saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanMark {
    pub scanning: bool,
    pub last_scan: Option<String>,
    pub folder_count: Option<i64>,
}

impl ScanMark {
    /// Whether nothing scanned between this moment and `later`: no scan running at either, and
    /// the same finished scan and folder count at both.
    pub fn held_still_to(&self, later: &ScanMark) -> bool {
        !self.scanning
            && !later.scanning
            && self.last_scan.is_some()
            && self.last_scan == later.last_scan
            && self.folder_count == later.folder_count
    }
}

/// Asks the library server for its scan status now; None when it cannot say. Tests answer from a
/// script.
pub type ScanProbe = Arc<dyn Fn() -> BoxFuture<'static, Option<ScanMark>> + Send + Sync>;

/// The songs Octo filed under their names in their own language, as they are known now.
pub type OwnNamed = Arc<dyn Fn() -> Vec<LocalSongMapping> + Send + Sync>;

/// Called with each read of the library that no scan touched.
pub type StillObserver = Arc<dyn Fn(&LibraryAlbumIndex) + Send + Sync>;

/// Called whenever a fresh read of the library is asked for.
pub type RefreshHook = Arc<dyn Fn() + Send + Sync>;

/// Why the last read failed, in words, and whether it had read pages first.
struct ReadFailure {
    words: String,
    deep: bool,
}

#[derive(Default)]
struct State {
    current: Option<(Arc<LibraryAlbumIndex>, DateTime<Utc>)>,
    reading: Option<Reading>,
    failed_at: Option<DateTime<Utc>>,
    /// Why `failed_at` is set; cleared wherever it is.
    failure: Option<ReadFailure>,
    /// The whole read with Family on, every library in it (`current` keeps to the shared one),
    /// and each member's own view of it built from that, by name in lower case.
    everything: Option<Arc<LibraryAlbumIndex>>,
    viewers: HashMap<String, Arc<LibraryAlbumIndex>>,
    /// How many times the copy was marked old, and how many of those the newest read began after:
    /// the copy is old while the first is the greater.
    stale_marks: u64,
    fresh_marks: u64,
}

impl State {
    /// How long after a failed read no read begins on its own: a minute after one that read
    /// nothing, longer after one that read pages first.
    fn quiet_for(&self) -> TimeDelta {
        if self.failure.as_ref().is_some_and(|failure| failure.deep) {
            LibrarySnapshot::RETRY_AFTER_DEEP
        } else {
            LibrarySnapshot::RETRY_AFTER
        }
    }

    /// Whether a failed read is recent enough that no read begins on its own yet.
    fn quiet(&self, now: DateTime<Utc>) -> bool {
        self.failed_at
            .is_some_and(|failed| now - failed < self.quiet_for())
    }
}

struct Inner {
    read_all: ReadAll,
    clock: Clock,
    state: Mutex<State>,
    /// Which library each song is in, while Family is on: what a search counts as the
    /// library's is the shared library's, never a member's own.
    scope: Mutex<Option<ScopeResolver>>,
    /// The scan status asked for around each read, when the server can say.
    scan: Mutex<Option<ScanProbe>>,
    /// The songs Octo filed under their names in their own language, which every read is found by
    /// the catalog's names of too.
    named: Mutex<Option<OwnNamed>>,
    /// Who is handed each still read (the shared library's copy, or the read of every library),
    /// and who is told of a fresh read being asked for.
    observers: Mutex<Vec<StillObserver>>,
    whole_observers: Mutex<Vec<StillObserver>>,
    refresh_hooks: Mutex<Vec<RefreshHook>>,
    /// The run of observing, and the number of the last still read whose observing ended.
    observe: Mutex<ObserveState>,
    #[allow(
        clippy::disallowed_types,
        reason = "the snapshot's observers, whose music-root stats run through the seam's watchdog and read a timeout as Unsure, so the wait ends within one watchdog"
    )]
    observed: tokio::sync::watch::Sender<u64>,
    #[cfg(test)]
    hooks: Mutex<ObserveHooks>,
}

impl Inner {
    fn own_named(&self) -> Vec<LocalSongMapping> {
        let named = self.named.lock().clone();
        named.map(|named| named()).unwrap_or_default()
    }
}

/// Whether a row is in `scope`.
fn row_in(view: &ScopeView, scope: &LibraryScope, row: &LibrarySongRow) -> bool {
    let full = row_full_path(row.library_path.as_deref(), &row.path);
    view.allows(scope, Some(&row.id), Some(&full))
}

/// The whole library, read through Navidrome's own song list and kept, for the questions a
/// search asks of every row at once (which outside albums the library already holds). Reading it
/// is a few large requests, so it is never done on a search's own time once there is a copy: a
/// copy older than [`FRESH_FOR`](Self::FRESH_FOR) is still answered with while a new one is read,
/// and only one read runs at a time. Needs the Navidrome admin sign-in, as Spotify import does;
/// with none the answer is None and searches go out as before.
#[derive(Clone)]
pub struct LibrarySnapshot {
    inner: Arc<Inner>,
}

impl LibrarySnapshot {
    /// A copy this young is answered with as it is.
    pub const FRESH_FOR: TimeDelta = TimeDelta::minutes(5);

    /// A copy older than this is not answered with at all: the next caller waits for a read.
    pub const USABLE_FOR: TimeDelta = TimeDelta::hours(1);

    /// After a read that failed, how long callers are answered "unknown" before another is tried.
    pub const RETRY_AFTER: TimeDelta = TimeDelta::minutes(1);

    /// After a read that failed after reading pages, how long no read begins on its own (a
    /// background read, an older copy being answered with, or a caller with no usable copy,
    /// who is answered "unknown"). A read a person asks for (`refresh`) never waits.
    pub const RETRY_AFTER_DEEP: TimeDelta = READER_RETRY_AFTER_DEEP;

    /// The library read through Navidrome's native song list, as the admin.
    pub fn new(navidrome: Arc<dyn LibraryApi>) -> Self {
        Self::with_reader(read_all_over(navidrome), Clock::system())
    }

    /// Pages from `read_page` and the time from `clock` (the test seams). The pages are walked
    /// by the same code as Navidrome's, so a page asked for a row early answers by `start` and
    /// `count` from a list.
    pub fn with(read_page: ReadPage, clock: Clock) -> Self {
        Self::with_reader(read_all_over_pages(read_page), clock)
    }

    /// A walk of the whole library from `read_all` and the time from `clock`.
    pub fn with_reader(read_all: ReadAll, clock: Clock) -> Self {
        Self {
            inner: Arc::new(Inner {
                read_all,
                clock,
                state: Mutex::new(State::default()),
                scope: Mutex::new(None),
                scan: Mutex::new(None),
                named: Mutex::new(None),
                observers: Mutex::new(Vec::new()),
                whole_observers: Mutex::new(Vec::new()),
                refresh_hooks: Mutex::new(Vec::new()),
                observe: Mutex::new(ObserveState::default()),
                #[allow(
                    clippy::disallowed_methods,
                    reason = "the snapshot's observers, whose music-root stats run through the seam's watchdog and read a timeout as Unsure, so the wait ends within one watchdog"
                )]
                observed: tokio::sync::watch::Sender::new(0),
                #[cfg(test)]
                hooks: Mutex::new(ObserveHooks::default()),
            }),
        }
    }

    /// Keeps the library's copy to the shared library while Family is on: a song only in a
    /// member's own library is not the library's, for anyone else.
    pub fn with_scope(self, scope: ScopeResolver) -> Self {
        *self.inner.scope.lock() = Some(scope);
        self
    }

    /// Finds the songs of `named` by the catalog's names of them too.
    pub fn with_own_named(self, named: OwnNamed) -> Self {
        *self.inner.named.lock() = Some(named);
        self
    }

    /// Asks the scan status before and after each read of the library, so a read a scan ran
    /// through or changed is never taken as the library as it stands.
    pub fn with_scan_probe(self, probe: ScanProbe) -> Self {
        *self.inner.scan.lock() = Some(probe);
        self
    }

    /// Hands `observer` the shared library's copy of every read of the library that no scan
    /// touched. Observing runs after the read is handed out, one read at a time; a read that lands
    /// while one is observed waits, and only the newest waiting read is observed next.
    pub fn on_still_read(&self, observer: StillObserver) {
        self.inner.observers.lock().push(observer);
    }

    /// [`Self::on_still_read`] with the read of every library when Family made one, members'
    /// own songs included.
    pub fn on_still_read_whole(&self, observer: StillObserver) {
        self.inner.whole_observers.lock().push(observer);
    }

    /// Tells `hook` whenever a fresh read of the library is asked for.
    pub fn on_refresh(&self, hook: RefreshHook) {
        self.inner.refresh_hooks.lock().push(hook);
    }

    /// The library as `scope` sees it: [`Self::current`] for the shared library, and for a
    /// member the shared library with their own songs added (never another member's).
    pub async fn current_for(&self, scope: &LibraryScope) -> Option<Arc<LibraryAlbumIndex>> {
        let shared = self.current().await?;
        let LibraryScope::Viewer(user) = scope else {
            return Some(shared);
        };
        let resolver = self.inner.scope.lock().clone().filter(ScopeResolver::active)?;
        let key = user.trim().to_lowercase();
        let everything = {
            let state = self.inner.state.lock();
            if let Some(view) = state.viewers.get(&key) {
                return Some(Arc::clone(view));
            }
            state.everything.clone()
        };
        let Some(everything) = everything else {
            return Some(shared);
        };
        let scopes = resolver.view();
        let view = Arc::new(
            LibraryAlbumIndex::new(
                everything
                    .rows()
                    .iter()
                    .filter(|row| row_in(&scopes, scope, row))
                    .map(|row| (**row).clone()),
            )
            .also_named(&self.inner.own_named()),
        );
        self.inner.state.lock().viewers.insert(key, Arc::clone(&view));
        Some(view)
    }

    /// The library as last read, reading it first when there is no usable copy.
    pub async fn current(&self) -> Option<Arc<LibraryAlbumIndex>> {
        let reading = {
            let mut state = self.inner.state.lock();
            let now = self.inner.clock.now();
            if let Some((index, at)) = &state.current {
                let age = now - *at;
                if age < Self::FRESH_FOR && state.stale_marks == state.fresh_marks {
                    return Some(Arc::clone(index));
                }
                if age < Self::USABLE_FOR {
                    let index = Arc::clone(index);
                    if state.reading.is_none() && !state.quiet(now) {
                        state.reading = Some(self.start_read(state.stale_marks));
                    }
                    return Some(index);
                }
            }
            // No usable copy: a caller that would wait for a read holds off as the background
            // does after a failed read. Only `refresh` reads through it.
            if state.reading.is_none() && state.quiet(now) {
                return None;
            }
            match &state.reading {
                Some(reading) => reading.clone(),
                None => {
                    let reading = self.start_read(state.stale_marks);
                    state.reading = Some(reading.clone());
                    reading
                }
            }
        };
        reading.await.map(|read| read.index)
    }

    /// Whether the snapshot is holding off after a failed read: no copy younger than
    /// [`Self::USABLE_FOR`], no read running, and the failure inside its quiet window
    /// ([`Self::RETRY_AFTER`], or [`Self::RETRY_AFTER_DEEP`] after one that read pages). For a
    /// caller that reads the library on a timer of its own (the identity sweep).
    pub fn holding_off(&self) -> bool {
        let state = self.inner.state.lock();
        let now = self.inner.clock.now();
        let usable = state
            .current
            .as_ref()
            .is_some_and(|(_, at)| now - *at < Self::USABLE_FOR);
        !usable && state.reading.is_none() && state.quiet(now)
    }

    /// Why the last read failed, as a sentence people read ("Octo could not read your library
    /// from Navidrome." and what Octo knows of why), or None when the last read succeeded or
    /// none failed yet.
    pub fn failure_words(&self) -> Option<String> {
        self.inner
            .state
            .lock()
            .failure
            .as_ref()
            .map(|failure| failure.words.clone())
    }

    /// Marks the copy old: the next caller is answered with it while a new read runs, however
    /// young it is. For a change made to the library's files, which no read yet shows.
    pub fn mark_stale(&self) {
        self.inner.state.lock().stale_marks += 1;
    }

    /// Whether the copy was marked old and no read has begun since.
    pub fn is_stale(&self) -> bool {
        let state = self.inner.state.lock();
        state.stale_marks != state.fresh_marks
    }

    /// The library as last read, of any age, and never waiting for a read or starting one: the
    /// read of every library when there is one (Family on), else the shared library's. None
    /// before the first read.
    pub fn latest(&self) -> Option<Arc<LibraryAlbumIndex>> {
        let state = self.inner.state.lock();
        state
            .everything
            .clone()
            .or_else(|| state.current.as_ref().map(|(index, _)| Arc::clone(index)))
    }

    /// The shared library as last read, of any age, and never waiting for a read or starting one.
    /// None before the first read.
    pub fn shared_latest(&self) -> Option<Arc<LibraryAlbumIndex>> {
        self.inner
            .state
            .lock()
            .current
            .as_ref()
            .map(|(index, _)| Arc::clone(index))
    }

    /// Starts a read on a task of its own when the copy is older than [`Self::FRESH_FOR`], was
    /// marked old, or there is none, unless one is running or the last one failed less than
    /// [`Self::RETRY_AFTER`] ago ([`Self::RETRY_AFTER_DEEP`] after a failure that read pages
    /// first). Never waits, and does nothing outside a runtime.
    pub fn read_in_background(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut state = self.inner.state.lock();
        if state.reading.is_some() {
            return;
        }
        let now = self.inner.clock.now();
        if let Some((_, at)) = &state.current
            && now - *at < Self::FRESH_FOR
            && state.stale_marks == state.fresh_marks
        {
            return;
        }
        if state.quiet(now) {
            return;
        }
        state.reading = Some(self.start_read(state.stale_marks));
    }

    /// Of `rows`, those in the shared library: every one while songs are not told apart.
    pub fn shared_rows(&self, rows: &[Arc<LibrarySongRow>]) -> Vec<Arc<LibrarySongRow>> {
        let Some(resolver) = self.inner.scope.lock().clone() else {
            return rows.to_vec();
        };
        let view = resolver.shared_view();
        rows.iter()
            .filter(|row| row_in(&view, &LibraryScope::Shared, row))
            .cloned()
            .collect()
    }

    /// The songs only `member` has, in a library of their own, as the last whole read had them.
    /// No songs while Family is off or when no read has seen members' songs.
    pub fn own_rows(&self, member: &str) -> Vec<Arc<LibrarySongRow>> {
        let Some(resolver) = self.inner.scope.lock().clone().filter(ScopeResolver::active) else {
            return Vec::new();
        };
        let Some(everything) = self.inner.state.lock().everything.clone() else {
            return Vec::new();
        };
        let view = resolver.view();
        let viewer = LibraryScope::Viewer(member.trim().to_string());
        everything
            .rows()
            .iter()
            .filter(|row| row_in(&view, &viewer, row) && !row_in(&view, &LibraryScope::Shared, row))
            .cloned()
            .collect()
    }

    /// When the copy answered with now was read, or None before the first read.
    pub fn read_at_utc(&self) -> Option<DateTime<Utc>> {
        self.inner.state.lock().current.as_ref().map(|(_, at)| *at)
    }

    /// A copy read from now on, for a caller that knows the library changed (Library health's
    /// "Check again", after its own fixes). A read already running is joined rather than doubled.
    /// A still read is answered once its observing has ended, so what the observers settle is
    /// settled by then.
    pub async fn refresh(&self) -> Option<Arc<LibraryAlbumIndex>> {
        let hooks: Vec<RefreshHook> = self.inner.refresh_hooks.lock().clone();
        for hook in hooks {
            hook();
        }
        let reading = {
            let mut state = self.inner.state.lock();
            state.failed_at = None;
            state.failure = None;
            match &state.reading {
                Some(reading) => reading.clone(),
                None => {
                    let reading = self.start_read(state.stale_marks);
                    state.reading = Some(reading.clone());
                    reading
                }
            }
        };
        let read = reading.await?;
        if let Some(generation) = read.generation {
            self.observed(generation).await;
        }
        Some(read.index)
    }

    /// Waits until the observing of the still read numbered `generation`, or of a later one, has
    /// ended.
    #[allow(
        clippy::disallowed_methods,
        reason = "the snapshot's observers, whose music-root stats run through the seam's watchdog and read a timeout as Unsure, so the wait ends within one watchdog"
    )]
    async fn observed(&self, generation: u64) {
        let mut seen = self.inner.observed.subscribe();
        let _ = seen.wait_for(|seen| *seen >= generation).await;
    }

    /// Waits until every still read so far has been observed (tests).
    #[cfg(test)]
    pub async fn settled(&self) {
        let generation = self.inner.observe.lock().generation;
        self.observed(generation).await;
    }

    /// A read on a task of its own and without any caller: one caller giving up does not stop
    /// a read every later caller will use. Called with the state locked, so the read cannot
    /// finish (and clear `reading`) before it is stored.
    fn start_read(&self, marks: u64) -> Reading {
        let inner = Arc::clone(&self.inner);
        let task = tokio::spawn(async move {
            let _done = ReadDone(Arc::clone(&inner));
            read(&inner, marks).await
        });
        task.map(Result::unwrap_or_default).boxed().shared()
    }
}

/// Lets go of the read when it ends, however it ends.
struct ReadDone(Arc<Inner>);

impl Drop for ReadDone {
    fn drop(&mut self) {
        self.0.state.lock().reading = None;
    }
}

/// One read of the library, and its number when it was still (handed to the observers).
#[derive(Clone)]
struct Read {
    index: Arc<LibraryAlbumIndex>,
    generation: Option<u64>,
}

/// `marks` is how many times the copy was marked old when the read was started: a read answers
/// for those, and a mark made after (while it runs) still counts once it ends.
async fn read(inner: &Arc<Inner>, marks: u64) -> Option<Read> {
    let clock = Instant::now();
    let probe = inner.scan.lock().clone();
    let before = match &probe {
        Some(probe) => probe().await,
        None => None,
    };
    let rows: Arc<Mutex<Vec<LibrarySongRow>>> = Arc::default();
    // One copy of each album level for the whole read: the rows of one album share it, whatever
    // pages they came on, and whatever pass a failed one was followed by.
    let levels: Arc<Mutex<HashSet<Arc<AlbumLevel>>>> = Arc::default();
    let sink: PageSink = {
        let (rows, levels) = (Arc::clone(&rows), Arc::clone(&levels));
        Box::new(move |step| {
            match step {
                WalkStep::Restart => rows.lock().clear(),
                WalkStep::Page(mut page) => {
                    {
                        let mut levels = levels.lock();
                        for row in &mut page {
                            match levels.get(&*row.album_level) {
                                Some(known) => row.album_level = Arc::clone(known),
                                None => {
                                    levels.insert(Arc::clone(&row.album_level));
                                }
                            }
                        }
                    }
                    rows.lock().extend(page);
                }
            }
            Ok(())
        })
    };
    if let Err((failure, deep)) = (inner.read_all)(sink).await {
        if deep {
            warn!("Could not read the library for album ownership: {failure}");
        } else {
            debug!("Could not read the library for album ownership: {failure}");
        }
        let mut state = inner.state.lock();
        state.failed_at = Some(inner.clock.now());
        state.failure = Some(ReadFailure {
            words: failure.words(),
            deep,
        });
        return None;
    }
    let rows = std::mem::take(&mut *rows.lock());
    let after = match &probe {
        Some(probe) => probe().await,
        None => None,
    };
    let still = matches!((&before, &after), (Some(before), Some(after)) if before.held_still_to(after));
    let read = rows.len();
    // While members have libraries of their own (Family on, or turned off with their libraries
    // still there), the library's copy is the shared library's; members' own songs are kept
    // aside for their own view.
    let resolver = inner.scope.lock().clone().filter(ScopeResolver::keeps_shared);
    let named = inner.own_named();
    let (index, everything) = match resolver {
        Some(resolver) => {
            let scopes = resolver.shared_view();
            let (shared, own): (Vec<LibrarySongRow>, Vec<LibrarySongRow>) = rows
                .into_iter()
                .partition(|row| row_in(&scopes, &LibraryScope::Shared, row));
            let shared_index = Arc::new(
                LibraryAlbumIndex::new(shared)
                    .with_still(still)
                    .also_named(&named),
            );
            let everything = (!own.is_empty()).then(|| {
                Arc::new(
                    LibraryAlbumIndex::new(shared_index.rows().iter().map(|row| (**row).clone()).chain(own))
                        .with_still(still)
                        .also_named(&named),
                )
            });
            (shared_index, everything)
        }
        None => (
            Arc::new(LibraryAlbumIndex::new(rows).with_still(still).also_named(&named)),
            None,
        ),
    };
    {
        let mut state = inner.state.lock();
        state.current = Some((Arc::clone(&index), inner.clock.now()));
        state.everything = everything.clone();
        state.viewers.clear();
        state.failed_at = None;
        state.failure = None;
        state.fresh_marks = marks;
    }
    debug!(
        "Read {read} library songs for album ownership in {} ms (still: {still})",
        clock.elapsed().as_millis()
    );
    let generation = still.then(|| hand_to_observers(inner, Arc::clone(&index), everything));
    Some(Read { index, generation })
}

/// A still read waiting for its observers: its number, the shared library's copy and the read of
/// every library when Family made one.
type Observation = (u64, Arc<LibraryAlbumIndex>, Option<Arc<LibraryAlbumIndex>>);

/// Who is observing still reads: one run at a time, and the newest read waiting for the next.
#[derive(Default)]
struct ObserveState {
    running: bool,
    next: Option<Observation>,
    /// The number the last still read got.
    generation: u64,
    /// The run going now (tests abort it).
    #[cfg(test)]
    task: Option<tokio::task::AbortHandle>,
}

/// Steps of the observing a test can hold or break. Each does nothing unless armed.
#[cfg(test)]
#[derive(Default)]
struct ObserveHooks {
    /// Runs as a still read starts to hand itself over, before it takes the observing state.
    before_hand_over: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs when a run found no read waiting, before it ends.
    at_idle: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs in the run's own code before each read's observers.
    in_run: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Runs one of the test hooks, with the hooks themselves free while it runs.
#[cfg(test)]
fn run_hook(inner: &Inner, pick: fn(&ObserveHooks) -> Option<Arc<dyn Fn() + Send + Sync>>) {
    let hook = pick(&inner.hooks.lock());
    if let Some(hook) = hook {
        hook();
    }
}

/// Gives a still read to the observers: a run starts when none is going; otherwise the read waits
/// for the next one, in place of any older read waiting. Returns the read's number, published once
/// its observing ends.
fn hand_to_observers(
    inner: &Arc<Inner>,
    index: Arc<LibraryAlbumIndex>,
    everything: Option<Arc<LibraryAlbumIndex>>,
) -> u64 {
    #[cfg(test)]
    run_hook(inner, |hooks| hooks.before_hand_over.clone());
    let mut state = inner.observe.lock();
    state.generation += 1;
    let generation = state.generation;
    if state.running {
        state.next = Some((generation, index, everything));
        return generation;
    }
    state.running = true;
    let run = tokio::spawn(observe_runs(Arc::clone(inner), (generation, index, everything)));
    #[cfg(test)]
    {
        state.task = Some(run.abort_handle());
    }
    #[cfg(not(test))]
    drop(run);
    generation
}

/// Ends a run of observing however it ends: on a panic or a cancel, the run is marked over and
/// the newest read it was given is published, so nobody waits for it.
struct RunOver {
    inner: Arc<Inner>,
    newest: u64,
    done: bool,
}

impl Drop for RunOver {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let newest = {
            let mut state = self.inner.observe.lock();
            state.running = false;
            let waiting = state.next.take().map_or(0, |(generation, _, _)| generation);
            self.newest.max(waiting)
        };
        publish(&self.inner, newest);
    }
}

fn publish(inner: &Inner, generation: u64) {
    inner.observed.send_modify(|seen| *seen = (*seen).max(generation));
}

/// Hands each read to the observers in turn, the newest waiting one next, until none waits.
async fn observe_runs(inner: Arc<Inner>, first: Observation) {
    let mut over = RunOver {
        inner: Arc::clone(&inner),
        newest: first.0,
        done: false,
    };
    let mut observation = first;
    loop {
        #[cfg(test)]
        run_hook(&inner, |hooks| hooks.in_run.clone());
        let (generation, index, everything) = observation;
        let observers: Vec<StillObserver> = inner.observers.lock().clone();
        for observer in observers {
            let index = Arc::clone(&index);
            if let Err(e) = tokio::task::spawn_blocking(move || observer(&index)).await {
                warn!("A reader of the library's still read failed: {e}");
            }
        }
        let whole = everything.unwrap_or(index);
        let observers: Vec<StillObserver> = inner.whole_observers.lock().clone();
        for observer in observers {
            let whole = Arc::clone(&whole);
            if let Err(e) = tokio::task::spawn_blocking(move || observer(&whole)).await {
                warn!("A reader of the library's still read failed: {e}");
            }
        }
        publish(&inner, generation);
        let mut state = inner.observe.lock();
        match state.next.take() {
            Some(next) => {
                over.newest = next.0;
                observation = next;
            }
            None => {
                #[cfg(test)]
                run_hook(&inner, |hooks| hooks.at_idle.clone());
                state.running = false;
                over.done = true;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "test harness hold points; the test body holds no gate guard at these waits"
    )]

    use super::*;
    use crate::services::family::library_index::scope_for_tests;
    use crate::services::library::navidrome_song_walk::{FailureKind, SongSort, WalkEnd, WalkFailure};

    fn row(id: &str, library_path: &str, artist: &str, title: &str, album: &str) -> LibrarySongRow {
        LibrarySongRow {
            id: id.into(),
            path: format!("{artist}/{album}/{title}.flac"),
            library_path: Some(library_path.into()),
            size: 1,
            suffix: "flac".into(),
            bit_rate: 900,
            title: title.into(),
            artist: artist.into(),
            duration: Some(200),
            album: Some(album.into()),
            album_id: Some(format!("al-{album}")),
            album_artist: Some(artist.into()),
            ..Default::default()
        }
    }

    fn snapshot(rows: Vec<LibrarySongRow>) -> LibrarySnapshot {
        LibrarySnapshot::with(
            Arc::new(move |start, _| {
                let page = if start == 0 { rows.clone() } else { Vec::new() };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        )
    }

    fn library() -> Vec<LibrarySongRow> {
        vec![
            row("shared-1", "/music", "Portishead", "Roads", "Dummy"),
            row("sam-1", "/members/sam", "Massive Attack", "Teardrop", "Mezzanine"),
            row("alex-1", "/members/alex", "Bjork", "Joga", "Homogenic"),
        ]
    }

    #[tokio::test]
    async fn listener_search_keeps_outside_song_owned_only_by_another_member() {
        let snapshot = snapshot(library()).with_scope(scope_for_tests(true, &[("alex", 3), ("sam", 4)]));
        let shared = snapshot.current().await.expect("read");
        // Only Sam has Teardrop, so to anyone else it is still an outside song to show.
        assert!(
            shared
                .find(
                    "Teardrop",
                    Some("Massive Attack"),
                    Some(200),
                    &[],
                    Some("Mezzanine")
                )
                .is_none()
        );
        assert!(
            shared
                .same_album(Some("Mezzanine"), Some("Massive Attack"))
                .is_empty()
        );
        assert!(
            shared
                .find("Roads", Some("Portishead"), Some(200), &[], None)
                .is_some()
        );

        let alex = snapshot
            .current_for(&LibraryScope::Viewer("alex".into()))
            .await
            .expect("read");
        assert!(
            alex.find("Joga", Some("Bjork"), Some(200), &[], None).is_some(),
            "their own"
        );
        assert!(
            alex.find("Teardrop", Some("Massive Attack"), Some(200), &[], None)
                .is_none()
        );
        assert!(
            alex.find("Roads", Some("Portishead"), Some(200), &[], None)
                .is_some()
        );
        let sam = snapshot
            .current_for(&LibraryScope::Viewer("Sam".into()))
            .await
            .expect("read");
        assert!(
            sam.find("Teardrop", Some("Massive Attack"), Some(200), &[], None)
                .is_some()
        );
    }

    #[tokio::test]
    async fn without_member_libraries_every_song_counts() {
        let snapshot = snapshot(library()).with_scope(scope_for_tests(false, &[]));
        let all = snapshot.current().await.expect("read");
        assert_eq!(all.song_count(), 3);
        let unscoped = snapshot_unscoped().current().await.expect("read");
        assert_eq!(unscoped.song_count(), 3);
    }

    #[tokio::test]
    async fn with_family_turned_off_members_songs_are_still_not_the_librarys() {
        let snapshot = snapshot(library()).with_scope(scope_for_tests(false, &[("alex", 3), ("sam", 4)]));
        let shared = snapshot.current().await.expect("read");
        assert_eq!(shared.song_count(), 1);
        assert!(
            shared
                .find("Teardrop", Some("Massive Attack"), Some(200), &[], None)
                .is_none()
        );
    }

    fn snapshot_unscoped() -> LibrarySnapshot {
        snapshot(library())
    }

    fn mark(scanning: bool, last: &str, folders: i64) -> Option<ScanMark> {
        Some(ScanMark {
            scanning,
            last_scan: Some(last.to_string()),
            folder_count: Some(folders),
        })
    }

    /// A probe that answers the scripted marks in order, then nothing.
    fn probe_of(marks: Vec<Option<ScanMark>>) -> ScanProbe {
        let marks = Arc::new(Mutex::new(std::collections::VecDeque::from(marks)));
        Arc::new(move || {
            let next = marks.lock().pop_front().flatten();
            Box::pin(async move { next })
        })
    }

    fn still_of(marks: Vec<Option<ScanMark>>) -> LibrarySnapshot {
        let rows = vec![row("a", "/music", "Portishead", "Roads", "Dummy")];
        snapshot(rows).with_scan_probe(probe_of(marks))
    }

    #[tokio::test]
    async fn a_read_with_the_same_finished_scan_at_both_ends_is_still() {
        let snapshot = still_of(vec![mark(false, "t1", 40), mark(false, "t1", 40)]);
        assert!(snapshot.current().await.expect("read").still);
    }

    #[tokio::test]
    async fn a_read_during_which_the_scan_moved_on_is_not_still() {
        let finished = still_of(vec![mark(false, "t1", 40), mark(false, "t2", 40)]);
        assert!(!finished.current().await.expect("read").still);
        let folders = still_of(vec![mark(false, "t1", 40), mark(false, "t1", 41)]);
        assert!(!folders.current().await.expect("read").still);
    }

    #[tokio::test]
    async fn a_scan_running_at_either_end_makes_a_read_not_still() {
        let at_start = still_of(vec![mark(true, "t1", 40), mark(false, "t1", 40)]);
        assert!(!at_start.current().await.expect("read").still);
        let at_end = still_of(vec![mark(false, "t1", 40), mark(true, "t1", 40)]);
        assert!(!at_end.current().await.expect("read").still);
    }

    #[tokio::test]
    async fn a_read_is_not_still_when_the_scan_status_cannot_be_had() {
        let silent = still_of(vec![None, None]);
        assert!(!silent.current().await.expect("read").still);
        let late = still_of(vec![mark(false, "t1", 40), None]);
        assert!(!late.current().await.expect("read").still);
        let unwatched = snapshot(vec![row("a", "/music", "Portishead", "Roads", "Dummy")]);
        assert!(!unwatched.current().await.expect("read").still);
        let never_scanned = still_of(vec![
            Some(ScanMark {
                scanning: false,
                last_scan: None,
                folder_count: Some(1),
            }),
            Some(ScanMark {
                scanning: false,
                last_scan: None,
                folder_count: Some(1),
            }),
        ]);
        assert!(!never_scanned.current().await.expect("read").still);
    }

    /// A probe that always finds the same finished scan, so every read is still.
    fn steady_probe() -> ScanProbe {
        Arc::new(|| Box::pin(async { mark(false, "t1", 40) }))
    }

    fn steady(rows: Vec<LibrarySongRow>) -> LibrarySnapshot {
        snapshot(rows).with_scan_probe(steady_probe())
    }

    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// An observer that holds on its first call until the test lets it go, and counts every call.
    /// Returns it, a receiver told when the first call began, the release, and the count.
    fn held_observer() -> (
        StillObserver,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (entered, began) = std::sync::mpsc::channel();
        let (release, go) = std::sync::mpsc::channel::<()>();
        let go = Mutex::new(go);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let observer: StillObserver = Arc::new(move |_| {
            if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                let _ = entered.send(());
                let _ = go.lock().recv_timeout(std::time::Duration::from_secs(30));
            }
        });
        (observer, began, release, calls)
    }

    /// Waits for `done` on the runtime's own time, at most the bound.
    async fn until(done: impl Fn() -> bool) {
        tokio::time::timeout(BOUND, async {
            while !done() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("within the bound");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_still_read_is_handed_out_while_its_observer_is_held() {
        let snapshot = steady(library());
        let (observer, began, release, _) = held_observer();
        snapshot.on_still_read(observer);
        let index = tokio::time::timeout(BOUND, snapshot.current())
            .await
            .expect("handed out while the observer holds")
            .expect("read");
        assert!(index.still);
        tokio::task::spawn_blocking(move || began.recv_timeout(BOUND))
            .await
            .expect("joined")
            .expect("the observer ran");
        release.send(()).expect("released");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_refresh_answers_once_its_still_read_was_observed_and_at_once_for_one_that_is_not_still() {
        use std::sync::atomic::Ordering;
        let snapshot = steady(library());
        let (observer, began, release, calls) = held_observer();
        snapshot.on_still_read(observer);
        let refreshing = {
            let snapshot = snapshot.clone();
            tokio::spawn(async move { snapshot.refresh().await })
        };
        tokio::task::spawn_blocking(move || began.recv_timeout(BOUND))
            .await
            .expect("joined")
            .expect("the observer ran");
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!refreshing.is_finished(), "the observer still holds");
        release.send(()).expect("released");
        let fresh = tokio::time::timeout(BOUND, refreshing)
            .await
            .expect("within the bound")
            .expect("joined");
        assert!(fresh.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A read a scan may have touched is never observed, so nothing is waited for.
        let unwatched = snapshot_unscoped();
        let (observer, _began, _release, calls) = held_observer();
        unwatched.on_still_read(observer);
        let read = tokio::time::timeout(BOUND, unwatched.refresh())
            .await
            .expect("at once")
            .expect("read");
        assert!(!read.still);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_read_landing_as_a_run_finds_nothing_waiting_is_still_observed() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let snapshot = steady(library());
        let calls = Arc::new(AtomicUsize::new(0));
        {
            let calls = Arc::clone(&calls);
            snapshot.on_still_read(Arc::new(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
            }));
        }
        let (landing, landed) = std::sync::mpsc::channel::<()>();
        let landed = Mutex::new(landed);
        let hand_overs = Arc::new(AtomicUsize::new(0));
        let waited = Arc::new(AtomicBool::new(false));
        {
            let mut hooks = snapshot.inner.hooks.lock();
            let counted = Arc::clone(&hand_overs);
            hooks.before_hand_over = Some(Arc::new(move || {
                if counted.fetch_add(1, Ordering::SeqCst) == 1 {
                    let _ = landing.send(());
                }
            }));
            let waited = Arc::clone(&waited);
            hooks.at_idle = Some(Arc::new(move || {
                if !waited.swap(true, Ordering::SeqCst) {
                    let _ = landed.lock().recv_timeout(BOUND);
                }
            }));
        }
        snapshot.current().await.expect("the first read");
        until(|| snapshot.inner.state.lock().reading.is_none()).await;
        tokio::time::timeout(BOUND, snapshot.refresh())
            .await
            .expect("the second read was observed")
            .expect("read");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn reads_landing_during_one_run_are_observed_next_by_the_newest_and_all_are_published() {
        let snapshot = steady(library());
        let seen: Arc<Mutex<Vec<Arc<LibraryAlbumIndex>>>> = Arc::new(Mutex::new(Vec::new()));
        let (observer, began, release, _) = held_observer();
        snapshot.on_still_read(observer);
        {
            let seen = Arc::clone(&seen);
            snapshot.on_still_read(Arc::new(move |index| {
                seen.lock().push(Arc::new(LibraryAlbumIndex::new(
                    index.rows().iter().map(|row| (**row).clone()),
                )));
            }));
        }
        let first = snapshot.current().await.expect("the first read");
        tokio::task::spawn_blocking(move || began.recv_timeout(BOUND))
            .await
            .expect("joined")
            .expect("the observer holds");
        until(|| snapshot.inner.state.lock().reading.is_none()).await;
        let mut refreshes = Vec::new();
        for generation in 2..=4 {
            let refreshing = {
                let snapshot = snapshot.clone();
                tokio::spawn(async move { snapshot.refresh().await })
            };
            until(|| {
                snapshot.inner.observe.lock().generation == generation
                    && snapshot.inner.state.lock().reading.is_none()
            })
            .await;
            refreshes.push(refreshing);
        }
        release.send(()).expect("released");
        for refreshing in refreshes {
            tokio::time::timeout(BOUND, refreshing)
                .await
                .expect("published")
                .expect("joined")
                .expect("read");
        }
        assert_eq!(*snapshot.inner.observed.borrow(), 4);
        let seen = seen.lock();
        assert_eq!(seen.len(), 2, "the first read and the newest one");
        assert_eq!(seen[0].song_count(), first.song_count());
        assert_eq!(
            snapshot.inner.observe.lock().next.as_ref().map(|next| next.0),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn a_run_that_panics_or_is_aborted_still_publishes_and_the_next_read_is_observed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let snapshot = steady(library());
        let calls = Arc::new(AtomicUsize::new(0));
        {
            let calls = Arc::clone(&calls);
            snapshot.on_still_read(Arc::new(move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
            }));
        }
        let once = Arc::new(AtomicUsize::new(0));
        {
            let once = Arc::clone(&once);
            snapshot.inner.hooks.lock().in_run = Some(Arc::new(move || {
                if once.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("the run broke");
                }
            }));
        }
        snapshot.current().await.expect("read");
        tokio::time::timeout(BOUND, snapshot.settled())
            .await
            .expect("published");
        assert!(!snapshot.inner.observe.lock().running);
        tokio::time::timeout(BOUND, snapshot.refresh())
            .await
            .expect("observed")
            .expect("read");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the read after the panic");

        // Aborted while its observer holds.
        let aborted = steady(library());
        let (observer, began, release, calls) = held_observer();
        aborted.on_still_read(observer);
        aborted.current().await.expect("read");
        tokio::task::spawn_blocking(move || began.recv_timeout(BOUND))
            .await
            .expect("joined")
            .expect("the observer holds");
        aborted.inner.observe.lock().task.take().expect("a run").abort();
        tokio::time::timeout(BOUND, aborted.settled())
            .await
            .expect("published");
        until(|| !aborted.inner.observe.lock().running).await;
        release.send(()).expect("released");
        tokio::time::timeout(BOUND, aborted.refresh())
            .await
            .expect("observed")
            .expect("read");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    struct NoSettings;

    impl crate::services::library::album_rule::RuleSettings for NoSettings {
        fn ready(&self) -> bool {
            false
        }

        fn read(&self) -> BoxFuture<'static, crate::services::library::album_rule::SettingRead> {
            Box::pin(async { crate::services::library::album_rule::SettingRead::NoIdentity })
        }
    }

    #[tokio::test]
    async fn with_family_the_rule_reader_sees_the_shared_library_and_the_written_memory_sees_every_library() {
        use crate::services::library::album_rule::AlbumRuleReader;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let snapshot = steady(library()).with_scope(scope_for_tests(true, &[("alex", 3), ("sam", 4)]));
        let reader = Arc::new(AlbumRuleReader::new(Arc::new(NoSettings), Clock::system(), None));
        let before = reader.rules(None);
        let (shared, whole) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        {
            let (reader, shared) = (Arc::clone(&reader), Arc::clone(&shared));
            snapshot.on_still_read(Arc::new(move |index| {
                shared.store(index.song_count(), Ordering::SeqCst);
                reader.observe(index);
            }));
            let whole = Arc::clone(&whole);
            snapshot.on_still_read_whole(Arc::new(move |index| {
                whole.store(index.song_count(), Ordering::SeqCst);
            }));
        }
        snapshot.current().await.expect("read");
        tokio::time::timeout(BOUND, snapshot.settled())
            .await
            .expect("observed");
        assert_eq!(shared.load(Ordering::SeqCst), 1);
        assert_eq!(whole.load(Ordering::SeqCst), 3);
        assert_eq!(reader.rules(None), before);
    }

    #[tokio::test]
    async fn a_fresh_read_tells_the_refresh_hooks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let snapshot = snapshot(library());
        let told = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&told);
        snapshot.on_refresh(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        snapshot.current().await.expect("read");
        assert_eq!(told.load(Ordering::SeqCst), 0, "an ordinary read asks nothing");
        snapshot.refresh().await.expect("read");
        assert_eq!(told.load(Ordering::SeqCst), 1);
    }

    /// A snapshot over one row that counts the reads of the list.
    fn counted() -> (LibrarySnapshot, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let snapshot = LibrarySnapshot::with(
            Arc::new(move |start, _| {
                if start == 0 {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                let page = if start == 0 {
                    vec![row("a", "/music", "Portishead", "Roads", "Dummy")]
                } else {
                    Vec::new()
                };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        );
        (snapshot, reads)
    }

    #[tokio::test]
    async fn a_copy_marked_old_is_answered_with_while_a_new_read_runs_and_a_young_one_is_left_alone() {
        use std::sync::atomic::Ordering;
        let (snapshot, reads) = counted();
        let first = snapshot.current().await.expect("read");
        assert!(!snapshot.is_stale());
        // Young and not marked: answered as it is, no read begins (the refresh then is the second read).
        let again = snapshot.current().await.expect("the copy");
        assert!(Arc::ptr_eq(&first, &again));
        snapshot.mark_stale();
        assert!(snapshot.is_stale());
        reads.store(0, Ordering::SeqCst);

        // Marked: the old copy is answered with at once, and a read begins that a refresh joins.
        let old = snapshot.current().await.expect("the old copy");
        assert!(Arc::ptr_eq(&first, &old));
        assert!(snapshot.is_stale(), "the copy is old until the new one is in");
        let fresh = snapshot.refresh().await.expect("the new copy");
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "the refresh joined the read the mark began"
        );
        assert!(!Arc::ptr_eq(&first, &fresh));
        assert!(!snapshot.is_stale());
    }

    #[tokio::test]
    async fn a_mark_made_while_a_read_runs_still_counts_after_that_read_ends() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (counter, held) = (Arc::clone(&reads), Arc::clone(&gate));
        let snapshot = LibrarySnapshot::with(
            Arc::new(move |start, _| {
                let (counter, held) = (Arc::clone(&counter), Arc::clone(&held));
                Box::pin(async move {
                    // The second read waits here until the test lets it go.
                    if start == 0 && counter.fetch_add(1, Ordering::SeqCst) == 1 {
                        held.notified().await;
                    }
                    let page = if start == 0 {
                        vec![row("a", "/music", "Portishead", "Roads", "Dummy")]
                    } else {
                        Vec::new()
                    };
                    let count = page.len();
                    Some((page, count))
                })
            }),
            Clock::system(),
        );
        snapshot.current().await.expect("read");
        snapshot.mark_stale();
        // Begins the second read, which holds at the gate.
        snapshot.current().await.expect("the old copy");
        snapshot.mark_stale();
        gate.notify_one();
        snapshot.refresh().await.expect("the second read");
        assert!(snapshot.is_stale(), "the second mark came after that read began");
        snapshot.refresh().await.expect("a third read");
        assert!(!snapshot.is_stale());
    }

    #[tokio::test]
    async fn latest_answers_a_copy_of_any_age_without_reading_and_none_before_the_first() {
        use std::sync::atomic::Ordering;
        let (snapshot, reads) = counted();
        assert!(snapshot.latest().is_none());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "asking for the latest never reads"
        );
        let read = snapshot.current().await.expect("read");
        assert!(Arc::ptr_eq(&read, &snapshot.latest().expect("the copy")));
        snapshot.mark_stale();
        assert!(Arc::ptr_eq(&read, &snapshot.latest().expect("the old copy")));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_songs_of_one_album_share_one_album_level_across_the_pages_of_a_read() {
        use crate::services::library::album_rule::AlbumColumns;
        // Each row is built on its own, as each page's answer is parsed on its own.
        let song = |id: &str, album: &str| LibrarySongRow {
            album_level: Arc::new(AlbumLevel::new(
                AlbumColumns {
                    album: album.into(),
                    album_artist: "Artist".into(),
                    ..Default::default()
                },
                [("genre".to_string(), vec!["Rock".to_string()])],
            )),
            ..row(id, "/music", "Artist", id, album)
        };
        let full = crate::services::library::navidrome_song_walk::PAGE;
        // Navidrome's hash ids scatter one album over both pages, between other albums.
        let list: Vec<LibrarySongRow> = (0..full)
            .map(|at| {
                if at % 2 == 0 {
                    song(&format!("x{at}"), "Album X")
                } else {
                    song(&format!("y{at}"), "Album Y")
                }
            })
            .chain([song("y-last", "Album Y"), song("x-last", "Album X")])
            .collect();
        let snapshot = LibrarySnapshot::with(
            Arc::new(move |start, count| {
                let page: Vec<LibrarySongRow> = list
                    .iter()
                    .skip(start as usize)
                    .take(count as usize)
                    .cloned()
                    .collect();
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        );
        let index = snapshot.current().await.expect("read");
        let level_of = |id: &str| {
            Arc::clone(
                &index
                    .rows()
                    .iter()
                    .find(|row| row.id == id)
                    .expect("the row")
                    .album_level,
            )
        };
        assert!(Arc::ptr_eq(&level_of("x0"), &level_of("x-last")));
        assert!(Arc::ptr_eq(&level_of("x0"), &level_of("x2")));
        assert!(Arc::ptr_eq(&level_of("y1"), &level_of("y-last")));
        assert!(!Arc::ptr_eq(&level_of("x0"), &level_of("y1")));
    }

    #[tokio::test]
    async fn latest_prefers_the_read_of_every_library_when_members_have_their_own() {
        let snapshot = snapshot(library()).with_scope(scope_for_tests(true, &[("alex", 3), ("sam", 4)]));
        let shared = snapshot.current().await.expect("read");
        let latest = snapshot.latest().expect("the copy");
        assert_eq!(
            shared.song_count(),
            1,
            "the shared library keeps to its own songs"
        );
        assert_eq!(latest.song_count(), 3, "the latest holds every library's songs");
    }

    /// A reader that hands over one song and then fails with Navidrome's depth bug, counting its
    /// reads.
    fn failing_after_a_page(reads: Arc<std::sync::atomic::AtomicUsize>, deep: bool) -> ReadAll {
        Arc::new(move |mut sink: PageSink| {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                sink(WalkStep::Page(vec![row(
                    "a",
                    "/music",
                    "Portishead",
                    "Roads",
                    "Dummy",
                )]))
                .expect("kept");
                let failure: Result<WalkEnd, (WalkFailure, bool)> = Err((
                    WalkFailure {
                        kind: FailureKind::Refused {
                            start: 50_999,
                            status: 500,
                            line: "ambiguous column name: id".to_string(),
                        },
                        sort: SongSort::RecentlyAdded,
                    },
                    deep,
                ));
                failure
            })
        })
    }

    /// A failed walk keeps its words; after one that had read pages no read begins for fifteen
    /// minutes, in the background or for a caller that waits, while a read a person asks for
    /// (`refresh`) goes at once.
    /// Fails without: `library_snapshot.rs`.
    #[tokio::test]
    async fn a_failure_after_pages_keeps_its_words_and_holds_off_every_read_but_refresh_for_fifteen_minutes()
    {
        use chrono::TimeZone;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap()));
        let reads = Arc::new(AtomicUsize::new(0));
        let clock_now = Arc::clone(&now);
        let snapshot = LibrarySnapshot::with_reader(
            failing_after_a_page(Arc::clone(&reads), true),
            Clock::new(move || *clock_now.lock()),
        );

        assert!(snapshot.current().await.is_none());
        assert_eq!(
            snapshot.failure_words().as_deref(),
            Some(
                "Octo could not read your library from Navidrome. Navidrome cannot list more than 50,000 songs for Octo. Set ND_DEVOFFSETOPTIMIZE=1073741824 on it."
            )
        );
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // Two minutes on: nothing begins in the background, and a caller that waits for a read
        // is answered "unknown" without one.
        *now.lock() += TimeDelta::minutes(2);
        assert!(
            snapshot.holding_off(),
            "no copy, no read running, a deep failure two minutes old"
        );
        snapshot.read_in_background();
        assert!(snapshot.inner.state.lock().reading.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(snapshot.current().await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 1, "a waiting caller holds off too");

        // A read a person asks for goes at once, and fails again.
        assert!(snapshot.refresh().await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        // Fourteen minutes after that failure, a waiting caller still holds off.
        *now.lock() += TimeDelta::minutes(14);
        assert!(snapshot.current().await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        // Fifteen minutes after it, a waiting caller reads again, and so does the background.
        *now.lock() += TimeDelta::minutes(1);
        assert!(!snapshot.holding_off(), "the quiet window is over");
        assert!(snapshot.current().await.is_none());
        assert_eq!(reads.load(Ordering::SeqCst), 3);
        *now.lock() += LibrarySnapshot::RETRY_AFTER_DEEP;
        snapshot.read_in_background();
        until(|| reads.load(Ordering::SeqCst) == 4).await;
    }

    /// A failure that read nothing is tried again after a minute in the background too.
    /// Fails without: `library_snapshot.rs`.
    #[tokio::test]
    async fn a_failure_that_read_nothing_is_tried_again_after_a_minute() {
        use chrono::TimeZone;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let now = Arc::new(Mutex::new(Utc.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap()));
        let reads = Arc::new(AtomicUsize::new(0));
        let clock_now = Arc::clone(&now);
        let snapshot = LibrarySnapshot::with_reader(
            failing_after_a_page(Arc::clone(&reads), false),
            Clock::new(move || *clock_now.lock()),
        );
        assert!(snapshot.current().await.is_none());

        *now.lock() += LibrarySnapshot::RETRY_AFTER;
        snapshot.read_in_background();
        until(|| reads.load(Ordering::SeqCst) == 2).await;
    }

    /// A restart forgets the songs handed over before it, and a good read forgets the failure.
    /// Fails without: `library_snapshot.rs`.
    #[tokio::test]
    async fn a_restart_clears_the_songs_handed_over_and_a_good_read_forgets_the_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let read_all: ReadAll = Arc::new(move |mut sink: PageSink| {
            let call = counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let done: Result<WalkEnd, (WalkFailure, bool)> = if call == 0 {
                    Err((
                        WalkFailure {
                            kind: FailureKind::Network("down".to_string()),
                            sort: SongSort::Id,
                        },
                        false,
                    ))
                } else {
                    sink(WalkStep::Page(vec![row(
                        "a",
                        "/music",
                        "Portishead",
                        "Roads",
                        "Dummy",
                    )]))
                    .expect("kept");
                    sink(WalkStep::Restart).expect("restarted");
                    sink(WalkStep::Page(vec![
                        row("a", "/music", "Portishead", "Roads", "Dummy"),
                        row("b", "/music", "Massive Attack", "Teardrop", "Mezzanine"),
                    ]))
                    .expect("kept");
                    Ok(WalkEnd { rows: 2, deep: true })
                };
                done
            })
        });
        let snapshot = LibrarySnapshot::with_reader(read_all, Clock::system());

        assert!(snapshot.current().await.is_none());
        assert_eq!(
            snapshot.failure_words().as_deref(),
            Some("Octo could not read your library from Navidrome.")
        );

        let index = snapshot.refresh().await.expect("read");

        assert_eq!(
            index.song_count(),
            2,
            "the first page was forgotten by the restart"
        );
        assert_eq!(snapshot.failure_words(), None);
    }
}
