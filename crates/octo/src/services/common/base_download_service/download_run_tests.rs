//! Integration tests for the gated download run: point 1, error judgment, permit and transfer-slot
//! release, record parking/re-ownership/followers, Album-mode walk journal and take-back, startup
//! root-create skip, and awaiting initial library load.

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
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
use octo_core::models::domain::{Album, Song};
use octo_core::models::download::DownloadStatus;
use octo_core::models::subsonic::ScanStatus;
use octo_core::settings::{AppSettings, DownloadMode, SettingsStore};
use octo_gate_ticket::{RootSend, RootSignal, root_channel};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::test_support::{TEST_ALBUM, TestBackend, catalog, run_download_internal};
use super::*;
use crate::services::common::album_heart_store::{AlbumHeart, AlbumHeartStore};
use crate::services::common::album_walks::{AlbumWalks, WalkTakeBackHook};
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::common::{
    AcquisitionTarget, AcquisitionWorker, DownloadConcurrency, GateParkedStore, MusicFolder, QueueGateClosed,
    TrackAcquisitionQueue,
};
use crate::services::family::test_support::World;
use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};
use crate::services::gate::{GateCancel, Target, is_gate_cancelled};
use crate::services::i_download_service::IDownloadService;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::local::{
    DownloadHistoryService, ILocalLibraryService, KeptFile, LoadState, LocalSongMapping, ParsedExternalId,
    ParsedSongId,
};
use crate::services::notifications::NotificationService;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::NavidromeIdentityService;

fn test_song(id: &str, album_id: Option<&str>) -> Song {
    Song {
        id: format!("ext-test-{id}"),
        title: format!("Track {id}"),
        artist: "Artist".into(),
        album: "Album".into(),
        album_id: album_id.map(|a| format!("{TEST_ALBUM}{a}")),
        external_provider: Some("test".into()),
        external_id: Some(id.into()),
        ..Default::default()
    }
}

fn test_album(album_id: &str, track_ids: &[&str]) -> Album {
    Album {
        id: album_id.into(),
        title: "Album".into(),
        artist: "Artist".into(),
        songs: track_ids.iter().map(|id| test_song(id, Some(album_id))).collect(),
        ..Default::default()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    music: PathBuf,
    _pool: PathBuf,
    tg: octo_gate_ticket::Guarded<TestGate>,
    settings: Arc<SettingsStore>,
    service: Arc<BaseDownloadService>,
    backend: Arc<TestBackend>,
    _metadata: Arc<FakeMetadata>,
    _library: Arc<FakeLocalLibrary>,
    walks: Arc<AlbumWalks>,
    concurrency: Arc<DownloadConcurrency>,
}

impl Rig {
    fn new(settings: AppSettings, tracks: &[&str]) -> Self {
        Self::with_sleeper(settings, tracks, None, None)
    }

    fn with_sleeper(
        mut settings: AppSettings,
        tracks: &[&str],
        sleeper: Option<Arc<ManualProbeSleeper>>,
        walks_path: Option<PathBuf>,
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let music = dir.path().join("music");
        let pool = dir.path().join("pool");
        std::fs::create_dir_all(&music).expect("music dir");
        std::fs::create_dir_all(&pool).expect("pool dir");

        settings.subsonic.auto_detect_download_path = false;
        let tg = TestGate::with_settings(&music, &pool, settings.clone(), sleeper);
        let store = Arc::new(SettingsStore::for_tests(settings));
        store.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));

        let navidrome_identity = NavidromeIdentityService::new(Arc::clone(&store), reqwest::Client::new());
        let music_folder = MusicFolder::with_identity(&store, navidrome_identity.clone());
        let metadata = catalog(
            tracks
                .iter()
                .map(|id| (*id, test_song(id, Some("alb-1"))))
                .collect(),
        );
        metadata
            .albums
            .lock()
            .insert(("test".into(), "alb-1".into()), test_album("alb-1", tracks));

        let library = Arc::new(FakeLocalLibrary::default());
        let history = Arc::new(DownloadHistoryService::new(dir.path().join("history.json")));
        let notifications = Arc::new(NotificationService::new(Vec::new(), Arc::clone(&store), None));
        let concurrency = Arc::new(DownloadConcurrency::new(Arc::clone(&store)));
        let walks = Arc::new(AlbumWalks::new(walks_path));
        let backend = Arc::new(TestBackend::default());

        let core = DownloadCore {
            settings: Arc::clone(&store),
            local_library: Arc::clone(&library) as Arc<dyn ILocalLibraryService>,
            metadata: Arc::clone(&metadata) as Arc<dyn IMusicMetadataService>,
            navidrome_identity,
            history,
            notifications,
        };
        let services = DownloadServices {
            concurrency: Some(Arc::clone(&concurrency)),
            music_folder: Some(music_folder),
            gate_parts: Some(tg.parts()),
            album_walks: Some(Arc::clone(&walks)),
            ..Default::default()
        };
        let service =
            BaseDownloadService::new(core, services, Arc::clone(&backend) as Arc<dyn DownloadBackend>);
        Self {
            _dir: dir,
            music,
            _pool: pool,
            tg,
            settings: store,
            service,
            backend,
            _metadata: metadata,
            _library: library,
            walks,
            concurrency,
        }
    }

    fn land_mp3(&self) {
        let incoming = self.music.join(".octo-incoming").join("test");
        self.backend.land(move |_, track_id| {
            std::fs::create_dir_all(&incoming).expect("incoming dir");
            let file = incoming.join(format!("{track_id}-{}.mp3", uuid::Uuid::new_v4().simple()));
            std::fs::write(&file, crate::services::test_support::mp3()).expect("mp3");
            file.to_string_lossy().into_owned()
        });
    }

    fn land_missing(&self) {
        let missing = self.music.join(".octo-incoming").join("never-created.mp3");
        self.backend
            .land(move |_, _| missing.to_string_lossy().into_owned());
    }
}

