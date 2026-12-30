//! The one way Octo writes tags into a music file. A write picks the least invasive tier that
//! fits, records a durable intent first, backs up what it will overwrite, and reports the change
//! to the library through the door before it answers.

use std::collections::{HashSet, VecDeque};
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
    #[error("Octo kept the original song but couldn't save its tags.")]
    OriginalKept,
    #[error("Octo couldn't confirm the song in the library.")]
    SongUnconfirmed,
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

/// Commits one tag edit to the file at `path` through `passes`.
pub fn commit_tags(
    passes: &PassSet,
    run: &str,
    path: &Path,
    apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
) -> Result<Committed, CommitError> {
    let env = env_of(passes)?;
    // A previous rename may have taken the name away. Give its intent a chance to restore it.
    let is_link = match gated_fs::lstat(passes, path) {
        Ok(stat) => stat.is_symlink(),
        Err(err) if err.is_not_found() && passes.roots().target_of(path).is_some() => false,
        Err(err) => return Err(err.into()),
    };
    let path = if is_link {
        // A link that appeared in place of an interrupted edit is not permission to edit
        // its target. Resolve ordinary member links only once the name itself is clear.
        let _working = Working::hold(path);
        recover_path(passes, &env, path, None)?;
        // A member or pool link: the file it names is edited, the link stays.
        let target = gated_fs::read_link(passes, path)?;
        let target = if target.is_absolute() {
            target
        } else {
            path.parent().unwrap_or(Path::new("/")).join(target)
        };
        if let Err(err) = gated_fs::stat(passes, &target)
            && !(err.is_not_found() && passes.roots().target_of(&target).is_some())
        {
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
    recover_path(passes, &env, &path, None)?;
    if gated_fs::lstat(passes, &path)?.is_symlink() {
        return Err(CommitError::OutsideLink);
    }
    let mut reader = gated_fs::open_read(passes, &path)?;
    let mut before = FileStat::from_metadata(Some(&reader.metadata()?));
    let id = file_id(&mut before, &path)?;
    if before.size > MAX_SIZE {
        return Err(CommitError::TooLarge);
    }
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
            return finish(&env, run, &path, &listed, &before, done);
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
    // Once Rename records the verified copy it takes over cleanup: after a failed rename
    // that copy may be the only song left.
    let planned = intent(Tier::Rename, run, &path, &before, Some(&temp), &[], &[]);
    if !own_copy(&planned) {
        return Err(CommitError::SongUnconfirmed);
    }
    let mut staged = Some(env.journal.begin_copy(&planned)?);
    let result = copy_tiers(
        passes,
        &env,
        &planned,
        &mut staged,
        &before,
        listed,
        format,
        apply,
    );
    if let Some(key) = staged
        && !result.as_ref().is_err_and(stops_the_pass)
    {
        end_copy(passes, &env, key, &temp);
    }
    let (done, links) = result?;
    finish(&env, run, &path, &links, &before, done)
}

/// The full-copy tiers: a copy beside the file, saved and verified, decides between tiers Runs,
/// Rename and InPlace. Answers how the commit ended and the links the library is told of: the
/// door's list as it is for a write that keeps the file, the links that still hold the file once
/// the choice between Rename and InPlace read them.
#[allow(clippy::too_many_arguments)]
fn copy_tiers(
    passes: &PassSet,
    env: &TagCommitEnv,
    planned: &TagIntent,
    staged: &mut Option<u64>,
    before: &FileStat,
    listed: Vec<PathBuf>,
    format: Format,
    apply: &mut dyn FnMut(&mut TagFile) -> Result<(), TagError>,
) -> Result<(Committed, Vec<PathBuf>), CommitError> {
    let run = &planned.run;
    let path = &planned.path;
    let temp = planned.temp.as_deref().expect("the staged copy");
    let (mut copy, _kind) = match gated_fs::copy_for_edit(passes, path, temp) {
        Ok(copy) => copy,
        Err(err) if err.is_already_exists() => {
            // Creation is exclusive. An existing name is not our file to remove.
            env.journal.done(staged.take().expect("the copy's intent"))?;
            return Err(err.into());
        }
        Err(err) => return Err(err.into()),
    };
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
    drop(original);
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
        Ok(()) => return tier_rename(passes, env, planned.clone(), staged, links, copy),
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

/// Only a distinct sibling named `.octo-edit-*` can be the staged copy.
fn own_copy(intent: &TagIntent) -> bool {
    let Some(temp) = &intent.temp else {
        return false;
    };
    let own_name = temp
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".octo-edit-"));
    own_name && temp != &intent.path && temp.parent() == intent.path.parent()
}

fn remove_own_copy(passes: &PassSet, intent: &TagIntent) -> Result<(), CommitError> {
    let Some(temp) = &intent.temp else {
        return Ok(());
    };
    if !own_copy(intent) {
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
    run: &str,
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
        let result = if done == Committed::Written(Tier::Rename) {
            door.retagged_for_run(run, &paths, before)
        } else {
            door.retagged(&paths, before)
        };
        if let Err(error) = result {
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

fn tier_rename(
    passes: &PassSet,
    env: &TagCommitEnv,
    mut planned: TagIntent,
    staged: &mut Option<u64>,
    links: Vec<PathBuf>,
    copy: MusicFile,
) -> Result<(Committed, Vec<PathBuf>), CommitError> {
    let after = copy.sync_and_stat()?;
    drop(copy);
    if after.is_empty() || (cfg!(unix) && after.id.is_none()) {
        return Err(CommitError::NotSafe("could not stat the edit copy".into()));
    }
    planned.links = links;
    planned.temp_dev = after.id.map(|id| id.dev);
    planned.temp_ino = after.id.map(|id| id.ino);
    let key = env.journal.begin(&planned)?;
    let copy_key = staged.take().expect("the copy's intent");
    let landed = publish(passes, env, key, &planned, &after).map_err(|error| {
        warn_unsettled(&planned, &error);
        if stops_the_pass(&error) || matches!(error, CommitError::OriginalKept) {
            error
        } else {
            CommitError::SongUnconfirmed
        }
    })?;
    // A stop between the two must leave the record with the ids. A refused edit with the
    // original intact leaves its Begun tier for recovery, as for an interrupted edit.
    if let Err(err) = env.journal.done(copy_key) {
        warn_unsettled(&planned, &CommitError::Io(err));
        if landed.is_some() {
            return Err(CommitError::SongUnconfirmed);
        }
    }
    let links = landed.ok_or(CommitError::OriginalKept)?;
    env.journal.done(key).map_err(|err| {
        warn_unsettled(&planned, &CommitError::Io(err));
        CommitError::SongUnconfirmed
    })?;
    Ok((Committed::Written(Tier::Rename), links))
}

fn publish(
    passes: &PassSet,
    env: &TagCommitEnv,
    key: u64,
    planned: &TagIntent,
    after: &FileStat,
) -> Result<Option<Vec<PathBuf>>, CommitError> {
    let path = &planned.path;
    let temp = planned.temp.as_deref().expect("the staged copy");
    if cfg!(unix)
        && !gated_fs::open_regular(passes, temp)?
            .is_some_and(|(_, stat)| edited(planned, &stat, Some(after.size)))
    {
        return Err(CommitError::SongUnconfirmed);
    }
    if let Some(door) = &env.door {
        door.mark(path, after);
    }
    match gated_fs::rename(passes, temp, path) {
        Ok(_) => {
            let links = finish_rename(passes, env, key, planned, false)?;
            sync_parents(passes, path, &links)?;
            Ok(Some(links))
        }
        Err(err) => {
            warn!(
                "Octo could not rename {} onto {}: {err}",
                temp.display(),
                path.display()
            );
            let error = CommitError::Gate(err);
            if stops_the_pass(&error) {
                return Err(error);
            }
            reconcile_rename(passes, env, key, planned, Some(after.size))
        }
    }
}

fn warn_unsettled(intent: &TagIntent, error: &CommitError) {
    if let Some(temp) = &intent.temp {
        warn!(
            "Octo could not finish editing {}. Check the song and its edit copy at {} before removing either: {error}",
            intent.path.display(),
            temp.display()
        );
    }
}

/// Directory sync is best effort on disks that refuse it. Only the song's own parent decides
/// whether it is safe to drop a second name for the new file.
fn sync_parents(passes: &PassSet, path: &Path, links: &[PathBuf]) -> Result<bool, CommitError> {
    let mut synced = false;
    for p in std::iter::once(path).chain(links.iter().map(PathBuf::as_path)) {
        if let Some(parent) = p.parent() {
            match gated_fs::sync_dir(passes, parent) {
                Ok(()) => synced |= Some(parent) == path.parent(),
                Err(err) => {
                    let error = CommitError::Gate(err);
                    if stops_the_pass(&error) {
                        return Err(error);
                    }
                }
            }
        }
    }
    Ok(synced)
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

/// Start-up recovery. A path whose roots lack a pass waits for a call that reaches them all.
pub fn recover(passes: &PassSet, env: &TagCommitEnv) -> Result<Recovered, CommitError> {
    let mut done = Recovered::default();
    let mut seen = HashSet::new();
    for (_, intent) in env.journal.open_intents()? {
        if !reaches(passes, &intent) || !seen.insert(intent.path.clone()) {
            continue;
        }
        let _working = Working::hold(&intent.path);
        match recover_path(passes, env, &intent.path, Some(&mut done)) {
            Ok(()) => {}
            Err(error) if stops_the_pass(&error) => return Err(error),
            Err(error) => {
                warn!(
                    "Octo left an interrupted tag write of {} for the next start or the next edit of that file: {error}",
                    intent.path.display()
                );
                done.left.push(intent.path);
            }
        }
    }
    Ok(done)
}

/// Reread under Working. The journal lists file records before library rows, not necessarily
/// next to their tier. Settle the tiers in order before cleaning up any lone, possibly partial copy.
fn recover_path(
    passes: &PassSet,
    env: &TagCommitEnv,
    path: &Path,
    mut startup: Option<&mut Recovered>,
) -> Result<(), CommitError> {
    let (mut copies, mut tiers): (VecDeque<_>, VecDeque<_>) = env
        .journal
        .open_intents()?
        .into_iter()
        .filter(|(_, intent)| intent.path == path)
        .partition(|(_, intent)| is_copy_intent(intent));
    for (_, intent) in tiers.iter().chain(&copies) {
        if !reaches(passes, intent) {
            if startup.is_some() {
                return Ok(());
            }
            for name in intent_paths(intent) {
                if let Some(target) = passes.roots().target_of(name)
                    && passes.get(target).is_none()
                {
                    return Err(GatedFsError::NeedsGate(target).into());
                }
            }
            return Err(CommitError::SongUnconfirmed);
        }
    }
    while let Some((key, intent)) = tiers.pop_front().or_else(|| copies.pop_front()) {
        recover_one(passes, env, key, &intent).inspect_err(|error| warn_unsettled(&intent, error))?;
        // Close the weaker record first. A stop between the two must leave the recorded ids.
        if intent.tier == Tier::Rename
            && !is_copy_intent(&intent)
            && let Some(at) = copies.iter().position(|(_, copy)| {
                copy.run == intent.run
                    && copy.temp == intent.temp
                    && copy.dev == intent.dev
                    && copy.ino == intent.ino
                    && copy.size == intent.size
            })
        {
            env.journal
                .done(copies.remove(at).expect("the matching copy").0)?;
            if let Some(done) = startup.as_deref_mut() {
                done.settled += 1;
            }
        }
        env.journal.done(key)?;
        if let Some(done) = startup.as_deref_mut() {
            done.settled += 1;
        }
    }
    Ok(())
}

/// Whether an intent is a staged copy's own (begun by `commit_tags` before the copy exists): a
/// Rename still at `Begun` with no copy id recorded. A tier's own Rename intent records the id.
fn is_copy_intent(intent: &TagIntent) -> bool {
    intent.tier == Tier::Rename
        && intent.step == Step::Begun
        && intent.temp_dev.is_none()
        && intent.temp_ino.is_none()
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

/// Finishes or undoes one intent before the caller closes its records.
fn recover_one(
    passes: &PassSet,
    env: &TagCommitEnv,
    key: u64,
    intent: &TagIntent,
) -> Result<(), CommitError> {
    match (intent.tier, intent.step) {
        (Tier::Rename, _) => {
            if let Some(links) = reconcile_rename(passes, env, key, intent, None)?
                && let Some(door) = &env.door
            {
                let mut paths = vec![intent.path.clone()];
                paths.extend(links);
                door.retagged_for_run(&intent.run, &paths, &FileStat::from_metadata(None))
                    .map_err(CommitError::NotSafe)?;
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

fn original(intent: &TagIntent, stat: &FileStat) -> bool {
    original_inode(intent, stat) && stat.size == intent.size
}

fn original_inode(intent: &TagIntent, stat: &FileStat) -> bool {
    stat.id
        == Some(FileId {
            dev: intent.dev,
            ino: intent.ino,
        })
}

fn edited(intent: &TagIntent, stat: &FileStat, size: Option<u64>) -> bool {
    stat.id.is_some() && stat.id == new_id(intent) && size.is_none_or(|len| len == stat.size)
}

/// A CIFS client can assign inode numbers itself. Those numbers cannot identify an interrupted
/// edit after a remount, even when one happens to match.
fn unstable_inodes(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo")
        && let Some(mount) =
            octo_store::mount_of(&octo_store::parse_mountinfo(&text), &path.to_string_lossy())
        && matches!(mount.fstype.as_str(), "cifs" | "smb3")
    {
        return !mount.options.split(',').any(|option| option == "serverino");
    }
    let _ = path;
    false
}

/// The journal has no length for the new file. Read it as the song, not as an extensionless
/// edit copy, before restoring it or relying on an inode across a device change.
fn reparse(path: &Path, file: &mut std::fs::File) -> Result<(), CommitError> {
    if TagFile::open_handle(path, file)?.format() == Format::Other {
        return Err(CommitError::SongUnconfirmed);
    }
    file.rewind()?;
    Ok(())
}

/// A replacing rename can take the old name away even on error. A fresh open, not the errno
/// or a cached stat, decides what survived. Some answers the links to report for a landed edit;
/// None settles an edit that did not land. Only a live write knows the verified length.
fn reconcile_rename(
    passes: &PassSet,
    env: &TagCommitEnv,
    key: u64,
    recorded: &TagIntent,
    mut size: Option<u64>,
) -> Result<Option<Vec<PathBuf>>, CommitError> {
    let replay = size.is_none();
    let path = &recorded.path;
    let mut intent = recorded.clone();
    let inconsistent = recorded.temp_dev.is_some() != recorded.temp_ino.is_some()
        || recorded.temp_dev.is_some_and(|dev| dev != recorded.dev)
        || recorded.temp_ino == Some(recorded.ino);
    if replay {
        let parent = gated_fs::stat(passes, path.parent().ok_or(CommitError::SongUnconfirmed)?)?;
        if inconsistent || unstable_inodes(path) {
            // No reliable ids across this stop. Never act on a surviving file, but a
            // refusal that already removed its copy need not block the next edit.
            if let Some(temp) = &recorded.temp
                && own_copy(recorded)
                && parent.is_dir()
                && gated_fs::open_regular(passes, temp)?.is_none()
            {
                warn!(
                    "Octo left {} alone: the edit copy is gone and its file ids are uncertain",
                    path.display()
                );
                return Ok(None);
            }
            return Err(CommitError::SongUnconfirmed);
        }
        if let Some(id) = parent.id {
            intent.dev = id.dev;
            intent.temp_dev = recorded.temp_dev.map(|_| id.dev);
        }
    } else if inconsistent {
        return Err(CommitError::SongUnconfirmed);
    }
    let shifted = intent.dev != recorded.dev;
    let verified = new_id(&intent).is_some();
    let legacy = !verified && intent.step == Step::Renamed;
    let temp = intent.temp.as_deref().filter(|_| own_copy(&intent));
    let mut tried_move = false;
    let mut tried_link = false;
    loop {
        let mut destination = gated_fs::open_regular(passes, path)?;
        // The copy can be empty after a stop during creation. An InPlace write can also
        // have finished and changed the length before its copy was removed. A Rename's
        // own record, when present, always goes first.
        if replay
            && is_copy_intent(&intent)
            && let Some((file, stat)) = &mut destination
            && original_inode(&intent, stat)
        {
            if shifted || stat.size != intent.size {
                reparse(path, file)?;
            }
            drop(destination);
            if let Some(temp) = temp {
                match gated_fs::lstat(passes, temp) {
                    Ok(stat) if !stat.is_file() => return Err(CommitError::SongUnconfirmed),
                    Err(err) if !err.is_not_found() => return Err(err.into()),
                    _ => {}
                }
            }
            remove_own_copy(passes, &intent)?;
            return Ok(None);
        }
        if let Some((file, stat)) = &mut destination
            && (edited(&intent, stat, size) || legacy)
        {
            if shifted {
                if legacy {
                    return Err(CommitError::SongUnconfirmed);
                }
                reparse(path, file)?;
            }
            drop(destination);
            let links = finish_rename(passes, env, key, &intent, shifted)?;
            let synced = sync_parents(passes, path, &links)?;
            // A hard link may have landed even when the server reported an error.
            // A reused name is never ours to unlink.
            if let Some(temp) = temp
                && let Some((file, stat)) = gated_fs::open_regular(passes, temp)?
            {
                drop(file);
                if edited(&intent, &stat, size) {
                    if !gated_fs::open_regular(passes, path)?
                        .is_some_and(|(_, now)| edited(&intent, &now, Some(stat.size)))
                    {
                        return Err(CommitError::SongUnconfirmed);
                    }
                    if synced {
                        gated_fs::remove_file(passes, temp)?;
                    } else {
                        warn!(
                            "Octo saved {} but could not sync its folder, so it kept a second link at {}",
                            path.display(),
                            temp.display()
                        );
                    }
                } else {
                    warn!(
                        "Octo finished editing {} and left a different file at {} alone",
                        path.display(),
                        temp.display()
                    );
                }
            }
            return Ok(Some(links));
        }

        let copy = match temp {
            Some(temp) => gated_fs::open_regular(passes, temp)?,
            None if verified => return Err(CommitError::SongUnconfirmed),
            None => None,
        };
        let intact = destination
            .as_ref()
            .is_some_and(|(_, stat)| original(&intent, stat));
        let Some((mut file, stat)) = copy else {
            if !intact {
                warn!("Octo could not find the edit of {} or its copy", path.display());
                if !replay {
                    return Err(CommitError::SongUnconfirmed);
                }
            }
            return Ok(None);
        };
        let temp = temp.expect("an open copy has a name");
        if verified && !edited(&intent, &stat, size) {
            return Err(CommitError::SongUnconfirmed);
        }
        if let Some((mut song, _)) = destination {
            if !intact || legacy {
                return Err(CommitError::SongUnconfirmed);
            }
            if shifted {
                reparse(path, &mut song)?;
                if verified {
                    reparse(path, &mut file)?;
                    env.check
                        .same_audio(&mut song, &mut file, path)
                        .map_err(CommitError::NotSafe)?;
                }
            }
            drop((song, file));
            gated_fs::remove_file(passes, temp).map_err(|err| {
                let error = CommitError::Gate(err);
                if !replay && !stops_the_pass(&error) {
                    CommitError::OriginalKept
                } else {
                    error
                }
            })?;
            return Ok(None);
        }
        // A copy-only intent predates the save and may name a half-written file.
        if !verified || tried_link {
            return Err(CommitError::SongUnconfirmed);
        }
        if replay {
            reparse(path, &mut file)?;
            size = Some(stat.size);
        }
        drop(file);
        if let Some(why) = passes.file_ops().kept(path) {
            return Err(CommitError::Kept(why));
        }
        let moved = if !tried_move {
            tried_move = true;
            gated_fs::rename_noreplace(passes, temp, path)
        } else {
            tried_link = true;
            gated_fs::hard_link(passes, temp, path).map(|_| ())
        };
        if let Err(err) = moved {
            let error = CommitError::Gate(err);
            if stops_the_pass(&error) {
                return Err(error);
            }
            warn!(
                "Octo could not restore {} from {}: {error}",
                path.display(),
                temp.display()
            );
        }
        // Reopen after either answer, including AlreadyExists. An absent name still permits
        // the one hard-link attempt, never another replacing rename.
    }
}

/// The rename landed. Repoint only links that still open on the original file. A link already
/// moved before a stop still belongs in the door report.
fn finish_rename(
    passes: &PassSet,
    env: &TagCommitEnv,
    key: u64,
    intent: &TagIntent,
    shifted: bool,
) -> Result<Vec<PathBuf>, CommitError> {
    if intent.step != Step::Renamed {
        env.journal.step(key, Step::Renamed)?;
    }
    let mut links = Vec::new();
    for link in &intent.links {
        let mut staged = link.as_os_str().to_os_string();
        staged.push(".octo-edit-link");
        let staged = PathBuf::from(staged);
        let Some((mut file, stat)) = gated_fs::open_regular(passes, link)? else {
            // A stop after the server took the old link away can leave just its staged
            // replacement. An absent link with no such replacement stays absent.
            if restore_link(passes, intent, &staged, link)? {
                links.push(link.clone());
            }
            continue;
        };
        if edited(intent, &stat, None) {
            links.push(link.clone());
            continue;
        }
        if cfg!(unix) && !original(intent, &stat) {
            continue;
        }
        if shifted {
            reparse(&intent.path, &mut file)?;
        }
        drop(file);
        match gated_fs::open_regular(passes, &staged)? {
            Some((_, stat)) if !edited(intent, &stat, None) => return Err(CommitError::SongUnconfirmed),
            Some(_) => {}
            None => {
                gated_fs::hard_link(passes, &intent.path, &staged)?;
            }
        }
        if let Err(err) = gated_fs::rename(passes, &staged, link) {
            let error = CommitError::Gate(err);
            if stops_the_pass(&error) {
                return Err(error);
            }
            let landed = match gated_fs::open_regular(passes, link)? {
                Some((_, stat)) => edited(intent, &stat, None),
                None => restore_link(passes, intent, &staged, link)?,
            };
            if !landed {
                return Err(error);
            }
        }
        links.push(link.clone());
    }
    Ok(links)
}

/// Restore only the staged link to this edit, without replacing a racing occupant.
fn restore_link(
    passes: &PassSet,
    intent: &TagIntent,
    staged: &Path,
    link: &Path,
) -> Result<bool, CommitError> {
    if !gated_fs::open_regular(passes, staged)?.is_some_and(|(_, stat)| edited(intent, &stat, None)) {
        return Ok(false);
    }
    if let Some(why) = passes.file_ops().kept(link) {
        return Err(CommitError::Kept(why));
    }
    if let Err(err) = gated_fs::rename_noreplace(passes, staged, link) {
        let error = CommitError::Gate(err);
        if stops_the_pass(&error) {
            return Err(error);
        }
    }
    if !gated_fs::open_regular(passes, link)?.is_some_and(|(_, stat)| edited(intent, &stat, None)) {
        return Err(CommitError::SongUnconfirmed);
    }
    Ok(true)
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
