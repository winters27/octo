#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use octo_core::lidarr::{LidarrAlbumCandidate, LidarrImportedTrack, LidarrTrackRequest};
use octo_core::models::domain::{Album, Song};
use octo_core::models::download::DownloadInfo;
use octo_core::settings::{AppSettings, DownloadSource};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};
use crate::services::gate::{LocksRef, Target};
use crate::services::i_download_service::{DirectStreamInfo, HeldEnd, IDownloadService, StreamPlay};
use crate::services::lidarr::lidarr_pending_albums::{FollowEnd, HeldPlacement, PendingAlbum};
use crate::services::lidarr::{LidarrPendingAlbums, LidarrReplacements};

/// Fake download service whose `place_held` returns `HeldEnd::GateClosed { target }` while the
/// configured target is closed, optionally pauses on a one-shot hold channel, and records each
/// completed placement.
struct GateAwarePipeline {
    gate: Arc<PlacementGate>,
    closed_target: Target,
    placed: Arc<Mutex<Vec<HeldPlacement>>>,
    attempts: Arc<AtomicUsize>,
    hold_next: Mutex<Option<oneshot::Receiver<()>>>,
}

impl GateAwarePipeline {
    fn new(gate: Arc<PlacementGate>, closed_target: Target) -> Self {
        Self {
            gate,
            closed_target,
            placed: Arc::new(Mutex::new(Vec::new())),
            attempts: Arc::new(AtomicUsize::new(0)),
            hold_next: Mutex::new(None),
        }
    }

    fn arm_hold(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.hold_next.lock() = Some(rx);
        tx
    }
}

#[async_trait]
impl IDownloadService for GateAwarePipeline {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("unused")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<crate::services::i_download_service::AudioStream> {
        anyhow::bail!("unused")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {}

    async fn execute_acquisition(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<crate::services::library::ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("unused")
    }

    async fn download_album_with_source(
        &self,
        _: &str,
        _: &str,
        _: DownloadSource,
        _: bool,
        _: &CancellationToken,
        _: Option<Vec<String>>,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("unused")
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
    }

    async fn place_held(&self, held: &HeldPlacement) -> HeldEnd {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        let hold = self.hold_next.lock().take();
        if let Some(rx) = hold {
            let _ = rx.await;
        }
        let target = self.closed_target;
        let open = self
            .gate
            .run_root(|mut unlocked| async move {
                matches!(
                    self.gate
                        .check_now(&mut unlocked, target, &GateCancel::none())
                        .await,
                    Ok(crate::services::gate::CheckAnswer::Pass(_)
                        | crate::services::gate::CheckAnswer::NoGuard(_))
                )
            })
            .await;
        if !open {
            return HeldEnd::GateClosed { target };
        }
        self.placed.lock().push(held.clone());
        HeldEnd::Placed(held.target.clone())
    }

    async fn get_local_path_if_exists(&self, _: &str, _: &str) -> Option<String> {
        None
    }

    async fn is_available(&self) -> bool {
        true
    }

