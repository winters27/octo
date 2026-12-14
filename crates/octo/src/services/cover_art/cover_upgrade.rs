//! "Upgrade cover art". The run and its store (`cover-upgrade.json`, and the found covers'
//! thumbnails in `cover-upgrade-found/`), the undo journal (`cover-upgrade-journal.jsonl` and the
//! old pictures in `cover-backups/`), and the worker, a singleton that is also a hosted queue
//! worker.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use octo_core::common::SongIdentity;
use octo_core::common::dotnet::{eq_ignore_case, escape_data_string, is_blank, is_null_or_white_space};
use octo_core::settings::{MetadataSettings, SettingsStore};
use octo_media::cover::{cover_files, cover_image};
use octo_media::tags::{FRONT_COVER, TagCommitter, TagFile, TagPicture};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use super::album_cover_finder::{AlbumCoverQuery, IAlbumCoverFinder, RejectedCovers};
use crate::services::common::MusicFolder;
use crate::services::framework::HttpAnswer;
use crate::services::gate::library_read::open_tags;
use crate::services::gate::tag_commit::GatedTagCommitter;
use crate::services::gate::{
    Exit, GateCancel, GateParts, GatedFsError, Locks, LoopOutcome, Park, PassSet, PlacementGate,
    PointOneOutcome, RootFileError, Target, TargetSet, UNROOTED, Unlocked, UnrootedGuard, gated_fs,
};
use crate::services::journal_lines::{self, Compacted, JournalLines};
#[cfg(test)]
use crate::services::journal_lines::{JournalPause, PauseHook};
use crate::services::library::edit_written::EditWritten;
use crate::services::library::library_walk;
use crate::services::library::library_write_gate::{LibraryJob, LibraryWriteGate};
use crate::services::library::navidrome_song_list::{self, full_path};
use crate::services::library::stamp_written::{StampTarget, Stamper, time_of};
use crate::services::library_server::in_process::InProcessLibrary;
use crate::services::local::ILocalLibraryService;
use crate::services::state_file::{self, null_as_default};
use crate::services::subsonic::NavidromeIdentityService;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum CoverUpgradeScope {
    /// Only the files Octo downloaded.
    #[default]
    OctoDownloads = 0,
    /// Every song under the music folder.
    WholeLibrary = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum CoverUpgradeStatus {
    #[default]
    Idle = 0,
    Running = 1,
    Completed = 2,
    Cancelled = 3,
    Interrupted = 4,
    Failed = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize_repr, Deserialize_repr)]
#[repr(i32)]
pub enum CoverUpgradeMode {
    /// Reads the songs only, and lists every album whose cover is smaller than asked. No
    /// lookups and no writes, so it is quick even over a whole library.
    #[default]
    Scan = 0,
    /// Looks the albums up and lists what a larger cover would replace. Writes nothing.
    Preview = 1,
    /// Looks up and writes.
    Apply = 2,
}

/// One run. `albums` is the albums picked from the last run's list, by id; None means every
/// album in scope whose cover is smaller than `smaller_than`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverUpgradeRequest {
    pub scope: CoverUpgradeScope,
    pub mode: CoverUpgradeMode,
    pub folder_covers: bool,
    pub smaller_than: i32,
    pub albums: Option<Vec<String>>,
    pub undo: bool,
}

impl CoverUpgradeRequest {
    /// A request of this scope, mode and folder covers, with the defaults for the rest.
    pub fn new(scope: CoverUpgradeScope, mode: CoverUpgradeMode, folder_covers: bool) -> Self {
        Self {
            scope,
            mode,
            folder_covers,
            smaller_than: CoverUpgradeWorker::DEFAULT_SMALLER_THAN,
            albums: None,
            undo: false,
        }
    }

    /// The same request limited to these albums.
    pub fn with_albums(mut self, albums: Vec<String>) -> Self {
        self.albums = Some(albums);
        self
    }

    /// The undo request (`Undo: true`).
    pub fn undo() -> Self {
        Self {
            undo: true,
            ..Self::new(CoverUpgradeScope::WholeLibrary, CoverUpgradeMode::Apply, true)
        }
    }
}

/// One album on the list. `result` says what became of it: `soft` (a scan found its cover
/// small), `found` (a preview found a larger one), `upgraded` (written), or `none` (looked up,
/// nothing clearly larger).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct CoverUpgradeChange {
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub folder: String,
    #[serde(deserialize_with = "null_as_default")]
    pub artist: String,
    pub album: Option<String>,
    pub from_side: i32,
    pub to_side: i32,
    pub source: Option<String>,
    pub files: i32,
    pub folder_cover: bool,
    #[serde(deserialize_with = "null_as_default")]
    pub result: String,
    pub first_file: Option<String>,
    pub paths: Option<Vec<String>>,
    pub navidrome_album_id: Option<String>,
    pub barcode: Option<String>,
    pub looks_same: Option<bool>,
}

/// One piece of work: a folder, or one Navidrome album when Navidrome could say which songs
/// make each album. `files` is None for "every song in the folder".
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct CoverUpgradeItem {
    #[serde(deserialize_with = "null_as_default")]
    pub folder: String,
    pub files: Option<Vec<String>>,
    pub navidrome_album_id: Option<String>,
}

impl CoverUpgradeItem {
    pub fn new(
        folder: impl Into<String>,
        files: Option<Vec<String>>,
        navidrome_album_id: Option<String>,
    ) -> Self {
        Self {
            folder: folder.into(),
            files,
            navidrome_album_id,
        }
    }
}

/// The run as `cover-upgrade.json` holds it. `DryRun` and `CanResume` were `[JsonIgnore]`, so
/// they are methods here and never written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct CoverUpgradeRun {
    #[serde(deserialize_with = "null_as_default")]
    pub run_id: String,
    pub status: CoverUpgradeStatus,
    pub scope: CoverUpgradeScope,
    pub mode: CoverUpgradeMode,
    pub folder_covers: bool,
    pub smaller_than: i32,
    /// The album ids this run was limited to, or None for every album in scope.
    pub selected: Option<Vec<String>>,
    pub full_size: bool,
    pub undo: bool,
    #[serde(with = "octo_core::json::datetime::utc_option")]
    pub started_utc: Option<DateTime<Utc>>,
    #[serde(with = "octo_core::json::datetime::utc_option")]
    pub finished_utc: Option<DateTime<Utc>>,
    /// Folders in the queue.
    pub total: i32,
    pub processed: i32,
    /// Songs in the queue and songs read so far: the progress a person sees, because a flat
    /// library is one folder of thousands of songs.
    pub songs_total: i32,
    pub songs_read: i32,
    /// Albums to go through and gone through, when they are known up front: every album of a
    /// scan Navidrome grouped, or the picked ones. Lookups take seconds each, so this is the
    /// progress that moves during them.
    pub albums_total: i32,
    pub albums_done: i32,
    /// Albums a scan found with a cover smaller than asked.
    pub soft: i32,
    /// Albums whose cover got (or would get) larger.
    pub upgraded: i32,
    /// Albums already as sharp as anything found, or with nothing found.
    pub kept: i32,
    /// Songs rewritten (or that would be).
    pub files: i32,
    pub failed: i32,
    pub cursor: i32,
    pub last_folder: Option<String>,
    pub reason: Option<String>,
    #[serde(deserialize_with = "null_as_default")]
    pub errors: Vec<String>,
    #[serde(deserialize_with = "null_as_default")]
    pub preview: Vec<CoverUpgradeChange>,
    #[serde(deserialize_with = "null_as_default")]
    pub queue: Vec<CoverUpgradeItem>,
    /// The batch under way: what it has read and which of its albums are counted and done. A
    /// batch stopped part way runs again on a resume; its songs are read again, so their count
    /// comes off first, and the albums it had finished are not gone through again, so each
    /// album counts once (counting them again showed "6 of 3 albums", and a replace counted an
    /// album it had written as kept). Written only while a batch is stopped part way, and a
    /// reader that does not know the field ignores it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<CoverUpgradeBatch>,
}

/// One batch's progress, so it can run again after a stop without counting anything twice.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct CoverUpgradeBatch {
    /// Where the batch starts in the queue.
    pub cursor: i32,
    /// Songs read in this batch, which a run of it again reads again.
    pub songs_read: i32,
    /// Albums counted in `AlbumsDone`.
    #[serde(deserialize_with = "null_as_default")]
    pub counted: Vec<String>,
    /// Albums gone through to the end: kept, listed, found or written.
    #[serde(deserialize_with = "null_as_default")]
    pub finished: Vec<String>,
}

impl Default for CoverUpgradeRun {
    fn default() -> Self {
        Self {
            run_id: String::new(),
            status: CoverUpgradeStatus::Idle,
            scope: CoverUpgradeScope::OctoDownloads,
            mode: CoverUpgradeMode::Scan,
            folder_covers: true,
            smaller_than: CoverUpgradeWorker::DEFAULT_SMALLER_THAN,
            selected: None,
            full_size: false,
            undo: false,
            started_utc: None,
            finished_utc: None,
            total: 0,
            processed: 0,
            songs_total: 0,
            songs_read: 0,
            albums_total: 0,
            albums_done: 0,
            soft: 0,
            upgraded: 0,
            kept: 0,
            files: 0,
            failed: 0,
            cursor: 0,
            last_folder: None,
            reason: None,
            errors: Vec::new(),
            preview: Vec::new(),
            queue: Vec::new(),
            batch: None,
        }
    }
}

impl CoverUpgradeRun {
    pub fn dry_run(&self) -> bool {
        self.mode != CoverUpgradeMode::Apply
    }

    /// Songs read, counted on the run and on the batch under way.
    fn count_songs_read(&mut self, songs: i32) {
        self.songs_read += songs;
        if let Some(batch) = &mut self.batch {
            batch.songs_read += songs;
        }
    }

    /// One more album gone through, counted the way `AlbumsTotal` is: a picked run counts its
    /// picked albums, a run over everything the albums Navidrome named. Counting every album met
    /// once any total was known made a scan with loose folders end with more done than there
    /// were ("6 of 5"). Each album counts once, a batch run again included, and never past the
    /// total.
    fn count_album_done(&mut self, id: &str, in_total: bool) {
        if !in_total || self.albums_done >= self.albums_total {
            return;
        }
        if let Some(batch) = &mut self.batch {
            if batch.counted.iter().any(|known| known == id) {
                return;
            }
            batch.counted.push(id.to_string());
        }
        self.albums_done += 1;
    }

    /// Whether the batch under way already went through this album to the end, before a stop.
    fn finished(&self, id: &str) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|batch| batch.finished.iter().any(|known| known == id))
    }

    /// This album is gone through; a run of the batch again leaves it as it is.
    fn finish(&mut self, id: &str) {
        if let Some(batch) = &mut self.batch {
            batch.finished.push(id.to_string());
        }
    }

    /// Before a stopped batch runs again: its songs are read again, so their count comes off.
    /// The albums it counted and finished stay, so they are not counted or gone through again.
    fn forget_unfinished_batch(&mut self) {
        if let Some(batch) = &mut self.batch {
            self.songs_read -= batch.songs_read;
            batch.songs_read = 0;
        }
    }

    pub fn can_resume(&self) -> bool {
        matches!(
            self.status,
            CoverUpgradeStatus::Cancelled | CoverUpgradeStatus::Interrupted
        ) && !self.undo
            && i64::from(self.cursor) < self.queue.len() as i64
    }
}

/// The run, kept in the config folder so it survives a restart; the genre backfill's idiom
/// (coalesced writes every ten seconds, through a temporary file).
///
/// The timed writes and the last one at shutdown are [`CoverUpgradeStore::run_flusher`],
/// registered as a worker by the app state.
pub struct CoverUpgradeStore {
    path: Option<PathBuf>,
    run: Mutex<CoverUpgradeRun>,
    dirty: AtomicBool,

    /// Small copies of the covers a preview found, by album id, so the dashboard can show the
    /// new cover before anything is written. On disk beside the run, or in memory when the
    /// store has no file (tests).
    thumbs: Option<PathBuf>,
    _unrooted: Option<UnrootedGuard<'static>>,
    memory_thumbs: Mutex<HashMap<String, Vec<u8>>>,
}

impl CoverUpgradeStore {
    pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
    /// Enough for a scan of a large library to list every soft album, so any of them can be
    /// picked; about 250 bytes a row.
    pub const MAX_PREVIEW_ROWS: usize = 5000;
    const MAX_ERRORS: usize = 20;

