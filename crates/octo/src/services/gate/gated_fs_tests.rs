use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use parking_lot::Mutex;
use tempfile::tempdir;

use super::gated_fs::{
    self, DirEntryInfo, FileOps, FileStat, GatePass, GatedFsError, OpError, OpPath, OpenMode, OsErrno,
    PassSet, RealFileOps, RootDir, RootFileError, RootMatch, RootMoved, Roots, Target, UNROOTED,
    ViolationSink, normalize_lexical, unrooted_with_roots,
};
#[cfg(unix)]
use super::gated_fs::{HandleTracker, MadeKind};

struct CountingOps {
    calls: AtomicUsize,
    fail_next: Mutex<Option<OsErrno>>,
}

impl CountingOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fail_next: Mutex::new(None),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }

    fn reset(&self) {
        self.calls.store(0, Ordering::Release);
    }

    fn inject(&self, errno: OsErrno) {
        *self.fail_next.lock() = Some(errno);
    }

    fn check_inject(&self) -> Result<(), OpError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if let Some(errno) = self.fail_next.lock().take() {
            return Err(OpError::from_errno(errno));
        }
        Ok(())
    }
}

impl FileOps for CountingOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        self.check_inject()?;
        RealFileOps.stat_at(path)
    }

    fn lstat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        self.check_inject()?;
        RealFileOps.lstat_at(path)
    }

    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        self.check_inject()?;
        RealFileOps.open_at(path, mode)
    }

    fn read_dir_at(&self, path: OpPath<'_>) -> Result<Vec<DirEntryInfo>, OpError> {
        self.check_inject()?;
        RealFileOps.read_dir_at(path)
    }

    fn read_link_at(&self, path: OpPath<'_>) -> Result<PathBuf, OpError> {
        self.check_inject()?;
        RealFileOps.read_link_at(path)
    }

    fn mkdir_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.mkdir_at(path, mode)
    }

    fn set_mode_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.set_mode_at(path, mode)
    }

    fn set_modified_at(&self, path: OpPath<'_>, time: std::time::SystemTime) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.set_modified_at(path, time)
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.unlink_at(path)
    }

    fn rmdir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.rmdir_at(path)
    }

    fn remove_dir_all_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.remove_dir_all_at(path)
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.rename_at(from, to)
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.rename_noreplace_at(from, to)
    }

    fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.link_at(from, to)
    }

    fn symlink_at(&self, link_target: &Path, link_path: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.symlink_at(link_target, link_path)
    }

    fn sync_dir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.check_inject()?;
        RealFileOps.sync_dir_at(path)
    }
}

fn violation_recorder() -> (Arc<Mutex<Vec<String>>>, ViolationSink) {
    let list = Arc::new(Mutex::new(Vec::new()));
    let sink_list = Arc::clone(&list);
    let sink: ViolationSink = Arc::new(move |msg| {
        sink_list.lock().push(msg);
    });
    (list, sink)
}

fn make_pass(
    target: Target,
    root: &Path,
    epoch: Arc<AtomicU64>,
    roots: &Roots,
    ops: Arc<dyn FileOps>,
    violations: Option<ViolationSink>,
) -> GatePass {
    let dir = Arc::new(RootDir::open(root).expect("open root dir"));
    let issued = epoch.load(Ordering::Acquire);
    GatePass::new(target, root.to_path_buf(), dir, epoch, issued)
        .with_roots(roots.clone())
        .with_file_ops(ops)
        .with_violations(violations)
}

#[test]
fn pass_outside_its_root_is_refused_and_normalized() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let pool = tmp.path().join("pool");
    let hold = tmp.path().join("hold");
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir_all(music.join(".octo-incoming")).expect("create staging");
    fs::create_dir_all(&pool).expect("create pool");
    fs::create_dir_all(&hold).expect("create hold");
    fs::create_dir_all(&elsewhere).expect("create elsewhere");
    fs::write(music.join(".octo-incoming").join("staged.flac"), b"audio").expect("seed staged");

    let roots = Roots::new(&music, Some(&pool));
    let music_epoch = Arc::new(AtomicU64::new(1));
    let pool_epoch = Arc::new(AtomicU64::new(1));
    let ops = CountingOps::new();
    let (violations, sink) = violation_recorder();

    // MusicRoot pass alone cannot rename into Pool.
    let music_only = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&music_epoch),
            &roots,
            ops.clone(),
            Some(sink.clone()),
        )],
        roots.clone(),
    )
    .with_declared([Target::MusicRoot])
    .with_file_ops(ops.clone())
    .with_violations(Some(sink.clone()));

    let err = gated_fs::rename(
        &music_only,
        music.join(".octo-incoming").join("staged.flac"),
        pool.join("staged.flac"),
    )
    .expect_err("rename into pool without pool pass must fail");
    assert!(matches!(err, GatedFsError::NeedsGate(Target::Pool)));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // Pool pass alone cannot create_dir_all under MusicRoot.
    let pool_only = PassSet::new(
        [make_pass(
            Target::Pool,
            &pool,
            Arc::clone(&pool_epoch),
            &roots,
            ops.clone(),
            Some(sink.clone()),
        )],
        roots.clone(),
    )
    .with_declared([Target::Pool])
    .with_file_ops(ops.clone())
    .with_violations(Some(sink.clone()));

    let err = gated_fs::create_dir_all(&pool_only, music.join("Artist/Album"))
        .expect_err("create under music root with pool pass only must fail");
    assert!(matches!(err, GatedFsError::NeedsGate(Target::MusicRoot)));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // Staging under MusicRoot moved into Pool with only Pool pass answers NeedsGate(MusicRoot).
    let err = gated_fs::rename(
        &pool_only,
        music.join(".octo-incoming").join("staged.flac"),
        pool.join("moved.flac"),
    )
    .expect_err("move from staging without music root pass must fail");
    assert!(matches!(err, GatedFsError::NeedsGate(Target::MusicRoot)));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // Nested pool under music root: Pool wins over MusicRoot (longest root).
    let nested_pool = music.join(".octo-family");
    fs::create_dir_all(&nested_pool).expect("create nested pool");
    let nested_roots = Roots::new(&music, Some(&nested_pool));
    let nested_music_only = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&music_epoch),
            &nested_roots,
            ops.clone(),
            Some(sink.clone()),
        )],
        nested_roots.clone(),
    )
    .with_declared([Target::MusicRoot])
    .with_file_ops(ops.clone())
    .with_violations(Some(sink.clone()));

    let err = gated_fs::write(&nested_music_only, nested_pool.join("alice.flac"), b"x")
        .expect_err("nested pool path must require Pool pass");
    assert!(matches!(err, GatedFsError::NeedsGate(Target::Pool)));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    let nested_pool_pass = PassSet::new(
        [make_pass(
            Target::Pool,
            &nested_pool,
            Arc::clone(&pool_epoch),
            &nested_roots,
            ops.clone(),
            Some(sink.clone()),
        )],
        nested_roots.clone(),
    )
    .with_declared([Target::Pool])
    .with_file_ops(ops.clone())
    .with_violations(Some(sink.clone()));
    gated_fs::write(&nested_pool_pass, nested_pool.join("alice.flac"), b"ok")
        .expect("nested pool pass writes under nested pool");
    assert_eq!(fs::read(nested_pool.join("alice.flac")).expect("read"), b"ok");
    ops.reset();

    // Hold folder on UNROOTED outside both roots: either root's pass runs it, gated by epoch.
    let _allow_hold = UNROOTED.allow(&hold);
    gated_fs::write(&music_only, hold.join("from-music.txt"), b"m")
        .expect("music pass writes allowlisted hold folder");
    gated_fs::write(&pool_only, hold.join("from-pool.txt"), b"p")
        .expect("pool pass writes allowlisted hold folder");
    ops.reset();

    // Advancing music_epoch makes music_only refuse even an UNROOTED hold write as stale.
    music_epoch.fetch_add(1, Ordering::AcqRel);
    let err = gated_fs::write(&music_only, hold.join("stale.txt"), b"s")
        .expect_err("stale pass must refuse UNROOTED write");
    assert!(matches!(err, GatedFsError::Stale(Target::MusicRoot)));
    assert_eq!(ops.count(), 0);

    // Lexical normalization: `.` / `..` / trailing and doubled separators resolve without I/O.
    let dot_path = PathBuf::from(format!("{}/./Artist/../Artist//x.flac/", music.display()));
    assert_eq!(
        roots.match_path(&dot_path),
        RootMatch::Under {
            target: Target::MusicRoot,
            root: normalize_lexical(&music).path,
            rel: PathBuf::from("Artist").join("x.flac"),
        }
    );
    assert_eq!(ops.count(), 0);

    // `<root>/../elsewhere/x` and an unlisted unrooted path with an empty PassSet are refused as
    // violations with zero file calls.
    let empty_passes = PassSet::empty(roots.clone())
        .with_file_ops(ops.clone())
        .with_violations(Some(sink.clone()));

    let parent_escape = music.join("../elsewhere/x");
    let err = gated_fs::write(&empty_passes, &parent_escape, b"nope")
        .expect_err("parent traversal outside root must be refused");
    assert!(matches!(err, GatedFsError::UnrootedRefused { .. }));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    let err = gated_fs::write(&empty_passes, elsewhere.join("unlisted.txt"), b"nope")
        .expect_err("unlisted unrooted path must be refused");
    assert!(matches!(err, GatedFsError::UnrootedRefused { .. }));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // A relative `..` path escaping above base is also refused and recorded as a violation.
    let err = gated_fs::write(&empty_passes, Path::new("../outside/file"), b"nope")
        .expect_err("escaped relative path must be refused");
    assert!(matches!(err, GatedFsError::UnrootedRefused { .. }));
    assert_eq!(ops.count(), 0);
    assert_eq!(violations.lock().len(), 1);
}

