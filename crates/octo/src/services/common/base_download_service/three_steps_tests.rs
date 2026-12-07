//! Tests for the three-step `download_locked` split (`Prepare` / `Transfer` / `Finish`),
//! `DownloadState` preservation across `Stale` and `Judge` exits, `TransferSlot` retention vs
//! drop-on-wait at width above 1, `flac_only` transcode refusal across a root drop, `RootMoved`
//! detection at the top of `Finish`, and the `promote_ahead` / `keep_ahead` pass-helper handoff.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_core::models::domain::Song;
use octo_core::settings::{AppSettings, SettingsStore};
use octo_gate_ticket::{Guarded, ViolationGuard};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::common::{
    AcquisitionTracker, DownloadConcurrency, DownloadCore, DownloadServices, MusicFolder,
};
use crate::services::family::FamilyPlacement;
use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
use crate::services::gate::{
    FileOps, GateOptions, GateParts, HandleTracker, Locks, OpError, OpPath, OsErrno, PlacementGate,
    RealFileOps, RootFileError, RootMoved, RootSpawner, Target, TargetChecker,
};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::local::{DownloadHistoryService, ILocalLibraryService};
use crate::services::notifications::NotificationService;
use crate::services::prefetch::{PrefetchStore, sidecar_path};
use crate::services::subsonic::NavidromeIdentityService;

fn sample_song(id: &str) -> Song {
    Song {
        id: id.to_string(),
        title: format!("Track {id}"),
        artist: "Artist".to_string(),
        album: "Album".to_string(),
        track: Some(1),
        duration: Some(180),
        external_provider: Some("test".to_string()),
        external_id: Some(id.to_string()),
        ..Default::default()
    }
}

struct GateHarness {
    music: tempfile::TempDir,
    pool: tempfile::TempDir,
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
    checker: Arc<ScriptedChecker>,
    tracker: Arc<HandleTracker>,
    gate: Arc<PlacementGate>,
    parts: GateParts,
}

fn harness_with_ops(app_settings: AppSettings, file_ops: Option<Arc<dyn FileOps>>) -> Guarded<GateHarness> {
    let music = tempfile::tempdir().expect("music temp");
    let pool = tempfile::tempdir().expect("pool temp");
    let settings = Arc::new(SettingsStore::for_tests(app_settings));
    settings.set_raw("Library:DownloadPath", Some(&music.path().to_string_lossy()));
    let music_folder = MusicFolder::new(&settings);
    let locks = Locks::new();
    let app_token = CancellationToken::new();
    let (violations, guard) = ViolationGuard::pair();
    let spawner = RootSpawner::with_violations(locks.clone(), app_token.clone(), violations.clone());
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    let tracker = Arc::new(HandleTracker::new());
    let gate = PlacementGate::with_options(
        Arc::clone(&settings),
        music_folder.clone(),
        locks.clone(),
        spawner.clone(),
        app_token,
        GateOptions {
            checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            sleeper: None,
            file_ops,
            handle_tracker: Some(Arc::clone(&tracker)),
            violations: Some(violations),
        },
    );
    let parts = GateParts::new(Arc::clone(&gate), locks, spawner);
    Guarded::new(
        GateHarness {
            music,
            pool,
            settings,
            music_folder,
            checker,
            tracker,
            gate,
            parts,
        },
        guard,
    )
}

/// Wrapper around [`FakeMetadata`] that counts `get_song` calls so tests can assert `Prepare`
/// ran once across outer-loop re-entries.
struct CountingMetadata {
    inner: FakeMetadata,
    song_calls: AtomicUsize,
}

impl CountingMetadata {
    fn new(songs: &[(&str, Song)]) -> Self {
        let inner = FakeMetadata::default();
        for (id, song) in songs {
            inner
                .songs
                .lock()
                .insert(("test".to_string(), (*id).to_string()), song.clone());
        }
        Self {
            inner,
            song_calls: AtomicUsize::new(0),
        }
    }

