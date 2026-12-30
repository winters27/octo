use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use octo_media::tags::{FixtureCommitter, TagCommitter, TagFile};
use parking_lot::Mutex;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

use super::file_lock::{FileKey, FileLocks, StreamRegistry};
use super::gated_fs::{self, FileId, FileOps, FileStat, GateAccess, OpError, OsErrno, PassSet, WriteHooks};
use super::music_file_tests::{Recorder, music_only_passes, passes_with};
use super::tag_commit::{
    CommitError, Committed, CopyCheck, FreeSpace, GatedTagCommitter, ReadSeek, Recovered, RetagDoor,
    TagCommitEnv, commit_tags, file_id, recover, words,
};
use super::tag_journal::{FileTagJournal, Step, TagJournal, Tier};

/// A file's stat and the key its lock and intent use, the same way the commit computes it, so the
/// tests read the right key on every platform (a non-Unix stat carries no device and inode).
fn stat_and_id(passes: &PassSet, path: &Path) -> (FileStat, FileId) {
    let mut stat = gated_fs::stat(passes, path).expect("stat");
    let id = file_id(&mut stat, path).expect("id");
    (stat, id)
}

fn mp3_bytes(frames: usize, v1: bool) -> Vec<u8> {
    let mut bytes = vec![0u8; 417 * frames];
    for f in 0..frames {
        bytes[f * 417..f * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    if v1 {
        let mut tag = [0u8; 128];
        tag[..3].copy_from_slice(b"TAG");
        tag[127] = 255;
        bytes.extend_from_slice(&tag);
    }
    bytes
}

fn flac_bytes(padding: usize, audio: usize) -> Vec<u8> {
    let mut bytes = b"fLaC".to_vec();
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
    let packed = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36) | 88200u64;
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    bytes.push(0x81);
    bytes.extend_from_slice(&(padding as u32).to_be_bytes()[1..]);
    bytes.resize(bytes.len() + padding, 0);
    bytes.extend(std::iter::repeat_n(0x55u8, audio));
    bytes
}

struct Space(AtomicU64);
impl FreeSpace for Space {
    fn available(&self, _dir: &Path) -> std::io::Result<u64> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

struct SameLength;
impl CopyCheck for SameLength {
    fn same_audio(&self, a: &mut dyn ReadSeek, b: &mut dyn ReadSeek, _p: &Path) -> Result<(), String> {
        let la = a.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        let lb = b.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        if la.abs_diff(lb) > 1 << 20 {
            Err("lengths differ".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
struct Door {
    links: Mutex<Vec<PathBuf>>,
    marks: Mutex<Vec<(PathBuf, FileStat)>>,
    retagged: Mutex<Vec<Vec<PathBuf>>>,
    /// The run each commit start-up recovery filed was made for.
    runs: Mutex<Vec<String>>,
    refuses: AtomicBool,
    asked_again: Mutex<Vec<PathBuf>>,
}
impl RetagDoor for Door {
    fn links_of(&self, _path: &Path, _dev: u64, _ino: u64) -> Vec<PathBuf> {
        self.links.lock().clone()
    }
    fn mark(&self, path: &Path, stat: &FileStat) {
        self.marks.lock().push((path.to_path_buf(), *stat));
    }
    fn retagged(&self, paths: &[PathBuf], _before: &FileStat) -> Result<(), String> {
        if self.refuses.load(Ordering::SeqCst) {
            return Err("the library is busy".into());
        }
        self.retagged.lock().push(paths.to_vec());
        Ok(())
    }
    fn read_again(&self, paths: &[PathBuf]) {
        self.asked_again.lock().extend(paths.iter().cloned());
    }
    fn retagged_for_run(&self, run: &str, paths: &[PathBuf], before: &FileStat) -> Result<(), String> {
        self.runs.lock().push(run.to_string());
        self.retagged(paths, before)
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    music: PathBuf,
    data: PathBuf,
    passes: PassSet,
    space: Arc<Space>,
    door: Arc<Door>,
    journal: Arc<FileTagJournal>,
    sink: Arc<Recorder>,
}

fn rig() -> Rig {
    // A bound, not a sleep: every lock in these tests is free, so no wait reaches it.
    rig_with(Duration::from_secs(10))
}

/// No edit copy (`.octo-edit-*`) is left in `dir`.
fn no_edit_copies(dir: &Path) -> bool {
    std::fs::read_dir(dir).expect("list").all(|entry| {
        !entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .starts_with(".octo-edit-")
    })
}

fn rig_with(stream_wait: Duration) -> Rig {
    let tmp = tempdir().expect("tmp");
    let (music, pool, data) = (
        tmp.path().join("music"),
        tmp.path().join("pool"),
        tmp.path().join("data"),
    );
    for d in [&music, &pool, &data] {
        std::fs::create_dir_all(d).expect("dir");
    }
    let sink = Arc::new(Recorder::default());
    let space = Arc::new(Space(AtomicU64::new(u64::MAX)));
    let door = Arc::new(Door::default());
    let journal = Arc::new(FileTagJournal::open(&data).expect("journal"));
    let env = Arc::new(TagCommitEnv {
        journal: journal.clone(),
        locks: Arc::new(FileLocks::default()),
        streams: Arc::new(StreamRegistry::default()),
        check: Arc::new(SameLength),
        space: space.clone(),
        door: Some(door.clone()),
        stream_wait,
        cancel: CancellationToken::new(),
    });
    let passes = passes_with(&music, &pool, Arc::clone(&sink)).with_write_hooks(Some(Arc::new(WriteHooks {
        sink: sink.clone(),
        tags: Some(env),
    })));
    Rig {
        _tmp: tmp,
        music,
        data,
        passes,
        space,
        door,
        journal,
        sink,
    }
}

fn title(r: &Rig, path: &Path, text: &str) -> Result<Committed, CommitError> {
    let text = text.to_string();
    commit_tags(&r.passes, "run1", path, &mut |f: &mut TagFile| {
        f.set_title(Some(&text));
        Ok(())
    })
}

#[test]
fn tier_region_writes_only_the_region_for_flac_and_mp3() {
    let r = rig();
    let flac = r.music.join("a.flac");
    std::fs::write(&flac, flac_bytes(4096, 300_000)).expect("seed");
    let ino_before = std::fs::metadata(&flac).map(|m| m.len()).expect("len");
    assert_eq!(
        title(&r, &flac, "Region").expect("commit"),
        Committed::Written(Tier::Region)
    );
    assert_eq!(
        std::fs::metadata(&flac).expect("len").len(),
        ino_before,
        "length kept"
    );
    let bytes = std::fs::read(&flac).expect("read");
    assert!(
        bytes[bytes.len() - 300_000..].iter().all(|b| *b == 0x55),
        "audio untouched"
    );
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("Region")
    );

    let mp3 = r.music.join("a.mp3");
    std::fs::write(&mp3, mp3_bytes(40, true)).expect("seed");
    FixtureCommitter
        .commit(&mp3, &mut |f| {
            f.set_title(Some("Padded first"));
            Ok(())
        })
        .expect("give it an ID3v2 tag with padding");
    assert_eq!(
        title(&r, &mp3, "Region mp3").expect("commit"),
        Committed::Written(Tier::Region)
    );
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "intent removed when done"
    );
}

#[test]
fn tier_choice_falls_to_rename_when_the_region_cannot_hold_the_edit() {
    let r = rig();
    let flac = r.music.join("b.flac");
    std::fs::write(&flac, flac_bytes(0, 5000)).expect("seed");
    let long = "x".repeat(10_000);
    assert_eq!(
        title(&r, &flac, &long).expect("commit"),
        Committed::Written(Tier::Rename)
    );
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some(long.as_str())
    );
    assert!(
        no_edit_copies(&r.music),
        "the edit copy was renamed onto the file"
    );
}

#[cfg(unix)]
mod rename_failure {
    use super::*;
    use crate::services::gate::gated_fs::{OpPath, OpenMode, RealFileOps};
    use crate::services::gate::tag_journal::TagIntent;

    const SONG: &[u8] = include_bytes!("../../../../../docs/rust-migration/fixtures/tags/input/input.m4a");

    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        Lost,
        Landed,
        Refused,
        LinkOnly,
        Blocked,
        Occupied,
        Uncertain,
        Offline,
        Cleanup,
    }

    struct RenameFault {
        fault: Fault,
        old: Mutex<Option<FileStat>>,
        moves: AtomicU64,
        links: AtomicU64,
    }

    impl FileOps for RenameFault {
        fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
            if to.display_path() != Path::new("song.m4a") {
                return RealFileOps.rename_at(from, to);
            }
            let mut old = self.old.lock();
            assert!(old.is_none(), "only one replacing rename");
            *old = Some(RealFileOps.stat_at(to)?);
            match self.fault {
                Fault::Landed => RealFileOps.rename_at(from, to)?,
                Fault::Refused => return Err(OpError::from_errno(OsErrno::Acces)),
                _ => RealFileOps.unlink_at(to)?,
            }
            Err(OpError::from_errno(if self.fault == Fault::Offline {
                OsErrno::Io
            } else {
                OsErrno::NoEnt
            }))
        }

        fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
            if path.display_path() == Path::new("song.m4a")
                && let Some(old) = *self.old.lock()
            {
                return Ok(old);
            }
            RealFileOps.stat_at(path)
        }

        fn lstat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
            self.stat_at(path)
        }

        fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<std::fs::File, OpError> {
            if path.display_path() == Path::new("song.m4a")
                && self.old.lock().is_some()
                && self.fault == Fault::Uncertain
            {
                return Err(OpError::from_errno(OsErrno::Inval));
            }
            RealFileOps.open_at(path, mode)
        }

        fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
            self.moves.fetch_add(1, Ordering::SeqCst);
            match self.fault {
                Fault::Blocked => Err(OpError::from_errno(OsErrno::NotSup)),
                Fault::LinkOnly | Fault::Cleanup => Err(OpError::from_errno(OsErrno::Exist)),
                Fault::Occupied => {
                    use std::io::Write;
                    RealFileOps
                        .open_at(to, OpenMode::CreateNew)?
                        .write_all(b"another song")
                        .expect("write");
                    Err(OpError::from_errno(OsErrno::Exist))
                }
                _ => RealFileOps.rename_noreplace_at(from, to),
            }
        }

        fn link_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
            self.links.fetch_add(1, Ordering::SeqCst);
            if self.fault == Fault::Blocked {
                return Err(OpError::from_errno(OsErrno::Acces));
            }
            RealFileOps.link_at(from, to)?;
            Err(OpError::from_errno(OsErrno::NoEnt))
        }

        fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
            if self.fault == Fault::Cleanup {
                return Err(OpError::from_errno(OsErrno::Acces));
            }
            RealFileOps.unlink_at(path)
        }
    }

    fn failing(fault: Fault) -> (Rig, PathBuf, Arc<RenameFault>) {
        let mut r = rig();
        let path = r.music.join("song.m4a");
        std::fs::write(&path, SONG).expect("seed");
        let ops = Arc::new(RenameFault {
            fault,
            old: Mutex::default(),
            moves: AtomicU64::default(),
            links: AtomicU64::default(),
        });
        r.passes = r.passes.with_file_ops(ops.clone());
        (r, path, ops)
    }

    fn replay(r: &Rig) -> Recovered {
        let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
        recover(&r.passes, &env).expect("recover")
    }

    fn check_audio(path: &Path) {
        let at = SONG.windows(4).position(|b| b == b"mdat").expect("media atom") - 4;
        let len = u32::from_be_bytes(SONG[at..at + 4].try_into().expect("atom length")) as usize;
        let bytes = std::fs::read(path).expect("song");
        assert!(bytes.windows(len).any(|b| b == &SONG[at..at + len]));
    }

    #[test]
    fn a_failed_replace_can_lose_the_name_or_land_despite_the_error() {
        let long = "m".repeat(9000);
        for (fault, moves, links) in [
            (Fault::Lost, 1, 0),
            (Fault::Landed, 0, 0),
            (Fault::LinkOnly, 1, 1),
        ] {
            let (r, path, ops) = failing(fault);
            assert_eq!(
                title(&r, &path, &long).expect("saved"),
                Committed::Written(Tier::Rename)
            );
            assert_eq!(ops.moves.load(Ordering::SeqCst), moves);
            assert_eq!(ops.links.load(Ordering::SeqCst), links);
            assert_eq!(
                TagFile::open(&path).expect("tags").title().as_deref(),
                Some(long.as_str())
            );
            check_audio(&path);
            assert!(no_edit_copies(&r.music));
            assert!(r.journal.open_intents().expect("intents").is_empty());
            assert_eq!(*r.door.runs.lock(), ["run1"]);
            assert_eq!(*r.door.retagged.lock(), [vec![path]]);
        }
    }

    #[test]
    fn a_disk_that_refuses_directory_sync_still_saves_by_rename() {
        struct NoDirSync;
        impl FileOps for NoDirSync {
            fn sync_dir_at(&self, _: OpPath<'_>) -> Result<(), OpError> {
                Err(OpError::from_errno(OsErrno::Inval))
            }
        }
        let mut r = rig();
        r.passes = r.passes.with_file_ops(Arc::new(NoDirSync));
        let path = r.music.join("song.m4a");
        std::fs::write(&path, SONG).expect("seed");
        assert_eq!(
            title(&r, &path, &"m".repeat(9000)).expect("saved"),
            Committed::Written(Tier::Rename)
        );
        assert!(r.journal.open_intents().expect("intents").is_empty());
        assert!(no_edit_copies(&r.music));
        check_audio(&path);
    }

    #[test]
    fn refusal_with_the_original_intact_drops_only_the_copy() {
        let (r, path, ops) = failing(Fault::Refused);
        assert!(matches!(
            title(&r, &path, &"m".repeat(9000)),
            Err(CommitError::OriginalKept)
        ));
        assert_eq!(std::fs::read(path).expect("song"), SONG);
        assert_eq!(ops.moves.load(Ordering::SeqCst), 0);
        assert!(no_edit_copies(&r.music));
        assert_eq!(replay(&r).settled, 1);
        assert!(r.door.retagged.lock().is_empty());
    }

    #[test]
    fn a_conflict_or_uncertain_open_never_discards_the_survivor() {
        for fault in [Fault::Occupied, Fault::Uncertain, Fault::Offline] {
            let (r, path, ops) = failing(fault);
            let error = title(&r, &path, &"m".repeat(9000)).expect_err("not confirmed");
            if fault == Fault::Offline {
                assert!(matches!(error, CommitError::Gate(_)));
            } else {
                assert!(matches!(error, CommitError::SongUnconfirmed));
                assert_eq!(replay(&r).left, std::slice::from_ref(&path));
                assert!(title(&r, &path, "not written").is_err());
            }
            if fault == Fault::Occupied {
                assert_eq!(std::fs::read(path).expect("occupant"), b"another song");
            } else {
                assert_eq!(ops.moves.load(Ordering::SeqCst), 0);
            }
            assert_eq!(ops.links.load(Ordering::SeqCst), 0);
            let rows = r.journal.open_intents().expect("intents");
            assert_eq!(rows.len(), 2);
            check_audio(rows[0].1.temp.as_ref().expect("copy"));
            assert!(r.door.retagged.lock().is_empty());
        }
    }

    #[test]
    fn a_blocked_rescue_recovers_at_start_or_before_the_next_edit() {
        let long = "m".repeat(9000);
        for startup in [true, false] {
            let (mut r, path, ops) = failing(Fault::Blocked);
            assert!(matches!(
                title(&r, &path, &long),
                Err(CommitError::SongUnconfirmed)
            ));
            assert_eq!(ops.moves.load(Ordering::SeqCst), 1);
            assert_eq!(ops.links.load(Ordering::SeqCst), 1);
            assert!(!path.exists());
            assert_eq!(r.journal.open_intents().expect("intents").len(), 2);
            r.passes = r.passes.with_file_ops(Arc::new(RealFileOps));
            if startup {
                assert_eq!(replay(&r).settled, 2);
            } else {
                assert_eq!(title(&r, &path, &long).expect("next edit"), Committed::Unchanged);
            }
            assert_eq!(replay(&r), Recovered::default());
            assert_eq!(*r.door.runs.lock(), ["run1"]);
            assert_eq!(
                TagFile::open(&path).expect("tags").title().as_deref(),
                Some(long.as_str())
            );
            check_audio(&path);
            assert!(no_edit_copies(&r.music));
        }
    }

    #[test]
    fn a_failed_cleanup_keeps_the_renamed_step_and_replays_only_once() {
        let (mut r, path, _) = failing(Fault::Cleanup);
        assert!(matches!(
            title(&r, &path, &"m".repeat(9000)),
            Err(CommitError::SongUnconfirmed)
        ));
        let rows = r.journal.open_intents().expect("intents");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].1.step, Step::Renamed);
        check_audio(&path);
        check_audio(rows[1].1.temp.as_ref().expect("copy"));
        assert!(r.door.retagged.lock().is_empty());
        r.passes = r.passes.with_file_ops(Arc::new(RealFileOps));
        assert_eq!(replay(&r).settled, 2);
        assert_eq!(replay(&r), Recovered::default());
        assert_eq!(*r.door.runs.lock(), ["run1"]);
        assert!(no_edit_copies(&r.music));
        check_audio(&path);
    }

    fn interrupted(r: &Rig) -> TagIntent {
        let path = r.music.join("song.m4a");
        let temp = r.music.join(".octo-edit-interrupted");
        std::fs::write(&path, SONG).expect("song");
        std::fs::write(&temp, SONG).expect("copy");
        let (stat, id) = stat_and_id(&r.passes, &path);
        let (_, new) = stat_and_id(&r.passes, &temp);
        TagIntent {
            tier: Tier::Rename,
            step: Step::Begun,
            run: "interrupted".into(),
            path,
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(temp),
            temp_dev: Some(new.dev),
            temp_ino: Some(new.ino),
            links: vec![],
            runs: vec![],
        }
    }

    #[test]
    fn a_copy_only_record_allows_an_empty_copy_or_a_song_grown_in_place() {
        for grown in [false, true] {
            let r = rig();
            let mut intent = interrupted(&r);
            intent.temp_dev = None;
            intent.temp_ino = None;
            r.journal.begin_copy(&intent).expect("copy intent");
            if grown {
                FixtureCommitter
                    .commit(&intent.path, &mut |file| {
                        file.set_title(Some(&"m".repeat(9000)));
                        Ok(())
                    })
                    .expect("in-place save");
                let (stat, id) = stat_and_id(&r.passes, &intent.path);
                assert_eq!(id.ino, intent.ino);
                assert!(stat.size > intent.size);
            } else {
                std::fs::write(intent.temp.as_ref().expect("copy"), b"").expect("empty copy");
            }
            let before = std::fs::read(&intent.path).expect("song");
            assert_eq!(replay(&r).settled, 1);
            assert_eq!(std::fs::read(&intent.path).expect("song"), before);
            assert!(no_edit_copies(&r.music));
            assert!(r.journal.open_intents().expect("intents").is_empty());
            title(&r, &intent.path, "another edit").expect("editable");
        }
    }

    #[test]
    fn unreliable_ids_hold_a_surviving_copy_but_not_a_missing_one() {
        let r = rig();
        let mut intent = interrupted(&r);
        intent.temp_dev = None;
        r.journal.begin(&intent).expect("incomplete ids");
        assert_eq!(replay(&r).left, [intent.path.clone()]);
        let temp = intent.temp.as_ref().expect("copy");
        check_audio(temp);
        std::fs::remove_file(temp).expect("gone");
        assert_eq!(replay(&r).settled, 1);
        assert!(r.journal.open_intents().expect("intents").is_empty());
        assert!(r.door.retagged.lock().is_empty());
        check_audio(&intent.path);
    }

    #[test]
    fn a_disk_drop_during_copy_creation_leaves_the_partial_copy_tracked() {
        struct Lost;
        impl FileOps for Lost {
            fn open_at(&self, path: OpPath<'_>, mode: OpenMode) -> Result<std::fs::File, OpError> {
                let file = RealFileOps.open_at(path, mode)?;
                if mode == OpenMode::CreateNewReadWrite {
                    return Err(OpError::from_errno(OsErrno::Io));
                }
                Ok(file)
            }
        }
        let mut r = rig();
        let path = r.music.join("song.m4a");
        std::fs::write(&path, SONG).expect("song");
        r.passes = r.passes.with_file_ops(Arc::new(Lost));
        assert!(matches!(title(&r, &path, "new"), Err(CommitError::Gate(_))));
        assert_eq!(r.journal.open_intents().expect("intents").len(), 1);
        assert!(!no_edit_copies(&r.music));
        let pool = r.music.parent().expect("test folder").join("pool");
        r.passes =
            passes_with(&r.music, &pool, r.sink.clone()).with_write_hooks(r.passes.write_hooks().cloned());
        assert_eq!(replay(&r).settled, 1);
        assert!(no_edit_copies(&r.music));
        check_audio(&path);
    }

    #[test]
    fn a_lost_hard_link_is_restored_without_replacing_again_live_or_at_replay() {
        struct LostLink {
            blocked: bool,
        }
        impl FileOps for LostLink {
            fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
                if to.display_path() == Path::new("link.m4a") {
                    RealFileOps.unlink_at(to)?;
                    return Err(OpError::from_errno(OsErrno::NoEnt));
                }
                RealFileOps.rename_at(from, to)
            }
            fn rename_noreplace_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
                if self.blocked {
                    return Err(OpError::from_errno(OsErrno::Acces));
                }
                RealFileOps.rename_noreplace_at(from, to)
            }
        }
        for blocked in [false, true] {
            let mut r = rig();
            let path = r.music.join("song.m4a");
            let link = r.music.join("link.m4a");
            std::fs::write(&path, SONG).expect("song");
            std::fs::hard_link(&path, &link).expect("link");
            r.door.links.lock().push(link.clone());
            r.passes = r.passes.with_file_ops(Arc::new(LostLink { blocked }));
            let result = title(&r, &path, &"m".repeat(9000));
            if blocked {
                assert!(matches!(result, Err(CommitError::SongUnconfirmed)));
                assert!(!link.exists());
                assert!(r.door.retagged.lock().is_empty());
                r.passes = r.passes.with_file_ops(Arc::new(RealFileOps));
                assert_eq!(replay(&r).settled, 2);
            } else {
                assert_eq!(result.expect("saved"), Committed::Written(Tier::Rename));
            }
            assert_eq!(stat_and_id(&r.passes, &link).1, stat_and_id(&r.passes, &path).1);
            assert!(!r.music.join("link.m4a.octo-edit-link").exists());
            assert!(r.journal.open_intents().expect("intents").is_empty());
            assert_eq!(*r.door.retagged.lock(), [vec![path, link]]);
        }
    }

    #[test]
    fn a_device_change_accepts_the_same_inodes_and_finishes_the_links() {
        for intact in [false, true] {
            let r = rig();
            let mut intent = interrupted(&r);
            let link = r.music.join("link.m4a");
            std::fs::hard_link(&intent.path, &link).expect("link");
            intent.links.push(link.clone());
            intent.dev ^= 1;
            intent.temp_dev = Some(intent.dev);
            let mut copy = intent.clone();
            copy.links.clear();
            copy.temp_dev = None;
            copy.temp_ino = None;
            r.journal.begin_copy(&copy).expect("copy intent");
            r.journal.begin(&intent).expect("tier intent");
            if !intact {
                std::fs::remove_file(&intent.path).expect("lost name");
            }
            assert_eq!(replay(&r).settled, 2);
            assert_eq!(replay(&r), Recovered::default());
            let (_, now) = stat_and_id(&r.passes, &intent.path);
            assert_eq!(stat_and_id(&r.passes, &link).1, now);
            if intact {
                assert_eq!(std::fs::read(&intent.path).expect("song"), SONG);
                assert_eq!(now.ino, intent.ino);
                assert!(r.door.retagged.lock().is_empty());
            } else {
                assert_eq!(Some(now.ino), intent.temp_ino);
                assert_eq!(*r.door.runs.lock(), ["interrupted"]);
                assert_eq!(*r.door.retagged.lock(), [vec![intent.path, link]]);
            }
            assert!(no_edit_copies(&r.music));
        }
    }

    #[test]
    fn a_reused_temp_name_is_neither_promoted_nor_removed() {
        for landed in [false, true] {
            let r = rig();
            let mut intent = interrupted(&r);
            intent.dev ^= 1;
            intent.temp_dev = Some(intent.dev);
            r.journal.begin(&intent).expect("tier intent");
            let temp = intent.temp.as_ref().expect("copy");
            std::fs::remove_file(&intent.path).expect("lost name");
            if landed {
                std::fs::rename(temp, &intent.path).expect("landed");
            } else {
                std::fs::rename(temp, r.data.join("elsewhere")).expect("moved");
            }
            std::fs::write(temp, SONG).expect("different file with identical bytes");
            let recovered = replay(&r);
            assert_eq!(intent.path.exists(), landed);
            assert_eq!(recovered.left.is_empty(), landed);
            assert_eq!(r.door.retagged.lock().len(), usize::from(landed));
            check_audio(temp);
        }
    }

    #[test]
    fn only_a_verified_parseable_copy_can_restore_a_missing_name() {
        for step in [Step::Begun, Step::Renamed] {
            let r = rig();
            let mut intent = interrupted(&r);
            intent.step = step;
            r.journal.begin(&intent).expect("tier intent");
            std::fs::remove_file(&intent.path).expect("lost name");
            let temp = intent.temp.as_ref().expect("copy");
            std::fs::write(temp, b"partial").expect("torn");
            assert_eq!(replay(&r).left, [intent.path.clone()]);
            assert!(!intent.path.exists());
            std::fs::write(temp, SONG).expect("whole");
            assert_eq!(replay(&r).settled, 1);
            check_audio(&intent.path);
            assert_eq!(r.door.retagged.lock().len(), 1);
        }
        let r = rig();
        let mut intent = interrupted(&r);
        intent.temp_dev = None;
        intent.temp_ino = None;
        r.journal.begin_copy(&intent).expect("copy intent");
        std::fs::remove_file(&intent.path).expect("lost name");
        assert_eq!(replay(&r).left, [intent.path.clone()]);
        assert!(!intent.path.exists());
        check_audio(intent.temp.as_ref().expect("copy"));
    }
}