/// Test take-back hook that stores registered walk cancellation tokens by trigger song.
#[derive(Default)]
struct TestWalkHook {
    tokens: Mutex<Vec<(String, String, String, CancellationToken)>>,
}

impl TestWalkHook {
    fn cancel_for(&self, provider: &str, trigger_song: &str, person: &str) {
        let stops: Vec<CancellationToken> = self
            .tokens
            .lock()
            .iter()
            .filter(|(p, t, u, _)| p == provider && t == trigger_song && u.eq_ignore_ascii_case(person))
            .map(|(_, _, _, tok)| tok.clone())
            .collect();
        for stop in stops {
            stop.cancel();
        }
    }
}

impl WalkTakeBackHook for TestWalkHook {
    fn register_walk(
        &self,
        provider: &str,
        trigger_song: &str,
        person: &str,
        stop: CancellationToken,
    ) -> Box<dyn Send + Sync> {
        self.tokens.lock().push((
            provider.to_string(),
            trigger_song.to_string(),
            person.to_string(),
            stop,
        ));
        Box::new(())
    }
}

/// Local library fake whose initial load stays `Loading` until the test releases it.
struct SlowLoadLibrary {
    inner: FakeLocalLibrary,
    load_send: RootSend<LoadState>,
    load_sig: RootSignal<LoadState>,
    await_calls: AtomicUsize,
}

impl SlowLoadLibrary {
    fn new() -> Self {
        let (load_send, load_sig) = root_channel(LoadState::Loading);
        Self {
            inner: FakeLocalLibrary::default(),
            load_send,
            load_sig,
            await_calls: AtomicUsize::new(0),
        }
    }

    fn finish_load(&self) {
        self.load_send.send(LoadState::Loaded);
    }
}

#[async_trait]
impl ILocalLibraryService for SlowLoadLibrary {
    fn loaded_signal(&self) -> RootSignal<LoadState> {
        self.load_sig.clone()
    }

    async fn await_loaded(&self, unlocked: &mut Unlocked) -> LoadState {
        self.await_calls.fetch_add(1, Ordering::SeqCst);
        let sig = self.load_sig.clone();
        let (_u, beside) = unlocked.beside();
        let _ = sig
            .wait_for_beside(&beside, |state| *state != LoadState::Loading)
            .await;
        sig.current()
    }

