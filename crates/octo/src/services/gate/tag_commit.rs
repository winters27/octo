//! The one way Octo writes tags into a music file. A write picks the least invasive tier that
//! fits, records a durable intent first, backs up what it will overwrite, and reports the change
//! to the library through the door before it answers.

use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use octo_media::tags::{Format, TagCommitter, TagError, TagFile};
use parking_lot::{Condvar, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::file_lock::{FileLocks, FileWriteGuard, StreamRegistry, StreamWait, audio_start};
use super::gated_fs::{self, FileId, FileStat, GateAccess, GatedFsError, MusicFile, PassSet};
use super::tag_journal::{Step, TagIntent, TagJournal, Tier};

/// The words a person sees when a tag write cannot go ahead.
pub mod words {
    pub const NO_DATA_SPACE: &str =
        "There isn't enough free space in Octo's data folder to keep a safe copy of this file.";
    pub const NO_MUSIC_SPACE: &str = "There isn't enough free space to save this file.";
    pub const NOT_SAFE: &str = "Octo couldn't save these tags safely, so the file was left as it was.";
    pub const PLAYING: &str = "This song is playing somewhere. Try again when it stops.";
    pub const TOO_LARGE: &str = "This file is too large for Octo to edit safely.";
    pub const OUTSIDE_LINK: &str =
        "This song is a link to a file outside your libraries, so Octo can't edit it.";
    pub const UNSUPPORTED: &str = "Octo can't edit tags in this file type yet.";
    pub const SAVED_NOT_LISTED: &str = "Saved. The library shows the change after its next scan.";
    pub const OWNER_KEPT: &str =
        "Octo can't save this file without changing its owner, so it was left as it was.";
    pub const NOT_WRITABLE: &str = "Octo isn't allowed to change this file, so it was left as it was.";
}

const MAX_SIZE: u64 = 1 << 30;
const MUSIC_HEADROOM: u64 = 64 * 1024 * 1024;
const DATA_HEADROOM_SMALL: u64 = 16 * 1024 * 1024;
const DATA_HEADROOM_FULL: u64 = 256 * 1024 * 1024;
const MP3_LEAD: u64 = 4096;

/// Free space on the disk holding a folder. Tests set it.
pub trait FreeSpace: Send + Sync {
    fn available(&self, dir: &Path) -> io::Result<u64>;
}

pub struct RealFreeSpace;

impl FreeSpace for RealFreeSpace {
    fn available(&self, dir: &Path) -> io::Result<u64> {
        #[cfg(unix)]
        {
            let stat = rustix::fs::statvfs(dir).map_err(io::Error::from)?;
            Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(u64::MAX)
        }
    }
}

/// What a copy must still be after its tags are saved: readable by Octo's own extractor, the
/// same codec, and the same length within a tenth of a second.
pub trait CopyCheck: Send + Sync {
    fn same_audio(
        &self,
        original: &mut dyn ReadSeek,
        copy: &mut dyn ReadSeek,
        path: &Path,
    ) -> Result<(), String>;
}

/// The extractor's handle trait (`Read + Seek + Send`), so `CopyCheck::same_audio` hands its handles
/// straight to the extractor. Every handle the funnel passes is `Send`.
pub use octo_library::read::ReadSeek;

/// The library side a commit reports to. `report::retagged` implements it in Octo mode.
pub trait RetagDoor: Send + Sync {
    /// The other library paths that are hard links to the file at `dev`/`ino`.
    fn links_of(&self, path: &Path, dev: u64, ino: u64) -> Vec<PathBuf>;
    /// Marks the next report for `path` with `stat` as already handled.
    fn mark(&self, path: &Path, stat: &FileStat);
    /// The file at each path was rewritten; `before` is its stat before the write. Runs the door
    /// commit and returns when the library holds the new tags.
    fn retagged(&self, paths: &[PathBuf], before: &FileStat) -> Result<(), String>;
    /// [`RetagDoor::retagged`] for an interrupted write that recovery finished on behalf of `run`,
    /// the id its intent recorded, so a door that files commits by run can file this one under it. By
    /// default the commit is filed like any other.
    fn retagged_for_run(&self, run: &str, paths: &[PathBuf], before: &FileStat) -> Result<(), String> {
        let _ = run;
        self.retagged(paths, before)
    }
    /// Asks the library to read each path again on its next pass, after [`RetagDoor::retagged`]
    /// failed for a file already written. By default nothing is asked.
    fn read_again(&self, paths: &[PathBuf]) {
        let _ = paths;
    }
}

/// The funnel's setup, kept on the gate's write hooks.
pub struct TagCommitEnv {
    pub journal: Arc<dyn TagJournal>,
    pub locks: Arc<FileLocks>,
    pub streams: Arc<StreamRegistry>,
    pub check: Arc<dyn CopyCheck>,
    pub space: Arc<dyn FreeSpace>,
    pub door: Option<Arc<dyn RetagDoor>>,
    /// How long a write in place waits for streams of the file to end.
    pub stream_wait: Duration,
    pub cancel: CancellationToken,
}

/// How a commit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Committed {
    Unchanged,
    Written(Tier),
}

/// Why a commit did not write. `Display` is the sentence a person sees.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("{}", words::NO_DATA_SPACE)]
    NoDataSpace,
    #[error("{}", words::NO_MUSIC_SPACE)]
    NoMusicSpace,
    #[error("{}", words::NOT_SAFE)]
    NotSafe(String),
    #[error("{}", words::PLAYING)]
    Playing,
    #[error("{}", words::TOO_LARGE)]
    TooLarge,
    #[error("{}", words::OUTSIDE_LINK)]
    OutsideLink,
    #[error("{}", words::UNSUPPORTED)]
    Unsupported,
    /// The file was written, and the library did not take the change yet; its next pass reads it.
    #[error("{}", words::SAVED_NOT_LISTED)]
    SavedNotListed(String),
    /// A new copy can't keep the file's owner, and the file itself refuses Octo's writes.
    #[error("{}", words::OWNER_KEPT)]
    OwnerKept,
    /// The file refuses Octo's writes, in a tier that keeps the file.
    #[error("{}", words::NOT_WRITABLE)]
    NotWritable,
    /// Something else keeps the song, with the words that say who.
    #[error("{0}")]
    Kept(&'static str),
    #[error("{0}")]
    Tags(#[from] TagError),
    #[error("{0}")]
    Gate(#[from] GatedFsError),
    #[error("{0}")]
    Io(#[from] io::Error),
}

impl CommitError {
    /// The error as the tag layer carries it back through [`TagCommitter`].
    pub fn into_tag_error(self) -> TagError {
        match self {
            CommitError::Tags(e) => e,
            CommitError::Io(e) => TagError::Io(e),
            CommitError::Kept(why) => TagError::Refused(why),
            other => TagError::Unsupported(other.to_string()),
        }
    }
}

/// The committer for callers holding a pass set.
pub struct GatedTagCommitter<'p> {
    passes: &'p PassSet,
    run: String,
}

impl<'p> GatedTagCommitter<'p> {
    pub fn new(passes: &'p PassSet) -> Self {
        Self {
            passes,
            run: new_run_id(),
        }
    }

    /// One committer for many files of one run: their temp copies and backups share `run`.
    pub fn of_run(passes: &'p PassSet, run: impl Into<String>) -> Self {
        Self {
            passes,
            run: run.into(),
        }
    }
}

impl TagCommitter for GatedTagCommitter<'_> {
    fn commit(
        &self,
        path: &Path,
        apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
    ) -> Result<(), TagError> {
        match commit_tags(self.passes, &self.run, path, apply) {
            Ok(_) | Err(CommitError::SavedNotListed(_)) => Ok(()),
            Err(error) => Err(error.into_tag_error()),
        }
    }
}

/// Saves straight onto one of Octo's own staged copies, which no library holds yet. Download
/// placement uses it.
pub struct StagedCommitter<'p>(pub &'p PassSet);

