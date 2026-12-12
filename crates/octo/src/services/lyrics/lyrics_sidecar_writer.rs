//! `LyricsJob`, `LyricsWriteOutcome`, `LyricsWrite` and the writer, one shared instance that is
//! also a background queue worker.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use octo_core::common::dotnet::{eq_ignore_case, is_null_or_white_space, to_lower_invariant};
use octo_core::lyrics::song_lyrics::OCTO_MARK;
use octo_core::lyrics::{LyricsLookup, LyricsQuery, LyricsResult, LyricsTiming, SongLyrics, SongLyricsPlace};
use octo_core::settings::{LyricsSaveTo, SettingsStore};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use super::lyrics_service::LyricsService;
use super::lyrics_undo_journal::{LyricsUndoEntry, LyricsUndoJournal};
use super::song_lyrics;
use octo_gate_ticket::Park;

use crate::services::common::acquisition_tracker::acquisition_event_kinds;
use crate::services::common::{AcquisitionTracker, MusicFolder};
use crate::services::gate::library_read::{open_tags, open_tags_handle};
use crate::services::gate::tag_commit::{GatedTagCommitter, on_music_passes};
use crate::services::gate::{
    Exit, GateCancel, GateParts, GatedFsError, Locks, LocksRef, LoopOutcome, PassSet, PlacementGate,
    RootFileError, TargetSet, Unlocked, gated_fs,
};
use crate::services::library::library_write_gate::LibraryWriteGate;
use crate::services::local::ILocalLibraryService;

/// One song to find lyrics for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsJob {
    pub audio_path: PathBuf,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration_seconds: Option<i32>,
    /// 1 for the first try.
    pub attempt: i32,
    /// The downloads log row ("provider:id") that hears how the look went, when a download asked
    /// for it.
    pub acquisition: Option<String>,
}

impl LyricsJob {
    pub fn new(
        audio_path: impl Into<PathBuf>,
        artist: impl Into<String>,
        title: impl Into<String>,
        album: Option<String>,
        duration_seconds: Option<i32>,
    ) -> Self {
        Self {
            audio_path: audio_path.into(),
            artist: artist.into(),
            title: title.into(),
            album,
            duration_seconds,
            attempt: 1,
            acquisition: None,
        }
    }

    /// `job with { Acquisition = row }`.
    pub fn with_acquisition(mut self, row: Option<String>) -> Self {
        self.acquisition = row;
        self
    }

    /// `job with { Attempt = attempt }`.
    pub fn with_attempt(mut self, attempt: i32) -> Self {
        self.attempt = attempt;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LyricsWriteOutcome {
    Written,
    Instrumental,
    NotFound,
    AlreadyThere,
    Gone,
    Retrying,
    GaveUp,
    Upgraded,
}

/// What a write did, and the lyrics it wrote, for the library job's review list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsWrite {
    pub outcome: LyricsWriteOutcome,
    pub result: Option<LyricsResult>,
}

impl LyricsWrite {
    pub fn new(outcome: LyricsWriteOutcome, result: Option<LyricsResult>) -> Self {
        Self { outcome, result }
    }
}

/// The lyrics in a song's own tags, and its length. A seam, so tests can hold a song's tags in
/// memory.
pub trait LyricsTagAccess: Send + Sync {
    /// The lyrics tag, or an error when the file cannot be read as audio.
    fn read_lyrics(&self, path: &Path) -> io::Result<Option<String>>;

    /// Writes the lyrics tag and saves the file. None clears them.
    fn write_lyrics(&self, path: &Path, lyrics: Option<&str>) -> anyhow::Result<()>;

    /// The audio's length, rounded to whole seconds; None when unknown or not positive.
    fn duration_seconds(&self, path: &Path) -> Option<i32>;

    /// What the library job reads of a song: its tags and length. `Ok(None)` when the file cannot
    /// be read as audio (the job skips the song); `Err` for an I/O error, such as a missing
    /// permission (a scan counts it as failed).
    fn read_song(&self, path: &Path) -> io::Result<Option<LyricsSongTags>>;

    /// Pass-gated [`Self::read_lyrics`]; stale passes, missing target passes, and lost-disk errors
    /// propagate as `Err(GatedFsError)`.
    fn read_lyrics_with_pass(
        &self,
        _passes: &PassSet,
        path: &Path,
    ) -> Result<io::Result<Option<String>>, GatedFsError> {
        Ok(self.read_lyrics(path))
    }

    /// Pass-gated [`Self::write_lyrics`]; stale passes, missing target passes, and lost-disk
    /// errors propagate as `Err(GatedFsError)`.
    fn write_lyrics_with_pass(
        &self,
        _passes: &PassSet,
        path: &Path,
        lyrics: Option<&str>,
    ) -> Result<anyhow::Result<()>, GatedFsError> {
        Ok(self.write_lyrics(path, lyrics))
    }

    /// Pass-gated [`Self::duration_seconds`]; stale passes, missing target passes, and lost-disk
    /// errors propagate as `Err(GatedFsError)`.
    fn duration_seconds_with_pass(
        &self,
        _passes: &PassSet,
        path: &Path,
    ) -> Result<Option<i32>, GatedFsError> {
        Ok(self.duration_seconds(path))
    }
}

/// A song's tags as the library job reads them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LyricsSongTags {
    /// The first performer, None when there is none.
    pub first_performer: Option<String>,
    /// The first album artist.
    pub first_album_artist: Option<String>,
    /// The title tag.
    pub title: Option<String>,
    /// The album tag.
    pub album: Option<String>,
    /// The lyrics tag.
    pub lyrics: Option<String>,
    /// The audio's length, rounded to whole seconds; None when not positive.
    pub duration_seconds: Option<i32>,
}

/// The song's tags, through the tags port (`octo_media::tags`).
pub struct TagLibLyricsTags;

impl LyricsTagAccess for TagLibLyricsTags {
    fn read_lyrics(&self, path: &Path) -> io::Result<Option<String>> {
        song_lyrics::read_tag_lyrics(path)
    }

    fn write_lyrics(&self, _path: &Path, _lyrics: Option<&str>) -> anyhow::Result<()> {
        anyhow::bail!("{}", crate::services::gate::tag_commit::words::NOT_SAFE)
    }

    fn duration_seconds(&self, path: &Path) -> Option<i32> {
        let seconds = open_tags(path).ok()?.duration_seconds();
        (seconds > 0).then_some(seconds)
    }

    fn read_lyrics_with_pass(
        &self,
        passes: &PassSet,
        path: &Path,
    ) -> Result<io::Result<Option<String>>, GatedFsError> {
        let mut handle = match gated_fs::open_read(passes, path) {
            Ok(handle) => handle,
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(err) => return Ok(Err(err.into_io_error())),
        };
        Ok(open_tags_handle(path, &mut handle)
            .map(|file| file.lyrics())
            .map_err(|e| io::Error::other(e.to_string())))
    }

    fn write_lyrics_with_pass(
        &self,
        passes: &PassSet,
        path: &Path,
        lyrics: Option<&str>,
    ) -> Result<anyhow::Result<()>, GatedFsError> {
        let tags = GatedTagCommitter::new(passes);
        Ok(octo_media::tags::write_lyrics(&tags, path, lyrics).map_err(anyhow::Error::from))
    }

    fn duration_seconds_with_pass(&self, passes: &PassSet, path: &Path) -> Result<Option<i32>, GatedFsError> {
        let mut handle = match gated_fs::open_read(passes, path) {
            Ok(handle) => handle,
            Err(err) if is_gate_or_lost_disk(&err) => return Err(err),
            Err(_) => return Ok(None),
        };
        let Ok(file) = open_tags_handle(path, &mut handle) else {
            return Ok(None);
        };
        let seconds = file.duration_seconds();
        Ok((seconds > 0).then_some(seconds))
    }