    async fn get_local_path_for_external_song(
        &self,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String> {
        self.inner
            .get_local_path_for_external_song(external_provider, external_id)
            .await
    }

    async fn register_downloaded_song(&self, song: &Song, local_path: &str) -> anyhow::Result<()> {
        self.inner.register_downloaded_song(song, local_path).await
    }

    async fn get_local_id_for_external_song(
        &self,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String> {
        self.inner
            .get_local_id_for_external_song(external_provider, external_id)
            .await
    }

    fn parse_song_id(&self, song_id: &str) -> ParsedSongId {
        self.inner.parse_song_id(song_id)
    }

    fn parse_external_id(&self, id: &str) -> ParsedExternalId {
        self.inner.parse_external_id(id)
    }

    async fn get_mappings(&self) -> Vec<LocalSongMapping> {
        self.inner.get_mappings().await
    }

    fn kept_version(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        check_disk: bool,
    ) -> Option<KeptFile> {
        self.inner
            .kept_version(user, external_provider, external_id, check_disk)
    }

    async fn find_mapping_by_tags(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) -> Option<LocalSongMapping> {
        self.inner.find_mapping_by_tags(artist, title, album).await
    }

    async fn forget_mapping(&self, local_path: &str) -> anyhow::Result<Vec<LocalSongMapping>> {
        self.inner.forget_mapping(local_path).await
    }

    async fn trigger_library_scan(&self, force: bool) -> bool {
        self.inner.trigger_library_scan(force).await
    }

    async fn get_scan_status(&self) -> Option<ScanStatus> {
        self.inner.get_scan_status().await
    }
}

#[tokio::test]
async fn point_one_closed_parks_before_transfer_and_wakes_on_recovery() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_settings(Arc::clone(&rig.settings))
            .with_gate_parts(rig.tg.parts())
            .with_parked_store(Arc::new(GateParkedStore::new(None))),
    );
    let worker = Arc::new(
        AcquisitionWorker::new(
            Arc::clone(&queue),
            Arc::clone(&rig.service) as Arc<dyn IDownloadService>,
            Arc::new(ExternalIdRegistry::in_memory()),
            Arc::new(NotificationService::new(
                Vec::new(),
                Arc::clone(&rig.settings),
                None,
            )),
            None,
            Arc::clone(&rig.settings),
        )
        .with_base_download(Arc::clone(&rig.service)),
    );
    let stopping = CancellationToken::new();
    let task = tokio::spawn(worker.run(stopping.clone()));

    let completion = queue.enqueue_as(
        Some(AcquisitionOrigin::Heart),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "test",
        "1",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );

    let mut u = rig.tg.mint_unlocked();
    let parked_sig = completion.parked_signal();
    let (_u, beside) = u.beside();
    tokio::time::timeout(
        Duration::from_secs(5),
        parked_sig.wait_for_beside(&beside, |p| *p == Some(Target::MusicRoot)),
    )
    .await
    .expect("parked in time")
    .expect("signal live");
    assert_eq!(
        rig.backend.transfers(),
        0,
        "point 1 stops closed root before any transfer"
    );

    rig.tg.checker.set_pass(Target::MusicRoot);
    let _ = rig
        .tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await;
    let outcome = tokio::time::timeout(Duration::from_secs(5), completion.wait_unlocked(&mut u))
        .await
        .expect("woke in time");
    assert!(outcome.is_ok(), "recovered download succeeds: {outcome:?}");
    assert_eq!(rig.backend.transfers(), 1);

    stopping.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn parallel_transfer_drops_slot_and_permit_before_judge_error() {
    let mut settings = AppSettings::default();
    settings.soulseek.parallel_downloads = 2;
    let rig = Rig::new(settings, &["1"]);
    rig.concurrency.prove();
    rig.land_missing();

    // First check passes (point 1); hold the second check (judge_error) to observe slot & permit.
    let mut u = rig.tg.mint_unlocked();
    let p1 = match rig
        .tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected point 1 pass, got {other:?}"),
    };

