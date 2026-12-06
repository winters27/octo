//! Integration and unit tests for the own library's placement-gate hooks, the durable witness
//! copy, the seven-step music-root check, and the family pool check.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use octo_core::settings::AppSettings;
use octo_library::LibPath;
use parking_lot::Mutex;

use super::mem_fs::MemFs;
use super::meta::Witness;
use super::proof;
use super::scanner::{AcceptMode, PassRequest};
use super::seam_types::{RootFs, SlotClass};
use super::service::Mode;
use super::service::service_kit::{MUSIC, ServiceKit, Setup};
use super::test_kit::song as song_body;
use super::witness_copy::{
    OctoChange, ReadCopy, RealWitnessCopyOps, WitnessCopy, WitnessCopyOps, WitnessStamp, read_copy,
    write_copy_durable,
};
use crate::app::{AppState, TestServices};
use crate::services::common::folder_token::{
    MARKER_NAME, marker_text, new_owner, new_token, place_marker_now, register,
};
use crate::services::family::pool::NotMarked;
use crate::services::gate::check::{CheckAnswer, GateCancel, LastAnswer};
use crate::services::gate::gated_fs::Target;
use octo_store::StoreState as StoreLife;

fn put_track(fs: &MemFs, path: &str, title: &str, mtime_ns: i64) {
    let body = song_body(title, "Album", "Artist", 1);
    fs.write(path, &body, mtime_ns);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyOp {
    WriteTemp,
    SyncFile,
    Rename,
    SyncDir,
}

struct RecordingCopyOps {
    inner: RealWitnessCopyOps,
    ops: Mutex<Vec<CopyOp>>,
    fail_on: Mutex<Option<(CopyOp, io::ErrorKind)>>,
}

impl RecordingCopyOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: RealWitnessCopyOps,
            ops: Mutex::new(Vec::new()),
            fail_on: Mutex::new(None),
        })
    }

    fn take_ops(&self) -> Vec<CopyOp> {
        std::mem::take(&mut *self.ops.lock())
    }

    fn fail_next(&self, op: CopyOp, kind: io::ErrorKind) {
        *self.fail_on.lock() = Some((op, kind));
    }

    fn maybe_fail(&self, op: CopyOp) -> io::Result<()> {
        let mut slot = self.fail_on.lock();
        if slot.is_some_and(|(target, _)| target == op) {
            let (_, kind) = slot.take().expect("checked");
            return Err(io::Error::new(kind, "injected witness copy failure"));
        }
        Ok(())
    }
}

impl WitnessCopyOps for RecordingCopyOps {
    fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.inner.read_file(path)
    }

    fn write_temp(&self, temp_path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.ops.lock().push(CopyOp::WriteTemp);
        self.maybe_fail(CopyOp::WriteTemp)?;
        self.inner.write_temp(temp_path, bytes)
    }

    fn sync_file(&self, temp_path: &Path) -> io::Result<()> {
        self.ops.lock().push(CopyOp::SyncFile);
        self.maybe_fail(CopyOp::SyncFile)?;
        self.inner.sync_file(temp_path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.ops.lock().push(CopyOp::Rename);
        self.maybe_fail(CopyOp::Rename)?;
        self.inner.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.ops.lock().push(CopyOp::SyncDir);
        self.maybe_fail(CopyOp::SyncDir)?;
        self.inner.sync_dir(dir)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
}

#[tokio::test]
async fn own_library_off_answers_no_guard_with_no_witness_io() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    let mut settings = AppSettings::default();
    settings.own_library.enabled = false;
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            raw_settings: vec![(
                "Library:DownloadPath".into(),
                music.to_string_lossy().into_owned(),
            )],
            ..TestServices::default()
        },
    );
    let gate_parts = state.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let answer = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check completes");
    assert!(matches!(answer, CheckAnswer::NoGuard(_)));
    let report = gate_parts
        .gate
        .last_music_check_report()
        .expect("report recorded");
    assert_eq!(report.stats_made, 0);
    assert!(!report.breaker_open);
    assert!(!report.from_watchdog);
}