    /// `path` None (or blank) keeps the run, and the found covers, in memory only.
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.filter(|path| !is_blank(&path.to_string_lossy()));
        let thumbs = path
            .as_ref()
            .map(|path| crate::services::config_folder::at(&parent_of(path), "cover-upgrade-found"));
        let unrooted = thumbs.as_deref().map(|dir| UNROOTED.allow(dir));
        let run = path.as_deref().and_then(load).unwrap_or_default();
        Self {
            path,
            run: Mutex::new(run),
            dirty: AtomicBool::new(false),
            thumbs,
            _unrooted: unrooted,
            memory_thumbs: Mutex::new(HashMap::new()),
        }
    }

    /// A copy of the run as it stands.
    pub fn current(&self) -> CoverUpgradeRun {
        self.run.lock().clone()
    }

    /// Reads the run without copying it (its queue can be thousands of paths).
    pub fn read<R>(&self, read: impl FnOnce(&CoverUpgradeRun) -> R) -> R {
        read(&self.run.lock())
    }

    pub fn update(&self, change: impl FnOnce(&mut CoverUpgradeRun)) {
        {
            let mut run = self.run.lock();
            change(&mut run);
            if run.errors.len() > Self::MAX_ERRORS {
                let excess = run.errors.len() - Self::MAX_ERRORS;
                run.errors.drain(..excess);
            }
            run.preview.truncate(Self::MAX_PREVIEW_ROWS);
        }
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn save_found_thumb(&self, id: &str, bytes: Vec<u8>) {
        let Some(thumbs) = &self.thumbs else {
            self.memory_thumbs.lock().insert(id.to_string(), bytes);
            return;
        };
        let written = gated_fs::unrooted_create_dir_all(thumbs)
            .and_then(|()| gated_fs::unrooted_write(thumbs.join(format!("{id}.jpg")), &bytes))
            .map_err(GatedFsError::into_io_error);
        if let Err(failure) = written {
            debug!("cover upgrade could not keep a found cover: {failure}");
        }
    }

    pub fn found_thumb(&self, id: &str) -> Option<Vec<u8>> {
        let Some(thumbs) = &self.thumbs else {
            return self.memory_thumbs.lock().get(id).cloned();
        };
        let path = thumbs.join(format!("{id}.jpg"));
        if path.is_file() {
            std::fs::read(path).ok()
        } else {
            None
        }
    }

    pub fn clear_found_thumbs(&self) {
        self.memory_thumbs.lock().clear();
        if let Some(thumbs) = self.thumbs.as_ref().filter(|thumbs| thumbs.is_dir())
            && let Err(failure) = gated_fs::unrooted_sync(thumbs, |p| std::fs::remove_dir_all(p))
                .map_err(GatedFsError::into_io_error)
        {
            debug!("cover upgrade could not clear found covers: {failure}");
        }
    }

    pub fn replace(&self, run: CoverUpgradeRun) {
        *self.run.lock() = run;
        self.dirty.store(true, Ordering::SeqCst);
        self.flush();
    }

    /// Writes the run when it changed since the last write.
    pub fn flush(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if !self.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let json = octo_core::json::to_string(&*self.run.lock());
        if let Err(failure) = state_file::write_atomic(path, json.as_bytes()) {
            self.dirty.store(true, Ordering::SeqCst);
            warn!("cover upgrade state could not be written: {failure}");
        }
    }

    /// Flushes every [`Self::FLUSH_INTERVAL`] until canceled, then once more.
    pub async fn run_flusher(&self, stopping: CancellationToken) {
        if self.path.is_none() {
            return;
        }
        let mut ticks = tokio::time::interval_at(
            tokio::time::Instant::now() + Self::FLUSH_INTERVAL,
            Self::FLUSH_INTERVAL,
        );
        loop {
            tokio::select! {
                _ = stopping.cancelled() => break,
                _ = ticks.tick() => self.flush(),
            }
        }
        self.flush();
    }
}

fn load(path: &Path) -> Option<CoverUpgradeRun> {
    if !path.exists() {
        return None;
    }
    let read = state_file::read_all_text(path)
        .map_err(|failure| failure.to_string())
        .and_then(|text| {
            serde_json::from_str::<Option<CoverUpgradeRun>>(&text).map_err(|failure| failure.to_string())
        });
    let mut run = match read {
        Ok(run) => run?,
        Err(failure) => {
            warn!("cover upgrade state could not be read: {failure}");
            return None;
        }
    };
    // Never resumed by itself: the restart may have been how it was stopped.
    if run.status == CoverUpgradeStatus::Running {
        run.status = CoverUpgradeStatus::Interrupted;
        run.reason = Some("Octo restarted while this run was going.".to_string());
    }
    Some(run)
}

/// One line of `cover-upgrade-journal.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverUpgradeJournalEntry {
    #[serde(rename = "p", default, deserialize_with = "null_as_default")]
    pub path: String,
    #[serde(rename = "k", default, deserialize_with = "null_as_default")]
    pub kind: String,
    #[serde(rename = "h", default)]
    pub hash: Option<String>,
    #[serde(rename = "r", default, deserialize_with = "null_as_default")]
    pub run_id: String,
}

impl CoverUpgradeJournalEntry {
    pub fn new(path: impl Into<String>, kind: &str, hash: Option<String>, run_id: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            kind: kind.to_string(),
            hash,
            run_id: run_id.into(),
        }
    }
}

/// What the last real run replaced, so Undo can put it back: one line per file, and the old
/// pictures themselves in a folder beside it, stored once per distinct picture (an album's
/// tracks share one), named by their hash.
pub struct CoverUpgradeJournal {
    path: Option<PathBuf>,
    backups: Option<PathBuf>,
    _unrooted: Option<UnrootedGuard<'static>>,
    /// Held by every read and write of the journal and its kept pictures.
    lock: Mutex<()>,
    /// Set once a compaction met a line it could not read, so that is said once.
    unreadable_warned: AtomicBool,
    #[cfg(test)]
    pause_hook: Mutex<Option<PauseHook>>,
    #[cfg(test)]
    fail_read: AtomicBool,
}

impl CoverUpgradeJournal {
    pub const EMBEDDED: &'static str = "embedded";
    pub const FOLDER_FILE: &'static str = "file";

    /// `path` None (or blank) records nothing.
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.filter(|path| !is_blank(&path.to_string_lossy()));
        let backups = path
            .as_ref()
            .map(|path| crate::services::config_folder::at(&parent_of(path), "cover-backups"));
        let unrooted = path.as_deref().map(|p| UNROOTED.allow(parent_of(p)));
        Self {
            path,
            backups,
            _unrooted: unrooted,
            lock: Mutex::new(()),
            unreadable_warned: AtomicBool::new(false),
            #[cfg(test)]
            pause_hook: Mutex::new(None),
            #[cfg(test)]
            fail_read: AtomicBool::new(false),
        }
    }

    pub fn has_entries(&self) -> bool {
        self.path
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .is_some_and(|meta| meta.is_file() && meta.len() > 0)
    }

    /// Keeps the picture and records the file. False when the picture could not be kept, and
    /// then the file must not be changed: its undo would be gone.
    pub fn record(&self, path: &str, kind: &str, before: Option<&[u8]>, run_id: &str) -> bool {
        let Some(journal) = &self.path else {
            return true;
        };
        let attempt = || -> io::Result<()> {
            // Held from the kept picture to its line, so a compaction never finds the picture
            // without the line that needs it.
            let _guard = self.lock.lock();
            let mut hash = None;
            if let Some(before) = before.filter(|before| !before.is_empty()) {
                let name = hex::encode(Sha256::digest(before))[..32].to_string();
                let backups = self
                    .backups
                    .as_ref()
                    .expect("a journal with a file has a backups folder");
                let backup = backups.join(&name);
                gated_fs::unrooted_create_dir_all(backups).map_err(GatedFsError::into_io_error)?;
                if !backup.exists() {
                    state_file::write_atomic(&backup, before)?;
                }
                hash = Some(name);
            }
            let line =
                octo_core::json::to_string(&CoverUpgradeJournalEntry::new(path, kind, hash, run_id)) + "\n";
            gated_fs::unrooted_sync(journal, |p| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?
                    .write_all(line.as_bytes())
            })
            .map_err(GatedFsError::into_io_error)
        };
        match attempt() {
            Ok(()) => true,
            Err(failure) => {
                warn!("cover upgrade could not keep the old cover of {path}: {failure}");
                false
            }
        }
    }

    /// Follow a folder the library tidy moved: each entry names where its file is now. Answers
    /// how many entries followed.
    pub fn move_paths(&self, from: &str, to: &str) -> usize {
        self.move_paths_batch(&[(from.to_string(), to.to_string())])
    }

    /// [`Self::move_paths`] for each `(from, to)` in order, so `a` to `b` then `b` to `c` ends at
    /// `c`, with the journal read and rewritten once under one hold of its lock. Answers how many
    /// entries followed, each move counted on its own; a journal that cannot be read follows
    /// nothing.
    pub fn move_paths_batch(&self, moves: &[(String, String)]) -> usize {
        if moves.is_empty() {
            return 0;
        }
        let Some(path) = &self.path else {
            return 0;
        };
        let _guard = self.lock.lock();
        let mut entries = match self.read_locked(path) {
            Ok(Some(read)) => read.entries,
            Ok(None) => return 0,
            Err(failure) => {
                warn!("cover upgrade journal could not follow {}: {failure}", moves[0].0);
                return 0;
            }
        };
        let mut moved = 0;
        for (from, to) in moves {
            for entry in &mut entries {
                if let Some(now) = octo_core::common::PathHelper::moved_path(&entry.path, from, to) {
                    entry.path = now;
                    moved += 1;
                }
            }
        }
        if moved > 0 {
            #[cfg(test)]
            self.paused_at(JournalPause::Move);
            if let Err(failure) = self.rewrite_locked(path, &entries) {
                warn!("cover upgrade journal could not follow {}: {failure}", moves[0].0);
                return 0;
            }
        }
        moved
    }

    /// Rewrites the journal with one entry per file and kind, the oldest, which holds what Undo
    /// ends on, and deletes the kept pictures no entry needs any more. The lock is held from the
    /// read to the write, so an entry recorded or a path a tidy moves meanwhile waits and lands
    /// on the rewritten journal. A journal that cannot be read, holds a line Octo cannot read, or
    /// has nothing to merge is left exactly as it is.
    pub(crate) fn compact(&self) -> Compacted {
        let Some(path) = &self.path else {
            return Compacted::Unchanged;
        };
        let _guard = self.lock.lock();
        let read = match self.read_locked(path) {
            Ok(Some(read)) => read,
            Ok(None) => return Compacted::Unchanged,
            Err(failure) => {
                warn!("cover upgrade journal could not be read to compact it: {failure}");
                return Compacted::Failed;
            }
        };
        #[cfg(test)]
        self.paused_at(JournalPause::Compact);
        if read.unreadable > 0 {
            if !self.unreadable_warned.swap(true, Ordering::SeqCst) {
                warn!(
                    "cover upgrade journal holds {} line(s) Octo cannot read, so it was left as it is",
                    read.unreadable
                );
            }
            return Compacted::Unreadable;
        }
        let mut seen = HashSet::new();
        let kept: Vec<CoverUpgradeJournalEntry> = read
            .entries
            .iter()
            .filter(|entry| seen.insert((entry.path.as_str(), entry.kind.as_str())))
            .cloned()
            .collect();
        if kept.len() == read.entries.len() {
            return Compacted::Unchanged;
        }
        match self.rewrite_locked(path, &kept) {
            Ok(()) => {
                let (from, to) = (read.entries.len(), kept.len());
                debug!("cover upgrade journal compacted from {from} to {to} entries");
                Compacted::Written { from, to }
            }
            Err(failure) => {
                warn!("cover upgrade journal could not be compacted: {failure}");
                Compacted::Failed
            }
        }
    }

    /// The journal's entries, oldest first, for a rewrite; the caller holds the lock. Entries
    /// with no path are left out, as [`Self::read_all`] leaves them out.
    fn read_locked(&self, path: &Path) -> io::Result<Option<JournalLines<CoverUpgradeJournalEntry>>> {
        #[cfg(test)]
        if self.fail_read.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("the test failed this read"));
        }
        let mut read = journal_lines::read::<CoverUpgradeJournalEntry>(path)?;
        if let Some(read) = read.as_mut() {
            read.entries.retain(|entry| !entry.path.is_empty());
        }
        Ok(read)
    }

    /// A test's hook between a read and a write, called with the lock held.
    #[cfg(test)]
    pub(crate) fn pause_with(&self, hook: PauseHook) {
        *self.pause_hook.lock() = Some(hook);
    }

    /// Makes the next read for a rewrite fail, once.
    #[cfg(test)]
    pub(crate) fn fail_the_next_read(&self) {
        self.fail_read.store(true, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn warned_unreadable(&self) -> bool {
        self.unreadable_warned.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn paused_at(&self, at: JournalPause) {
        let hook = self.pause_hook.lock().clone();
        if let Some(hook) = hook {
            hook(at);
        }
    }

    /// Newest first. A run killed mid-line costs that one file's undo.
    pub fn read_all(&self) -> Vec<CoverUpgradeJournalEntry> {
        let Some(path) = self.path.as_ref().filter(|path| path.exists()) else {
            return Vec::new();
        };
        let text = {
            let _guard = self.lock.lock();
            state_file::read_all_text(path)
        };
        let Ok(text) = text else {
            return Vec::new();
        };
        let mut entries: Vec<CoverUpgradeJournalEntry> = state_file::lines(&text)
            .into_iter()
            .filter(|line| !is_blank(line))
            .filter_map(|line| {
                serde_json::from_str::<Option<CoverUpgradeJournalEntry>>(line)
                    .ok()
                    .flatten()
            })
            .filter(|entry| !entry.path.is_empty())
            .collect();
        entries.reverse();
        entries
    }

    pub fn backup(&self, hash: Option<&str>) -> Option<Vec<u8>> {
        let path = self.backups.as_ref()?.join(hash?);
        if path.is_file() {
            std::fs::read(path).ok()
        } else {
            None
        }
    }

    /// Keeps only these entries (oldest first), and the backups they still need. An error is a
    /// file that could not be written or removed.
    pub fn rewrite(&self, oldest_first: &[CoverUpgradeJournalEntry]) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _guard = self.lock.lock();
        self.rewrite_locked(path, oldest_first)
    }

    /// [`Self::rewrite`] with the lock already held.
    fn rewrite_locked(&self, path: &Path, oldest_first: &[CoverUpgradeJournalEntry]) -> io::Result<()> {
        if oldest_first.is_empty() {
            match gated_fs::unrooted_remove_file(path).map_err(GatedFsError::into_io_error) {
                Err(failure) if failure.kind() != io::ErrorKind::NotFound => return Err(failure),
                _ => {}
            }
        } else {
            // Every line ends with a newline, the last one included.
            let text: String = oldest_first
                .iter()
                .map(|entry| octo_core::json::to_string(entry) + "\n")
                .collect();
            state_file::write_atomic(path, text.as_bytes())?;
        }
        let Some(backups) = self.backups.as_ref().filter(|backups| backups.is_dir()) else {
            return Ok(());
        };
        let needed: HashSet<&str> = oldest_first
            .iter()
            .filter_map(|entry| entry.hash.as_deref())
            .collect();
        for file in std::fs::read_dir(backups)? {
            let file = file?;
            if file.file_type()?.is_dir() {
                continue;
            }
            if !needed.contains(file.file_name().to_string_lossy().as_ref()) {
                gated_fs::unrooted_remove_file(file.path()).map_err(GatedFsError::into_io_error)?;
            }
        }
        Ok(())
    }
}

/// The services a run uses. `None` stands for a host without it (as in tests).
#[derive(Clone, Default)]
pub struct CoverUpgradeServices {
    pub library: Option<Arc<dyn ILocalLibraryService>>,
    pub identity: Option<Arc<NavidromeIdentityService>>,
    /// The default client.
    pub http: Option<reqwest::Client>,
    /// The music folder's one-writer gate: a run that writes holds it whole, and a single
    /// album's cover takes a share for each file.
    pub write_gate: Option<LibraryWriteGate>,
}

/// One song as a run reads it.
#[derive(Debug, Clone)]
struct SongFile {
    path: String,
    artist: String,
    album: Option<String>,
    title: Option<String>,
    release_id: Option<String>,
    release_group_id: Option<String>,
    side: i32,
    barcode: Option<String>,
    looks: Option<u64>,
}

/// Why a folder's work stopped short of an answer.
enum FolderError {
    /// A failure, recorded on the run for that item.
    Failed(String),
    /// A gated filesystem error that triggers a check holding no write lock.
    Gated { path: String, err: GatedFsError },
    /// Shutdown cut a lookup short.
    Stopped,
}

enum FolderWriteError {
    Gated(GatedFsError),
    Other(String),
}

struct CoverJobGate {
    gate: Arc<PlacementGate>,
    targets: TargetSet,
    passes: Option<PassSet>,
    cancel: GateCancel,
    wired: bool,
}

enum CoverGateStep {
    Retry,
    HealthyError(String),
    Stopped,
}

/// The shutdown cut a run short mid-lookup: the loop ends with the run left as it was.
#[derive(Debug)]
struct StoppedByShutdown;

impl std::fmt::Display for StoppedByShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The operation was canceled.")
    }
}