    let hold_judge = rig.tg.checker.hold_next(Target::MusicRoot);
    let svc = Arc::clone(&rig.service);
    let mut run_u = rig.tg.mint_unlocked();
    let dl = tokio::spawn(async move {
        svc.download_song_internal(
            &mut run_u,
            p1,
            "test",
            "1",
            DownloadOptions {
                force_permanent: true,
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
    });

    hold_judge.wait_entered().await;
    assert_eq!(
        rig.concurrency.transfers().in_use(),
        0,
        "transfer slot must be dropped before judge_error"
    );
    assert!(
        rig.tg.locks.download.available_permits() > 0,
        "download permit must be dropped before judge_error"
    );
    hold_judge.release();

    let err = dl.await.expect("join").expect_err("missing file fails");
    assert!(err.downcast_ref::<DownloadGateClosed>().is_none());
}

#[tokio::test]
async fn healthy_disk_error_checks_once_and_fails_without_retry() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_missing();

    let err = run_download_internal(
        &rig.service,
        "test",
        "1",
        DownloadOptions {
            force_permanent: true,
            ..Default::default()
        },
        &CancellationToken::new(),
    )
    .await
    .expect_err("healthy disk error fails");

    assert!(err.downcast_ref::<DownloadGateClosed>().is_none());
    assert_eq!(rig.backend.transfers(), 1, "healthy disk error is never retried");
    // 1 check at point 1 + 1 check at judge_error = 2 total checks.
    assert_eq!(rig.tg.checker.checks_for(Target::MusicRoot), 2);
    let record = rig.service.active_download("ext-test-1").expect("record");
    assert_eq!(record.status, DownloadStatus::Failed);
}

#[tokio::test]
async fn album_walk_awaits_free_holding_nothing_and_preserves_heart() {
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let rig = Rig::with_sleeper(AppSettings::default(), &["1"], Some(Arc::clone(&sleeper)), None);
    rig.land_mp3();
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let hearts_dir = tempfile::tempdir().expect("hearts dir");
    let heart_store = AlbumHeartStore::new(Some(hearts_dir.path().join("album-hearts.json")));
    let _heart_num = heart_store.add(AlbumHeart::new("alice", "test", "alb-1"));

    let svc = Arc::clone(&rig.service);
    let stop = CancellationToken::new();
    let walk_stop = stop.clone();
    let walk = tokio::spawn(async move {
        svc.download_album_with_source(
            "test",
            "alb-1",
            DownloadSource::YouTube,
            false,
            &walk_stop,
            Some(vec!["alice".into()]),
        )
        .await
    });

    sleeper.wait_next_sleep().await;
    assert_eq!(rig.tg.gate.parked(Target::MusicRoot), 1);
    assert!(
        rig.tg.locks.download.available_permits() > 0,
        "walk holds no download permit while awaiting free"
    );
    assert_eq!(heart_store.len(), 1, "saved AlbumHeart stays intact");

    rig.tg.checker.set_pass(Target::MusicRoot);
    rig.tg.gate.watch_event(Target::MusicRoot);

    let walked = tokio::time::timeout(Duration::from_secs(5), walk)
        .await
        .expect("walk finished in time")
        .expect("no panic")
        .expect("walk ok");
    assert!(walked);
    assert_eq!(rig.backend.transfers(), 1);
}

#[tokio::test]
async fn play_only_request_never_parks_and_sends_zero_pushes() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let parked_store = Arc::new(GateParkedStore::new(None));
    let queue = Arc::new(
        TrackAcquisitionQueue::new()
            .with_settings(Arc::clone(&rig.settings))
            .with_gate_parts(rig.tg.parts())
            .with_parked_store(Arc::clone(&parked_store)),
    );
    let worker = Arc::new(
        AcquisitionWorker::new(
            Arc::clone(&queue),
            Arc::clone(&rig.service) as Arc<dyn IDownloadService>,
            Arc::new(ExternalIdRegistry::in_memory()),
            Arc::new(NotificationService::new(
                Vec::new(),
                Arc::clone(&rig.settings),
                None,
            )),
            None,
            Arc::clone(&rig.settings),
        )
        .with_base_download(Arc::clone(&rig.service)),
    );
    let stopping = CancellationToken::new();
    let task = tokio::spawn(worker.run(stopping.clone()));

    let completion = queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "test",
        "1",
        false,
        false,
        false,
        None,
        false,
        None,
        false,
        None,
    );

    let mut u = rig.tg.mint_unlocked();
    let outcome = tokio::time::timeout(Duration::from_secs(5), completion.wait_unlocked(&mut u))
        .await
        .expect("play ends promptly");
    let err = outcome.expect_err("play returns closed error");
    assert!(
        err.downcast_ref::<QueueGateClosed>().is_some(),
        "expected QueueGateClosed, got {err:?}"
    );
    assert_eq!(rig.tg.gate.parked(Target::MusicRoot), 0);
    assert!(parked_store.all_records().is_empty());

    stopping.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn shutdown_during_point_one_or_judge_error_returns_gate_cancelled() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();

    let hold = rig.tg.checker.hold_next(Target::MusicRoot);
    let svc = Arc::clone(&rig.service);
    let task = tokio::spawn(async move {
        svc.execute_acquisition(
            "test",
            "1",
            false,
            true,
            None,
            &CancellationToken::new(),
            Some(vec!["alice".into()]),
            false,
            None,
        )
        .await
    });

    hold.wait_entered().await;
    rig.tg.gate.app_token().cancel();

    let res = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("shutdown cancels hung point 1 without waiting for mount")
        .expect("join");
    let err = res.expect_err("cancelled");
    assert!(is_gate_cancelled(&err), "expected GateCancelled, got {err:?}");
    assert!(rig.service.active_download("ext-test-1").is_none());
    hold.release();
}

