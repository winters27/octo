//! Turns music write reports into library changes. A write the tag funnel already committed
//! through the door is skipped once; every other report waits for 500 ms without new reports,
//! then each touched folder gets one scoped pass, a source library's before a destination's.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use octo_library::path::LibPath;
use parking_lot::Mutex;
#[allow(clippy::disallowed_types, reason = "worker wakes at loop top holding nothing")]
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::services::gate::gated_fs::{FileStat, MusicEvent, MusicReports};
use crate::services::gate::tag_commit::RetagDoor;
use crate::services::library::library_edit_service::LibraryRescan;

use super::id_moves::Origin;
use super::seam_types::{FsKind, FsStat};

pub const QUIET: Duration = Duration::from_millis(500);
const MARK_TTL: Duration = Duration::from_secs(60);
const MAX_MARKS: usize = 4_096;

thread_local! {
    static RUN_ORIGIN: RefCell<Option<Origin>> = const { RefCell::new(None) };
    static RUN_BATCH: RefCell<Option<Arc<BatchHold>>> = const { RefCell::new(None) };
}

/// Puts a thread-local slot back to what it held before, also when the work panics.
struct Restore<T: 'static> {
    slot: &'static std::thread::LocalKey<RefCell<Option<T>>>,
    was: Option<T>,
}

impl<T: 'static> Drop for Restore<T> {
    fn drop(&mut self) {
        let was = self.was.take();
        self.slot.with(|cell| *cell.borrow_mut() = was);
    }
}

/// Runs `work` with every door commit it makes on this thread recorded under `origin` (a run's
/// id) instead of the door's own name. The door builds its commit on the calling thread, so a
/// commit made inside `work` carries it.
pub fn with_origin<T>(origin: Origin, work: impl FnOnce() -> T) -> T {
    let was = RUN_ORIGIN.with(|cell| cell.borrow_mut().replace(origin));
    let _restore = Restore {
        slot: &RUN_ORIGIN,
        was,
    };
    work()
}

/// The origin [`with_origin`] set on this thread.
pub fn current_origin() -> Option<Origin> {
    RUN_ORIGIN.with(|cell| cell.borrow().clone())
}

/// One written file whose door commit waits for its batch.
#[derive(Clone)]
pub struct Held {
    pub lib: i64,
    pub rel: LibPath,
    pub before: FsStat,
}

/// Tag writes whose door commits wait for one batch commit: inside [`with_batch`], `retagged`
/// adds each written path here instead of committing it.
#[derive(Default)]
pub struct BatchHold {
    items: Mutex<Vec<Held>>,
}

impl BatchHold {
    pub fn new() -> Arc<BatchHold> {
        Arc::new(BatchHold::default())
    }

    pub fn push(&self, held: Held) {
        self.items.lock().push(held);
    }

    /// Every held write, in the order they were written; the hold is empty after.
    pub fn take(&self) -> Vec<Held> {
        std::mem::take(&mut *self.items.lock())
    }

    pub fn len(&self) -> usize {
        self.items.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.lock().is_empty()
    }
}

/// Runs `work` with every door commit it makes on this thread held in `hold`.
pub fn with_batch<T>(hold: &Arc<BatchHold>, work: impl FnOnce() -> T) -> T {
    let was = RUN_BATCH.with(|cell| cell.borrow_mut().replace(Arc::clone(hold)));
    let _restore = Restore {
        slot: &RUN_BATCH,
        was,
    };
    work()
}

/// Whether this thread is inside [`with_batch`] (the run journal keeps a file's backup until its
/// batch commits).
pub fn batch_active() -> bool {
    RUN_BATCH.with(|cell| cell.borrow().is_some())
}

fn current_batch() -> Option<Arc<BatchHold>> {
    RUN_BATCH.with(|cell| cell.borrow().clone())
}

/// The library operations reports need, over the own library service (tests use a fake).
pub trait LibraryDoors: Send + Sync {
    /// The library holding `abs` and the path inside it.
    fn library_of(&self, abs: &Path) -> Option<(i64, LibPath)>;
    /// Whether the scanner would skip `rel` in library `lib`.
    fn skips(&self, lib: i64, rel: &LibPath, is_dir: bool) -> bool;
    /// The row at `rel` takes the rewritten file; `before` is its stat before the write.
    fn replaced(&self, lib: i64, rel: LibPath, before: FsStat) -> BoxFuture<'static, Result<(), String>>;
    /// Re-reads every file of the folder `dir` and commits them as one door unit.
    fn folder_changed(&self, lib: i64, dir: LibPath) -> BoxFuture<'static, Result<(), String>>;
    /// Requests one scoped pass over `dirs` of library `lib`.
    fn scoped_pass(&self, lib: i64, dirs: BTreeSet<LibPath>);
    /// The library paths hard-linked to the file at `dev`/`ino`, other than `abs`.
    fn links_of(&self, abs: &Path, dev: u64, ino: u64) -> Vec<PathBuf>;
}