#[tokio::test]
async fn unrooted_runner_refuses_gated_and_unlisted_paths() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let config = tmp.path().join("config");
    let other = tmp.path().join("other");
    fs::create_dir_all(&music).expect("create music");
    fs::create_dir_all(&config).expect("create config");
    fs::create_dir_all(&other).expect("create other");

    let roots = Roots::new(&music, None);
    let (violations, sink) = violation_recorder();

    // Path under a gated root is refused as a bug before running the closure.
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_clone = Arc::clone(&ran);
    let err = unrooted_with_roots(&roots, music.join("song.flac"), Some(&sink), move |_| {
        ran_clone.fetch_add(1, Ordering::AcqRel);
        Ok(())
    })
    .await
    .expect_err("unrooted must refuse path under gated root");
    assert!(matches!(err, GatedFsError::UnrootedRefused { .. }));
    assert_eq!(ran.load(Ordering::Acquire), 0);
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // Unlisted outside path is also refused.
    let err = unrooted_with_roots(&roots, other.join("a.json"), Some(&sink), |_| Ok(()))
        .await
        .expect_err("unrooted must refuse unlisted path");
    assert!(matches!(err, GatedFsError::UnrootedRefused { .. }));
    assert_eq!(violations.lock().len(), 1);
    violations.lock().clear();

    // Allowlisted config path runs on a blocking thread and succeeds.
    let _allow_cfg = UNROOTED.allow(&config);
    let target = config.join("journal.json");
    unrooted_with_roots(&roots, &target, Some(&sink), |p| fs::write(p, b"ok"))
        .await
        .expect("allowlisted config path runs");
    assert_eq!(fs::read(&target).expect("read"), b"ok");
    assert!(violations.lock().is_empty());
}

#[test]
fn lost_disk_errors_move_epoch_and_disk_answers_do_not() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(&music).expect("create music");
    let roots = Roots::new(&music, None);

    // Lost-disk errnos move the shared epoch before returning, so a second holder sees Stale
    // with zero file calls.
    for errno in [OsErrno::Io, OsErrno::NotConn, OsErrno::Stale, OsErrno::Watchdog] {
        let epoch = Arc::new(AtomicU64::new(10));
        let ops_a = CountingOps::new();
        let ops_b = CountingOps::new();
        let pass_a = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                ops_a.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(ops_a.clone());
        let pass_b = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                ops_b.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(ops_b.clone());

        ops_a.inject(errno);
        let err = gated_fs::stat(&pass_a, music.join("probe.flac"))
            .expect_err("injected lost-disk errno must fail");
        let root_err = err.as_root_file().expect("must be RootFileError");
        assert_eq!(root_err.target, Target::MusicRoot);
        assert_eq!(root_err.errno, errno);
        assert!(root_err.is_lost_disk());
        assert_eq!(epoch.load(Ordering::Acquire), 11);

        let err_b = gated_fs::stat(&pass_b, music.join("probe.flac"))
            .expect_err("second pass must see Stale after epoch moved");
        assert!(matches!(err_b, GatedFsError::Stale(Target::MusicRoot)));
        assert_eq!(ops_b.count(), 0);
    }

    // Disk-answered errnos (EEXIST, ENOENT, ENOSPC) never move the epoch, and a second holder
    // keeps running.
    for errno in [OsErrno::Exist, OsErrno::NoEnt, OsErrno::NoSpc] {
        let epoch = Arc::new(AtomicU64::new(20));
        let ops_a = CountingOps::new();
        let ops_b = CountingOps::new();
        let pass_a = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                ops_a.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(ops_a.clone());
        let pass_b = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                ops_b.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(ops_b.clone());

        ops_a.inject(errno);
        let err =
            gated_fs::create_dir(&pass_a, music.join("Artist")).expect_err("injected disk error must fail");
        let root_err = err.as_root_file().expect("must be RootFileError");
        assert!(!root_err.is_lost_disk());
        assert_eq!(epoch.load(Ordering::Acquire), 20);

        let dest = music.join(format!("ok-{errno:?}.txt"));
        gated_fs::write(&pass_b, &dest, b"healthy").expect("second pass continues running");
        assert_eq!(fs::read(&dest).expect("read"), b"healthy");
    }
}