    fn song_calls(&self) -> usize {
        self.song_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl IMusicMetadataService for CountingMetadata {
    async fn search_songs(&self, q: &str, limit: i32) -> Vec<octo_core::models::domain::Song> {
        self.inner.search_songs(q, limit).await
    }

    async fn search_songs_by_artist_title(
        &self,
        artist: &str,
        title: &str,
        limit: i32,
        duration_seconds: Option<i32>,
        catalog: Option<(i32, octo_core::soulseek::catalog_length::CatalogSource)>,
    ) -> Vec<octo_core::models::domain::Song> {
        self.inner
            .search_songs_by_artist_title(artist, title, limit, duration_seconds, catalog)
            .await
    }

    async fn search_albums(&self, q: &str, limit: i32) -> Vec<octo_core::models::domain::Album> {
        self.inner.search_albums(q, limit).await
    }

    async fn search_artists(&self, q: &str, limit: i32) -> Vec<octo_core::models::domain::Artist> {
        self.inner.search_artists(q, limit).await
    }

    async fn search_all(&self, q: &str, a: i32, b: i32, c: i32) -> octo_core::models::search::SearchResult {
        self.inner.search_all(q, a, b, c).await
    }

    async fn get_song(&self, provider: &str, id: &str) -> Option<Song> {
        self.song_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_song(provider, id).await
    }

    async fn get_album(&self, provider: &str, id: &str) -> Option<octo_core::models::domain::Album> {
        self.inner.get_album(provider, id).await
    }

    async fn get_artist(&self, provider: &str, id: &str) -> Option<octo_core::models::domain::Artist> {
        self.inner.get_artist(provider, id).await
    }

    async fn get_artist_albums(&self, provider: &str, id: &str) -> Vec<octo_core::models::domain::Album> {
        self.inner.get_artist_albums(provider, id).await
    }

    async fn search_playlists(
        &self,
        q: &str,
        limit: i32,
    ) -> Vec<octo_core::models::subsonic::ExternalPlaylist> {
        self.inner.search_playlists(q, limit).await
    }

    async fn get_playlist(
        &self,
        provider: &str,
        id: &str,
    ) -> Option<octo_core::models::subsonic::ExternalPlaylist> {
        self.inner.get_playlist(provider, id).await
    }

    async fn get_playlist_tracks(&self, provider: &str, id: &str) -> Vec<Song> {
        self.inner.get_playlist_tracks(provider, id).await
    }
}

fn build_service(
    harness: &GateHarness,
    songs: &[(&str, Song)],
    backend: Arc<dyn DownloadBackend>,
    extra: impl FnOnce(&mut DownloadServices),
) -> (
    Arc<BaseDownloadService>,
    Arc<CountingMetadata>,
    Arc<FakeLocalLibrary>,
) {
    let metadata = Arc::new(CountingMetadata::new(songs));
    let local_library = Arc::new(FakeLocalLibrary::default());
    let history = Arc::new(DownloadHistoryService::new(
        harness.music.path().join(".octo-history-test.json"),
    ));
    let notifications = Arc::new(NotificationService::new(
        Vec::new(),
        Arc::clone(&harness.settings),
        None,
    ));
    let navidrome_identity =
        NavidromeIdentityService::new(Arc::clone(&harness.settings), reqwest::Client::new());
    let core = DownloadCore {
        settings: Arc::clone(&harness.settings),
        metadata: Arc::clone(&metadata) as Arc<dyn IMusicMetadataService>,
        local_library: Arc::clone(&local_library) as Arc<dyn ILocalLibraryService>,
        history,
        notifications,
        navidrome_identity,
    };
    let mut services = DownloadServices {
        music_folder: Some(harness.music_folder.clone()),
        gate_parts: Some(harness.parts.clone()),
        ..Default::default()
    };
    extra(&mut services);
    let base = BaseDownloadService::new(core, services, backend);
    (base, metadata, local_library)
}

async fn run_one(
    harness: &GateHarness,
    base: &BaseDownloadService,
    id: &str,
    options: DownloadOptions,
) -> anyhow::Result<String> {
    let mut unlocked = TestGate::mint_unlocked_with(harness.parts.locks.clone());
    let targets = base.targets_for(&options);
    let cancel = GateCancel::none();
    let point_one = match harness.gate.point_one(&mut unlocked, targets, &cancel).await {
        PointOneOutcome::Pass(pass) => pass,
        PointOneOutcome::Closed(wait) => {
            return Err(DownloadGateClosed::from_wait(
                wait,
                format!("ext-test-{id}"),
                base.next_outside_owner(),
                false,
                None,
            )
            .into());
        }
        PointOneOutcome::Cancelled => return Err(GateCancelled::new().into()),
        PointOneOutcome::TakenBack => return Err(QueueTakenBack.into()),
    };
    base.download_song_internal(
        &mut unlocked,
        point_one,
        "test",
        id,
        options,
        &CancellationToken::new(),
    )
    .await
}

fn try_write_staged_file(passes: &PassSet, root: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<String> {
    let incoming = root.join(".octo-incoming");
    gated_fs::create_dir_all(passes, &incoming).map_err(GatedFsError::into_anyhow)?;
    let file = incoming.join(name);
    gated_fs::write(passes, &file, bytes).map_err(GatedFsError::into_anyhow)?;
    Ok(file.to_string_lossy().into_owned())
}

fn write_staged_file(passes: &PassSet, root: &Path, name: &str, bytes: &[u8]) -> String {
    try_write_staged_file(passes, root, name, bytes).expect("staged file write")
}

/// A `flac_only` download that receives a transcode drops before placement when the music root
/// drops, carries nothing across the wait, and still refuses the transcode after the root returns.
#[tokio::test]
async fn flac_only_transcode_drop_before_placement_carries_nothing_and_refuses_after_return() {
    struct FailRemoveOnce {
        checker: Arc<ScriptedChecker>,
        tripped: AtomicBool,
    }
    impl FileOps for FailRemoveOnce {
        fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
            if !self.tripped.swap(true, Ordering::SeqCst) {
                self.checker
                    .set_wait(Target::MusicRoot, "Music folder went offline.", false);
                return Err(OpError::from_errno(OsErrno::Io));
            }
            RealFileOps.unlink_at(path)
        }
    }

    struct TranscodeBackend {
        root: PathBuf,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl DownloadBackend for TranscodeBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let passes = download.passes.as_ref().expect("child pass lent");
            let staged = write_staged_file(passes, &self.root, &format!("transcode-{n}.flac"), b"fLaC");
            download.song.transcoded_from = Some("MP3 192 kbps".to_string());
            Ok(staged)
        }
    }

    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    settings.set_raw("Library:DownloadPath", Some(&music.path().to_string_lossy()));
    let music_folder = MusicFolder::new(&settings);
    let locks = Locks::new();
    let app_token = CancellationToken::new();
    let (violations, guard) = ViolationGuard::pair();
    let spawner = RootSpawner::with_violations(locks.clone(), app_token.clone(), violations.clone());
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    let tracker = Arc::new(HandleTracker::new());
    let ops = Arc::new(FailRemoveOnce {
        checker: Arc::clone(&checker),
        tripped: AtomicBool::new(false),
    });
    let gate = PlacementGate::with_options(
        Arc::clone(&settings),
        music_folder.clone(),
        locks.clone(),
        spawner.clone(),
        app_token,
        GateOptions {
            checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            sleeper: None,
            file_ops: Some(ops),
            handle_tracker: Some(Arc::clone(&tracker)),
            violations: Some(violations),
        },
    );
    let parts = GateParts::new(Arc::clone(&gate), locks, spawner);
    let harness = GateHarness {
        music,
        pool,
        settings,
        music_folder,
        checker,
        tracker,
        gate,
        parts,
    };
    let backend = Arc::new(TranscodeBackend {
        root: harness.music.path().to_path_buf(),
        calls: AtomicUsize::new(0),
    });
    let (base, _, local_library) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |_| {},
    );