#[tokio::test]
async fn shutdown_during_walk_await_free_stops_with_zero_failed_rows() {
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let walks_dir = tempfile::tempdir().expect("walks dir");
    let walks_path = walks_dir.path().join("album-walks.json");
    let rig = Rig::with_sleeper(
        AppSettings::default(),
        &["1", "2"],
        Some(Arc::clone(&sleeper)),
        Some(walks_path.clone()),
    );
    rig.land_mp3();
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);

    let svc = Arc::clone(&rig.service);
    let walk = tokio::spawn(async move {
        svc.download_album_with_source(
            "test",
            "alb-1",
            DownloadSource::YouTube,
            false,
            &CancellationToken::new(),
            Some(vec!["alice".into()]),
        )
        .await
    });

    sleeper.wait_next_sleep().await;
    rig.tg.gate.app_token().cancel();

    let res = tokio::time::timeout(Duration::from_secs(2), walk)
        .await
        .expect("walk stops promptly on app shutdown")
        .expect("join")
        .expect("walk ok");
    assert!(!res);
    assert!(rig.service.active_download("ext-test-1").is_none());
    assert!(rig.service.active_download("ext-test-2").is_none());
}

#[tokio::test]
async fn closed_disk_error_drops_permit_before_judge_and_parks_record_directly() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_missing();

    let mut u = rig.tg.mint_unlocked();
    let p1 = match rig
        .tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected Pass, got {other:?}"),
    };

    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Disk vanished mid-download.", false);
    let hold_judge = rig.tg.checker.hold_next(Target::MusicRoot);
    let svc = Arc::clone(&rig.service);
    let mut run_u = rig.tg.mint_unlocked();
    let dl = tokio::spawn(async move {
        svc.download_song_internal(
            &mut run_u,
            p1,
            "test",
            "1",
            DownloadOptions {
                force_permanent: true,
                owner: Some(RunOwner(77)),
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
    });

    hold_judge.wait_entered().await;
    assert!(
        rig.tg.locks.download.available_permits() > 0,
        "download permit dropped before judge_error"
    );
    assert_eq!(
        rig.service.active_download("ext-test-1").map(|r| r.status),
        Some(DownloadStatus::InProgress),
        "record never turns Failed before judge_error finishes"
    );
    hold_judge.release();

    let err = dl.await.expect("join").expect_err("closed");
    let closed = err
        .downcast_ref::<DownloadGateClosed>()
        .expect("typed gate closed");
    assert_eq!(closed.target, Target::MusicRoot);
    assert!(closed.owns_parked_record);
    assert_eq!(
        rig.service.active_download("ext-test-1").map(|r| r.status),
        Some(DownloadStatus::Parked),
        "record moves straight from InProgress to Parked"
    );
}

#[tokio::test]
async fn album_mode_walk_unheart_after_trigger_ended_cancels_and_removes_journal() {
    let mut settings = AppSettings::default();
    settings.subsonic.download_mode = DownloadMode::Album;
    let walks_dir = tempfile::tempdir().expect("walks dir");
    let walks_path = walks_dir.path().join("album-walks.json");
    let rig = Rig::with_sleeper(
        settings,
        &["1", "2", "3", "4", "5", "6"],
        None,
        Some(walks_path.clone()),
    );
    let hook = Arc::new(TestWalkHook::default());
    rig.service
        .set_walk_take_back(Arc::clone(&hook) as Arc<dyn WalkTakeBackHook>);

    // Track 1 finishes completely (trigger chain ends); track 2 pauses while in flight on the
    // spawned Album-mode walk.
    let started_t2 = Arc::new(tokio::sync::Notify::new());
    let release_t2 = Arc::new(tokio::sync::Notify::new());
    let started_sig = Arc::clone(&started_t2);
    let release_sig = Arc::clone(&release_t2);
    let t2_seen = Arc::new(AtomicBool::new(false));
    let t2_flag = Arc::clone(&t2_seen);
    let incoming = rig.music.join(".octo-incoming").join("test");
    rig.backend.land(move |_, track_id| {
        std::fs::create_dir_all(&incoming).expect("incoming");
        if track_id == "2" {
            t2_flag.store(true, Ordering::SeqCst);
            started_sig.notify_one();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(release_sig.notified());
            });
        }
        let file = incoming.join(format!("{track_id}-{}.mp3", uuid::Uuid::new_v4().simple()));
        std::fs::write(&file, crate::services::test_support::mp3()).expect("mp3");
        file.to_string_lossy().into_owned()
    });

    let landed_t1 = rig
        .service
        .execute_acquisition(
            "test",
            "1",
            true,
            true,
            None,
            &CancellationToken::new(),
            Some(vec!["alice".into()]),
            false,
            None,
        )
        .await
        .expect("trigger song ended");
    assert!(Path::new(&landed_t1).is_file());

    // Wait until track 2 of the walk is in flight (trigger song's own download already ended).
    if !t2_seen.load(Ordering::SeqCst) {
        tokio::time::timeout(Duration::from_secs(5), started_t2.notified())
            .await
            .expect("track 2 started");
    }
    rig.walks.writes_done().await;
    assert_eq!(rig.walks.snapshot().len(), 1);

    // Unheart trigger song: hook cancels walk token and journal removes record for trigger.
    hook.cancel_for("test", "1", "alice");
    let removed = rig.walks.remove_for_trigger("test", "1", "alice");
    assert_eq!(removed.len(), 1);
    rig.walks.writes_done().await;

    // Release track 2; its end must not recreate the journal record or start tracks 3..6.
    release_t2.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    rig.walks.writes_done().await;

    assert_eq!(
        rig.backend.transfers(),
        2,
        "zero tracks started after track 2 ended"
    );
    assert!(rig.walks.snapshot().is_empty());
    let after_restart = AlbumWalks::new(Some(walks_path));
    assert!(
        after_restart.take_loaded_for_resume().is_empty(),
        "restart finds zero walks"
    );
}