impl std::error::Error for StoppedByShutdown {}

/// One album's songs as its files tell it, for replacing a cover someone said was wrong.
#[derive(Debug, Clone)]
pub struct AlbumOnDisk {
    /// What the album's rejected covers are kept under: its album artist and album, or the
    /// song's own path when it names no album.
    pub key: String,
    pub paths: Vec<String>,
    pub query: AlbumCoverQuery,
    /// The picture the album shows now, when it shows one.
    pub shown: Option<Vec<u8>>,
    pub(crate) folder_cover: Option<String>,
}

/// A picture and where it came from, for [`CoverUpgradeWorker::put_album_cover`].
struct FoundCoverBytes {
    bytes: Vec<u8>,
    source: String,
}

/// What replacing one album's cover did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumCoverReplaced {
    pub source: String,
    pub files: usize,
    pub folder_cover: bool,
}

/// The error a run reports when the host has no library service.
const NO_LIBRARY_SERVICE: &str =
    "No service for type 'Octo.Services.Local.ILocalLibraryService' has been registered.";

/// Goes through a library's songs and gives each album the largest cover any source has for
/// it, to embed in all of its songs.
///
/// Three steps: a scan reads the songs only and lists every album whose cover is smaller than
/// asked; the owner picks all of them or some; a preview of the picked ones looks them up, and an
/// upgrade writes. One folder at a time, its songs grouped by album. An album is changed only
/// when the cover found is clearly larger than the one its songs carry, and only the front cover
/// is replaced; other pictures stay. A real run keeps every replaced picture first, so Undo can
/// put it all back. cover.jpg and folder.jpg beside an album are what Navidrome shows before the
/// art inside the files, so they are upgraded too when asked (JPEG only; a PNG or WebP one is
/// left and reported).
pub struct CoverUpgradeWorker {
    store: Arc<CoverUpgradeStore>,
    journal: Arc<CoverUpgradeJournal>,
    finder: Arc<dyn IAlbumCoverFinder>,
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
    services: CoverUpgradeServices,
    cancel: AtomicBool,
    cancel_token: Mutex<CancellationToken>,
    pending: AtomicBool,
    sender: mpsc::Sender<CoverUpgradeRequest>,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's inbox, received at the loop's top holding nothing"
    )]
    receiver: tokio::sync::Mutex<mpsc::Receiver<CoverUpgradeRequest>>,
    /// Told of each file a cover is written into, for the song its path names.
    edit_written: OnceLock<Arc<EditWritten>>,
}

impl CoverUpgradeWorker {
    /// A found cover must be this much larger to be worth a rewrite.
    pub const MINIMUM_GAIN: f64 = 1.2;

    /// What counts as a soft cover unless the dashboard says otherwise: under the catalog's
    /// own 1000 px.
    pub const DEFAULT_SMALLER_THAN: i32 = 1000;

    /// What the dashboard calls a run that writes when another job has to wait for it.
    pub const JOB_NAME: &'static str = "The cover upgrade";

    /// Albums a scan reads at once.
    pub const SCAN_PARALLELISM: usize = 6;

    /// Albums looked up at once. Apple's searches wait their turn inside the iTunes lookup
    /// (about 20 a minute), so this only overlaps the downloads and the other sources.
    pub const LOOKUP_PARALLELISM: usize = 4;

    /// The side of a dashboard tile's picture: sharp at twice the tile's size.
    pub const THUMB_SIDE: u32 = 320;

