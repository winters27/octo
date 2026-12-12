//! The exact files Octo wrote in place that Navidrome has not read yet, by Navidrome id.
//!
//! Navidrome reports a file's old size until it scans, so a song Octo just wrote cannot be proved
//! the strict way. A second edit of it (or a download that wants its album) still has to find that
//! very file, so each write is remembered whole (the resolved file, its Navidrome path and its
//! library) with the size and last write Octo left. An entry is served only while the file still
//! carries that stamp, and it ends when a still read of the library shows Navidrome has read the
//! write, when the file changed again or is gone, and after 30 days.
//!
//! Kept in `<config>/edit-written-v2.json` (the whole memory as of its last compaction) and
//! `<config>/edit-written-v2.log` (one line for every change since, in order). Replaying the log
//! over the json gives the memory; replaying it over a json that already holds some of those
//! changes gives the same memory, so a crash anywhere leaves the right one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, OnceLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::json::datetime;
use octo_core::library::generated_playlist_service::dotnet_ticks;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::album_ownership::{LibraryAlbumIndex, file_name};
use super::album_rule::{updated_after, updated_at_is};
use super::library_snapshot::LibrarySnapshot;
use super::navidrome_song_path_resolver::{
    LibraryRoots, PathSource, ResolvedSongFile, get_full_path, is_inside,
};
use super::quality_upgrade_worker::LibrarySongRow;
use super::stamp_written::{Stamp, same_second};
use crate::services::library::library_api::LibraryApi;
use crate::services::state_file;

/// How many writes are remembered; the oldest go first.
const MAX_ENTRIES: usize = 20_000;

/// How many changes wait for the log at most. Past that they are dropped, and the next
/// compaction writes the whole memory instead.
const PENDING_CAP: usize = 2 * MAX_ENTRIES;

/// A log of fewer lines than this is never compacted.
const LOG_FLOOR: usize = 2_000;

/// How long a write is remembered when nothing ends it sooner.
const KEEP_FOR: TimeDelta = TimeDelta::days(30);

/// How often the memory is written to its files.
const SAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a failed compaction (or a failed read of a file) is left before the next try, the
/// first time; it doubles up to [`BACKOFF_MOST`] and starts over after a success.
const BACKOFF_FIRST: TimeDelta = TimeDelta::seconds(2);
const BACKOFF_MOST: TimeDelta = TimeDelta::minutes(5);

/// The file name the first build of this memory kept it in, read once into a new memory.
const FIRST_FILE: &str = "edit-written.json";

/// What the memory asks of the library besides its own entries.
pub trait WrittenSources: Send + Sync {
    /// The library as last read, of any age, or None before the first read. Never waits.
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>>;
    /// The file a row of Navidrome's song list names on disk, whatever size it has now.
    fn path_of(&self, row: &LibrarySongRow) -> Option<String>;
    /// The music folder.
    fn root(&self) -> String;
    /// The allowed library root (`music_root` or external Family `members_root`) containing `path`.
    fn root_for(&self, path: &str) -> Option<String> {
        let root = self.root();
        is_inside(&get_full_path(path), &root).then_some(root)
    }
}

/// The running server's sources: the library snapshot's latest copy and the resolver.
pub struct LibraryWrittenSources {
    snapshot: Arc<LibrarySnapshot>,
    resolver: Arc<dyn LibraryApi>,
    roots: Arc<dyn LibraryRoots>,
}

impl LibraryWrittenSources {
    pub fn new(
        snapshot: Arc<LibrarySnapshot>,
        resolver: Arc<dyn LibraryApi>,
        roots: Arc<dyn LibraryRoots>,
    ) -> Self {
        LibraryWrittenSources {
            snapshot,
            resolver,
            roots,
        }
    }
}

impl WrittenSources for LibraryWrittenSources {
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>> {
        self.snapshot.latest()
    }

    fn path_of(&self, row: &LibrarySongRow) -> Option<String> {
        self.resolver.row_path(row)
    }

    fn root(&self) -> String {
        self.resolver.music_root()
    }

    fn root_for(&self, path: &str) -> Option<String> {
        self.roots.root_for(path)
    }
}

/// One remembered write.
#[derive(Debug, Clone)]
struct Entry {
    file: ResolvedSongFile,
    /// The file's size and last write (.NET ticks) as Octo left it.
    size: i64,
    write_ticks: i64,
    written_utc: DateTime<Utc>,
}

/// `<config>/edit-written-v2.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(default)]
    entries: BTreeMap<String, SavedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedEntry {
    file: SavedFile,
    size: i64,
    write_ticks: i64,
    #[serde(with = "datetime::utc")]
    written_utc: DateTime<Utc>,
}

/// A [`ResolvedSongFile`] as the file keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedFile {
    navidrome_id: String,
    absolute_path: String,
    size_bytes: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    suffix: String,
    #[serde(default)]
    duration_seconds: Option<i32>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    album_artist: Option<String>,
    #[serde(default)]
    raw_path: Option<String>,
    #[serde(default)]
    library_id: Option<i64>,
}

/// One line of `<config>/edit-written-v2.log`: a write remembered, or one ended.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum LogLine {
    Put { id: String, entry: SavedEntry },
    End(String),
}

impl LogLine {
    fn id(&self) -> &str {
        match self {
            LogLine::Put { id, .. } | LogLine::End(id) => id,
        }
    }

    fn text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Plays the line onto `entries`.
    fn apply(self, entries: &mut HashMap<String, Entry>) {
        match self {
            LogLine::Put { id, entry } => {
                if let Some(entry) = entry.entry(&id) {
                    entries.insert(id, entry);
                }
            }
            LogLine::End(id) => {
                entries.remove(&id);
            }
        }
    }
}

