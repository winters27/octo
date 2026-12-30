//! The tag funnel with a Manage run's pieces: the memory guard asked only before a full-copy
//! save of a buffering format, and the edit journal naming the temp copy by item.

#![cfg(unix)]

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use octo_media::tags::TagFile;
use octo_store::Store;
use octo_store::rusqlite::params;
use parking_lot::Mutex;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

use super::file_lock::{FileLocks, StreamRegistry};
use super::gated_fs::{FileOps, GateAccess, OpError, OpPath, OsErrno, PassSet, RealFileOps, WriteHooks};
use super::music_file_tests::{Recorder, passes_with};
use super::tag_commit::{
    CommitError, Committed, CopyCheck, ReadSeek, RealFreeSpace, TagCommitEnv, commit_tags, with_save_guard,
};
use super::tag_journal::{FileTagJournal, TagJournal, Tier};
use crate::services::manage::edit_journal::EditJournal;
use crate::services::manage::mem_room::{MemGuard, MemRoom, MemShort};
use crate::services::manage::service::ManageClock;
use crate::services::own_library::schema;

fn mp3_bytes(frames: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; 417 * frames];
    for f in 0..frames {
        bytes[f * 417..f * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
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

/// Accepts copies of similar length and notes the staged copies beside the file while it checks.
#[derive(Default)]
struct NotingCheck {
    staged: Mutex<Vec<String>>,
}

impl CopyCheck for NotingCheck {
    fn same_audio(&self, a: &mut dyn ReadSeek, b: &mut dyn ReadSeek, path: &Path) -> Result<(), String> {
        let dir = path.parent().expect("a folder");
        for entry in std::fs::read_dir(dir).map_err(|error| error.to_string())? {
            let name = entry
                .map_err(|error| error.to_string())?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if name.starts_with(".octo-edit-") {
                self.staged.lock().push(name);
            }
        }
        let la = a.seek(SeekFrom::End(0)).map_err(|error| error.to_string())?;
        let lb = b.seek(SeekFrom::End(0)).map_err(|error| error.to_string())?;
        if la.abs_diff(lb) > 1 << 20 {
            Err("lengths differ".into())
        } else {
            Ok(())
        }
    }
}

/// A clock that moves when waited on and counts the waits.
#[derive(Default)]
struct StepClock {
    now: AtomicI64,
    waits: AtomicU64,
}

impl ManageClock for StepClock {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn wait(&self, for_ms: u64, stop: &CancellationToken) -> bool {
        if stop.is_cancelled() {
            return false;
        }
        self.now.fetch_add(for_ms as i64, Ordering::SeqCst);
        self.waits.fetch_add(1, Ordering::SeqCst);
        true
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    music: PathBuf,
    passes: PassSet,
    check: Arc<NotingCheck>,
}

fn rig(journal: Arc<dyn TagJournal>) -> Rig {
    let tmp = tempdir().expect("tmp");
    let (music, pool) = (tmp.path().join("music"), tmp.path().join("pool"));
    for dir in [&music, &pool] {
        std::fs::create_dir_all(dir).expect("dir");
    }
    let sink = Arc::new(Recorder::default());
    let check = Arc::new(NotingCheck::default());
    let env = Arc::new(TagCommitEnv {
        journal,
        locks: Arc::new(FileLocks::default()),
        streams: Arc::new(StreamRegistry::default()),
        check: check.clone(),
        space: Arc::new(RealFreeSpace),
        door: None,
        stream_wait: Duration::from_millis(0),
        cancel: CancellationToken::new(),
    });
    let passes = passes_with(&music, &pool, Arc::clone(&sink)).with_write_hooks(Some(Arc::new(WriteHooks {
        sink,
        tags: Some(env),
    })));
    Rig {
        _tmp: tmp,
        music,
        passes,
        check,
    }
}

fn file_journal() -> (tempfile::TempDir, Arc<dyn TagJournal>) {
    let data = tempdir().expect("data");
    let journal: Arc<dyn TagJournal> = Arc::new(FileTagJournal::open(data.path()).expect("journal"));
    (data, journal)
}

/// A root whose meminfo says there is no memory at all, and no cgroup.
fn no_room() -> (tempfile::TempDir, MemRoom) {
    let root = tempdir().expect("root");
    std::fs::create_dir_all(root.path().join("proc")).expect("proc");
    std::fs::write(root.path().join("proc/meminfo"), "MemAvailable: 0 kB\n").expect("meminfo");
    let room = MemRoom::new(root.path());
    (root, room)
}

fn retitle(passes: &PassSet, path: &Path, run: &str) -> Result<Committed, CommitError> {
    commit_tags(passes, run, path, &mut |file: &mut TagFile| {
        file.set_title(Some("A new and much longer title than before"));
        Ok(())
    })
}

#[test]
fn only_full_saves_of_formats_that_buffer_the_file_wait_for_memory() {
    let (_data, journal) = file_journal();
    let rig = rig(journal);
    let (_root, room) = no_room();
    let clock = Arc::new(StepClock::default());
    let guard = MemGuard::new(room, clock.clone(), CancellationToken::new());

    let mp3 = rig.music.join("a.mp3");
    std::fs::write(&mp3, mp3_bytes(20)).expect("mp3");
    let padded = rig.music.join("padded.flac");
    std::fs::write(&padded, flac_bytes(4096, 8000)).expect("flac");
    let tight = rig.music.join("tight.flac");
    let tight_bytes = flac_bytes(0, 8000);
    std::fs::write(&tight, &tight_bytes).expect("flac");

    with_save_guard(guard.clone(), || {
        assert!(
            matches!(retitle(&rig.passes, &mp3, "r1"), Ok(Committed::Written(_))),
            "MP3 never waits"
        );
        assert!(
            matches!(retitle(&rig.passes, &padded, "r1"), Ok(Committed::Written(_))),
            "a FLAC region edit never waits"
        );
        assert_eq!(clock.waits.load(Ordering::SeqCst), 0);
        assert!(guard.short().is_none());
        assert!(
            retitle(&rig.passes, &tight, "r1").is_err(),
            "a full FLAC save with no room is refused"
        );
    });
    assert_eq!(guard.short(), Some(MemShort::NoRoom));
    assert_eq!(
        clock.waits.load(Ordering::SeqCst),
        60,
        "it looked once a second for sixty seconds"
    );
    assert_eq!(
        std::fs::read(&tight).expect("read"),
        tight_bytes,
        "the original is byte-identical"
    );
    let staged: Vec<_> = std::fs::read_dir(&rig.music)
        .expect("list")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".octo-edit-"))
        .collect();
    assert!(staged.is_empty(), "no temp copy is left");

    // Outside `with_save_guard` nothing is asked.
    assert!(matches!(
        retitle(&rig.passes, &tight, "r2"),
        Ok(Committed::Written(_))
    ));
}

#[test]
fn a_stop_during_the_memory_wait_leaves_the_file_untouched() {
    let (_data, journal) = file_journal();
    let rig = rig(journal);
    let (_root, room) = no_room();
    let clock = Arc::new(StepClock::default());
    let stop = CancellationToken::new();
    stop.cancel();
    let guard = MemGuard::new(room, clock.clone(), stop);
    let tight = rig.music.join("tight.flac");
    let bytes = flac_bytes(0, 8000);
    std::fs::write(&tight, &bytes).expect("flac");
    let result = with_save_guard(guard.clone(), || retitle(&rig.passes, &tight, "r3"));
    assert!(result.is_err());
    assert_eq!(guard.short(), Some(MemShort::Stopped));
    assert_eq!(clock.waits.load(Ordering::SeqCst), 0, "the wait ends at once");
    assert_eq!(std::fs::read(&tight).expect("read"), bytes);
}

#[test]
fn a_stop_before_a_full_save_refuses_it_even_with_room() {
    let (_data, journal) = file_journal();
    let rig = rig(journal);
    let roomy = tempdir().expect("root");
    let clock = Arc::new(StepClock::default());
    let stop = CancellationToken::new();
    stop.cancel();
    let guard = MemGuard::new(MemRoom::new(roomy.path()), clock.clone(), stop);
    let tight = rig.music.join("roomy.flac");
    let bytes = flac_bytes(0, 8000);
    std::fs::write(&tight, &bytes).expect("flac");
    let result = with_save_guard(guard.clone(), || retitle(&rig.passes, &tight, "r4"));
    assert!(result.is_err(), "a stopped run starts no full save, room or not");
    assert_eq!(guard.short(), Some(MemShort::Stopped));
    assert_eq!(clock.waits.load(Ordering::SeqCst), 0);
    assert_eq!(
        std::fs::read(&tight).expect("read"),
        bytes,
        "the file is untouched"
    );
}

fn queued_item() -> (
    tempfile::TempDir,
    tokio::runtime::Runtime,
    Store,
    Arc<EditJournal>,
    i64,
) {
    let tmp = tempdir().expect("tmp");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).expect("data");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let db = tmp.path().join("library.db");
    let store = rt.block_on(async move {
        let store = Store::open(db, schema::schema()).expect("the store starts");
        store.opened().await.expect("the store opens");
        store
    });
    let pk = rt
        .block_on(store.write(|ctx| {
            ctx.execute(
                "INSERT INTO edit_run (run, kind, state, label, started_by, created_at)
                 VALUES ('w-run-9', 'edit', 'running', 'Edit', 'admin', 1)",
                [],
            )?;
            ctx.execute(
                "INSERT INTO edit_file (run, seq, role, sk, state) VALUES ('w-run-9', 1, 'pool', NULL, 'queued')",
                [],
            )?;
            Ok(ctx.last_insert_rowid())
        }))
        .expect("item");
    let reader = store.clone();
    let journal = Arc::new(
        EditJournal::open(
            &data,
            FileTagJournal::open(&data).expect("file journal"),
            Arc::new(move || Some(reader.clone())),
            rt.handle().clone(),
        )
        .expect("journal"),
    );
    (tmp, rt, store, journal, pk)
}