#[test]
fn both_backends_errno_sorting_and_portable_path_checks() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(&music).expect("create music");
    let roots = Roots::new(&music, None);

    // Every single one of the 17 listed lost-disk errnos plus Watchdog advances lease_epoch.
    for errno in OsErrno::ALL_LOST_DISK {
        assert!(errno.is_lost_disk(), "{errno:?} must be lost-disk");
        let epoch = Arc::new(AtomicU64::new(1));
        let ops = CountingOps::new();
        let pass_a = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                ops.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(ops.clone());
        let pass_b = pass_a.for_child();

        ops.inject(errno);
        let err = gated_fs::stat(&pass_a, music.join("any.flac")).expect_err("injected lost-disk error");
        assert_eq!(epoch.load(Ordering::Acquire), 2, "epoch moved for {errno:?}");

        // Converting to anyhow keeps RootFileError directly downcastable.
        let anyhow_err = err.into_anyhow();
        let downcast = anyhow_err
            .downcast_ref::<RootFileError>()
            .expect("downcast_ref::<RootFileError> must succeed");
        assert_eq!(downcast.errno, errno);

        ops.reset();
        let stale = gated_fs::stat(&pass_b, music.join("any.flac")).expect_err("must be stale");
        assert!(matches!(stale, GatedFsError::Stale(Target::MusicRoot)));
        assert_eq!(ops.count(), 0);
    }

    // An errno outside both lists (EBADMSG) does NOT advance lease_epoch.
    assert!(!OsErrno::BadMsg.is_lost_disk());
    let epoch = Arc::new(AtomicU64::new(5));
    let ops = CountingOps::new();
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots.clone(),
    )
    .with_file_ops(ops.clone());
    ops.inject(OsErrno::BadMsg);
    let err = gated_fs::stat(&passes, music.join("badmsg.flac")).expect_err("EBADMSG fails");
    assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::BadMsg);
    assert_eq!(epoch.load(Ordering::Acquire), 5);
    assert!(!gated_fs::exists(&passes, music.join("badmsg.flac")).expect("still usable"));

    // Portable backend directly tested: refuses `..` and absolute paths before any file call.
    let portable = gated_fs::portable::PortableRootDir::open(&music).expect("open portable");
    assert_eq!(
        portable
            .checked_join(Path::new("../escape"), false)
            .expect_err("must refuse ..")
            .errno,
        OsErrno::Inval
    );
    assert_eq!(
        portable
            .checked_join(Path::new("a/../../b"), false)
            .expect_err("must refuse nested ..")
            .errno,
        OsErrno::Inval
    );
    let abs_sample = tmp.path().join("outside");
    assert_eq!(
        portable
            .checked_join(&abs_sample, false)
            .expect_err("must refuse absolute rel path")
            .errno,
        OsErrno::Inval
    );
    assert_eq!(
        portable
            .checked_join(Path::new("Artist/Song.flac"), false)
            .expect("normal relative path joins cleanly"),
        music.join("Artist").join("Song.flac")
    );
}

#[test]
fn committed_pass_skips_epoch_and_enforces_root() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(music.join(".octo-incoming")).expect("create staging");
    fs::create_dir_all(music.join("Artist/Album")).expect("create album");
    fs::create_dir_all(&pool).expect("create pool");
    fs::write(music.join(".octo-incoming/new.flac"), b"flac-data").expect("seed staged");

    let roots = Roots::new(&music, Some(&pool));
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = CountingOps::new();
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots.clone(),
    )
    .with_file_ops(ops.clone());

    let (_made, committed) = gated_fs::commit_rename(
        &passes,
        music.join(".octo-incoming/new.flac"),
        music.join("Artist/Album/track.flac"),
    )
    .expect("commit_rename succeeds");

    // Epoch moves after commit: PassSet refuses ops as Stale, while CommittedPass continues
    // post-commit sidecar writes and empty-parent cleanup.
    epoch.fetch_add(1, Ordering::AcqRel);
    assert!(matches!(
        gated_fs::stat(&passes, music.join("Artist/Album/track.flac")),
        Err(GatedFsError::Stale(Target::MusicRoot))
    ));
    gated_fs::write(&committed, music.join("Artist/Album/track.lrc"), b"[00:00]hi")
        .expect("committed pass writes sidecar after epoch move");
    assert_eq!(
        gated_fs::read_to_string(&committed, music.join("Artist/Album/track.lrc")).expect("read"),
        "[00:00]hi"
    );

    // CommittedPass still enforces root boundaries (Pool is refused).
    let err = gated_fs::write(&committed, pool.join("wrong.txt"), b"x")
        .expect_err("committed pass for MusicRoot must refuse Pool");
    assert!(matches!(err, GatedFsError::NeedsGate(Target::Pool)));

    // Lost-disk errno on CommittedPass still advances lease_epoch.
    let before = epoch.load(Ordering::Acquire);
    ops.inject(OsErrno::Io);
    let err =
        gated_fs::stat(&committed, music.join("Artist/Album/track.flac")).expect_err("injected EIO fails");
    assert!(err.as_root_file().expect("RootFileError").is_lost_disk());
    assert_eq!(epoch.load(Ordering::Acquire), before + 1);
}

#[test]
fn root_moved_reports_old_root_path() {
    let tmp = tempdir().expect("tempdir");
    let old_music = tmp.path().join("old-music");
    let new_music = tmp.path().join("new-music");
    fs::create_dir_all(&old_music).expect("create old");
    fs::create_dir_all(&new_music).expect("create new");

    let roots = Roots::new(&new_music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = CountingOps::new();
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &new_music,
            epoch,
            &roots,
            ops.clone(),
            None,
        )],
        roots,
    )
    .with_file_ops(ops.clone());

    let old_staged = old_music.join(".octo-incoming/landed.flac");
    let moved = passes
        .check_root_moved(Target::MusicRoot, &old_music, &old_staged)
        .expect_err("path under old root must return RootMoved");
    assert_eq!(
        moved,
        RootMoved {
            target: Target::MusicRoot,
            previous: normalize_lexical(&old_music).path,
            current: normalize_lexical(&new_music).path,
            path: old_staged,
        }
    );
    assert_eq!(ops.count(), 0);

    // A path under the current root passes without error.
    passes
        .check_root_moved(
            Target::MusicRoot,
            &old_music,
            new_music.join(".octo-incoming/ok.flac"),
        )
        .expect("path under current root is valid");
}