fn source_name(source: PathSource) -> &'static str {
    match source {
        PathSource::NativeApi => "nativeApi",
        PathSource::SubsonicGetSong => "subsonicGetSong",
        PathSource::LocalMappings => "localMappings",
        PathSource::None => "none",
    }
}

fn source_of(name: &str) -> PathSource {
    match name {
        "nativeApi" => PathSource::NativeApi,
        "subsonicGetSong" => PathSource::SubsonicGetSong,
        "none" => PathSource::None,
        _ => PathSource::LocalMappings,
    }
}

impl Entry {
    fn saved(&self) -> SavedEntry {
        let file = &self.file;
        SavedEntry {
            file: SavedFile {
                navidrome_id: file.navidrome_id.clone(),
                absolute_path: file.absolute_path.clone(),
                size_bytes: file.size_bytes,
                title: file.title.clone(),
                artist: file.artist.clone(),
                album: file.album.clone(),
                suffix: file.suffix.clone(),
                duration_seconds: file.duration_seconds,
                source: source_name(file.source).to_string(),
                album_artist: file.album_artist.clone(),
                raw_path: file.raw_path.clone(),
                library_id: file.library_id,
            },
            size: self.size,
            write_ticks: self.write_ticks,
            written_utc: self.written_utc,
        }
    }

    fn same_write(&self, other: &Entry) -> bool {
        self.written_utc == other.written_utc
            && self.size == other.size
            && self.write_ticks == other.write_ticks
    }
}

impl SavedEntry {
    /// The entry for `id`, or None when the file names another song.
    fn entry(self, id: &str) -> Option<Entry> {
        let file = self.file;
        (file.navidrome_id == id).then(|| Entry {
            file: ResolvedSongFile {
                navidrome_id: file.navidrome_id,
                absolute_path: file.absolute_path,
                size_bytes: file.size_bytes,
                title: file.title,
                artist: file.artist,
                album: file.album,
                suffix: file.suffix,
                duration_seconds: file.duration_seconds,
                source: source_of(&file.source),
                album_artist: file.album_artist,
                raw_path: file.raw_path,
                library_id: file.library_id,
            },
            size: self.size,
            write_ticks: self.write_ticks,
            written_utc: self.written_utc,
        })
    }
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Whether changes go to the files at all (a memory with no file keeps none).
    kept: bool,
    /// The log lines of the changes not yet appended, oldest first.
    pending: Vec<String>,
    /// Changes were dropped from `pending`: nothing is appended until a compaction writes the
    /// whole memory. `overflows` counts how often, so a compaction clears only what it saw.
    overflowed: bool,
    overflows: u64,
    /// The json could not be read (an IO error): the memory holds only what the log and this run
    /// said, and the json is never written over until it reads.
    json_failed: bool,
    /// The log could not be read: nothing is appended and nothing compacted until it reads.
    log_failed: bool,
    /// While the log could not be read, the songs changed since boot: their lines in that log are
    /// older than what the memory holds.
    changed: HashSet<String>,
    /// While the json could not be read, the songs whose entries ended this run.
    ended: HashSet<String>,
}

impl State {
    /// Queues a change's line for the log.
    fn record(&mut self, line: LogLine) {
        if !self.kept {
            return;
        }
        if self.log_failed {
            self.changed.insert(line.id().to_string());
        }
        if self.json_failed && matches!(line, LogLine::End(_)) {
            self.ended.insert(line.id().to_string());
        }
        if self.pending.len() >= PENDING_CAP {
            self.overflow();
            return;
        }
        self.pending.push(line.text());
    }

    fn overflow(&mut self) {
        self.pending.clear();
        self.overflowed = true;
        self.overflows += 1;
    }

    /// Puts lines that could not be appended back before the newer ones.
    fn put_back(&mut self, mut lines: Vec<String>) {
        lines.append(&mut self.pending);
        self.pending = lines;
        if self.pending.len() > PENDING_CAP {
            self.overflow();
        }
    }

    fn put(&mut self, entry: Entry) {
        let id = entry.file.navidrome_id.clone();
        self.record(LogLine::Put {
            id: id.clone(),
            entry: entry.saved(),
        });
        self.entries.insert(id, entry);
    }

    fn remove(&mut self, id: &str) {
        if self.entries.remove(id).is_some() {
            self.record(LogLine::End(id.to_string()));
        }
    }
}

/// The saved memory of a json file's text; a damaged one holds nothing.
fn saved_of(text: &str, name: &str) -> HashMap<String, Entry> {
    match serde_json::from_str::<Option<Saved>>(text) {
        Ok(saved) => saved
            .unwrap_or_default()
            .entries
            .into_iter()
            .filter_map(|(id, saved)| saved.entry(&id).map(|entry| (id, entry)))
            .collect(),
        Err(e) => {
            warn!("{name} could not be read, starting empty: {e}");
            HashMap::new()
        }
    }
}

/// Reads a json file. `Err` only for an IO error; a damaged file holds nothing.
fn read_json(path: &Path) -> std::io::Result<Option<HashMap<String, Entry>>> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match state_file::read_text(path) {
        Ok(None) => Ok(None),
        Ok(Some(text)) => Ok(Some(saved_of(&text, &name))),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            warn!("{name} could not be read, starting empty: {e}");
            Ok(Some(HashMap::new()))
        }
        Err(e) => Err(e),
    }
}

/// The log of a json file: the same name, ending in `.log`.
fn log_path(json: &Path) -> PathBuf {
    json.with_extension("log")
}

