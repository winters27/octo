use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use octo_core::common::clock::Clock;
use parking_lot::Mutex;
use tracing::{debug, warn};

use super::album_ownership::LibraryAlbumIndex;
use super::navidrome_playlist_api::NavidromePlaylistApi;
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::family::library_index::row_full_path;
use crate::services::family::{LibraryScope, ScopeResolver, ScopeView};

/// One page of the library, with how many rows Navidrome's page held; None when Navidrome could
/// not be read. Tests answer from a list.
pub type ReadPage =
    Arc<dyn Fn(i32, i32) -> BoxFuture<'static, Option<(Vec<LibrarySongRow>, usize)>> + Send + Sync>;

type Reading = Shared<BoxFuture<'static, Option<Arc<LibraryAlbumIndex>>>>;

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

/// Called with each read of the library that no scan touched.
pub type StillObserver = Arc<dyn Fn(&LibraryAlbumIndex) + Send + Sync>;

/// Called whenever a fresh read of the library is asked for.
pub type RefreshHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct State {
    current: Option<(Arc<LibraryAlbumIndex>, DateTime<Utc>)>,
    reading: Option<Reading>,
    failed_at: Option<DateTime<Utc>>,
    /// The whole read with Family on, every library in it (`current` keeps to the shared one),
    /// and each member's own view of it built from that, by name in lower case.
    everything: Option<Arc<LibraryAlbumIndex>>,
    viewers: HashMap<String, Arc<LibraryAlbumIndex>>,
    /// How many times the copy was marked old, and how many of those the newest read began after:
    /// the copy is old while the first is the greater.
    stale_marks: u64,
    fresh_marks: u64,
}

struct Inner {
    read_page: ReadPage,
    clock: Clock,
    state: Mutex<State>,
    /// Which library each song is in, while Family is on: what a search counts as the
    /// library's is the shared library's, never a member's own.
    scope: Mutex<Option<ScopeResolver>>,
    /// The scan status asked for around each read, when the server can say.
    scan: Mutex<Option<ScanProbe>>,
    /// Who is handed each still read, and who is told of a fresh read being asked for.
    observers: Mutex<Vec<StillObserver>>,
    refresh_hooks: Mutex<Vec<RefreshHook>>,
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

    const PAGE_SIZE: i32 = 1000;

    /// The library read through Navidrome's native song list, as the admin.
    pub fn new(navidrome: Arc<NavidromePlaylistApi>) -> Self {
        Self::with(
            Arc::new(move |start, count| {
                let navidrome = Arc::clone(&navidrome);
                Box::pin(async move { navidrome.list_songs(start, count).await })
            }),
            Clock::system(),
        )
    }