    pub const AUDIO_EXTENSIONS: [&'static str; 22] = octo_core::common::layout::AUDIO_EXTENSIONS;

    pub fn new(
        store: Arc<CoverUpgradeStore>,
        journal: Arc<CoverUpgradeJournal>,
        finder: Arc<dyn IAlbumCoverFinder>,
        settings: Arc<SettingsStore>,
        services: CoverUpgradeServices,
    ) -> Self {
        let music_folder = match &services.identity {
            Some(identity) => MusicFolder::with_identity(&settings, (**identity).clone()),
            None => MusicFolder::new(&settings),
        };
        // Capacity 1, and a request past it is dropped (`DropWrite`): `pending` keeps a second
        // one from ever being written while one waits.
        #[allow(
            clippy::disallowed_methods,
            reason = "a worker's inbox, received at the loop's top holding nothing"
        )]
        let (sender, receiver) = mpsc::channel(1);
        Self {
            store,
            journal,
            finder,
            settings,
            music_folder,
            services,
            cancel: AtomicBool::new(false),
            cancel_token: Mutex::new(CancellationToken::new()),
            pending: AtomicBool::new(false),
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            edit_written: OnceLock::new(),
        }
    }

    /// Uses `music_folder` as Octo's shared music root.
    pub fn with_music_folder(mut self, music_folder: MusicFolder) -> Self {
        self.music_folder = music_folder;
        self
    }

    /// Notes every file a cover is written into in `written`. Once only.
    pub fn use_edit_written(&self, written: Arc<EditWritten>) {
        let _ = self.edit_written.set(written);
    }

    pub fn current(&self) -> CoverUpgradeRun {
        self.store.current()
    }

    pub fn store(&self) -> &Arc<CoverUpgradeStore> {
        &self.store
    }

    pub fn can_undo(&self) -> bool {
        self.journal.has_entries()
    }

    pub fn is_busy(&self) -> bool {
        self.store.read(|run| run.status == CoverUpgradeStatus::Running)
            || self.pending.load(Ordering::SeqCst)
    }

    /// False when a run is going or waiting to start (the controller's 409).
    pub fn try_enqueue(&self, request: CoverUpgradeRequest) -> bool {
        if self.store.read(|run| run.status == CoverUpgradeStatus::Running)
            || self
                .pending
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return false;
        }
        if self.sender.try_send(request).is_ok() {
            return true;
        }
        self.pending.store(false, Ordering::SeqCst);
        false
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.cancel_token.lock().cancel();
    }

    fn gate_parts(&self) -> (GateParts, bool) {
        if let Some(parts) = self
            .services
            .write_gate
            .as_ref()
            .and_then(LibraryWriteGate::gate_parts)
        {
            return (parts, true);
        }
        let locks = self
            .services
            .write_gate
            .as_ref()
            .map(|gate| Locks::with_write_lock(gate.gated_lock()))
            .unwrap_or_default();
        let parts = PlacementGate::standalone_parts(
            Arc::clone(&self.settings),
            self.music_folder.clone(),
            locks,
            CancellationToken::new(),
        );
        (parts, false)
    }

    fn job_cancel(&self, stopping: &CancellationToken) -> GateCancel {
        let run_cancel = self.cancel_token.lock().clone();
        GateCancel::none()
            .with_run(stopping.clone())
            .with_wait_stop(run_cancel)
    }

    /// Acquires initial `MusicRoot` passes holding no write lock before calling `begin_job`.
    async fn acquire_job_passes(
        &self,
        unlocked: &mut Unlocked,
        gate: &Arc<PlacementGate>,
        wired: bool,
        cancel: &GateCancel,
    ) -> Result<Option<PassSet>, ()> {
        let targets = TargetSet::music_root();
        if wired {
            match gate.point_one(unlocked, targets, cancel).await {
                PointOneOutcome::Pass(pass) => Ok(Some(pass.into_passes())),
                PointOneOutcome::Closed(wait) => {
                    self.store.update(|run| run.reason = Some(wait.line.clone()));
                    let park = Park::new(wait.target, wait.ticket);
                    let aborted = gate.wait_park(unlocked, &park, cancel).await.is_err();
                    drop(park);
                    if aborted {
                        return Err(());
                    }
                    match gate.await_free(unlocked, targets, cancel).await {
                        Ok(passes) => Ok(Some(passes)),
                        Err(_) => Err(()),
                    }
                }
                PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => Err(()),
            }
        } else {
            match gate.point_one(unlocked, targets, cancel).await {
                PointOneOutcome::Pass(pass) => Ok(Some(pass.into_passes())),
                PointOneOutcome::Closed(_) => Ok(None),
                PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => Err(()),
            }
        }
    }

    /// Pauses `job` (when held), checks `job_gate.targets` holding nothing, parks on `Wait`, and
    /// resumes `job` with fresh passes.
    async fn recover_job_gate(
        &self,
        job: Option<&mut LibraryJob<'_>>,
        job_gate: &mut CoverJobGate,
        err: GatedFsError,
    ) -> CoverGateStep {
        let is_stale_or_needs = match &err {
            GatedFsError::Stale(target) | GatedFsError::NeedsGate(target) => {
                job_gate.targets.insert(*target);
                true
            }
            _ => false,
        };
        let Some(job) = job else {
            return CoverGateStep::HealthyError(err.to_string());
        };
        let mut paused = job.pause_for_check();
        match job_gate
            .gate
            .point_one(paused.unlocked(), job_gate.targets, &job_gate.cancel)
            .await
        {
            PointOneOutcome::Pass(pass) => {
                let fresh = pass.into_passes();
                paused.resume().await;
                job_gate.passes = Some(fresh);
                if is_stale_or_needs {
                    CoverGateStep::Retry
                } else {
                    CoverGateStep::HealthyError(err.to_string())
                }
            }
            PointOneOutcome::Closed(wait) => {
                if !job_gate.wired {
                    paused.resume().await;
                    return CoverGateStep::HealthyError(err.to_string());
                }
                self.store.update(|run| run.reason = Some(wait.line.clone()));
                let park = Park::new(wait.target, wait.ticket);
                let aborted = job_gate
                    .gate
                    .wait_park(paused.unlocked(), &park, &job_gate.cancel)
                    .await
                    .is_err();
                drop(park);
                if aborted {
                    return CoverGateStep::Stopped;
                }
                match job_gate
                    .gate
                    .await_free(paused.unlocked(), job_gate.targets, &job_gate.cancel)
                    .await
                {
                    Ok(fresh) => {
                        paused.resume().await;
                        job_gate.passes = Some(fresh);
                        self.store.update(|run| run.reason = None);
                        CoverGateStep::Retry
                    }
                    Err(_) => CoverGateStep::Stopped,
                }
            }
            PointOneOutcome::Cancelled | PointOneOutcome::TakenBack => CoverGateStep::Stopped,
        }
    }

    /// The worker's loop: one request at a time until `stopping`. The journal is compacted
    /// first, and again after each upgrade.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let mut queue = self.receiver.lock().await;
        self.compact_journal().await;
        loop {
            #[allow(
                clippy::disallowed_methods,
                reason = "a worker's inbox, received at the loop's top holding nothing"
            )]
            let request = tokio::select! {
                request = queue.recv() => request,
                () = stopping.cancelled() => break,
            };
            let Some(request) = request else {
                break;
            };
            self.cancel.store(false, Ordering::SeqCst);
            *self.cancel_token.lock() = CancellationToken::new();
            let writes = request.undo || request.mode == CoverUpgradeMode::Apply;
            let (gate_parts, wired) = self.gate_parts();
            let cancel = self.job_cancel(&stopping);
            let gate_for_root = Arc::clone(&gate_parts.gate);
            let gate_for_body = &gate_parts.gate;
            let this = &*self;
            let stopping_ref = &stopping;
            let request_ref = &request;
            let stop = gate_for_root
                .run_root(|mut unlocked| async move {
                    if let Some(library) = &this.services.library {
                        library.await_loaded(&mut unlocked).await;
                    }
                    let passes = if writes {
                        match this
                            .acquire_job_passes(&mut unlocked, gate_for_body, wired, &cancel)
                            .await
                        {
                            Ok(passes) => passes,
                            Err(()) => {
                                this.stopped(stopping_ref);
                                return stopping_ref.is_cancelled();
                            }
                        }
                    } else {
                        None
                    };
                    let mut job = match &this.services.write_gate {
                        Some(gate) if writes => match gate.begin_job(&mut unlocked, Self::JOB_NAME).await {
                            Ok(job) => Some(job),
                            Err(holder) => {
                                let busy = LibraryWriteGate::busy_message(&holder);
                                warn!("Cover upgrade did not start: {busy}");
                                this.store.update(|run| run.reason = Some(busy));
                                return false;
                            }
                        },
                        _ => None,
                    };
                    let mut job_gate = CoverJobGate {
                        gate: Arc::clone(gate_for_body),
                        targets: TargetSet::music_root(),
                        passes,
                        cancel,
                        wired,
                    };
                    let result = if request_ref.undo {
                        this.undo(stopping_ref, job.as_mut(), &mut job_gate).await
                    } else {
                        this.run_request(request_ref, stopping_ref, job.as_mut(), &mut job_gate)
                            .await
                    };
                    match result {
                        Ok(()) => false,
                        Err(failure) if failure.is::<StoppedByShutdown>() && stopping_ref.is_cancelled() => {
                            true
                        }
                        Err(failure) => {
                            error!("Cover upgrade failed: {failure:#}");
                            this.store.update(|run| {
                                run.status = CoverUpgradeStatus::Failed;
                                run.reason = Some(failure.to_string());
                                run.finished_utc = Some(Utc::now());
                            });
                            false
                        }
                    }
                })
                .await;
            if !request.undo && request.mode == CoverUpgradeMode::Apply {
                self.compact_journal().await;
            }
            self.pending.store(false, Ordering::SeqCst);
            if stop {
                break;
            }
        }
        Ok(())
    }

    /// One entry per file and kind in the journal, on the blocking pool.
    async fn compact_journal(&self) {
        let journal = self.journal.clone();
        if let Err(panic) = tokio::task::spawn_blocking(move || journal.compact()).await {
            warn!("cover upgrade journal compaction stopped: {panic}");
        }
    }

    /// One scan, preview or upgrade.
    async fn run_request(
        &self,
        request: &CoverUpgradeRequest,
        stopping: &CancellationToken,
        job: Option<&mut LibraryJob<'_>>,
        job_gate: &mut CoverJobGate,
    ) -> anyhow::Result<()> {
        let previous = self.store.current();
        let selected: Option<Vec<String>> = request.albums.as_ref().map(|albums| {
            let mut seen = HashSet::new();
            albums
                .iter()
                .filter(|id| seen.insert(id.as_str()))
                .cloned()
                .collect()
        });
        let resuming = previous.can_resume()
            && previous.scope == request.scope
            && previous.mode == request.mode
            && previous.folder_covers == request.folder_covers
            && previous.smaller_than == request.smaller_than
            && previous.selected.as_deref().unwrap_or_default() == selected.as_deref().unwrap_or_default()
            && previous.selected.is_none() == selected.is_none();
        if resuming {
            self.store.update(|run| {
                run.status = CoverUpgradeStatus::Running;
                run.reason = None;
                run.forget_unfinished_batch();
            });
        } else {
            // Running from the first moment, with nothing listed yet: listing the songs and
            // asking Navidrome about them takes seconds, and a dashboard that looked in that
            // time saw the last run and never noticed this one start.
            self.store.replace(CoverUpgradeRun {
                run_id: new_run_id(),
                status: CoverUpgradeStatus::Running,
                scope: request.scope,
                mode: request.mode,
                folder_covers: request.folder_covers,
                smaller_than: request.smaller_than,
                selected: selected.clone(),
                full_size: self.settings.current().metadata.embed_full_size_covers,
                started_utc: Some(Utc::now()),
                reason: Some("Listing your songs.".to_string()),
                ..CoverUpgradeRun::default()
            });
            let queue = match &selected {
                None => self.enumerate(request.scope).await?,
                Some(selected) => Self::queue_of(&previous, selected),
            };
            if request.mode != CoverUpgradeMode::Apply {
                self.store.clear_found_thumbs();
            }
            self.store.update(|run| {
                run.reason = None;
                run.total = count(queue.len());
                run.songs_total = count(
                    queue
                        .iter()
                        .map(|item| item.files.as_ref().map_or(0, Vec::len))
                        .sum(),
                );
                run.albums_total = count(match &selected {
                    Some(selected) => selected.len(),
                    None => queue
                        .iter()
                        .filter(|item| item.navidrome_album_id.is_some())
                        .count(),
                });
                run.queue = queue;
            });
        }
        let current = self.store.current();
        info!(
            "Cover upgrade {:?}: {} folder(s) from {}, scope {:?}, {}",
            current.mode,
            current.total,
            current.cursor,
            current.scope,
            match &current.selected {
                None => "every album".to_string(),
                Some(selected) => format!("{} picked album(s)", selected.len()),
            }
        );

        // Picked albums are matched in bulk (barcodes, then Apple 20 to 40 at a time) WHILE the
        // lookups run: each album waits only for its own batch, so the run takes about as long
        // as finding the barcodes, not that plus everything after it.
        let queries: Option<Vec<AlbumCoverQuery>> = match &current.selected {
            Some(picks) if current.mode != CoverUpgradeMode::Scan && !picks.is_empty() => {
                let picked: HashSet<&str> = picks.iter().map(String::as_str).collect();
                Some(
                    previous
                        .preview
                        .iter()
                        .filter(|row| {
                            picked.contains(row.id.as_str()) && !is_null_or_white_space(row.album.as_deref())
                        })
                        .map(|row| AlbumCoverQuery {
                            barcode: row.barcode.clone(),
                            ..AlbumCoverQuery::new(row.artist.clone(), row.album.clone(), None)
                        })
                        .collect(),
                )
            }
            _ => None,
        };
        let Some(queries) = queries else {
            return self.look_up_albums(&current, stopping, job, job_gate).await;
        };

        let report = |text: String| self.store.update(|run| run.reason = Some(text));
        let priming = async {
            if let Err(failure) = self.finder.prime(&queries, Some(&report)).await {
                info!("Cover upgrade could not match albums in bulk, so each is searched: {failure}");
            }
            self.store.update(|run| run.reason = None);
        };
        let lookups = self.look_up_albums(&current, stopping, job, job_gate);
        tokio::pin!(priming, lookups);
        let mut primed = false;
        let result = loop {
            tokio::select! {
                result = &mut lookups => break result,
                () = &mut priming, if !primed => primed = true,
            }
        };
        if !primed {
            // Stopped part way: its `finally` still clears what it was saying.
            self.store.update(|run| run.reason = None);
        }
        result
    }

    async fn look_up_albums(
        &self,
        current: &CoverUpgradeRun,
        stopping: &CancellationToken,
        mut job: Option<&mut LibraryJob<'_>>,
        job_gate: &mut CoverJobGate,
    ) -> anyhow::Result<()> {
        // Over a network mount waiting is most of each read, and most of each lookup is waiting
        // on a server, so several albums are worked on at once.
        let parallel = if current.mode == CoverUpgradeMode::Scan {
            Self::SCAN_PARALLELISM
        } else {
            Self::LOOKUP_PARALLELISM
        };
        let mut index = current.cursor.max(0) as usize;
        while index < current.queue.len() {
            if self.stopped(stopping) {
                return Ok(());
            }

            let batch = &current.queue[index..(index + parallel).min(current.queue.len())];
            // The batch a stop left part way keeps what it finished; any other starts afresh.
            let at = count(index);
            self.store.update(|run| {
                if run.batch.as_ref().is_none_or(|batch| batch.cursor != at) {
                    run.batch = Some(CoverUpgradeBatch {
                        cursor: at,
                        ..CoverUpgradeBatch::default()
                    });
                }
            });
            loop {
                let batch_passes: Vec<Option<PassSet>> = batch
                    .iter()
                    .map(|_| job_gate.passes.as_ref().map(PassSet::for_child))
                    .collect();
                let looked = futures::future::join_all(batch.iter().zip(batch_passes).map(
                    |(item, passes)| async move {
                        match self
                            .process_folder(item, current, stopping, passes.as_ref())
                            .await
                        {
                            Ok(looked) => Ok(looked),
                            Err(FolderError::Failed(message)) if !stopping.is_cancelled() => {
                                self.store.update(|run| {
                                    run.failed += 1;
                                    run.errors.push(format!("{}: {message}", item.folder));
                                });
                                Ok(false)
                            }
                            Err(FolderError::Gated { path, err }) if !stopping.is_cancelled() => {
                                Err(FolderError::Gated { path, err })
                            }
                            Err(_) => Err(FolderError::Stopped),
                        }
                    },
                ))
                .await;
                if looked.iter().any(|res| matches!(res, Err(FolderError::Stopped))) {
                    return Err(StoppedByShutdown.into());
                }
                let gated_err = looked.into_iter().find_map(|res| match res {
                    Err(FolderError::Gated { path, err }) => Some((path, err)),
                    _ => None,
                });
                let Some((failed_path, err)) = gated_err else {
                    break;
                };
                match self.recover_job_gate(job.as_deref_mut(), job_gate, err).await {
                    CoverGateStep::Retry => continue,
                    CoverGateStep::HealthyError(message) => {
                        self.store.update(|run| {
                            run.failed += 1;
                            run.errors.push(format!("{failed_path}: {message}"));
                        });
                        break;
                    }
                    CoverGateStep::Stopped => {
                        self.stopped(stopping);
                        return Ok(());
                    }
                }
            }
            // Stopped part way through: this batch is not done, so it runs again on a resume.
            // It used to count as done, and a resume skipped the rest of a half-read folder
            // (which in a flat library was the whole library).
            if stopping.is_cancelled() || self.cancel.load(Ordering::SeqCst) {
                index += parallel;
                continue;
            }
            let reached = index + batch.len();
            self.store.update(|run| {
                run.cursor = count(reached);
                run.batch = None;
                run.processed += count(batch.len());
                run.last_folder = batch.last().map(|item| item.folder.clone());
            });
            index += parallel;
        }

        // A stop during the last batch ends the loop too; that batch did not finish.
        if self.stopped(stopping) {
            return Ok(());
        }
        self.store.update(|run| {
            run.status = CoverUpgradeStatus::Completed;
            run.finished_utc = Some(Utc::now());
        });
        let done = self.store.current();
        info!(
            "Cover upgrade {:?} finished: {} soft, {} larger, {} song(s), {} kept, {} failed",
            done.mode, done.soft, done.upgraded, done.files, done.kept, done.failed
        );
        if !done.dry_run() && done.files > 0 {
            self.rescan().await;
        }
        Ok(())
    }

    /// Records a shutdown or a stop from the dashboard. True when the run must end.
    fn stopped(&self, stopping: &CancellationToken) -> bool {
        if stopping.is_cancelled() {
            self.store
                .update(|run| run.status = CoverUpgradeStatus::Interrupted);
            return true;
        }
        if !self.cancel.load(Ordering::SeqCst) {
            return false;
        }
        self.store.update(|run| {
            run.status = CoverUpgradeStatus::Cancelled;
            run.reason = Some("Stopped from the dashboard.".to_string());
            run.finished_utc = Some(Utc::now());
        });
        true
    }

    fn halted(&self, stopping: &CancellationToken) -> bool {
        stopping.is_cancelled() || self.cancel.load(Ordering::SeqCst)
    }

    /// The songs behind the picked albums, from the list they were picked from. Only those
    /// songs are read again: in a flat library every album shares one folder of thousands of
    /// songs, and reading the folder to find three albums took as long as the scan.
    fn queue_of(previous: &CoverUpgradeRun, ids: &[String]) -> Vec<CoverUpgradeItem> {
        let picked: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut files: HashMap<&str, Option<&Vec<String>>> = HashMap::new();
        for item in &previous.queue {
            files.entry(item.folder.as_str()).or_insert(item.files.as_ref());
        }
        let mut groups: Vec<(&str, Vec<&CoverUpgradeChange>)> = Vec::new();
        for row in previous
            .preview
            .iter()
            .filter(|row| picked.contains(row.id.as_str()))
        {
            match groups.iter_mut().find(|(folder, _)| *folder == row.folder) {
                Some((_, rows)) => rows.push(row),
                None => groups.push((row.folder.as_str(), vec![row])),
            }
        }
        groups.sort_by(|(a, _), (b, _)| compare_ordinal(a, b));
        let has_paths = |row: &&CoverUpgradeChange| row.paths.as_ref().is_some_and(|paths| !paths.is_empty());
        groups
            .into_iter()
            .flat_map(|(folder, rows)| {
                if rows
                    .iter()
                    .all(|row| row.navidrome_album_id.is_some() && has_paths(row))
                {
                    // Navidrome albums stay one item each, so they keep their ids.
                    rows.iter()
                        .map(|row| {
                            CoverUpgradeItem::new(folder, row.paths.clone(), row.navidrome_album_id.clone())
                        })
                        .collect::<Vec<_>>()
                } else {
                    let files = if rows.iter().all(has_paths) {
                        let mut seen = HashSet::new();
                        Some(
                            rows.iter()
                                .flat_map(|row| row.paths.iter().flatten())
                                .filter(|path| seen.insert(path.as_str()))
                                .cloned()
                                .collect(),
                        )
                    } else {
                        files.get(folder).copied().flatten().cloned()
                    };
                    vec![CoverUpgradeItem::new(folder, files, None)]
                }
            })
            .collect()
    }

    /// A stable id for one album in one folder, so a pick survives from one run to the next.
    pub fn album_id(folder: &str, album_key: &str) -> String {
        hex::encode(Sha256::digest(format!("{folder}\u{0}{album_key}").as_bytes()))[..16].to_string()
    }

    /// A small copy of the cover a preview found for an album on the list.
    pub fn found_thumbnail(&self, id: &str) -> Option<Vec<u8>> {
        self.store.found_thumb(id)
    }

    /// A small copy of the cover an album on the list has now, for the dashboard. Reads files:
    /// call it from blocking code.
    pub fn thumbnail(&self, id: &str) -> Option<Vec<u8>> {
        let row = self
            .store
            .read(|run| run.preview.iter().find(|row| row.id == id).cloned())?;
        let path = row
            .first_file
            .as_deref()
            .filter(|path| Path::new(path).is_file())?;
        let file = open_tags(path).ok()?;
        let mut bytes = front_of(&file.pictures()).map(|picture| picture.data);
        if bytes.as_ref().is_none_or(Vec::is_empty)
            && let Ok(Some((folder_file, _))) = self.folder_cover(&row.folder, true)
        {
            bytes = std::fs::read(folder_file).ok();
        }
        bytes
            .filter(|bytes| !bytes.is_empty())
            .map(|bytes| cover_image::to_jpeg(&cover_image::fit_within(&bytes, Self::THUMB_SIDE)))
    }

    /// True when it asked the sources anything, so the run should pause after it.
    async fn process_folder(
        &self,
        item: &CoverUpgradeItem,
        run: &CoverUpgradeRun,
        stopping: &CancellationToken,
        passes: Option<&PassSet>,
    ) -> Result<bool, FolderError> {
        if !Path::new(&item.folder).is_dir() {
            return Ok(false);
        }
        let paths: Vec<String> = match &item.files {
            Some(files) => files.clone(),
            None => audio_files_in(Path::new(&item.folder))
                .map_err(|failure| FolderError::Failed(failure.to_string()))?,
        };
        let mut songs: Vec<SongFile> = Vec::new();
        // A Navidrome album is known to be one album, so a scan or a lookup needs only one of
        // its songs read; a replace reads every song, since each one gets its own cover.
        let one_will_do = item.navidrome_album_id.is_some() && run.mode != CoverUpgradeMode::Apply;
        for path in &paths {
            if self.halted(stopping) {
                return Ok(false);
            }
            let song = if Path::new(path).is_file() {
                let path = path.clone();
                tokio::task::spawn_blocking(move || read_song(&path))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let read_one = song.is_some();
            if let Some(song) = song {
                songs.push(song);
            }
            self.store.update(|r| r.count_songs_read(1));
            if one_will_do && read_one {
                let at = paths.iter().position(|p| p == path).unwrap_or_default();
                let left = paths.len() - at - 1;
                if left > 0 {
                    self.store.update(|r| r.count_songs_read(count(left)));
                }
                break;
            }
        }

        let mut looked = false;
        let picked: Option<HashSet<&str>> = run
            .selected
            .as_ref()
            .map(|selected| selected.iter().map(String::as_str).collect());
        // An album without a name is matched song by song, as a single.
        let mut albums: Vec<(String, Vec<&SongFile>)> = Vec::new();
        for song in &songs {
            let key = match (&item.navidrome_album_id, song.album.as_deref()) {
                (Some(album), _) => format!("nd:{album}"),
                (None, album) if is_null_or_white_space(album) => format!("\u{1}{}", song.path),
                (None, album) => format!(
                    "{}|{}",
                    SongIdentity::key(&song.artist),
                    SongIdentity::key(album.unwrap_or_default())
                ),
            };
            match albums.iter_mut().find(|(known, _)| *known == key) {
                Some((_, members)) => members.push(song),
                None => albums.push((key, vec![song])),
            }
        }
        for (key, album) in &albums {
            if self.halted(stopping) {
                break;
            }
            let id = Self::album_id(&item.folder, key);
            // Gone through before a stop in this batch: counted, listed and written already.
            if self.store.read(|r| r.finished(&id)) {
                continue;
            }
            let in_total = match &picked {
                Some(picked) => picked.contains(id.as_str()),
                None => item.navidrome_album_id.is_some(),
            };
            self.store.update(|r| r.count_album_done(&id, in_total));
            // Every path of the album, read or not, so a later run and a replace see them all.
            let album_paths: Vec<String> = if item.navidrome_album_id.is_some() {
                paths.clone()
            } else {
                album.iter().map(|song| song.path.clone()).collect()
            };
            if picked
                .as_ref()
                .is_some_and(|picked| !picked.contains(id.as_str()))
            {
                continue;
            }
            let first = album[0];
            let have = album.iter().map(|song| song.side).min().unwrap_or_default();
            let holds_only = if item.navidrome_album_id.is_some() {
                folder_holds_only(&item.folder, &album_paths)
            } else {
                album.len() == songs.len()
            };
            let folder_cover = if run.folder_covers && holds_only {
                self.folder_cover(&item.folder, false)
                    .map_err(|failure| FolderError::Failed(failure.to_string()))?
            } else {
                None
            };
            let shown = have.min(folder_cover.as_ref().map_or(have, |(_, side)| *side));
            let barcode = album
                .iter()
                .find_map(|song| song.barcode.clone().filter(|code| !code.is_empty()));

            // A picked album is looked up whatever its size: it was picked.
            if picked.is_none() && shown >= run.smaller_than {
                self.store.update(|r| {
                    r.kept += 1;
                    r.finish(&id);
                });
                continue;
            }

            if run.mode == CoverUpgradeMode::Scan {
                let soft = CoverUpgradeChange {
                    id: id.clone(),
                    folder: item.folder.clone(),
                    artist: first.artist.clone(),
                    album: first.album.clone(),
                    from_side: shown,
                    to_side: 0,
                    source: None,
                    files: count(album_paths.len()),
                    folder_cover: folder_cover.is_some(),
                    result: "soft".into(),
                    first_file: Some(first.path.clone()),
                    paths: Some(album_paths),
                    navidrome_album_id: item.navidrome_album_id.clone(),
                    barcode,
                    looks_same: None,
                };
                self.store.update(|r| {
                    if add_row(r, soft) {
                        r.soft += 1;
                    }
                    r.finish(&id);
                });
                continue;
            }

            looked = true;

            let query = AlbumCoverQuery {
                artist: first.artist.clone(),
                album: first.album.clone(),
                title: first.title.clone(),
                music_brainz_release_id: album
                    .iter()
                    .find_map(|song| song.release_id.clone().filter(|id| !id.is_empty())),
                music_brainz_release_group_id: album
                    .iter()
                    .find_map(|song| song.release_group_id.clone().filter(|id| !id.is_empty())),
                barcode: barcode.clone(),
            };
            // A preview only needs to know what was found; a replace needs the picture itself.
            let lookup = async {
                if run.dry_run() {
                    self.finder.preview(&query).await
                } else {
                    self.finder.find(&query).await
                }
            };
            let found = tokio::select! {
                found = lookup => found,
                () = stopping.cancelled() => return Err(FolderError::Stopped),
            };

            let gains = |side: i32, found_side: i32| {
                f64::from(found_side) >= f64::from(side) * Self::MINIMUM_GAIN && found_side > side
            };
            let upgrade_files: Vec<&SongFile> = match &found {
                Some(found) => album
                    .iter()
                    .copied()
                    .filter(|song| gains(song.side, found.side))
                    .collect(),
                None => Vec::new(),
            };
            let mut upgrade_folder = match (&found, &folder_cover) {
                (Some(found), Some((_, side))) => gains(*side, found.side),
                _ => false,
            };
            let found = match found {
                Some(found) if !upgrade_files.is_empty() || upgrade_folder => found,
                other => {
                    // On a picked list, an album that stays as it is still says so.
                    let none = CoverUpgradeChange {
                        id: id.clone(),
                        folder: item.folder.clone(),
                        artist: first.artist.clone(),
                        album: first.album.clone(),
                        from_side: shown,
                        to_side: other.as_ref().map_or(0, |found| found.side),
                        source: other.map(|found| found.source),
                        files: 0,
                        folder_cover: false,
                        result: "none".into(),
                        first_file: Some(first.path.clone()),
                        paths: Some(album_paths),
                        navidrome_album_id: item.navidrome_album_id.clone(),
                        barcode: None,
                        looks_same: None,
                    };
                    self.store.update(|r| {
                        r.kept += 1;
                        if picked.is_some() {
                            add_row(r, none);
                        }
                        r.finish(&id);
                    });
                    continue;
                }
            };

            self.store.save_found_thumb(
                &id,
                cover_image::to_jpeg(&cover_image::fit_within(&found.bytes, Self::THUMB_SIDE)),
            );

            // The same artwork, only sharper? Checked against the cover the album has now, so a
            // name match that found another edition, a clean version or another album entirely
            // is flagged rather than written. Unknown when the album has no cover to compare.
            let looks_now = album.iter().find_map(|song| song.looks).or_else(|| {
                folder_cover
                    .as_ref()
                    .and_then(|(own, _)| cover_image::looks_hash(std::fs::read(own).ok().as_deref()))
            });
            let looks_same = match (looks_now, cover_image::looks_hash(Some(&found.bytes))) {
                (Some(now), Some(then)) => Some(cover_image::look_alike(now, then)),
                _ => None,
            };
            if looks_same == Some(false) && picked.is_none() && !run.dry_run() {
                // Nobody picked this album, so a different picture is not written on a guess.
                self.store.update(|r| {
                    r.kept += 1;
                    r.finish(&id);
                });
                continue;
            }

            let mut written = 0;
            if !run.dry_run() {
                let embed = if run.full_size {
                    found.bytes.clone()
                } else {
                    cover_image::fit_within(&found.bytes, MetadataSettings::EMBEDDED_COVER_SIDE as u32)
                };
                let embed = Arc::new(embed);
                for song in &upgrade_files {
                    if stopping.is_cancelled() {
                        break;
                    }
                    if self
                        .write_embedded(passes, &song.path, embed.clone(), &run.run_id)
                        .await
                    {
                        written += 1;
                    }
                }
                if upgrade_folder && let Some((path, _)) = &folder_cover {
                    match self
                        .try_write_folder_cover(passes, path, &found.bytes, &run.run_id)
                        .await
                    {
                        Ok(written_folder) => {
                            if !written_folder {
                                upgrade_folder = false;
                            }
                        }
                        Err(FolderWriteError::Gated(err)) => {
                            return Err(FolderError::Gated {
                                path: path.clone(),
                                err,
                            });
                        }
                        Err(FolderWriteError::Other(message)) => {
                            let _ = self.recorded(path, Err(message));
                            upgrade_folder = false;
                        }
                    }
                }
            } else {
                written = if item.navidrome_album_id.is_some() {
                    album_paths.len()
                } else {
                    upgrade_files.len()
                };
            }

            let change = CoverUpgradeChange {
                id: id.clone(),
                folder: item.folder.clone(),
                artist: first.artist.clone(),
                album: first.album.clone(),
                from_side: shown,
                to_side: found.side,
                source: Some(found.source.clone()),
                files: count(if run.dry_run() { album_paths.len() } else { written }),
                folder_cover: upgrade_folder,
                result: if run.dry_run() { "found" } else { "upgraded" }.into(),
                first_file: Some(first.path.clone()),
                paths: Some(album_paths),
                navidrome_album_id: item.navidrome_album_id.clone(),
                barcode,
                looks_same,
            };
            self.store.update(|r| {
                if add_row(r, change) {
                    r.upgraded += 1;
                }
                r.files += count(written);
                r.finish(&id);
            });
        }
        Ok(looked)
    }
}