    let owner = base.next_outside_owner();
    let mut options = DownloadOptions {
        owner: Some(owner),
        ..Default::default()
    };
    options.place.flac_only = true;

    let first = run_one(&harness, &base, "1", options.clone())
        .await
        .expect_err("parks when music root drops during transcode discard");
    let closed = first
        .downcast_ref::<DownloadGateClosed>()
        .expect("typed closed error");
    assert_eq!(closed.target, Target::MusicRoot);
    assert!(
        local_library.registered.lock().is_empty(),
        "transcode was never placed or registered"
    );

    // Music root returns; re-running with the same owner still refuses the transcode.
    harness.checker.set_pass(Target::MusicRoot);
    let second = run_one(&harness, &base, "1", options)
        .await
        .expect_err("transcode still refused after return");
    assert!(
        second.to_string().contains(NO_REAL_FLAC),
        "expected real FLAC refusal, got: {second}"
    );
    assert!(
        local_library.registered.lock().is_empty(),
        "transcode still not placed after root returned"
    );
    assert_eq!(harness.tracker.open(), 0);
    guard.assert_clean();
}

/// Candidate `RootFileError` exits judge outside the lock and re-enter `Transfer` directly:
/// `Prepare` (`get_song` and `Searching` stage) runs once without regressing back to `Searching`.
#[tokio::test]
async fn three_steps_candidate_errors_skip_prepare_and_stage_regression() {
    struct TwoCandidateBackend {
        root: PathBuf,
        calls: AtomicUsize,
        saw_pass: AtomicBool,
    }
    #[async_trait]
    impl DownloadBackend for TwoCandidateBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                base.track(|t| t.transfer("test", "1", Some(1024), Some(4096), Some(25.0), Some("Soulseek")));
                download.set_pending_candidate(true);
                return Err(RootFileError {
                    target: Target::MusicRoot,
                    errno: OsErrno::Io,
                    op: "stat",
                    path: self.root.join(".octo-incoming/p1.flac"),
                    source: std::io::Error::from_raw_os_error(5),
                }
                .into());
            }
            if download.judged.take() == Some(Judged::Pass) {
                self.saw_pass.store(true, Ordering::SeqCst);
            }
            download.set_pending_candidate(false);
            let passes = download.passes.as_ref().expect("child pass");
            Ok(write_staged_file(passes, &self.root, "p2.flac", b"fLaC"))
        }
    }

    let harness = harness_with_ops(AppSettings::default(), None);
    let backend = Arc::new(TwoCandidateBackend {
        root: harness.music.path().to_path_buf(),
        calls: AtomicUsize::new(0),
        saw_pass: AtomicBool::new(false),
    });
    let tracker = Arc::new(AcquisitionTracker::new(None, octo_core::common::Clock::system()));
    let (base, metadata, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |s| {
            s.tracker = Some(Arc::clone(&tracker));
        },
    );

    let landed = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect("second candidate succeeds");
    assert!(Path::new(&landed).is_file());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    assert!(
        backend.saw_pass.load(Ordering::SeqCst),
        "second transfer call received Judged::Pass"
    );
    assert_eq!(
        metadata.song_calls(),
        1,
        "Prepare ran exactly once across the candidate Judge exit"
    );
    assert_eq!(
        harness.checker.checks_for(Target::MusicRoot),
        2,
        "one point-1 check plus one outer-loop judge_error check"
    );
    assert_eq!(harness.tracker.open(), 0);
}