fn open_log(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Every whole line of the log, in order: a torn last line (no newline after it) is cut off
/// the file, and a line that does not parse is left out with one warning.
fn read_log(file: &mut File) -> std::io::Result<Vec<LogLine>> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    if whole != bytes.len() {
        file.set_len(whole as u64)?;
        file.sync_data()?;
    }
    let mut lines = Vec::new();
    let mut skipped = 0;
    for line in bytes[..whole].split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<LogLine>(line) {
            Ok(line) => lines.push(line),
            Err(_) => skipped += 1,
        }
    }
    if skipped > 0 {
        warn!("edit-written-v2.log: {skipped} lines could not be read and were skipped");
    }
    Ok(lines)
}

fn ticks_of(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .map(|modified| dotnet_ticks(DateTime::<Utc>::from(modified)))
        .unwrap_or(0)
}

/// Whether a row's library-relative path is the tail of a file's full path, folder by folder.
fn ends_with_path(full: &str, row_path: &str) -> bool {
    let tail = row_path.replace('\\', "/");
    let tail = tail.trim_start_matches('/');
    !tail.is_empty()
        && full.len() > tail.len()
        && full.ends_with(tail)
        && full.as_bytes()[full.len() - tail.len() - 1] == b'/'
}

/// How an entry's file stands against the stamp Octo left.
enum Standing {
    /// The file carries the stamp.
    Same,
    /// Another write, or something that is no file: Octo's write is no longer what is there.
    Changed,
    /// The file is gone while the music folder can be read.
    Gone,
    /// The file could not be looked at (an IO error, or a music folder that cannot be read).
    Unsure,
}

/// Default watchdog for `EditWritten` observer stats (matches `ConfigWatchdogMs` and
/// `OwnLibrary:WatchdogMs`).
const STANDING_WATCHDOG: Duration = Duration::from_secs(60);

/// Metadata needed by [`standing`] without exposing `std::fs::Metadata` to test seams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatInfo {
    pub is_file: bool,
    pub len: u64,
    pub write_ticks: i64,
}

/// Filesystem seam behind [`StandingSeam`].
pub(crate) trait StandingOps: Send + Sync {
    fn stat(&self, path: &Path) -> std::io::Result<StatInfo>;
    fn root_readable(&self, root: &Path) -> bool;
}

struct RealStandingOps;

impl StandingOps for RealStandingOps {
    fn stat(&self, path: &Path) -> std::io::Result<StatInfo> {
        let metadata = std::fs::metadata(path)?;
        Ok(StatInfo {
            is_file: metadata.is_file(),
            len: metadata.len(),
            write_ticks: ticks_of(&metadata),
        })
    }

    fn root_readable(&self, root: &Path) -> bool {
        std::fs::read_dir(root).is_ok()
    }
}

type StandingJob = Box<dyn FnOnce(&dyn StandingOps) + Send + 'static>;

#[cfg(test)]
struct WatchdogControl {
    armed: std::sync::Mutex<WatchdogState>,
    changed: Condvar,
}

#[cfg(test)]
#[derive(Default)]
struct WatchdogState {
    waiting: bool,
    fired: bool,
}

/// Deterministic watchdog handle for tests: fires the armed watchdog without waiting on the wall
/// clock.
#[cfg(test)]
pub(crate) struct StandingWatchdog {
    control: Arc<WatchdogControl>,
}