impl TagCommitter for StagedCommitter<'_> {
    fn commit(
        &self,
        path: &Path,
        apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
    ) -> Result<(), TagError> {
        let mut staged =
            gated_fs::open_staged(self.0, path).map_err(|e| TagError::Unsupported(e.to_string()))?;
        let mut tags = TagFile::open_handle(path, &mut staged)?;
        apply(&mut tags)?;
        tags.keep_id3v1_as_found(true);
        tags.save_to_handle(&mut staged)
    }
}

pub fn new_run_id() -> String {
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    )
}

/// What a run adds to the commits it makes on this thread: its own stop, which ends a wait for
/// a file's streams at once.
#[derive(Clone)]
pub struct RunScope {
    pub stop: CancellationToken,
}

thread_local! {
    static RUN_SCOPE: std::cell::RefCell<Option<RunScope>> = const { std::cell::RefCell::new(None) };
}

/// Runs `work` with `scope` applying to every commit it makes on this thread; the scope before
/// it comes back when `work` ends, also when it panics.
pub fn with_run_scope<T>(scope: RunScope, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<RunScope>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let was = self.0.take();
            RUN_SCOPE.with(|cell| *cell.borrow_mut() = was);
        }
    }
    let was = RUN_SCOPE.with(|cell| cell.borrow_mut().replace(scope));
    let _restore = Restore(was);
    work()
}

fn run_scope() -> Option<RunScope> {
    RUN_SCOPE.with(|cell| cell.borrow().clone())
}

/// A check a caller sets on its own thread for the commits it makes there. It runs before tags
/// are saved onto a full copy of a file, the step where the tag library holds the whole file in
/// memory; an error ends the commit with nothing written.
pub trait SaveGuard: Send + Sync {
    fn before_full_save(&self, format: Format, size: u64) -> Result<(), String>;
}

thread_local! {
    static SAVE_GUARD: std::cell::RefCell<Option<Arc<dyn SaveGuard>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `work` with `guard` asked by every commit `work` makes on this thread. The guard set
/// before comes back when `work` ends, also when it panics.
pub fn with_save_guard<T>(guard: Arc<dyn SaveGuard>, work: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<dyn SaveGuard>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            SAVE_GUARD.with(|slot| *slot.borrow_mut() = previous);
        }
    }
    let previous = SAVE_GUARD.with(|slot| slot.borrow_mut().replace(guard));
    let _restore = Restore(previous);
    work()
}

/// Asks this thread's save guard, if one is set. The guard is cloned out first, so a long wait
/// inside it holds no borrow of the slot.
fn check_full_save(format: Format, size: u64) -> Result<(), CommitError> {
    let guard = SAVE_GUARD.with(|slot| slot.borrow().clone());
    match guard {
        Some(guard) => guard.before_full_save(format, size).map_err(CommitError::NotSafe),
        None => Ok(()),
    }
}

fn env_of(passes: &PassSet) -> Result<Arc<TagCommitEnv>, CommitError> {
    let found = passes.write_hooks().and_then(|hooks| hooks.tags.clone());
    #[cfg(test)]
    let found = found.or_else(test_support::fallback);
    setup_or_refuse(found)
}

/// A pass set without the funnel's setup refuses every tag write.
pub(super) fn setup_or_refuse(found: Option<Arc<TagCommitEnv>>) -> Result<Arc<TagCommitEnv>, CommitError> {
    found.ok_or_else(|| CommitError::NotSafe("no tag commit setup on this pass set".into()))
}