#[test]
fn a_failed_worker_item_keeps_the_rename_ids_until_recovery_restores_the_song() {
    unsettled_item_is_recovered(false);
}

#[test]
fn a_stopped_worker_item_keeps_the_rename_ids_until_recovery_restores_the_song() {
    unsettled_item_is_recovered(true);
}

fn unsettled_item_is_recovered(stopped: bool) {
    use crate::services::manage::{io, ledger, worker};

    struct Blocked;
    impl FileOps for Blocked {
        fn rename_at(&self, _: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
            RealFileOps.unlink_at(to)?;
            Err(OpError::from_errno(OsErrno::NoEnt))
        }
        fn rename_noreplace_at(&self, _: OpPath<'_>, _: OpPath<'_>) -> Result<(), OpError> {
            Err(OpError::from_errno(OsErrno::Acces))
        }
        fn link_at(&self, _: OpPath<'_>, _: OpPath<'_>) -> Result<(), OpError> {
            Err(OpError::from_errno(OsErrno::Acces))
        }
    }

    let (_tmp, rt, store, journal, pk) = queued_item();
    let mut rig = rig(journal.clone());
    rig.passes = rig.passes.with_file_ops(Arc::new(Blocked));
    let path = rig.music.join("tight.flac");
    std::fs::write(&path, flac_bytes(0, 8000)).expect("flac");
    let error = {
        let _armed = journal.arm("w-run-9", pk, false);
        retitle(&rig.passes, &path, "w-run-9").expect_err("blocked rescue")
    };
    assert!(matches!(error, CommitError::SongUnconfirmed));
    let end = io::commit_end(error, None, false, Default::default(), Default::default(), || {
        None
    })
    .expect("not a retry")
    .end()
    .expect("item end");
    assert!(matches!(end, ledger::ItemEnd::Failed { .. }));
    // Stop can end the item before its write answers.
    let end = if stopped { ledger::ItemEnd::Cancelled } else { end };
    rt.block_on(store.write(move |ctx| {
        worker::close_items(ctx, &[(pk, end)], 2)?;
        Ok(())
    }))
    .expect("end the item");
    assert!(!path.exists());
    assert_eq!(journal.open_intents().expect("intents").len(), 2);
    rig.passes = rig.passes.with_file_ops(Arc::new(RealFileOps));
    let env = rig
        .passes
        .write_hooks()
        .and_then(|h| h.tags.clone())
        .expect("env");
    assert_eq!(
        super::tag_commit::recover(&rig.passes, &env)
            .expect("recover")
            .settled,
        2
    );
    assert_eq!(
        TagFile::open(&path).expect("restored").title().as_deref(),
        Some("A new and much longer title than before")
    );
    assert!(journal.open_intents().expect("intents").is_empty());
    let state = rt
        .block_on(store.read(move |conn| {
            assert!(ledger::intent_items(conn)?.is_empty());
            Ok(ledger::item(conn, pk)?.expect("item").state)
        }))
        .expect("read item");
    let ended = if stopped {
        ledger::file_state::CANCELLED
    } else {
        ledger::file_state::FAILED
    };
    assert_eq!(state, ended);
}

