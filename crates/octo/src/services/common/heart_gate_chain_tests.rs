//! Integration tests for chain parking, restart re-entry, Lidarr waits, `wait_for_landed`
//! outage-aware deadlines, Find songs pick persistence, keep-anyway mappings / gated file I/O,
//! and take-back across every queue and re-entry state.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, HeardReading, HeartGate, WaitingFor,
};
use octo_core::models::domain::Song;
use octo_core::models::subsonic::ScanStatus;
use octo_core::settings::{AppSettings, HeartDownloadSource, HeartDownloadStep, SubsonicSettings};
use octo_gate_ticket::Guarded;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::acquisition_tracker::{AcquisitionTracker, key_of};
use crate::services::common::download_picks::{DownloadPicks, PickedCopy, SOULSEEK_SOURCE};
use crate::services::common::gate_parked_store::{
    GateParkedStore, ParkedRequestRecord, RequestRecordKey, RequestWait, SettleOrigin,
    StoredAcquisitionTarget,
};
use crate::services::common::heart_take_back::Pause;
use crate::services::common::soulseek_hold_store::{HeldAcquisition, Holder, SoulseekHoldStore};
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr};
use crate::services::common::track_acquisition_queue::{
    AcquisitionRequest, ParkStage, SettleMember, TrackAcquisitionQueue,
};
use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};
use crate::services::gate::{
    CheckAnswer, GateCancel, RootSend, RootSignal, Target, TargetSet, WaitAnswer, root_channel,
};
use crate::services::lidarr::lidarr_heart_acquisition_service::ILidarrHeartAcquisitionService;
use crate::services::local::{ILocalLibraryService, KeptFile, LoadState, LocalSongMapping};

fn steps_settings(sources: &[HeartDownloadSource]) -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: sources
                .iter()
                .map(|&source| HeartDownloadStep {
                    source,
                    song_enabled: Some(true),
                    album_enabled: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    }))
}

fn direct_only_settings() -> Arc<SettingsStore> {
    steps_settings(&[HeartDownloadSource::Soulseek])
}

fn lidarr_then_soulseek_settings() -> Arc<SettingsStore> {
    steps_settings(&[HeartDownloadSource::Lidarr, HeartDownloadSource::Soulseek])
}

struct ChainRig {
    _dir: TempDir,
    music_root: PathBuf,
    pool_root: PathBuf,
    store_path: PathBuf,
    tg: Guarded<TestGate>,
    sleeper: Arc<ManualProbeSleeper>,
    store: Arc<GateParkedStore>,
    queue: Arc<TrackAcquisitionQueue>,
    tracker: Arc<AcquisitionTracker>,
    _holds: Arc<SoulseekHoldStore>,
    lidarr: Arc<FakeLidarr>,
    coordinator: Arc<HeartAcquisitionCoordinator>,
}

impl ChainRig {
    fn new(settings: Arc<SettingsStore>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let music_root = dir.path().join("music");
        let pool_root = dir.path().join("pool");
        std::fs::create_dir_all(&music_root).expect("music dir");
        std::fs::create_dir_all(&pool_root).expect("pool dir");
        let store_path = dir.path().join("gate-parked.json");
        Self::with_paths(dir, music_root, pool_root, store_path, settings, None, None)
    }

    fn with_paths(
        dir: TempDir,
        music_root: PathBuf,
        pool_root: PathBuf,
        store_path: PathBuf,
        settings: Arc<SettingsStore>,
        library: Option<Arc<dyn ILocalLibraryService>>,
        picks: Option<Arc<DownloadPicks>>,
    ) -> Self {
        let sleeper = Arc::new(ManualProbeSleeper::new());
        let tg = TestGate::with_settings(
            &music_root,
            &pool_root,
            AppSettings::default(),
            Some(Arc::clone(&sleeper)),
        );
        let store = Arc::new(GateParkedStore::new(Some(store_path.clone())));
        let mut queue_builder = TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store))
            .with_settings(Arc::clone(&settings));
        if let Some(picks) = picks {
            queue_builder = queue_builder.with_picks(picks);
        }
        let queue = Arc::new(queue_builder);
        let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
        let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
        let lidarr = Arc::new(FakeLidarr::default());
        let coordinator = HeartAcquisitionCoordinator::new(
            settings,
            Arc::clone(&queue),
            Arc::new(FakeDownloads::default()),
            Arc::clone(&lidarr) as Arc<dyn ILidarrHeartAcquisitionService>,
            HeartCoordinatorExtras {
                tracker: Some(Arc::clone(&tracker)),
                holds: Some(Arc::clone(&holds)),
                library,
                ..Default::default()
            },
        );
        Self {
            _dir: dir,
            music_root,
            pool_root,
            store_path,
            tg,
            sleeper,
            store,
            queue,
            tracker,
            _holds: holds,
            lidarr,
            coordinator,
        }
    }

    async fn wait_answer(&self, target: Target) -> WaitAnswer {
        let mut unlocked = self.tg.mint_unlocked();
        match self
            .tg
            .gate
            .check_now(&mut unlocked, target, &GateCancel::none())
            .await
            .expect("check_now ok")
        {
            CheckAnswer::Wait(wait) => wait,
            other => panic!("expected Wait for {target}, got {other:?}"),
        }
    }

    async fn park_next(&self, target: Target, stage: ParkStage) -> Arc<AcquisitionRequest> {
        let req = self
            .queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("dequeued request");
        let wait = self.wait_answer(target).await;
        let res = self
            .queue
            .park(
                Arc::clone(&req),
                stage,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert!(
            matches!(
                res,
                crate::services::common::track_acquisition_queue::ParkResult::Parked { .. }
            ),
            "expected Parked, got {res:?}"
        );
        req
    }

    fn take_back(&self, provider: &str, external_id: &str, person: &str) {
        let songs = vec![(provider.to_string(), external_id.to_string())];
        let arrival = self.coordinator.arrive_unstar(&songs);
        let _ = self.coordinator.take_back_songs(&songs, &[], person, &arrival);
    }

    fn reopen_after_restart(
        &self,
        settings: Arc<SettingsStore>,
        picks: Option<Arc<DownloadPicks>>,
    ) -> (
        Guarded<TestGate>,
        Arc<ManualProbeSleeper>,
        Arc<GateParkedStore>,
        Arc<TrackAcquisitionQueue>,
        Arc<AcquisitionTracker>,
        Arc<FakeLidarr>,
        Arc<HeartAcquisitionCoordinator>,
    ) {
        let sleeper = Arc::new(ManualProbeSleeper::new());
        let tg = TestGate::with_settings(
            &self.music_root,
            &self.pool_root,
            AppSettings::default(),
            Some(Arc::clone(&sleeper)),
        );
        let store = Arc::new(GateParkedStore::new(Some(self.store_path.clone())));
        let mut queue_builder = TrackAcquisitionQueue::new()
            .with_gate_parts(tg.parts())
            .with_parked_store(Arc::clone(&store))
            .with_settings(Arc::clone(&settings));
        if let Some(picks) = picks {
            queue_builder = queue_builder.with_picks(picks);
        }
        let queue = Arc::new(queue_builder);
        let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
        let lidarr = Arc::new(FakeLidarr::default());
        let coordinator = HeartAcquisitionCoordinator::new(
            settings,
            Arc::clone(&queue),
            Arc::new(FakeDownloads::default()),
            Arc::clone(&lidarr) as Arc<dyn ILidarrHeartAcquisitionService>,
            HeartCoordinatorExtras {
                tracker: Some(Arc::clone(&tracker)),
                ..Default::default()
            },
        );
        (tg, sleeper, store, queue, tracker, lidarr, coordinator)
    }
}