    fn read_song(&self, path: &Path) -> io::Result<Option<LyricsSongTags>> {
        match open_tags(path) {
            Ok(file) => {
                let seconds = file.duration_seconds();
                Ok(Some(LyricsSongTags {
                    first_performer: file.first_performer(),
                    first_album_artist: file.first_album_artist(),
                    title: file.title(),
                    album: file.album(),
                    lyrics: file.lyrics(),
                    duration_seconds: (seconds > 0).then_some(seconds),
                }))
            }
            // An I/O failure is counted as a failed song; any other tag error (not audio, a
            // format the tags library cannot read) is skipped.
            Err(octo_media::tags::TagError::Io(e)) => Err(e),
            Err(_) => Ok(None),
        }
    }
}

/// Where the library tidy moved songs, for the lyrics jobs that were already waiting when it
/// moved them. A job keeps its age, the remap's clock when its path was last known true; when the
/// writer takes the gate's share for it, and on each try again, the job's path follows every move
/// recorded after that age, oldest first, so a move and then its undo lands where the file is. A
/// move is kept only while some queued or retrying job is older than it. Clones share one table.
#[derive(Clone, Default)]
pub struct LyricsPathRemap {
    inner: Arc<parking_lot::Mutex<RemapTable>>,
}

#[derive(Default)]
struct RemapTable {
    /// The age of the newest move recorded.
    clock: u64,
    /// The moves still needed, oldest first: (age, from, to).
    moves: std::collections::VecDeque<(u64, String, String)>,
    /// The ages of the jobs queued, being written, or waiting to be tried again, with how many
    /// jobs have each.
    waiting: std::collections::BTreeMap<u64, usize>,
}

impl RemapTable {
    /// Drops the moves no waiting job is older than.
    fn prune(&mut self) {
        let oldest = self.waiting.keys().next().copied();
        while let Some((age, ..)) = self.moves.front() {
            if oldest.is_some_and(|oldest| oldest < *age) {
                break;
            }
            self.moves.pop_front();
        }
    }

    fn release(&mut self, age: u64) {
        if let Some(count) = self.waiting.get_mut(&age) {
            *count -= 1;
            if *count == 0 {
                self.waiting.remove(&age);
            }
        }
        self.prune();
    }

    fn hold(&mut self) -> u64 {
        *self.waiting.entry(self.clock).or_default() += 1;
        self.clock
    }

    fn follow(&self, path: &str, since: u64) -> String {
        let mut path = path.to_string();
        for (_, from, to) in self.moves.iter().filter(|(age, ..)| *age > since) {
            if let Some(now) = octo_core::common::PathHelper::moved_path(&path, from, to) {
                path = now;
            }
        }
        path
    }
}

impl LyricsPathRemap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the tidy's moves (`from`, `to`), in the order it made them. Called while the tidy
    /// still holds the gate, so no job takes its share between a move and its record.
    pub fn record(&self, moves: &[(String, String)]) {
        let mut table = self.inner.lock();
        for (from, to) in moves {
            table.clock += 1;
            let age = table.clock;
            table.moves.push_back((age, from.clone(), to.clone()));
        }
        table.prune();
    }

    /// Where `path` is now, through every move kept, oldest first.
    pub fn map(&self, path: &str) -> String {
        self.inner.lock().follow(path, 0)
    }

    /// A new job's age: its path is true now. Every age handed out is let go of once
    /// ([`Self::release`]).
    fn hold(&self) -> u64 {
        self.inner.lock().hold()
    }

    /// Lets go of a job's age, and of the moves only it was waiting on.
    fn release(&self, age: u64) {
        self.inner.lock().release(age);
    }

    /// A job of age `age` at `path` once the gate's share is held: where its file is now, and its
    /// new age (the old one let go of).
    fn advance(&self, path: &Path, age: u64) -> (PathBuf, u64) {
        let mut table = self.inner.lock();
        let now = PathBuf::from(table.follow(&path.to_string_lossy(), age));
        let fresh = table.hold();
        table.release(age);
        (now, fresh)
    }

    /// How many moves are kept (tests).
    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.inner.lock().moves.len()
    }

    /// How many jobs hold an age (tests).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.inner.lock().waiting.values().sum()
    }

    /// A job's age, held as a waiting job holds it (tests).
    #[cfg(test)]
    pub(crate) fn hold_for_test(&self) -> u64 {
        self.hold()
    }

    #[cfg(test)]
    pub(crate) fn release_for_test(&self, age: u64) {
        self.release(age);
    }
}

/// A queued job and its age in the [`LyricsPathRemap`].
struct Queued {
    job: LyricsJob,
    age: u64,
}

/// What a Save tells the undo journal before each write: the path, its kind
/// ([`LyricsUndoJournal::BESIDE`] or [`LyricsUndoJournal::INSIDE`]), and what was there.
pub type UndoRecord<'a> = &'a (dyn Fn(&Path, &str, Option<&str>) -> anyhow::Result<()> + Send + Sync);

/// Writes a lyrics file beside a download (#52), off the download path. Downloads run one at a
/// time under a lock, and LRCLIB can take seconds or shed load with a 503, so fetching lyrics
/// inline would stall every download queued behind this one. A sidecar Navidrome reads at
/// request time needs no rescan, so arriving a little later costs nothing.
///
/// Synced lyrics go in a .lrc, plain ones in a .txt: both are in Navidrome's default
/// LyricsPriority, and a .txt says plainly that there is no timing. Word-timed lyrics are
/// enhanced LRC: every line keeps its standard [mm:ss.xx] tag, so any player that reads .lrc
/// shows them line by line, and one that knows <mm:ss.xx> word tags (Navidrome among them,
/// which turns them into OpenSubsonic word cues) gets the words too.
///
/// A .lrc Octo writes opens with [re:Octo], LRC's own "made by" tag, which every reader skips,
/// and so do lyrics Octo writes inside a song (LYRICS_SAVE_TO inside or both). It is how Octo
/// knows lyrics are its own: an instrumental gets nothing, and lyrics Octo did not write, beside
/// the song or inside it, are never replaced. Asked to upgrade, Octo looks again for a song
/// whose lyrics are weaker than the sources would choose now (the song's own lyrics rank like
/// any source, see LYRICS_SOURCES): its own are replaced, and anyone else's get the better ones
/// beside them, as a .lrc, which Navidrome serves ahead of lyrics in the tags.
pub struct LyricsSidecarWriter {
    lyrics: Arc<LyricsService>,
    settings: Arc<SettingsStore>,
    tags: Arc<dyn LyricsTagAccess>,
    /// Set once the library service exists. Without it no scan is asked for (the tests).
    library: OnceLock<Arc<dyn ILocalLibraryService>>,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's inbox, received at the loop's top holding nothing"
    )]
    sender: mpsc::Sender<Queued>,
    #[allow(
        clippy::disallowed_types,
        reason = "a worker's inbox, received at the loop's top holding nothing"
    )]
    receiver: tokio::sync::Mutex<mpsc::Receiver<Queued>>,
    /// Where the library tidy moved songs while their jobs waited.
    remap: LyricsPathRemap,
    /// How long a job whose services did not answer waits before it is tried again
    /// ([`Self::RETRY_DELAY`]; tests make it seconds).
    retry_delay: Duration,
    /// Tries again the full queue had no room for.
    dropped_retries: Arc<AtomicUsize>,
    scan_pending: Arc<AtomicBool>,
    /// The downloads log a download's look reports to; set once the tracker exists.
    tracker: OnceLock<Arc<AcquisitionTracker>>,
    /// The music folder's one-writer gate: a write waits while a library job holds it.
    write_gate: OnceLock<LibraryWriteGate>,
    /// Where a replacement someone asked for records what it wrote over, so the lyrics page's
    /// Undo puts it back.
    undo: OnceLock<Arc<LyricsUndoJournal>>,
}