#[test]
fn copy_write_atomic_and_read_dir_through_pass() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&music).expect("create music");
    fs::create_dir_all(&pool).expect("create pool");

    let roots = Roots::new(&music, Some(&pool));
    let m_epoch = Arc::new(AtomicU64::new(1));
    let p_epoch = Arc::new(AtomicU64::new(1));
    let ops: Arc<dyn FileOps> = Arc::new(RealFileOps);
    let passes = PassSet::new(
        [
            make_pass(Target::MusicRoot, &music, m_epoch, &roots, ops.clone(), None),
            make_pass(Target::Pool, &pool, p_epoch, &roots, ops, None),
        ],
        roots,
    );

    gated_fs::create_dir_all(&passes, music.join("Artist/Album")).expect("mkdirs");
    let src = music.join("Artist/Album/a.flac");
    gated_fs::write_atomic(&passes, &src, b"hello-audio").expect("write_atomic");
    assert!(gated_fs::is_file(&passes, &src).expect("is_file"));
    assert!(gated_fs::is_dir(&passes, music.join("Artist/Album")).expect("is_dir"));

    let dst = pool.join("b.flac");
    let (copied, _made) = gated_fs::copy(&passes, &src, &dst).expect("copy across roots");
    assert_eq!(copied, 11);
    assert_eq!(gated_fs::read(&passes, &dst).expect("read"), b"hello-audio");

    let target_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    gated_fs::set_modified(&passes, &dst, target_time).expect("set_modified");
    let st = gated_fs::stat(&passes, &dst).expect("stat");
    assert_eq!(st.len(), 11);
    assert_eq!(
        st.modified_system_time()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
        Some(1_700_000_000)
    );

    // create_new refuses an existing file with Exist.
    let err = gated_fs::create_new(&passes, &dst).expect_err("create_new on existing must fail");
    assert!(err.is_already_exists());

    let entries = gated_fs::read_dir(&passes, &pool).expect("read_dir");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "b.flac");
}

#[cfg(unix)]
#[test]
fn bare_mount_point_is_never_written_through_root_handle() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().expect("tempdir");
    let root = tmp.path().join("music");
    let moved_away = tmp.path().join("music-detached");
    fs::create_dir_all(root.join(".octo-incoming")).expect("create incoming");

    let roots = Roots::new(&root, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = CountingOps::new();
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &root,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots,
    )
    .with_file_ops(ops.clone());

    // Rename trick: move the proven root away and leave an empty bare mount point holding a
    // pre-existing empty `.octo-incoming` folder at the original path.
    fs::rename(&root, &moved_away).expect("detach root");
    fs::create_dir_all(root.join(".octo-incoming")).expect("create stand-in mount point");

    // Every gated op must run through the handle into `moved_away`, touching nothing in `root`.
    let dirs = gated_fs::create_dir_all(&passes, root.join("Artist/Album")).expect("mkdirs");
    assert_eq!(dirs.len(), 2);
    gated_fs::write(&passes, root.join("Artist/Album/track.flac"), b"real-disk")
        .expect("write through handle");
    let _job = gated_fs::make_job_folder(&passes, root.join(".octo-incoming/job-1"))
        .expect("make_job_folder through handle");
    gated_fs::set_mode(&passes, root.join(".octo-incoming/job-1"), 0o755).expect("set_mode through handle");
    gated_fs::symlink(&passes, "Artist/Album/track.flac", root.join("linked.flac"))
        .expect("symlink through handle");

    // Deciding reads answer from the handle (true), never "absent" from the stand-in mount.
    assert!(gated_fs::exists(&passes, root.join("Artist/Album/track.flac")).expect("exists"));
    assert!(gated_fs::is_file(&passes, root.join("Artist/Album/track.flac")).expect("is_file"));

    // Real disk (`moved_away`) holds everything.
    assert_eq!(
        fs::read(moved_away.join("Artist/Album/track.flac")).expect("read moved_away"),
        b"real-disk"
    );
    assert!(moved_away.join(".octo-incoming/job-1").is_dir());
    let job_mode = fs::metadata(moved_away.join(".octo-incoming/job-1"))
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(job_mode, 0o755);
    assert!(moved_away.join("linked.flac").is_symlink());

    // Stand-in bare mount point has 0 new folders and 0 files (its `.octo-incoming` is empty).
    let stand_in_top: Vec<_> = fs::read_dir(&root)
        .expect("list stand-in")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert_eq!(stand_in_top, vec![std::ffi::OsString::from(".octo-incoming")]);
    assert_eq!(
        fs::read_dir(root.join(".octo-incoming"))
            .expect("list stand-in incoming")
            .count(),
        0
    );

    // Lost-disk half: EIO injected through FileOps after detach moves epoch and fails next op
    // with Stale and 0 file calls.
    ops.inject(OsErrno::Io);
    let err = gated_fs::write(&passes, root.join("Artist/Album/second.flac"), b"x")
        .expect_err("injected EIO fails");
    assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::Io);
    assert_eq!(epoch.load(Ordering::Acquire), 2);
    ops.reset();
    let stale =
        gated_fs::write(&passes, root.join("Artist/Album/third.flac"), b"y").expect_err("must be stale");
    assert!(matches!(stale, GatedFsError::Stale(Target::MusicRoot)));
    assert_eq!(ops.count(), 0);

    // Moving the real disk back restores visibility at the original path.
    fs::remove_dir_all(&root).expect("remove stand-in");
    fs::rename(&moved_away, &root).expect("reattach root");
    assert_eq!(
        fs::read(root.join("Artist/Album/track.flac")).expect("read reattached"),
        b"real-disk"
    );
}