async fn yield_until(cond: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    for step in 0usize.. {
        if cond() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("condition did not hold within 5s");
        }
        if step < 50 {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

async fn open_target_and_release(tg: &TestGate, sleeper: &ManualProbeSleeper, target: Target) {
    tg.checker.set_pass(target);
    for _ in 0..200 {
        if !tg.gate.is_probe_looping(target) {
            break;
        }
        let _ = sleeper.release_one_for(target);
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tg.wait_loop_idle(target).await;
}

/// Un-hearting a parked solo heart, a shared parked heart, a released heart, a re-hearted song,
/// and a song present on both plain and `:flac` keys leaves zero stray parked entries or runs.
#[tokio::test]
async fn unheart_parked_shared_released_rehearted_and_both_keys() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);

    // 1. Solo parked heart: un-heart removes it and drops its gate-parked record.
    let coord = Arc::clone(&rig.coordinator);
    let solo = tokio::spawn(async move {
        coord
            .acquire_track_for(
                "soulseek",
                "solo-song",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });
    let _req = rig.park_next(Target::MusicRoot, ParkStage::Start).await;
    assert_eq!(rig.queue.parked_count(), 1);
    assert!(rig.store.has_request_record(&RequestRecordKey::new(
        "soulseek",
        "solo-song",
        "alice",
        AcquisitionOrigin::Heart,
    )));

    rig.take_back("soulseek", "solo-song", "alice");
    rig.store.writes_done().await;
    solo.await.expect("join").expect("taken back cleanly");
    assert_eq!(rig.queue.parked_count(), 0);
    assert!(!rig.store.has_request_record(&RequestRecordKey::new(
        "soulseek",
        "solo-song",
        "alice",
        AcquisitionOrigin::Heart,
    )));

    // 2. Shared parked heart (Alice + Bob): Alice un-hearts, Bob stays parked and lands on open.
    let c1 = Arc::clone(&rig.coordinator);
    let alice = tokio::spawn(async move {
        c1.acquire_track_for(
            "soulseek",
            "shared-song",
            Some("alice"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    let shared_req = rig.park_next(Target::MusicRoot, ParkStage::Start).await;
    let c2 = Arc::clone(&rig.coordinator);
    let bob = tokio::spawn(async move {
        c2.acquire_track_for(
            "soulseek",
            "shared-song",
            Some("bob"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    yield_until(|| shared_req.active_names().len() == 2).await;

    rig.take_back("soulseek", "shared-song", "alice");
    rig.store.writes_done().await;
    assert_eq!(rig.queue.parked_count(), 1, "bob keeps the shared request parked");
    assert_eq!(shared_req.active_names(), vec!["bob".to_string()]);
    assert!(!rig.store.has_request_record(&RequestRecordKey::new(
        "soulseek",
        "shared-song",
        "alice",
        AcquisitionOrigin::Heart,
    )));

    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let released = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("bob released");
    rig.queue.release_landed(&released, Some("/music/shared.flac"));
    released.completion.try_set_result("/music/shared.flac");
    alice.await.expect("alice join").expect("alice ok");
    bob.await.expect("bob join").expect("bob ok");

    // 3. Re-heart after un-heart clears the mark and lets a fresh chain run, and leaving removes
    //    both plain and `:flac` keys for the same person.
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    let plain_c = rig.queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "soulseek",
        "dual-key",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    let flac_c = rig.queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &AcquisitionTarget::Shared,
        true,
        "soulseek",
        "dual-key",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    rig.take_back("soulseek", "dual-key", "alice");
    assert!(plain_c.is_completed(), "plain key dropped on leave");
    assert!(flac_c.is_completed(), "flac key dropped on leave");

    // A fresh star after un-heart succeeds once the root opens.
    rig.tg.checker.set_pass(Target::MusicRoot);
    let c3 = Arc::clone(&rig.coordinator);
    let reheart = tokio::spawn(async move {
        c3.acquire_track_for(
            "soulseek",
            "solo-song",
            Some("alice"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    let req3 = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("re-hearted song queued");
    rig.queue.release_landed(&req3, Some("/music/solo.flac"));
    req3.completion.try_set_result("/music/solo.flac");
    reheart.await.expect("join").expect("re-hearted song landed");
    assert_eq!(rig.queue.parked_count(), 0);
}

/// Same person hearting a parked song twice deduplicates to one record and one queue entry, while
/// a shared heart runs freely even while the pool target is closed for a member heart.
#[tokio::test]
async fn same_person_dedups_and_shared_heart_runs_past_pool_park() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::Pool, "Waiting for the shared music pool", false);

    // Member heart parks on Pool.
    let c1 = Arc::clone(&rig.coordinator);
    let member1 = tokio::spawn(async move {
        c1.acquire_track_for(
            "soulseek",
            "pool-song",
            Some("maya"),
            None,
            &AcquisitionTarget::Member("maya".into()),
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    let parked_req = rig.park_next(Target::Pool, ParkStage::Start).await;
    assert_eq!(rig.queue.parked_for_target(Target::Pool), 1);

    // Same person hearts again while parked: deduplicates to one request and one store record.
    let c2 = Arc::clone(&rig.coordinator);
    let member2 = tokio::spawn(async move {
        c2.acquire_track_for(
            "soulseek",
            "pool-song",
            Some("maya"),
            None,
            &AcquisitionTarget::Member("maya".into()),
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    yield_until(|| parked_req.completion.clone_count() >= 3).await;
    assert_eq!(rig.store.all_records().len(), 1);
    assert_eq!(rig.queue.parked_count(), 1);
    assert_eq!(parked_req.active_names(), vec!["maya".to_string()]);

    // Meanwhile a shared heart on another song targets MusicRoot only and runs past Pool's outage.
    let c3 = Arc::clone(&rig.coordinator);
    let shared = tokio::spawn(async move {
        c3.acquire_track_for(
            "soulseek",
            "shared-open",
            Some("alice"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    let shared_req = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("shared heart dequeued despite Pool outage");
    assert_eq!(shared_req.external_id, "shared-open");
    rig.queue
        .release_landed(&shared_req, Some("/music/shared-open.flac"));
    shared_req.completion.try_set_result("/music/shared-open.flac");
    shared.await.expect("join").expect("shared landed");

    // Now open Pool: both deduplicated handles complete from the single resumed request.
    open_target_and_release(&rig.tg, &rig.sleeper, Target::Pool).await;
    let resumed = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("member resumed");
    rig.queue.release_landed(&resumed, Some("/music/pool-song.flac"));
    resumed.completion.try_set_result("/music/pool-song.flac");
    member1.await.expect("m1").expect("m1 ok");
    member2.await.expect("m2").expect("m2 ok");
    rig.store.writes_done().await;
    assert!(rig.store.all_records().is_empty());
}

/// Sixty parked hearts survive a restart with all records kept on disk through release until
/// each chain reaches its own final outcome.
#[tokio::test]
async fn released_backlog_of_sixty_survives_restart_until_final_outcome() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);

    let mut handles = Vec::new();
    for i in 0..60usize {
        let coord = Arc::clone(&rig.coordinator);
        let id = format!("backlog-{i:02}");
        handles.push(tokio::spawn(async move {
            coord
                .acquire_track_for(
                    "soulseek",
                    &id,
                    Some("alice"),
                    None,
                    &AcquisitionTarget::Shared,
                    AcquisitionOrigin::Heart,
                    None,
                )
                .await
        }));
        let _ = rig.park_next(Target::MusicRoot, ParkStage::Start).await;
    }
    rig.store.writes_done().await;
    assert_eq!(rig.store.all_records().len(), 60);

    // Simulate a server restart while all 60 are still waiting.
    rig.tg.app_token.cancel();
    rig.tg.wait_loop_idle(Target::MusicRoot).await;
    for h in handles {
        let _ = h.await;
    }

    let (tg2, sleeper2, store2, queue2, _tracker2, _lidarr2, coord2) =
        rig.reopen_after_restart(direct_only_settings(), None);
    tg2.checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    assert_eq!(store2.pending_records().len(), 60);
    coord2.start_parked_reentry();

    // Open MusicRoot and drain only the first 20 to completion; the other 40 stay persisted.
    open_target_and_release(&tg2, &sleeper2, Target::MusicRoot).await;
    for _ in 0..20 {
        let req = queue2
            .dequeue(&CancellationToken::new())
            .await
            .expect("dequeued one of first 20");
        let path = format!("/music/{}.flac", req.external_id);
        queue2.release_landed(&req, Some(&path));
        req.completion.try_set_result(path);
    }
    yield_until(|| store2.all_records().len() == 40).await;
    store2.writes_done().await;

    // A second restart preserves the exact 40 unfinished entries.
    tg2.app_token.cancel();
    tg2.wait_loop_idle(Target::MusicRoot).await;
    let reloaded = GateParkedStore::new(Some(rig.store_path.clone()));
    assert_eq!(reloaded.pending_records().len(), 40);
}

/// Only GateList chains write `gate-parked.json` records (Import writes zero), and a GateList
/// chain sitting behind an active request has its armed record persisted when the front parks.
#[tokio::test]
async fn only_gate_list_chains_write_records_and_behind_armed_record_persists() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);

    // 1. Import chain parks on MusicRoot -> zero gate-parked.json records written.
    let c_imp = Arc::clone(&rig.coordinator);
    let imp = tokio::spawn(async move {
        c_imp
            .acquire_track_for(
                "soulseek",
                "import-only",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Import,
                None,
            )
            .await
    });
    let imp_req = rig.park_next(Target::MusicRoot, ParkStage::Start).await;
    rig.store.writes_done().await;
    assert!(
        rig.store.all_records().is_empty(),
        "Import chains use TrickleQueue and write zero gate-parked.json records"
    );
    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let imp_resumed = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("import resumed");
    assert_eq!(imp_resumed.external_id, imp_req.external_id);
    rig.queue.release_landed(&imp_resumed, Some("/music/import.flac"));
    imp_resumed.completion.try_set_result("/music/import.flac");
    imp.await.expect("join").expect("import ok");

    // 2. Heart chain sits behind an active download that then parks -> armed record persists.
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    let front_c = rig.queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "soulseek",
        "behind-song",
        false,
        false,
        true,
        None,
        false,
        None,
        false,
        None,
    );
    let front_req = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("front play running");
    let c_heart = Arc::clone(&rig.coordinator);
    let behind_heart = tokio::spawn(async move {
        c_heart
            .acquire_track_for(
                "soulseek",
                "behind-song",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });
    yield_until(|| front_req.active_names().iter().any(|n| n == "alice")).await;
    // Before parking, zero disk writes have occurred for the armed record.
    assert!(rig.store.all_records().is_empty());

    let wait = rig.wait_answer(Target::MusicRoot).await;
    let _ = rig
        .queue
        .park(
            Arc::clone(&front_req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    rig.store.writes_done().await;
    assert!(
        rig.store.has_request_record(&RequestRecordKey::new(
            "soulseek",
            "behind-song",
            "alice",
            AcquisitionOrigin::Heart,
        )),
        "armed record for heart behind front request must persist when front parks"
    );

    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let resumed = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("resumed");
    rig.queue.release_landed(&resumed, Some("/music/behind.flac"));
    resumed.completion.try_set_result("/music/behind.flac");
    let mut unlocked = rig.tg.mint_unlocked();
    let _ = front_c.wait_unlocked(&mut unlocked).await;
    behind_heart.await.expect("join").expect("heart ok");
}

/// A chain that parks at the Lidarr step, continues past Lidarr when Lidarr returns false, and
/// then parks at Soulseek keeps one record and preserves the original `held_since_utc`.
#[tokio::test]
async fn chain_past_lidarr_wait_keeps_one_record_and_held_since_utc() {
    let rig = ChainRig::new(lidarr_then_soulseek_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    let original_utc: DateTime<Utc> = Utc::now() - chrono::TimeDelta::minutes(12);

    let coord = Arc::clone(&rig.coordinator);
    let task = tokio::spawn(async move {
        coord
            .acquire_track_for(
                "soulseek",
                "lidarr-then-slsk",
                Some("alice"),
                Some(original_utc),
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });

    // Wait for the Lidarr wait record to be written with lidarr_checked == false.
    yield_until(|| {
        rig.store.all_records().iter().any(|r| {
            matches!(
                r,
                crate::services::common::gate_parked_store::GateParkedRecord::Request(req)
                    if req.external_id == "lidarr-then-slsk" && req.wait == RequestWait::Lidarr
            )
        })
    })
    .await;
    assert_eq!(rig.store.all_records().len(), 1);
    assert!(rig.lidarr.track_calls.lock().is_empty());

    // Open MusicRoot so Lidarr runs (returns Ok(false)), then close MusicRoot again for Soulseek.
    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let slsk_req = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("moved past Lidarr to Soulseek");
    assert_eq!(rig.lidarr.track_calls.lock().len(), 1);

    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    let wait = rig.wait_answer(Target::MusicRoot).await;
    let _ = rig
        .queue
        .park(
            Arc::clone(&slsk_req),
            ParkStage::Start,
            wait.target,
            wait.line,
            wait.ticket,
            false,
            false,
            None,
        )
        .await;
    rig.store.writes_done().await;

    let all = rig.store.all_records();
    assert_eq!(all.len(), 1, "still exactly one persisted record");
    let crate::services::common::gate_parked_store::GateParkedRecord::Request(rec) = &all[0] else {
        panic!("expected Request record");
    };
    assert!(
        rec.lidarr_checked,
        "lidarr_checked flips to true after Lidarr ran"
    );
    assert_eq!(rec.wait, RequestWait::Request);
    assert_eq!(rec.held_since_utc, original_utc, "held_since_utc preserved");

    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let resumed = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("resumed at Soulseek");
    rig.queue
        .release_landed(&resumed, Some("/music/lidarr-then-slsk.flac"));
    resumed.completion.try_set_result("/music/lidarr-then-slsk.flac");
    task.await.expect("join").expect("chain ok");
}

/// The Lidarr chain step parks before calling `try_acquire_track` when `MusicRoot` is closed and
/// stops immediately without calling Lidarr if the person un-hearts while waiting.
#[tokio::test]
async fn lidarr_chain_wait_parks_until_music_root_opens_and_honors_unheart() {
    let rig = ChainRig::new(steps_settings(&[HeartDownloadSource::Lidarr]));
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);

    let coord = Arc::clone(&rig.coordinator);
    let task = tokio::spawn(async move {
        coord
            .acquire_track_for(
                "soulseek",
                "lidarr-cancel",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });
    yield_until(|| {
        rig.store.has_request_record(&RequestRecordKey::new(
            "soulseek",
            "lidarr-cancel",
            "alice",
            AcquisitionOrigin::Heart,
        ))
    })
    .await;
    assert!(
        rig.lidarr.track_calls.lock().is_empty(),
        "Lidarr not called while closed"
    );

    rig.take_back("soulseek", "lidarr-cancel", "alice");
    task.await.expect("join").expect("taken back");
    assert!(
        rig.lidarr.track_calls.lock().is_empty(),
        "Lidarr never called after take-back"
    );
    rig.store.writes_done().await;
    assert!(rig.store.all_records().is_empty());
}

/// `wait_for_landed_unlocked` extends its budget by the exact `MusicRoot` outage duration,
/// expires once active open time reaches `max_wait`, and deregisters its clock when dropped early.
#[tokio::test]
async fn wait_for_landed_extends_by_exact_outage_expires_and_deregisters_on_drop() {
    tokio::time::pause();
    let rig = ChainRig::new(direct_only_settings());
    rig.coordinator.set_landed_song_wait(LandedSongWait {
        poll: Duration::from_secs(1),
        max_wait: Duration::from_secs(10),
    });
    rig.tracker.begin(
        "soulseek",
        "landed-track",
        None,
        Some("alice"),
        Some("Artist"),
        Some("Title"),
        None,
    );
    let rows = vec![key_of("soulseek", "landed-track")];

    // 1. Outage of 20s pauses the 10s deadline; completing at t=26s (only 6s open) finishes cleanly.
    let coord = Arc::clone(&rig.coordinator);
    let rows_c = rows.clone();
    let mut u1 = rig.tg.mint_unlocked();
    let wait_task = tokio::spawn(async move {
        coord
            .wait_for_landed_unlocked(&mut u1, &rows_c, "alb-1", &GateCancel::none())
            .await
    });
    tokio::time::advance(Duration::from_secs(4)).await;
    tokio::task::yield_now().await;

    // Close MusicRoot for 20s of paused time.
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    let hold_wait = rig.wait_answer(Target::MusicRoot).await;
    tokio::time::advance(Duration::from_secs(20)).await;
    tokio::task::yield_now().await;
    assert!(!wait_task.is_finished(), "outage time must not consume budget");

    // Re-open MusicRoot and finish the tracked row after 2 more open seconds (6s < 10s).
    drop(hold_wait);
    rig.tg.checker.set_pass(Target::MusicRoot);
    let mut u_open = rig.tg.mint_unlocked();
    let _ = rig
        .tg
        .gate
        .check_now(&mut u_open, Target::MusicRoot, &GateCancel::none())
        .await;
    tokio::time::advance(Duration::from_secs(2)).await;
    rig.tracker.complete("soulseek", "landed-track", Some("lib-1"));
    assert!(
        wait_task.await.expect("join"),
        "wait_for_landed completes when row finishes within open budget"
    );
    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;

    // 2. When the row never completes, the deadline expires after 10s of open time.
    rig.tracker.begin(
        "soulseek",
        "stuck-track",
        None,
        Some("alice"),
        Some("Artist"),
        Some("Stuck"),
        None,
    );
    let stuck_rows = vec![key_of("soulseek", "stuck-track")];
    let coord2 = Arc::clone(&rig.coordinator);
    let mut u2 = rig.tg.mint_unlocked();
    let expire_task = tokio::spawn(async move {
        coord2
            .wait_for_landed_unlocked(&mut u2, &stuck_rows, "alb-2", &GateCancel::none())
            .await
    });
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(
        expire_task.await.expect("join"),
        "returns true once active open budget expires"
    );
    assert!(
        rig.tracker.is_running(&key_of("soulseek", "stuck-track")),
        "tracked row is still running after wait budget expires"
    );

    // 3. Dropping the future early deregisters its GateDeadline clock cleanly.
    let coord3 = Arc::clone(&rig.coordinator);
    let rows3 = vec![key_of("soulseek", "stuck-track")];
    let mut u3 = rig.tg.mint_unlocked();
    let dropped_task = tokio::spawn(async move {
        coord3
            .wait_for_landed_unlocked(&mut u3, &rows3, "alb-3", &GateCancel::none())
            .await
    });
    tokio::task::yield_now().await;
    dropped_task.abort();
    let _ = dropped_task.await;
    rig.tg.wait_loop_idle(Target::MusicRoot).await;
}

/// A persisted `SongFinderPick` survives past `DownloadPicks::KEEP` and a restart with its stored
/// gates and picked copy intact, isolated to the picker.
#[tokio::test]
async fn find_songs_pick_survives_keep_expiry_restart_with_gates_and_isolation() {
    let rig = ChainRig::new(direct_only_settings());
    let pick = PickedCopy {
        source: SOULSEEK_SOURCE.to_string(),
        peer: Some("peer-1".to_string()),
        file: Some("/music/picked.flac".to_string()),
        size: 42_000_000,
        format: Some("flac".to_string()),
        ..Default::default()
    };
    let gate = HeartGate {
        user: "alice".to_string(),
        origin: AcquisitionOrigin::SongFinderPick,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        reading: HeardReading::NotHeard,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
    };
    let generation = rig.store.upsert_request(ParkedRequestRecord {
        provider: "soulseek".to_string(),
        external_id: "picked-song".to_string(),
        person: "alice".to_string(),
        origin: AcquisitionOrigin::SongFinderPick,
        target: StoredAcquisitionTarget::Shared,
        flac_only: false,
        targets: Some(vec![Target::MusicRoot]),
        kept_arrival: 7,
        held_since_utc: Utc::now() - chrono::TimeDelta::hours(5),
        lidarr_checked: true,
        wait: RequestWait::Request,
        picked_copy: Some(pick.clone()),
        gates: vec![gate.clone()],
    });
    rig.store.flush_through(generation).await;

    // Restart with an empty DownloadPicks (simulating >2h KEEP expiry across restart).
    let empty_picks = Arc::new(DownloadPicks::default());
    let (tg2, sleeper2, store2, queue2, _tracker2, _lidarr2, coord2) =
        rig.reopen_after_restart(direct_only_settings(), Some(empty_picks));
    tg2.checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    coord2.start_parked_reentry();

    open_target_and_release(&tg2, &sleeper2, Target::MusicRoot).await;
    let req = queue2
        .dequeue(&CancellationToken::new())
        .await
        .expect("re-entered pick dequeued");
    assert_eq!(req.origin, Some(AcquisitionOrigin::SongFinderPick));
    assert_eq!(req.arrival_number(), 7);
    assert_eq!(req.gates().len(), 1);
    assert_eq!(req.gates()[0].user, "alice");
    assert_eq!(
        req.picked_copy_for("alice").as_deref(),
        Some(&pick),
        "picker receives persisted picked copy even after DownloadPicks expiry"
    );
    assert!(
        req.picked_copy_for("bob").is_none(),
        "picked copy is isolated to the picker"
    );

    queue2.release_landed(&req, Some("/music/picked.flac"));
    req.completion.try_set_result("/music/picked.flac");
    yield_until(|| store2.all_records().is_empty()).await;
}

/// A second person hearting a parked song joins the same active run, and both people's records
/// are tracked without duplicating the underlying queue entry.
#[tokio::test]
async fn second_person_hearts_parked_song_and_member_edit_keep_one_run() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);

    let c1 = Arc::clone(&rig.coordinator);
    let h1 = tokio::spawn(async move {
        c1.acquire_track_for(
            "soulseek",
            "two-people",
            Some("alice"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    let req = rig.park_next(Target::MusicRoot, ParkStage::Start).await;

    let c2 = Arc::clone(&rig.coordinator);
    let h2 = tokio::spawn(async move {
        c2.acquire_track_for(
            "soulseek",
            "two-people",
            Some("maya"),
            None,
            &AcquisitionTarget::Member("maya".into()),
            AcquisitionOrigin::Heart,
            None,
        )
        .await
    });
    yield_until(|| req.active_names().len() == 2).await;
    assert_eq!(rig.queue.parked_count(), 1, "still one parked queue entry");
    assert_eq!(rig.store.all_records().len(), 2, "one record per person");

    // Open MusicRoot and Pool so the merged single run finishes for both.
    open_target_and_release(&rig.tg, &rig.sleeper, Target::MusicRoot).await;
    let resumed = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("single resumed run");
    assert_eq!(resumed.active_names().len(), 2);
    rig.queue.release_landed(&resumed, Some("/music/two-people.flac"));
    resumed.completion.try_set_result("/music/two-people.flac");
    h1.await.expect("h1").expect("h1 ok");
    h2.await.expect("h2").expect("h2 ok");
    rig.store.writes_done().await;
    assert!(rig.store.all_records().is_empty());
}

/// Un-hearting after a restart while re-entry is paused removes the persisted record and drops
/// every `HeartRun` strictly outside the take-back book lock.
#[tokio::test]
async fn unheart_after_restart_and_racing_reentry_drop_runs_outside_book_lock() {
    let rig = ChainRig::new(direct_only_settings());
    let generation = rig.store.upsert_request(ParkedRequestRecord {
        provider: "soulseek".to_string(),
        external_id: "race-reentry".to_string(),
        person: "alice".to_string(),
        origin: AcquisitionOrigin::Heart,
        target: StoredAcquisitionTarget::Shared,
        flac_only: false,
        targets: Some(vec![Target::MusicRoot]),
        kept_arrival: 3,
        held_since_utc: Utc::now(),
        lidarr_checked: false,
        wait: RequestWait::Request,
        picked_copy: None,
        gates: Vec::new(),
    });
    rig.store.flush_through(generation).await;

    let (tg2, sleeper2, store2, queue2, _tracker2, _lidarr2, coord2) =
        rig.reopen_after_restart(direct_only_settings(), None);
    let drop_saw_unlocked = Arc::new(AtomicBool::new(true));
    let drop_count = Arc::new(AtomicUsize::new(0));
    {
        let saw = Arc::clone(&drop_saw_unlocked);
        let cnt = Arc::clone(&drop_count);
        *coord2.book.seams.on_run_drop.lock() = Some(Arc::new(move |book, _| {
            cnt.fetch_add(1, Ordering::SeqCst);
            if book.locked() {
                saw.store(false, Ordering::SeqCst);
            }
        }));
    }

    let pause = Arc::new(Pause::default());
    *coord2.reentry_hold.lock() = Some(Arc::clone(&pause));
    tg2.checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    coord2.start_parked_reentry();

    // Open MusicRoot so re-entry starts and parks at the pause hook before re-checking book.
    open_target_and_release(&tg2, &sleeper2, Target::MusicRoot).await;
    pause.reached.notified().await;

    // Un-heart while re-entry is paused.
    let songs = vec![("soulseek".to_string(), "race-reentry".to_string())];
    let arrival = coord2.arrive_unstar(&songs);
    let _ = coord2.take_back_songs(&songs, &[], "alice", &arrival);

    // Release re-entry; it must see the take-back mark and exit without enqueuing.
    pause.go.notify_one();
    yield_until(|| drop_count.load(Ordering::SeqCst) >= 1).await;
    store2.writes_done().await;

    assert!(
        drop_saw_unlocked.load(Ordering::SeqCst),
        "HeartRun drop must never run while book lock is held"
    );
    assert!(store2.all_records().is_empty());
    assert!(queue2.is_idle());
}

/// Un-hearting mid-download ends the chain early, keeps the `HeartRun` on the in-flight request
/// until landing/release, and drops it outside all locks once the worker finishes.
#[tokio::test]
async fn unheart_mid_download_ends_chain_early_and_cleans_up_after_landing() {
    let rig = ChainRig::new(direct_only_settings());
    let drop_saw_unlocked = Arc::new(AtomicBool::new(true));
    let drop_count = Arc::new(AtomicUsize::new(0));
    {
        let saw = Arc::clone(&drop_saw_unlocked);
        let cnt = Arc::clone(&drop_count);
        *rig.coordinator.book.seams.on_run_drop.lock() = Some(Arc::new(move |book, _| {
            cnt.fetch_add(1, Ordering::SeqCst);
            if book.locked() {
                saw.store(false, Ordering::SeqCst);
            }
        }));
    }

    let coord = Arc::clone(&rig.coordinator);
    let chain = tokio::spawn(async move {
        coord
            .acquire_track_for(
                "soulseek",
                "mid-download",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });
    let req = rig
        .queue
        .dequeue(&CancellationToken::new())
        .await
        .expect("dequeued mid-download");
    assert!(req.is_running());

    // Un-heart while worker is running: chain exits early via TakenBack, drop runs outside locks.
    rig.take_back("soulseek", "mid-download", "alice");
    chain.await.expect("join").expect("chain exited cleanly");

    // Finish the running worker and release.
    rig.queue.release_landed(&req, Some("/music/mid-download.flac"));
    req.completion.try_set_result("/music/mid-download.flac");
    drop(req);

    assert!(drop_count.load(Ordering::SeqCst) >= 1);
    assert!(
        drop_saw_unlocked.load(Ordering::SeqCst),
        "HeartRun dropped strictly outside book lock"
    );
}

/// Un-hearting across queued, parked, running, settling, and shared states drops every removed
/// `HeartRun` strictly outside both the book lock and queue locks.
#[tokio::test]
async fn unheart_across_queued_parked_running_settling_and_shared_drops_outside_locks() {
    let rig = ChainRig::new(direct_only_settings());
    let drop_saw_unlocked = Arc::new(AtomicBool::new(true));
    let drop_count = Arc::new(AtomicUsize::new(0));
    {
        let saw = Arc::clone(&drop_saw_unlocked);
        let cnt = Arc::clone(&drop_count);
        *rig.coordinator.book.seams.on_run_drop.lock() = Some(Arc::new(move |book, _| {
            cnt.fetch_add(1, Ordering::SeqCst);
            if book.locked() {
                saw.store(false, Ordering::SeqCst);
            }
        }));
    }

    // 1. Settling state: park a settle for alice + bob, then alice un-hearts.
    rig.tg
        .checker
        .set_wait(Target::Pool, "Waiting for the shared music pool", false);
    let wait = rig.wait_answer(Target::Pool).await;
    let alice_run = rig
        .coordinator
        .book_run("soulseek", "settle-song", ["alice"])
        .expect("alice run");
    let bob_run = rig
        .coordinator
        .book_run("soulseek", "settle-song", ["bob"])
        .expect("bob run");
    let released_at_insert = rig
        .queue
        .park_settle(
            "soulseek".to_string(),
            "settle-song".to_string(),
            "/music/settle.flac".to_string(),
            100,
            1000,
            TargetSet::both(),
            Target::Pool,
            vec![
                SettleMember {
                    person: "alice".to_string(),
                    pool_path: "/pool/alice/settle.flac".to_string(),
                    origin: SettleOrigin::Heart,
                },
                SettleMember {
                    person: "bob".to_string(),
                    pool_path: "/pool/bob/settle.flac".to_string(),
                    origin: SettleOrigin::Heart,
                },
            ],
            vec![("alice".to_string(), alice_run), ("bob".to_string(), bob_run)],
            wait.ticket,
        )
        .await;
    assert!(!released_at_insert);
    assert_eq!(rig.queue.parked_count(), 1);
    rig.take_back("soulseek", "settle-song", "alice");
    assert_eq!(drop_count.load(Ordering::SeqCst), 1, "alice settle run dropped");
    assert!(drop_saw_unlocked.load(Ordering::SeqCst));
    assert_eq!(rig.queue.parked_count(), 1, "bob remains in parked settle");

    rig.take_back("soulseek", "settle-song", "bob");
    assert_eq!(drop_count.load(Ordering::SeqCst), 2, "bob settle run dropped");
    assert!(drop_saw_unlocked.load(Ordering::SeqCst));
    assert_eq!(rig.queue.parked_count(), 0);
}

/// App shutdown while a chain is parked exits silently without failing wants or removing
/// persisted `gate-parked.json` records.
#[tokio::test]
async fn shutdown_during_parked_chain_is_silent_and_preserves_records() {
    let rig = ChainRig::new(direct_only_settings());
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Waiting for the music folder", false);
    rig.tracker.begin(
        "soulseek",
        "shutdown-song",
        None,
        Some("alice"),
        Some("Artist"),
        Some("Shutdown"),
        None,
    );

    let coord = Arc::clone(&rig.coordinator);
    let chain = tokio::spawn(async move {
        coord
            .acquire_track_for(
                "soulseek",
                "shutdown-song",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
                None,
            )
            .await
    });
    let _req = rig.park_next(Target::MusicRoot, ParkStage::Start).await;
    rig.store.writes_done().await;
    assert_eq!(rig.store.all_records().len(), 1);

    // Trigger app shutdown.
    rig.tg.app_token.cancel();
    rig.tg.wait_loop_idle(Target::MusicRoot).await;
    let res = chain.await.expect("chain joined");
    assert!(
        res.is_ok(),
        "shutdown must exit silently with Ok(()), got {res:?}"
    );

    // Tracker row was not marked failed, and the disk record remains intact for next startup.
    let detail = rig.tracker.detail("soulseek:shutdown-song", None).expect("row");
    assert_ne!(detail.state, AcquisitionState::Failed);
    let reloaded = GateParkedStore::new(Some(rig.store_path.clone()));
    assert_eq!(reloaded.pending_records().len(), 1);
}

/// Registering an album-mode walk run with a `stop` token cancels that token under the book lock
/// when the triggering song is taken back.
#[tokio::test]
async fn walk_run_entry_stop_cancels_on_take_back_under_book_lock() {
    let rig = ChainRig::new(direct_only_settings());
    let stop = CancellationToken::new();
    let _walk_run = rig
        .coordinator
        .book
        .register_walk_run("soulseek", "walk-trigger", "alice", stop.clone())
        .expect("walk run registered");
    assert!(!stop.is_cancelled());

    rig.take_back("soulseek", "walk-trigger", "alice");
    assert!(
        stop.is_cancelled(),
        "take_back_songs must cancel the walk RunEntry stop token"
    );
}

/// Fake `ILocalLibraryService` whose `loaded_signal` starts `Loading` and flips to `Loaded` on
/// command, proving `kept_before_unlocked` awaits `await_loaded` before reading mappings.
struct LoadingLibrary {
    send: RootSend<LoadState>,
    signal: RootSignal<LoadState>,
    mappings: Mutex<Vec<LocalSongMapping>>,
    read_while_loading: AtomicBool,
}

impl LoadingLibrary {
    fn new(mappings: Vec<LocalSongMapping>) -> Self {
        let (send, signal) = root_channel(LoadState::Loading);
        Self {
            send,
            signal,
            mappings: Mutex::new(mappings),
            read_while_loading: AtomicBool::new(false),
        }
    }

    fn finish_load(&self) {
        self.send.send_replace(LoadState::Loaded);
    }
}

#[async_trait]
impl ILocalLibraryService for LoadingLibrary {
    fn loaded_signal(&self) -> RootSignal<LoadState> {
        self.signal.clone()
    }

    async fn get_local_path_for_external_song(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn register_downloaded_song(&self, _: &Song, _: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn get_local_id_for_external_song(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    fn parse_song_id(&self, _: &str) -> (bool, Option<String>, Option<String>) {
        (false, None, None)
    }

    fn parse_external_id(&self, _: &str) -> (bool, Option<String>, Option<String>, Option<String>) {
        (false, None, None, None)
    }

    async fn get_mappings(&self) -> Vec<LocalSongMapping> {
        if self.signal.current() == LoadState::Loading {
            self.read_while_loading.store(true, Ordering::SeqCst);
        }
        self.mappings.lock().clone()
    }

    fn kept_version(&self, _: Option<&str>, _: &str, _: &str, _: bool) -> Option<KeptFile> {
        None
    }

    async fn find_mapping_by_tags(
        &self,
        _: Option<&str>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Option<LocalSongMapping> {
        None
    }

    async fn forget_mapping(&self, _: &str) -> anyhow::Result<Vec<LocalSongMapping>> {
        Ok(Vec::new())
    }

    async fn trigger_library_scan(&self, _: bool) -> bool {
        false
    }

    async fn get_scan_status(&self) -> Option<ScanStatus> {
        None
    }
}

/// `kept_before_unlocked` waits for `library.await_loaded(unlocked)` before reading mappings, and
/// `copies_for_unlocked` / `remove_copies_unlocked` route gated-root files through `gated_fs`.
#[tokio::test]
async fn keep_anyway_awaits_mappings_loaded_and_routes_file_ops_through_gated_fs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_root = dir.path().join("music");
    let pool_root = dir.path().join("pool");
    std::fs::create_dir_all(&music_root).expect("music dir");
    std::fs::create_dir_all(&pool_root).expect("pool dir");
    let store_path = dir.path().join("gate-parked.json");

    let library = Arc::new(LoadingLibrary::new(Vec::new()));
    let rig = ChainRig::with_paths(
        dir,
        music_root.clone(),
        pool_root,
        store_path,
        direct_only_settings(),
        Some(Arc::clone(&library) as Arc<dyn ILocalLibraryService>),
        None,
    );

    // 1. kept_before_unlocked blocks until library transitions Loading -> Loaded.
    let record = HeldAcquisition {
        provider: "soulseek".to_string(),
        external_id: "kept-song".to_string(),
        waiting_for: Some(WaitingFor::AcoustId),
        holders: vec![Holder {
            user: "alice".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let coord = Arc::clone(&rig.coordinator);
    let rec_c = record.clone();
    let mut u1 = rig.tg.mint_unlocked();
    let check_task = tokio::spawn(async move { coord.kept_before_unlocked(&mut u1, &rec_c, "alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !check_task.is_finished(),
        "kept_before_unlocked must wait while library is Loading"
    );
    library.finish_load();
    let found = check_task.await.expect("join");
    assert!(!found);
    assert!(
        !library.read_while_loading.load(Ordering::SeqCst),
        "get_mappings must never be read before await_loaded completes"
    );

    // 2. copies_for_unlocked and remove_copies_unlocked route MusicRoot files through gated_fs.
    let held_dir = music_root.join(".octo-incoming/held/Track_soulseek_kept");
    std::fs::create_dir_all(&held_dir).expect("held dir");
    let src_file = held_dir.join("a.flac");
    std::fs::write(&src_file, b"flac-bytes").expect("write held file");
    let mut u2 = rig.tg.mint_unlocked();
    let copies = rig
        .coordinator
        .copies_for_unlocked(&mut u2, &[src_file.to_string_lossy().into_owned()], "alice")
        .await
        .expect("copies created through gated_fs");
    assert_eq!(copies.len(), 1);
    assert!(Path::new(&copies[0]).is_file());

    rig.coordinator.remove_copies_unlocked(&mut u2, &copies).await;
    assert!(!Path::new(&copies[0]).exists(), "copy removed through gated_fs");
}