impl CoverUpgradeWorker {
    /// Replaces the front cover and nothing else, after keeping the old one.
    async fn write_embedded(
        &self,
        passes: Option<&PassSet>,
        path: &str,
        cover: Arc<Vec<u8>>,
        run_id: &str,
    ) -> bool {
        let written = self.try_write_embedded(passes, path, cover, run_id).await;
        self.recorded(path, written)
    }

    /// The same write, its failure told to the caller rather than put on the run. It saves through
    /// the music folder's passes the caller holds.
    async fn try_write_embedded(
        &self,
        passes: Option<&PassSet>,
        path: &str,
        cover: Arc<Vec<u8>>,
        run_id: &str,
    ) -> Result<bool, String> {
        let Some(passes) = passes.map(PassSet::for_child) else {
            return Err("The music folder is not available.".to_string());
        };
        let (journal, target, run_id) = (self.journal.clone(), path.to_string(), run_id.to_string());
        let written = self.edit_written.get().cloned();
        tokio::task::spawn_blocking(move || -> Result<bool, String> {
            let size_before = std::fs::metadata(&target).map_or(0, |metadata| metadata.len());
            let time_before = time_of(Path::new(&target));
            let file = open_tags(&target).map_err(|failure| failure.to_string())?;
            let pictures = file.pictures();
            let front = front_index(&pictures);
            let before = front.map(|at| pictures[at].data.as_slice());
            if !journal.record(&target, CoverUpgradeJournal::EMBEDDED, before, &run_id) {
                return Ok(false);
            }
            let mut replaced = vec![TagPicture::front_cover(
                cover.to_vec(),
                cover_image::mime_type(&cover),
            )];
            replaced.extend(
                pictures
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| Some(*at) != front)
                    .map(|(_, picture)| picture.clone()),
            );
            drop(file);
            GatedTagCommitter::new(&passes)
                .commit(Path::new(&target), &mut |file| {
                    file.set_pictures(&replaced);
                    Ok(())
                })
                .map_err(|failure| failure.to_string())?;
            // The tag library has closed the file: its time is set before anything else.
            let stamped = Stamper::default().stamp(StampTarget::Path, Path::new(&target), time_before);
            if let (Some(written), Some(stamp)) = (&written, stamped.stamp()) {
                written.note_path(stamp, size_before);
            }
            Ok(true)
        })
        .await
        .unwrap_or_else(|panic| Err(panic.to_string()))
    }

    /// Writes a folder cover file through `gated_fs`, returning `FolderWriteError::Gated` on a
    /// gated filesystem error so the caller can re-check holding no write lock.
    async fn try_write_folder_cover(
        &self,
        passes: Option<&PassSet>,
        path: &str,
        cover: &[u8],
        run_id: &str,
    ) -> Result<bool, FolderWriteError> {
        let Some(passes) = passes.map(PassSet::for_child) else {
            return Err(FolderWriteError::Other(
                "The music folder is not available.".to_string(),
            ));
        };
        let (journal, target, cover, run_id) = (
            self.journal.clone(),
            path.to_string(),
            cover.to_vec(),
            run_id.to_string(),
        );
        tokio::task::spawn_blocking(move || -> Result<bool, FolderWriteError> {
            let before = gated_fs::read(&passes, Path::new(&target)).map_err(FolderWriteError::Gated)?;
            if !journal.record(&target, CoverUpgradeJournal::FOLDER_FILE, Some(&before), &run_id) {
                return Ok(false);
            }
            let mut bytes = cover_image::to_jpeg(&cover);
            let name = Path::new(&target)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            if eq_ignore_case(&name, cover_files::FILE_NAME) && cover_image::is_octo_cover(&before) {
                bytes = cover_image::mark_as_octo(&bytes);
            }
            write_beside_with_pass(&passes, &target, &bytes).map_err(FolderWriteError::Gated)?;
            Ok(true)
        })
        .await
        .unwrap_or_else(|panic| Err(FolderWriteError::Other(panic.to_string())))
    }

    /// The album `song_path` is on, as its files tell it: the songs beside it with the same album
    /// artist and album (the song alone when it names no album), the picture they show now (the
    /// song's own front cover, else the folder's cover file), and the folder's JPEG cover when
    /// the folder holds this album only. None when the song cannot be read.
    pub async fn album_on_disk(self: &Arc<Self>, song_path: &str) -> Option<AlbumOnDisk> {
        let worker = Arc::clone(self);
        let song_path = song_path.to_string();
        tokio::task::spawn_blocking(move || worker.read_album_on_disk(&song_path))
            .await
            .ok()
            .flatten()
    }

    /// Pass-gated variant of [`Self::album_on_disk`]: reads directory entries, folder covers, and
    /// audio files under `passes` through `gated_fs` so callers inside a placement gate outer loop
    /// never touch the music root outside `PassSet`.
    pub async fn album_on_disk_with_pass(
        &self,
        passes: &PassSet,
        audio_path: &str,
    ) -> Result<Option<AlbumOnDisk>, GatedFsError> {
        let passes = passes.for_child();
        let audio_path = audio_path.to_string();
        gated_fs::run_blocking(move || read_album_on_disk_with_pass(&passes, &audio_path)).await
    }

    fn read_album_on_disk(&self, song_path: &str) -> Option<AlbumOnDisk> {
        let song = read_song(song_path)?;
        let folder = Path::new(song_path).parent()?.to_string_lossy().into_owned();
        let in_folder = audio_files_in(Path::new(&folder)).ok()?;
        let key = album_key(&song);
        let mut songs: Vec<SongFile> = if is_null_or_white_space(song.album.as_deref()) {
            vec![song.clone()]
        } else {
            in_folder
                .iter()
                .filter_map(|path| {
                    if path == song_path {
                        Some(song.clone())
                    } else {
                        read_song(path)
                    }
                })
                .filter(|other| album_key(other) == key)
                .collect()
        };
        if songs.is_empty() {
            songs.push(song.clone());
        }
        let paths: Vec<String> = songs.iter().map(|song| song.path.clone()).collect();
        let folder_cover = if in_folder.iter().all(|path| paths.contains(path)) {
            self.folder_cover(&folder, true)
                .ok()
                .flatten()
                .map(|(path, _)| path)
        } else {
            None
        };
        let shown = open_tags(song_path)
            .ok()
            .and_then(|file| front_of(&file.pictures()))
            .map(|picture| picture.data)
            .filter(|bytes| !bytes.is_empty())
            .or_else(|| {
                let (file, _) = self.folder_cover(&folder, true).ok().flatten()?;
                std::fs::read(file).ok()
            });
        let query = AlbumCoverQuery {
            artist: song.artist.clone(),
            album: song.album.clone(),
            title: song.title.clone(),
            music_brainz_release_id: songs
                .iter()
                .find_map(|song| song.release_id.clone().filter(|id| !id.is_empty())),
            music_brainz_release_group_id: songs
                .iter()
                .find_map(|song| song.release_group_id.clone().filter(|id| !id.is_empty())),
            barcode: songs
                .iter()
                .find_map(|song| song.barcode.clone().filter(|code| !code.is_empty())),
        };
        Some(AlbumOnDisk {
            key,
            paths,
            query,
            shown,
            folder_cover,
        })
    }

    /// Looks up a replacement cover for `album` without writing anything yet, so callers can
    /// verify availability (and `is_busy`) before detaching pooled family files.
    pub(crate) async fn find_replacement_cover(
        &self,
        album: &AlbumOnDisk,
        rejected: &RejectedCovers,
    ) -> Result<Option<crate::services::cover_art::album_cover_finder::FoundCover>, String> {
        if self.is_busy() {
            return Err("The cover upgrade is running; this waits until it is done.".into());
        }
        Ok(self.finder.find_excluding(&album.query, rejected).await)
    }

    /// Puts a cover none of `rejected` is on every song of one album, and in its folder's cover
    /// file, whatever size it is: the one there was wrong, not small. Each replaced picture is
    /// kept first, as a run keeps them, so Undo puts these back too. None when no other cover
    /// was found, and then nothing was touched. An error says why nothing could be written.
    pub async fn replace_album_cover(
        &self,
        album: &AlbumOnDisk,
        rejected: &RejectedCovers,
    ) -> Result<Option<AlbumCoverReplaced>, String> {
        let Some(found) = self.find_replacement_cover(album, rejected).await? else {
            return Ok(None);
        };
        self.put_album_cover(album, found.bytes, found.source)
            .await
            .map(Some)
    }

    /// Puts this picture on every song of one album and in its folder's cover file, each replaced
    /// picture kept first, as a run keeps them, so Undo puts these back too. For a cover found
    /// above, or Octo's drawn cover when no cover of the album by its own artist exists. An error
    /// says why nothing could be written.
    pub async fn put_album_cover(
        &self,
        album: &AlbumOnDisk,
        bytes: Vec<u8>,
        source: String,
    ) -> Result<AlbumCoverReplaced, String> {
        if self.is_busy() {
            return Err("The cover upgrade is running; this waits until it is done.".into());
        }
        let found = FoundCoverBytes { bytes, source };
        let embed = if self.settings.current().metadata.embed_full_size_covers {
            found.bytes.clone()
        } else {
            cover_image::fit_within(&found.bytes, MetadataSettings::EMBEDDED_COVER_SIDE as u32)
        };
        let embed = Arc::new(embed);
        let run_id = new_run_id();
        let has_write_gate = self.services.write_gate.is_some();
        let (gate_parts, _wired) = self.gate_parts();

        struct PutCoverState<'a> {
            worker: &'a CoverUpgradeWorker,
            album: &'a AlbumOnDisk,
            embed: Arc<Vec<u8>>,
            found_bytes: &'a [u8],
            run_id: &'a str,
            has_write_gate: bool,
            next_song: usize,
            files: usize,
            folder_done: bool,
            folder_cover: bool,
            failures: Vec<String>,
        }

        let mut state = PutCoverState {
            worker: self,
            album,
            embed,
            found_bytes: &found.bytes,
            run_id: &run_id,
            has_write_gate,
            next_song: 0,
            files: 0,
            folder_done: false,
            folder_cover: false,
            failures: Vec::new(),
        };

        let outcome = gate_parts
            .gate
            .run_root(|mut unlocked| {
                let gate = Arc::clone(&gate_parts.gate);
                let state = &mut state;
                async move {
                    gate.outer_loop(
                        &mut unlocked,
                        TargetSet::music_root(),
                        &GateCancel::none(),
                        state,
                        |locks, passes, state| {
                            Box::pin(async move {
                                while state.next_song < state.album.paths.len() {
                                    if passes.get(Target::MusicRoot).is_some_and(|p| p.is_stale()) {
                                        return Err(Exit::Stale(Target::MusicRoot));
                                    }
                                    let path = &state.album.paths[state.next_song];
                                    let _share = if state.has_write_gate {
                                        Some(locks.write_share().await)
                                    } else {
                                        None
                                    };
                                    match state
                                        .worker
                                        .try_write_embedded(
                                            Some(passes),
                                            path,
                                            Arc::clone(&state.embed),
                                            state.run_id,
                                        )
                                        .await
                                    {
                                        Ok(true) => state.files += 1,
                                        Ok(false) => state
                                            .failures
                                            .push(format!("{path}: the old cover could not be kept")),
                                        Err(message) => {
                                            state.failures.push(format!("{path}: {message}"));
                                        }
                                    }
                                    state.next_song += 1;
                                }
                                if !state.folder_done {
                                    if let Some(path) = &state.album.folder_cover {
                                        let _share = if state.has_write_gate {
                                            Some(locks.write_share().await)
                                        } else {
                                            None
                                        };
                                        match state
                                            .worker
                                            .try_write_folder_cover(
                                                Some(passes),
                                                path,
                                                state.found_bytes,
                                                state.run_id,
                                            )
                                            .await
                                        {
                                            Ok(true) => state.folder_cover = true,
                                            Ok(false) => state
                                                .failures
                                                .push(format!("{path}: the old cover could not be kept")),
                                            Err(FolderWriteError::Gated(err)) => {
                                                return Err(Exit::from(err));
                                            }
                                            Err(FolderWriteError::Other(message)) => {
                                                state.failures.push(format!("{path}: {message}"));
                                            }
                                        }
                                    }
                                    state.folder_done = true;
                                }
                                Ok(())
                            })
                        },
                    )
                    .await
                }
            })
            .await;

        match outcome {
            LoopOutcome::Done(()) => {}
            LoopOutcome::GateClosed(wait) => {
                if state.files == 0 && !state.folder_cover {
                    return Err(wait.line);
                }
                state.failures.push(wait.line);
            }
            LoopOutcome::JudgedError(err) => {
                state.failures.push(err.to_string());
            }
            LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                return Err("The operation was canceled.".into());
            }
        }
        for failure in &state.failures {
            warn!("Wrong cover could not write {failure}");
        }
        if state.files == 0 && !state.folder_cover {
            return Err(state
                .failures
                .into_iter()
                .next()
                .unwrap_or_else(|| "There was no song to write the cover into.".into()));
        }
        self.rescan().await;
        Ok(AlbumCoverReplaced {
            source: found.source,
            files: state.files,
            folder_cover: state.folder_cover,
        })
    }

    /// A write's failure goes on the run.
    fn recorded(&self, path: &str, written: Result<bool, String>) -> bool {
        match written {
            Ok(written) => written,
            Err(message) => {
                self.store.update(|r| {
                    r.failed += 1;
                    r.errors.push(format!("{path}: {message}"));
                });
                false
            }
        }
    }

    /// The cover file Navidrome would show for this folder, when it is a JPEG this run may
    /// replace. A PNG or WebP one is reported and left, since a JPEG under its name would lie
    /// about what it is. An error is a folder or file it could not read.
    fn folder_cover(&self, folder: &str, quiet: bool) -> io::Result<Option<(String, i32)>> {
        for stem in ["cover", "folder", "front"] {
            let Some(file) = first_file_like(Path::new(folder), stem)? else {
                continue;
            };
            let extension = get_extension(&file);
            if !eq_ignore_case(extension, ".jpg") && !eq_ignore_case(extension, ".jpeg") {
                if !quiet {
                    self.store
                        .update(|r| r.errors.push(format!("{file}: not a JPEG, left as it is")));
                }
                return Ok(None);
            }
            let side =
                cover_image::measure(&std::fs::read(&file)?).map_or(0, |(width, height)| width.min(height));
            return Ok(Some((file, i32::try_from(side).unwrap_or(i32::MAX))));
        }
        Ok(None)
    }

    /// The cover Navidrome shows for an album, at the size the apps ask for, so the wall fills
    /// as fast as the apps do: Navidrome keeps these already made. None when Navidrome cannot
    /// be asked, and the dashboard then gets a copy read from the song itself. The answer is
    /// the picture and its media type.
    pub async fn navidrome_thumbnail(&self, id: &str) -> Option<(Vec<u8>, String)> {
        let album = self.store.read(|run| {
            run.preview
                .iter()
                .find(|row| row.id == id)
                .and_then(|row| row.navidrome_album_id.clone())
        })?;
        self.album_cover(&album).await
    }

    /// One album's cover at the size the apps ask for. Octo mode reads it from `library.db` and the
    /// album's folder in this process and never asks the Navidrome address the settings still hold.
    async fn album_cover(&self, album: &str) -> Option<(Vec<u8>, String)> {
        if self.settings.startup_mode().is_octo() {
            let store = self.services.library.as_ref()?.own_store()?;
            let art = InProcessLibrary::new(store)
                .cover(&format!("al-{album}"), Some(300))
                .await?;
            return Some((art.bytes.to_vec(), art.content_type));
        }
        let (user, token, salt) = self.services.identity.as_ref()?.get_scan_auth()?;
        let base_url = self
            .settings
            .current()
            .subsonic
            .url
            .clone()
            .filter(|url| !is_blank(url))?;
        let http = self.services.http.as_ref()?;
        let url = format!(
            "{}/rest/getCoverArt?c=octo&v=1.16.1&size=300&id={}&u={}&t={token}&s={salt}",
            base_url.trim_end_matches('/'),
            escape_data_string(&format!("al-{album}")),
            escape_data_string(&user)
        );
        let attempt = async {
            let response = http.get(&url).send().await?;
            let kind = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.split(';').next().unwrap_or_default().trim().to_string())
                .unwrap_or_default();
            let answer = HttpAnswer::read(response).await?;
            anyhow::Ok(
                (answer.is_success() && kind.starts_with("image/")).then(|| (answer.body.to_vec(), kind)),
            )
        };
        match attempt.await {
            Ok(answer) => answer,
            Err(failure) => {
                debug!("Navidrome cover for album {album} failed: {failure}");
                None
            }
        }
    }

    /// Which album each file belongs to, from Navidrome's own song list (a few requests for the
    /// whole library), so a scan can go album by album without reading a single file to find
    /// out. Keyed by full path. Empty when Navidrome cannot be asked; the scan then goes folder
    /// by folder as before.
    async fn navidrome_albums(&self, root: &str) -> HashMap<String, String> {
        navidrome_song_list::list_for(
            &self.settings,
            self.services
                .library
                .as_ref()
                .and_then(|library| library.own_store()),
            self.services.identity.as_deref(),
            self.services.http.as_ref(),
            root,
        )
        .await
        .songs
        .into_iter()
        .filter_map(|(path, song)| {
            song.album_id
                .filter(|album| !album.is_empty())
                .map(|album| (path, album))
        })
        .collect()
    }

    /// Files grouped into one item per Navidrome album where Navidrome named one, and per
    /// folder for the rest.
    pub fn by_album(files: &[String], albums: &HashMap<String, String>) -> Vec<CoverUpgradeItem> {
        let mut named: Vec<(&str, Vec<String>)> = Vec::new();
        let mut rest: Vec<String> = Vec::new();
        for path in files {
            match albums.get(&full_path(path)) {
                Some(album) => match named.iter_mut().find(|(known, _)| known == album) {
                    Some((_, list)) => list.push(path.clone()),
                    None => named.push((album.as_str(), vec![path.clone()])),
                },
                None => rest.push(path.clone()),
            }
        }
        let mut items: Vec<CoverUpgradeItem> = named
            .into_iter()
            .map(|(album, mut list)| {
                list.sort_by(|a, b| compare_ordinal(a, b));
                CoverUpgradeItem::new(directory_name(&list[0]), Some(list), Some(album.to_string()))
            })
            .collect();
        let mut folders: Vec<(String, Vec<String>)> = Vec::new();
        for path in rest {
            let folder = directory_name(&path);
            match folders.iter_mut().find(|(known, _)| *known == folder) {
                Some((_, list)) => list.push(path),
                None => folders.push((folder, vec![path])),
            }
        }
        items.extend(folders.into_iter().map(|(folder, mut list)| {
            list.sort_by(|a, b| compare_ordinal(a, b));
            CoverUpgradeItem::new(folder, Some(list), None)
        }));
        let first = |item: &CoverUpgradeItem| -> String {
            item.files
                .as_ref()
                .and_then(|files| files.first())
                .unwrap_or(&item.folder)
                .clone()
        };
        items.sort_by(|a, b| compare_ordinal(&first(a), &first(b)));
        items
    }

    /// Undo: puts back every journaled picture.
    async fn undo(
        &self,
        stopping: &CancellationToken,
        mut job: Option<&mut LibraryJob<'_>>,
        job_gate: &mut CoverJobGate,
    ) -> anyhow::Result<()> {
        let entries = self.journal.read_all();
        self.store.replace(CoverUpgradeRun {
            run_id: new_run_id(),
            status: CoverUpgradeStatus::Running,
            mode: CoverUpgradeMode::Apply,
            undo: true,
            started_utc: Some(Utc::now()),
            total: count(entries.len()),
            reason: Some("Putting back the covers the last run replaced.".to_string()),
            ..CoverUpgradeRun::default()
        });

        // Newest first, so a file changed by two runs ends with the cover the oldest one found.
        let mut left: Vec<CoverUpgradeJournalEntry> = Vec::new();
        let mut restored = 0;
        let mut halted = false;
        for entry in entries {
            if halted || stopping.is_cancelled() || self.cancel.load(Ordering::SeqCst) {
                left.push(entry);
                continue;
            }
            let put_back = loop {
                let (journal, item) = (self.journal.clone(), entry.clone());
                let passes = job_gate.passes.as_ref().map(PassSet::for_child);
                let attempt =
                    tokio::task::spawn_blocking(move || restore_with_pass(&journal, &item, passes.as_ref()))
                        .await
                        .unwrap_or_else(|panic| Err(FolderWriteError::Other(panic.to_string())));
                match attempt {
                    Ok(did_restore) => break Ok(did_restore),
                    Err(FolderWriteError::Gated(err)) => {
                        match self.recover_job_gate(job.as_deref_mut(), job_gate, err).await {
                            CoverGateStep::Retry => continue,
                            CoverGateStep::HealthyError(message) => break Err(message),
                            CoverGateStep::Stopped => {
                                halted = true;
                                break Err(String::new());
                            }
                        }
                    }
                    Err(FolderWriteError::Other(message)) => break Err(message),
                }
            };
            if halted {
                left.push(entry);
                continue;
            }
            match put_back {
                Ok(true) => {
                    restored += 1;
                    self.store.update(|r| r.files += 1);
                }
                Ok(false) => {
                    left.push(entry.clone());
                }
                Err(message) => {
                    self.store.update(|r| {
                        r.failed += 1;
                        r.errors.push(format!("{}: {message}", entry.path));
                    });
                    left.push(entry.clone());
                }
            }
            self.store.update(|r| {
                r.processed += 1;
                r.last_folder = Some(directory_name(&entry.path));
            });
        }

        left.reverse();
        self.journal.rewrite(&left)?;
        self.store.update(|r| {
            r.status = if left.is_empty() {
                CoverUpgradeStatus::Completed
            } else {
                CoverUpgradeStatus::Cancelled
            };
            r.finished_utc = Some(Utc::now());
            r.reason = Some(if left.is_empty() {
                format!("Put back the old cover on {restored} file(s).")
            } else {
                format!(
                    "Put back {restored} file(s). {} are still to do (missing, unreadable or not reached); Undo again once they are back.",
                    left.len()
                )
            });
        });
        if restored > 0 {
            self.rescan().await;
        }
        Ok(())
    }

    /// The work of a run over everything in scope.
    async fn enumerate(&self, scope: CoverUpgradeScope) -> anyhow::Result<Vec<CoverUpgradeItem>> {
        let root = self.music_folder.current_string();
        let files: Vec<String> = if scope == CoverUpgradeScope::OctoDownloads {
            let library = self
                .services
                .library
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!(NO_LIBRARY_SERVICE))?;
            let mut seen = HashSet::new();
            library
                .get_mappings()
                .await
                .into_iter()
                .map(|mapping| mapping.local_path)
                .filter(|path| !path.is_empty() && Path::new(path).is_file())
                .filter(|path| seen.insert(path.clone()))
                .collect()
        } else if !Path::new(&root).is_dir() {
            warn!("Cover upgrade found no music folder at {root}");
            return Ok(Vec::new());
        } else {
            let walk_root = PathBuf::from(&root);
            // The trash is not part of the library.
            let trash = library_walk::trash_folder(&walk_root, &self.settings.current().library_actions);
            tokio::task::spawn_blocking(move || library_walk::all_files(&walk_root, Some(&trash)))
                .await
                .map_err(|panic| anyhow::anyhow!(panic.to_string()))??
                .into_iter()
                .filter(|path| is_audio(path))
                .collect()
        };
        let gate = self.gate_parts().0.gate;
        let files: Vec<String> = files
            .into_iter()
            .filter(|path| gate.keeps_file(Path::new(path)).is_none())
            .collect();
        let albums = self.navidrome_albums(&root).await;
        info!(
            "Cover upgrade: Navidrome named the album of {} of {} song(s)",
            files
                .iter()
                .filter(|path| albums.contains_key(&full_path(path)))
                .count(),
            files.len()
        );
        Ok(Self::by_album(&files, &albums))
    }

    async fn rescan(&self) {
        match &self.services.library {
            Some(library) => {
                library.trigger_library_scan(true).await;
            }
            None => warn!("Cover upgrade could not ask Navidrome to scan: {NO_LIBRARY_SERVICE}"),
        }
    }

    /// The album's barcode when the song carries one.
    pub fn barcode_of(file: &TagFile) -> Option<String> {
        octo_media::tags::tag_writer_extras::barcode_of(file)
    }
}