#[test]
fn a_stop_mid_staged_save_recovers_to_the_whole_old_file() {
    let r = rig();
    let flac = r.music.join("stop.flac");
    let original = flac_bytes(0, 5000);
    std::fs::write(&flac, &original).expect("seed");
    let long = "x".repeat(10_000);
    let music = r.music.clone();
    // The edit outgrows the region, so it goes to a staged copy; the process stops once that
    // copy exists, before its save.
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        commit_tags(&r.passes, "stop", &flac, &mut |file: &mut TagFile| {
            file.set_title(Some(&long));
            if !no_edit_copies(&music) {
                panic!("the process stops mid-save");
            }
            Ok(())
        })
    }));
    assert!(stopped.is_err(), "the commit stopped");
    assert!(!no_edit_copies(&r.music), "the stop left its copy");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(recover(&r.passes, &env).expect("recover").settled, 1);
    assert_eq!(
        std::fs::read(&flac).expect("read"),
        original,
        "the old file, byte for byte"
    );
    assert!(no_edit_copies(&r.music), "recovery removed the copy");
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn a_region_edit_begins_no_copy_intent() {
    let r = rig();
    let flac = r.music.join("fits.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    // Journal keys count up by one per intent begun.
    let next_key = || {
        let key = r
            .journal
            .begin(&super::tag_journal::TagIntent {
                tier: Tier::Region,
                run: "count".into(),
                path: flac.clone(),
                dev: id.dev,
                ino: id.ino,
                size: stat.size,
                temp: None,
                links: vec![],
                runs: vec![],
                step: Step::Begun,
                temp_dev: None,
                temp_ino: None,
            })
            .expect("begin");
        r.journal.done(key).expect("done");
        key
    };
    let first = next_key();
    assert_eq!(
        title(&r, &flac, "Fits").expect("commit"),
        Committed::Written(Tier::Region)
    );
    assert_eq!(next_key(), first + 2, "one intent: the Region write's own");
    let grown = r.music.join("grows.flac");
    std::fs::write(&grown, flac_bytes(0, 1000)).expect("seed");
    let before = next_key();
    assert_eq!(
        title(&r, &grown, &"x".repeat(10_000)).expect("commit"),
        Committed::Written(Tier::Rename)
    );
    assert_eq!(next_key(), before + 3, "the copy's intent and the Rename's");
}

#[test]
fn recovery_removes_only_its_own_edit_copies() {
    let r = rig();
    let song = r.music.join("h.flac");
    std::fs::write(&song, flac_bytes(0, 100)).expect("seed");
    let other = r.music.join("other.flac");
    std::fs::write(&other, b"music").expect("other");
    let sub = r.music.join("sub");
    std::fs::create_dir_all(&sub).expect("dir");
    let elsewhere = sub.join(".octo-edit-z-1");
    std::fs::write(&elsewhere, b"copy").expect("elsewhere");
    let own = r.music.join(".octo-edit-z-2");
    std::fs::write(&own, b"copy").expect("own");
    let (stat, id) = stat_and_id(&r.passes, &song);
    for temp in [&other, &elsewhere, &own] {
        r.journal
            .begin(&super::tag_journal::TagIntent {
                tier: Tier::Rename,
                run: "z".into(),
                path: song.clone(),
                dev: id.dev,
                ino: id.ino,
                size: stat.size,
                temp: Some(temp.clone()),
                links: vec![],
                runs: vec![],
                step: Step::Begun,
                temp_dev: None,
                temp_ino: None,
            })
            .expect("begin");
    }
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(recover(&r.passes, &env).expect("recover").settled, 3);
    assert!(other.exists(), "a music file a row names is never removed");
    assert!(
        elsewhere.exists(),
        "an edit copy in another folder is not this row's"
    );
    assert!(!own.exists(), "its own copy is removed");
    assert!(song.exists());
}

#[test]
fn a_copy_that_cannot_be_removed_keeps_its_intent() {
    let r = rig();
    let song = r.music.join("k.flac");
    std::fs::write(&song, flac_bytes(0, 100)).expect("seed");
    // A folder under the copy's name: removing a file there fails, for root too.
    let stuck = r.music.join(".octo-edit-k-1");
    std::fs::create_dir_all(stuck.join("inside")).expect("blocker");
    let (stat, id) = stat_and_id(&r.passes, &song);
    r.journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Rename,
            run: "k".into(),
            path: song.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(stuck.clone()),
            links: vec![],
            runs: vec![],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(
        recover(&r.passes, &env).expect("recover"),
        Recovered {
            settled: 0,
            left: vec![song.clone()]
        },
        "the copy could not be removed, so its path is left open"
    );
    assert_eq!(
        r.journal.open_intents().expect("intents").len(),
        1,
        "its intent stays open"
    );
    std::fs::remove_dir_all(&stuck).expect("unblock");
    std::fs::write(&stuck, b"copy").expect("the copy");
    assert_eq!(
        recover(&r.passes, &env).expect("recover"),
        Recovered {
            settled: 1,
            left: vec![]
        }
    );
    assert!(!stuck.exists(), "the next recovery removes it");
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn a_stuck_path_keeps_its_order_and_other_paths_go_on() {
    let r = rig();
    let a = r.music.join("a-stuck.flac");
    let b = r.music.join("b-free.flac");
    for song in [&a, &b] {
        std::fs::write(song, flac_bytes(0, 100)).expect("seed");
    }
    let b_copy = r.music.join(".octo-edit-b-1");
    std::fs::write(&b_copy, b"copy").expect("b's copy");
    let begin = |path: &Path, tier: Tier, step: Step, temp: Option<PathBuf>| {
        let (stat, id) = stat_and_id(&r.passes, path);
        r.journal
            .begin(&super::tag_journal::TagIntent {
                tier,
                run: "order".into(),
                path: path.to_path_buf(),
                dev: id.dev,
                ino: id.ino,
                size: stat.size,
                temp,
                links: vec![],
                runs: vec![(0, 10)],
                step,
                temp_dev: None,
                temp_ino: None,
            })
            .expect("begin")
    };
    // A's first intent cannot be settled: a backed-up Region write whose backup is missing.
    let a_first = begin(a.as_path(), Tier::Region, Step::BackedUp, None);
    let a_second = begin(a.as_path(), Tier::Rename, Step::Begun, None);
    begin(b.as_path(), Tier::Rename, Step::Begun, Some(b_copy.clone()));
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(
        recover(&r.passes, &env).expect("one stuck path does not stop the pass"),
        Recovered {
            settled: 1,
            left: vec![a.clone()]
        }
    );
    assert!(!b_copy.exists(), "the other path is settled in the same pass");
    let open: Vec<u64> = r
        .journal
        .open_intents()
        .expect("intents")
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(
        open,
        vec![a_first, a_second],
        "both of A's intents stay open, in their order"
    );
}

#[test]
fn a_stuck_copy_does_not_hold_back_the_restore_behind_it() {
    let r = rig();
    let song = r.music.join("c-copy.flac");
    std::fs::write(&song, flac_bytes(4096, 1000)).expect("seed");
    // The copy's own intent comes first, and its copy cannot be removed.
    let stuck = r.music.join(".octo-edit-c-1");
    std::fs::create_dir_all(stuck.join("inside")).expect("blocker");
    let (stat, id) = stat_and_id(&r.passes, &song);
    let copy = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Rename,
            run: "copy-first".into(),
            path: song.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(stuck.clone()),
            links: vec![],
            runs: vec![],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    // Then the same file's own write, torn after its backup.
    let original = torn_region_write(&r, &song, "copy-first");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(
        recover(&r.passes, &env).expect("recover"),
        Recovered {
            settled: 1,
            left: vec![song.clone()]
        }
    );
    assert_eq!(
        std::fs::read(&song).expect("read"),
        original,
        "the torn write is put back"
    );
    let open: Vec<u64> = r
        .journal
        .open_intents()
        .expect("intents")
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    assert_eq!(open, vec![copy], "only the copy's intent is still open");
}

#[test]
fn unchanged_edits_write_nothing() {
    let r = rig();
    let flac = r.music.join("c.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    title(&r, &flac, "Same").expect("first");
    let before = std::fs::read(&flac).expect("read");
    r.door.retagged.lock().clear();
    assert_eq!(title(&r, &flac, "Same").expect("second"), Committed::Unchanged);
    assert_eq!(std::fs::read(&flac).expect("read"), before);
    assert!(r.door.retagged.lock().is_empty());
}

#[test]
fn unchanged_edits_of_formats_with_no_region_tier_write_nothing() {
    let r = rig();
    let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/rust-migration/fixtures/tags/input");
    for format in ["m4a", "opus"] {
        let song = r.music.join(format!("same.{format}"));
        std::fs::copy(input.join(format!("input.{format}")), &song).expect("seed");
        title(&r, &song, "Same").expect("first");
        let before = std::fs::read(&song).expect("read");
        r.door.retagged.lock().clear();
        r.door.marks.lock().clear();
        assert_eq!(
            title(&r, &song, "Same").expect("second"),
            Committed::Unchanged,
            "{format}: an edit that changes nothing is unchanged"
        );
        assert_eq!(std::fs::read(&song).expect("read"), before, "{format}");
        assert!(
            r.door.retagged.lock().is_empty(),
            "{format}: no retag is reported"
        );
        assert!(r.door.marks.lock().is_empty(), "{format}: no write is marked");
        assert!(
            r.journal.open_intents().expect("intents").is_empty(),
            "{format}: no intent is left"
        );
        assert!(no_edit_copies(&r.music), "{format}: the copy is removed");
    }
}

#[cfg(unix)]
#[test]
fn an_unchanged_edit_of_a_file_linked_outside_the_libraries_writes_nothing() {
    use std::os::unix::fs::MetadataExt;
    let r = rig();
    let flac = r.music.join("same-linked.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    title(&r, &flac, "Same").expect("first");
    let outside = r.data.join("same-linked-elsewhere.flac");
    std::fs::hard_link(&flac, &outside).expect("link outside");
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&flac)
        .expect("open")
        .set_modified(long_ago)
        .expect("date the file");
    let bytes = std::fs::read(&flac).expect("read");
    let ino = std::fs::metadata(&flac).expect("stat").ino();
    r.door.retagged.lock().clear();
    r.door.marks.lock().clear();
    assert_eq!(
        title(&r, &flac, "Same").expect("second"),
        Committed::Unchanged,
        "an edit that changes nothing is unchanged, even on a file linked outside the libraries"
    );
    assert!(r.door.marks.lock().is_empty(), "no write is marked");
    assert!(r.door.retagged.lock().is_empty(), "no retag is reported");
    let after = std::fs::metadata(&flac).expect("stat");
    assert_eq!(
        after.modified().expect("mtime"),
        long_ago,
        "no byte of the file is written"
    );
    assert_eq!(after.ino(), ino, "the same inode");
    assert_eq!(
        std::fs::metadata(&outside).expect("stat").ino(),
        ino,
        "the outside link still names the file"
    );
    assert_eq!(std::fs::read(&flac).expect("read"), bytes);
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "no intent is left"
    );
    assert!(no_edit_copies(&r.music), "the copy is removed");
}

#[test]
fn backup_space_and_free_space_refuse_before_any_change() {
    let r = rig();
    let flac = r.music.join("d.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    let before = std::fs::read(&flac).expect("read");
    r.space.0.store(1024, Ordering::SeqCst);
    let err = title(&r, &flac, "No room").expect_err("refused");
    assert_eq!(err.to_string(), words::NO_DATA_SPACE);
    assert_eq!(std::fs::read(&flac).expect("read"), before);
    let small = r.music.join("e.flac");
    std::fs::write(&small, flac_bytes(0, 1000)).expect("seed");
    let err = title(&r, &small, &"y".repeat(10_000)).expect_err("refused");
    assert_eq!(err.to_string(), words::NO_MUSIC_SPACE);
}

#[test]
fn durable_intent_and_fsync_order_recover_after_a_crash_mid_region_write() {
    let r = rig();
    let flac = r.music.join("f.flac");
    let original = flac_bytes(4096, 1000);
    std::fs::write(&flac, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let runs = vec![(0u64, 4u64 + 38 + 4 + 4096)];
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "crash".into(),
            path: flac.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(key, "region", &mut &original[..runs[0].1 as usize])
        .expect("backup");
    r.journal.step(key, Step::BackedUp).expect("step");
    // The crash: half the region overwritten.
    let mut torn = original.clone();
    torn[10..200].fill(0xEE);
    std::fs::write(&flac, &torn).expect("torn");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(recover(&r.passes, &env).expect("recover").settled, 1);
    assert_eq!(std::fs::read(&flac).expect("read"), original);
    assert!(r.journal.open_intents().expect("intents").is_empty());
    assert!(
        !r.data.join("edit-runs/crash").exists(),
        "backups removed at done"
    );
}

#[test]
fn rename_recovery_after_the_rename_finishes_forward_and_before_it_drops_the_copy() {
    let r = rig();
    let a = r.music.join("g.flac");
    std::fs::write(&a, flac_bytes(0, 100)).expect("seed");
    let link = r.music.join("g-link.flac");
    std::fs::hard_link(&a, &link).expect("link");
    let (stat, id) = stat_and_id(&r.passes, &a);
    let temp = r.music.join(".octo-edit-x-1");
    std::fs::write(&temp, b"new bytes").expect("temp");
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Rename,
            run: "x".into(),
            path: a.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(temp.clone()),
            links: vec![link.clone()],
            runs: vec![],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    std::fs::rename(&temp, &a).expect("the rename happened");
    r.journal.step(key, Step::Renamed).expect("step");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    recover(&r.passes, &env).expect("recover");
    assert_eq!(
        std::fs::read(&link).expect("link"),
        b"new bytes",
        "the other link points at the new file"
    );
    assert_eq!(r.door.retagged.lock().len(), 1);
}

/// A Rename intent for `a` (hard-linked at `link`) with its staged copy's id recorded. Answers
/// the journal key and the staged copy's path. Unix only: elsewhere a file's id is a hash of its
/// path, so the staged copy's id and the id read back at `a` after the rename never match.
#[cfg(unix)]
fn rename_intent_with_new_id(r: &Rig, a: &Path, link: &Path) -> (u64, PathBuf) {
    let (stat, id) = stat_and_id(&r.passes, a);
    let temp = r.music.join(".octo-edit-y-1");
    std::fs::write(&temp, b"new bytes").expect("temp");
    let (_, new) = stat_and_id(&r.passes, &temp);
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Rename,
            run: "y".into(),
            path: a.to_path_buf(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(temp.clone()),
            links: vec![link.to_path_buf()],
            runs: vec![],
            step: Step::Begun,
            temp_dev: Some(new.dev),
            temp_ino: Some(new.ino),
        })
        .expect("begin");
    (key, temp)
}

#[cfg(unix)]
#[test]
fn tier_three_recovery_leaves_a_path_that_no_longer_holds_the_new_file() {
    let r = rig();
    let a = r.music.join("j.flac");
    std::fs::write(&a, flac_bytes(0, 100)).expect("seed");
    let link = r.music.join("j-link.flac");
    std::fs::hard_link(&a, &link).expect("link");
    let old = std::fs::read(&a).expect("old bytes");
    let (key, temp) = rename_intent_with_new_id(&r, &a, &link);
    std::fs::rename(&temp, &a).expect("the rename happened");
    r.journal.step(key, Step::Renamed).expect("step");
    // Before recovery runs, something else takes the edited path.
    let other = r.music.join("other.flac");
    std::fs::write(&other, b"someone else's file").expect("other");
    std::fs::rename(&other, &a).expect("replaced");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    recover(&r.passes, &env).expect("recover");
    assert_eq!(
        std::fs::read(&a).expect("a"),
        b"someone else's file",
        "the path is left as it is"
    );
    assert_eq!(
        std::fs::read(&link).expect("link"),
        old,
        "the link is not pointed at the other file"
    );
    assert!(r.door.retagged.lock().is_empty());
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[cfg(unix)]
#[test]
fn tier_three_recovery_finishes_a_rename_that_landed_before_its_step() {
    let r = rig();
    let a = r.music.join("k.flac");
    std::fs::write(&a, flac_bytes(0, 100)).expect("seed");
    let link = r.music.join("k-link.flac");
    std::fs::hard_link(&a, &link).expect("link");
    let (_, temp) = rename_intent_with_new_id(&r, &a, &link);
    // The crash: the rename landed, its step was never recorded.
    std::fs::rename(&temp, &a).expect("the rename happened");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    recover(&r.passes, &env).expect("recover");
    assert_eq!(
        std::fs::read(&link).expect("link"),
        b"new bytes",
        "the link follows the new file"
    );
    assert_eq!(r.door.retagged.lock().len(), 1);
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn start_up_recovery_settles_a_pool_file_write() {
    let r = rig();
    let pool = r.music.parent().expect("the test folder").join("pool");
    let song = pool.join(".pool/p.flac");
    std::fs::create_dir_all(song.parent().expect("a folder")).expect("folders");
    let original = flac_bytes(4096, 1000);
    std::fs::write(&song, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &song);
    let runs = vec![(0u64, 4u64 + 38 + 4 + 4096)];
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "pool-crash".into(),
            path: song.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(key, "region", &mut &original[..runs[0].1 as usize])
        .expect("backup");
    r.journal.step(key, Step::BackedUp).expect("step");
    let mut torn = original.clone();
    torn[10..200].fill(0xEE);
    std::fs::write(&song, &torn).expect("torn");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let music_only = music_only_passes(&r.music, &pool, Arc::clone(&r.sink));
    assert_eq!(
        recover(&music_only, &env).expect("recover").settled,
        0,
        "the music passes leave a pool file's intent open"
    );
    assert_eq!(r.journal.open_intents().expect("intents").len(), 1);
    assert_eq!(
        recover(&r.passes, &env).expect("recover").settled,
        1,
        "passes over both roots settle it"
    );
    assert_eq!(std::fs::read(&song).expect("read"), original);
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

/// A Region write of `song` torn by a stop after its backup, recorded for `run`. Answers the
/// song's bytes before the write.
fn torn_region_write(r: &Rig, song: &Path, run: &str) -> Vec<u8> {
    std::fs::create_dir_all(song.parent().expect("a folder")).expect("folders");
    let original = flac_bytes(4096, 1000);
    std::fs::write(song, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, song);
    let runs = vec![(0u64, 4u64 + 38 + 4 + 4096)];
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: run.into(),
            path: song.to_path_buf(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(key, "region", &mut &original[..runs[0].1 as usize])
        .expect("backup");
    r.journal.step(key, Step::BackedUp).expect("step");
    let mut torn = original.clone();
    torn[10..200].fill(0xEE);
    std::fs::write(song, &torn).expect("torn");
    original
}

/// A Region write of a pool file torn by a stop after its backup, with the pool beside the music
/// folder. Answers the pool folder, the song and its bytes before the write.
fn torn_pool_write(r: &Rig) -> (PathBuf, PathBuf, Vec<u8>) {
    let pool = r.music.parent().expect("the test folder").join("pool");
    let song = pool.join(".pool/q.flac");
    let original = torn_region_write(r, &song, "pool-stop");
    (pool, song, original)
}

/// The Family pool where the default member folder puts it: inside the music folder.
fn nested_pool(r: &Rig) -> PathBuf {
    let pool = r.music.join(".octo-family");
    std::fs::create_dir_all(&pool).expect("pool");
    pool
}

/// The music folder's start-up pass as `recover_tag_writes` makes it: what it settled and
/// whether an open intent left after it needs the pool.
fn music_pass(
    r: &Rig,
    pool: &Path,
    env: &Arc<TagCommitEnv>,
) -> anyhow::Result<Option<(Result<Recovered, CommitError>, bool)>> {
    let music_only = music_only_passes(&r.music, pool, Arc::clone(&r.sink));
    let handled = recover(&music_only, env);
    let pool_left = r
        .journal
        .open_intents()
        .expect("intents")
        .iter()
        .any(|(_, intent)| super::tag_commit::needs_pool(&music_only, intent));
    Ok(Some((handled, pool_left)))
}

#[test]
fn with_family_off_a_leftover_pool_intent_never_holds_up_start_up() {
    let r = rig();
    // The default layout: the member folder, and so the pool root, is always set inside the
    // music folder, Family on or off.
    let pool = nested_pool(&r);
    let song = pool.join(".pool/n.flac");
    let original = torn_region_write(&r, &song, "pool-stop");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let asked = std::sync::atomic::AtomicBool::new(false);
    let music = music_pass(&r, &pool, &env);
    assert!(
        matches!(music, Ok(Some((Ok(Recovered { settled: 0, .. }), true)))),
        "the music pass leaves the pool intent open and says so"
    );
    let (first, rest) =
        futures::executor::block_on(super::tag_commit::recover_in_order(music, false, || {
            asked.store(true, Ordering::SeqCst);
            std::future::ready::<super::tag_commit::RecoveryPass>(Ok(Some(recover(&r.passes, &env))))
        }));
    assert_eq!(
        first
            .expect("runs")
            .expect("not cancelled")
            .expect("recovers")
            .settled,
        0
    );
    assert!(rest.is_none(), "no second pass");
    assert!(
        !asked.load(Ordering::SeqCst),
        "the both-folders pass, which would wait for the pool, never starts"
    );
    assert_eq!(
        r.journal.open_intents().expect("intents").len(),
        1,
        "the pool intent waits for a start with Family on"
    );
    assert_ne!(std::fs::read(&song).expect("read"), original);
}

#[test]
fn with_family_on_start_up_recovery_settles_a_pool_intent() {
    let r = rig();
    let pool = nested_pool(&r);
    let song = pool.join(".pool/o.flac");
    let original = torn_region_write(&r, &song, "pool-stop");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let both = passes_with(&r.music, &pool, Arc::clone(&r.sink));
    let asked = std::sync::atomic::AtomicBool::new(false);
    let (first, rest) = futures::executor::block_on(super::tag_commit::recover_in_order(
        music_pass(&r, &pool, &env),
        true,
        || {
            asked.store(true, Ordering::SeqCst);
            std::future::ready::<super::tag_commit::RecoveryPass>(Ok(Some(recover(&both, &env))))
        },
    ));
    assert_eq!(
        first
            .expect("runs")
            .expect("not cancelled")
            .expect("recovers")
            .settled,
        0
    );
    assert!(asked.load(Ordering::SeqCst), "the both-folders pass runs");
    let rest = rest
        .expect("a second pass")
        .expect("runs")
        .expect("not cancelled")
        .expect("recovers");
    assert_eq!(rest.settled, 1, "the pool file's write is settled");
    assert_eq!(std::fs::read(&song).expect("read"), original);
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn a_music_pass_that_stops_on_an_error_still_goes_on_to_the_family_pass() {
    let r = rig();
    let (_pool, song, original) = torn_pool_write(&r);
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let asked = std::sync::atomic::AtomicBool::new(false);
    // The music pass stopped on a music file it could not settle; the pool intent is still open.
    let music = Ok(Some((
        Err(CommitError::NotSafe("a music file could not be put back".into())),
        true,
    )));
    let (first, rest) = futures::executor::block_on(super::tag_commit::recover_in_order(music, true, || {
        asked.store(true, Ordering::SeqCst);
        std::future::ready::<super::tag_commit::RecoveryPass>(Ok(Some(recover(&r.passes, &env))))
    }));
    assert!(
        first.expect("runs").expect("not cancelled").is_err(),
        "the music pass's error is answered"
    );
    assert!(asked.load(Ordering::SeqCst), "the both-folders pass still runs");
    let rest = rest
        .expect("a second pass")
        .expect("runs")
        .expect("not cancelled")
        .expect("recovers");
    assert_eq!(rest.settled, 1, "the pool file's write is settled");
    assert_eq!(std::fs::read(&song).expect("read"), original);
}

#[test]
fn needs_pool_reads_each_path_by_its_longest_root() {
    let r = rig();
    let pool = nested_pool(&r);
    let music_only = music_only_passes(&r.music, &pool, Arc::clone(&r.sink));
    let intent = |path: PathBuf, links: Vec<PathBuf>| super::tag_journal::TagIntent {
        tier: Tier::Region,
        run: "n".into(),
        path,
        dev: 1,
        ino: 1,
        size: 1,
        temp: None,
        links,
        runs: vec![],
        step: Step::BackedUp,
        temp_dev: None,
        temp_ino: None,
    };
    let music_file = intent(r.music.join("a.flac"), vec![]);
    let pool_file = intent(pool.join(".pool/a.flac"), vec![]);
    let pool_link = intent(r.music.join("b.flac"), vec![pool.join("member/b.flac")]);
    assert!(
        !super::tag_commit::needs_pool(&music_only, &music_file),
        "a music file needs only the music pass"
    );
    assert!(
        super::tag_commit::needs_pool(&music_only, &pool_file),
        "a file inside the nested pool needs the pool"
    );
    assert!(
        super::tag_commit::needs_pool(&music_only, &pool_link),
        "a link inside the nested pool needs the pool"
    );
}

#[test]
fn with_the_pool_inside_the_music_folder_music_passes_leave_pool_files_to_both() {
    let r = rig();
    let pool = nested_pool(&r);
    let song = pool.join(".pool/m.flac");
    let original = torn_region_write(&r, &song, "nested");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let music_only = music_only_passes(&r.music, &pool, Arc::clone(&r.sink));
    assert_eq!(
        recover(&music_only, &env)
            .expect("the music pass skips the pool file instead of failing on it")
            .settled,
        0
    );
    assert_eq!(
        r.journal.open_intents().expect("intents").len(),
        1,
        "the pool file's intent stays open"
    );
    let both = passes_with(&r.music, &pool, Arc::clone(&r.sink));
    assert_eq!(
        recover(&both, &env).expect("recover").settled,
        1,
        "passes over both roots settle it"
    );
    assert_eq!(std::fs::read(&song).expect("read"), original);
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn recovery_leaves_a_file_written_again_since_the_stop() {
    let r = rig();
    let song = r.music.join("again.flac");
    torn_region_write(&r, &song, "again");
    // After the stop, something else writes the file again with a different length.
    std::fs::write(&song, b"a newer file").expect("newer");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(recover(&r.passes, &env).expect("recover").settled, 1);
    assert_eq!(
        std::fs::read(&song).expect("read"),
        b"a newer file",
        "the old region is not put over the newer write"
    );
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "the intent is closed"
    );
}

#[cfg(unix)]
#[test]
fn in_place_recovery_leaves_a_path_that_holds_another_file() {
    let r = rig();
    let song = r.music.join("whole.flac");
    let original = flac_bytes(0, 2000);
    std::fs::write(&song, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &song);
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::InPlace,
            run: "whole".into(),
            path: song.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: vec![],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(key, "orig", &mut &original[..])
        .expect("backup");
    r.journal.step(key, Step::BackedUp).expect("step");
    // After the stop, another file is renamed onto the path.
    let other = r.music.join("other-whole.flac");
    std::fs::write(&other, b"someone else's file").expect("other");
    std::fs::rename(&other, &song).expect("replaced");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    assert_eq!(recover(&r.passes, &env).expect("recover").settled, 1);
    assert_eq!(
        std::fs::read(&song).expect("read"),
        b"someone else's file",
        "the other file is left as it is"
    );
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn a_recovered_rename_is_filed_under_its_run() {
    let r = rig();
    let a = r.music.join("filed.flac");
    std::fs::write(&a, flac_bytes(0, 100)).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &a);
    let temp = r.music.join(".octo-edit-filed-1");
    std::fs::write(&temp, b"new bytes").expect("temp");
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Rename,
            run: "run-7".into(),
            path: a.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: Some(temp.clone()),
            links: vec![],
            runs: vec![],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    std::fs::rename(&temp, &a).expect("the rename happened");
    r.journal.step(key, Step::Renamed).expect("step");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    recover(&r.passes, &env).expect("recover");
    assert_eq!(
        *r.door.runs.lock(),
        ["run-7"],
        "the door commit is filed under the intent's run"
    );
    assert_eq!(r.door.retagged.lock().len(), 1);
}

#[test]
fn hard_links_inside_the_libraries_are_repointed_and_outside_ones_go_in_place() {
    let r = rig();
    let a = r.music.join("h.flac");
    std::fs::write(&a, flac_bytes(0, 2000)).expect("seed");
    let inside = r.music.join("h2.flac");
    std::fs::hard_link(&a, &inside).expect("link");
    r.door.links.lock().push(inside.clone());
    title(&r, &a, &"z".repeat(9000)).expect("rename tier");
    assert_eq!(
        std::fs::read(&a).expect("a"),
        std::fs::read(&inside).expect("inside")
    );

    let b = r.music.join("i.flac");
    std::fs::write(&b, flac_bytes(0, 2000)).expect("seed");
    let outside = r.data.join("elsewhere.flac");
    std::fs::hard_link(&b, &outside).expect("link outside");
    r.door.links.lock().clear();
    assert_eq!(
        title(&r, &b, &"w".repeat(9000)).expect("in place"),
        Committed::Written(Tier::InPlace)
    );
    assert_eq!(
        std::fs::read(&b).expect("b"),
        std::fs::read(&outside).expect("outside"),
        "same inode kept"
    );
}

#[cfg(unix)]
#[test]
fn a_save_by_rename_keeps_the_files_permission_bits() {
    use std::os::unix::fs::PermissionsExt;
    let r = rig();
    for (name, mode) in [("m640.flac", 0o640), ("m751.flac", 0o751)] {
        let flac = r.music.join(name);
        std::fs::write(&flac, flac_bytes(0, 5000)).expect("seed");
        std::fs::set_permissions(&flac, std::fs::Permissions::from_mode(mode)).expect("chmod");
        assert_eq!(
            title(&r, &flac, &"m".repeat(10_000)).expect("commit"),
            Committed::Written(Tier::Rename)
        );
        assert_eq!(
            std::fs::metadata(&flac).expect("meta").permissions().mode() & 0o7777,
            mode,
            "{name} keeps its permission bits"
        );
    }
}

struct RefusesOwner;

impl FileOps for RefusesOwner {
    fn set_owner_of(&self, _file: &std::fs::File, _uid: u32, _gid: u32) -> Result<(), OpError> {
        Err(OpError::from_errno(OsErrno::Perm))
    }
}

struct RefusesWrites {
    owner: bool,
    open: AtomicBool,
}

impl FileOps for RefusesWrites {
    fn set_owner_of(&self, file: &std::fs::File, uid: u32, gid: u32) -> Result<(), OpError> {
        if self.owner {
            return Err(OpError::from_errno(OsErrno::Perm));
        }
        gated_fs::RealFileOps.set_owner_of(file, uid, gid)
    }

    fn open_at(
        &self,
        path: gated_fs::OpPath<'_>,
        mode: gated_fs::OpenMode,
    ) -> Result<std::fs::File, OpError> {
        if mode == gated_fs::OpenMode::ReadWrite && self.open.load(Ordering::SeqCst) {
            return Err(OpError::from_errno(OsErrno::Acces));
        }
        gated_fs::RealFileOps.open_at(path, mode)
    }
}

fn no_intent_and_no_backup(r: &Rig) {
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "no intent is left open"
    );
    let left: Vec<PathBuf> = std::fs::read_dir(r.journal.backup_dir())
        .expect("the backup folder")
        .flat_map(|run| {
            std::fs::read_dir(run.expect("a run folder").path())
                .into_iter()
                .flatten()
        })
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == "region" || ext == "orig")
        })
        .collect();
    assert!(left.is_empty(), "no backup is left: {left:?}");
}

#[test]
fn a_save_that_cannot_keep_the_owner_writes_in_place_and_never_renames() {
    let mut r = rig();
    r.passes = r.passes.with_file_ops(Arc::new(RefusesOwner));
    let flac = r.music.join("owned.flac");
    std::fs::write(&flac, flac_bytes(0, 5000)).expect("seed");
    let (_, id) = stat_and_id(&r.passes, &flac);
    let long = "o".repeat(10_000);
    assert_eq!(
        title(&r, &flac, &long).expect("commit"),
        Committed::Written(Tier::InPlace),
        "no rename"
    );
    assert_eq!(
        stat_and_id(&r.passes, &flac).1,
        id,
        "the same file, so its owner and group stay"
    );
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some(long.as_str())
    );
    assert!(no_edit_copies(&r.music), "the copy is gone");
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "every intent is closed"
    );
}

#[test]
fn a_save_the_owner_refuses_in_place_says_so_and_leaves_no_intent_or_backup() {
    let mut r = rig();
    r.passes = r.passes.with_file_ops(Arc::new(RefusesWrites {
        owner: true,
        open: AtomicBool::new(true),
    }));
    let flac = r.music.join("locked.flac");
    std::fs::write(&flac, flac_bytes(0, 5000)).expect("seed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&flac, std::fs::Permissions::from_mode(0o444)).expect("chmod");
    }
    let before = std::fs::read(&flac).expect("read");
    let err = title(&r, &flac, &"o".repeat(10_000)).expect_err("refused");
    no_intent_and_no_backup(&r);
    assert!(matches!(err, CommitError::OwnerKept), "{err:?}");
    assert_eq!(err.to_string(), words::OWNER_KEPT);
    assert_eq!(
        std::fs::read(&flac).expect("read"),
        before,
        "the file is left as it was"
    );
    assert!(no_edit_copies(&r.music), "the copy is gone");
}

#[test]
fn a_refused_open_in_any_tier_leaves_nothing_and_the_song_can_be_edited_again() {
    let input = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/rust-migration/fixtures/tags/input");
    let mut r = rig();
    let ops = Arc::new(RefusesWrites {
        owner: false,
        open: AtomicBool::new(false),
    });
    r.passes = r.passes.with_file_ops(ops.clone());
    let flac = r.music.join("region.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    let opus = r.music.join("runs.opus");
    std::fs::copy(input.join("input.opus"), &opus).expect("seed");
    title(&r, &opus, "Same").expect("the first save");
    let linked = r.music.join("linked.flac");
    std::fs::write(&linked, flac_bytes(0, 2000)).expect("seed");
    std::fs::hard_link(&linked, r.data.join("linked-elsewhere.flac")).expect("link outside");
    let long = "w".repeat(9000);
    for (song, text, tier) in [
        (&flac, "Fits", Tier::Region),
        (&opus, "Sane", Tier::Runs),
        (&linked, long.as_str(), Tier::InPlace),
    ] {
        ops.open.store(true, Ordering::SeqCst);
        let before = std::fs::read(song).expect("read");
        let err = title(&r, song, text).expect_err("the open is refused");
        assert!(matches!(err, CommitError::NotWritable), "{tier:?}: {err:?}");
        assert_eq!(err.to_string(), words::NOT_WRITABLE, "{tier:?}");
        no_intent_and_no_backup(&r);
        assert_eq!(
            std::fs::read(song).expect("read"),
            before,
            "{tier:?}: no byte is written"
        );
        ops.open.store(false, Ordering::SeqCst);
        assert_eq!(
            title(&r, song, text).expect("the next edit"),
            Committed::Written(tier),
            "{tier:?}: nothing stuck is left, so the song can be edited again"
        );
    }
}

#[test]
fn a_region_write_never_reads_links_under_a_root_its_passes_lack() {
    let r = rig();
    let pool = r.music.parent().expect("the test folder").join("pool");
    let passes = music_only_passes(&r.music, &pool, Arc::clone(&r.sink))
        .with_write_hooks(r.passes.write_hooks().cloned());
    let flac = r.music.join("doors.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    let door_link = pool.join("doors.flac");
    r.door.links.lock().push(door_link.clone());
    let done = commit_tags(&passes, "run1", &flac, &mut |f: &mut TagFile| {
        f.set_title(Some("Region"));
        Ok(())
    })
    .expect("a region write keeps the file, so it needs no link");
    assert_eq!(done, Committed::Written(Tier::Region));
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("Region")
    );
    assert_eq!(
        r.door.retagged.lock().last().cloned(),
        Some(vec![flac.clone(), door_link]),
        "the door is told its own links as it listed them"
    );
}

#[test]
fn the_committer_counts_a_saved_file_the_library_has_not_taken_yet_as_saved() {
    let r = rig();
    let flac = r.music.join("later.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    r.door.refuses.store(true, Ordering::SeqCst);
    GatedTagCommitter::new(&r.passes)
        .commit(&flac, &mut |f| {
            f.set_title(Some("Saved"));
            Ok(())
        })
        .expect("a written file is saved, and the library reads it at its next pass");
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("Saved")
    );
    assert_eq!(r.door.asked_again.lock().clone(), vec![flac.clone()]);
}

#[cfg(unix)]
#[test]
fn a_save_by_rename_run_as_root_keeps_the_files_owner_and_group() {
    use std::os::unix::fs::MetadataExt;
    let r = rig();
    let probe = r.data.join("whoami");
    std::fs::write(&probe, b"").expect("probe");
    if std::fs::metadata(&probe).expect("probe").uid() != 0 {
        eprintln!("skipped: not running as root");
        return;
    }
    let flac = r.music.join("theirs.flac");
    std::fs::write(&flac, flac_bytes(0, 5000)).expect("seed");
    std::os::unix::fs::chown(&flac, Some(1000), Some(1000)).expect("chown");
    assert_eq!(
        title(&r, &flac, &"r".repeat(10_000)).expect("commit"),
        Committed::Written(Tier::Rename)
    );
    let meta = std::fs::metadata(&flac).expect("meta");
    assert_eq!((meta.uid(), meta.gid()), (1000, 1000), "owner and group kept");
}

#[test]
fn pool_symlinks_are_kept_and_the_target_is_edited() {
    let r = rig();
    let pool_file = r.music.parent().expect("parent").join("pool/p.flac");
    std::fs::write(&pool_file, flac_bytes(4096, 100)).expect("seed");
    let member = r.music.join("p.flac");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&pool_file, &member).expect("symlink");
    #[cfg(unix)]
    {
        title(&r, &member, "Through the link").expect("commit");
        assert!(
            std::fs::symlink_metadata(&member)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            TagFile::open(&pool_file).expect("open").title().as_deref(),
            Some("Through the link")
        );
    }
}

#[cfg(unix)]
#[test]
fn a_link_path_that_now_holds_another_file_is_left_alone() {
    let r = rig();
    let a = r.music.join("l.flac");
    std::fs::write(&a, flac_bytes(0, 2000)).expect("seed");
    let inside = r.music.join("l2.flac");
    std::fs::hard_link(&a, &inside).expect("link");
    let other = r.music.join("other.flac");
    std::fs::write(&other, b"another song").expect("another file");
    r.door.links.lock().extend([inside.clone(), other.clone()]);
    assert_eq!(
        title(&r, &a, &"n".repeat(9000)).expect("commit"),
        Committed::Written(Tier::Rename)
    );
    assert_eq!(
        std::fs::read(&a).expect("a"),
        std::fs::read(&inside).expect("inside")
    );
    assert_eq!(
        std::fs::read(&other).expect("other"),
        b"another song",
        "the other file is left alone"
    );
    assert_eq!(
        r.door.retagged.lock().last().cloned(),
        Some(vec![a.clone(), inside.clone()]),
        "only the paths that held the song are reported"
    );
}

#[test]
fn refusals_say_what_happened() {
    let r = rig();
    let wv = r.music.join("a.wv");
    std::fs::write(&wv, b"wvpk").expect("seed");
    let err = title(&r, &wv, "x").expect_err("refused");
    assert!(matches!(err, CommitError::Unsupported | CommitError::Tags(_)));
    let committer = GatedTagCommitter::new(&r.passes);
    let flac = r.music.join("j.flac");
    std::fs::write(&flac, flac_bytes(4096, 100)).expect("seed");
    committer
        .commit(&flac, &mut |f| {
            f.set_title(Some("ok"));
            Ok(())
        })
        .expect("commit through the trait");
    assert_eq!(r.door.marks.lock().len(), 1, "one door mark per write");
    let _ = &r.sink;
}

#[test]
fn a_door_that_fails_after_the_write_says_it_was_saved_and_asks_for_a_read() {
    let r = rig();
    let flac = r.music.join("d.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    r.door.refuses.store(true, Ordering::SeqCst);
    let err = title(&r, &flac, "Saved anyway").expect_err("the library did not take it");
    assert!(matches!(err, CommitError::SavedNotListed(_)), "{err:?}");
    assert_eq!(err.to_string(), words::SAVED_NOT_LISTED);
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("Saved anyway"),
        "the file holds the new tags"
    );
    assert_eq!(
        r.door.asked_again.lock().clone(),
        vec![flac.clone()],
        "the path is queued for the next pass"
    );
}

#[test]
fn a_read_only_file_on_the_region_tier_says_octo_may_not_change_it() {
    let mut r = rig();
    r.passes = r.passes.with_file_ops(Arc::new(RefusesWrites {
        owner: false,
        open: AtomicBool::new(true),
    }));
    let flac = r.music.join("read-only.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&flac, std::fs::Permissions::from_mode(0o444)).expect("chmod");
    }
    let before = std::fs::read(&flac).expect("read");
    let err = title(&r, &flac, "Fits").expect_err("refused");
    no_intent_and_no_backup(&r);
    assert_eq!(err.to_string(), words::NOT_WRITABLE);
    assert!(matches!(err, CommitError::NotWritable), "{err:?}");
    assert_eq!(
        std::fs::read(&flac).expect("read"),
        before,
        "the file is left as it was"
    );
}

#[test]
fn bytes_read_for_a_region_write_stay_near_the_region() {
    let r = rig();
    let flac = r.music.join("k.flac");
    let audio = 8 * 1024 * 1024;
    std::fs::write(&flac, flac_bytes(4096, audio)).expect("seed");
    let read_before = bytes_this_thread_read();
    let done = title(&r, &flac, "Small").expect("commit");
    if let (Some(before), Some(after)) = (read_before, bytes_this_thread_read()) {
        let read = after - before;
        assert!(
            read < 256 * 1024,
            "a region write read {read} bytes of a file with {audio} bytes of audio"
        );
    }
    assert_eq!(done, Committed::Written(Tier::Region));
    assert!(no_edit_copies(&r.music));
    let bytes = std::fs::read(&flac).expect("read");
    assert!(
        bytes[bytes.len() - audio..].iter().all(|b| *b == 0x55),
        "audio untouched"
    );
}

#[cfg(target_os = "linux")]
fn bytes_this_thread_read() -> Option<u64> {
    let io = std::fs::read_to_string("/proc/thread-self/io").expect("the kernel counts this thread's reads");
    io.lines()
        .find_map(|line| line.strip_prefix("rchar:"))
        .map(|count| count.trim().parse().expect("rchar is a number"))
}

#[cfg(not(target_os = "linux"))]
fn bytes_this_thread_read() -> Option<u64> {
    None
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::yield_now();
    }
}

#[test]
fn an_in_place_write_waits_for_a_stream_that_opened_while_it_queued_for_the_lock() {
    let r = rig_with(Duration::from_secs(60));
    let b = r.music.join("s.flac");
    std::fs::write(&b, flac_bytes(0, 2000)).expect("seed");
    let outside = r.data.join("s-elsewhere.flac");
    std::fs::hard_link(&b, &outside).expect("link outside");
    let (_, id) = stat_and_id(&r.passes, &b);
    let key = FileKey {
        dev: id.dev,
        ino: id.ino,
    };
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let before = std::fs::read(&b).expect("read");
    let reader = env.locks.shared_blocking(key);
    std::thread::scope(|scope| {
        let commit = scope.spawn(|| title(&r, &b, &"q".repeat(9000)));
        until("the commit queues for the exclusive side", || {
            env.locks.writers_waiting(key) == 1
        });
        let stream = env.streams.begin(key);
        drop(reader);
        until(
            "the commit lets go of the lock it took while the stream was open",
            || env.locks.try_exclusive(key).is_some(),
        );
        assert_eq!(
            std::fs::read(&b).expect("read"),
            before,
            "no byte written while a stream is open"
        );
        assert!(!commit.is_finished(), "the commit waits for the stream");
        drop(stream);
        let committed = commit.join().expect("join").expect("commit");
        assert_eq!(committed, Committed::Written(Tier::InPlace));
    });
    assert_eq!(
        TagFile::open(&b).expect("open").title().as_deref(),
        Some("q".repeat(9000).as_str())
    );
}

#[test]
fn a_region_write_queued_behind_a_reader_gives_up_on_the_apps_stop() {
    let r = rig_with(Duration::from_secs(60));
    let flac = r.music.join("u.flac");
    std::fs::write(&flac, flac_bytes(4096, 2000)).expect("seed");
    let (_, id) = stat_and_id(&r.passes, &flac);
    let key = FileKey {
        dev: id.dev,
        ino: id.ino,
    };
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let before = std::fs::read(&flac).expect("read");
    let reader = env.locks.shared_blocking(key);
    std::thread::scope(|scope| {
        let commit = scope.spawn(|| title(&r, &flac, "Never written"));
        until("the region write queues for the exclusive side", || {
            env.locks.writers_waiting(key) == 1
        });
        env.cancel.cancel();
        let started = std::time::Instant::now();
        while !commit.is_finished() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        let ended = commit.is_finished();
        // Let go before any assert, so a failing run ends instead of waiting on the scope.
        drop(reader);
        assert!(
            ended,
            "the stop ends the wait while the reader still holds the file"
        );
        let err = commit.join().expect("join").expect_err("the stop ends the wait");
        assert!(matches!(err, CommitError::NotSafe(_)), "{err:?}");
        assert_eq!(err.to_string(), words::NOT_SAFE);
    });
    assert_eq!(std::fs::read(&flac).expect("read"), before, "no byte written");
    no_intent_and_no_backup(&r);
    assert!(
        r.sink.0.lock().is_empty(),
        "a writer that wrote nothing reports no write"
    );
}

#[test]
fn recovery_restores_a_region_only_under_the_exclusive_side() {
    let r = rig_with(Duration::from_secs(60));
    let flac = r.music.join("v.flac");
    let original = flac_bytes(4096, 1000);
    std::fs::write(&flac, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let key = FileKey {
        dev: id.dev,
        ino: id.ino,
    };
    let runs = vec![(0u64, 4u64 + 38 + 4 + 4096)];
    let intent = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "held".into(),
            path: flac.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(intent, "region", &mut &original[..runs[0].1 as usize])
        .expect("backup");
    r.journal.step(intent, Step::BackedUp).expect("step");
    let mut torn = original.clone();
    torn[10..200].fill(0xEE);
    std::fs::write(&flac, &torn).expect("torn");
    let env = r.passes.write_hooks().and_then(|h| h.tags.clone()).expect("env");
    let reader = env.locks.shared_blocking(key);
    std::thread::scope(|scope| {
        let recovering = scope.spawn(|| recover(&r.passes, &env));
        let queued = {
            let started = std::time::Instant::now();
            while env.locks.writers_waiting(key) != 1 && started.elapsed() < Duration::from_secs(10) {
                std::thread::yield_now();
            }
            env.locks.writers_waiting(key) == 1
        };
        let while_held = std::fs::read(&flac).expect("read");
        // Let go before any assert, so a failing run ends instead of waiting on the scope.
        drop(reader);
        assert!(queued, "the recovery queues for the exclusive side");
        assert_eq!(while_held, torn, "nothing restored while a reader holds the file");
        assert_eq!(recovering.join().expect("join").expect("recover").settled, 1);
    });
    assert_eq!(std::fs::read(&flac).expect("read"), original);
    assert!(r.journal.open_intents().expect("intents").is_empty());
}

#[test]
fn a_commit_settles_an_open_intent_on_its_file_before_it_writes() {
    let r = rig();
    let flac = r.music.join("t.flac");
    let original = flac_bytes(4096, 1000);
    std::fs::write(&flac, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let runs = vec![(0u64, 4u64 + 38 + 4 + 4096)];
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "torn".into(),
            path: flac.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");
    r.journal
        .write_backup(key, "region", &mut &original[..runs[0].1 as usize])
        .expect("backup");
    r.journal.step(key, Step::BackedUp).expect("step");
    let mut torn = original.clone();
    torn[10..200].fill(0xEE);
    std::fs::write(&flac, &torn).expect("torn");
    assert_eq!(
        title(&r, &flac, "After the crash").expect("commit"),
        Committed::Written(Tier::Region)
    );
    assert!(
        r.journal.open_intents().expect("intents").is_empty(),
        "the old intent was settled"
    );
    assert!(
        !r.data.join("edit-runs/torn").exists(),
        "its backups went with it"
    );
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("After the crash")
    );
    let bytes = std::fs::read(&flac).expect("read");
    assert_eq!(
        &bytes[bytes.len() - 1000..],
        &original[original.len() - 1000..],
        "audio as it was"
    );
}

#[test]
fn a_pass_set_without_the_funnels_setup_is_refused_outside_tests() {
    let refused = super::tag_commit::setup_or_refuse(None).err().expect("refused");
    assert!(matches!(refused, CommitError::NotSafe(_)), "{refused:?}");
    assert_eq!(refused.to_string(), words::NOT_SAFE);
}

#[test]
fn a_test_gate_without_hooks_commits_through_the_test_setup() {
    let tmp = tempdir().expect("tmp");
    let (music, pool) = (tmp.path().join("music"), tmp.path().join("pool"));
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let passes = passes_with(&music, &pool, Arc::new(Recorder::default()));
    let flac = music.join("w.flac");
    std::fs::write(&flac, flac_bytes(4096, 2000)).expect("seed");
    GatedTagCommitter::new(&passes)
        .commit(&flac, &mut |f: &mut TagFile| {
            f.set_title(Some("From a worker test"));
            Ok(())
        })
        .expect("a test pass set with no tag setup still commits");
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("From a worker test")
    );
}

#[test]
fn the_test_env_keeps_its_journal_in_the_folder_it_is_given() {
    let tmp = tempdir().expect("tmp");
    let (music, pool, data) = (
        tmp.path().join("music"),
        tmp.path().join("pool"),
        tmp.path().join("data"),
    );
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");
    let env = super::tag_commit::test_env(&data);
    assert!(env.door.is_none(), "no library door");
    let passes = passes_with(&music, &pool, Arc::new(Recorder::default()))
        .with_write_hooks(Some(Arc::new(super::tag_commit::test_hooks(&data))));
    let flac = music.join("j.flac");
    std::fs::write(&flac, flac_bytes(4096, 2000)).expect("seed");
    commit_tags(&passes, "jr", &flac, &mut |f: &mut TagFile| {
        f.set_title(Some("Journaled"));
        Ok(())
    })
    .expect("commit");
    assert!(data.exists(), "the journal folder was made where the test asked");
    assert_eq!(
        TagFile::open(&flac).expect("open").title().as_deref(),
        Some("Journaled")
    );
}

#[test]
fn corrupt_intent_is_quarantined_without_blocking_other_valid_intents() {
    let r = rig();
    let flac = r.music.join("survive.flac");
    let original = flac_bytes(4096, 2000);
    std::fs::write(&flac, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let runs = vec![(0u64, 1024u64)];
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "valid-run".into(),
            path: flac.clone(),
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: runs.clone(),
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin valid intent");
    r.journal
        .write_backup(key, "region", &mut &original[..runs[0].1 as usize])
        .expect("write backup");
    r.journal.step(key, Step::BackedUp).expect("step");

    let corrupt_path = r.data.join("tag-writes/9999.json");
    std::fs::write(&corrupt_path, b"{not-valid-json").expect("seed corrupt intent");

    let intents = r.journal.open_intents().expect("open_intents skips corrupt");
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].0, key);
    assert!(!corrupt_path.exists());
    assert!(r.data.join("tag-writes/9999.json.corrupt").is_file());

    let mut torn = original.clone();
    torn[10..200].fill(0xAA);
    std::fs::write(&flac, &torn).expect("torn");
    let env = r
        .passes
        .write_hooks()
        .expect("hooks")
        .tags
        .as_deref()
        .expect("tags env");
    let recovered = recover(&r.passes, env).expect("recover valid intent");
    assert_eq!(recovered.settled, 1);
    assert!(recovered.left.is_empty());
    assert_eq!(std::fs::read(&flac).expect("read"), original);
    assert!(r.journal.open_intents().expect("empty after recovery").is_empty());
}