#[cfg(unix)]
#[test]
fn root_handle_life_and_detach() {
    let tmp = tempdir().expect("tempdir");
    let root = tmp.path().join("music");
    let moved_away = tmp.path().join("music-moved");
    fs::create_dir_all(&root).expect("create root");

    let tracker = Arc::new(HandleTracker::new());
    assert_eq!(tracker.open(), 0);

    let root_dir = Arc::new(RootDir::open_tracked(&root, Arc::clone(&tracker)).expect("open"));
    assert_eq!(tracker.open(), 1);
    assert_eq!(tracker.opened_total(), 1);

    let roots = Roots::new(&root, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let pass = GatePass::new(Target::MusicRoot, root.clone(), root_dir, epoch, 1).with_roots(roots.clone());
    let passes = PassSet::new([pass], roots);

    // Forking passes for a child shares the same Arc<RootDir> without opening a second handle.
    let child_passes = passes.for_child();
    assert_eq!(tracker.open(), 1);

    // Detach via rename trick and write through the child passes.
    fs::rename(&root, &moved_away).expect("detach");
    fs::create_dir_all(&root).expect("stand-in");
    let made = gated_fs::write(&child_passes, root.join("song.flac"), b"payload").expect("write via handle");
    assert_eq!(fs::read(moved_away.join("song.flac")).expect("read"), b"payload");
    assert_eq!(fs::read_dir(&root).expect("stand-in").count(), 0);

    drop(child_passes);
    assert_eq!(tracker.open(), 1);
    drop(made);
    assert_eq!(tracker.open(), 1);
    drop(passes);
    assert_eq!(tracker.open(), 0);
    assert_eq!(tracker.closed_total(), 1);

    // Move back and verify the file is at its expected path.
    fs::remove_dir_all(&root).expect("remove stand-in");
    fs::rename(&moved_away, &root).expect("reattach");
    assert_eq!(fs::read(root.join("song.flac")).expect("read"), b"payload");
}

#[cfg(unix)]
struct UndoMoveSeam {
    noreplace_err: Mutex<Option<OsErrno>>,
    link_err: Mutex<Option<OsErrno>>,
    unlink_err: Mutex<Option<OsErrno>>,
    replay_rename_then_enoent: Mutex<bool>,
}

#[cfg(unix)]
impl UndoMoveSeam {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            noreplace_err: Mutex::new(None),
            link_err: Mutex::new(None),
            unlink_err: Mutex::new(None),
            replay_rename_then_enoent: Mutex::new(false),
        })
    }
}

#[cfg(unix)]
impl FileOps for UndoMoveSeam {
    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        if *self.replay_rename_then_enoent.lock() {
            RealFileOps.rename_at(from, to)?;
            return Err(OpError::from_errno(OsErrno::NoEnt));
        }
        if let Some(errno) = *self.noreplace_err.lock() {
            return Err(OpError::from_errno(errno));
        }
        RealFileOps.rename_noreplace_at(from, to)
    }

    fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        if let Some(errno) = *self.link_err.lock() {
            return Err(OpError::from_errno(errno));
        }
        RealFileOps.link_at(from, to)
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        if let Some(errno) = *self.unlink_err.lock() {
            return Err(OpError::from_errno(errno));
        }
        RealFileOps.unlink_at(path)
    }
}

#[cfg(unix)]
#[test]
fn undo_move_never_overwrites_and_handles_fallbacks_and_echoes() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(&music).expect("create music");
    let roots = Roots::new(&music, None);

    // 1. Real renameat2(RENAME_NOREPLACE): refuses overwrite with EEXIST even after lease_epoch
    //    moved (undo skips epoch check), keeping the landed file byte for byte.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("real.flac");
        let hidden = music.join(".octo-replacing-1");
        fs::write(&orig, b"original-1").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide original");
        fs::write(&orig, b"landed-1").expect("plant landed");
        epoch.fetch_add(1, Ordering::AcqRel);

        let err = gated_fs::undo_move(&made).expect_err("must not overwrite landed file");
        assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::Exist);
        assert_eq!(fs::read(&orig).expect("read landed"), b"landed-1");
        assert_eq!(fs::read(&hidden).expect("read hidden"), b"original-1");

        // Once the destination is clear, undo succeeds even with the moved epoch.
        fs::remove_file(&orig).expect("clear dest");
        gated_fs::undo_move(&made).expect("undo succeeds on empty dest");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-1");
        assert!(!hidden.exists());
    }

    // 2. Step 1 EINVAL (NFS) -> step 2 linkat + unlinkat: refuses overwrite, restores on empty.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        *seam.noreplace_err.lock() = Some(OsErrno::Inval);
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                epoch,
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("nfs.flac");
        let hidden = music.join(".octo-replacing-2");
        fs::write(&orig, b"original-2").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");
        fs::write(&orig, b"landed-2").expect("plant");

        let err = gated_fs::undo_move(&made).expect_err("linkat must refuse overwrite");
        assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::Exist);
        assert_eq!(fs::read(&orig).expect("read"), b"landed-2");

        fs::remove_file(&orig).expect("clear");
        gated_fs::undo_move(&made).expect("step 2 restores on empty");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-2");
        assert!(!hidden.exists());
    }

    // 3. Step 1 EINVAL + step 2 EPERM (FUSE without LINK) -> step 3 stat + renameat.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        *seam.noreplace_err.lock() = Some(OsErrno::Inval);
        *seam.link_err.lock() = Some(OsErrno::Perm);
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                epoch,
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("fuse.flac");
        let hidden = music.join(".octo-replacing-3");
        fs::write(&orig, b"original-3").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");
        fs::write(&orig, b"landed-3").expect("plant");

        let err = gated_fs::undo_move(&made).expect_err("step 3 must refuse overwrite");
        assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::Exist);
        assert_eq!(fs::read(&orig).expect("read"), b"landed-3");

        fs::remove_file(&orig).expect("clear");
        gated_fs::undo_move(&made).expect("step 3 restores on empty");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-3");
        assert!(!hidden.exists());
    }

    // 4. Reconnect echo on EEXIST at step 2: dest already has hidden file's (dev, ino).
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        *seam.noreplace_err.lock() = Some(OsErrno::Inval);
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                epoch,
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("echo-eexist.flac");
        let hidden = music.join(".octo-replacing-4");
        fs::write(&orig, b"original-4").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");
        // Hard-link hidden back onto orig so linkat returns real EEXIST with matching identity.
        fs::hard_link(&hidden, &orig).expect("simulate already-landed link");

        gated_fs::undo_move(&made).expect("echo with matching identity finishes undo");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-4");
        assert!(!hidden.exists());
    }

    // 5. Reconnect echo on ENOENT at step 1: rename landed on server, replayed call returned
    //    ENOENT; identity check finds hidden's (dev, ino) at dest and finishes cleanly.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                epoch,
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam.clone());

        let orig = music.join("echo-enoent.flac");
        let hidden = music.join(".octo-replacing-5");
        fs::write(&orig, b"original-5").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");
        *seam.replay_rename_then_enoent.lock() = true;

        gated_fs::undo_move(&made).expect("ENOENT echo with matching identity finishes undo");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-5");
        assert!(!hidden.exists());
    }

    // 6. ENOENT at step 1 when dest is empty or holds a different file keeps the error.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        *seam.noreplace_err.lock() = Some(OsErrno::NoEnt);
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                epoch,
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("noent-miss.flac");
        let hidden = music.join(".octo-replacing-6");
        fs::write(&orig, b"original-6").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");

        // Empty dest: ENOENT stays an error.
        let err = gated_fs::undo_move(&made).expect_err("ENOENT with empty dest must fail");
        assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::NoEnt);

        // Dest holding a different file: ENOENT stays an error and dest is untouched.
        fs::write(&orig, b"different-6").expect("plant other");
        let err = gated_fs::undo_move(&made).expect_err("ENOENT with other file must fail");
        assert_eq!(err.as_root_file().expect("RootFileError").errno, OsErrno::NoEnt);
        assert_eq!(fs::read(&orig).expect("read"), b"different-6");
    }

    // 7. Step 2 linkat succeeds and unlinkat fails with EIO: undo reports Ok(()), original is
    //    restored at dest, hidden link remains with identical (dev, ino), and epoch advances.
    {
        let epoch = Arc::new(AtomicU64::new(1));
        let seam = UndoMoveSeam::new();
        *seam.noreplace_err.lock() = Some(OsErrno::Inval);
        *seam.unlink_err.lock() = Some(OsErrno::Io);
        let passes = PassSet::new(
            [make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&epoch),
                &roots,
                seam.clone(),
                None,
            )],
            roots.clone(),
        )
        .with_file_ops(seam);

        let orig = music.join("unlink-eio.flac");
        let hidden = music.join(".octo-replacing-7");
        fs::write(&orig, b"original-7").expect("seed");
        let made = gated_fs::rename(&passes, &orig, &hidden).expect("hide");

        gated_fs::undo_move(&made).expect("linkat succeeded so undo reports done");
        assert_eq!(fs::read(&orig).expect("restored"), b"original-7");
        assert!(hidden.exists());
        assert_eq!(epoch.load(Ordering::Acquire), 2);

        let root_dir = RootDir::open(&music).expect("open");
        let st_orig = root_dir.lstat_at("unlink-eio.flac").expect("lstat orig");
        let st_hidden = root_dir.lstat_at(".octo-replacing-7").expect("lstat hidden");
        assert_eq!(st_orig.id, st_hidden.id);
    }
}