/// The funnel's setup for tests. A test gate built without write hooks (every builder in
/// `gate::test_kit`, `standalone_parts`, `with_options`) commits through [`test_env`]'s shape,
/// so worker tests that save tags exercise the real funnel. A test that needs its own journal,
/// door or free space sets `WriteHooks { sink, tags: Some(test_env(dir)) }` or its own env.
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::Path;
    use std::sync::{Arc, LazyLock};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::{CopyCheck, ReadSeek, RealFreeSpace, TagCommitEnv};
    use crate::services::gate::file_lock::{file_locks, streams};
    use crate::services::gate::gated_fs::{MusicEvent, MusicReports, WriteHooks};
    use crate::services::gate::tag_journal::FileTagJournal;

    /// Accepts every copy: the worker tests write stand-in audio the extractor cannot read.
    struct AnyCopy;

    impl CopyCheck for AnyCopy {
        fn same_audio(
            &self,
            _original: &mut dyn ReadSeek,
            _copy: &mut dyn ReadSeek,
            _path: &Path,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    /// Drops every report.
    struct NoReports;

    impl MusicReports for NoReports {
        fn report(&self, _event: MusicEvent) {}
    }

    /// A setup with its journal and backups in `dir`, the process-wide lock and stream
    /// registry, a check that accepts every copy, real free space and no library door.
    pub(crate) fn test_env(dir: &Path) -> Arc<TagCommitEnv> {
        std::fs::create_dir_all(dir).expect("the test journal folder");
        Arc::new(TagCommitEnv {
            journal: Arc::new(FileTagJournal::open(dir).expect("the test journal")),
            locks: file_locks(),
            streams: streams(),
            check: Arc::new(AnyCopy),
            space: Arc::new(RealFreeSpace),
            door: None,
            stream_wait: Duration::from_secs(5),
            cancel: CancellationToken::new(),
        })
    }

    /// Write hooks over [`test_env`] with a sink that drops every report.
    pub(crate) fn test_hooks(dir: &Path) -> WriteHooks {
        WriteHooks {
            sink: Arc::new(NoReports),
            tags: Some(test_env(dir)),
        }
    }

    /// One shared setup for test pass sets that carry none, its journal in a folder that lives
    /// as long as the test process.
    pub(super) fn fallback() -> Option<Arc<TagCommitEnv>> {
        static SHARED: LazyLock<(tempfile::TempDir, Arc<TagCommitEnv>)> = LazyLock::new(|| {
            let dir = tempfile::tempdir().expect("the shared test journal folder");
            let env = test_env(dir.path());
            (dir, env)
        });
        Some(Arc::clone(&SHARED.1))
    }
}

#[cfg(test)]
pub(crate) use test_support::{test_env, test_hooks};

/// Files a commit or a recovery is working on in this process. A second one for the same path
/// waits, so an intent seen while holding a path is never one a live write is still making.
#[derive(Default)]
struct Busy {
    paths: Mutex<HashSet<PathBuf>>,
    freed: Condvar,
}

static BUSY: LazyLock<Busy> = LazyLock::new(Busy::default);

/// Holds a path in [`BUSY`] until dropped.
struct Working(PathBuf);

impl Working {
    /// Waits until no other commit or recovery holds `path`, then holds it. Blocks the calling
    /// thread: every commit runs on a blocking thread.
    fn hold(path: &Path) -> Working {
        let mut paths = BUSY.paths.lock();
        while paths.contains(path) {
            BUSY.freed.wait(&mut paths);
        }
        paths.insert(path.to_path_buf());
        Working(path.to_path_buf())
    }
}

impl Drop for Working {
    fn drop(&mut self) {
        BUSY.paths.lock().remove(&self.0);
        BUSY.freed.notify_all();
    }
}

/// Finishes or undoes every intent a crash left on `path`, the step [`recover`] takes for it,
/// before a new write of `path`. The caller holds `path`.
fn recover_path(passes: &PassSet, env: &TagCommitEnv, path: &Path) -> Result<(), CommitError> {
    for (key, intent) in env.journal.open_intents()? {
        if intent.path == path {
            recover_one(passes, env, key, &intent)?;
        }
    }
    Ok(())
}

/// Commits one tag edit to the file at `path` through `passes`.
pub fn commit_tags(
    passes: &PassSet,
    run: &str,
    path: &Path,
    apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
) -> Result<Committed, CommitError> {
    let env = env_of(passes)?;
    let lstat = gated_fs::lstat(passes, path)?;
    let path = if lstat.is_symlink() {
        // A member or pool link: the file it names is edited, the link stays.
        let target = gated_fs::read_link(passes, path)?;
        let target = if target.is_absolute() {
            target
        } else {
            path.parent().unwrap_or(Path::new("/")).join(target)
        };
        if gated_fs::stat(passes, &target).is_err() {
            return Err(CommitError::OutsideLink);
        }
        target
    } else {
        path.to_path_buf()
    };
    if let Some(why) = passes.file_ops().kept(&path) {
        return Err(CommitError::Kept(why));
    }
    // One commit of a file at a time; an intent a crash left on it is settled before the new
    // write reads the file.
    let _working = Working::hold(&path);
    recover_path(passes, &env, &path)?;
    let mut before = gated_fs::stat(passes, &path)?;
    let id = file_id(&mut before, &path)?;
    if before.size > MAX_SIZE {
        return Err(CommitError::TooLarge);
    }
    let mut reader = gated_fs::open_read(passes, &path)?;
    let mut probe = TagFile::open_handle(&path, &mut reader)?;
    let format = probe.format();
    if format == Format::Other {
        return Err(CommitError::Unsupported);
    }
    let listed = env
        .door
        .as_ref()
        .map(|door| door.links_of(&path, id.dev, id.ino))
        .unwrap_or_default();
    if let Some(why) = listed.iter().find_map(|link| passes.file_ops().kept(link)) {
        return Err(CommitError::Kept(why));
    }

    if matches!(format, Format::Flac | Format::Mpeg) {
        drop(probe);
        if let Some(done) = tier_region(passes, &env, run, &path, &before, format, &mut reader, apply)? {
            return finish(&env, passes, &path, &listed, &before, done);
        }
        reader.seek(SeekFrom::Start(0))?;
        probe = TagFile::open_handle(&path, &mut reader)?;
    }
    drop(probe);
    drop(reader);

    // A full copy beside the file, saved and verified, decides between tiers Runs, Rename and
    // InPlace.
    let parent = path.parent().unwrap_or(Path::new("/"));
    if env.space.available(parent)? < before.size.saturating_add(MUSIC_HEADROOM) {
        return Err(CommitError::NoMusicSpace);
    }
    check_full_save(format, before.size)?;
    let temp = parent.join(
        env.journal
            .temp_name(run, id.ino, EDIT_SEQ.fetch_add(1, Ordering::Relaxed)),
    );
    // The copy's intent is on disk before the copy is, so a stop anywhere from here on leaves
    // start-up recovery a copy to remove. Every way out ends it through `end_copy`.
    let staged = env
        .journal
        .begin_copy(&intent(Tier::Rename, run, &path, &before, Some(&temp), &[], &[]))?;
    let result = copy_tiers(passes, &env, run, &path, &before, &temp, listed, format, apply);
    end_copy(passes, &env, staged, &temp);
    let (done, links) = result?;
    finish(&env, passes, &path, &links, &before, done)
}

/// The full-copy tiers: a copy beside the file, saved and verified, decides between tiers Runs,
/// Rename and InPlace. The caller has begun the copy's intent and ends it after this returns,
/// whatever it returns. Answers how the commit ended and the links the library is told of: the
/// door's list as it is for a write that keeps the file, the links that still hold the file once
/// the choice between Rename and InPlace read them.
#[allow(clippy::too_many_arguments)]
fn copy_tiers(
    passes: &PassSet,
    env: &TagCommitEnv,
    run: &str,
    path: &Path,
    before: &FileStat,
    temp: &Path,
    listed: Vec<PathBuf>,
    format: Format,
    apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
) -> Result<(Committed, Vec<PathBuf>), CommitError> {
    let (mut copy, _kind) = gated_fs::copy_for_edit(passes, path, temp)?;
    copy.seek(SeekFrom::Start(0))?;
    let mut tags = TagFile::open_handle(path, &mut copy)?;
    apply(&mut tags)?;
    tags.keep_id3v1_as_found(true);
    tags.save_to_handle(&mut copy)?;
    copy.file().sync_all()?;
    let mut original = gated_fs::open_read(passes, path)?;
    copy.seek(SeekFrom::Start(0))?;
    env.check
        .same_audio(&mut original, &mut copy, path)
        .map_err(CommitError::NotSafe)?;
    let copy = copy.into_music_file();
    let runs = same_length_runs(passes, path, temp, format)?;
    if matches!(runs.as_deref(), Some([])) {
        return Ok((Committed::Unchanged, listed));
    }
    if let Some(runs) = runs {
        return Ok((tier_runs(passes, env, run, path, before, temp, &runs)?, listed));
    }
    let id = before.id.expect("checked by the caller");
    let links = links_holding(passes, listed, id)?;
    if gated_fs::link_count(passes, path)? > 1 + links.len() as u64 {
        let unwritten = Unwritten::open(passes, env, path).map_err(not_writable_if_refused)?;
        return Ok((
            tier_in_place(passes, run, path, before, temp, copy, unwritten)?,
            links,
        ));
    }
    let done = match gated_fs::match_owner_and_mode(passes, &copy, before) {
        Ok(()) => tier_rename(passes, env, run, path, before, temp, &links, copy)?,
        Err(error) if error.is_refused() => {
            let unwritten = Unwritten::open(passes, env, path).map_err(owner_kept_if_refused)?;
            let done = tier_in_place(passes, run, path, before, temp, copy, unwritten)?;
            warn!(
                "Octo saved the tags of {} in place, since a new copy can't have the file's owner: {}",
                path.display(),
                error.io
            );
            done
        }
        Err(error) => return Err(CommitError::Io(error.io)),
    };
    Ok((done, links))
}

/// Ends a copy's intent: removes the staged copy, then the intent, in that order. A copy that
/// is already gone (renamed onto the file) needs no removal. A copy that cannot be removed keeps
/// its intent, so start-up recovery removes it.
fn end_copy(passes: &PassSet, env: &TagCommitEnv, key: u64, temp: &Path) {
    match gated_fs::remove_file(passes, temp) {
        Ok(()) => {}
        Err(err) if err.is_not_found() => {}
        Err(err) => {
            warn!(
                "Octo could not remove its edit copy {}, and removes it at the next start: {err}",
                temp.display()
            );
            return;
        }
    }
    if let Err(err) = env.journal.done(key) {
        warn!(
            "Octo could not close the edit intent for {}: {err}",
            temp.display()
        );
    }
}

/// Removes an intent's staged copy, and only a copy: a file Octo named `.octo-edit-*` in the
/// edited file's own folder. A journal row that names anything else removes nothing. A copy
/// that is already gone is fine; a copy that cannot be removed is an error, so the intent stays
/// open for the next recovery.
fn remove_own_copy(passes: &PassSet, intent: &TagIntent) -> Result<(), CommitError> {
    let Some(temp) = &intent.temp else {
        return Ok(());
    };
    let own_name = temp
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".octo-edit-"));
    if !own_name || temp.parent() != intent.path.parent() {
        warn!(
            "Octo left {} alone: it is not one of its edit copies",
            temp.display()
        );
        return Ok(());
    }
    match gated_fs::remove_file(passes, temp) {
        Ok(()) => Ok(()),
        Err(err) if err.is_not_found() => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The exclusive side of file `id` for a write in place (tiers Region and Runs, and their
/// recovery): waits at most `env.stream_wait` for readers that hold the shared side, and gives up
/// on the app's stop.
fn exclusive_for(env: &TagCommitEnv, id: FileId) -> Result<FileWriteGuard, CommitError> {
    let stop = wait_stop(env);
    env.locks
        .exclusive(id.dev, id.ino, env.stream_wait, &stop)
        .map_err(wait_error)
}

/// The stop a wait for a file's readers ends on: the run's own stop inside [`with_run_scope`],
/// the app's otherwise.
fn wait_stop(env: &TagCommitEnv) -> CancellationToken {
    run_scope().map_or_else(|| env.cancel.clone(), |scope| scope.stop)
}

/// Tier InPlace's exclusive side (and its recovery's): taken once no stream of the file is open,
/// with the same wait and stop.
fn exclusive_idle_for(env: &TagCommitEnv, id: FileId) -> Result<FileWriteGuard, CommitError> {
    let stop = wait_stop(env);
    env.locks
        .exclusive_when_idle(&env.streams, id.dev, id.ino, env.stream_wait, &stop)
        .map_err(wait_error)
}

fn wait_error(wait: StreamWait) -> CommitError {
    match wait {
        StreamWait::TimedOut => CommitError::Playing,
        StreamWait::Cancelled => CommitError::NotSafe("cancelled".into()),
    }
}

struct Unwritten<'e> {
    env: &'e TagCommitEnv,
    writer: Option<MusicFile>,
    key: Option<u64>,
}

impl<'e> Unwritten<'e> {
    fn open(passes: &PassSet, env: &'e TagCommitEnv, path: &Path) -> Result<Self, GatedFsError> {
        Ok(Self {
            env,
            writer: Some(gated_fs::open_read_write(passes, path)?),
            key: None,
        })
    }

    fn begin_backed_up(
        &mut self,
        planned: &TagIntent,
        suffix: &str,
        backup: &mut dyn Read,
    ) -> Result<(), CommitError> {
        let key = self.env.journal.begin(planned)?;
        self.key = Some(key);
        self.env.journal.write_backup(key, suffix, backup)?;
        self.env.journal.step(key, Step::BackedUp)?;
        Ok(())
    }

    fn writing(mut self) -> (MusicFile, u64) {
        let writer = self.writer.take().expect("opened by Unwritten::open");
        let key = self.key.take().expect("begun before the first byte");
        (writer, key)
    }
}

impl Drop for Unwritten<'_> {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.close_unwritten();
        }
        if let Some(key) = self.key.take()
            && let Err(err) = self.env.journal.done(key)
        {
            warn!(
                "Octo could not close a tag write it stopped before its first byte, and closes it at the next edit of the file or the next start: {err}"
            );
        }
    }
}