#[tokio::test]
async fn store_not_open_uses_witness_copy_through_seam() {
    let kit = ServiceKit::start(Setup {
        enabled: true,
        mode: Mode::Octo,
        ..Setup::default()
    })
    .await;
    let fs = kit.fs(MUSIC);
    let mtime = 1_700_000_100_000_000_000i64;
    put_track(&fs, "Artist/01.flac", "One", mtime);
    let size = i64::try_from(
        RootFs::stat(fs.as_ref(), &LibPath::from_text("Artist/01.flac"))
            .expect("stat")
            .size,
    )
    .expect("i64");

    // Library enabled in settings, worker not applied so store is not open: missing copy -> Wait.
    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let wait_missing = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait_missing, CheckAnswer::Wait(_)));

    // Write witness copy on disk with the matching witness: check passes through the seam.
    let copy = WitnessCopy {
        store_id: "store-a".to_owned(),
        root: PathBuf::from(MUSIC),
        has_rows: true,
        witnesses: vec![Witness {
            path: LibPath::from_text("Artist/01.flac"),
            size,
            mtime_ns: mtime,
        }],
        inherited: Vec::new(),
    };
    write_copy_durable(
        &RealWitnessCopyOps,
        &kit.service.witness_tracker().copy_file_path(),
        &copy,
    )
    .expect("writes witness copy");

    let passed = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(passed, CheckAnswer::Pass(_)));
    let report = gate_parts.gate.last_music_check_report().expect("report");
    assert_eq!(report.stats_made, 1);

    // Removing the witness file flips the store-closed check to Wait.
    fs.remove("Artist/01.flac");
    let wait_gone = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait_gone, CheckAnswer::Wait(_)));
    kit.stop().await;
}

#[tokio::test]
async fn open_breaker_answers_wait_with_zero_stats() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    put_track(&fs, "A/01.flac", "One", 1_700_000_200_000_000_000);
    kit.apply().await;
    kit.wholes(1).await;

    let seam = kit.service.seam_for_root(Path::new(MUSIC));
    let mut cfg = seam.config();
    cfg.watchdog = Duration::from_millis(20);
    seam.set_config(cfg);

    // Trip the breaker with 3 timed-out stat calls.
    fs.hang("A/01.flac");
    for _ in 0..3 {
        let _ = seam.stat(SlotClass::Pass, &LibPath::from_text("A/01.flac")).await;
    }
    assert!(seam.breaker().is_some());

    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let verdict = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(verdict, CheckAnswer::Wait(_)));
    let report = gate_parts.gate.last_music_check_report().expect("report");
    assert!(report.breaker_open);
    assert_eq!(report.stats_made, 0);

    fs.release_all();
    kit.stop().await;
}

#[tokio::test]
async fn check_falls_back_to_sample_present_and_stops_at_first_match() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    let mtime = 1_700_000_300_000_000_000i64;
    for i in 0..12 {
        put_track(
            &fs,
            &format!("Folder{i:02}/track.flac"),
            &format!("Track {i}"),
            mtime,
        );
    }
    kit.apply().await;
    kit.wholes(1).await;

    // Remove every witness in the primary witness list so step 5 finds none and step 6
    // (`sample_present(8)`) proves the disk on the first surviving song.
    let primary = kit.service.witness_tracker().snapshot().witnesses;
    assert_eq!(primary.len(), 8);
    for w in &primary {
        fs.remove(&w.path.display());
    }

    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let answer = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(answer, CheckAnswer::Pass(_)));
    let report = gate_parts.gate.last_music_check_report().expect("report");
    // 8 primary misses + 1 first matching sample = 9 stats (stopped at first match).
    assert_eq!(report.stats_made, 9);
    kit.stop().await;
}

#[tokio::test]
async fn pool_check_uses_settle_marker_within_and_bounds_hung_disk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music = dir.path().join("music");
    let members = dir.path().join("members");
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&members).expect("members");

    let mut settings = AppSettings::default();
    settings.family.enabled = true;
    settings.family.members_path = members.to_string_lossy().into_owned();
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            raw_settings: vec![(
                "Library:DownloadPath".into(),
                music.to_string_lossy().into_owned(),
            )],
            ..TestServices::default()
        },
    );
    state.family_pool_service.mark_pool_root().expect("marks pool");

    let gate_parts = state.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass, CheckAnswer::Pass(_)));

    // Simulate a hung members disk inside `settle_marker_within`: bounded by `check_limit`.
    state
        .family_pool_service
        .set_check_limit(Some(Duration::from_millis(30)));
    let unblock = Arc::new(AtomicBool::new(false));
    let unblock_hook = Arc::clone(&unblock);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let entered = Mutex::new(Some(entered_tx));
    state
        .family_pool_service
        .set_marker_hook(Some(Arc::new(move |_root, _explicit| {
            if let Some(tx) = entered.lock().take() {
                let _ = tx.send(());
            }
            while !unblock_hook.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            Err(NotMarked::Unreadable)
        })));

    let wait = gate_parts
        .gate
        .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
        .await
        .expect("check returns wait within bound");
    let _ = entered_rx.recv_timeout(Duration::from_secs(1));
    assert!(matches!(wait, CheckAnswer::Wait(_)));

    unblock.store(true, Ordering::Release);
    state.family_pool_service.set_marker_hook(None);
    state.family_pool_service.set_check_limit(None);
}