#[cfg(unix)]
#[test]
fn receipts_and_undo_create_enforce_folder_and_job_folder_rules() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(music.join("A")).expect("seed existing A");
    fs::create_dir_all(music.join(".octo-incoming")).expect("seed incoming");

    let roots = Roots::new(&music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops: Arc<dyn FileOps> = Arc::new(RealFileOps);
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops,
            None,
        )],
        roots,
    );

    // create_dir_all("A/B/C") with A already there yields exactly 2 Folder receipts (A/B, A/B/C).
    let receipts = gated_fs::create_dir_all(&passes, music.join("A/B/C")).expect("create_dir_all");
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0].rel, PathBuf::from("A/B"));
    assert_eq!(receipts[0].kind, MadeKind::Folder);
    assert_eq!(receipts[1].rel, PathBuf::from("A/B/C"));
    assert_eq!(receipts[1].kind, MadeKind::Folder);

    // undo_create of a Folder holding a file fails with NotEmpty and keeps the file.
    gated_fs::write(&passes, music.join("A/B/C/keep.flac"), b"keep").expect("seed file");
    let err = gated_fs::undo_create(&receipts[1]).expect_err("non-empty Folder must not delete");
    assert!(err.as_root_file().expect("RootFileError").is_not_empty());
    assert_eq!(fs::read(music.join("A/B/C/keep.flac")).expect("kept"), b"keep");

    // make_job_folder on a fresh name creates a JobFolder receipt; on an existing name it refuses
    // with Exist and creates no receipt.
    let job_path = music.join(".octo-incoming/job-42");
    let job_receipt = gated_fs::make_job_folder(&passes, &job_path).expect("make_job_folder");
    assert_eq!(job_receipt.kind, MadeKind::JobFolder);
    let dup_err =
        gated_fs::make_job_folder(&passes, &job_path).expect_err("existing job folder must fail with Exist");
    assert!(dup_err.is_already_exists());

    // JobFolder holding nested files and subdirs is removed whole by undo_create, even after
    // lease_epoch moved.
    gated_fs::create_dir_all(&passes, job_path.join("nested")).expect("nested");
    gated_fs::write(&passes, job_path.join("nested/part.bin"), b"partial").expect("write");
    epoch.fetch_add(1, Ordering::AcqRel);
    gated_fs::undo_create(&job_receipt).expect("undo_create removes JobFolder recursively");
    assert!(!job_path.exists());
}

/// The incoming folder and the folders in it that downloads share stay while empty, however they
/// are removed; a download's own folder inside them goes.
#[test]
fn folders_downloads_share_stay_and_a_downloads_own_folder_goes() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(&music).expect("music");
    let roots = Roots::new(&music, None);
    let ops: Arc<dyn FileOps> = Arc::new(RealFileOps);
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::new(AtomicU64::new(1)),
            &roots,
            ops,
            None,
        )],
        roots,
    );
    for shared in [
        "",
        "held",
        "lidarr",
        "lidarr-held",
        "prefetch",
        "replacing",
        "slskd",
        "spotiflac",
    ] {
        let folder = music.join(".octo-incoming").join(shared);
        let own = folder.join("one-download");
        let made = gated_fs::create_dir_all(&passes, &own).expect("made");

        gated_fs::remove_dir(&passes, &own).expect("its own folder goes");
        let refused = gated_fs::remove_dir(&passes, &folder).expect_err("a shared folder stays");
        assert!(refused.as_root_file().expect("RootFileError").is_not_empty());
        for receipt in made.iter().rev().skip(1) {
            gated_fs::undo_create(receipt).expect_err("a shared folder stays when its maker fails");
        }
        assert!(folder.is_dir(), "{}", folder.display());
        assert!(!own.exists(), "{}", own.display());
    }
}