fn open_refused(error: &GatedFsError) -> bool {
    error.as_root_file().is_some_and(|file| file.is_refused())
}

fn owner_kept_if_refused(error: GatedFsError) -> CommitError {
    if open_refused(&error) {
        CommitError::OwnerKept
    } else {
        CommitError::Gate(error)
    }
}

fn not_writable_if_refused(error: GatedFsError) -> CommitError {
    if open_refused(&error) {
        CommitError::NotWritable
    } else {
        CommitError::Gate(error)
    }
}

/// A process-unique number in every edit copy's name, so two commits of files that share an inode
/// number (or a system whose key is a path hash) never pick the same name.
static EDIT_SEQ: AtomicU64 = AtomicU64::new(0);

/// The device and inode the file's lock and intent are keyed by. A Unix stat always has them; a
/// stat without them there is a file Octo cannot write safely. Elsewhere the key is the lock's
/// own fallback, device 0 and a hash of the canonical path, and it is stored into `before` so the
/// intent and the tiers read the same key.
pub(super) fn file_id(before: &mut FileStat, path: &Path) -> Result<FileId, CommitError> {
    if let Some(id) = before.id {
        return Ok(id);
    }
    #[cfg(unix)]
    {
        let _ = path;
        Err(CommitError::NotSafe("the file has no device and inode".into()))
    }
    #[cfg(not(unix))]
    {
        use std::hash::{Hash, Hasher};
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut hasher = std::hash::DefaultHasher::new();
        canonical.hash(&mut hasher);
        let id = FileId {
            dev: 0,
            ino: hasher.finish(),
        };
        before.id = Some(id);
        Ok(id)
    }
}