/// At width 2, a candidate `Judge` exit keeps its `TransferSlot` in `DownloadState` so a third
/// transfer waiting in the limiter does not jump ahead of it while it judges.
#[tokio::test]
async fn three_steps_width_two_keeps_transfer_slot_and_limiter_order() {
    struct WidthBackend {
        root: PathBuf,
        a_calls: AtomicUsize,
        a_entered: Arc<Notify>,
        a_proceed: Arc<Notify>,
        b_entered: Arc<Notify>,
        b_release: Arc<Notify>,
        c_started: Arc<AtomicBool>,
    }
    #[async_trait]
    impl DownloadBackend for WidthBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            match download.track_id.as_str() {
                "a" => {
                    let call = self.a_calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        self.a_entered.notify_waiters();
                        self.a_proceed.notified().await;
                        download.set_pending_candidate(true);
                        return Err(RootFileError {
                            target: Target::MusicRoot,
                            errno: OsErrno::Io,
                            op: "stat",
                            path: self.root.join(".octo-incoming/a1.flac"),
                            source: std::io::Error::from_raw_os_error(5),
                        }
                        .into());
                    }
                    assert_eq!(download.judged.take(), Some(Judged::Pass));
                    download.set_pending_candidate(false);
                    let passes = download.passes.as_ref().expect("child pass");
                    Ok(write_staged_file(passes, &self.root, "a2.flac", b"fLaC"))
                }
                "b" => {
                    self.b_entered.notify_waiters();
                    self.b_release.notified().await;
                    let passes = download.passes.as_ref().expect("child pass");
                    Ok(write_staged_file(passes, &self.root, "b.flac", b"fLaC"))
                }
                _ => {
                    self.c_started.store(true, Ordering::SeqCst);
                    let passes = download.passes.as_ref().expect("child pass");
                    Ok(write_staged_file(passes, &self.root, "c.flac", b"fLaC"))
                }
            }
        }
    }

    let mut settings = AppSettings::default();
    settings.soulseek.parallel_downloads = 2;
    let harness = Arc::new(harness_with_ops(settings, None));
    let concurrency = Arc::new(DownloadConcurrency::new(Arc::clone(&harness.settings)));
    concurrency.prove();

    let backend = Arc::new(WidthBackend {
        root: harness.music.path().to_path_buf(),
        a_calls: AtomicUsize::new(0),
        a_entered: Arc::new(Notify::new()),
        a_proceed: Arc::new(Notify::new()),
        b_entered: Arc::new(Notify::new()),
        b_release: Arc::new(Notify::new()),
        c_started: Arc::new(AtomicBool::new(false)),
    });
    let (base, _, _) = build_service(
        &harness,
        &[
            ("a", sample_song("a")),
            ("b", sample_song("b")),
            ("c", sample_song("c")),
        ],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |s| {
            s.concurrency = Some(Arc::clone(&concurrency));
        },
    );

    let a_notified = backend.a_entered.notified();
    let b_notified = backend.b_entered.notified();
    let ta = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "a", DownloadOptions::default()).await })
    };
    let tb = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "b", DownloadOptions::default()).await })
    };
    a_notified.await;
    b_notified.await;

    // Start C while both width-2 transfer slots are held by A and B.
    let tc = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "c", DownloadOptions::default()).await })
    };
    for _ in 0..100 {
        if concurrency.transfers().waiting_count() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        concurrency.transfers().waiting_count(),
        1,
        "C queued behind A and B"
    );

    // Hold A's judge_error check and let A exit for candidate judgment.
    let judge_hold = harness.checker.hold_next(Target::MusicRoot);
    backend.a_proceed.notify_waiters();
    judge_hold.wait_entered().await;
    assert!(
        !backend.c_started.load(Ordering::SeqCst),
        "A kept its TransferSlot across judge_error so C did not jump ahead"
    );

    judge_hold.release();
    backend.b_release.notify_waiters();

    ta.await.expect("join a").expect("a ok");
    tb.await.expect("join b").expect("b ok");
    tc.await.expect("join c").expect("c ok");
    assert!(backend.c_started.load(Ordering::SeqCst));
}

/// Ordinary peer misses (not `RootFileError`) stay inside `download_track` without exiting the
/// lock or triggering any gate check beyond point 1.
#[tokio::test]
async fn three_steps_peer_misses_stay_inside_lock_with_zero_checks() {
    struct PeerMissBackend {
        root: PathBuf,
        calls: AtomicUsize,
        peers_tried: AtomicUsize,
    }
    #[async_trait]
    impl DownloadBackend for PeerMissBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            // Simulate three peer misses inside the source loop before peer 4 succeeds.
            self.peers_tried.fetch_add(4, Ordering::SeqCst);
            let passes = download.passes.as_ref().expect("child pass");
            Ok(write_staged_file(passes, &self.root, "peer4.flac", b"fLaC"))
        }
    }

    let harness = harness_with_ops(AppSettings::default(), None);
    let backend = Arc::new(PeerMissBackend {
        root: harness.music.path().to_path_buf(),
        calls: AtomicUsize::new(0),
        peers_tried: AtomicUsize::new(0),
    });
    let (base, _, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |_| {},
    );

    let landed = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect("succeeds");
    assert!(Path::new(&landed).is_file());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.peers_tried.load(Ordering::SeqCst), 4);
    assert_eq!(
        harness.checker.checks_for(Target::MusicRoot),
        1,
        "zero extra gate checks on peer misses"
    );
}