#[tokio::test]
async fn proof_pass_asked_once_on_first_failure_not_while_unproven() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    put_track(&fs, "A/01.flac", "One", 1_700_000_400_000_000_000);
    kit.apply().await;
    kit.wholes(1).await;

    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let first_pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("pass");
    assert!(matches!(first_pass, CheckAnswer::Pass(_)));

    // Empty the mount so witnesses fail: first failure asks once.
    let asks_before = kit.service.proof_passes_asked();
    fs.take_tree();
    let wait_one = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("wait");
    assert!(matches!(wait_one, CheckAnswer::Wait(_)));
    assert_eq!(kit.service.proof_passes_asked(), asks_before + 1);

    // Wait for that proof pass to end unproven, then check again: no second proof ask.
    kit.wholes(2).await;
    let asks_after_unproven = kit.service.proof_passes_asked();
    let wait_two = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("wait again");
    assert!(matches!(wait_two, CheckAnswer::Wait(_)));
    assert_eq!(kit.service.proof_passes_asked(), asks_after_unproven);
    kit.stop().await;
}

#[tokio::test]
async fn octo_changed_updates_witnesses_promotes_reserve_and_reconcile_restats() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    let mtime = 1_700_000_500_000_000_000i64;
    for i in 0..14 {
        put_track(&fs, &format!("Band{i:02}/song.flac"), &format!("Song {i}"), mtime);
    }
    kit.apply().await;
    kit.wholes(1).await;

    let snap = kit.service.witness_tracker().snapshot();
    assert_eq!(snap.witnesses.len(), 8);
    assert!(!snap.reserve.is_empty());

    // 1. Retag witness[0] and report via octo_changed -> in-memory witness updates immediately.
    let w0 = snap.witnesses[0].clone();
    let new_mtime = mtime + 5_000_000_000;
    put_track(&fs, &w0.path.display(), "Retagged", new_mtime);
    let new_size = i64::try_from(RootFs::stat(fs.as_ref(), &w0.path).expect("stat").size).unwrap();
    kit.service.octo_changed(OctoChange::Retagged {
        path: w0.path.clone(),
        before: WitnessStamp {
            size: w0.size,
            mtime_ns: w0.mtime_ns,
        },
        after: WitnessStamp {
            size: new_size,
            mtime_ns: new_mtime,
        },
    });
    let after_retag = kit.service.witness_tracker().snapshot();
    assert!(
        after_retag
            .witnesses
            .iter()
            .any(|w| w.path == w0.path && w.size == new_size && w.mtime_ns == new_mtime)
    );

    // 2. Move witness[1] -> path updated in memory immediately.
    let w1 = snap.witnesses[1].clone();
    let moved_path = LibPath::from_text("Moved/song.flac");
    fs.rename(&w1.path.display(), "Moved/song.flac");
    kit.service.octo_changed(OctoChange::Moved {
        from: w1.path.clone(),
        to: moved_path.clone(),
    });
    assert!(
        kit.service
            .witness_tracker()
            .snapshot()
            .witnesses
            .iter()
            .any(|w| w.path == moved_path)
    );

    // 3. Remove 5 witnesses so fewer than 4 remain -> reserve promotes off-thread.
    for w in &snap.witnesses[2..7] {
        fs.remove(&w.path.display());
        kit.service
            .octo_changed(OctoChange::Removed { path: w.path.clone() });
    }
    let promoted = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if kit.service.witness_tracker().snapshot().witnesses.len() >= 4 {
                break true;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(promoted, "reserve promoted witnesses back to at least 4");

    // 4. Trigger a whole pass and confirm reconcile preserves freshly re-stated witnesses when
    // octo_changed moved the sequence counter.
    assert!(kit.service.witness_tracker().seq() > 0);
    kit.run_whole(PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    })
    .await;
    assert!(!kit.service.witness_tracker().snapshot().witnesses.is_empty());
    kit.stop().await;
}