fn finish(
    env: &TagCommitEnv,
    _passes: &PassSet,
    path: &Path,
    links: &[PathBuf],
    before: &FileStat,
    done: Committed,
) -> Result<Committed, CommitError> {
    if done == Committed::Unchanged {
        return Ok(done);
    }
    if let Some(door) = &env.door {
        let mut paths = vec![path.to_path_buf()];
        paths.extend(links.iter().cloned());
        if let Err(error) = door.retagged(&paths, before) {
            warn!(
                "Octo saved the tags of {}, and the library takes the change at its next scan: {error}",
                path.display()
            );
            door.read_again(&paths);
            return Err(CommitError::SavedNotListed(error));
        }
    }
    Ok(done)
}

/// The tag region of a FLAC or MP3, edited in a small copy in memory. Answers None when the
/// edit does not fit in the region as it is.
#[allow(clippy::too_many_arguments)]
fn tier_region(
    passes: &PassSet,
    env: &TagCommitEnv,
    run: &str,
    path: &Path,
    before: &FileStat,
    format: Format,
    reader: &mut std::fs::File,
    apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
) -> Result<Option<Committed>, CommitError> {
    let is_flac = format == Format::Flac;
    let total = before.size;
    let (region_end, tail) = find_region(reader, total, is_flac)?;
    // A tag header that claims more bytes than the file holds before its ID3v1 tail is not
    // edited in place; the full-copy tiers handle it.
    if region_end > tail.unwrap_or(total) {
        return Ok(None);
    }
    let lead = if is_flac { 0 } else { MP3_LEAD };
    let mut mini = read_at(reader, 0, (region_end + lead).min(tail.unwrap_or(total)))?;
    if is_flac {
        mini.push(0);
    }
    let tail_bytes = match tail {
        Some(at) => read_at(reader, at, 128)?,
        None => Vec::new(),
    };
    mini.extend_from_slice(&tail_bytes);
    let mini_len = mini.len();
    let mut cursor = io::Cursor::new(mini);
    let mut tags = TagFile::open_handle(path, &mut cursor)?;
    apply(&mut tags)?;
    tags.keep_id3v1_as_found(true);
    let old = cursor.get_ref().clone();
    tags.save_to_handle(&mut cursor)?;
    let out = cursor.into_inner();
    let new_end = if is_flac {
        out.len() as u64 - 1
    } else {
        id3v2_end(&out)
    };
    if out.len() != mini_len || new_end != region_end {
        return Ok(None);
    }
    let region = region_end as usize;
    let tail_changed = tail.is_some() && out[out.len() - 128..] != old[old.len() - 128..];
    if out[..region] == old[..region] && !tail_changed {
        return Ok(Some(Committed::Unchanged));
    }
    let mut runs = vec![(0u64, region_end)];
    if let Some(at) = tail {
        runs.push((at, 128));
    }
    let mut backup = old[..region].to_vec();
    backup.extend_from_slice(&tail_bytes);
    if env.space.available(env.journal.backup_dir())? < backup.len() as u64 + DATA_HEADROOM_SMALL {
        return Err(CommitError::NoDataSpace);
    }
    let id = before.id.expect("checked by the caller");
    let mut unwritten = Unwritten::open(passes, env, path).map_err(not_writable_if_refused)?;
    unwritten.begin_backed_up(
        &intent(Tier::Region, run, path, before, None, &[], &runs),
        "region",
        &mut backup.as_slice(),
    )?;
    let _guard = exclusive_for(env, id)?;
    let (mut writer, key) = unwritten.writing();
    let mut new_bytes = out[..region].to_vec();
    if tail.is_some() {
        new_bytes.extend_from_slice(&out[out.len() - 128..]);
    }
    if let Err(err) = write_runs(&mut writer, &runs, &new_bytes) {
        restore_runs(&mut writer, &runs, &backup)?;
        env.journal.done(key)?;
        return Err(CommitError::NotSafe(err.to_string()));
    }
    let after = writer.sync_and_stat()?;
    if let Some(door) = &env.door {
        door.mark(path, &after);
    }
    writer.close()?;
    env.journal.done(key)?;
    Ok(Some(Committed::Written(Tier::Region)))
}

/// Same length, and every differing byte lies below the audio: the differing runs. None when
/// the lengths differ or a byte at or after the audio start differs.
fn same_length_runs(
    passes: &PassSet,
    path: &Path,
    temp: &Path,
    format: Format,
) -> Result<Option<Vec<(u64, u64)>>, CommitError> {
    let mut a = gated_fs::open_read(passes, path)?;
    let mut b = gated_fs::open_read(passes, temp)?;
    let (la, lb) = (a.metadata()?.len(), b.metadata()?.len());
    if la != lb {
        return Ok(None);
    }
    let audio = audio_start(&mut a, format, la)?;
    a.seek(SeekFrom::Start(0))?;
    let mut runs: Vec<(u64, u64)> = Vec::new();
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    let mut at = 0u64;
    while at < la {
        let n = ((la - at) as usize).min(ba.len());
        a.read_exact(&mut ba[..n])?;
        b.read_exact(&mut bb[..n])?;
        for i in 0..n {
            if ba[i] != bb[i] {
                let off = at + i as u64;
                if off >= audio {
                    return Ok(None);
                }
                match runs.last_mut() {
                    Some((start, len)) if *start + *len == off => *len += 1,
                    _ => runs.push((off, 1)),
                }
            }
        }
        at += n as u64;
    }
    Ok(Some(runs))
}

fn tier_runs(
    passes: &PassSet,
    env: &TagCommitEnv,
    run: &str,
    path: &Path,
    before: &FileStat,
    temp: &Path,
    runs: &[(u64, u64)],
) -> Result<Committed, CommitError> {
    let id = before.id.expect("checked by the caller");
    let mut original = gated_fs::open_read(passes, path)?;
    let mut copy = gated_fs::open_read(passes, temp)?;
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for &(at, len) in runs {
        old.extend(read_at(&mut original, at, len)?);
        new.extend(read_at(&mut copy, at, len)?);
    }
    if env.space.available(env.journal.backup_dir())? < old.len() as u64 + DATA_HEADROOM_SMALL {
        return Err(CommitError::NoDataSpace);
    }
    let mut unwritten = Unwritten::open(passes, env, path).map_err(not_writable_if_refused)?;
    unwritten.begin_backed_up(
        &intent(Tier::Runs, run, path, before, None, &[], runs),
        "region",
        &mut old.as_slice(),
    )?;
    let _guard = exclusive_for(env, id)?;
    let (mut writer, key) = unwritten.writing();
    if let Err(err) = write_runs(&mut writer, runs, &new) {
        restore_runs(&mut writer, runs, &old)?;
        env.journal.done(key)?;
        return Err(CommitError::NotSafe(err.to_string()));
    }
    let after = writer.sync_and_stat()?;
    if let Some(door) = &env.door {
        door.mark(path, &after);
    }
    writer.close()?;
    env.journal.done(key)?;
    Ok(Committed::Written(Tier::Runs))
}