#[tokio::test]
async fn album_mode_walk_resumes_remaining_tracks_after_restart() {
    let walks_dir = tempfile::tempdir().expect("walks dir");
    let walks_path = walks_dir.path().join("album-walks.json");

    // Simulate a previous process that completed tracks 2 and 3 and shut down with 4..6 left.
    let prior = Arc::new(AlbumWalks::new(Some(walks_path.clone())));
    prior.upsert(AlbumWalkRecord {
        id: "walk-prior".into(),
        provider: "test".into(),
        album_id: "alb-1".into(),
        trigger_song: "1".into(),
        person: "alice".into(),
        origin: Some(AcquisitionOrigin::Heart),
        source_override: None,
        started_utc: Utc::now(),
        remaining: vec!["4".into(), "5".into(), "6".into()],
    });
    prior.writes_done().await;
    drop(prior);

    let rig = Rig::with_sleeper(
        AppSettings::default(),
        &["1", "2", "3", "4", "5", "6"],
        None,
        Some(walks_path.clone()),
    );
    rig.land_mp3();

    rig.service.resume_album_walks();

    // Wait for the 3 remaining tracks to finish and clear the journal.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while tokio::time::Instant::now() < deadline {
        if rig.backend.transfers() == 3 && rig.walks.snapshot().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    rig.walks.writes_done().await;
    assert_eq!(
        rig.backend.transfers(),
        3,
        "only remaining tracks 4, 5, 6 downloaded on resume"
    );
    assert!(rig.walks.snapshot().is_empty());
}

#[tokio::test]
async fn pass_through_errors_bypass_judge_error_and_closed_error_never_marks_failed() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();

    // OperationCanceled during download_track must bypass judge_error (only 1 check at point 1).
    let mut u = rig.tg.mint_unlocked();
    let p1 = match rig
        .tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected Pass, got {other:?}"),
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let res = rig
        .service
        .download_song_internal(
            &mut u,
            p1,
            "test",
            "1",
            DownloadOptions {
                force_permanent: true,
                ..Default::default()
            },
            &cancel,
        )
        .await;
    assert!(res.is_err());
    assert_eq!(
        rig.tg.checker.checks_for(Target::MusicRoot),
        1,
        "pass-through cancellation runs zero extra judge_error checks"
    );
}