/// When `judge_error` returns `GateClosed` (`Wait`) at width 2, the download drops its
/// `TransferSlot` before parking so a queued transfer immediately takes the freed slot.
#[tokio::test]
async fn three_steps_wait_drops_transfer_slot_before_parking() {
    struct PoolFamily {
        pool_root: String,
    }
    #[async_trait]
    impl FamilyPlacement for PoolFamily {
        fn pool_root(&self) -> Option<String> {
            Some(self.pool_root.clone())
        }
        async fn placement_ready(&self) -> bool {
            true
        }
        fn is_pool_path(&self, path: &str) -> bool {
            path.starts_with(&self.pool_root)
        }
        async fn find_song(
            &self,
            _provider: &str,
            _external_id: &str,
            _song: &Song,
        ) -> Option<crate::services::family::PoolFile> {
            None
        }
        fn made_from_lossy(&self, _path: &str) -> bool {
            false
        }
        fn link_path_for(&self, _pool_path: &str, _user: &str) -> Option<String> {
            None
        }
        async fn for_owner(&self, _path: &str) -> Option<String> {
            None
        }
        async fn placed(
            &self,
            path: &str,
            _song: &Song,
            _provider: &str,
            _external_id: &str,
            _members: &[String],
            _personal: bool,
        ) -> Option<String> {
            Some(path.to_string())
        }
        async fn settle(
            &self,
            path: &str,
            _members: &[String],
            _wants_shared: bool,
            _outside_key: Option<&str>,
        ) -> String {
            path.to_string()
        }
    }

    struct DropSlotBackend {
        root: PathBuf,
        pool: PathBuf,
        checker: Arc<ScriptedChecker>,
        a_entered: Arc<Notify>,
        a_proceed: watch::Receiver<bool>,
        b_entered: Arc<Notify>,
        b_release: watch::Receiver<bool>,
        c_entered: Arc<Notify>,
    }
    #[async_trait]
    impl DownloadBackend for DropSlotBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            match download.track_id.as_str() {
                "a" => {
                    self.a_entered.notify_waiters();
                    let _ = self.a_proceed.clone().wait_for(|v| *v).await;
                    self.checker.set_wait(Target::Pool, "Pool offline.", false);
                    download.set_pending_candidate(true);
                    Err(RootFileError {
                        target: Target::Pool,
                        errno: OsErrno::Io,
                        op: "stat",
                        path: self.pool.join("a.flac"),
                        source: std::io::Error::from_raw_os_error(5),
                    }
                    .into())
                }
                "b" => {
                    self.b_entered.notify_waiters();
                    let _ = self.b_release.clone().wait_for(|v| *v).await;
                    let passes = download.passes.as_ref().expect("child pass");
                    try_write_staged_file(passes, &self.root, "b.flac", b"fLaC")
                }
                _ => {
                    self.c_entered.notify_waiters();
                    let passes = download.passes.as_ref().expect("child pass");
                    try_write_staged_file(passes, &self.root, "c.flac", b"fLaC")
                }
            }
        }
    }

    let mut settings = AppSettings::default();
    settings.soulseek.parallel_downloads = 2;
    let harness = Arc::new(harness_with_ops(settings, None));
    let concurrency = Arc::new(DownloadConcurrency::new(Arc::clone(&harness.settings)));
    concurrency.prove();
    let family = Arc::new(PoolFamily {
        pool_root: harness.pool.path().to_string_lossy().into_owned(),
    });
    let (a_proceed_tx, a_proceed_rx) = watch::channel(false);
    let (b_release_tx, b_release_rx) = watch::channel(false);

    let backend = Arc::new(DropSlotBackend {
        root: harness.music.path().to_path_buf(),
        pool: harness.pool.path().to_path_buf(),
        checker: Arc::clone(&harness.checker),
        a_entered: Arc::new(Notify::new()),
        a_proceed: a_proceed_rx,
        b_entered: Arc::new(Notify::new()),
        b_release: b_release_rx,
        c_entered: Arc::new(Notify::new()),
    });
    let (base, _, _) = build_service(
        &harness,
        &[
            ("a", sample_song("a")),
            ("b", sample_song("b")),
            ("c", sample_song("c")),
        ],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |s| {
            s.family = Some(Arc::clone(&family) as Arc<dyn FamilyPlacement>);
            s.concurrency = Some(Arc::clone(&concurrency));
        },
    );

    let a_in = backend.a_entered.notified();
    let b_in = backend.b_entered.notified();
    tokio::pin!(a_in);
    tokio::pin!(b_in);
    a_in.as_mut().enable();
    b_in.as_mut().enable();

    let a_opts = DownloadOptions {
        place: AcquisitionPlace {
            pool_members: Some(vec!["maya".to_string()]),
            ..Default::default()
        },
        ..Default::default()
    };
    let ta = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "a", a_opts).await })
    };
    let tb = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "b", DownloadOptions::default()).await })
    };
    a_in.await;
    b_in.await;

    let c_in = backend.c_entered.notified();
    tokio::pin!(c_in);
    c_in.as_mut().enable();
    let tc = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "c", DownloadOptions::default()).await })
    };
    for _ in 0..100 {
        if concurrency.transfers().waiting_count() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }

    // Trigger A's candidate error while Pool is closed: A drops its TransferSlot and parks on
    // Pool, immediately unblocking C on open MusicRoot even though B still holds the other slot.
    let _ = a_proceed_tx.send(true);
    let a_err = ta.await.expect("join a").expect_err("a parked");
    assert!(a_err.downcast_ref::<DownloadGateClosed>().is_some());
    c_in.await;

    harness.checker.set_pass(Target::Pool);
    let _ = b_release_tx.send(true);
    let _ = tb.await.expect("join b");
    let _ = tc.await.expect("join c");
}