pub fn fs_stat(stat: &FileStat) -> FsStat {
    let id = stat.id;
    FsStat {
        kind: FsKind::File,
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        ctime_ns: stat.ctime_ns,
        birth_ns: None,
        dev: id.as_ref().map_or(0, |i| i.dev),
        ino: id.as_ref().map_or(0, |i| i.ino),
    }
}

#[derive(Default)]
struct Batch {
    /// Libraries in the order their passes run.
    order: Vec<i64>,
    dirs: BTreeMap<i64, BTreeSet<LibPath>>,
    /// Door marks: `(lib, rel)` with the close stat and insertion time.
    marks: BTreeMap<(i64, LibPath), (FileStat, Instant)>,
    /// Bumped on every report; the worker runs once it holds still for [`QUIET`].
    seq: u64,
}

impl Batch {
    fn touch(&mut self, lib: i64, dir: LibPath) {
        if !self.order.contains(&lib) {
            self.order.push(lib);
        }
        self.dirs.entry(lib).or_default().insert(dir);
    }

    fn prune_marks(&mut self, now: Instant) {
        self.marks
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < MARK_TTL);
    }

    fn insert_mark(&mut self, key: (i64, LibPath), stat: FileStat, now: Instant) {
        self.prune_marks(now);
        if !self.marks.contains_key(&key) {
            while self.marks.len() >= MAX_MARKS {
                if let Some(oldest_key) = self
                    .marks
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(k, _)| k.clone())
                {
                    self.marks.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        self.marks.insert(key, (stat, now));
    }

    fn take_mark_at(&mut self, lib: i64, rel: &LibPath, stat: &FileStat, now: Instant) -> bool {
        self.prune_marks(now);
        let Some((marked, _)) = self.marks.remove(&(lib, rel.clone())) else {
            return false;
        };
        marked.size == stat.size && marked.mtime_ns == stat.mtime_ns && marked.id == stat.id
    }
}

/// The Octo-mode sink.
pub struct OctoSink {
    doors: Arc<dyn LibraryDoors>,
    batch: Mutex<Batch>,
    #[allow(clippy::disallowed_types, reason = "worker wakes at loop top holding nothing")]
    wake: Notify,
    runtime: tokio::runtime::Handle,
}

fn parent_of(rel: &LibPath) -> LibPath {
    rel.parent().unwrap_or_else(LibPath::root)
}

impl OctoSink {
    pub fn new(doors: Arc<dyn LibraryDoors>, runtime: tokio::runtime::Handle) -> Arc<OctoSink> {
        Arc::new(OctoSink {
            doors,
            batch: Mutex::new(Batch::default()),
            #[allow(clippy::disallowed_types, reason = "worker wakes at loop top holding nothing")]
            wake: Notify::new(),
            runtime,
        })
    }

    fn take_mark(&self, lib: i64, rel: &LibPath, stat: &FileStat) -> bool {
        self.batch.lock().take_mark_at(lib, rel, stat, Instant::now())
    }

    fn queue(&self, abs: &Path, is_dir: bool) {
        let Some((lib, rel)) = self.doors.library_of(abs) else {
            return;
        };
        if self.doors.skips(lib, &rel, is_dir) {
            return;
        }
        let dir = if is_dir { rel } else { parent_of(&rel) };
        let mut batch = self.batch.lock();
        batch.touch(lib, dir);
        batch.seq += 1;
        drop(batch);
        self.wake.notify_one();
    }

    /// The batching worker: waits for a report, then for [`QUIET`] without another, then runs
    /// one scoped pass per library in order.
    pub async fn run(self: Arc<Self>, cancel: CancellationToken) {
        loop {
            #[allow(
                clippy::disallowed_methods,
                reason = "worker wakes at loop top holding nothing"
            )]
            let woken = self.wake.notified();
            tokio::select! {
                () = woken => {}
                () = cancel.cancelled() => return,
            }
            loop {
                let seen = self.batch.lock().seq;
                tokio::select! {
                    () = tokio::time::sleep(QUIET) => {}
                    () = cancel.cancelled() => return,
                }
                if self.batch.lock().seq == seen {
                    break;
                }
            }
            let (order, mut dirs) = {
                let mut batch = self.batch.lock();
                batch.prune_marks(Instant::now());
                (std::mem::take(&mut batch.order), std::mem::take(&mut batch.dirs))
            };
            for lib in order {
                if let Some(set) = dirs.remove(&lib) {
                    self.doors.scoped_pass(lib, set);
                }
            }
        }
    }
}