impl LyricsSidecarWriter {
    /// How long a job whose services did not answer waits before it is tried again.
    pub const RETRY_DELAY: Duration = Duration::from_secs(10 * 60);
    pub const MAX_ATTEMPTS: i32 = 3;

    /// The first line of every .lrc Octo writes.
    pub const OCTO_MARK: &'static str = OCTO_MARK;

    /// How long after lyrics are written inside a song Navidrome is asked to scan, so a run of
    /// writes asks once.
    pub const SCAN_DELAY: Duration = Duration::from_secs(60);

    /// The queue holds this many jobs; a job past that is dropped (`DropWrite`).
    const QUEUE_CAPACITY: usize = 256;

    pub fn new(lyrics: Arc<LyricsService>, settings: Arc<SettingsStore>) -> Self {
        Self::with_tags(lyrics, settings, Arc::new(TagLibLyricsTags))
    }

    pub fn with_tags(
        lyrics: Arc<LyricsService>,
        settings: Arc<SettingsStore>,
        tags: Arc<dyn LyricsTagAccess>,
    ) -> Self {
        #[allow(
            clippy::disallowed_methods,
            reason = "a worker's inbox, received at the loop's top holding nothing"
        )]
        let (sender, receiver) = mpsc::channel(Self::QUEUE_CAPACITY);
        Self {
            lyrics,
            settings,
            tags,
            library: OnceLock::new(),
            sender,
            receiver: tokio::sync::Mutex::new(receiver),
            remap: LyricsPathRemap::new(),
            retry_delay: Self::RETRY_DELAY,
            dropped_retries: Arc::new(AtomicUsize::new(0)),
            scan_pending: Arc::new(AtomicBool::new(false)),
            tracker: OnceLock::new(),
            write_gate: OnceLock::new(),
            undo: OnceLock::new(),
        }
    }

    /// The writer following `remap`, the table the library tidy records its moves in, in place of
    /// a table of its own.
    pub fn with_remap(mut self, remap: LyricsPathRemap) -> Self {
        self.remap = remap;
        self
    }

    /// The writer trying a job again `delay` after its services did not answer, in place of
    /// [`Self::RETRY_DELAY`] (tests).
    pub fn with_retry_delay(mut self, delay: Duration) -> Self {
        self.retry_delay = delay;
        self
    }

    /// The table this writer's jobs follow the library tidy's moves through; clones share it.
    pub fn path_remap(&self) -> LyricsPathRemap {
        self.remap.clone()
    }

    /// How many tries again were dropped because the queue was full.
    pub fn dropped_retries(&self) -> usize {
        self.dropped_retries.load(Ordering::SeqCst)
    }

    /// How many jobs wait in the queue (tests).
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        Self::QUEUE_CAPACITY - self.sender.capacity()
    }

    /// The lyrics undo journal a replacement records into. Only the first call counts.
    pub fn set_undo_journal(&self, journal: Arc<LyricsUndoJournal>) {
        let _ = self.undo.set(journal);
    }

    /// The gate shared with the library jobs. Only the first call counts.
    pub fn set_write_gate(&self, gate: LibraryWriteGate) {
        let _ = self.write_gate.set(gate);
    }

    /// The downloads log a download's look reports to. Only the first call counts.
    pub fn set_tracker(&self, tracker: Arc<AcquisitionTracker>) {
        let _ = self.tracker.set(tracker);
    }

    /// The library service, asked for a scan after lyrics are written inside songs. Only the
    /// first call counts.
    pub fn set_library(&self, library: Arc<dyn ILocalLibraryService>) {
        let _ = self.library.set(library);
    }

    fn save_to(&self) -> &'static str {
        LyricsSaveTo::normalize(Some(&self.settings.current().metadata.save_lyrics_to))
    }

    /// Queue a song. False when the queue is full and the job was dropped.
    pub fn try_enqueue(&self, job: LyricsJob) -> bool {
        let age = self.remap.hold();
        if self.sender.try_send(Queued { job, age }).is_err() {
            self.remap.release(age);
            return false;
        }
        true
    }

    fn gate_parts(&self) -> (GateParts, bool) {
        if let Some(parts) = self.write_gate.get().and_then(LibraryWriteGate::gate_parts) {
            return (parts, true);
        }
        let locks = self
            .write_gate
            .get()
            .map(|gate| Locks::with_write_lock(gate.gated_lock()))
            .unwrap_or_default();
        let parts = PlacementGate::standalone_parts(
            Arc::clone(&self.settings),
            MusicFolder::new(&self.settings),
            locks,
            CancellationToken::new(),
        );
        (parts, false)
    }

    /// The worker's loop: one job at a time until `stopping`.
    pub async fn run(self: Arc<Self>, stopping: CancellationToken) -> anyhow::Result<()> {
        let (gate_parts, wired) = self.gate_parts();
        let gate_inner = Arc::clone(&gate_parts.gate);
        gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                let mut queue = self.receiver.lock().await;
                loop {
                    let queued = tokio::select! {
                        queued = {
                            #[allow(
                                clippy::disallowed_methods,
                                reason = "a worker's inbox, received at the loop's top holding nothing"
                            )]
                            queue.recv()
                        } => queued,
                        () = stopping.cancelled() => break,
                    };
                    let Some(Queued { mut job, mut age }) = queued else {
                        break;
                    };
                    let written: anyhow::Result<Option<LyricsWrite>> = if wired || cfg!(not(test)) {
                        let cancel = GateCancel::none().with_run(stopping.clone());
                        let mut state = (job.clone(), age);
                        loop {
                            match gate_inner
                                .outer_loop(
                                    &mut unlocked,
                                    TargetSet::music_root(),
                                    &cancel,
                                    &mut state,
                                    |locks, passes, state| {
                                        let writer = Arc::clone(&self);
                                        let stopping = stopping.clone();
                                        let child_passes = passes.for_child();
                                        Box::pin(async move {
                                            let _share = locks.write_share().await;
                                            let (now, next_age) =
                                                writer.remap.advance(&state.0.audio_path, state.1);
                                            state.0.audio_path = now;
                                            state.1 = next_age;
                                            let wrote = writer
                                                .write_with_pass(&child_passes, &state.0, false, &stopping)
                                                .await
                                                .map_err(gated_to_exit)?;
                                            Ok(wrote)
                                        })
                                    },
                                )
                                .await
                            {
                                LoopOutcome::Done(write) => {
                                    job = state.0;
                                    age = state.1;
                                    break Ok(Some(write));
                                }
                                LoopOutcome::GateClosed(wait) => {
                                    let park = Park::new((), wait.ticket);
                                    tokio::select! {
                                        _ = park.wait() => {}
                                        () = stopping.cancelled() => {
                                            job = state.0;
                                            age = state.1;
                                            break Ok(None);
                                        }
                                    }
                                }
                                LoopOutcome::JudgedError(err) => {
                                    job = state.0;
                                    age = state.1;
                                    break Err(err);
                                }
                                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => {
                                    job = state.0;
                                    age = state.1;
                                    break Ok(None);
                                }
                            }
                        }
                    } else {
                        let share = LocksRef::from_unlocked(&unlocked).write_share().await;
                        // The tidy may have moved the song while the job waited; it cannot move it
                        // while the share is held.
                        let (now, next_age) = self.remap.advance(&job.audio_path, age);
                        job.audio_path = now;
                        age = next_age;
                        let res = self.write(&job, false, &stopping).await.map(Some);
                        drop(share);
                        res
                    };
                    // One job's failure is logged and the loop goes on.
                    match written {
                        _ if stopping.is_cancelled() => {
                            self.remap.release(age);
                            break;
                        }
                        Ok(Some(write)) => {
                            self.report(&job, &write);
                            if write.outcome == LyricsWriteOutcome::Retrying {
                                self.retry_later(
                                    job.clone().with_attempt(job.attempt + 1),
                                    age,
                                    stopping.clone(),
                                );
                            } else {
                                self.remap.release(age);
                            }
                        }
                        Ok(None) => {
                            self.remap.release(age);
                            break;
                        }
                        Err(error) => {
                            self.remap.release(age);
                            warn!("Could not write lyrics for {}: {error}", job.audio_path.display());
                        }
                    }
                }
            })
            .await;
        Ok(())
    }

    /// Tells the download's log what the look found, in words, and where the lyrics went.
    pub fn report(&self, job: &LyricsJob, write: &LyricsWrite) {
        let (Some(tracker), Some(row)) = (self.tracker.get(), job.acquisition.as_deref()) else {
            return;
        };
        let Some((provider, id)) = row.split_once(':').filter(|(provider, _)| !provider.is_empty()) else {
            return;
        };
        let place = if job.audio_path.exists() {
            self.song_lyrics(&job.audio_path).place
        } else {
            SongLyricsPlace::None
        };
        let (Some(text), detail) = Self::report_text(job, write, place) else {
            return;
        };
        tracker.log(
            provider,
            id,
            acquisition_event_kinds::LYRICS,
            &text,
            detail.as_deref(),
        );
    }

    /// The log's words for one look, or None when there is nothing to say yet.
    pub fn report_text(
        job: &LyricsJob,
        write: &LyricsWrite,
        place: SongLyricsPlace,
    ) -> (Option<String>, Option<String>) {
        let said = |text: &str, detail: Option<String>| (Some(text.to_string()), detail);
        match (write.outcome, &write.result) {
            (LyricsWriteOutcome::Written | LyricsWriteOutcome::Upgraded, Some(found)) => {
                let timing = match found.timing() {
                    LyricsTiming::Word => "Word by word lyrics",
                    LyricsTiming::Line => "Synced lyrics",
                    _ => "Plain lyrics",
                };
                let detail = match place {
                    SongLyricsPlace::Inside => "Embedded in the song".to_string(),
                    SongLyricsPlace::Beside => format!(
                        "Saved beside the song as a {} file",
                        if found.has_synced() { ".lrc" } else { ".txt" }
                    ),
                    _ => "Saved".to_string(),
                };
                (Some(format!("{timing} from {}", found.source)), Some(detail))
            }
            (LyricsWriteOutcome::Instrumental, result) => said(
                "No lyrics: an instrumental",
                result
                    .as_ref()
                    .map(|said| format!("{} says it has no words", said.source)),
            ),
            (LyricsWriteOutcome::NotFound, _) => said(
                "No lyrics found",
                Some("None of the lyrics sources has this song".to_string()),
            ),
            (LyricsWriteOutcome::AlreadyThere, _) => said(
                "The song already has lyrics",
                Some("Left as they are".to_string()),
            ),
            (LyricsWriteOutcome::Retrying, _) => said(
                "No lyrics service answered",
                Some(format!(
                    "Trying again in {} minutes (try {} of {})",
                    Self::RETRY_DELAY.as_secs() / 60,
                    job.attempt,
                    Self::MAX_ATTEMPTS
                )),
            ),
            (LyricsWriteOutcome::GaveUp, _) => said(
                "No lyrics service answered",
                Some(format!("Gave up after {} tries", Self::MAX_ATTEMPTS)),
            ),
            _ => (None, None),
        }
    }

    /// Look the song up and save what was found. A song that already has lyrics is left alone,
    /// unless `upgrade`: then it is looked up with its own lyrics ranked among the sources, and
    /// better ones are saved (see the type's summary for where).
    pub async fn write(
        &self,
        job: &LyricsJob,
        upgrade: bool,
        ct: &CancellationToken,
    ) -> anyhow::Result<LyricsWrite> {
        if !job.audio_path.exists() {
            return Ok(LyricsWrite::new(LyricsWriteOutcome::Gone, None));
        }
        let has = self.song_lyrics(&job.audio_path);
        if has.place != SongLyricsPlace::None && (!upgrade || has.timing == LyricsTiming::Word || has.unknown)
        {
            return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
        }

        let lookup = self.lyrics.find(&self.query_of(job), ct, has.timing).await;
        if lookup.transient {
            if job.attempt < Self::MAX_ATTEMPTS {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::Retrying, None));
            }
            info!(
                "No lyrics service answered for '{} - {}' after {} tries",
                job.artist, job.title, job.attempt
            );
            return Ok(LyricsWrite::new(LyricsWriteOutcome::GaveUp, None));
        }

        if has.place != SongLyricsPlace::None {
            let Some(better) = lookup
                .result
                .filter(|better| !better.is_songs_own() && better.timing() > has.timing)
            else {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
            };
            if !self.save(&job.audio_path, &better, None, ct).await? {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
            }
            info!(
                "Lyrics for '{} - {}' upgraded from {:?} to {:?} from {}",
                job.artist,
                job.title,
                has.timing,
                better.timing(),
                better.source
            );
            return Ok(LyricsWrite::new(LyricsWriteOutcome::Upgraded, Some(better)));
        }

        match lookup.result {
            Some(instrumental) if instrumental.instrumental => {
                info!(
                    "{} says '{} - {}' is instrumental; no lyrics file",
                    instrumental.source, job.artist, job.title
                );
                Ok(LyricsWrite::new(
                    LyricsWriteOutcome::Instrumental,
                    Some(instrumental),
                ))
            }
            Some(found) if !found.is_songs_own() && (found.has_synced() || found.has_plain()) => {
                if !self.save(&job.audio_path, &found, None, ct).await? {
                    return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
                }
                info!(
                    "Lyrics for '{} - {}' from {} ({})",
                    job.artist,
                    job.title,
                    found.source,
                    to_lower_invariant(&format!("{:?}", found.timing()))
                );
                Ok(LyricsWrite::new(LyricsWriteOutcome::Written, Some(found)))
            }
            _ => {
                info!("No lyrics found for '{} - {}'", job.artist, job.title);
                Ok(LyricsWrite::new(LyricsWriteOutcome::NotFound, None))
            }
        }
    }

    /// What the sources find for a song, its own lyrics ranked among them, without saving
    /// anything: the lyrics page's preview.
    pub async fn look_up(
        &self,
        job: &LyricsJob,
        songs_own: LyricsTiming,
        ct: &CancellationToken,
    ) -> LyricsLookup {
        self.lyrics.find(&self.query_of(job), ct, songs_own).await
    }

    /// The lyrics are looked up at the length the file really plays: synced lines timed for
    /// another take of another length never fit. The length the job was given counts only when
    /// the file cannot say.
    fn query_of(&self, job: &LyricsJob) -> LyricsQuery {
        LyricsQuery::new(
            job.artist.clone(),
            job.title.clone(),
            job.album.clone(),
            self.tags
                .duration_seconds(&job.audio_path)
                .or(job.duration_seconds),
        )
    }

    /// Pass-gated [`Self::write`]: reads and writes lyrics files and tags through `passes`.
    pub async fn write_with_pass(
        &self,
        passes: &PassSet,
        job: &LyricsJob,
        upgrade: bool,
        ct: &CancellationToken,
    ) -> Result<LyricsWrite, GatedFsError> {
        let (exists, has, duration) = {
            let child = passes.for_child();
            let tags = Arc::clone(&self.tags);
            let audio_path = job.audio_path.clone();
            gated_fs::run_blocking(move || {
                if !gated_fs::exists(&child, &audio_path)? {
                    return Ok((false, SongLyrics::NOTHING, None));
                }
                let has = song_lyrics_for_tags_with_pass(tags.as_ref(), &child, &audio_path)?;
                if has.place != SongLyricsPlace::None
                    && (!upgrade || has.timing == LyricsTiming::Word || has.unknown)
                {
                    return Ok((true, has, None));
                }
                let duration = tags.duration_seconds_with_pass(&child, &audio_path)?;
                Ok((true, has, duration))
            })
            .await?
        };
        if !exists {
            return Ok(LyricsWrite::new(LyricsWriteOutcome::Gone, None));
        }
        if has.place != SongLyricsPlace::None && (!upgrade || has.timing == LyricsTiming::Word || has.unknown)
        {
            return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
        }

        let duration = duration.or(job.duration_seconds);
        let query = LyricsQuery::new(job.artist.clone(), job.title.clone(), job.album.clone(), duration);
        let lookup = self.lyrics.find(&query, ct, has.timing).await;
        if lookup.transient {
            if job.attempt < Self::MAX_ATTEMPTS {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::Retrying, None));
            }
            info!(
                "No lyrics service answered for '{} - {}' after {} tries",
                job.artist, job.title, job.attempt
            );
            return Ok(LyricsWrite::new(LyricsWriteOutcome::GaveUp, None));
        }

        if has.place != SongLyricsPlace::None {
            let Some(better) = lookup
                .result
                .filter(|better| !better.is_songs_own() && better.timing() > has.timing)
            else {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
            };
            if !self
                .save_with_pass(passes, &job.audio_path, &better, None)
                .await?
            {
                return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
            }
            info!(
                "Lyrics for '{} - {}' upgraded from {:?} to {:?} from {}",
                job.artist,
                job.title,
                has.timing,
                better.timing(),
                better.source
            );
            return Ok(LyricsWrite::new(LyricsWriteOutcome::Upgraded, Some(better)));
        }

        match lookup.result {
            Some(instrumental) if instrumental.instrumental => {
                info!(
                    "{} says '{} - {}' is instrumental; no lyrics file",
                    instrumental.source, job.artist, job.title
                );
                Ok(LyricsWrite::new(
                    LyricsWriteOutcome::Instrumental,
                    Some(instrumental),
                ))
            }
            Some(found) if !found.is_songs_own() && (found.has_synced() || found.has_plain()) => {
                if !self.save_with_pass(passes, &job.audio_path, &found, None).await? {
                    return Ok(LyricsWrite::new(LyricsWriteOutcome::AlreadyThere, None));
                }
                info!(
                    "Lyrics for '{} - {}' from {} ({})",
                    job.artist,
                    job.title,
                    found.source,
                    to_lower_invariant(&format!("{:?}", found.timing()))
                );
                Ok(LyricsWrite::new(LyricsWriteOutcome::Written, Some(found)))
            }
            _ => {
                info!("No lyrics found for '{} - {}'", job.artist, job.title);
                Ok(LyricsWrite::new(LyricsWriteOutcome::NotFound, None))
            }
        }
    }

    /// Replace a song's lyrics with lyrics someone chose. Only where Octo may write: where the
    /// song has no lyrics, or only Octo's; lyrics the owner put there are never touched.
    pub async fn replace(
        &self,
        audio_path: &Path,
        chosen: &LyricsResult,
        ct: &CancellationToken,
    ) -> anyhow::Result<bool> {
        let (gate_parts, _) = self.gate_parts();
        gate_parts
            .gate
            .run_root(|mut unlocked| async move {
                self.replace_unlocked(&mut unlocked, audio_path, chosen, ct).await
            })
            .await
    }

    /// Replace a song's lyrics using an existing `&mut Unlocked` root capability. When wired to
    /// `PlacementGate`, acquires `MusicRoot` passes and `LocksRef::write_share()` inside
    /// `outer_loop`, parking on closed roots until recovery or cancellation.
    pub async fn replace_unlocked(
        &self,
        unlocked: &mut Unlocked,
        audio_path: &Path,
        chosen: &LyricsResult,
        ct: &CancellationToken,
    ) -> anyhow::Result<bool> {
        if !chosen.has_synced() && !chosen.has_plain() {
            return Ok(false);
        }
        let (gate_parts, wired) = self.gate_parts();
        // Outside tests a writer with no gate of its own takes the same loop over its stand-in
        // gate, so no write nests a second share of the write lock inside this one.
        if !wired && cfg!(test) {
            if !audio_path.exists() {
                return Ok(false);
            }
            let _share = if self.write_gate.get().is_some() {
                gate_parts.locks.write.read(unlocked.loan()).await
            } else {
                LocksRef::from_unlocked(unlocked).write_share().await
            };
            let has = self.song_lyrics(audio_path);
            if has.place != SongLyricsPlace::None && !has.octos {
                return Ok(false);
            }
            let Some(journal) = self.undo.get() else {
                return self.save(audio_path, chosen, None, ct).await;
            };
            let run_id = super::lyrics_library_job::new_run_id();
            let record = |path: &Path, kind: &str, before: Option<&str>| -> anyhow::Result<()> {
                Ok(journal.record(&path.to_string_lossy(), kind, before, &run_id)?)
            };
            return self.save(audio_path, chosen, Some(&record), ct).await;
        }
        let cancel = GateCancel::none().with_run(ct.clone());
        let mut state = self;
        loop {
            match gate_parts
                .gate
                .outer_loop(
                    unlocked,
                    TargetSet::music_root(),
                    &cancel,
                    &mut state,
                    |locks, passes, this| {
                        let this = *this;
                        let audio_path = audio_path.to_path_buf();
                        let chosen = chosen.clone();
                        let ct = ct.clone();
                        let child_passes = passes.for_child();
                        Box::pin(async move {
                            let _share = locks.write_share().await;
                            this.replace_with_pass(&child_passes, &audio_path, &chosen, &ct)
                                .await
                                .map_err(gated_to_exit)
                        })
                    },
                )
                .await
            {
                LoopOutcome::Done(wrote) => return Ok(wrote),
                LoopOutcome::GateClosed(wait) => {
                    let park = Park::new((), wait.ticket);
                    tokio::select! {
                        _ = park.wait() => {}
                        () = ct.cancelled() => return Ok(false),
                    }
                }
                LoopOutcome::JudgedError(err) => return Err(err),
                LoopOutcome::GateCancelled | LoopOutcome::TakenBack => return Ok(false),
            }
        }
    }

    /// Pass-gated [`Self::replace`]: reads and writes lyrics files and tags through `passes`,
    /// recording any undo entry asynchronously through `LyricsUndoJournal::record_async`.
    pub async fn replace_with_pass(
        &self,
        passes: &PassSet,
        audio_path: &Path,
        chosen: &LyricsResult,
        _ct: &CancellationToken,
    ) -> Result<bool, GatedFsError> {
        if !chosen.has_synced() && !chosen.has_plain() {
            return Ok(false);
        }
        let allowed = {
            let child = passes.for_child();
            let tags = Arc::clone(&self.tags);
            let audio_path = audio_path.to_path_buf();
            gated_fs::run_blocking(move || {
                if !gated_fs::exists(&child, &audio_path)? {
                    return Ok(false);
                }
                let has = song_lyrics_for_tags_with_pass(tags.as_ref(), &child, &audio_path)?;
                Ok(has.place == SongLyricsPlace::None || has.octos)
            })
            .await?
        };
        if !allowed {
            return Ok(false);
        }
        let undo = self
            .undo
            .get()
            .map(|journal| (Arc::clone(journal), super::lyrics_library_job::new_run_id()));
        self.save_with_pass(passes, audio_path, chosen, undo.as_ref())
            .await
    }

    async fn save_with_pass(
        &self,
        passes: &PassSet,
        audio_path: &Path,
        found: &LyricsResult,
        undo: Option<&(Arc<LyricsUndoJournal>, String)>,
    ) -> Result<bool, GatedFsError> {
        let stem = song_lyrics::stem(audio_path);
        let save_to = self.save_to();
        let inside = if save_to != LyricsSaveTo::BESIDE {
            let child = passes.for_child();
            let tags = Arc::clone(&self.tags);
            let path = audio_path.to_path_buf();
            gated_fs::run_blocking(move || may_write_inside_for_tags_with_pass(tags.as_ref(), &child, &path))
                .await?
        } else {
            false
        };
        let beside = save_to != LyricsSaveTo::INSIDE || !inside;
        let mut saved = false;
        if inside {
            if let Some((journal, run_id)) = undo {
                let before = {
                    let child = passes.for_child();
                    let tags = Arc::clone(&self.tags);
                    let path = audio_path.to_path_buf();
                    gated_fs::run_blocking(move || {
                        tag_lyrics_for_tags_with_pass(tags.as_ref(), &child, &path)
                    })
                    .await?
                };
                journal
                    .record_async(
                        &audio_path.to_string_lossy(),
                        LyricsUndoJournal::INSIDE,
                        before.as_deref(),
                        run_id,
                    )
                    .await
                    .map_err(|source| GatedFsError::UnrootedIo {
                        op: "lyrics_undo_record",
                        path: audio_path.to_path_buf(),
                        source,
                    })?;
            }
            let wrote_inside = {
                let child = passes.for_child();
                let tags = Arc::clone(&self.tags);
                let path = audio_path.to_path_buf();
                let found = found.clone();
                gated_fs::run_blocking(move || {
                    write_inside_for_tags_with_pass(tags.as_ref(), &child, &path, &found)
                })
                .await?
            };
            if wrote_inside {
                saved = true;
                self.scan_soon();
            }
        }
        if beside {
            let timed = found.has_synced();
            let target = with_suffix(&stem, if timed { ".lrc" } else { ".txt" });
            let read_before = undo.is_some();
            let (allow_beside, before) = {
                let child = passes.for_child();
                let stem_owned = stem.clone();
                let target_owned = target.clone();
                gated_fs::run_blocking(move || {
                    if !may_write_beside_with_pass(&child, &stem_owned, timed)? {
                        return Ok((false, None));
                    }
                    let before = if read_before && gated_fs::exists(&child, &target_owned)? {
                        let bytes = gated_fs::read(&child, &target_owned)?;
                        Some(utf8_text(&bytes))
                    } else {
                        None
                    };
                    Ok((true, before))
                })
                .await?
            };
            if allow_beside {
                if let Some((journal, run_id)) = undo {
                    journal
                        .record_async(
                            &target.to_string_lossy(),
                            LyricsUndoJournal::BESIDE,
                            before.as_deref(),
                            run_id,
                        )
                        .await
                        .map_err(|source| GatedFsError::UnrootedIo {
                            op: "lyrics_undo_record",
                            path: target.clone(),
                            source,
                        })?;
                }
                Self::write_file_with_pass(passes, &stem, found).await?;
                saved = true;
            }
        }
        Ok(saved)
    }

    /// Save lyrics someone picked on the lyrics page, where LYRICS_SAVE_TO says and Octo may
    /// write, telling `record` what each write replaces (path, kind, what was there) before it
    /// happens. False when there was nowhere Octo may write.
    pub async fn save_chosen(
        &self,
        audio_path: &Path,
        found: &LyricsResult,
        record: UndoRecord<'_>,
        ct: &CancellationToken,
    ) -> anyhow::Result<bool> {
        self.save(audio_path, found, Some(record), ct).await
    }

    /// Save lyrics where LYRICS_SAVE_TO says, replacing only Octo's own. Where that is not
    /// allowed (inside a song whose tags hold someone else's lyrics), they go beside it
    /// instead, which takes nothing away. False when there was nowhere to put them.
    async fn save(
        &self,
        audio_path: &Path,
        found: &LyricsResult,
        record: Option<UndoRecord<'_>>,
        ct: &CancellationToken,
    ) -> anyhow::Result<bool> {
        let (parts, wired) = self.gate_parts();
        #[cfg(test)]
        if !wired {
            return self.save_raw(audio_path, found, record).await;
        }
        #[cfg(not(test))]
        let _ = wired;
        let stem = song_lyrics::stem(audio_path);
        let save_to = self.save_to();
        let inside = save_to != LyricsSaveTo::BESIDE && self.may_write_inside(audio_path);
        let beside = save_to != LyricsSaveTo::INSIDE || !inside;
        let mut saved = false;
        if inside {
            if let Some(record) = record {
                record(
                    audio_path,
                    LyricsUndoJournal::INSIDE,
                    self.tag_lyrics(audio_path).as_deref(),
                )?;
            }
            let tags = Arc::clone(&self.tags);
            let (path, chosen) = (audio_path.to_path_buf(), found.clone());
            let wrote = on_music_passes(&parts, ct, move |passes| {
                write_inside_for_tags_with_pass(tags.as_ref(), passes, &path, &chosen)
            })
            .await;
            match wrote {
                Ok(Some(true)) => {
                    saved = true;
                    self.scan_soon();
                }
                Ok(_) => {}
                Err(error) => warn!("Could not write lyrics inside {}: {error}", audio_path.display()),
            }
        }
        if beside && song_lyrics::may_write_beside(&stem, found.has_synced()) {
            let target = with_suffix(&stem, if found.has_synced() { ".lrc" } else { ".txt" });
            if let Some(record) = record {
                let before = if target.exists() {
                    Some(tokio::fs::read(&target).await.map(|bytes| utf8_text(&bytes))?)
                } else {
                    None
                };
                record(&target, LyricsUndoJournal::BESIDE, before.as_deref())?;
            }
            let chosen = found.clone();
            if on_music_passes(&parts, ct, move |passes| {
                Self::write_file_sync(passes, &stem, &chosen)
            })
            .await?
            .is_none()
            {
                return Ok(saved);
            }
            saved = true;
        }
        Ok(saved)
    }

    /// [`Self::save`] for a writer with no gate of its own: only test writers.
    #[cfg(test)]
    async fn save_raw(
        &self,
        audio_path: &Path,
        found: &LyricsResult,
        record: Option<UndoRecord<'_>>,
    ) -> anyhow::Result<bool> {
        let stem = song_lyrics::stem(audio_path);
        let save_to = self.save_to();
        let inside = save_to != LyricsSaveTo::BESIDE && self.may_write_inside(audio_path);
        let beside = save_to != LyricsSaveTo::INSIDE || !inside;
        let mut saved = false;
        if inside {
            if let Some(record) = record {
                record(
                    audio_path,
                    LyricsUndoJournal::INSIDE,
                    self.tag_lyrics(audio_path).as_deref(),
                )?;
            }
            if self.write_inside(audio_path, found) {
                saved = true;
                self.scan_soon();
            }
        }
        if beside && song_lyrics::may_write_beside(&stem, found.has_synced()) {
            let target = with_suffix(&stem, if found.has_synced() { ".lrc" } else { ".txt" });
            if let Some(record) = record {
                let before = if target.exists() {
                    Some(tokio::fs::read(&target).await.map(|bytes| utf8_text(&bytes))?)
                } else {
                    None
                };
                record(&target, LyricsUndoJournal::BESIDE, before.as_deref())?;
            }
            Self::write_file(&stem, found).await?;
            saved = true;
        }
        Ok(saved)
    }

    /// Put back what one Save replaced. A file Octo added is removed, and only while it is
    /// still Octo's; lyrics in a song's tags go back only while the tags hold Octo's. False when
    /// the file has changed since, and was left alone.
    pub async fn restore_gated(self: &Arc<Self>, entry: &LyricsUndoEntry, ct: &CancellationToken) -> bool {
        let (parts, _) = self.gate_parts();
        let this = Arc::clone(self);
        let entry = entry.clone();
        match on_music_passes(&parts, ct, move |passes| this.restore_with_pass(passes, &entry)).await {
            Ok(Some(restored)) => restored,
            Ok(None) => false,
            Err(error) => {
                warn!("Could not put back lyrics: {error}");
                false
            }
        }
    }

    #[cfg(test)]
    pub fn restore(&self, entry: &LyricsUndoEntry) -> bool {
        let path = Path::new(&entry.path);
        let restored = (|| -> anyhow::Result<bool> {
            if entry.kind == LyricsUndoJournal::INSIDE {
                if !path.exists() || !self.may_write_inside(path) {
                    return Ok(false);
                }
                self.tags.write_lyrics(path, entry.before.as_deref())?;
                self.scan_soon();
                return Ok(true);
            }
            let ours = if ends_with_ignore_case(&entry.path, ".lrc") {
                Self::is_octos(path)
            } else {
                path.exists()
            };
            if !ours {
                return Ok(false);
            }
            match &entry.before {
                None => std::fs::remove_file(path)?,
                Some(before) => std::fs::write(path, before.as_bytes())?,
            }
            Ok(true)
        })();
        restored.unwrap_or_else(|error| {
            warn!("Could not put back the lyrics of {}: {error}", entry.path);
            false
        })
    }

    /// Whether a .lrc opens with Octo's own mark.
    pub fn is_octos(lrc_path: &Path) -> bool {
        song_lyrics::is_octos(lrc_path)
    }

    /// The tags seam the writer reads and writes songs through, which the library job reads
    /// songs through too.
    pub fn tags(&self) -> &Arc<dyn LyricsTagAccess> {
        &self.tags
    }

    /// What the song has now, with the tags read through the seam.
    pub fn song_lyrics(&self, audio_path: &Path) -> SongLyrics {
        let inside = self.tags.read_lyrics(audio_path).ok().flatten();
        song_lyrics::of_with_tag_lyrics(audio_path, inside.as_deref())
    }

    /// Pass-gated [`Self::song_lyrics`]: inspects sidecars and tags through `passes`.
    pub fn song_lyrics_with_pass(
        &self,
        passes: &PassSet,
        audio_path: &Path,
    ) -> Result<SongLyrics, GatedFsError> {
        song_lyrics_for_tags_with_pass(self.tags.as_ref(), passes, audio_path)
    }

    /// Pass-gated audio duration lookup in whole seconds.
    pub fn duration_seconds_with_pass(
        &self,
        passes: &PassSet,
        audio_path: &Path,
    ) -> Result<Option<i32>, GatedFsError> {
        self.tags.duration_seconds_with_pass(passes, audio_path)
    }

    /// Pass-gated [`Self::restore`]: restores one undo entry through `passes`.
    pub fn restore_with_pass(&self, passes: &PassSet, entry: &LyricsUndoEntry) -> Result<bool, GatedFsError> {
        let path = Path::new(&entry.path);
        if entry.kind == LyricsUndoJournal::INSIDE {
            if !gated_fs::exists(passes, path)? || !self.may_write_inside_with_pass(passes, path)? {
                return Ok(false);
            }
            match self
                .tags
                .write_lyrics_with_pass(passes, path, entry.before.as_deref())?
            {
                Ok(()) => {
                    self.scan_soon();
                    return Ok(true);
                }
                Err(error) => {
                    warn!("Could not put back the lyrics of {}: {error}", entry.path);
                    return Ok(false);
                }
            }
        }
        let ours = if ends_with_ignore_case(&entry.path, ".lrc") {
            is_octos_with_pass(passes, path)?
        } else {
            gated_fs::exists(passes, path)?
        };
        if !ours {
            return Ok(false);
        }
        let res = match &entry.before {
            None => gated_fs::remove_file(passes, path),
            Some(before) => gated_fs::write_atomic(passes, path, before.as_bytes()).map(|_| ()),
        };
        match res {
            Ok(()) => Ok(true),
            Err(err) if is_gate_or_lost_disk(&err) => Err(err),
            Err(error) => {
                warn!("Could not put back the lyrics of {}: {error}", entry.path);
                Ok(false)
            }
        }
    }

    fn may_write_inside_with_pass(&self, passes: &PassSet, audio_path: &Path) -> Result<bool, GatedFsError> {
        may_write_inside_for_tags_with_pass(self.tags.as_ref(), passes, audio_path)
    }

    async fn write_file_with_pass(
        passes: &PassSet,
        stem: &Path,
        found: &LyricsResult,
    ) -> Result<(), GatedFsError> {
        let (child, stem, found) = (passes.for_child(), stem.to_path_buf(), found.clone());
        gated_fs::run_blocking(move || Self::write_file_sync(&child, &stem, &found)).await
    }

    /// The .lrc (synced) or .txt (plain) beside the song, through `passes`, on the calling thread.
    fn write_file_sync(passes: &PassSet, stem: &Path, found: &LyricsResult) -> Result<(), GatedFsError> {
        let (target, content) = if found.has_synced() {
            let text = found.synced.as_deref().unwrap_or("").replace("\r\n", "\n");
            (
                with_suffix(stem, ".lrc"),
                format!("{OCTO_MARK}\n{}\n", text.trim()),
            )
        } else {
            let text = found.plain.as_deref().unwrap_or("").replace("\r\n", "\n");
            (with_suffix(stem, ".txt"), format!("{}\n", text.trim()))
        };
        gated_fs::write_atomic(passes, &target, content.as_bytes()).map(|_| ())
    }

    /// Whether Octo may write inside the song: the tags hold no lyrics, or Octo's.
    fn may_write_inside(&self, audio_path: &Path) -> bool {
        match self.tags.read_lyrics(audio_path) {
            Ok(Some(text)) if !is_null_or_white_space(Some(&text)) => SongLyrics::is_octos_text(&text),
            Ok(_) => true,
            Err(_) => false,
        }
    }

    /// `ReadTagLyrics`: the lyrics in the tags, None when there are none or they cannot be read.
    fn tag_lyrics(&self, audio_path: &Path) -> Option<String> {
        self.tags
            .read_lyrics(audio_path)
            .ok()
            .flatten()
            .filter(|text| !text.is_empty())
    }

    /// UTF-8 without a byte order mark, written atomically via a sibling temp file and refusing
    /// symlink targets so a pooled or redirected sidecar is never overwritten in place.
    #[cfg(test)]
    async fn write_file(stem: &Path, found: &LyricsResult) -> io::Result<()> {
        let (target, content) = if found.has_synced() {
            let text = found.synced.as_deref().unwrap_or("").replace("\r\n", "\n");
            (
                with_suffix(stem, ".lrc"),
                format!("{OCTO_MARK}\n{}\n", text.trim()),
            )
        } else {
            let text = found.plain.as_deref().unwrap_or("").replace("\r\n", "\n");
            (with_suffix(stem, ".txt"), format!("{}\n", text.trim()))
        };
        if let Ok(meta) = tokio::fs::symlink_metadata(&target).await
            && meta.file_type().is_symlink()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Refusing to write lyrics sidecar through a symlink.",
            ));
        }
        static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = target.as_os_str().to_os_string();
        tmp_name.push(format!(".octo-tmp-{}-{seq}", std::process::id()));
        let tmp = PathBuf::from(tmp_name);
        if let Err(err) = tokio::fs::write(&tmp, content.as_bytes()).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }
        if let Err(err) = tokio::fs::rename(&tmp, &target).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err);
        }
        Ok(())
    }

    /// The lyrics in the song's own tags, marked as Octo's. False when the file could not be
    /// written.
    #[cfg(test)]
    fn write_inside(&self, audio_path: &Path, found: &LyricsResult) -> bool {
        let text = if found.has_synced() {
            found.synced.as_deref()
        } else {
            found.plain.as_deref()
        }
        .unwrap_or("")
        .replace("\r\n", "\n");
        match self
            .tags
            .write_lyrics(audio_path, Some(&format!("{OCTO_MARK}\n{}", text.trim())))
        {
            Ok(()) => true,
            Err(error) => {
                warn!("Could not write lyrics inside {}: {error}", audio_path.display());
                false
            }
        }
    }

    /// Navidrome reads a song's tags only when it scans, so one scan is asked for a little
    /// after lyrics are written inside, once for a run of them.
    fn scan_soon(&self) {
        let Some(library) = self.library.get().cloned() else {
            return;
        };
        if self.scan_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let pending = self.scan_pending.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            pending.store(false, Ordering::SeqCst);
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(Self::SCAN_DELAY).await;
            pending.store(false, Ordering::SeqCst);
            // The answer is only whether a scan started, which nothing here needs.
            library.trigger_library_scan(false).await;
        });
    }

    /// Queues `job` again after the retry delay, keeping its age, so it follows the moves made
    /// meanwhile. A try again the full queue has no room for is dropped, counted and its age let
    /// go of.
    fn retry_later(&self, job: LyricsJob, age: u64, stopping: CancellationToken) {
        let (sender, remap, dropped, delay) = (
            self.sender.clone(),
            self.remap.clone(),
            self.dropped_retries.clone(),
            self.retry_delay,
        );
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(delay) => {
                    let path = job.audio_path.clone();
                    if sender.try_send(Queued { job, age }).is_err() {
                        dropped.fetch_add(1, Ordering::SeqCst);
                        remap.release(age);
                        warn!(
                            "The lyrics queue was full, so {} was not looked up again",
                            path.display()
                        );
                    }
                }
                // Shutting down.
                () = stopping.cancelled() => remap.release(age),
            }
        });
    }
}