#[allow(clippy::too_many_arguments)]
fn tier_rename(
    passes: &PassSet,
    env: &TagCommitEnv,
    run: &str,
    path: &Path,
    before: &FileStat,
    temp: &Path,
    links: &[PathBuf],
    copy: MusicFile,
) -> Result<Committed, CommitError> {
    let after = copy.sync_and_stat()?;
    drop(copy);
    let mut planned = intent(Tier::Rename, run, path, before, Some(temp), links, &[]);
    planned.temp_dev = after.id.map(|id| id.dev);
    planned.temp_ino = after.id.map(|id| id.ino);
    let key = env.journal.begin(&planned)?;
    if let Some(door) = &env.door {
        door.mark(path, &after);
    }
    gated_fs::rename(passes, temp, path)?;
    env.journal.step(key, Step::Renamed)?;
    repoint_links(passes, path, links)?;
    sync_parents(passes, path, links);
    env.journal.done(key)?;
    Ok(Committed::Written(Tier::Rename))
}

fn repoint_links(passes: &PassSet, path: &Path, links: &[PathBuf]) -> Result<(), CommitError> {
    for link in links {
        let mut staged = link.as_os_str().to_os_string();
        staged.push(".octo-edit-link");
        let staged = PathBuf::from(staged);
        let _ = gated_fs::remove_file(passes, &staged);
        gated_fs::hard_link(passes, path, &staged)?;
        gated_fs::rename(passes, &staged, link)?;
    }
    Ok(())
}

fn sync_parents(passes: &PassSet, path: &Path, links: &[PathBuf]) {
    for p in std::iter::once(path).chain(links.iter().map(PathBuf::as_path)) {
        if let Some(parent) = p.parent() {
            let _ = gated_fs::sync_dir(passes, parent);
        }
    }
}

fn tier_in_place(
    passes: &PassSet,
    run: &str,
    path: &Path,
    before: &FileStat,
    temp: &Path,
    mut copy: MusicFile,
    mut unwritten: Unwritten<'_>,
) -> Result<Committed, CommitError> {
    let env = unwritten.env;
    let id = before.id.expect("checked by the caller");
    if env.space.available(env.journal.backup_dir())? < before.size.saturating_add(DATA_HEADROOM_FULL) {
        return Err(CommitError::NoDataSpace);
    }
    let mut original = gated_fs::open_read(passes, path)?;
    unwritten.begin_backed_up(
        &intent(Tier::InPlace, run, path, before, Some(temp), &[], &[]),
        "orig",
        &mut original,
    )?;
    let _guard = exclusive_idle_for(env, id)?;
    let (mut writer, key) = unwritten.writing();
    let written = (|| -> io::Result<()> {
        copy.seek(SeekFrom::Start(0))?;
        writer.seek(SeekFrom::Start(0))?;
        io::copy(&mut copy, &mut writer)?;
        writer.set_len(copy.metadata()?.len())?;
        writer.sync_all()
    })();
    if let Err(err) = written {
        let mut backup = env.journal.read_backup(key, "orig")?;
        writer.seek(SeekFrom::Start(0))?;
        io::copy(&mut backup, &mut writer)?;
        writer.set_len(before.size)?;
        writer.sync_all()?;
        env.journal.done(key)?;
        return Err(CommitError::NotSafe(err.to_string()));
    }
    let after = writer.sync_and_stat()?;
    if let Some(door) = &env.door {
        door.mark(path, &after);
    }
    writer.close()?;
    drop(copy);
    env.journal.done(key)?;
    Ok(Committed::Written(Tier::InPlace))
}

/// Start-up recovery: every intent left by a crash is finished or undone before any new write.
/// A Rename past its rename finishes forward; a Rename before it drops the copy; the in-place
/// tiers put their backups back, unless the file changed since. An intent with a path whose root
/// has no pass in `passes` is left open for a call with passes that reach it.
pub fn recover(passes: &PassSet, env: &TagCommitEnv) -> Result<Recovered, CommitError> {
    let mut done = Recovered::default();
    // Paths whose later intents wait, because an earlier one on the path could not be settled.
    let mut held: Vec<PathBuf> = Vec::new();
    for (key, intent) in env.journal.open_intents()? {
        if !reaches(passes, &intent) {
            continue;
        }
        if held.contains(&intent.path) {
            continue;
        }
        let _working = Working::hold(&intent.path);
        // A commit of the same file may have settled this intent while this waited.
        if !env.journal.open_intents()?.iter().any(|(open, _)| *open == key) {
            continue;
        }
        match recover_one(passes, env, key, &intent) {
            Ok(()) => done.settled += 1,
            Err(error) if stops_the_pass(&error) => return Err(error),
            Err(error) => {
                warn!(
                    "Octo left an interrupted tag write of {} for the next start or the next edit of that file: {error}",
                    intent.path.display()
                );
                if !done.left.contains(&intent.path) {
                    done.left.push(intent.path.clone());
                }
                // A staged copy that stays holds nothing back: the intents after it restore from
                // their own backups, never from the copy.
                if !is_copy_intent(&intent) {
                    held.push(intent.path.clone());
                }
            }
        }
    }
    Ok(done)
}

/// Whether an intent is a staged copy's own (begun by `commit_tags` before the copy exists): a
/// Rename still at `Begun` with no copy id recorded. A tier's own Rename intent records the id.
fn is_copy_intent(intent: &TagIntent) -> bool {
    intent.tier == Tier::Rename && intent.step == Step::Begun && intent.temp_dev.is_none()
}

/// What one recovery pass did: how many intents it settled, and each path it left open because
/// one of its intents could not be settled.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    pub settled: usize,
    pub left: Vec<PathBuf>,
}

/// Whether a recovery error is about a whole root (its pass is stale or missing, or its disk is
/// gone), so the pass stops, rather than about one file.
fn stops_the_pass(error: &CommitError) -> bool {
    match error {
        CommitError::Gate(GatedFsError::Stale(_) | GatedFsError::NeedsGate(_)) => true,
        CommitError::Gate(GatedFsError::RootFile(err)) => err.is_lost_disk(),
        _ => false,
    }
}