/// Puts one journaled picture back (one step of the undo), routing existence checks and folder
/// cover rewrites through `gated_fs`. Returns `Ok(false)` when the file is absent on disk.
fn restore_with_pass(
    journal: &CoverUpgradeJournal,
    entry: &CoverUpgradeJournalEntry,
    passes: Option<&PassSet>,
) -> Result<bool, FolderWriteError> {
    let exists = match passes {
        Some(passes) => gated_fs::is_file(passes, Path::new(&entry.path)).map_err(FolderWriteError::Gated)?,
        None => Path::new(&entry.path).is_file(),
    };
    if !exists {
        return Ok(false);
    }
    let before = journal.backup(entry.hash.as_deref());
    if entry.hash.is_some() && before.is_none() {
        return Err(FolderWriteError::Other("its kept cover is missing".to_string()));
    }
    if entry.kind == CoverUpgradeJournal::FOLDER_FILE {
        // A folder file kept without a picture cannot be put back: that entry fails.
        let before = before.ok_or_else(|| {
            FolderWriteError::Other("Value cannot be null. (Parameter 'bytes')".to_string())
        })?;
        let Some(passes) = passes else {
            return Err(FolderWriteError::Other(
                "The music folder is not available.".to_string(),
            ));
        };
        write_beside_with_pass(passes, &entry.path, &before).map_err(FolderWriteError::Gated)?;
        return Ok(true);
    }
    let file = open_tags(&entry.path).map_err(|failure| FolderWriteError::Other(failure.to_string()))?;
    let pictures = file.pictures();
    let front = front_index(&pictures);
    let rest = pictures
        .iter()
        .enumerate()
        .filter(|(at, _)| Some(*at) != front)
        .map(|(_, picture)| picture.clone());
    let restored: Vec<TagPicture> = match before {
        None => rest.collect(),
        Some(before) => {
            let mime = cover_image::mime_type(&before);
            std::iter::once(TagPicture::front_cover(before, mime))
                .chain(rest)
                .collect()
        }
    };
    let time_before = time_of(Path::new(&entry.path));
    drop(file);
    let Some(passes) = passes else {
        return Err(FolderWriteError::Other(
            "The music folder is not available.".to_string(),
        ));
    };
    GatedTagCommitter::new(passes)
        .commit(Path::new(&entry.path), &mut |file| {
            file.set_pictures(&restored);
            Ok(())
        })
        .map_err(|failure| FolderWriteError::Other(failure.to_string()))?;
    // The tag library has closed the file: its time is set before anything else.
    Stamper::default().stamp(StampTarget::Path, Path::new(&entry.path), time_before);
    Ok(true)
}