/// If `MusicRoot`'s lease epoch moves right after `Transfer` lands the staged file, the outer loop
/// re-checks and re-enters at `Finish` directly without re-running `Prepare` or `Transfer`.
#[tokio::test]
async fn three_steps_stale_after_transfer_reenters_finish_without_retransfer() {
    struct BumpOnTransferBackend {
        root: PathBuf,
        gate: Arc<PlacementGate>,
        transfers: AtomicUsize,
    }
    #[async_trait]
    impl DownloadBackend for BumpOnTransferBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            self.transfers.fetch_add(1, Ordering::SeqCst);
            let passes = download.passes.as_ref().expect("child pass");
            let staged = write_staged_file(passes, &self.root, "landed.flac", b"fLaC");
            // Bump the lease epoch after writing the staged file so Finish's first op hits Stale.
            self.gate.bump_epoch_for_tests(Target::MusicRoot);
            Ok(staged)
        }
    }

    let harness = harness_with_ops(AppSettings::default(), None);
    let backend = Arc::new(BumpOnTransferBackend {
        root: harness.music.path().to_path_buf(),
        gate: Arc::clone(&harness.gate),
        transfers: AtomicUsize::new(0),
    });
    let (base, metadata, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |_| {},
    );

    let landed = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect("Finish re-entry places staged file");
    assert!(Path::new(&landed).is_file());
    assert_eq!(metadata.song_calls(), 1, "Prepare did not re-run");
    assert_eq!(
        backend.transfers.load(Ordering::SeqCst),
        1,
        "Transfer did not re-run after Stale at Finish"
    );
    assert!(
        harness.checker.checks_for(Target::MusicRoot) >= 2,
        "outer loop re-checked after Stale"
    );
}