/// Finishes or undoes one intent and removes it from the journal.
fn recover_one(
    passes: &PassSet,
    env: &TagCommitEnv,
    key: u64,
    intent: &TagIntent,
) -> Result<(), CommitError> {
    match (intent.tier, intent.step) {
        (Tier::Rename, Step::Renamed) => finish_rename(passes, env, intent)?,
        (Tier::Rename, _) => {
            // With the new file's id recorded, a rename that landed before its step was
            // recorded is seen on the path and finished forward.
            let landed = match new_id(intent) {
                Some(id) => holds(passes, &intent.path, id)?,
                None => false,
            };
            if landed {
                finish_rename(passes, env, intent)?;
            } else {
                remove_own_copy(passes, intent)?;
            }
        }
        (Tier::Region | Tier::Runs, Step::BackedUp) => {
            let mut backup = Vec::new();
            env.journal.read_backup(key, "region")?.read_to_end(&mut backup)?;
            // The same exclusive side the write took, so no reader sees half-restored
            // bytes. A wait that ends early leaves the intent for the next try.
            let _guard = exclusive_for(
                env,
                FileId {
                    dev: intent.dev,
                    ino: intent.ino,
                },
            )?;
            // A region write keeps the file's length, so a different length is a later write.
            if still_written_file(passes, intent, true)? {
                let mut writer = gated_fs::open_read_write(passes, &intent.path)?;
                restore_runs(&mut writer, &intent.runs, &backup)?;
            }
        }
        (Tier::InPlace, Step::BackedUp) => {
            let mut backup = env.journal.read_backup(key, "orig")?;
            // Tier 4's own lock: once no stream of the file is open.
            let _guard = exclusive_idle_for(
                env,
                FileId {
                    dev: intent.dev,
                    ino: intent.ino,
                },
            )?;
            // A torn whole-file write may have changed the length, so only the file is checked.
            if still_written_file(passes, intent, false)? {
                let mut writer = gated_fs::open_read_write(passes, &intent.path)?;
                writer.seek(SeekFrom::Start(0))?;
                io::copy(&mut backup, &mut writer)?;
                writer.set_len(intent.size)?;
                writer.sync_all()?;
            }
            remove_own_copy(passes, intent)?;
        }
        (_, _) => remove_own_copy(passes, intent)?,
    }
    env.journal.done(key)?;
    Ok(())
}

/// Whether the file an intent wrote is still at its path: the same device and inode and, with
/// `same_size`, the same length. A file replaced, grown or cut since, or gone, is left as it is
/// with a logged note, so recovery never puts old bytes over a newer write.
fn still_written_file(passes: &PassSet, intent: &TagIntent, same_size: bool) -> Result<bool, CommitError> {
    let mut now = match gated_fs::lstat(passes, &intent.path) {
        Ok(stat) => stat,
        Err(err) if err.is_not_found() => {
            warn!(
                "Octo left an interrupted tag write of {} alone: the file is gone",
                intent.path.display()
            );
            return Ok(false);
        }
        Err(err) => return Err(err.into()),
    };
    let id = file_id(&mut now, &intent.path)?;
    let same =
        id == FileId {
            dev: intent.dev,
            ino: intent.ino,
        } && (!same_size || now.size == intent.size);
    if !same {
        warn!(
            "Octo left an interrupted tag write of {} alone: the file changed after the stop",
            intent.path.display()
        );
    }
    Ok(same)
}

/// Every path an intent names: the file, its staged copy and its links.
fn intent_paths(intent: &TagIntent) -> impl Iterator<Item = &PathBuf> {
    std::iter::once(&intent.path)
        .chain(intent.temp.iter())
        .chain(intent.links.iter())
}

/// Whether `passes` hold the pass every path of `intent` needs. Each path belongs to its longest
/// matching root, so a pool inside the music folder needs the pool's pass, and a path outside
/// every root is not reached.
fn reaches(passes: &PassSet, intent: &TagIntent) -> bool {
    intent_paths(intent).all(|path| match passes.roots().match_path(path) {
        gated_fs::RootMatch::Under { target, .. } => passes.get(target).is_some(),
        gated_fs::RootMatch::Outside { .. } | gated_fs::RootMatch::Escaped { .. } => false,
    })
}

/// Whether some path of `intent` lies under the Family pool's root (by longest match, as
/// [`reaches`] reads it), so only passes over both roots can settle it.
pub fn needs_pool(passes: &PassSet, intent: &TagIntent) -> bool {
    intent_paths(intent).any(|path| passes.roots().target_of(path) == Some(gated_fs::Target::Pool))
}

/// The staged copy's id an intent recorded, when it recorded one.
fn new_id(intent: &TagIntent) -> Option<FileId> {
    Some(FileId {
        dev: intent.temp_dev?,
        ino: intent.temp_ino?,
    })
}

/// The library's links of the file that still hold file `id`. A path that holds another file by
/// now is left out, so a commit never puts the edited song there. A system without inode numbers
/// cannot tell links apart and keeps every one.
fn links_holding(passes: &PassSet, links: Vec<PathBuf>, id: FileId) -> Result<Vec<PathBuf>, CommitError> {
    if !cfg!(unix) {
        return Ok(links);
    }
    let mut held = Vec::with_capacity(links.len());
    for link in links {
        if holds(passes, &link, id)? {
            held.push(link);
        }
    }
    Ok(held)
}