#[tokio::test]
async fn reconcile_writes_stricter_copy_before_commit_and_looser_after() {
    let kit = ServiceKit::start(Setup::default()).await;
    let ops = RecordingCopyOps::new();
    kit.service
        .set_witness_copy_ops(Arc::clone(&ops) as Arc<dyn WitnessCopyOps>);
    kit.apply().await;
    kit.wholes(1).await;
    ops.take_ops();

    // Empty -> non-empty is stricter: durable write runs before SQLite commit.
    let fs = kit.fs(MUSIC);
    put_track(&fs, "Album/01.flac", "First", 1_700_000_600_000_000_000);
    kit.run_whole(PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    })
    .await;
    let recorded = ops.take_ops();
    assert!(
        recorded.windows(4).any(|w| {
            w == [
                CopyOp::WriteTemp,
                CopyOp::SyncFile,
                CopyOp::Rename,
                CopyOp::SyncDir,
            ]
        }),
        "expected durable 4-step write sequence, got {recorded:?}"
    );

    // Adding a second song without dropping the first witness is looser: persisted after commit.
    put_track(&fs, "Album2/02.flac", "Second", 1_700_000_600_000_000_000);
    kit.run_whole(PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    })
    .await;
    let copy_on_disk = read_copy(
        &RealWitnessCopyOps,
        &kit.service.witness_tracker().copy_file_path(),
    );
    match copy_on_disk {
        ReadCopy::Present(copy) => {
            assert!(copy.has_rows);
            assert_eq!(copy.witnesses.len(), 2);
        }
        other => panic!("expected Present copy, got {other:?}"),
    }
    kit.stop().await;
}

#[tokio::test]
async fn step_seven_hold_marker_and_listing_baseline_ask_proof_on_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music = dir.path().join("music");
    let held = music.join(".octo-incoming").join("held");
    std::fs::create_dir_all(&held).expect("held dir");

    let kit = ServiceKit::start(Setup {
        mode: Mode::Octo,
        music_root: Some(music.clone()),
        config_dir: Some(dir.path().to_path_buf()),
        use_disk_fs: true,
        ..Setup::default()
    })
    .await;
    kit.apply().await;
    kit.wholes(1).await;

    // Force step-7 conditions: store reports has_rows = true, zero usable witnesses/samples.
    let copy = kit
        .service
        .witness_tracker()
        .prepare_commit(true, Some(Vec::new()), false)
        .expect("prepare");
    kit.service
        .witness_tracker()
        .finish_commit(copy, Some(Vec::new()), false);

    // Register a hold folder marker under music root.
    let token = new_token();
    let owner = new_owner();
    let held_file = held.join("job.flac");
    register(owner, [(held_file.to_string_lossy().as_ref(), token.as_str())]);
    place_marker_now(&held.join(MARKER_NAME), &marker_text("Octo hold", &token)).expect("writes marker");

    // Root currently has only `.octo-incoming`: non-octo listing is empty -> Wait + 1 proof ask.
    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let asks0 = kit.service.proof_passes_asked();
    let wait1 = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait1, CheckAnswer::Wait(_)));
    assert_eq!(kit.service.proof_passes_asked(), asks0 + 1);

    // Unchanged empty listing: no additional proof ask.
    let wait2 = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait2, CheckAnswer::Wait(_)));
    assert_eq!(kit.service.proof_passes_asked(), asks0 + 1);

    // Remove the marker and add a new top-level non-octo folder: listing changed -> one more ask.
    std::fs::remove_file(held.join(MARKER_NAME)).expect("removes marker");
    std::fs::create_dir_all(music.join("NewArtist")).expect("new top folder");
    let wait3 = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait3, CheckAnswer::Wait(_)));
    assert_eq!(kit.service.proof_passes_asked(), asks0 + 2);

    // Restore the valid marker with non-empty non-octo listing -> Pass.
    place_marker_now(&held.join(MARKER_NAME), &marker_text("Octo hold", &token)).expect("restores marker");
    let pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass, CheckAnswer::Pass(_)));

    register(owner, std::iter::empty::<(&str, &str)>());
    kit.stop().await;
}