#[test]
fn write_backup_is_atomic_and_leaves_no_tmp_files() {
    struct FailingReader;
    impl std::io::Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated mid-backup failure"))
        }
    }

    let r = rig();
    let flac = r.music.join("backup.flac");
    std::fs::write(&flac, flac_bytes(4096, 1000)).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "backup-run".into(),
            path: flac,
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: vec![(0, 64)],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin");

    let err = r
        .journal
        .write_backup(key, "region", &mut FailingReader)
        .expect_err("failing reader must return error");
    assert!(err.to_string().contains("simulated mid-backup failure"));
    let run_dir = r.data.join("edit-runs/backup-run");
    assert!(!run_dir.join(format!("f{key}.region")).exists());
    let leftover_after_fail: Vec<String> = std::fs::read_dir(&run_dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        leftover_after_fail.is_empty(),
        "no temp files left on failure: {leftover_after_fail:?}"
    );

    let payload = b"backup-region-bytes";
    r.journal
        .write_backup(key, "region", &mut &payload[..])
        .expect("write_backup");
    let mut read_back = Vec::new();
    std::io::Read::read_to_end(
        &mut r.journal.read_backup(key, "region").expect("read_backup"),
        &mut read_back,
    )
    .expect("read");
    assert_eq!(read_back, payload);

    let entries: Vec<String> = std::fs::read_dir(&run_dir)
        .expect("read_dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![format!("f{key}.region")]);
}