/// A `for_owner` `None` miss is cached in `DownloadState::for_owner_failed` across outer-loop
/// retries, and two racing requests for the same song transfer once (the second joins the first).
#[tokio::test]
async fn three_steps_for_owner_none_cached_and_racing_requests_transfer_once() {
    struct CountingFamily {
        pool_root: String,
        for_owner_calls: AtomicUsize,
    }
    #[async_trait]
    impl FamilyPlacement for CountingFamily {
        fn pool_root(&self) -> Option<String> {
            Some(self.pool_root.clone())
        }
        async fn placement_ready(&self) -> bool {
            true
        }
        fn is_pool_path(&self, path: &str) -> bool {
            path.starts_with(&self.pool_root)
        }
        async fn find_song(
            &self,
            _provider: &str,
            _external_id: &str,
            _song: &Song,
        ) -> Option<crate::services::family::PoolFile> {
            None
        }
        fn made_from_lossy(&self, _path: &str) -> bool {
            false
        }
        fn link_path_for(&self, _pool_path: &str, _user: &str) -> Option<String> {
            None
        }
        async fn for_owner(&self, _path: &str) -> Option<String> {
            self.for_owner_calls.fetch_add(1, Ordering::SeqCst);
            None
        }
        async fn placed(
            &self,
            path: &str,
            _song: &Song,
            _provider: &str,
            _external_id: &str,
            _members: &[String],
            _personal: bool,
        ) -> Option<String> {
            Some(path.to_string())
        }
        async fn settle(
            &self,
            path: &str,
            _members: &[String],
            _wants_shared: bool,
            _outside_key: Option<&str>,
        ) -> String {
            path.to_string()
        }
    }

    struct SlowTransferBackend {
        root: PathBuf,
        transfers: AtomicUsize,
        entered: Arc<Notify>,
        release: watch::Receiver<bool>,
    }
    #[async_trait]
    impl DownloadBackend for SlowTransferBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            self.transfers.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_waiters();
            let mut release = self.release.clone();
            let _ = release.wait_for(|ready| *ready).await;
            let passes = download.passes.as_ref().expect("child pass");
            try_write_staged_file(passes, &self.root, "shared.flac", b"fLaC")
        }
    }

    let mut settings = AppSettings::default();
    settings.soulseek.parallel_downloads = 2;
    let harness = Arc::new(harness_with_ops(settings, None));
    let concurrency = Arc::new(DownloadConcurrency::new(Arc::clone(&harness.settings)));
    concurrency.prove();
    let family = Arc::new(CountingFamily {
        pool_root: harness.pool.path().to_string_lossy().into_owned(),
        for_owner_calls: AtomicUsize::new(0),
    });
    let (release_tx, release_rx) = watch::channel(false);
    let backend = Arc::new(SlowTransferBackend {
        root: harness.music.path().to_path_buf(),
        transfers: AtomicUsize::new(0),
        entered: Arc::new(Notify::new()),
        release: release_rx,
    });
    let (base, _, local_library) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |s| {
            s.family = Some(Arc::clone(&family) as Arc<dyn FamilyPlacement>);
            s.concurrency = Some(Arc::clone(&concurrency));
        },
    );

    // Pre-register a pool copy so `already_here` consults `for_owner` for an owner request.
    let existing = harness.pool.path().join("Artist/Album/01 - Track 1.flac");
    std::fs::create_dir_all(existing.parent().unwrap()).expect("dir");
    std::fs::write(&existing, b"fLaC").expect("existing");
    local_library
        .files
        .lock()
        .push(("1".to_string(), existing.to_string_lossy().into_owned()));

    let first_entered = backend.entered.notified();
    tokio::pin!(first_entered);
    first_entered.as_mut().enable();
    let t1 = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "1", DownloadOptions::default()).await })
    };
    first_entered.await;

    // A second racing request for the same song joins the in-flight download rather than starting
    // a second transfer or calling `for_owner` again.
    let t2 = {
        let h = Arc::clone(&harness);
        let b = Arc::clone(&base);
        tokio::spawn(async move { run_one(&h, &b, "1", DownloadOptions::default()).await })
    };
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let _ = release_tx.send(true);

    let p1 = t1.await.expect("join 1").expect("first ok");
    let p2 = t2.await.expect("join 2").expect("second ok");
    assert_eq!(
        backend.transfers.load(Ordering::SeqCst),
        1,
        "racing requests transferred exactly once"
    );
    assert_eq!(
        family.for_owner_calls.load(Ordering::SeqCst),
        1,
        "for_owner None miss was recorded and not repeated on racing request"
    );
    assert!(!p1.is_empty() && !p2.is_empty());
}

/// A persistent non-candidate error on a healthy disk judges once through `judge_error` and fails
/// cleanly without looping.
#[tokio::test]
async fn three_steps_persistent_error_on_healthy_disk_judges_once_without_looping() {
    struct AlwaysFailBackend {
        root: PathBuf,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl DownloadBackend for AlwaysFailBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            download.set_pending_candidate(false);
            Err(RootFileError {
                target: Target::MusicRoot,
                errno: OsErrno::NoSpc,
                op: "write",
                path: self.root.join(".octo-incoming/full.flac"),
                source: std::io::Error::from_raw_os_error(28),
            }
            .into())
        }
    }

    let harness = harness_with_ops(AppSettings::default(), None);
    let backend = Arc::new(AlwaysFailBackend {
        root: harness.music.path().to_path_buf(),
        calls: AtomicUsize::new(0),
    });
    let (base, _, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |_| {},
    );

    let err = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect_err("persistent error fails");
    assert!(err.downcast_ref::<RootFileError>().is_some());
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1, "no retry loop");
    assert_eq!(
        harness.checker.checks_for(Target::MusicRoot),
        2,
        "one point-1 check plus one judge_error check"
    );
}

/// When `MusicRoot` moves between `Transfer` and `Finish`, `download_finish` stops with
/// `RootMoved` before performing any file operation on the old staged path.
#[tokio::test]
async fn finish_detects_moved_root_before_touching_old_path() {
    struct MoveRootBackend {
        old_root: PathBuf,
        new_root: PathBuf,
        checker: Arc<ScriptedChecker>,
        gate: Arc<PlacementGate>,
        music_folder: MusicFolder,
    }
    #[async_trait]
    impl DownloadBackend for MoveRootBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            let passes = download.passes.as_ref().expect("child pass");
            let staged = write_staged_file(passes, &self.old_root, "old-root.flac", b"fLaC");
            // Move MusicRoot to a new folder before Finish begins.
            self.music_folder.set_for_tests(&self.new_root);
            self.checker.move_root(Target::MusicRoot, self.new_root.clone());
            self.gate.bump_epoch_for_tests(Target::MusicRoot);
            Ok(staged)
        }
    }

    let new_root = tempfile::tempdir().expect("new music root");
    let harness = harness_with_ops(AppSettings::default(), None);
    let backend = Arc::new(MoveRootBackend {
        old_root: harness.music.path().to_path_buf(),
        new_root: new_root.path().to_path_buf(),
        checker: Arc::clone(&harness.checker),
        gate: Arc::clone(&harness.gate),
        music_folder: harness.music_folder.clone(),
    });
    let (base, _, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |_| {},
    );

    let err = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect_err("Finish must stop with RootMoved");
    let moved = err.downcast_ref::<RootMoved>().expect("typed RootMoved error");
    assert_eq!(moved.target, Target::MusicRoot);
    assert!(
        harness
            .music
            .path()
            .join(".octo-incoming/old-root.flac")
            .is_file(),
        "old staged file was not moved or modified after root moved"
    );
    assert!(
        std::fs::read_dir(new_root.path())
            .expect("new root readable")
            .next()
            .is_none(),
        "nothing written into new root from the old path"
    );
}