#[tokio::test]
async fn stricter_copy_enospc_aborts_commit_via_write_failed_in_order() {
    let kit = ServiceKit::start(Setup::default()).await;
    let ops = RecordingCopyOps::new();
    kit.service
        .set_witness_copy_ops(Arc::clone(&ops) as Arc<dyn WitnessCopyOps>);
    kit.apply().await;
    kit.wholes(1).await;
    ops.take_ops();

    // Inject StorageFull on SyncFile before the stricter empty -> non-empty commit.
    ops.fail_next(CopyOp::SyncFile, io::ErrorKind::StorageFull);
    let fs = kit.fs(MUSIC);
    put_track(&fs, "Fail/01.flac", "Fail", 1_700_000_700_000_000_000);
    kit.service.request_proof_pass();
    tokio::time::timeout(
        Duration::from_secs(5),
        kit.store()
            .wait_state(|state| matches!(state, StoreLife::WriteFailed { .. })),
    )
    .await
    .expect("store enters WriteFailed");

    // Order stopped at SyncFile; Rename and SyncDir never ran; store kept 0 rows.
    assert_eq!(ops.take_ops(), vec![CopyOp::WriteTemp, CopyOp::SyncFile]);
    assert!(matches!(
        kit.store().status().state,
        StoreLife::WriteFailed { .. }
    ));
    assert!(kit.ids().await.is_empty());
    kit.stop().await;
}

#[tokio::test]
async fn rebuilt_store_inherits_witnesses_until_non_empty_proof_or_accept() {
    // Proof set C is the library's present, untainted song rows at the start of a whole pass.
    let dir = tempfile::tempdir().expect("tempdir");
    let kit1 = ServiceKit::start(Setup {
        mode: Mode::Octo,
        config_dir: Some(dir.path().to_path_buf()),
        ..Setup::default()
    })
    .await;
    let mtime = 1_700_000_800_000_000_000i64;
    put_track(&kit1.fs(MUSIC), "Alpha/01.flac", "Alpha", mtime);
    kit1.apply().await;
    kit1.wholes(1).await;
    let first_store_id = kit1.service.witness_tracker().snapshot().store_id;
    let db_path = kit1.db_path();
    kit1.stop().await;

    // Delete library.db to simulate a rebuild with a fresh store_id while library-witnesses.json stays.
    let _ = std::fs::remove_file(&db_path);

    let kit2 = ServiceKit::start(Setup {
        mode: Mode::Octo,
        config_dir: Some(dir.path().to_path_buf()),
        ..Setup::default()
    })
    .await;
    // Empty mount point on startup: rebuilt store has 0 rows (C empty) and inherited witness from kit1.
    kit2.apply().await;
    kit2.wholes(1).await;
    let snap = kit2.service.witness_tracker().snapshot();
    assert_ne!(snap.store_id, first_store_id);
    assert!(!snap.has_rows);
    assert_eq!(snap.inherited.len(), 1);

    // Vacuous proof on empty mount point (C empty) must keep `inherited` and answer Wait.
    let gate_parts = kit2.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let wait = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(wait, CheckAnswer::Wait(_)));
    assert_eq!(kit2.service.witness_tracker().snapshot().inherited.len(), 1);

    // Real disk returns with the original file: check passes via inherited witness, and whole pass
    // drops `inherited` once real files are proven.
    put_track(&kit2.fs(MUSIC), "Alpha/01.flac", "Alpha", mtime);
    let pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass, CheckAnswer::Pass(_)));
    kit2.run_whole(PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    })
    .await;
    assert!(kit2.service.witness_tracker().snapshot().inherited.is_empty());
    assert!(kit2.service.witness_tracker().snapshot().has_rows);
    kit2.stop().await;
}

#[tokio::test]
async fn hung_ingest_lets_gate_check_borrow_free_pass_slot() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    put_track(&fs, "A/01.flac", "One", 1_700_000_900_000_000_000);
    kit.apply().await;
    kit.wholes(1).await;

    let seam = kit.service.seam_for_root(Path::new(MUSIC));
    let mut cfg = seam.config();
    cfg.watchdog = Duration::from_millis(25);
    seam.set_config(cfg);

    // Hang the single ingest slot on a separate path so it becomes late (1 strike < breaker 3).
    put_track(&fs, "Ingest/hung.flac", "Hung", 1_700_000_900_000_000_000);
    fs.hang("Ingest/hung.flac");
    let ingest_res = seam
        .stat(SlotClass::Ingest, &LibPath::from_text("Ingest/hung.flac"))
        .await;
    assert!(ingest_res.is_err());
    assert!(seam.breaker().is_none(), "single strike leaves breaker closed");

    // Gate check borrows a free pass slot and succeeds on A/01.flac despite hung ingest.
    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let answer = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check succeeds via pass slot");
    assert!(matches!(answer, CheckAnswer::Pass(_)));

    fs.release_all();
    kit.stop().await;
}