#[cfg(unix)]
#[test]
fn intermediate_and_final_symlinks_cannot_escape_proven_root() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let outside = tmp.path().join("outside");
    let outside_subdir = outside.join("subdir");
    fs::create_dir_all(&music).expect("music");
    fs::create_dir_all(&outside_subdir).expect("outside_subdir");
    let victim = outside.join("victim.txt");
    fs::write(&victim, b"untouched").expect("seed victim");
    let subdir_keep = outside_subdir.join("keep.txt");
    fs::write(&subdir_keep, b"keep").expect("seed subdir file");

    // Intermediate symlink inside the proven root pointing outside the root.
    std::os::unix::fs::symlink(&outside, music.join("escape")).expect("symlink dir");
    // Final symlink inside the proven root pointing directly at an outside file.
    std::os::unix::fs::symlink(&victim, music.join("file_link")).expect("symlink file");

    let roots = Roots::new(&music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops: Arc<dyn FileOps> = Arc::new(RealFileOps);
    let passes = PassSet::new(
        [make_pass(Target::MusicRoot, &music, epoch, &roots, ops, None)],
        roots,
    );
    let real_file = music.join("real.flac");
    gated_fs::write(&passes, &real_file, b"audio").expect("seed real file");

    // Write through an intermediate symlink is refused and never touches the outside dir.
    let write_err = gated_fs::write(&passes, music.join("escape/new.flac"), b"nope")
        .expect_err("write through intermediate symlink must fail");
    assert!(write_err.as_root_file().is_some());
    assert!(!outside.join("new.flac").exists());

    // Rename into an intermediate symlink is refused and keeps the source intact.
    let rename_err = gated_fs::rename(&passes, &real_file, music.join("escape/moved.flac"))
        .expect_err("rename through intermediate symlink must fail");
    assert!(rename_err.as_root_file().is_some());
    assert!(!outside.join("moved.flac").exists());
    assert!(real_file.exists());

    // Remove file through an intermediate symlink is refused and keeps the outside file intact.
    let rm_file_err = gated_fs::remove_file(&passes, music.join("escape/victim.txt"))
        .expect_err("remove_file through intermediate symlink must fail");
    assert!(rm_file_err.as_root_file().is_some());
    assert_eq!(fs::read(&victim).expect("victim intact"), b"untouched");

    // Recursive remove through an intermediate symlink is refused and keeps the outside tree intact.
    let rm_dir_err = gated_fs::remove_dir_all(&passes, music.join("escape/subdir"))
        .expect_err("remove_dir_all through intermediate symlink must fail");
    assert!(rm_dir_err.as_root_file().is_some());
    assert_eq!(fs::read(&subdir_keep).expect("subdir intact"), b"keep");

    // Mutating write through a final symlink is refused and leaves the outside target untouched.
    let final_err = gated_fs::write(&passes, music.join("file_link"), b"overwrite")
        .expect_err("write through final symlink must fail");
    assert!(final_err.as_root_file().is_some());
    assert_eq!(fs::read(&victim).expect("victim still intact"), b"untouched");
}

struct AtomicFaultOps {
    create_new_paths: Mutex<Vec<PathBuf>>,
    exist_failures_remaining: AtomicUsize,
    fail_rename: Mutex<Option<OsErrno>>,
    return_readonly_on_create_new: bool,
    seek_read_offset: u64,
}

impl AtomicFaultOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            create_new_paths: Mutex::new(Vec::new()),
            exist_failures_remaining: AtomicUsize::new(0),
            fail_rename: Mutex::new(None),
            return_readonly_on_create_new: false,
            seek_read_offset: 0,
        })
    }
}

impl FileOps for AtomicFaultOps {
    fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<fs::File, OpError> {
        if mode == OpenMode::CreateNew {
            self.create_new_paths
                .lock()
                .push(path.display_path().to_path_buf());
            if self.exist_failures_remaining.load(Ordering::Acquire) > 0 {
                self.exist_failures_remaining.fetch_sub(1, Ordering::AcqRel);
                return Err(OpError::from_errno(OsErrno::Exist));
            }
            let file = RealFileOps.open_at(path, mode)?;
            if self.return_readonly_on_create_new {
                drop(file);
                return RealFileOps.open_at(path, OpenMode::Read);
            }
            return Ok(file);
        }
        let mut file = RealFileOps.open_at(path, mode)?;
        if mode == OpenMode::Read && self.seek_read_offset > 0 {
            use std::io::Seek;
            let _ = file.seek(std::io::SeekFrom::Start(self.seek_read_offset));
        }
        Ok(file)
    }

    fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        if let Some(errno) = *self.fail_rename.lock() {
            return Err(OpError::from_errno(errno));
        }
        RealFileOps.rename_at(from, to)
    }
}

#[test]
fn write_atomic_uses_unique_temp_names_retries_exist_and_cleans_up_on_rename_failure() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    fs::create_dir_all(&music).expect("music");

    let roots = Roots::new(&music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = AtomicFaultOps::new();
    ops.exist_failures_remaining.store(2, Ordering::Release);
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots,
    )
    .with_file_ops(ops.clone());

    let dst = music.join("cover.jpg");
    gated_fs::write_atomic(&passes, &dst, b"first").expect("first write_atomic");
    gated_fs::write_atomic(&passes, &dst, b"second").expect("second write_atomic");
    assert_eq!(fs::read(&dst).expect("read"), b"second");

    let recorded = ops.create_new_paths.lock().clone();
    assert_eq!(recorded.len(), 4);
    for rel in &recorded {
        let name = rel.to_string_lossy();
        assert!(
            name.starts_with("cover.jpg.octo-tmp-"),
            "unexpected temp name: {name}"
        );
    }
    let unique_count: std::collections::HashSet<&PathBuf> = recorded.iter().collect();
    assert_eq!(unique_count.len(), recorded.len());

    *ops.fail_rename.lock() = Some(OsErrno::Acces);
    let err = gated_fs::write_atomic(&passes, &dst, b"third").expect_err("rename failure must propagate");
    assert!(err.as_root_file().is_some_and(|e| e.errno == OsErrno::Acces));
    assert_eq!(fs::read(&dst).expect("original intact"), b"second");

    let leftover: Vec<String> = fs::read_dir(&music)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".octo-tmp-"))
        .collect();
    assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
}

#[test]
fn copy_atomic_copies_cleanly_and_leaves_no_partial_target_on_failure() {
    let tmp = tempdir().expect("tempdir");
    let music = tmp.path().join("music");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&music).expect("music");
    fs::create_dir_all(&pool).expect("pool");

    let payload = b"0123456789abcdef-cover-bytes";
    let src = music.join("src.jpg");
    fs::write(&src, payload).expect("seed src");

    let roots = Roots::new(&music, Some(&pool));
    let m_epoch = Arc::new(AtomicU64::new(1));
    let p_epoch = Arc::new(AtomicU64::new(1));
    let ops = AtomicFaultOps::new();
    let passes = PassSet::new(
        [
            make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&m_epoch),
                &roots,
                ops.clone(),
                None,
            ),
            make_pass(
                Target::Pool,
                &pool,
                Arc::clone(&p_epoch),
                &roots,
                ops.clone(),
                None,
            ),
        ],
        roots.clone(),
    )
    .with_file_ops(ops.clone());

    let ok_dst = pool.join("ok.jpg");
    let copied = gated_fs::copy_atomic(&passes, &src, &ok_dst).expect("copy_atomic");
    assert_eq!(copied, payload.len() as u64);
    assert_eq!(fs::read(&ok_dst).expect("read ok"), payload);

    *ops.fail_rename.lock() = Some(OsErrno::NoSpc);
    let rename_dst = pool.join("rename-fail.jpg");
    let rename_err =
        gated_fs::copy_atomic(&passes, &src, &rename_dst).expect_err("rename failure must fail copy_atomic");
    assert!(rename_err.as_root_file().is_some());
    assert!(!rename_dst.exists());
    *ops.fail_rename.lock() = None;

    let write_fail_ops = Arc::new(AtomicFaultOps {
        create_new_paths: Mutex::new(Vec::new()),
        exist_failures_remaining: AtomicUsize::new(0),
        fail_rename: Mutex::new(None),
        return_readonly_on_create_new: true,
        seek_read_offset: 0,
    });
    let write_fail_passes = PassSet::new(
        [
            make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&m_epoch),
                &roots,
                write_fail_ops.clone(),
                None,
            ),
            make_pass(
                Target::Pool,
                &pool,
                Arc::clone(&p_epoch),
                &roots,
                write_fail_ops.clone(),
                None,
            ),
        ],
        roots.clone(),
    )
    .with_file_ops(write_fail_ops);
    let write_dst = pool.join("write-fail.jpg");
    gated_fs::copy_atomic(&write_fail_passes, &src, &write_dst)
        .expect_err("write failure must fail copy_atomic");
    assert!(!write_dst.exists());

    let short_ops = Arc::new(AtomicFaultOps {
        create_new_paths: Mutex::new(Vec::new()),
        exist_failures_remaining: AtomicUsize::new(0),
        fail_rename: Mutex::new(None),
        return_readonly_on_create_new: false,
        seek_read_offset: 5,
    });
    let short_passes = PassSet::new(
        [
            make_pass(
                Target::MusicRoot,
                &music,
                Arc::clone(&m_epoch),
                &roots,
                short_ops.clone(),
                None,
            ),
            make_pass(
                Target::Pool,
                &pool,
                Arc::clone(&p_epoch),
                &roots,
                short_ops.clone(),
                None,
            ),
        ],
        roots,
    )
    .with_file_ops(short_ops);
    let short_dst = pool.join("short-fail.jpg");
    gated_fs::copy_atomic(&short_passes, &src, &short_dst).expect_err("short copy must fail copy_atomic");
    assert!(!short_dst.exists());

    let leftover: Vec<String> = fs::read_dir(&pool)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".octo-tmp-"))
        .collect();
    assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
}