fn song_lyrics_for_tags_with_pass(
    tags: &dyn LyricsTagAccess,
    passes: &PassSet,
    audio_path: &Path,
) -> Result<SongLyrics, GatedFsError> {
    let stem = song_lyrics::stem(audio_path);
    let lrc = with_suffix(&stem, ".lrc");
    if gated_fs::exists(passes, &lrc)? {
        let text = read_text_with_pass(passes, &lrc)?;
        let octos = text.as_deref().is_some_and(first_line_is_octos);
        return Ok(SongLyrics::new(
            SongLyricsPlace::Beside,
            SongLyrics::timing_of(text.as_deref()),
            octos,
            false,
        ));
    }
    let txt = with_suffix(&stem, ".txt");
    if gated_fs::exists(passes, &txt)? {
        let text = read_text_with_pass(passes, &txt)?;
        return Ok(SongLyrics::new(
            SongLyricsPlace::Beside,
            SongLyrics::timing_of(text.as_deref()),
            false,
            false,
        ));
    }
    if has_other_lyrics_file_with_pass(passes, &stem)? {
        return Ok(SongLyrics::new(
            SongLyricsPlace::Beside,
            SongLyrics::timing_of(None),
            false,
            true,
        ));
    }
    let inside = tags.read_lyrics_with_pass(passes, audio_path)?.ok().flatten();
    let Some(inside) = inside.filter(|text| !is_null_or_white_space(Some(text))) else {
        return Ok(SongLyrics::NOTHING);
    };
    Ok(SongLyrics::new(
        SongLyricsPlace::Inside,
        SongLyrics::timing_of(Some(&inside)),
        SongLyrics::is_octos_text(&inside),
        false,
    ))
}