#[test]
fn an_armed_item_is_written_through_its_row_with_its_temp_copy_named_by_pk() {
    let (tmp, rt, store, journal, pk) = queued_item();
    let data = tmp.path().join("data");
    let rig = rig(journal.clone() as Arc<dyn TagJournal>);
    let tight = rig.music.join("tight.flac");
    std::fs::write(&tight, flac_bytes(0, 8000)).expect("flac");
    {
        let _armed = journal.arm("w-run-9", pk, false);
        assert!(
            matches!(
                retitle(&rig.passes, &tight, "w-run-9"),
                Ok(Committed::Written(Tier::Rename))
            ),
            "the staged copy's own intent leaves the row free for the Rename tier's"
        );
    }
    assert!(
        journal.open_intents().expect("intents").is_empty(),
        "no intent is left open"
    );
    assert_eq!(*rig.check.staged.lock(), vec![format!(".octo-edit-w-run-9-{pk}")]);
    let (state, tier, open): (String, Option<String>, Option<String>) = rt
        .block_on(store.read(move |conn| {
            conn.query_row(
                "SELECT state, tier, intent FROM edit_file WHERE pk = ?1",
                params![pk],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
        }))
        .expect("row");
    assert_eq!(
        state, "intent",
        "the run moves the item to done after its read-back"
    );
    assert!(tier.is_some(), "the tier the funnel picked is on the row");
    assert!(open.is_none(), "the funnel finished the record");
    assert!(
        !data.join("tag-writes").read_dir().expect("list").any(|_| true),
        "nothing is left in the file journal"
    );
}