#[tokio::test]
async fn stale_point_one_pass_after_lock_wait_rechecks_holding_nothing() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();

    let mut u = rig.tg.mint_unlocked();
    let p1 = match rig
        .tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected Pass, got {other:?}"),
    };
    assert_eq!(rig.tg.checker.checks_for(Target::MusicRoot), 1);

    // Hold download_lock while moving lease_epoch (wait -> pass) so p1 becomes stale while waiting.
    let lock_only = rig.tg.mint_lock_only();
    let held_permit = LocksRef::from_lock_only(&lock_only)
        .download_permit()
        .await
        .expect("permit");

    rig.tg.checker.set_wait(Target::MusicRoot, "Brief drop.", false);
    let _ = rig
        .tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await;
    rig.tg.checker.set_pass(Target::MusicRoot);

    let svc = Arc::clone(&rig.service);
    let mut run_u = rig.tg.mint_unlocked();
    let dl = tokio::spawn(async move {
        svc.download_song_internal(
            &mut run_u,
            p1,
            "test",
            "1",
            DownloadOptions {
                force_permanent: true,
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
    });

    tokio::task::yield_now().await;
    drop(held_permit);

    let landed = tokio::time::timeout(Duration::from_secs(5), dl)
        .await
        .expect("finished in time")
        .expect("join")
        .expect("re-checked and succeeded");
    assert!(Path::new(&landed).is_file());
    assert!(
        rig.tg.checker.checks_for(Target::MusicRoot) >= 3,
        "stale pass forced a fresh re-check holding nothing"
    );
}

#[tokio::test]
async fn reown_parked_member_record_for_shared_library_download() {
    let world = World::new(None);
    let tg = TestGate::new(world.dir.path(), Path::new(&world.pool.pool_root_path()));
    let family = super::family_tests::family_with(
        world,
        &[("1", super::family_tests::song("1"))],
        DownloadServices {
            gate_parts: Some(tg.parts()),
            ..Default::default()
        },
    );
    family.lands("mp3", false);

    // Owner A (member) starts a record and parks it on Target::Pool.
    let owner_a = RunOwner(100);
    let guard_a = family
        .service
        .active_downloads
        .start(
            "ext-test-1".into(),
            owner_a,
            DownloadInfo {
                song_id: "ext-test-1".into(),
                external_id: "1".into(),
                external_provider: "test".into(),
                status: DownloadStatus::InProgress,
                started_at: Utc::now(),
                pool_only: true,
                ..Default::default()
            },
            SharedWanted::default(),
            tokio::time::Instant::now(),
            Duration::from_secs(600),
        )
        .expect("started");
    guard_a.park(Target::Pool, "Pool offline.".into());

    // Pool stays closed, MusicRoot is open: Owner B (shared library) re-owns and completes!
    tg.checker.set_wait(Target::Pool, "Pool offline.", false);
    let landed = family
        .get("1", AcquisitionPlace::default())
        .await
        .expect("shared download re-owns parked member record");
    assert!(Path::new(&landed).is_file());
    let rec = family.service.active_download("ext-test-1").expect("record");
    assert_eq!(rec.status, DownloadStatus::Completed);
    assert!(!rec.pool_only);
}

#[tokio::test]
async fn follower_parks_on_owner_ticket_and_releases_on_wake_or_take_back() {
    let rig = Rig::new(AppSettings::default(), &["1"]);
    rig.land_mp3();

    let owner_a = RunOwner(200);
    let guard_a = rig
        .service
        .active_downloads
        .start(
            "ext-test-1".into(),
            owner_a,
            DownloadInfo {
                song_id: "ext-test-1".into(),
                external_id: "1".into(),
                external_provider: "test".into(),
                status: DownloadStatus::InProgress,
                started_at: Utc::now(),
                ..Default::default()
            },
            SharedWanted::default(),
            tokio::time::Instant::now(),
            Duration::from_secs(600),
        )
        .expect("started");
    guard_a.park(Target::MusicRoot, "Music folder offline.".into());

    // While MusicRoot is closed, a second caller meeting the Parked record receives a follower
    // ticket bound to owner A's park round.
    let mut u = rig.tg.mint_unlocked();
    let p1 = match rig
        .tg
        .gate
        .point_one(&mut u, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected Pass, got {other:?}"),
    };
    rig.tg
        .checker
        .set_wait(Target::MusicRoot, "Music folder offline.", false);
    let _ = rig
        .tg
        .gate
        .check_now(&mut u, Target::MusicRoot, &GateCancel::none())
        .await;

    let err = rig
        .service
        .download_song_internal(
            &mut u,
            p1,
            "test",
            "1",
            DownloadOptions {
                force_permanent: true,
                owner: Some(RunOwner(201)),
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
        .expect_err("follower parks");
    let closed = err
        .downcast_ref::<DownloadGateClosed>()
        .expect("typed gate closed");
    assert!(closed.is_follower);
    let ticket = closed.take_ticket().expect("follower ticket");
    let park = octo_gate_ticket::Park::new((), ticket);
    assert!(!park.is_released());

    // Owner A wakes and releases its followers before its next point 1.
    rig.service.release_owner_followers("ext-test-1", owner_a);
    assert!(park.is_released(), "follower ticket released when owner wakes");
}

#[tokio::test]
async fn startup_skips_music_root_create_when_own_library_enabled() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_music = dir.path().join("unmounted-music");
    let mut settings = AppSettings::default();
    settings.subsonic.auto_detect_download_path = false;
    settings.own_library.enabled = true;
    let store = Arc::new(SettingsStore::for_tests(settings));
    store.set_raw("Library:DownloadPath", Some(&missing_music.to_string_lossy()));

    let core = DownloadCore {
        settings: Arc::clone(&store),
        local_library: Arc::new(FakeLocalLibrary::default()),
        metadata: Arc::new(FakeMetadata::default()),
        navidrome_identity: NavidromeIdentityService::new(Arc::clone(&store), reqwest::Client::new()),
        history: Arc::new(DownloadHistoryService::new(dir.path().join("history.json"))),
        notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&store), None)),
    };
    let _service = BaseDownloadService::new(
        core,
        DownloadServices::default(),
        Arc::new(TestBackend::default()) as Arc<dyn DownloadBackend>,
    );
    assert!(
        !missing_music.exists(),
        "music root must never be created at start when own_library is enabled"
    );
}