    /// Pages from `read_page` and the time from `clock` (the test seams).
    pub fn with(read_page: ReadPage, clock: Clock) -> Self {
        Self {
            inner: Arc::new(Inner {
                read_page,
                clock,
                state: Mutex::new(State::default()),
                scope: Mutex::new(None),
                scan: Mutex::new(None),
                observers: Mutex::new(Vec::new()),
                refresh_hooks: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Keeps the library's copy to the shared library while Family is on: a song only in a
    /// member's own library is not the library's, for anyone else.
    pub fn with_scope(self, scope: ScopeResolver) -> Self {
        *self.inner.scope.lock() = Some(scope);
        self
    }

    /// Asks the scan status before and after each read of the library, so a read a scan ran
    /// through or changed is never taken as the library as it stands.
    pub fn with_scan_probe(self, probe: ScanProbe) -> Self {
        *self.inner.scan.lock() = Some(probe);
        self
    }

    /// Hands `observer` every read of the library that no scan touched, before the read is
    /// handed to anyone else.
    pub fn on_still_read(&self, observer: StillObserver) {
        self.inner.observers.lock().push(observer);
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
        let view = Arc::new(LibraryAlbumIndex::new(
            everything
                .rows()
                .iter()
                .filter(|row| row_in(&scopes, scope, row))
                .map(|row| (**row).clone()),
        ));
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
                    if state.reading.is_none() {
                        state.reading = Some(self.start_read(state.stale_marks));
                    }
                    return Some(index);
                }
            }
            if state.reading.is_none()
                && let Some(failed) = state.failed_at
                && now - failed < Self::RETRY_AFTER
            {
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
        reading.await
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

    /// Starts a read on a task of its own when the copy is older than [`Self::FRESH_FOR`], was
    /// marked old, or there is none, unless one is running or the last one failed less than
    /// [`Self::RETRY_AFTER`] ago. Never waits, and does nothing outside a runtime.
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
        if let Some(failed) = state.failed_at
            && now - failed < Self::RETRY_AFTER
        {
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
    pub async fn refresh(&self) -> Option<Arc<LibraryAlbumIndex>> {
        let hooks: Vec<RefreshHook> = self.inner.refresh_hooks.lock().clone();
        for hook in hooks {
            hook();
        }
        let reading = {
            let mut state = self.inner.state.lock();
            state.failed_at = None;
            match &state.reading {
                Some(reading) => reading.clone(),
                None => {
                    let reading = self.start_read(state.stale_marks);
                    state.reading = Some(reading.clone());
                    reading
                }
            }
        };
        reading.await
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

/// `marks` is how many times the copy was marked old when the read was started: a read answers
/// for those, and a mark made after (while it runs) still counts once it ends.
async fn read(inner: &Inner, marks: u64) -> Option<Arc<LibraryAlbumIndex>> {
    let clock = Instant::now();
    let probe = inner.scan.lock().clone();
    let before = match &probe {
        Some(probe) => probe().await,
        None => None,
    };
    let mut rows: Vec<LibrarySongRow> = Vec::new();
    let mut start = 0;
    loop {
        let Some((page, count)) = (inner.read_page)(start, LibrarySnapshot::PAGE_SIZE).await else {
            debug!("Could not read the library for album ownership");
            inner.state.lock().failed_at = Some(inner.clock.now());
            return None;
        };
        rows.extend(page);
        if (count as i32) < LibrarySnapshot::PAGE_SIZE {
            break;
        }
        start += LibrarySnapshot::PAGE_SIZE;
    }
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
    let (index, everything) = match resolver {
        Some(resolver) => {
            let scopes = resolver.shared_view();
            let (shared, own): (Vec<LibrarySongRow>, Vec<LibrarySongRow>) = rows
                .into_iter()
                .partition(|row| row_in(&scopes, &LibraryScope::Shared, row));
            let shared_index = Arc::new(LibraryAlbumIndex::new(shared).with_still(still));
            let everything = (!own.is_empty()).then(|| {
                Arc::new(
                    LibraryAlbumIndex::new(shared_index.rows().iter().map(|row| (**row).clone()).chain(own))
                        .with_still(still),
                )
            });
            (shared_index, everything)
        }
        None => (Arc::new(LibraryAlbumIndex::new(rows).with_still(still)), None),
    };
    {
        let mut state = inner.state.lock();
        state.current = Some((Arc::clone(&index), inner.clock.now()));
        state.everything = everything;
        state.viewers.clear();
        state.failed_at = None;
        state.fresh_marks = marks;
    }
    debug!(
        "Read {read} library songs for album ownership in {} ms (still: {still})",
        clock.elapsed().as_millis()
    );
    if still {
        let observers: Vec<StillObserver> = inner.observers.lock().clone();
        for observer in observers {
            let index = Arc::clone(&index);
            if let Err(e) = tokio::task::spawn_blocking(move || observer(&index)).await {
                warn!("A reader of the library's still read failed: {e}");
            }
        }
    }
    Some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::family::library_index::scope_for_tests;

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

    #[tokio::test]
    async fn observers_get_only_still_reads_and_before_the_read_is_handed_out() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let seen = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&seen);
        let steady = still_of(vec![mark(false, "t1", 40), mark(false, "t1", 40)]);
        steady.on_still_read(Arc::new(move |index| {
            assert!(index.still);
            observed.fetch_add(index.song_count(), Ordering::SeqCst);
        }));
        steady.current().await.expect("read");
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "the observer ran before the read came back"
        );

        let moved = still_of(vec![mark(false, "t1", 40), mark(false, "t2", 40)]);
        let never = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&never);
        moved.on_still_read(Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        moved.current().await.expect("read");
        assert_eq!(never.load(Ordering::SeqCst), 0);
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
}