#[cfg(test)]
impl StandingWatchdog {
    /// Waits until a stat call is blocked on this watchdog, then fires the timeout immediately.
    pub(crate) fn fire(&self) {
        let mut state = self.control.armed.lock().unwrap_or_else(|e| e.into_inner());
        while !state.waiting {
            state = self
                .control
                .changed
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.fired = true;
        self.control.changed.notify_all();
    }
}

/// Bounded watchdog and breaker for `EditWritten` music-root stats so a hung mount opens the
/// breaker after one watchdog and lets subsequent observer entries return `Standing::Unsure`
/// with zero stat calls.
pub struct StandingSeam {
    watchdog: Mutex<Duration>,
    breaker_open: AtomicBool,
    late_in_flight: AtomicUsize,
    stat_calls: AtomicUsize,
    ops: Mutex<Arc<dyn StandingOps>>,
    worker: Mutex<Option<std::sync::mpsc::Sender<StandingJob>>>,
    late_done: (std::sync::Mutex<()>, Condvar),
    #[cfg(test)]
    test_watchdog: Mutex<Option<Arc<WatchdogControl>>>,
}

impl StandingSeam {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            watchdog: Mutex::new(STANDING_WATCHDOG),
            breaker_open: AtomicBool::new(false),
            late_in_flight: AtomicUsize::new(0),
            stat_calls: AtomicUsize::new(0),
            ops: Mutex::new(Arc::new(RealStandingOps)),
            worker: Mutex::new(None),
            late_done: (std::sync::Mutex::new(()), Condvar::new()),
            #[cfg(test)]
            test_watchdog: Mutex::new(None),
        })
    }

    /// Whether a timed-out stat is currently holding the breaker open.
    pub fn breaker_open(&self) -> bool {
        self.breaker_open.load(Ordering::Acquire)
    }

    /// How many `stat` calls have been dispatched to the filesystem seam.
    pub fn stat_calls(&self) -> usize {
        self.stat_calls.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn set_ops(&self, ops: Arc<dyn StandingOps>) {
        *self.ops.lock() = ops;
    }

    #[cfg(test)]
    pub(crate) fn arm_watchdog(&self) -> StandingWatchdog {
        let control = Arc::new(WatchdogControl {
            armed: std::sync::Mutex::new(WatchdogState::default()),
            changed: Condvar::new(),
        });
        *self.test_watchdog.lock() = Some(Arc::clone(&control));
        StandingWatchdog { control }
    }

    #[cfg(test)]
    pub(crate) fn wait_late_done(&self) {
        let mut guard = self.late_done.0.lock().unwrap_or_else(|e| e.into_inner());
        while self.late_in_flight.load(Ordering::Acquire) > 0 {
            guard = self.late_done.1.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn finish_late(&self) {
        if self.late_in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.breaker_open.store(false, Ordering::Release);
            let _guard = self.late_done.0.lock().unwrap_or_else(|e| e.into_inner());
            self.late_done.1.notify_all();
        }
    }

    fn run_bounded<T: Send + 'static>(
        self: &Arc<Self>,
        op: impl FnOnce(&dyn StandingOps) -> T + Send + 'static,
    ) -> Option<T> {
        if self.breaker_open.load(Ordering::Acquire) {
            return None;
        }

        struct CallState<T> {
            result: Option<T>,
            timed_out: bool,
        }

        let shared = Arc::new((
            std::sync::Mutex::new(CallState {
                result: None,
                timed_out: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker_seam = Arc::clone(self);
        #[cfg(test)]
        let test_control = self.test_watchdog.lock().take();
        #[cfg(test)]
        let worker_control = test_control.clone();

        let job: StandingJob = Box::new(move |ops: &dyn StandingOps| {
            let value = op(ops);
            let mut state = worker_shared.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.timed_out {
                drop(state);
                worker_seam.finish_late();
            } else {
                state.result = Some(value);
                worker_shared.1.notify_all();
                #[cfg(test)]
                if let Some(control) = worker_control {
                    let _g = control.armed.lock().unwrap_or_else(|e| e.into_inner());
                    control.changed.notify_all();
                }
            }
        });

        // Ensure a worker exists and enqueue the job (restarting lazily if none exists or the
        // previous worker was detached on a timeout).
        {
            let mut slot = self.worker.lock();
            let pending = match slot.as_ref() {
                Some(tx) => match tx.send(job) {
                    Ok(()) => None,
                    Err(err) => Some(err.0),
                },
                None => Some(job),
            };
            if let Some(job) = pending {
                let (tx, rx) = std::sync::mpsc::channel::<StandingJob>();
                let seam = Arc::clone(self);
                let spawned = std::thread::Builder::new()
                    .name("octo-edit-written-stat".to_string())
                    .spawn(move || {
                        while let Ok(job) = rx.recv() {
                            let ops = Arc::clone(&*seam.ops.lock());
                            job(ops.as_ref());
                        }
                    });
                if spawned.is_err() || tx.send(job).is_err() {
                    return None;
                }
                *slot = Some(tx);
            }
        }

        #[cfg(test)]
        if let Some(control) = test_control {
            loop {
                {
                    let mut state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(value) = state.result.take() {
                        return Some(value);
                    }
                    let mut wd = control.armed.lock().unwrap_or_else(|e| e.into_inner());
                    if wd.fired {
                        state.timed_out = true;
                        self.late_in_flight.fetch_add(1, Ordering::AcqRel);
                        self.breaker_open.store(true, Ordering::Release);
                        drop(wd);
                        drop(state);
                        let _ = self.worker.lock().take();
                        return None;
                    }
                    wd.waiting = true;
                    control.changed.notify_all();
                    drop(state);
                    let _ = control
                        .changed
                        .wait_timeout(wd, Duration::from_millis(5))
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }

        let watchdog = *self.watchdog.lock();
        let (mut state, _) = shared
            .1
            .wait_timeout_while(
                shared.0.lock().unwrap_or_else(|e| e.into_inner()),
                watchdog,
                |s| s.result.is_none(),
            )
            .unwrap_or_else(|e| e.into_inner());
        if let Some(value) = state.result.take() {
            return Some(value);
        }
        state.timed_out = true;
        self.late_in_flight.fetch_add(1, Ordering::AcqRel);
        self.breaker_open.store(true, Ordering::Release);
        drop(state);
        let _ = self.worker.lock().take();
        None
    }

    fn stat(self: &Arc<Self>, path: PathBuf) -> Option<std::io::Result<StatInfo>> {
        if self.breaker_open.load(Ordering::Acquire) {
            return None;
        }
        self.stat_calls.fetch_add(1, Ordering::AcqRel);
        self.run_bounded(move |ops| ops.stat(&path))
    }

    fn root_readable(self: &Arc<Self>, root: PathBuf) -> Option<bool> {
        if self.breaker_open.load(Ordering::Acquire) {
            return None;
        }
        self.run_bounded(move |ops| ops.root_readable(&root))
    }
}

fn standing(seam: &Arc<StandingSeam>, entry: &Entry, root: Option<&str>) -> Standing {
    match seam.stat(PathBuf::from(&entry.file.absolute_path)) {
        None => Standing::Unsure,
        Some(Ok(metadata)) if metadata.is_file => {
            if metadata.len as i64 == entry.size && same_second(metadata.write_ticks, entry.write_ticks) {
                Standing::Same
            } else {
                Standing::Changed
            }
        }
        Some(Ok(_)) => Standing::Changed,
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => match root {
            Some(root) if seam.root_readable(PathBuf::from(root)) == Some(true) => Standing::Gone,
            _ => Standing::Unsure,
        },
        Some(Err(_)) => Standing::Unsure,
    }
}

/// What only the saver touches: the log's handle, how long the log is, and the back-off.
#[derive(Default)]
struct Saver {
    log: Option<File>,
    /// Lines in the log now, and right after the last rewrite of it.
    log_lines: usize,
    rewritten_at: usize,
    /// No compaction, rewrite or read of a failed file is tried before this.
    next_try: Option<DateTime<Utc>>,
    backoff: Option<TimeDelta>,
    /// An append failed and was said; said again only after one succeeds.
    append_warned: bool,
}

impl Saver {
    fn failed(&mut self, now: DateTime<Utc>) {
        let backoff = self
            .backoff
            .map_or(BACKOFF_FIRST, |backoff| (backoff * 2).min(BACKOFF_MOST));
        self.backoff = Some(backoff);
        self.next_try = Some(now + backoff);
    }

    fn succeeded(&mut self) {
        self.backoff = None;
        self.next_try = None;
    }

    fn due(&self, now: DateTime<Utc>) -> bool {
        self.next_try.is_none_or(|at| now >= at)
    }
}

/// Steps of a save that a test can hold, fail or stop at. Each does nothing unless armed.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Hooks {
    /// Writes an append's bytes instead of the log handle.
    pub append: Option<Arc<dyn Fn(&mut File, &[u8]) -> std::io::Result<()> + Send + Sync>>,
    /// Runs after the appends of a save, before its compaction.
    pub after_append: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs in a compaction before the memory is serialized, with the state free.
    pub before_serialize: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Saves the json instead of the file system, or fails.
    pub save_json: Option<Arc<dyn Fn() -> std::io::Result<()> + Send + Sync>>,
    /// Runs once the json is saved; true stops the save there, as a crash would.
    pub after_json_saved: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// How many times the log was rewritten.
    pub rewrites: usize,
}

/// The files Octo wrote that Navidrome has not read yet. Cheap to share.
pub struct EditWritten {
    path: Option<PathBuf>,
    clock: Clock,
    state: Mutex<State>,
    /// Serializes saves, so two never write the files at once.
    saving: Mutex<Saver>,
    sources: OnceLock<Arc<dyn WrittenSources>>,
    seam: Arc<StandingSeam>,
    /// How many library rows a path's note looked at (tests).
    #[cfg(test)]
    examined: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    pub(crate) hooks: Mutex<Hooks>,
}

impl EditWritten {
    /// The memory kept in `path` (its json) and the log beside it, read back from them; None
    /// keeps it in memory only.
    pub fn load(path: Option<PathBuf>) -> Arc<EditWritten> {
        Self::load_with(path, Clock::system())
    }

    /// [`Self::load`] with the time from `clock` (the test seam).
    pub fn load_with(path: Option<PathBuf>, clock: Clock) -> Arc<EditWritten> {
        let mut state = State {
            kept: path.is_some(),
            ..State::default()
        };
        let mut saver = Saver::default();
        if let Some(json) = &path {
            boot(json, &mut state, &mut saver);
            if state.json_failed || state.log_failed {
                saver.failed(clock.now());
            }
        }
        Arc::new(EditWritten {
            path,
            clock,
            state: Mutex::new(state),
            saving: Mutex::new(saver),
            sources: OnceLock::new(),
            seam: StandingSeam::new(),
            #[cfg(test)]
            examined: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            hooks: Mutex::new(Hooks::default()),
        })
    }

    /// Watchdog and breaker seam used by `find` and `settle` when statting music-root files.
    pub fn standing_seam(&self) -> &Arc<StandingSeam> {
        &self.seam
    }

    /// Tells the memory where the library is. Once only; until then nothing is served and no path
    /// is mapped to a song.
    pub fn bind(&self, sources: Arc<dyn WrittenSources>) {
        let _ = self.sources.set(sources);
    }

    /// How many writes are remembered.
    pub fn count(&self) -> usize {
        self.state.lock().entries.len()
    }

    /// Whether a write of this song is remembered: its row in the library is older than its file.
    pub fn holds(&self, navidrome_id: &str) -> bool {
        self.state.lock().entries.contains_key(navidrome_id)
    }

    /// Remembers the file just written for its song, with the stamp Octo gave it. A later write
    /// of the same song replaces the entry. A stamp made for another file is refused.
    pub fn note(&self, file: &ResolvedSongFile, stamp: &Stamp) {
        if file.navidrome_id.trim().is_empty() || !stamp.is_for(&file.absolute_path) {
            return;
        }
        let (size, write_ticks) = (stamp.size(), stamp.ticks());
        self.insert(
            ResolvedSongFile {
                size_bytes: size,
                ..file.clone()
            },
            size,
            write_ticks,
        );
    }

    /// Remembers a file a writer changed that knows its path and not its song: the song is the
    /// one this memory already holds for this very file at the size it had before the write (a
    /// second write before Navidrome read the first, whose row still shows the size from before
    /// both), else the one row of the library that names this very file and had the size the file
    /// had before the write. Notes nothing when the size did not change (the row still proves the
    /// file), when no entry and no row or several match, or while the library has not been read.
    pub fn note_path(&self, stamp: &Stamp, size_before: u64) {
        let (size, write_ticks) = (stamp.size(), stamp.ticks());
        if size == size_before as i64 {
            return;
        }
        let full = stamp.path().to_string();
        let earlier = {
            let state = self.state.lock();
            let mut same = state.entries.values().filter(|entry| {
                entry.size == size_before as i64 && get_full_path(&entry.file.absolute_path) == full
            });
            match (same.next(), same.next()) {
                (Some(entry), None) => Some(entry.file.clone()),
                _ => None,
            }
        };
        if let Some(file) = earlier {
            self.insert(
                ResolvedSongFile {
                    size_bytes: size,
                    ..file
                },
                size,
                write_ticks,
            );
            return;
        }
        let Some(sources) = self.sources.get() else {
            return;
        };
        let Some(index) = sources.rows() else {
            return;
        };
        let mut found: Option<&Arc<LibrarySongRow>> = None;
        for row in index.rows_named(file_name(&full)) {
            #[cfg(test)]
            self.examined.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if row.size != size_before as i64 || !ends_with_path(&full, &row.path) {
                continue;
            }
            if sources
                .path_of(row)
                .is_none_or(|named| get_full_path(&named) != full)
            {
                continue;
            }
            if found.is_some() {
                return;
            }
            found = Some(row);
        }
        let Some(row) = found else {
            return;
        };
        self.insert(
            ResolvedSongFile {
                navidrome_id: row.id.clone(),
                absolute_path: full,
                size_bytes: size,
                title: row.title.clone(),
                artist: row.artist.clone(),
                album: row.album.clone().unwrap_or_default(),
                suffix: row.suffix.clone(),
                duration_seconds: row.duration,
                source: PathSource::NativeApi,
                album_artist: row.album_artist.clone(),
                raw_path: Some(row.path.clone()),
                library_id: row.library_id,
            },
            size,
            write_ticks,
        );
    }

    fn insert(&self, file: ResolvedSongFile, size: i64, write_ticks: i64) {
        let entry = Entry {
            file,
            size,
            write_ticks,
            written_utc: self.clock.now(),
        };
        let mut state = self.state.lock();
        state.put(entry);
        while state.entries.len() > MAX_ENTRIES {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.written_utc)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => state.remove(&id),
                None => break,
            };
        }
    }

    /// The file Octo wrote for this song, while it still carries the stamp Octo left, is inside
    /// the music folder and is younger than 30 days. A changed or vanished file ends the entry.
    pub fn find(&self, navidrome_id: &str) -> Option<ResolvedSongFile> {
        let entry = self.state.lock().entries.get(navidrome_id).cloned()?;
        let root = self.sources.get()?.root_for(&entry.file.absolute_path)?;
        match standing(&self.seam, &entry, Some(root.as_str())) {
            Standing::Same => {}
            Standing::Changed | Standing::Gone => {
                self.end(navidrome_id, &entry);
                return None;
            }
            Standing::Unsure => return None,
        }
        if self.clock.now() - entry.written_utc > KEEP_FOR {
            self.end(navidrome_id, &entry);
            return None;
        }
        if !is_inside(&get_full_path(&entry.file.absolute_path), &root) {
            return None;
        }
        Some(ResolvedSongFile {
            size_bytes: entry.size,
            ..entry.file
        })
    }

    /// Ends the entry of this song unless another write replaced it since `seen`.
    fn end(&self, navidrome_id: &str, seen: &Entry) {
        let mut state = self.state.lock();
        if state
            .entries
            .get(navidrome_id)
            .is_some_and(|now| now.same_write(seen))
        {
            state.remove(navidrome_id);
        }
    }

    /// Takes a read of the library no scan touched (any other is left alone). An entry older than
    /// 30 days ends. Otherwise its file is looked at only when its row says Navidrome read the
    /// file since Octo wrote it: a row with the write's size and time ends the entry whatever the
    /// file is now (read, changed since or gone); a row of a later second ends it only when the
    /// file changed or is gone (Navidrome stamps a song it marks missing without reading it). Any
    /// other entry waits for [`Self::find`] or its age.
    pub fn settle(&self, index: &LibraryAlbumIndex) {
        // A read a scan ran through or changed shows a row from before or after, whichever.
        if !index.still {
            return;
        }
        let entries: Vec<(String, Entry)> = {
            let state = self.state.lock();
            state
                .entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.clone()))
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        let file_now = |entry: &Entry| {
            let root = self
                .sources
                .get()
                .and_then(|sources| sources.root_for(&entry.file.absolute_path));
            standing(&self.seam, entry, root.as_deref())
        };
        let now = self.clock.now();
        for (id, entry) in &entries {
            let ended = if now - entry.written_utc > KEEP_FOR {
                true
            } else {
                match index.row_by_id(id) {
                    Some(row)
                        if row.size == entry.size
                            && updated_at_is(row.updated_at.as_deref(), entry.write_ticks) =>
                    {
                        !matches!(file_now(entry), Standing::Unsure)
                    }
                    Some(row) if updated_after(row.updated_at.as_deref(), entry.write_ticks) => {
                        matches!(file_now(entry), Standing::Changed | Standing::Gone)
                    }
                    _ => false,
                }
            };
            if ended {
                self.end(id, entry);
            }
        }
    }

    /// Writes what changed to the files. Every change goes to the end of the log at once; the log
    /// is folded into the json (a compaction) once it is long or changes had to be dropped. A file
    /// that could not be read is read again on the back-off and never written over meanwhile.
    pub fn flush(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let mut saver = self.saving.lock();
        let now = self.clock.now();
        let due = saver.due(now);
        if due && self.state.lock().log_failed {
            self.retry_log(&mut saver, path, now);
        }
        let (json_failed, log_failed, overflowed) = {
            let state = self.state.lock();
            (state.json_failed, state.log_failed, state.overflowed)
        };
        // After dropped changes the log is rewritten first, so the json is read back over a log
        // that holds every end.
        if due && json_failed && !log_failed && !overflowed {
            self.retry_json(&mut saver, path, now);
        }
        // The changes since the last save, to the end of the log.
        let lines = {
            let mut state = self.state.lock();
            if state.log_failed {
                Vec::new()
            } else {
                std::mem::take(&mut state.pending)
            }
        };
        // While changes are dropped, the next compaction writes the memory they are already in.
        if !lines.is_empty() && !self.state.lock().overflowed {
            if let Err(e) = self.append(&mut saver, &lines) {
                if !saver.append_warned {
                    warn!("edit-written-v2.log could not be written, trying again: {e}");
                    saver.append_warned = true;
                }
                self.state.lock().put_back(lines);
                return;
            }
            saver.append_warned = false;
        }
        #[cfg(test)]
        {
            let hook = self.hooks.lock().after_append.clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        let (entries, json_failed, log_failed, overflowed) = {
            let state = self.state.lock();
            (
                state.entries.len(),
                state.json_failed,
                state.log_failed,
                state.overflowed,
            )
        };
        if log_failed || !due {
            return;
        }
        let threshold = (2 * entries).max(LOG_FLOOR);
        if json_failed {
            if overflowed || saver.log_lines.saturating_sub(saver.rewritten_at) > threshold {
                self.rewrite_log(&mut saver, path, now);
            }
        } else if overflowed || saver.log_lines > threshold {
            self.compact(&mut saver, path, now);
        }
    }

    /// Appends lines to the log and syncs them. On an error the log is cut back to where it was.
    fn append(&self, saver: &mut Saver, lines: &[String]) -> std::io::Result<()> {
        let Some(file) = saver.log.as_mut() else {
            return Err(std::io::Error::other("the log is not open"));
        };
        let before = file.seek(SeekFrom::End(0))?;
        let mut bytes = lines.join("\n").into_bytes();
        bytes.push(b'\n');
        #[cfg(test)]
        let hook = self.hooks.lock().append.clone();
        #[cfg(test)]
        let written = match hook {
            Some(hook) => hook(file, &bytes),
            None => file.write_all(&bytes),
        };
        #[cfg(not(test))]
        let written = file.write_all(&bytes);
        if let Err(e) = written.and_then(|_| file.sync_data()) {
            let _ = file.set_len(before);
            return Err(e);
        }
        saver.log_lines += lines.len();
        Ok(())
    }

    /// Empties the log.
    fn empty_log(saver: &mut Saver) -> std::io::Result<()> {
        let Some(file) = saver.log.as_mut() else {
            return Err(std::io::Error::other("the log is not open"));
        };
        file.set_len(0)?;
        file.sync_data()?;
        saver.log_lines = 0;
        saver.rewritten_at = 0;
        Ok(())
    }

    fn save_json(&self, path: &Path, text: &str) -> std::io::Result<()> {
        #[cfg(test)]
        {
            let hook = self.hooks.lock().save_json.clone();
            if let Some(hook) = hook {
                return hook();
            }
        }
        state_file::save_atomic(path, text)
    }

    /// Writes the whole memory to the json and empties the log. The changes made while it runs
    /// are appended first, so the json is never newer than the log; after dropped changes the log
    /// is emptied before the json is saved, so a crash between leaves a shorter memory, never a
    /// wrong one.
    fn compact(&self, saver: &mut Saver, path: &Path, now: DateTime<Utc>) {
        let (entries, lines, overflowed, overflows) = {
            let mut state = self.state.lock();
            let entries: BTreeMap<String, SavedEntry> = state
                .entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.saved()))
                .collect();
            (
                entries,
                std::mem::take(&mut state.pending),
                state.overflowed,
                state.overflows,
            )
        };
        if overflowed {
            if let Err(e) = Self::empty_log(saver) {
                warn!("edit-written-v2.log could not be emptied: {e}");
                saver.failed(now);
                return;
            }
        } else if !lines.is_empty()
            && let Err(e) = self.append(saver, &lines)
        {
            warn!("edit-written-v2.log could not be written: {e}");
            self.state.lock().put_back(lines);
            saver.failed(now);
            return;
        }
        #[cfg(test)]
        {
            let hook = self.hooks.lock().before_serialize.clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        let text = serde_json::to_string(&Saved { entries }).unwrap_or_default();
        if let Err(e) = self.save_json(path, &text) {
            warn!("edit-written-v2.json could not be saved: {e}");
            saver.failed(now);
            return;
        }
        #[cfg(test)]
        {
            let hook = self.hooks.lock().after_json_saved.clone();
            if hook.is_some_and(|hook| hook()) {
                return;
            }
        }
        if !overflowed && let Err(e) = Self::empty_log(saver) {
            warn!("edit-written-v2.log could not be emptied: {e}");
            saver.failed(now);
            return;
        }
        let mut state = self.state.lock();
        if state.overflows == overflows {
            state.overflowed = false;
        }
        saver.succeeded();
    }

    /// While the json cannot be read: the log written anew, through a temporary file, as the
    /// last change of every song it names, so it never grows without end. A song the memory
    /// holds is a put of it; a song the old log names that the memory lacks is an end; after
    /// dropped changes, so is every song ended this run.
    fn rewrite_log(&self, saver: &mut Saver, path: &Path, now: DateTime<Utc>) {
        let named: HashSet<String> = match saver.log.as_mut().map(read_log) {
            Some(Ok(lines)) => lines.iter().map(|line| line.id().to_string()).collect(),
            Some(Err(e)) => {
                warn!("edit-written-v2.log could not be read to rewrite it: {e}");
                saver.failed(now);
                return;
            }
            None => {
                saver.failed(now);
                return;
            }
        };
        let (lines, taken, overflowed, overflows, ended) = {
            let mut state = self.state.lock();
            let mut lines: Vec<String> = state
                .entries
                .iter()
                .map(|(id, entry)| {
                    LogLine::Put {
                        id: id.clone(),
                        entry: entry.saved(),
                    }
                    .text()
                })
                .collect();
            let mut gone: Vec<&String> = named
                .iter()
                .filter(|id| !state.entries.contains_key(*id))
                .collect();
            let ended = std::mem::take(&mut state.ended);
            if state.overflowed {
                gone.extend(
                    ended
                        .iter()
                        .filter(|id| !state.entries.contains_key(*id) && !named.contains(*id)),
                );
            }
            lines.extend(gone.into_iter().map(|id| LogLine::End(id.clone()).text()));
            (
                lines,
                std::mem::take(&mut state.pending),
                state.overflowed,
                state.overflows,
                ended,
            )
        };
        let log = log_path(path);
        let mut text = lines.join("\n");
        if !lines.is_empty() {
            text.push('\n');
        }
        let reopened = state_file::write_atomic(&log, text.as_bytes()).and_then(|_| open_log(&log));
        match reopened {
            Ok(file) => {
                saver.log = Some(file);
                saver.log_lines = lines.len();
                saver.rewritten_at = lines.len();
                #[cfg(test)]
                {
                    self.hooks.lock().rewrites += 1;
                }
                let mut state = self.state.lock();
                if state.overflows == overflows {
                    state.overflowed = false;
                }
                saver.succeeded();
            }
            Err(e) => {
                warn!("edit-written-v2.log could not be rewritten: {e}");
                let mut state = self.state.lock();
                state.ended.extend(ended);
                if !overflowed {
                    state.put_back(taken);
                }
                saver.failed(now);
            }
        }
    }

    /// Reads the log that could not be read before. Its lines for songs changed since boot are
    /// older than the memory and are left out; the rest are played in.
    fn retry_log(&self, saver: &mut Saver, path: &Path, now: DateTime<Utc>) {
        let read =
            open_log(&log_path(path)).and_then(|mut file| read_log(&mut file).map(|lines| (file, lines)));
        match read {
            Ok((file, lines)) => {
                let count = lines.len();
                let mut state = self.state.lock();
                let changed = std::mem::take(&mut state.changed);
                for line in lines {
                    if !changed.contains(line.id()) {
                        line.apply(&mut state.entries);
                    }
                }
                state.log_failed = false;
                saver.log = Some(file);
                saver.log_lines = count;
                saver.rewritten_at = 0;
                saver.succeeded();
            }
            Err(e) => {
                warn!("edit-written-v2.log still cannot be read: {e}");
                saver.failed(now);
            }
        }
    }

    /// Reads the json that could not be read before: the memory becomes that json, then the
    /// whole log, then the changes not yet appended (the newest), and is compacted at once.
    fn retry_json(&self, saver: &mut Saver, path: &Path, now: DateTime<Utc>) {
        let json = match read_json(path) {
            Ok(json) => json.unwrap_or_default(),
            Err(e) => {
                warn!("edit-written-v2.json still cannot be read: {e}");
                saver.failed(now);
                return;
            }
        };
        let logged = match saver.log.as_mut().map(read_log) {
            Some(Ok(lines)) => lines,
            Some(Err(e)) => {
                warn!("edit-written-v2.log could not be read: {e}");
                saver.failed(now);
                return;
            }
            None => {
                saver.failed(now);
                return;
            }
        };
        {
            let mut state = self.state.lock();
            let mut entries = json;
            for line in logged {
                line.apply(&mut entries);
            }
            for line in &state.pending {
                if let Ok(line) = serde_json::from_str::<LogLine>(line) {
                    line.apply(&mut entries);
                }
            }
            state.entries = entries;
            state.json_failed = false;
            state.ended.clear();
        }
        self.compact(saver, path, now);
    }

    /// The timer the files are written from, and the last write on shutdown, as a worker.
    pub async fn run_flusher(self: Arc<Self>, token: CancellationToken) -> anyhow::Result<()> {
        let written = Arc::clone(&self);
        state_file::flush_every(SAVE_EVERY, token, Arc::new(move || written.flush())).await
    }
}

/// Reads the memory's files at boot into `state`.
fn boot(json: &Path, state: &mut State, saver: &mut Saver) {
    match read_json(json) {
        Ok(Some(entries)) => state.entries = entries,
        Ok(None) => {
            // The first boot of this build where the first one ran: its memory, read once.
            let first = json.with_file_name(FIRST_FILE);
            if first != json {
                match state_file::read_text(&first) {
                    Ok(Some(text)) => {
                        state.entries = saved_of(&text, FIRST_FILE);
                        state.overflowed = true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("{FIRST_FILE} could not be read, so its writes are not carried over: {e}")
                    }
                }
            }
        }
        Err(e) => {
            warn!("edit-written-v2.json could not be read, keeping what the log says in memory only: {e}");
            state.json_failed = true;
        }
    }
    match open_log(&log_path(json)).and_then(|mut file| read_log(&mut file).map(|lines| (file, lines))) {
        Ok((file, lines)) => {
            saver.log_lines = lines.len();
            for line in lines {
                line.apply(&mut state.entries);
            }
            saver.log = Some(file);
        }
        Err(e) => {
            warn!("edit-written-v2.log could not be read, appending nothing until it can be: {e}");
            state.log_failed = true;
        }
    }
}

/// Sources over a folder, for tests: the rows are the test's own, and a row names the file at its
/// path under the folder.
#[cfg(test)]
pub(crate) struct FolderSources {
    root: String,
    rows: Mutex<Option<Arc<LibraryAlbumIndex>>>,
    /// How many times the music folder was asked for.
    pub(crate) roots_asked: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl FolderSources {
    pub(crate) fn new(root: &Path) -> Arc<FolderSources> {
        Arc::new(FolderSources {
            root: root.to_string_lossy().into_owned(),
            rows: Mutex::new(None),
            roots_asked: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// The library as read now.
    pub(crate) fn read(&self, rows: Vec<LibrarySongRow>) {
        *self.rows.lock() = Some(Arc::new(LibraryAlbumIndex::new(rows)));
    }
}

#[cfg(test)]
impl WrittenSources for FolderSources {
    fn rows(&self) -> Option<Arc<LibraryAlbumIndex>> {
        self.rows.lock().clone()
    }

    fn path_of(&self, row: &LibrarySongRow) -> Option<String> {
        let full = format!("{}/{}", self.root, row.path);
        std::fs::metadata(&full)
            .ok()
            .filter(|m| m.is_file())
            .map(|_| full)
    }

    fn root(&self) -> String {
        self.roots_asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.root.clone()
    }
}

#[cfg(test)]
#[path = "edit_written_tests.rs"]
mod tests;