/// Whether `path` holds the file `id` now. A path that is gone holds nothing.
fn holds(passes: &PassSet, path: &Path, id: FileId) -> Result<bool, CommitError> {
    match gated_fs::lstat(passes, path) {
        Ok(stat) => Ok(stat.id == Some(id)),
        Err(err) if err.is_not_found() => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Finishes a Rename whose rename landed: the links still on the old file move to the new one
/// and the door re-reads every path, filing the commit under the intent's run. With the new
/// file's id recorded, a path that holds something else by now is left as it is, and so is every
/// link when the edited path does.
fn finish_rename(passes: &PassSet, env: &TagCommitEnv, intent: &TagIntent) -> Result<(), CommitError> {
    let links: Vec<PathBuf> = match new_id(intent) {
        None => intent.links.clone(),
        Some(id) => {
            if !holds(passes, &intent.path, id)? {
                return Ok(());
            }
            let old = FileId {
                dev: intent.dev,
                ino: intent.ino,
            };
            let mut on_old = Vec::new();
            for link in &intent.links {
                if holds(passes, link, old)? {
                    on_old.push(link.clone());
                }
            }
            on_old
        }
    };
    repoint_links(passes, &intent.path, &links)?;
    sync_parents(passes, &intent.path, &links);
    if let Some(door) = &env.door {
        let before = FileStat::from_metadata(None);
        let mut paths = vec![intent.path.clone()];
        paths.extend(intent.links.iter().cloned());
        door.retagged_for_run(&intent.run, &paths, &before)
            .map_err(CommitError::NotSafe)?;
    }
    Ok(())
}

fn intent(
    tier: Tier,
    run: &str,
    path: &Path,
    before: &FileStat,
    temp: Option<&Path>,
    links: &[PathBuf],
    runs: &[(u64, u64)],
) -> TagIntent {
    let id = before.id.expect("checked by the caller");
    TagIntent {
        tier,
        run: run.to_string(),
        path: path.to_path_buf(),
        dev: id.dev,
        ino: id.ino,
        size: before.size,
        temp: temp.map(Path::to_path_buf),
        links: links.to_vec(),
        runs: runs.to_vec(),
        step: Step::Begun,
        temp_dev: None,
        temp_ino: None,
    }
}

fn write_runs<W: Write + Seek>(writer: &mut W, runs: &[(u64, u64)], bytes: &[u8]) -> io::Result<()> {
    let mut from = 0usize;
    for &(at, len) in runs {
        writer.seek(SeekFrom::Start(at))?;
        writer.write_all(&bytes[from..from + len as usize])?;
        from += len as usize;
    }
    writer.flush()
}

fn restore_runs(writer: &mut MusicFile, runs: &[(u64, u64)], backup: &[u8]) -> io::Result<()> {
    write_runs(writer, runs, backup)?;
    writer.sync_all()
}

fn read_at<R: Read + Seek>(reader: &mut R, at: u64, len: u64) -> io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(at))?;
    let mut bytes = vec![0u8; len as usize];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Where a FLAC's metadata or an MP3's ID3v2 tag ends, and where an MP3's ID3v1 tag starts.
fn find_region<R: Read + Seek>(reader: &mut R, total: u64, is_flac: bool) -> io::Result<(u64, Option<u64>)> {
    let mut head = [0u8; 10];
    reader.seek(SeekFrom::Start(0))?;
    reader.read_exact(&mut head)?;
    let mut position = 0u64;
    if &head[..3] == b"ID3" {
        let size = head[6..10].iter().fold(0u64, |s, b| (s << 7) | u64::from(*b));
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        position = 10 + size + footer;
    }
    if !is_flac {
        let tail = if total >= 128 {
            let mut marker = [0u8; 3];
            reader.seek(SeekFrom::Start(total - 128))?;
            reader.read_exact(&mut marker)?;
            (&marker == b"TAG").then_some(total - 128)
        } else {
            None
        };
        return Ok((position, tail));
    }
    position += 4;
    loop {
        let mut block = [0u8; 4];
        reader.seek(SeekFrom::Start(position))?;
        reader.read_exact(&mut block)?;
        let size = u64::from(block[1]) << 16 | u64::from(block[2]) << 8 | u64::from(block[3]);
        position += 4 + size;
        if block[0] & 0x80 != 0 || position >= total {
            return Ok((position.min(total), None));
        }
    }
}

fn id3v2_end(bytes: &[u8]) -> u64 {
    if bytes.len() >= 10 && &bytes[..3] == b"ID3" {
        let size = bytes[6..10].iter().fold(0u64, |s, b| (s << 7) | u64::from(*b));
        let footer = if bytes[5] & 0x10 != 0 { 10 } else { 0 };
        10 + size + footer
    } else {
        0
    }
}

/// Runs `work` on a blocking thread under fresh music-root passes from `parts`, parking while
/// the root is closed. None when `cancel` fires or the gate is taken back.
pub async fn on_music_passes<T, F>(
    parts: &super::GateParts,
    cancel: &CancellationToken,
    work: F,
) -> anyhow::Result<Option<T>>
where
    T: Send + 'static,
    F: Fn(&PassSet) -> Result<T, GatedFsError> + Send + Sync + 'static,
{
    on_passes(parts, super::TargetSet::music_root(), cancel, work).await
}

/// [`on_music_passes`] over `targets`: the music root, the Family pool, or both.
pub async fn on_passes<T, F>(
    parts: &super::GateParts,
    targets: super::TargetSet,
    cancel: &CancellationToken,
    work: F,
) -> anyhow::Result<Option<T>>
where
    T: Send + 'static,
    F: Fn(&PassSet) -> Result<T, GatedFsError> + Send + Sync + 'static,
{
    use super::{Exit, GateCancel, LoopOutcome};
    let work = Arc::new(work);
    let gate = Arc::clone(&parts.gate);
    let gate_cancel = GateCancel::none().with_run(cancel.clone());
    gate.clone()
        .run_root(|mut unlocked| async move {
            let mut state = ();
            loop {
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
                                    .map_err(|err| match err {
                                        GatedFsError::Stale(target) => Exit::Stale(target),
                                        GatedFsError::NeedsGate(target) => Exit::NeedsGate(target),
                                        other => Exit::Judge(other.into_anyhow()),
                                    })
                            })
                        },
                    )
                    .await;
                match outcome {
                    LoopOutcome::Done(value) => return Ok(Some(value)),
                    LoopOutcome::GateClosed(wait) => {
                        let park = octo_gate_ticket::Park::new((), wait.ticket);
                        tokio::select! {
                            _ = park.wait() => {}
                            () = cancel.cancelled() => return Ok(None),
                        }
                    }
                    LoopOutcome::JudgedError(err) => return Err(err),
                    LoopOutcome::GateCancelled | LoopOutcome::TakenBack => return Ok(None),
                }
            }
        })
        .await
}

/// What one start-up recovery pass answers: None when it was cancelled or the gate was taken back.
pub type RecoveryPass = anyhow::Result<Option<Result<Recovered, CommitError>>>;

/// Start-up recovery order. `music` is the music folder's pass with whether an open intent is
/// left after it that [`needs_pool`]; `both` runs only when one is left and Family is on with a
/// pool folder set (`family_on`), so a server with Family off never waits on a second root. A
/// music pass that stopped on a write it could not settle still goes on to `both`, since the pool
/// intents are separate files. Answers each pass that ran.
pub async fn recover_in_order<B, F>(
    music: anyhow::Result<Option<(Result<Recovered, CommitError>, bool)>>,
    family_on: bool,
    both: B,
) -> (RecoveryPass, Option<RecoveryPass>)
where
    B: FnOnce() -> F,
    F: std::future::Future<Output = RecoveryPass>,
{
    let go_on = family_on && matches!(music, Ok(Some((_, true))));
    let first = music.map(|done| done.map(|(handled, _)| handled));
    if !go_on {
        return (first, None);
    }
    if let Ok(Some(Err(error))) = &first {
        warn!(
            "Octo could not finish every interrupted tag write in the music folder, and goes on to the Family folder: {error}"
        );
    }
    (first, Some(both().await))
}