#[test]
fn open_intents_propagates_read_os_error_without_quarantining_intent() {
    let r = rig();
    let flac = r.music.join("keep-valid.flac");
    let original = flac_bytes(4096, 1000);
    std::fs::write(&flac, &original).expect("seed");
    let (stat, id) = stat_and_id(&r.passes, &flac);
    let key = r
        .journal
        .begin(&super::tag_journal::TagIntent {
            tier: Tier::Region,
            run: "valid-os-err".into(),
            path: flac,
            dev: id.dev,
            ino: id.ino,
            size: stat.size,
            temp: None,
            links: vec![],
            runs: vec![(0, 64)],
            step: Step::Begun,
            temp_dev: None,
            temp_ino: None,
        })
        .expect("begin valid intent");

    let unreadable = r.data.join("tag-writes/5555.json");
    std::fs::create_dir(&unreadable).expect("directory at intent path causes fs::read OS error");

    let err = r
        .journal
        .open_intents()
        .expect_err("non-NotFound fs::read OS error must propagate");
    assert_ne!(err.kind(), std::io::ErrorKind::NotFound);
    assert!(
        unreadable.is_dir(),
        "unreadable intent must not be renamed to .corrupt"
    );
    assert!(!r.data.join("tag-writes/5555.json.corrupt").exists());

    std::fs::remove_dir(&unreadable).expect("remove dir");
    let intents = r.journal.open_intents().expect("valid intent survives");
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].0, key);
}