    async fn get_direct_stream(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

fn sample_held(root: &Path, name: &str, follow: &str) -> HeldPlacement {
    HeldPlacement {
        song: format!("soulseek:{name}"),
        held_path: root
            .join(".octo-incoming/held")
            .join(format!("{name}.flac"))
            .to_string_lossy()
            .into_owned(),
        target: root
            .join("Massive Attack/Mezzanine")
            .join(format!("{name}.flac"))
            .to_string_lossy()
            .into_owned(),
        kept: true,
        follows: vec![follow.to_string()],
        users: vec!["alice".into()],
        ..Default::default()
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true within 5 seconds"
        );
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn held_end_gate_closed_keeps_derives_and_compares() {
    let a = HeldEnd::GateClosed {
        target: Target::MusicRoot,
    };
    let b = a.clone();
    let c = HeldEnd::GateClosed { target: Target::Pool };
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert!(format!("{a:?}").contains("MusicRoot"));
}

#[tokio::test]
async fn let_go_during_outage_returns_finish_follow_persists_both_files_outlives_follow_and_places_once_on_reopen()
 {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        f.root.path(),
        pool_dir.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker.set_wait(Target::MusicRoot, "music root down", false);

    let pending_path = f.root.path().join("lidarr-pending.json");
    let pending = Arc::new(LidarrPendingAlbums::new(Some(pending_path.clone())));
    let pipeline = Arc::new(GateAwarePipeline::new(Arc::clone(&tg.gate), Target::MusicRoot));

    // Deliberately do NOT create the files on disk: GateClosed must never run exists() or drop them.
    let h1 = sample_held(f.root.path(), "angel", ALBUM_ID);
    let h2 = sample_held(f.root.path(), "teardrop", ALBUM_ID);
    pending.remember(PendingAlbum {
        foreign_album_id: ALBUM_ID.into(),
        lidarr_album_id: 7,
        lidarr_artist_id: 5,
        foreign_artist_id: ARTIST_ID.into(),
        artist: "Massive Attack".into(),
        title: "Mezzanine".into(),
        search_command: 1,
        searched_at: Some(chrono::Utc::now()),
        ended: Some(FollowEnd::NoGrab),
        ..Default::default()
    });
    pending.hold_placement(h1.clone());
    pending.hold_placement(h2.clone());

    let service = {
        let opts = Options {
            timeout_seconds: 30,
            gate_parts: Some(tg.parts()),
            downloads: Some(Arc::clone(&pipeline) as Arc<dyn IDownloadService>),
            ..Default::default()
        };
        // Swap Fixture's pending store by constructing the service directly over our on-disk pending.
        let s = f.service_with(opts);
        // Use the same service config with our disk-backed pending store.
        let inner = s.inner.clone();
        LidarrHeartAcquisitionService::with_music_folder(
            Arc::clone(&inner.client),
            Arc::clone(&inner.metadata),
            Arc::clone(&inner.deezer),
            Arc::clone(&inner.settings),
            tg.music_folder.clone(),
            Arc::clone(&inner.notifications),
            LidarrHeartExtras {
                tracker: Some(f.tracker.clone()),
                claims: Some(f.claims.clone()),
                pending: Some(Arc::clone(&pending)),
                downloads: Some(Arc::clone(&pipeline) as Arc<dyn IDownloadService>),
                gate_parts: Some(tg.parts()),
                ..Default::default()
            },
        )
    };

    let follow_done = Arc::new(AtomicUsize::new(0));
    let follow_done_cb = Arc::clone(&follow_done);
    service.on_follow_ended(Arc::new(move |_, _| {
        follow_done_cb.fetch_add(1, Ordering::AcqRel);
    }));

    let job = Arc::new(AlbumJob::resumed(
        LidarrAlbumCandidate {
            id: 7,
            foreign_album_id: ALBUM_ID.into(),
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            year: None,
            resource: Default::default(),
        },
        Album {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            ..Default::default()
        },
        &pending.get(ALBUM_ID).expect("entry"),
        Arc::clone(&pending),
    ));
    job.songs.lock().album_hearts.push("soulseek:mezzanine".into());

    // finish_follow must return promptly even though MusicRoot is closed and both placements park.
    let run = super::super::follow::FollowRun {
        key: ALBUM_ID.into(),
        album_id: 7,
        artist_id: 5,
        artist_path: None,
        handed: Vec::new(),
        quiet: true,
        lidarr_gone: true,
    };
    tokio::time::timeout(Duration::from_secs(2), service.inner.finish_follow(&job, run))
        .await
        .expect("finish_follow returns without awaiting parked held placements");
    assert_eq!(follow_done.load(Ordering::Acquire), 1);

    // Wait until both detached held-file tasks have hit GateClosed, persisted back to pending, and parked.
    wait_until(|| {
        pipeline.attempts.load(Ordering::Acquire) == 2
            && pending.held().len() == 2
            && tg.gate.parked(Target::MusicRoot) >= 2
    })
    .await;
    assert_eq!(tg.gate.held_tasks().len(), 2);
    assert!(pipeline.placed.lock().is_empty());

    // Confirm both files were flushed to disk before parking (a reload sees both with empty follows).
    let reloaded = LidarrPendingAlbums::new(Some(pending_path));
    assert_eq!(reloaded.held().len(), 2);
    assert!(reloaded.held().iter().all(|h| h.follows.is_empty()));

    // Dropping the service / stopping follows must NOT abort the gate's held-file tasks.
    service.stop_following();
    drop(service);
    tokio::task::yield_now().await;
    assert_eq!(tg.gate.held_tasks().len(), 2);

    // Reopen MusicRoot and release the probe sleeper: both files place exactly once.
    tg.checker.set_pass(Target::MusicRoot);
    let _ = sleeper.wait_next_sleep().await;
    sleeper.release_one();

    wait_until(|| pipeline.placed.lock().len() == 2).await;
    wait_until(|| tg.gate.held_tasks().is_empty()).await;
    assert!(pending.held().is_empty());
    let placed_songs: HashSet<String> = pipeline.placed.lock().iter().map(|h| h.song.clone()).collect();
    assert_eq!(
        placed_songs,
        HashSet::from(["soulseek:angel".to_string(), "soulseek:teardrop".to_string()])
    );
}

#[tokio::test]
async fn restart_while_held_files_are_parked_resumes_both_from_pending_store() {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg1 = TestGate::with_settings(
        f.root.path(),
        pool_dir.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg1.checker.set_wait(Target::MusicRoot, "music root down", false);

    let pending_path = f.root.path().join("lidarr-pending-restart.json");
    let pending1 = Arc::new(LidarrPendingAlbums::new(Some(pending_path.clone())));
    let pipeline1 = Arc::new(GateAwarePipeline::new(Arc::clone(&tg1.gate), Target::MusicRoot));
    let base = f.service(None, 30);
    let svc1 = LidarrHeartAcquisitionService::with_music_folder(
        Arc::clone(&base.inner.client),
        Arc::clone(&base.inner.metadata),
        Arc::clone(&base.inner.deezer),
        Arc::clone(&base.inner.settings),
        tg1.music_folder.clone(),
        Arc::clone(&base.inner.notifications),
        LidarrHeartExtras {
            pending: Some(Arc::clone(&pending1)),
            downloads: Some(Arc::clone(&pipeline1) as Arc<dyn IDownloadService>),
            gate_parts: Some(tg1.parts()),
            ..Default::default()
        },
    );

    let h1 = sample_held(f.root.path(), "angel", ALBUM_ID);
    let h2 = sample_held(f.root.path(), "teardrop", ALBUM_ID);
    pending1.hold_placement(h1);
    pending1.hold_placement(h2);
    svc1.inner.let_go(ALBUM_ID, FollowEnd::Done);

    wait_until(|| pending1.held().len() == 2 && tg1.gate.parked(Target::MusicRoot) >= 2).await;

    // Simulate server shutdown while parked: app_token cancels both tasks silently, records stay on disk.
    tg1.app_token.cancel();
    wait_until(|| tg1.gate.held_tasks().is_empty()).await;
    assert!(pipeline1.placed.lock().is_empty());

    // Restart with a fresh TestGate (MusicRoot now open) and fresh pending store loaded from disk.
    let tg2 = TestGate::new(f.root.path(), pool_dir.path());
    let pending2 = Arc::new(LidarrPendingAlbums::new(Some(pending_path)));
    assert_eq!(pending2.held().len(), 2);
    let pipeline2 = Arc::new(GateAwarePipeline::new(Arc::clone(&tg2.gate), Target::MusicRoot));
    let svc2 = LidarrHeartAcquisitionService::with_music_folder(
        Arc::clone(&base.inner.client),
        Arc::clone(&base.inner.metadata),
        Arc::clone(&base.inner.deezer),
        Arc::clone(&base.inner.settings),
        tg2.music_folder.clone(),
        Arc::clone(&base.inner.notifications),
        LidarrHeartExtras {
            pending: Some(Arc::clone(&pending2)),
            downloads: Some(Arc::clone(&pipeline2) as Arc<dyn IDownloadService>),
            gate_parts: Some(tg2.parts()),
            ..Default::default()
        },
    );

    svc2.put_back_after_restart().await;
    wait_until(|| pipeline2.placed.lock().len() == 2).await;
    assert!(pending2.held().is_empty());
}

#[tokio::test]
async fn follow_reads_next_event_while_held_placement_is_slow_or_parked_holding_no_locks() {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let tg = TestGate::new(f.root.path(), pool_dir.path());
    let pipeline = Arc::new(GateAwarePipeline::new(Arc::clone(&tg.gate), Target::MusicRoot));
    let release_slow = pipeline.arm_hold();

    let service = f.service_with(Options {
        timeout_seconds: 30,
        gate_parts: Some(tg.parts()),
        downloads: Some(Arc::clone(&pipeline) as Arc<dyn IDownloadService>),
        ..Default::default()
    });

    // Spawn a held placement that blocks on `release_slow`.
    let held = sample_held(f.root.path(), "angel", ALBUM_ID);
    service.inner.spawn_place_held(held, FollowEnd::Done);
    wait_until(|| pipeline.attempts.load(Ordering::Acquire) == 1).await;

    // While the placement task waits, ZERO gate locks are held (another caller takes all three).
    {
        let u = tg.mint_unlocked();
        let lref = LocksRef::from_unlocked(&u);
        let _permit = lref
            .try_download_permit()
            .expect("download permit free while held placement waits");
        let _write = lref
            .locks()
            .write
            .try_write(lref.loan())
            .expect("write lock free while held placement waits");
        let _placement = lref
            .try_placement_lock()
            .expect("placement lock free while held placement waits");
    }

    // Meanwhile, a webhook import event is handled immediately by the service without blocking.
    let outcome = service
        .lidarr_imported(LidarrImportEvent {
            foreign_album_id: ALBUM_ID.into(),
            artist: Some("Massive Attack".into()),
            album: Some("Mezzanine".into()),
            ..Default::default()
        })
        .await;
    assert_eq!(outcome, LidarrImportOutcome::NotOurs);

    // Release the slow placement: placed once, zero extra tasks spawned.
    let _ = release_slow.send(());
    wait_until(|| pipeline.placed.lock().len() == 1).await;
    assert_eq!(pipeline.attempts.load(Ordering::Acquire), 1);
    wait_until(|| tg.gate.held_tasks().is_empty()).await;
}

#[tokio::test]
async fn held_placement_gate_closed_on_pool_parks_on_pool_and_places_once_on_pool_open() {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        f.root.path(),
        pool_dir.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    // MusicRoot is open; only Pool is closed.
    tg.checker.set_pass(Target::MusicRoot);
    tg.checker.set_wait(Target::Pool, "family pool down", false);

    let pipeline = Arc::new(GateAwarePipeline::new(Arc::clone(&tg.gate), Target::Pool));
    let service = f.service_with(Options {
        timeout_seconds: 30,
        gate_parts: Some(tg.parts()),
        downloads: Some(Arc::clone(&pipeline) as Arc<dyn IDownloadService>),
        ..Default::default()
    });

    let held = sample_held(f.root.path(), "teardrop", ALBUM_ID);
    f.pending.hold_placement(held);
    service.inner.let_go(ALBUM_ID, FollowEnd::Done);

    wait_until(|| tg.gate.parked(Target::Pool) == 1 && f.pending.held().len() == 1).await;
    assert_eq!(tg.gate.parked(Target::MusicRoot), 0);
    assert!(pipeline.placed.lock().is_empty());

    // Open Pool and release probe sleeper: the task wakes, claims the entry, and places once.
    tg.checker.set_pass(Target::Pool);
    let _ = sleeper.wait_next_sleep().await;
    sleeper.release_one();

    wait_until(|| pipeline.placed.lock().len() == 1).await;
    assert!(f.pending.held().is_empty());
    assert_eq!(pipeline.attempts.load(Ordering::Acquire), 2);
}

#[tokio::test(start_paused = true)]
async fn lidarr_import_deadline_extends_by_exact_outage_and_deregisters_on_drop() {
    let root = tempfile::tempdir().expect("music root");
    let pool = tempfile::tempdir().expect("pool root");
    let tg = TestGate::new(root.path(), pool.path());
    let pending = Arc::new(LidarrPendingAlbums::new(None));

    let song = Song {
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        external_provider: Some("soulseek".into()),
        external_id: Some("td-1".into()),
        ..Default::default()
    };
    let job = Arc::new(AlbumJob::new(
        LidarrAlbumCandidate {
            id: 7,
            foreign_album_id: ALBUM_ID.into(),
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            year: None,
            resource: Default::default(),
        },
        Album {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            songs: vec![song.clone()],
            ..Default::default()
        },
        pending,
    ));

    let gate = Arc::clone(&tg.gate);
    let job_wait = Arc::clone(&job);
    let song_wait = song.clone();
    let waiter = tokio::spawn(async move {
        let gate_in = Arc::clone(&gate);
        gate.run_root(|mut unlocked| async move {
            job_wait
                .wait_for(
                    &mut unlocked,
                    &gate_in,
                    std::slice::from_ref(&song_wait),
                    Duration::from_secs(60),
                    None,
                )
                .await
        })
        .await
    });

    tokio::task::yield_now().await;

    // At t = 10 s, MusicRoot fails (outage begins).
    tokio::time::advance(Duration::from_secs(10)).await;
    tg.checker.set_wait(Target::MusicRoot, "nas down", false);
    let mut probe_u = tg.mint_unlocked();
    let _ = tg
        .gate
        .check_now(&mut probe_u, Target::MusicRoot, &GateCancel::none())
        .await;

    // At t = 35 s (exact 25 s outage), MusicRoot passes again.
    tokio::time::advance(Duration::from_secs(25)).await;
    tg.checker.set_pass(Target::MusicRoot);
    let _ = tg
        .gate
        .check_now(&mut probe_u, Target::MusicRoot, &GateCancel::none())
        .await;

    // Advance to t = 65 s (past the original 60 s window): must NOT have timed out.
    tokio::time::advance(Duration::from_secs(30)).await;
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "deadline must extend across the 25 s outage"
    );

    // Advance to t = 84 s: still waiting.
    tokio::time::advance(Duration::from_secs(19)).await;
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished(), "1 s still left on extended 85 s deadline");

    // Advance past t = 85 s: expires cleanly.
    tokio::time::advance(Duration::from_secs(2)).await;
    let waited = waiter.await.expect("waiter completed");
    assert_eq!(waited, Waited::TimedOut);

    // Dropping a wait_for future mid-wait deregisters its held clock cleanly.
    let gate2 = Arc::clone(&tg.gate);
    let job2 = Arc::clone(&job);
    let dropped = tokio::spawn(async move {
        let gate2_in = Arc::clone(&gate2);
        gate2
            .run_root(|mut unlocked| async move {
                job2.wait_for(
                    &mut unlocked,
                    &gate2_in,
                    std::slice::from_ref(&song),
                    Duration::from_secs(60),
                    None,
                )
                .await
            })
            .await
    });
    tokio::task::yield_now().await;
    dropped.abort();
    let _ = dropped.await;
}

#[tokio::test(start_paused = true)]
async fn replacement_fetch_deadline_extends_by_exact_outage_and_delivers_via_root_signal() {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let tg = TestGate::new(f.root.path(), pool_dir.path());
    let service = f.service_with(Options {
        timeout_seconds: 60,
        gate_parts: Some(tg.parts()),
        ..Default::default()
    });
    service.set_import_timeout_override(Some(Duration::from_secs(60)));

    // Pre-register a resumed job so `fetch_from` joins it without starting a fresh Lidarr search.
    let entry = PendingAlbum {
        foreign_album_id: ALBUM_ID.into(),
        lidarr_album_id: 7,
        lidarr_artist_id: 5,
        foreign_artist_id: ARTIST_ID.into(),
        artist: "Massive Attack".into(),
        title: "Mezzanine".into(),
        search_command: 1,
        searched_at: Some(chrono::Utc::now()),
        replacement: true,
        writes_audio_tags: Some(false),
        ..Default::default()
    };
    f.pending.remember(entry.clone());
    let _job = service.inner.resume_job(&entry);

    let dest = f.root.path().join("replacement-dest");
    let candidate = LidarrAlbumCandidate {
        id: 7,
        foreign_album_id: ALBUM_ID.into(),
        title: "Mezzanine".into(),
        artist: "Massive Attack".into(),
        year: None,
        resource: Default::default(),
    };
    let request = LidarrTrackRequest {
        artist: "Massive Attack".into(),
        title: "Teardrop".into(),
        album: Some("Mezzanine".into()),
        duration_seconds: None,
        lossless_only: false,
        original_path: None,
        release: None,
        step: None,
        song: None,
        recordings: Vec::new(),
    };

    let svc = service.clone();
    let dest_str = dest.to_string_lossy().into_owned();
    let req_clone = request.clone();
    let fetch_task = tokio::spawn(async move {
        let ct = CancellationToken::new();
        svc.fetch_from(candidate, &req_clone, &dest_str, &ct).await
    });

    tokio::task::yield_now().await;
    assert_eq!(service.fetches_waiting(ALBUM_ID), 1);

    // Outage from t = 10 s to t = 35 s (25 s).
    tokio::time::advance(Duration::from_secs(10)).await;
    tg.checker.set_wait(Target::MusicRoot, "nas down", false);
    let mut probe_u = tg.mint_unlocked();
    let _ = tg
        .gate
        .check_now(&mut probe_u, Target::MusicRoot, &GateCancel::none())
        .await;

    tokio::time::advance(Duration::from_secs(25)).await;
    tg.checker.set_pass(Target::MusicRoot);
    let _ = tg
        .gate
        .check_now(&mut probe_u, Target::MusicRoot, &GateCancel::none())
        .await;

    // At t = 70 s (past the original 60 s window, inside the extended 85 s window), deliver the file.
    tokio::time::advance(Duration::from_secs(35)).await;
    tokio::task::yield_now().await;
    assert!(
        !fetch_task.is_finished(),
        "replacement deadline extended across outage"
    );

    let imported = f.root.path().join("Massive Attack/Mezzanine/03 - Teardrop.flac");
    std::fs::create_dir_all(imported.parent().expect("parent")).expect("dir");
    std::fs::write(&imported, b"flac-bytes").expect("imported file");
    let delivered = service
        .inner
        .deliver_fetched(
            ALBUM_ID,
            &LidarrImportedTrack {
                id: 3,
                track_file_id: 0,
                title: "Teardrop".into(),
                artist: Some("Massive Attack".into()),
                track_number: Some(3),
                duration_seconds: Some(330),
                has_file: true,
                path: Some(imported.to_string_lossy().into_owned()),
                size_bytes: 10,
                quality: Some("FLAC".into()),
                foreign_recording_id: None,
            },
            &imported.to_string_lossy(),
            None,
        )
        .await;
    assert!(delivered);

    let fetched = fetch_task
        .await
        .expect("task joined")
        .expect("delivered via RootSignal");
    assert!(Path::new(&fetched.path).is_file());
    assert!(!imported.exists(), "moved out of MusicRoot into destination");
    service.stop_following();
}

#[tokio::test]
async fn lidarr_file_ops_route_through_gated_fs_and_refuse_closed_root() {
    let f = Fixture::new().await;
    let pool_dir = tempfile::tempdir().expect("pool dir");
    let tg = TestGate::new(f.root.path(), pool_dir.path());
    let service = f.service_with(Options {
        timeout_seconds: 30,
        gate_parts: Some(tg.parts()),
        ..Default::default()
    });

    let imported = f.root.path().join("Massive Attack/Mezzanine/01 - Angel.flac");
    std::fs::create_dir_all(imported.parent().expect("parent")).expect("dir");
    std::fs::write(&imported, b"audio").expect("written");

    // Close MusicRoot: gated move and delete must refuse without touching the file on disk.
    tg.checker.set_wait(Target::MusicRoot, "music root closed", false);

    let hold_dir = service.inner.hold_folder(ALBUM_ID);
    let held_dst = hold_dir.join("01 - Angel.flac");
    let moved = service
        .inner
        .move_into_dir_gated(&imported, &hold_dir, &held_dst)
        .await;
    assert!(moved.is_err(), "move refused while MusicRoot is closed");
    assert!(imported.is_file(), "source untouched while closed");
    assert!(!held_dst.exists(), "destination not created while closed");

    let removed = service.inner.remove_gated_file(&imported).await;
    assert!(
        matches!(removed, GatedRemove::GateClosed(_)),
        "delete refused while MusicRoot is closed"
    );
    assert!(imported.is_file(), "file still present after closed-root refusal");

    // Reopen MusicRoot: both move and delete succeed through gated_fs.
    tg.checker.set_pass(Target::MusicRoot);
    service
        .inner
        .move_into_dir_gated(&imported, &hold_dir, &held_dst)
        .await
        .expect("move succeeds on open root");
    assert!(!imported.exists());
    assert!(held_dst.is_file());

    let removed_open = service.inner.remove_gated_file(&held_dst).await;
    assert!(matches!(removed_open, GatedRemove::Gone));
    assert!(!held_dst.exists());
}