impl MusicReports for OctoSink {
    fn report(&self, event: MusicEvent) {
        match event {
            MusicEvent::Wrote { path, stat } => {
                if let Some((lib, rel)) = self.doors.library_of(&path)
                    && self.take_mark(lib, &rel, &stat)
                {
                    return;
                }
                self.queue(&path, false);
            }
            MusicEvent::Created { path, stat } => {
                let is_dir = stat.as_ref().is_some_and(|s| s.is_dir());
                self.queue(&path, is_dir);
            }
            MusicEvent::Moved { from, to, stat } => {
                let is_dir = stat.as_ref().is_some_and(|s| s.is_dir());
                if let Some((lib, rel)) = self.doors.library_of(&to)
                    && let Some(stat) = &stat
                    && self.take_mark(lib, &rel, stat)
                {
                    return;
                }
                self.queue(&from, is_dir);
                self.queue(&to, is_dir);
            }
            MusicEvent::Linked { path } | MusicEvent::Touched { path } => self.queue(&path, false),
            MusicEvent::Removed { path, dir } => self.queue(&path, dir),
        }
    }
}

impl RetagDoor for OctoSink {
    fn links_of(&self, path: &Path, dev: u64, ino: u64) -> Vec<PathBuf> {
        self.doors.links_of(path, dev, ino)
    }

    fn mark(&self, path: &Path, stat: &FileStat) {
        if let Some((lib, rel)) = self.doors.library_of(path) {
            self.batch.lock().insert_mark((lib, rel), *stat, Instant::now());
        }
    }

    fn retagged(&self, paths: &[PathBuf], before: &FileStat) -> Result<(), String> {
        retagged(self.doors.as_ref(), &self.runtime, paths, before)
    }

    fn retagged_for_run(&self, run: &str, paths: &[PathBuf], before: &FileStat) -> Result<(), String> {
        with_origin(Origin::run(run), || {
            retagged(self.doors.as_ref(), &self.runtime, paths, before)
        })
    }

    fn read_again(&self, paths: &[PathBuf]) {
        for path in paths {
            self.queue(path, false);
        }
    }
}

/// The door side of a tag write: every path's row takes the rewritten file before the commit
/// answers. A path with no row yet (a file placed a moment ago) gets its folder's door commit.
pub fn retagged(
    doors: &dyn LibraryDoors,
    runtime: &tokio::runtime::Handle,
    paths: &[PathBuf],
    before: &FileStat,
) -> Result<(), String> {
    let batch = current_batch();
    for path in paths {
        let Some((lib, rel)) = doors.library_of(path) else {
            continue;
        };
        if let Some(batch) = &batch {
            batch.push(Held {
                lib,
                rel,
                before: fs_stat(before),
            });
            continue;
        }
        let replaced = runtime.block_on(doors.replaced(lib, rel.clone(), fs_stat(before)));
        if let Err(no_row) = replaced {
            if no_row.starts_with("no row") {
                runtime.block_on(doors.folder_changed(lib, parent_of(&rel)))?;
            } else {
                return Err(no_row);
            }
        }
    }
    Ok(())
}

/// The Navidrome-mode sink: any music write asks the library server to rescan soon. The gate keeps
/// this sink, and the library the rescan asks keeps the gate, so the rescan is held weakly.
pub struct NavidromeSink {
    rescan: Weak<LibraryRescan>,
}

impl NavidromeSink {
    pub fn new(rescan: &Arc<LibraryRescan>) -> Arc<NavidromeSink> {
        Arc::new(NavidromeSink {
            rescan: Arc::downgrade(rescan),
        })
    }
}

impl MusicReports for NavidromeSink {
    fn report(&self, _event: MusicEvent) {
        if let Some(rescan) = self.rescan.upgrade() {
            rescan.soon();
        }
    }
}

/// The own library service's doors. The gate keeps the sink that holds these, and the service
/// keeps the gate, so the doors hold the service weakly: once it is gone no library holds any
/// path.
pub struct OwnDoors {
    pub(crate) service: Weak<super::service::OwnLibraryService>,
}

impl OwnDoors {
    pub fn new(service: &Arc<super::service::OwnLibraryService>) -> OwnDoors {
        OwnDoors {
            service: Arc::downgrade(service),
        }
    }
}