fn may_write_inside_for_tags_with_pass(
    tags: &dyn LyricsTagAccess,
    passes: &PassSet,
    audio_path: &Path,
) -> Result<bool, GatedFsError> {
    match tags.read_lyrics_with_pass(passes, audio_path)? {
        Ok(Some(text)) if !is_null_or_white_space(Some(&text)) => Ok(SongLyrics::is_octos_text(&text)),
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

fn tag_lyrics_for_tags_with_pass(
    tags: &dyn LyricsTagAccess,
    passes: &PassSet,
    audio_path: &Path,
) -> Result<Option<String>, GatedFsError> {
    Ok(tags
        .read_lyrics_with_pass(passes, audio_path)?
        .ok()
        .flatten()
        .filter(|text| !text.is_empty()))
}

fn write_inside_for_tags_with_pass(
    tags: &dyn LyricsTagAccess,
    passes: &PassSet,
    audio_path: &Path,
    found: &LyricsResult,
) -> Result<bool, GatedFsError> {
    let text = if found.has_synced() {
        found.synced.as_deref()
    } else {
        found.plain.as_deref()
    }
    .unwrap_or("")
    .replace("\r\n", "\n");
    match tags.write_lyrics_with_pass(passes, audio_path, Some(&format!("{OCTO_MARK}\n{}", text.trim())))? {
        Ok(()) => Ok(true),
        Err(error) => {
            warn!("Could not write lyrics inside {}: {error}", audio_path.display());
            Ok(false)
        }
    }
}

fn is_gate_or_lost_disk(err: &GatedFsError) -> bool {
    err.is_stale() || err.is_needs_gate() || err.as_root_file().is_some_and(RootFileError::is_lost_disk)
}

fn gated_to_exit(err: GatedFsError) -> Exit {
    match err {
        GatedFsError::Stale(target) => Exit::Stale(target),
        GatedFsError::NeedsGate(target) => Exit::NeedsGate(target),
        other => Exit::Judge(other.into_anyhow()),
    }
}

fn first_line_is_octos(text: &str) -> bool {
    let first = text.split(['\r', '\n']).next().unwrap_or("");
    first.trim().trim_start_matches('\u{FEFF}') == OCTO_MARK
}

fn read_text_with_pass(passes: &PassSet, path: &Path) -> Result<Option<String>, GatedFsError> {
    match gated_fs::read(passes, path) {
        Ok(bytes) => Ok(Some(utf8_text(&bytes))),
        Err(err) if is_gate_or_lost_disk(&err) => Err(err),
        Err(_) => Ok(None),
    }
}

fn is_octos_with_pass(passes: &PassSet, lrc_path: &Path) -> Result<bool, GatedFsError> {
    Ok(read_text_with_pass(passes, lrc_path)?
        .as_deref()
        .is_some_and(first_line_is_octos))
}

fn has_other_lyrics_file_with_pass(passes: &PassSet, stem: &Path) -> Result<bool, GatedFsError> {
    for extension in SongLyrics::OTHER_EXTENSIONS {
        if gated_fs::exists(passes, with_suffix(stem, extension))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn may_write_beside_with_pass(passes: &PassSet, stem: &Path, timed: bool) -> Result<bool, GatedFsError> {
    if has_other_lyrics_file_with_pass(passes, stem)? {
        return Ok(false);
    }
    let lrc = with_suffix(stem, ".lrc");
    if timed {
        return Ok(!gated_fs::exists(passes, &lrc)? || is_octos_with_pass(passes, &lrc)?);
    }
    Ok(!gated_fs::exists(passes, &lrc)? && !gated_fs::exists(passes, with_suffix(stem, ".txt"))?)
}

/// Whether `s` ends with `suffix`, ignoring case.
fn ends_with_ignore_case(s: &str, suffix: &str) -> bool {
    let count = suffix.chars().count();
    let Some((start, _)) = s.char_indices().rev().nth(count.saturating_sub(1)) else {
        return false;
    };
    count > 0 && eq_ignore_case(&s[start..], suffix)
}

fn with_suffix(stem: &Path, suffix: &str) -> PathBuf {
    let mut path: OsString = stem.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// The text as UTF-8: a byte order mark skipped, bytes that are not UTF-8 as U+FFFD.
fn utf8_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
#[path = "lyrics_sidecar_writer_tests.rs"]
mod tests;