struct LinkIoOps {
    fail_stat: std::sync::atomic::AtomicBool,
    fail_rename_noreplace: std::sync::atomic::AtomicBool,
}

impl FileOps for LinkIoOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        if self.fail_stat.load(Ordering::Acquire) {
            return Err(OpError::from_errno(OsErrno::Io));
        }
        RealFileOps.stat_at(path)
    }

    fn link_at(&self, _from: OpPath<'_>, _to: OpPath<'_>) -> Result<(), OpError> {
        Err(OpError::from_errno(OsErrno::Io))
    }

    fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
        if self.fail_rename_noreplace.load(Ordering::Acquire) {
            return Err(OpError::from_errno(OsErrno::NoSys));
        }
        RealFileOps.rename_noreplace_at(from, to)
    }
}

#[test]
fn link_eio_on_live_mount_normalizes_to_notsup_without_bumping_epoch_and_undo_move_recovers() {
    let dir = tempdir().expect("tempdir");
    let music = dir.path().join("music");
    fs::create_dir_all(&music).expect("music");
    let src = music.join("src.flac");
    fs::write(&src, b"audio-bytes").expect("seed src");

    let roots = Roots::new(&music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = Arc::new(LinkIoOps {
        fail_stat: std::sync::atomic::AtomicBool::new(false),
        fail_rename_noreplace: std::sync::atomic::AtomicBool::new(true),
    });
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots,
    )
    .with_file_ops(ops);

    let err = gated_fs::hard_link(&passes, &src, music.join("dst1.flac")).expect_err("link unsupported");
    assert_eq!(err.as_root_file().expect("root file").errno, OsErrno::NotSup);
    assert_eq!(
        epoch.load(Ordering::Acquire),
        1,
        "live mount must not bump lease_epoch"
    );

    let err = gated_fs::commit_hard_link(&passes, &src, music.join("dst2.flac")).expect_err("commit link");
    assert_eq!(err.as_root_file().expect("root file").errno, OsErrno::NotSup);
    assert_eq!(
        epoch.load(Ordering::Acquire),
        1,
        "commit_hard_link must not bump lease_epoch"
    );

    let backup = music.join(".octo-replacing-1");
    let moved = gated_fs::rename(&passes, &src, &backup).expect("move to backup");
    assert!(!src.exists() && backup.exists());
    gated_fs::undo_move(&moved).expect("undo_move falls through Step 2 Io->NotSup to Step 3 rename");
    assert_eq!(fs::read(&src).expect("restored"), b"audio-bytes");
    assert!(!backup.exists());
    assert_eq!(
        epoch.load(Ordering::Acquire),
        1,
        "undo_move on live mount must not bump lease_epoch"
    );
}

#[test]
fn link_eio_on_dead_disk_still_bumps_epoch_and_aborts() {
    let dir = tempdir().expect("tempdir");
    let music = dir.path().join("music");
    fs::create_dir_all(&music).expect("music");
    let src = music.join("src.flac");
    fs::write(&src, b"audio-bytes").expect("seed src");

    let roots = Roots::new(&music, None);
    let epoch = Arc::new(AtomicU64::new(1));
    let ops = Arc::new(LinkIoOps {
        fail_stat: std::sync::atomic::AtomicBool::new(true),
        fail_rename_noreplace: std::sync::atomic::AtomicBool::new(true),
    });
    let passes = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots.clone(),
    )
    .with_file_ops(ops.clone());

    let before = epoch.load(Ordering::Acquire);
    let err = gated_fs::hard_link(&passes, &src, music.join("dst.flac")).expect_err("dead disk");
    assert_eq!(err.as_root_file().expect("root file").errno, OsErrno::Io);
    assert!(
        epoch.load(Ordering::Acquire) > before,
        "dead disk hard_link must bump lease_epoch"
    );

    let before = epoch.load(Ordering::Acquire);
    let passes2 = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots.clone(),
    )
    .with_file_ops(ops.clone());
    let err = gated_fs::commit_hard_link(&passes2, &src, music.join("dst2.flac")).expect_err("dead disk");
    assert_eq!(err.as_root_file().expect("root file").errno, OsErrno::Io);
    assert!(
        epoch.load(Ordering::Acquire) > before,
        "dead disk commit_hard_link must bump lease_epoch"
    );

    let before = epoch.load(Ordering::Acquire);
    let passes3 = PassSet::new(
        [make_pass(
            Target::MusicRoot,
            &music,
            Arc::clone(&epoch),
            &roots,
            ops.clone(),
            None,
        )],
        roots,
    )
    .with_file_ops(ops);
    let backup = music.join(".octo-replacing-dead");
    let moved = gated_fs::rename(&passes3, &src, &backup).expect("rename before disconnect");
    let err = gated_fs::undo_move(&moved).expect_err("dead disk undo_move must abort");
    assert_eq!(err.as_root_file().expect("root file").errno, OsErrno::Io);
    assert!(
        epoch.load(Ordering::Acquire) > before,
        "dead disk undo_move must bump lease_epoch"
    );
}