/// Both `keep_ahead` (`write_sidecar_with_pass`) and `promote_ahead` (`take_with_pass`) route
/// every rooted prefetch file operation through `PassSet` with zero unrooted violations.
#[tokio::test]
async fn promote_and_keep_ahead_route_through_pass_helpers() {
    struct CountingRootOps {
        rooted_ops: AtomicUsize,
        unrooted_ops: AtomicUsize,
    }
    impl FileOps for CountingRootOps {
        fn open_at(
            &self,
            path: OpPath<'_>,
            mode: crate::services::gate::OpenMode,
        ) -> Result<std::fs::File, OpError> {
            match path {
                OpPath::Rooted { .. } => {
                    self.rooted_ops.fetch_add(1, Ordering::SeqCst);
                }
                OpPath::Unrooted(_) => {
                    self.unrooted_ops.fetch_add(1, Ordering::SeqCst);
                }
            }
            RealFileOps.open_at(path, mode)
        }
        fn rename_at(&self, from: OpPath<'_>, to: OpPath<'_>) -> Result<(), OpError> {
            if matches!(from, OpPath::Rooted { .. }) && matches!(to, OpPath::Rooted { .. }) {
                self.rooted_ops.fetch_add(1, Ordering::SeqCst);
            } else {
                self.unrooted_ops.fetch_add(1, Ordering::SeqCst);
            }
            RealFileOps.rename_at(from, to)
        }
    }

    struct AheadBackend {
        root: PathBuf,
        transfers: AtomicUsize,
    }
    #[async_trait]
    impl DownloadBackend for AheadBackend {
        fn provider_name(&self) -> &str {
            "test"
        }
        async fn is_available(&self, _base: &BaseDownloadService) -> bool {
            true
        }
        fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
            None
        }
        async fn download_track(
            &self,
            _base: &BaseDownloadService,
            download: &mut TrackDownload,
            _ct: &CancellationToken,
        ) -> anyhow::Result<String> {
            self.transfers.fetch_add(1, Ordering::SeqCst);
            let passes = download.passes.as_ref().expect("child pass");
            Ok(write_staged_file(passes, &self.root, "ahead.flac", b"fLaC"))
        }
    }

    let ops = Arc::new(CountingRootOps {
        rooted_ops: AtomicUsize::new(0),
        unrooted_ops: AtomicUsize::new(0),
    });
    let harness = harness_with_ops(AppSettings::default(), Some(Arc::clone(&ops) as Arc<dyn FileOps>));
    let prefetch_dir = harness.music.path().join(".octo-incoming/prefetch");
    let prefetch_dir_for_fn = prefetch_dir.clone();
    let prefetched = Arc::new(PrefetchStore::new(
        Arc::new(move || prefetch_dir_for_fn.clone()),
        octo_core::common::Clock::system(),
    ));
    let backend = Arc::new(AheadBackend {
        root: harness.music.path().to_path_buf(),
        transfers: AtomicUsize::new(0),
    });
    let (base, _, _) = build_service(
        &harness,
        &[("1", sample_song("1"))],
        Arc::clone(&backend) as Arc<dyn DownloadBackend>,
        |s| {
            s.prefetched = Some(Arc::clone(&prefetched) as Arc<dyn PrefetchedFiles>);
        },
    );

    // 1) Download ahead into rooted prefetch folder -> writes sidecar via write_sidecar_with_pass.
    let ahead_opts = DownloadOptions {
        prefetch: true,
        ahead_folder: Some(prefetch_dir),
        ..Default::default()
    };
    let ahead_path = run_one(&harness, &base, "1", ahead_opts)
        .await
        .expect("ahead download saved");
    assert!(Path::new(&ahead_path).is_file());
    assert!(
        sidecar_path(Path::new(&ahead_path)).is_file(),
        "sidecar written alongside rooted ahead copy"
    );
    assert_eq!(backend.transfers.load(Ordering::SeqCst), 1);

    // 2) Full download promotes the ahead copy via prefetched.take_with_pass without re-transferring.
    let promoted = run_one(&harness, &base, "1", DownloadOptions::default())
        .await
        .expect("promoted ahead copy");
    assert!(Path::new(&promoted).is_file());
    assert_eq!(
        backend.transfers.load(Ordering::SeqCst),
        1,
        "promote_ahead reused the ahead copy without calling backend again"
    );
    assert!(ops.rooted_ops.load(Ordering::SeqCst) > 0);
    assert_eq!(
        ops.unrooted_ops.load(Ordering::SeqCst),
        0,
        "all rooted prefetch sidecar and promotion ops used PassSet"
    );
    assert_eq!(harness.tracker.open(), 0);
}