const NO_LIBRARY: &str = "no row: no library holds the path";

impl LibraryDoors for OwnDoors {
    fn library_of(&self, abs: &Path) -> Option<(i64, LibPath)> {
        let service = self.service.upgrade()?;
        service
            .ingest_for_path(abs)
            .map(|(ingest, rel)| (ingest.lib(), rel))
    }

    fn skips(&self, lib: i64, rel: &LibPath, is_dir: bool) -> bool {
        self.service
            .upgrade()
            .is_none_or(|service| service.skips(lib, rel, is_dir))
    }

    fn replaced(&self, lib: i64, rel: LibPath, before: FsStat) -> BoxFuture<'static, Result<(), String>> {
        let ingest = self.service.upgrade().and_then(|service| service.ingest_of(lib));
        // Read here, on the thread that made the write; the future may run elsewhere.
        let origin = current_origin();
        Box::pin(async move {
            let Some(ingest) = ingest else {
                return Err(NO_LIBRARY.into());
            };
            let replaced = match origin {
                Some(origin) => ingest.replaced_as(&rel, before, origin).await,
                None => ingest.replaced(&rel, before).await,
            };
            match replaced {
                Ok(_) => Ok(()),
                Err(super::ingest::IngestError::NoRow { .. }) => Err("no row".into()),
                Err(other) => Err(other.to_string()),
            }
        })
    }

    fn folder_changed(&self, lib: i64, dir: LibPath) -> BoxFuture<'static, Result<(), String>> {
        let ingest = self.service.upgrade().and_then(|service| service.ingest_of(lib));
        Box::pin(async move {
            let Some(ingest) = ingest else {
                return Ok(());
            };
            ingest
                .folder_changed(&dir)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn scoped_pass(&self, lib: i64, dirs: BTreeSet<LibPath>) {
        if let Some(service) = self.service.upgrade() {
            service.scoped_pass(lib, dirs);
        }
    }

    fn links_of(&self, abs: &Path, dev: u64, ino: u64) -> Vec<PathBuf> {
        let Some(service) = self.service.upgrade() else {
            return Vec::new();
        };
        service
            .paths_with_inode(dev, ino)
            .into_iter()
            .filter(|p| p != abs)
            .collect()
    }
}

#[cfg(test)]
#[path = "own_doors_tests.rs"]
mod own_doors_tests;

#[cfg(test)]
#[path = "report_scope_tests.rs"]
mod report_scope_tests;

#[cfg(test)]
#[path = "parked_member_tests.rs"]
mod parked_member_tests;

#[cfg(test)]
mod mark_tests {
    use super::*;

    fn stat(size: u64, mtime_ns: i64) -> FileStat {
        FileStat {
            kind: crate::services::gate::gated_fs::EntryKind::File,
            size,
            mtime_ns,
            ctime_ns: mtime_ns,
            mode: 0,
            uid: 0,
            gid: 0,
            id: None,
        }
    }

    #[test]
    fn take_mark_removes_stale_mismatches_and_enforces_ttl_and_cap() {
        let mut batch = Batch::default();
        let t0 = Instant::now();
        let rel_a = LibPath::from_text("A/1.flac");
        let rel_b = LibPath::from_text("A/2.flac");

        batch.insert_mark((1, rel_a.clone()), stat(100, 10), t0);
        assert!(!batch.take_mark_at(1, &rel_a, &stat(999, 10), t0));
        assert!(
            batch.marks.is_empty(),
            "stale mark must be evicted even on stat mismatch"
        );

        batch.insert_mark((1, rel_a.clone()), stat(100, 10), t0);
        assert!(batch.take_mark_at(1, &rel_a, &stat(100, 10), t0 + Duration::from_secs(5)));
        assert!(batch.marks.is_empty());

        batch.insert_mark((1, rel_b.clone()), stat(200, 20), t0);
        assert!(!batch.take_mark_at(1, &rel_b, &stat(200, 20), t0 + MARK_TTL));
        assert!(batch.marks.is_empty());

        let mut capped = Batch::default();
        for i in 0..(MAX_MARKS + 10) {
            let p = LibPath::from_text(&format!("D/{i}.flac"));
            capped.insert_mark((1, p), stat(i as u64, 1), t0 + Duration::from_micros(i as u64));
        }
        assert_eq!(capped.marks.len(), MAX_MARKS);
        assert!(!capped.marks.contains_key(&(1, LibPath::from_text("D/0.flac"))));
        assert!(
            capped
                .marks
                .contains_key(&(1, LibPath::from_text(&format!("D/{}.flac", MAX_MARKS + 9))))
        );
    }
}