#[test]
fn mtime_precision_matches_at_coarser_unit() {
    let sec = 1_700_000_000_000_000_000i64;
    let ms = 1_700_000_000_123_000_000i64;
    let us = 1_700_000_000_123_456_000i64;
    let ns = 1_700_000_000_123_456_789i64;

    // Stored coarse, disk finer.
    assert!(proof::mtime_matches_stored(sec, ns));
    assert!(proof::mtime_matches_stored(ms, ns));
    assert!(proof::mtime_matches_stored(us, ns));
    assert!(proof::mtime_matches_stored(ns, ns));

    // Stored finer, disk coarse (for example SMB/rclone truncating to whole seconds).
    assert!(proof::mtime_matches_stored(ns, sec));
    assert!(proof::mtime_matches_stored(ns, ms));
    assert!(proof::mtime_matches_stored(ns, us));

    // Mismatches at the coarser precision fail.
    assert!(!proof::mtime_matches_stored(sec, sec + 1_000_000_000));
    assert!(!proof::mtime_matches_stored(ms, ms + 1_000_000));
    assert!(!proof::mtime_matches_stored(us, us + 1_000));
    assert!(!proof::mtime_matches_stored(ns, ns + 1));

    // Zero timestamps are unusable.
    assert!(!proof::mtime_matches_stored(0, ns));
    assert!(!proof::mtime_matches_stored(ns, 0));
}

#[tokio::test]
async fn watcher_event_and_trust_lowered_hooks_drive_gate() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    put_track(&fs, "W/01.flac", "One", 1_700_001_000_000_000_000);
    kit.apply().await;
    kit.wholes(1).await;

    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass, CheckAnswer::Pass(_)));
    assert_eq!(gate_parts.gate.last_answer(Target::MusicRoot), LastAnswer::Pass);

    // Turning library off lowers trust and transitions check to NoGuard.
    kit.set_enabled(false).await;
    let no_guard = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(no_guard, CheckAnswer::NoGuard(_)));

    // Turning library back on lowers trust again; adding a file emits a watcher event cleanly.
    kit.set_enabled(true).await;
    kit.wholes(2).await;
    put_track(&fs, "W/02.flac", "Two", 1_700_001_100_000_000_000);
    let pass_again = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass_again, CheckAnswer::Pass(_)));
    kit.stop().await;
}

#[tokio::test]
async fn open_but_unsynced_store_at_startup_uses_witness_copy_not_empty_pass() {
    let kit = ServiceKit::start(Setup {
        enabled: true,
        mode: Mode::Octo,
        ..Setup::default()
    })
    .await;
    kit.apply().await;
    kit.wholes(1).await;

    // Simulate the startup window where the store is already Open and in-memory witness state is
    // still empty (`has_rows == false`, `inherited == []`, `is_synced() == false`), while
    // `<config>/library-witnesses.json` records a real witness that is missing from the mount.
    let fs = kit.fs(MUSIC);
    let mtime = 1_700_001_200_000_000_000i64;
    let body = song_body("Startup", "Album", "Artist", 1);
    let expected_size = i64::try_from(body.len()).expect("i64");
    let copy = WitnessCopy {
        store_id: "store-startup".to_owned(),
        root: PathBuf::from(MUSIC),
        has_rows: true,
        witnesses: vec![Witness {
            path: LibPath::from_text("Artist/startup.flac"),
            size: expected_size,
            mtime_ns: mtime,
        }],
        inherited: Vec::new(),
    };
    write_copy_durable(
        &RealWitnessCopyOps,
        &kit.service.witness_tracker().copy_file_path(),
        &copy,
    )
    .expect("writes witness copy");
    kit.service.witness_tracker().reset_synced();
    assert!(!kit.service.witness_tracker().is_synced());

    let gate_parts = kit.gate_parts();
    let mut unlocked =
        crate::services::gate::test_kit::TestGate::mint_unlocked_with(gate_parts.locks.clone());
    let wait = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(
        matches!(wait, CheckAnswer::Wait(_)),
        "open-but-unsynced store must route to witness copy instead of empty-store Pass"
    );

    // Once the witness file exists on disk, the same startup-window check passes through the
    // durable witness copy.
    fs.write("Artist/startup.flac", &body, mtime);
    let pass = gate_parts
        .gate
        .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
        .await
        .expect("check");
    assert!(matches!(pass, CheckAnswer::Pass(_)));
    kit.stop().await;
}