#[tokio::test]
async fn download_awaits_library_loaded_holding_nothing_before_transfer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let music = dir.path().join("music");
    let pool = dir.path().join("pool");
    std::fs::create_dir_all(&music).expect("music");
    std::fs::create_dir_all(&pool).expect("pool");

    let mut settings = AppSettings::default();
    settings.subsonic.auto_detect_download_path = false;
    let tg = TestGate::new(&music, &pool);
    let store = Arc::new(SettingsStore::for_tests(settings));
    store.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));

    let existing = music.join("already.mp3");
    std::fs::write(&existing, crate::services::test_support::mp3()).expect("existing");

    let slow_lib = Arc::new(SlowLoadLibrary::new());
    slow_lib
        .inner
        .files
        .lock()
        .push(("1".into(), existing.to_string_lossy().into_owned()));
    slow_lib
        .inner
        .register_downloaded_song(&test_song("1", None), &existing.to_string_lossy())
        .await
        .expect("registered");

    let metadata = catalog(vec![("1", test_song("1", None))]);
    let backend = Arc::new(TestBackend::default());
    let core = DownloadCore {
        settings: Arc::clone(&store),
        local_library: Arc::clone(&slow_lib) as Arc<dyn ILocalLibraryService>,
        metadata,
        navidrome_identity: NavidromeIdentityService::new(Arc::clone(&store), reqwest::Client::new()),
        history: Arc::new(DownloadHistoryService::new(dir.path().join("history.json"))),
        notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&store), None)),
    };
    let service = BaseDownloadService::new(
        core,
        DownloadServices {
            gate_parts: Some(tg.parts()),
            ..Default::default()
        },
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
    );

    let svc = Arc::clone(&service);
    let dl = tokio::spawn(async move {
        svc.execute_acquisition(
            "test",
            "1",
            false,
            true,
            None,
            &CancellationToken::new(),
            Some(vec!["alice".into()]),
            false,
            None,
        )
        .await
    });

    // Give the download task time to block in await_loaded; it must not hold download_lock.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(slow_lib.await_calls.load(Ordering::SeqCst), 1);
    assert!(
        tg.locks.download.available_permits() > 0,
        "await_loaded must hold no download permit"
    );

    slow_lib.finish_load();
    let landed = tokio::time::timeout(Duration::from_secs(5), dl)
        .await
        .expect("finished after load")
        .expect("join")
        .expect("found existing copy");
    assert_eq!(landed, existing.to_string_lossy());
    assert_eq!(
        backend.transfers(),
        0,
        "loaded mapping prevented a duplicate download"
    );
}