/// Atomically writes `bytes` to `path` through `gated_fs`.
fn write_beside_with_pass(passes: &PassSet, path: &str, bytes: &[u8]) -> Result<(), GatedFsError> {
    gated_fs::write_atomic(passes, path, bytes).map(|_| ())
}

fn is_gate_abort_err(err: &GatedFsError) -> bool {
    matches!(
        err,
        GatedFsError::Stale(_) | GatedFsError::NeedsGate(_) | GatedFsError::UnrootedRefused { .. }
    ) || err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

fn read_song_with_pass(
    passes: &PassSet,
    path: &str,
) -> Result<Option<(SongFile, Option<Vec<u8>>)>, GatedFsError> {
    let handle = match gated_fs::open_read(passes, path) {
        Ok(handle) => handle,
        Err(err) if is_gate_abort_err(&err) => return Err(err),
        Err(failure) => {
            debug!("Cover upgrade could not read {path}: {failure}");
            return Ok(None);
        }
    };
    drop(handle);
    let file = match open_tags(path) {
        Ok(file) => file,
        Err(failure) => {
            if let Err(err) = gated_fs::lstat(passes, path)
                && is_gate_abort_err(&err)
            {
                return Err(err);
            }
            debug!("Cover upgrade could not read {path}: {failure}");
            return Ok(None);
        }
    };
    let artist = if octo_media::tags::tag_writer_extras::is_compilation(&file) {
        Some("Various Artists".to_string())
    } else {
        file.first_album_artist()
            .filter(|artist| !is_blank(artist))
            .or_else(|| file.first_performer())
    };
    let (album, title) = (file.album(), file.title());
    let Some(artist) = artist.filter(|artist| !is_blank(artist)) else {
        return Ok(None);
    };
    if is_null_or_white_space(album.as_deref()) && is_null_or_white_space(title.as_deref()) {
        return Ok(None);
    }
    let bytes = front_of(&file.pictures()).map(|picture| picture.data);
    let side = bytes
        .as_deref()
        .filter(|bytes| !bytes.is_empty())
        .and_then(cover_image::measure)
        .map_or(0, |(width, height)| {
            i32::try_from(width.min(height)).unwrap_or(i32::MAX)
        });
    let song = SongFile {
        path: path.to_string(),
        artist,
        album,
        title,
        release_id: file.music_brainz_release_id(),
        release_group_id: file.music_brainz_release_group_id(),
        side,
        barcode: octo_media::tags::tag_writer_extras::barcode_of(&file),
        looks: if side > 0 {
            cover_image::looks_hash(bytes.as_deref())
        } else {
            None
        },
    };
    Ok(Some((song, bytes)))
}

fn audio_files_in_with_pass(passes: &PassSet, folder: &Path) -> Result<Vec<String>, GatedFsError> {
    let mut found = Vec::new();
    for entry in gated_fs::read_dir(passes, folder)? {
        let path = folder.join(&entry.name);
        let is_file = match entry.kind {
            Some(gated_fs::EntryKind::File) => true,
            Some(gated_fs::EntryKind::Symlink) | None => gated_fs::is_file(passes, &path)?,
            Some(_) => false,
        };
        if is_file {
            let path = path.to_string_lossy().into_owned();
            if is_audio(&path) {
                found.push(path);
            }
        }
    }
    Ok(found)
}

fn first_file_like_with_pass(
    passes: &PassSet,
    folder: &Path,
    stem: &str,
) -> Result<Option<String>, GatedFsError> {
    let prefix = format!("{stem}.");
    for entry in gated_fs::read_dir(passes, folder)? {
        let name = entry.name.to_string_lossy().into_owned();
        if name == stem || name.starts_with(&prefix) {
            let path = folder.join(&entry.name);
            let is_file = match entry.kind {
                Some(gated_fs::EntryKind::File) => true,
                Some(gated_fs::EntryKind::Symlink) | None => gated_fs::is_file(passes, &path)?,
                Some(_) => false,
            };
            if is_file {
                return Ok(Some(path.to_string_lossy().into_owned()));
            }
        }
    }
    Ok(None)
}

fn folder_cover_with_pass(passes: &PassSet, folder: &str) -> Result<Option<(String, Vec<u8>)>, GatedFsError> {
    for stem in ["cover", "folder", "front"] {
        let Some(file) = first_file_like_with_pass(passes, Path::new(folder), stem)? else {
            continue;
        };
        let extension = get_extension(&file);
        if !eq_ignore_case(extension, ".jpg") && !eq_ignore_case(extension, ".jpeg") {
            return Ok(None);
        }
        let bytes = gated_fs::read(passes, Path::new(&file))?;
        return Ok(Some((file, bytes)));
    }
    Ok(None)
}

fn read_album_on_disk_with_pass(
    passes: &PassSet,
    song_path: &str,
) -> Result<Option<AlbumOnDisk>, GatedFsError> {
    let Some((song, embedded_front)) = read_song_with_pass(passes, song_path)? else {
        return Ok(None);
    };
    let Some(folder_path) = Path::new(song_path).parent() else {
        return Ok(None);
    };
    let folder = folder_path.to_string_lossy().into_owned();
    let in_folder = match audio_files_in_with_pass(passes, folder_path) {
        Ok(files) => files,
        Err(err) if is_gate_abort_err(&err) => return Err(err),
        Err(_) => return Ok(None),
    };
    let key = album_key(&song);
    let mut songs: Vec<SongFile> = if is_null_or_white_space(song.album.as_deref()) {
        vec![song.clone()]
    } else {
        let mut matching = Vec::new();
        for path in &in_folder {
            let other = if path == song_path {
                Some(song.clone())
            } else {
                read_song_with_pass(passes, path)?.map(|(s, _)| s)
            };
            if let Some(other) = other
                && album_key(&other) == key
            {
                matching.push(other);
            }
        }
        matching
    };
    if songs.is_empty() {
        songs.push(song.clone());
    }
    let paths: Vec<String> = songs.iter().map(|song| song.path.clone()).collect();
    let sole_album_in_folder = in_folder.iter().all(|path| paths.contains(path));
    let embedded = embedded_front.filter(|bytes| !bytes.is_empty());
    let folder_cover_entry = if sole_album_in_folder || embedded.is_none() {
        match folder_cover_with_pass(passes, &folder) {
            Ok(entry) => entry,
            Err(err) if is_gate_abort_err(&err) => return Err(err),
            Err(_) => None,
        }
    } else {
        None
    };
    let folder_cover = sole_album_in_folder
        .then(|| folder_cover_entry.as_ref().map(|(path, _)| path.clone()))
        .flatten();
    let shown = embedded.or_else(|| folder_cover_entry.map(|(_, bytes)| bytes));
    let query = AlbumCoverQuery {
        artist: song.artist.clone(),
        album: song.album.clone(),
        title: song.title.clone(),
        music_brainz_release_id: songs
            .iter()
            .find_map(|song| song.release_id.clone().filter(|id| !id.is_empty())),
        music_brainz_release_group_id: songs
            .iter()
            .find_map(|song| song.release_group_id.clone().filter(|id| !id.is_empty())),
        barcode: songs
            .iter()
            .find_map(|song| song.barcode.clone().filter(|code| !code.is_empty())),
    };
    Ok(Some(AlbumOnDisk {
        key,
        paths,
        query,
        shown,
        folder_cover,
    }))
}

/// Lists an album once. An album already listed (a resumed batch runs again) takes its new
/// row's place and is not counted twice. True when it is new.
fn add_row(run: &mut CoverUpgradeRun, row: CoverUpgradeChange) -> bool {
    if let Some(existing) = run.preview.iter_mut().find(|existing| existing.id == row.id) {
        *existing = row;
        return false;
    }
    if run.preview.len() < CoverUpgradeStore::MAX_PREVIEW_ROWS {
        run.preview.push(row);
    }
    true
}

/// One song as a run reads it (`ReadSong`), or None when it names no artist, or neither an
/// album nor a title, or cannot be read.
fn read_song(path: &str) -> Option<SongFile> {
    // Tags and pictures only: the audio properties cost extra reads, which over a network mount
    // is most of the time a scan takes.
    let file = match open_tags(path) {
        Ok(file) => file,
        Err(failure) => {
            debug!("Cover upgrade could not read {path}: {failure}");
            return None;
        }
    };
    let artist = if octo_media::tags::tag_writer_extras::is_compilation(&file) {
        Some("Various Artists".to_string())
    } else {
        file.first_album_artist()
            .filter(|artist| !is_blank(artist))
            .or_else(|| file.first_performer())
    };
    let (album, title) = (file.album(), file.title());
    let artist = artist.filter(|artist| !is_blank(artist))?;
    if is_null_or_white_space(album.as_deref()) && is_null_or_white_space(title.as_deref()) {
        return None;
    }
    let bytes = front_of(&file.pictures()).map(|picture| picture.data);
    let side = bytes
        .as_deref()
        .filter(|bytes| !bytes.is_empty())
        .and_then(cover_image::measure)
        .map_or(0, |(width, height)| {
            i32::try_from(width.min(height)).unwrap_or(i32::MAX)
        });
    Some(SongFile {
        path: path.to_string(),
        artist,
        album,
        title,
        release_id: file.music_brainz_release_id(),
        release_group_id: file.music_brainz_release_group_id(),
        side,
        barcode: octo_media::tags::tag_writer_extras::barcode_of(&file),
        looks: if side > 0 {
            cover_image::looks_hash(bytes.as_deref())
        } else {
            None
        },
    })
}

/// `FrontOf`: the front cover, else the first picture.
fn front_index(pictures: &[TagPicture]) -> Option<usize> {
    pictures
        .iter()
        .position(|picture| picture.picture_type == FRONT_COVER)
        .or(if pictures.is_empty() { None } else { Some(0) })
}

/// The key an album's rejected covers are kept under.
fn album_key(song: &SongFile) -> String {
    match song.album.as_deref() {
        Some(album) if !is_null_or_white_space(Some(album)) => {
            format!("{}|{}", SongIdentity::key(&song.artist), SongIdentity::key(album))
        }
        _ => format!("\u{1}{}", song.path),
    }
}

fn front_of(pictures: &[TagPicture]) -> Option<TagPicture> {
    front_index(pictures).map(|at| pictures[at].clone())
}

/// True when every song in the folder is one of these: a cover.jpg there is this album's
/// alone.
fn folder_holds_only(folder: &str, album_paths: &[String]) -> bool {
    let mine: HashSet<&str> = album_paths.iter().map(String::as_str).collect();
    audio_files_in(Path::new(folder)).is_ok_and(|files| files.iter().all(|path| mine.contains(path.as_str())))
}

/// The files directly in a folder, kept to the audio extensions.
fn audio_files_in(folder: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_file() {
            let path = path.to_string_lossy().into_owned();
            if is_audio(&path) {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// The first file in a folder named `<stem>.*`. The match is case-sensitive and also takes the
/// bare stem.
fn first_file_like(folder: &Path, stem: &str) -> io::Result<Option<String>> {
    let prefix = format!("{stem}.");
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if (name == stem || name.starts_with(&prefix)) && entry.path().is_file() {
            return Ok(Some(entry.path().to_string_lossy().into_owned()));
        }
    }
    Ok(None)
}

fn is_audio(path: &str) -> bool {
    let extension = get_extension(path);
    CoverUpgradeWorker::AUDIO_EXTENSIONS
        .iter()
        .any(|audio| eq_ignore_case(audio, extension))
}

fn get_extension(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => &name[dot..],
        _ => "",
    }
}

/// The folder of a path, or "" for a bare name.
fn directory_name(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The parent folder of a state file, "." for a bare name.
fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn new_run_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// A list's length or index as the run's `i32` counters hold it, capped at `i32::MAX`.
fn count(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Ordinal comparison in UTF-16 code unit order.
fn compare_ordinal(a: &str, b: &str) -> CmpOrdering {
    a.encode_utf16().cmp(b.encode_utf16())
}

#[cfg(test)]
#[path = "cover_upgrade_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cover_upgrade_octo_tests.rs"]
mod octo_tests;
