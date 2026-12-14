//! The heart acquisition coordinator. The settings-only tests (the legacy fallback's order, a
//! configured order with missing sources appended disabled) live with the settings, in
//! `octo_core::settings::subsonic`.

use std::sync::Arc;
use std::time::Duration;

use octo_core::common::Clock;
use octo_core::settings::{
    AppSettings, DownloadSource, HeartDownloadSource, HeartDownloadStep, SubsonicSettings,
};

use super::*;
use crate::services::common::AcquisitionRequest;
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, until};

fn store(subsonic: SubsonicSettings) -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic,
        ..Default::default()
    }))
}

fn legacy(source: DownloadSource) -> SubsonicSettings {
    SubsonicSettings {
        download_source: source,
        ..Default::default()
    }
}

fn steps(list: &[(HeartDownloadSource, bool)]) -> SubsonicSettings {
    SubsonicSettings {
        heart_download_sources: list
            .iter()
            .map(|(source, enabled)| HeartDownloadStep {
                source: *source,
                enabled: Some(*enabled),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn step(source: HeartDownloadSource, song: bool, album: bool) -> HeartDownloadStep {
    HeartDownloadStep {
        source,
        song_enabled: Some(song),
        album_enabled: Some(album),
        ..Default::default()
    }
}

fn coordinator(
    settings: Arc<SettingsStore>,
    queue: Arc<TrackAcquisitionQueue>,
    direct: Arc<FakeDownloads>,
    lidarr: Arc<FakeLidarr>,
) -> Arc<HeartAcquisitionCoordinator> {
    HeartAcquisitionCoordinator::new(settings, queue, direct, lidarr, HeartCoordinatorExtras::default())
}

fn new_queue() -> Arc<TrackAcquisitionQueue> {
    Arc::new(TrackAcquisitionQueue::new())
}

/// The next queued request, or `None` within 300 ms.
async fn next_queued(queue: &TrackAcquisitionQueue) -> Option<Arc<AcquisitionRequest>> {
    tokio::time::timeout(
        Duration::from_millis(300),
        queue.dequeue(&CancellationToken::new()),
    )
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn lidarr_source_routes_track_and_album_without_calling_direct_downloader() {
    let lidarr = Arc::new(
        FakeLidarr::default()
            .tracks(|p, id, notify| Ok(p == "soulseek" && id == "track-id" && notify))
            .albums(|p, id, notify| Ok(p == "soulseek" && id == "album-id" && notify)),
    );
    let direct = Arc::new(FakeDownloads::default());
    let coordinator = coordinator(
        store(legacy(DownloadSource::Lidarr)),
        new_queue(),
        direct.clone(),
        lidarr.clone(),
    );

    coordinator
        .acquire_track("soulseek", "track-id", None, None)
        .await
        .expect("ran");
    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(lidarr.track_calls_for("soulseek", "track-id", true), 1);
    assert_eq!(lidarr.album_calls_for("soulseek", "album-id", true), 1);
    assert_eq!(*direct.remaining_calls.lock(), 0);
}

/// Soulseek first and Lidarr second for both hearts, with hearted albums left to Lidarr.
fn keeping_store() -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: steps(&[
            (HeartDownloadSource::Soulseek, true),
            (HeartDownloadSource::Lidarr, true),
            (HeartDownloadSource::YouTube, false),
        ]),
        lidarr: octo_core::settings::LidarrSettings {
            base_url: Some("http://lidarr".into()),
            api_key: Some("k".into()),
            keeps_albums: true,
            ..Default::default()
        },
        ..Default::default()
    }))
}

/// Left to Lidarr, a hearted album is handed over before any other source is asked, and once it
/// is handed over no other source fetches a second copy.
#[tokio::test]
async fn an_album_left_to_lidarr_is_fetched_by_nothing_else() {
    let lidarr = Arc::new(FakeLidarr::keeping());
    let direct = Arc::new(FakeDownloads::albums(|_, _| Ok(true)));
    let coordinator = coordinator(keeping_store(), new_queue(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    let handed = lidarr.hand_overs.lock().clone();
    assert_eq!(handed.len(), 1);
    assert_eq!(
        (handed[0].0, handed[0].1.as_str(), handed[0].3),
        ("album", "album-id", false)
    );
    assert!(direct.album_calls.lock().is_empty());
    assert_eq!(lidarr.calls(), 0, "the old way through Lidarr is not taken too");
}

/// Only an album Lidarr does not know goes to the other sources, each once.
#[tokio::test]
async fn an_album_lidarr_does_not_know_goes_to_the_other_sources() {
    let lidarr = Arc::new(FakeLidarr::keeping());
    lidarr.keeps_unknown.store(true, Ordering::SeqCst);
    let direct = Arc::new(FakeDownloads::albums(|_, _| Ok(true)));
    let coordinator = coordinator(keeping_store(), new_queue(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(lidarr.hand_overs.lock().len(), 1);
    let calls = direct.album_calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].2, DownloadSource::Soulseek);
    assert_eq!(lidarr.calls(), 0);
}

/// A hearted song on an album Lidarr already gets comes with it: no source runs.
#[tokio::test]
async fn a_song_on_an_album_left_to_lidarr_runs_no_source() {
    let lidarr = Arc::new(FakeLidarr::keeping());
    lidarr.on_kept_album.lock().insert("track-id".into());
    let direct = Arc::new(FakeDownloads::default());
    let queue = new_queue();
    let coordinator = coordinator(keeping_store(), queue.clone(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_track("soulseek", "track-id", None, None)
        .await
        .expect("ran");

    assert!(next_queued(&queue).await.is_none());
    assert_eq!(*direct.remaining_calls.lock(), 0);
    assert_eq!(lidarr.calls(), 0);
    assert!(lidarr.hand_overs.lock().is_empty());
}

/// When Lidarr is a hearted song's only source, its album is handed over instead of fetched
/// through Lidarr song by song.
#[tokio::test]
async fn a_song_whose_turn_is_lidarrs_hands_its_album_over() {
    let lidarr = Arc::new(FakeLidarr::keeping());
    let coordinator = coordinator(
        store(legacy(DownloadSource::Lidarr)),
        new_queue(),
        Arc::new(FakeDownloads::default()),
        lidarr.clone(),
    );

    coordinator
        .acquire_track("soulseek", "track-id", None, None)
        .await
        .expect("ran");

    let handed = lidarr.hand_overs.lock().clone();
    assert_eq!(handed.len(), 1);
    assert_eq!(
        (handed[0].0, handed[0].1.as_str(), handed[0].3),
        ("song", "track-id", true)
    );
    assert_eq!(lidarr.calls(), 0);
}

/// Fallback triggered after Lidarr says an album is unknown must skip Lidarr even while
/// `keeps_albums` is enabled.
#[tokio::test]
async fn after_lidarr_fallback_skips_lidarr_even_when_keeps_albums_is_on() {
    let lidarr = Arc::new(FakeLidarr::keeping());
    let direct = Arc::new(FakeDownloads::albums(|source, _| {
        Ok(source == DownloadSource::Soulseek)
    }));
    let queue = new_queue();
    let coordinator = coordinator(keeping_store(), queue.clone(), direct.clone(), lidarr.clone());

    coordinator.queue_album_after_lidarr("soulseek", "album-id", Some("alice"));
    until(|| direct.album_calls.lock().len() == 1).await;
    assert_eq!(direct.album_calls.lock()[0].2, DownloadSource::Soulseek);
    assert!(lidarr.hand_overs.lock().is_empty());

    coordinator.queue_track_after_lidarr("soulseek", "track-id", Some("alice"));
    let req = next_queued(&queue).await.expect("soulseek fallback request");
    assert_eq!(req.source_override, Some(DownloadSource::Soulseek));
    assert!(lidarr.hand_overs.lock().is_empty());
}

/// Wired with a real `LidarrHeartAcquisitionService`, `Found::Unknown` asynchronously after
/// handover invokes `on_kept_back`, skips Lidarr on fallback, and lands on Soulseek without looping.
#[tokio::test]
async fn wired_on_kept_back_unknown_album_falls_back_without_looping_lidarr() {
    use crate::services::common::test_fakes::FakeMetadata;
    use crate::services::common::{AcquisitionTracker, MusicFolder};
    use crate::services::lidarr::fake_lidarr::FakeLidarr as RealFakeLidarr;
    use crate::services::lidarr::{
        KeptKind, LidarrClient, LidarrHeartAcquisitionService, LidarrHeartExtras, LidarrKeptAlbums,
    };
    use crate::services::metadata::{DeezerMetadataService, DeezerRateLimitHandler, DeezerRateLimiter};
    use crate::services::notifications::NotificationService;

    let temp = tempfile::tempdir().expect("temp dir");
    let music = temp.path().join("music");
    std::fs::create_dir_all(&music).expect("music dir");
    let (fake_lidarr, _server) = RealFakeLidarr::start(&music).await;
    fake_lidarr.set_knows_album(false);

    let subsonic = steps(&[
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::Lidarr, true),
    ]);
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic,
        lidarr: octo_core::settings::LidarrSettings {
            base_url: Some(_server.uri()),
            api_key: Some("k".into()),
            root_folder_path: Some("/data/music".into()),
            quality_profile_id: 1,
            metadata_profile_id: 1,
            keeps_albums: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(&music.to_string_lossy()));

    let meta = FakeMetadata::default();
    meta.albums.lock().insert(
        ("soulseek".into(), "mezzanine".into()),
        octo_core::models::domain::Album {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            songs: vec![],
            ..Default::default()
        },
    );
    let kept = Arc::new(LidarrKeptAlbums::new(None));
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let deezer = Arc::new(DeezerMetadataService::with_base_url(
        Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
        settings.clone(),
        "http://127.0.0.1:1",
    ));
    let lidarr = Arc::new(LidarrHeartAcquisitionService::with_music_folder(
        Arc::new(LidarrClient::new(settings.clone())),
        Arc::new(meta),
        deezer,
        settings.clone(),
        MusicFolder::new(&settings),
        Arc::new(NotificationService::new(Vec::new(), settings.clone(), None)),
        LidarrHeartExtras {
            tracker: Some(tracker.clone()),
            kept: Some(kept.clone()),
            ..Default::default()
        },
    ));
    lidarr.set_poll_override(Some(Duration::from_millis(15)));

    let direct = Arc::new(FakeDownloads::albums(|source, _| {
        Ok(source == DownloadSource::Soulseek)
    }));
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        new_queue(),
        direct.clone(),
        lidarr.clone(),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            ..Default::default()
        },
    );
    let weak = Arc::downgrade(&coordinator);
    lidarr.on_kept_back(Arc::new(move |heart| {
        if heart.quiet {
            return;
        }
        if let Some(coordinator) = weak.upgrade() {
            for user in heart.users() {
                if heart.kind == KeptKind::Album {
                    coordinator.begin_album(&heart.provider, &heart.external_id, Some(&user));
                    coordinator.queue_album_after_lidarr(&heart.provider, &heart.external_id, Some(&user));
                }
            }
        }
    }));

    fake_lidarr.set_down(true);
    tracker.begin_album("soulseek", "mezzanine", Some("alice"));
    coordinator
        .acquire_album("soulseek", "mezzanine", Some("alice"), None)
        .await
        .expect("handed to lidarr");
    assert_eq!(kept.all().len(), 1);
    assert!(direct.album_calls.lock().is_empty());

    fake_lidarr.set_down(false);
    until(|| direct.album_calls.lock().len() == 1).await;
    assert_eq!(direct.album_calls.lock()[0].2, DownloadSource::Soulseek);
    assert!(kept.all().is_empty(), "never re-entered kept store");
}

#[tokio::test]
async fn soulseek_source_keeps_album_on_existing_direct_path() {
    let lidarr = Arc::new(FakeLidarr::default());
    let direct = Arc::new(FakeDownloads::albums(|source, suppress| {
        Ok(source == DownloadSource::Soulseek && !suppress)
    }));
    let coordinator = coordinator(
        store(legacy(DownloadSource::Soulseek)),
        new_queue(),
        direct.clone(),
        lidarr.clone(),
    );

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    let calls = direct.album_calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].0.as_str(), calls[0].1.as_str(), calls[0].2, calls[0].3),
        ("soulseek", "album-id", DownloadSource::Soulseek, false)
    );
    assert_eq!(lidarr.calls(), 0);
}

#[tokio::test]
async fn download_source_change_takes_effect_without_rebuilding_coordinator() {
    let lidarr = Arc::new(FakeLidarr::default().albums(|_, id, notify| Ok(id == "second-album" && notify)));
    let direct = Arc::new(FakeDownloads::albums(|source, suppress| {
        Ok(source == DownloadSource::Soulseek && !suppress)
    }));
    let settings = store(legacy(DownloadSource::Soulseek));
    let coordinator = coordinator(settings.clone(), new_queue(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_album("soulseek", "first-album", None, None)
        .await
        .expect("ran");
    settings.set(AppSettings {
        subsonic: legacy(DownloadSource::Lidarr),
        ..Default::default()
    });
    coordinator
        .acquire_album("soulseek", "second-album", None, None)
        .await
        .expect("ran");

    let calls = direct.album_calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, "first-album");
    assert_eq!(lidarr.album_calls_for("soulseek", "second-album", true), 1);
}

#[tokio::test]
async fn album_priority_stops_at_first_successful_source() {
    let lidarr = Arc::new(FakeLidarr::default());
    let direct = Arc::new(FakeDownloads::albums(|source, suppress| {
        Ok(source == DownloadSource::Soulseek && suppress)
    }));
    let settings = store(steps(&[
        (HeartDownloadSource::YouTube, false),
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::Lidarr, true),
    ]));
    let coordinator = coordinator(settings, new_queue(), direct, lidarr.clone());

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(lidarr.calls(), 0);
}

#[tokio::test]
async fn album_priority_falls_through_to_lidarr_after_direct_failure() {
    let lidarr = Arc::new(
        FakeLidarr::default().albums(|p, id, notify| Ok(p == "soulseek" && id == "album-id" && notify)),
    );
    let direct = Arc::new(FakeDownloads::albums(|_, _| Ok(false)));
    let settings = store(steps(&[
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::YouTube, false),
        (HeartDownloadSource::Lidarr, true),
    ]));
    let coordinator = coordinator(settings, new_queue(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(lidarr.album_calls_for("soulseek", "album-id", true), 1);
    assert!(!direct.album_sources().contains(&DownloadSource::YouTube));
}

#[tokio::test]
async fn album_priority_tries_direct_sources_in_order_and_stops_on_success() {
    let direct = Arc::new(FakeDownloads::albums(|source, _| {
        Ok(source == DownloadSource::YouTube)
    }));
    let lidarr = Arc::new(FakeLidarr::default());
    let settings = store(steps(&[
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::YouTube, true),
        (HeartDownloadSource::Lidarr, true),
    ]));
    let coordinator = coordinator(settings, new_queue(), direct.clone(), lidarr.clone());

    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(
        direct.album_sources(),
        [DownloadSource::Soulseek, DownloadSource::YouTube]
    );
    assert_eq!(lidarr.calls(), 0);
}

#[tokio::test]
async fn track_priority_falls_through_from_soulseek_to_lidarr() {
    let lidarr = Arc::new(
        FakeLidarr::default().tracks(|p, id, notify| Ok(p == "soulseek" && id == "track-id" && notify)),
    );
    let queue = new_queue();
    let settings = store(steps(&[
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::YouTube, false),
        (HeartDownloadSource::Lidarr, true),
    ]));
    let coordinator = coordinator(
        settings,
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        lidarr.clone(),
    );

    let running = coordinator.clone();
    let acquisition =
        tokio::spawn(async move { running.acquire_track("soulseek", "track-id", None, None).await });
    let request = queue.dequeue(&CancellationToken::new()).await.expect("a request");
    assert_eq!(request.source_override, Some(DownloadSource::Soulseek));
    assert!(!request.notify_on_failure);
    queue.release(&request);
    request.completion.try_set_error(anyhow::anyhow!("no peer"));
    acquisition.await.expect("joined").expect("ran");

    assert_eq!(lidarr.track_calls_for("soulseek", "track-id", true), 1);
}

#[tokio::test]
async fn song_and_album_hearts_use_their_own_per_source_switches() {
    let lidarr = Arc::new(
        FakeLidarr::default().albums(|p, id, notify| Ok(p == "soulseek" && id == "album-id" && notify)),
    );
    let queue = new_queue();
    let settings = store(SubsonicSettings {
        heart_download_sources: vec![
            step(HeartDownloadSource::Soulseek, true, false),
            step(HeartDownloadSource::Lidarr, false, true),
            step(HeartDownloadSource::YouTube, false, false),
        ],
        ..Default::default()
    });
    let coordinator = coordinator(
        settings,
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        lidarr.clone(),
    );

    let running = coordinator.clone();
    let track = tokio::spawn(async move { running.acquire_track("soulseek", "track-id", None, None).await });
    let request = queue.dequeue(&CancellationToken::new()).await.expect("a request");
    assert_eq!(request.source_override, Some(DownloadSource::Soulseek));
    request.completion.try_set_result("/music/track.flac");
    queue.release(&request);
    track.await.expect("joined").expect("ran");
    coordinator
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert!(lidarr.track_calls.lock().is_empty());
    assert_eq!(lidarr.album_calls_for("soulseek", "album-id", true), 1);
}

fn play_settings(
    download_on_play: bool,
    lidarr_album_on_play: bool,
    list: Vec<HeartDownloadStep>,
) -> SubsonicSettings {
    SubsonicSettings {
        download_on_play,
        lidarr_album_on_play,
        heart_download_sources: if list.is_empty() {
            vec![
                step(HeartDownloadSource::Lidarr, true, true),
                step(HeartDownloadSource::YouTube, true, true),
                step(HeartDownloadSource::Soulseek, false, false),
            ]
        } else {
            list
        },
        ..Default::default()
    }
}

fn with_tracker(
    settings: SubsonicSettings,
    queue: Arc<TrackAcquisitionQueue>,
    lidarr: Arc<FakeLidarr>,
    tracker: Option<Arc<AcquisitionTracker>>,
) -> Arc<HeartAcquisitionCoordinator> {
    HeartAcquisitionCoordinator::new(
        store(settings),
        queue,
        Arc::new(FakeDownloads::default()),
        lidarr,
        HeartCoordinatorExtras {
            tracker,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn play_starts_nothing_by_default() {
    let lidarr = Arc::new(FakeLidarr::default());
    let queue = new_queue();
    let coordinator = with_tracker(
        play_settings(false, false, Vec::new()),
        queue.clone(),
        lidarr.clone(),
        None,
    );

    coordinator.queue_play("soulseek", "track-id", None, None, None);

    assert!(next_queued(&queue).await.is_none());
    assert_eq!(lidarr.calls(), 0);
}

#[tokio::test]
async fn download_on_play_queues_the_first_direct_song_source_and_skips_lidarr() {
    let lidarr = Arc::new(FakeLidarr::default());
    let queue = new_queue();
    let coordinator = with_tracker(
        play_settings(true, false, Vec::new()),
        queue.clone(),
        lidarr.clone(),
        None,
    );

    coordinator.queue_play("soulseek", "track-id", Some("felix"), None, None);

    let request = next_queued(&queue).await.expect("queued");
    assert_eq!(request.external_id, "track-id");
    assert!(!request.is_star);
    assert!(request.force_permanent);
    assert_eq!(request.source_override, Some(DownloadSource::YouTube));
    assert_eq!(request.requested_by(), ["felix"]);
    assert_eq!(lidarr.calls(), 0);
}

#[tokio::test]
async fn lidarr_album_on_play_hands_each_track_to_lidarr_once() {
    let lidarr = Arc::new(
        FakeLidarr::default().tracks(|p, id, notify| Ok(p == "soulseek" && id == "track-id" && !notify)),
    );
    let queue = new_queue();
    let coordinator = with_tracker(
        play_settings(false, true, Vec::new()),
        queue.clone(),
        lidarr.clone(),
        None,
    );

    coordinator.queue_play("soulseek", "track-id", None, None, None);
    coordinator.queue_play("soulseek", "track-id", None, None, None);

    assert!(next_queued(&queue).await.is_none());
    assert_eq!(lidarr.track_calls_for("soulseek", "track-id", false), 1);
}

#[tokio::test]
async fn download_on_play_leaves_the_track_to_wait_for_lossless_on_play() {
    let settings = play_settings(true, false, Vec::new());
    let queue = new_queue();
    HeartAcquisitionCoordinator::new(
        store(settings),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            frozen_lossless: Some(true),
            ..Default::default()
        },
    )
    .queue_play("soulseek", "track-id", None, None, None);
    assert_eq!(queue.waiting_plays(), 0);
}

const PHONE: &str = "felix|10.0.0.5|octo";

/// Download on play waiting `seconds` of listening, Lidarr album on play as asked, on a clock
/// the test moves.
fn listening(
    seconds: i32,
    lidarr_album_on_play: bool,
    queue: Arc<TrackAcquisitionQueue>,
    lidarr: Arc<FakeLidarr>,
    registry: Option<Arc<ExternalIdRegistry>>,
) -> (
    Arc<HeartAcquisitionCoordinator>,
    super::super::listening_plays::HandClock,
) {
    let mut settings = play_settings(true, lidarr_album_on_play, Vec::new());
    settings.download_on_play_after_seconds = seconds;
    let coordinator = HeartAcquisitionCoordinator::new(
        store(settings),
        queue,
        Arc::new(FakeDownloads::default()),
        lidarr,
        HeartCoordinatorExtras {
            id_registry: registry,
            ..Default::default()
        },
    );
    let clock = coordinator.listening().hand_clock();
    (coordinator, clock)
}

fn play_from(coordinator: &Arc<HeartAcquisitionCoordinator>, external_id: &str, song: &str) {
    coordinator.queue_play_from(
        PHONE,
        "soulseek",
        external_id,
        Some("felix"),
        Some(song),
        Some("felix"),
        None,
    );
}

#[tokio::test]
async fn a_play_downloads_only_once_it_has_been_listened_to() {
    let queue = new_queue();
    let (coordinator, clock) = listening(30, false, queue.clone(), Arc::new(FakeLidarr::default()), None);

    play_from(&coordinator, "track-id", "ext-1");
    assert!(
        next_queued(&queue).await.is_none(),
        "nothing while it has played under 30 s"
    );
    clock.advance(29);
    assert!(next_queued(&queue).await.is_none());
    clock.advance(1);
    let request = next_queued(&queue).await.expect("queued once listened to");
    assert_eq!(request.external_id, "track-id");
    assert!(request.force_permanent);
    assert_eq!(request.requested_by(), ["felix"]);
}

#[tokio::test]
async fn another_song_first_keeps_nothing_while_lidarr_gets_the_album_at_once() {
    let queue = new_queue();
    let lidarr = Arc::new(FakeLidarr::default().tracks(|_, id, _| Ok(id == "track-id")));
    let (coordinator, clock) = listening(30, true, queue.clone(), lidarr.clone(), None);

    play_from(&coordinator, "track-id", "ext-1");
    let handed = lidarr.clone();
    until(move || handed.track_calls_for("soulseek", "track-id", false) == 1).await;
    clock.advance(10);
    // A library song started on the same player.
    coordinator.listening().started(PHONE, "nd-42");
    clock.advance(60);
    assert!(next_queued(&queue).await.is_none());

    // The next outside song is a new wait of its own, which drops none but its own.
    play_from(&coordinator, "track-id", "ext-1");
    play_from(&coordinator, "track-2", "ext-2");
    clock.advance(30);
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, "track-2");
    assert!(next_queued(&queue).await.is_none());
}

#[tokio::test]
async fn a_skip_keeps_nothing_and_a_later_finish_downloads_at_once() {
    let queue = new_queue();
    let (coordinator, clock) = listening(120, false, queue.clone(), Arc::new(FakeLidarr::default()), None);

    play_from(&coordinator, "track-id", "ext-1");
    clock.advance(10);
    coordinator.listening().scrobbled(PHONE, "ext-1", true);
    clock.advance(200);
    assert!(next_queued(&queue).await.is_none(), "skipped");

    play_from(&coordinator, "track-2", "ext-2");
    clock.advance(45);
    coordinator.listening().scrobbled(PHONE, "ext-2", true);
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, "track-2");
}

#[tokio::test]
async fn a_short_song_downloads_once_half_of_it_has_played() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = registry.register(octo_core::soulseek::soulseek_metadata_service::SoulseekRouting {
        artist: Some("A".into()),
        title: Some("Interlude".into()),
        duration: Some(40),
        ..Default::default()
    });
    // The catalog's track runs 40 s; the song's next play runs that while no video is known.
    registry.remember_catalog(
        &id,
        Some(40),
        octo_core::soulseek::catalog_length::CatalogSource::Deezer,
    );
    let queue = new_queue();
    let (coordinator, clock) = listening(
        60,
        false,
        queue.clone(),
        Arc::new(FakeLidarr::default()),
        Some(registry),
    );

    play_from(&coordinator, &id, "ext-1");
    clock.advance(19);
    assert!(next_queued(&queue).await.is_none());
    clock.advance(1);
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, id);
}

#[tokio::test]
async fn no_wait_downloads_at_once_and_a_wait_never_downloads_a_song_coming_up() {
    let queue = new_queue();
    let (coordinator, _clock) = listening(0, false, queue.clone(), Arc::new(FakeLidarr::default()), None);
    play_from(&coordinator, "track-id", "ext-1");
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, "track-id");

    let queue = new_queue();
    let (coordinator, clock) = listening(30, false, queue.clone(), Arc::new(FakeLidarr::default()), None);
    coordinator.queue_play_ahead(
        "soulseek",
        "track-id",
        Some("felix"),
        Some("ext-1"),
        Some("felix"),
    );
    clock.advance(60);
    assert!(next_queued(&queue).await.is_none());
}

#[tokio::test]
async fn soulseek_first_plays_fall_back_to_you_tube_only_when_it_is_on() {
    for (you_tube, expected) in [
        (false, DownloadSource::Soulseek),
        (true, DownloadSource::SoulseekThenYouTube),
    ] {
        let queue = new_queue();
        with_tracker(
            play_settings(
                true,
                false,
                vec![
                    step(HeartDownloadSource::Soulseek, true, false),
                    step(HeartDownloadSource::YouTube, you_tube, false),
                ],
            ),
            queue.clone(),
            Arc::new(FakeLidarr::default()),
            None,
        )
        .queue_play("soulseek", "track-id", None, None, None);
        assert_eq!(
            next_queued(&queue).await.expect("queued").source_override,
            Some(expected),
            "YouTube {you_tube}"
        );
    }
}

/// The hand-off is a task, so each play waits for it to settle before the next.
#[tokio::test]
async fn lidarr_album_on_play_tries_again_after_a_hand_off_that_did_not_take() {
    for throws in [false, true] {
        let mut answers = if throws {
            vec![Err(anyhow::anyhow!("down")), Ok(true)]
        } else {
            vec![Ok(false), Ok(true)]
        }
        .into_iter();
        let lidarr =
            Arc::new(FakeLidarr::default().tracks(move |_, _, _| answers.next().unwrap_or(Ok(false))));
        let coordinator = with_tracker(
            play_settings(false, true, Vec::new()),
            new_queue(),
            lidarr.clone(),
            None,
        );

        for i in 0..3 {
            coordinator.queue_play("soulseek", "track-id", None, None, None);
            let settled = coordinator.clone();
            let lidarr = lidarr.clone();
            until(move || {
                let calls = lidarr.track_calls_for("soulseek", "track-id", false);
                // The first hand-off did not take and lets go of the track; the second took.
                match i {
                    0 => calls == 1 && settled.lidarr_plays.lock().is_empty(),
                    _ => calls == 2,
                }
            })
            .await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(
            lidarr.track_calls_for("soulseek", "track-id", false),
            2,
            "throws {throws}"
        );
    }
}

#[tokio::test]
async fn only_one_played_song_waits_and_a_skipped_one_can_be_asked_for_again() {
    let queue = new_queue();
    let coordinator = with_tracker(
        play_settings(true, false, Vec::new()),
        queue.clone(),
        Arc::new(FakeLidarr::default()),
        None,
    );
    coordinator.queue_play("soulseek", "first", None, None, None);
    coordinator.queue_play("soulseek", "second", None, None, None);
    assert_eq!(queue.waiting_plays(), 1);
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, "first");

    coordinator.queue_play("soulseek", "second", None, None, None);
    assert_eq!(next_queued(&queue).await.expect("queued").external_id, "second");
}

#[tokio::test]
async fn a_heart_goes_before_a_waiting_play_and_upgrades_one_it_joins() {
    let queue = new_queue();
    let coordinator = with_tracker(
        play_settings(true, false, Vec::new()),
        queue.clone(),
        Arc::new(FakeLidarr::default()),
        None,
    );
    coordinator.queue_play("soulseek", "played", None, None, None);
    let _ = queue.enqueue(
        "soulseek", "hearted", true, false, true, None, true, None, false, None,
    );
    let first = next_queued(&queue).await.expect("queued");
    assert_eq!(first.external_id, "played");
    queue.release(&first);
    let second = next_queued(&queue).await.expect("queued");
    assert_eq!(second.external_id, "hearted");
    queue.release(&second);

    coordinator.queue_play("soulseek", "played-joined", None, None, None);
    let _ = queue.enqueue(
        "soulseek",
        "played-joined",
        true,
        false,
        true,
        None,
        true,
        Some("felix"),
        false,
        None,
    );
    let joined = next_queued(&queue).await.expect("queued");
    assert!(joined.heart_joined());
    assert!(joined.notifies_on_failure());
    assert!(joined.requested_by().contains(&"felix".to_string()));
}

#[tokio::test]
async fn a_played_download_has_a_row_that_fails_with_it() {
    let queue = new_queue();
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = with_tracker(
        play_settings(true, false, Vec::new()),
        queue.clone(),
        Arc::new(FakeLidarr::default()),
        Some(tracker.clone()),
    );
    coordinator.queue_play("soulseek", "track-id", None, Some("ext-1"), Some("felix"));
    coordinator.queue_play("soulseek", "skipped", None, Some("ext-2"), Some("felix"));
    let rows = tracker.for_user("felix");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, AcquisitionState::Queued);

    let request = next_queued(&queue).await.expect("queued");
    queue.release(&request);
    request.completion.try_set_error(anyhow::anyhow!("no peers"));
    let watched = tracker.clone();
    until(move || watched.for_user("felix")[0].state == AcquisitionState::Failed).await;
}

#[tokio::test]
async fn a_dropped_play_never_strands_a_heart() {
    // The heart for B arrives at the worst moment: while the play for B is being dropped.
    let queue = new_queue();
    let heart: Arc<parking_lot::Mutex<Option<crate::services::common::Completion>>> = Arc::default();
    let (slot, hearted) = (heart.clone(), Arc::downgrade(&queue));
    queue.set_on_skipped_play(Arc::new(move || {
        if let Some(queue) = hearted.upgrade() {
            *slot.lock() =
                Some(queue.enqueue("soulseek", "B", true, false, true, None, true, None, false, None));
        }
    }));
    assert!(
        queue
            .try_enqueue_play("soulseek", "A", DownloadSource::YouTube, None, None)
            .is_some()
    );

    assert!(
        queue
            .try_enqueue_play("soulseek", "B", DownloadSource::YouTube, None, None)
            .is_none()
    );
    let heart = heart.lock().clone().expect("the heart was queued");

    // The play for A dispatches first; once released, the heart for B dispatches cleanly on its
    // own request rather than being stranded by the skipped play.
    let first = next_queued(&queue).await.expect("queued");
    assert_eq!(first.external_id, "A");
    queue.release(&first);

    let next = next_queued(&queue).await.expect("queued");
    assert_eq!(next.external_id, "B");
    queue.release(&next);
    next.completion.try_set_result("/music/b.flac");
    let path = tokio::time::timeout(
        Duration::from_secs(2),
        heart.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
    )
    .await
    .expect("in time")
    .expect("downloaded");
    assert_eq!(path, "/music/b.flac");
    assert!(next.is_star);
}

fn soulseek_off(
    settings: SubsonicSettings,
    queue: Arc<TrackAcquisitionQueue>,
    direct: Arc<FakeDownloads>,
) -> Arc<HeartAcquisitionCoordinator> {
    HeartAcquisitionCoordinator::new(
        store(settings),
        queue,
        direct,
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            soulseek: Some(Arc::new(crate::services::common::test_fakes::OffLink)),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn with_soulseek_off_an_album_heart_goes_straight_to_the_next_source() {
    let direct = Arc::new(FakeDownloads::albums(|source, _| {
        Ok(source == DownloadSource::YouTube)
    }));
    let settings = steps(&[
        (HeartDownloadSource::Soulseek, true),
        (HeartDownloadSource::YouTube, true),
    ]);

    soulseek_off(settings, new_queue(), direct.clone())
        .acquire_album("soulseek", "album-id", None, None)
        .await
        .expect("ran");

    assert_eq!(direct.album_sources(), [DownloadSource::YouTube]);
}

#[tokio::test]
async fn with_soulseek_off_a_soulseek_first_play_is_a_you_tube_play() {
    let queue = new_queue();
    soulseek_off(
        play_settings(
            true,
            false,
            vec![
                step(HeartDownloadSource::Soulseek, true, false),
                step(HeartDownloadSource::YouTube, true, false),
            ],
        ),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
    )
    .queue_play("soulseek", "track-id", None, None, None);

    assert_eq!(
        next_queued(&queue).await.expect("queued").source_override,
        Some(DownloadSource::YouTube)
    );
}

// ---- A hearted song whose album follows it (DownloadAlbumOnSongStar) ----------------------

/// A coordinator whose album walks go to `direct`, with a tracker and a short wait for the
/// hearted song.
fn following(
    settings: SubsonicSettings,
    queue: Arc<TrackAcquisitionQueue>,
    direct: Arc<FakeDownloads>,
    lidarr: Arc<FakeLidarr>,
    tracker: Arc<AcquisitionTracker>,
    max_wait: Duration,
) -> Arc<HeartAcquisitionCoordinator> {
    let coordinator = HeartAcquisitionCoordinator::new(
        store(settings),
        queue,
        direct,
        lidarr,
        HeartCoordinatorExtras {
            tracker: Some(tracker),
            ..Default::default()
        },
    );
    coordinator.set_landed_song_wait(LandedSongWait {
        poll: Duration::from_millis(10),
        max_wait,
    });
    coordinator
}

fn song_and_album_from_youtube() -> SubsonicSettings {
    SubsonicSettings {
        heart_download_sources: vec![step(HeartDownloadSource::YouTube, true, true)],
        ..Default::default()
    }
}

fn hearted(id: &str) -> Vec<(String, String)> {
    vec![("soulseek".to_string(), id.to_string())]
}

fn begin_row(tracker: &AcquisitionTracker, id: &str) {
    tracker.begin("soulseek", id, Some(id), Some("felix"), None, None, None);
}

#[tokio::test]
async fn a_hearted_songs_album_waits_for_the_song_to_land_and_show() {
    let queue = new_queue();
    let direct = Arc::new(FakeDownloads::default());
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = following(
        song_and_album_from_youtube(),
        queue.clone(),
        direct.clone(),
        Arc::new(FakeLidarr::default()),
        tracker.clone(),
        Duration::from_secs(30),
    );
    begin_row(&tracker, "song-id");

    coordinator.queue_tracks_then_album_for(
        &hearted("song-id"),
        "soulseek",
        "album-id",
        Some("felix"),
        Some("felix"),
        AcquisitionTarget::Shared,
    );

    // The song goes down its own chain first, and the album waits for it.
    let request = next_queued(&queue).await.expect("the song is queued");
    assert_eq!(request.external_id, "song-id");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        direct.album_calls.lock().is_empty(),
        "the album waits for the song"
    );

    // Landed, but not yet shown in the library: the album still waits.
    queue.release(&request);
    request.completion.try_set_result("/music/song.flac".to_string());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        direct.album_calls.lock().is_empty(),
        "the album waits for the library"
    );

    tracker.complete("soulseek", "song-id", Some("nd-1"));
    until(|| !direct.album_calls.lock().is_empty()).await;
    let calls = direct.album_calls.lock().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].0.as_str(), calls[0].1.as_str(), calls[0].2),
        ("soulseek", "album-id", DownloadSource::YouTube)
    );
    assert_eq!(calls[0].4, Some(vec!["felix".to_string()]));
    assert!(next_queued(&queue).await.is_none(), "the song is asked for once");
}

#[tokio::test]
async fn a_hearted_songs_album_waits_no_longer_than_the_limit() {
    let queue = new_queue();
    let direct = Arc::new(FakeDownloads::default());
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = following(
        song_and_album_from_youtube(),
        queue.clone(),
        direct.clone(),
        Arc::new(FakeLidarr::default()),
        tracker.clone(),
        Duration::from_millis(200),
    );
    begin_row(&tracker, "song-id");

    coordinator.queue_tracks_then_album_for(
        &hearted("song-id"),
        "soulseek",
        "album-id",
        None,
        None,
        AcquisitionTarget::Shared,
    );
    let request = next_queued(&queue).await.expect("the song is queued");
    queue.release(&request);
    request.completion.try_set_result("/music/song.flac".to_string());

    // The song never shows in the library, and the album goes on once the wait is up.
    until(|| !direct.album_calls.lock().is_empty()).await;
    assert!(tracker.is_running("soulseek:song-id"));
}

#[tokio::test]
async fn a_hearted_song_that_failed_still_brings_its_album() {
    let queue = new_queue();
    let direct = Arc::new(FakeDownloads::default());
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = following(
        song_and_album_from_youtube(),
        queue.clone(),
        direct.clone(),
        Arc::new(FakeLidarr::default()),
        tracker.clone(),
        Duration::from_secs(30),
    );
    begin_row(&tracker, "song-id");

    coordinator.queue_tracks_then_album_for(
        &hearted("song-id"),
        "soulseek",
        "album-id",
        None,
        None,
        AcquisitionTarget::Shared,
    );
    let request = next_queued(&queue).await.expect("the song is queued");
    queue.release(&request);
    request.completion.try_set_error(anyhow::anyhow!("no peers"));

    // Nothing landed, so nothing is waited for.
    until(|| !direct.album_calls.lock().is_empty()).await;
}

#[tokio::test]
async fn a_hearted_song_lidarr_took_on_brings_no_album_walk() {
    let queue = new_queue();
    let direct = Arc::new(FakeDownloads::default());
    let lidarr = Arc::new(FakeLidarr::default().tracks(|_, id, _| Ok(id == "song-id")));
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = following(
        SubsonicSettings {
            heart_download_sources: vec![
                step(HeartDownloadSource::Lidarr, true, false),
                step(HeartDownloadSource::YouTube, false, true),
            ],
            ..Default::default()
        },
        queue.clone(),
        direct.clone(),
        lidarr.clone(),
        tracker,
        Duration::from_secs(30),
    );

    coordinator
        .acquire_tracks_then_album(
            &hearted("song-id"),
            "soulseek",
            "album-id",
            None,
            None,
            &AcquisitionTarget::Shared,
        )
        .await;

    // Lidarr brings the whole album, so no walk goes after it as well.
    assert_eq!(lidarr.track_calls_for("soulseek", "song-id", true), 1);
    assert_eq!(lidarr.calls(), 1, "Lidarr was asked for the song only");
    assert!(direct.album_calls.lock().is_empty());
    assert!(next_queued(&queue).await.is_none());
}

/// Songs downloaded ahead: every song asked about is ready.
struct AllReady;

impl crate::services::prefetch::PrefetchedFiles for AllReady {
    fn has(&self, _: &str, _: &str) -> bool {
        true
    }

    fn take(&self, _: &str, _: &str, _: &std::path::Path) -> Option<crate::services::prefetch::Taken> {
        None
    }

    fn take_with_pass(
        &self,
        _: &str,
        _: &str,
        _: &std::path::Path,
        _: &crate::services::gate::PassSet,
    ) -> Result<Option<crate::services::prefetch::Taken>, crate::services::gate::GatedFsError> {
        Ok(None)
    }

    fn kept(
        &self,
        _: &str,
        _: &str,
        _: &std::path::Path,
        _: Option<Box<octo_core::fingerprint::VerificationResult>>,
    ) {
    }
}

#[tokio::test]
async fn a_heart_on_a_song_downloaded_ahead_is_kept_at_once_without_the_source_chain() {
    let lidarr = Arc::new(FakeLidarr::default().tracks(|_, _, _| Ok(true)));
    let queue = new_queue();
    // Lidarr first, and Soulseek out of its login: neither may hold this heart up.
    let settings = store(steps(&[
        (HeartDownloadSource::Lidarr, true),
        (HeartDownloadSource::Soulseek, true),
    ]));
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        lidarr.clone(),
        HeartCoordinatorExtras {
            soulseek: Some(Arc::new(crate::services::common::test_fakes::OfflineLink)),
            ahead: Some(Arc::new(AllReady)),
            ..Default::default()
        },
    );
    let running = coordinator.clone();
    let acquisition = tokio::spawn(async move {
        running
            .acquire_track_outcome(
                "soulseek",
                "track-id",
                None,
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });
    let request = tokio::time::timeout(Duration::from_secs(5), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("queued at once, with no wait for Soulseek")
        .expect("a request");
    assert_eq!(request.source_override, Some(DownloadSource::Soulseek));
    queue.release(&request);
    request.completion.try_set_result("/music/kept.flac");
    let outcome = acquisition.await.expect("joined").expect("ran");
    assert_eq!(outcome, TrackOutcome::Landed("/music/kept.flac".into()));
    assert!(lidarr.track_calls.lock().is_empty(), "never handed to Lidarr");
}

#[tokio::test]
async fn wanted_sees_an_album_chain_that_runs_for_its_person_with_no_claim_on_the_download_list() {
    use crate::services::manage::wanted::WantedWorld as _;
    let state = crate::app::AppState::for_tests(AppSettings::default());
    let world = crate::services::manage::wanted_live::LiveWorld::new(&state);
    assert!(
        !state
            .acquisition_tracker
            .claims_album("soulseek", "wanted-album", "sam"),
        "the download list holds no claim of the album, as after its rows were pruned"
    );
    assert!(
        !world.album_running("sam", "soulseek", "wanted-album"),
        "no chain runs yet"
    );
    let run = state
        .heart_acquisition_coordinator
        .album_run("soulseek", "wanted-album", ["Sam"]);
    assert!(
        world.album_running("sam", "soulseek", "wanted-album"),
        "a chain listed for the person runs for them"
    );
    assert!(
        !world.album_running("alex", "soulseek", "wanted-album"),
        "and for nobody else"
    );
    drop(run);
    assert!(
        !world.album_running("sam", "soulseek", "wanted-album"),
        "the chain's end ends the walk"
    );
}

/// Mornye's step in the walk, and what a play asks.
mod mornye_steps {
    use octo_core::settings::HeartDownloadSource::{Lidarr, Mornye, Soulseek, YouTube};
    use octo_core::settings::SpotiflacPlacement::{
        AfterSoulseek, BeforeSoulseek, BeforeSoulseekForAsianScripts,
    };
    use octo_core::settings::{SpotiflacHeartStep, SpotiflacPlacement, SpotiflacSettings};

    use super::*;
    use crate::services::common::test_fakes::{OffLink, OfflineLink};
    use crate::services::soulseek::ISoulseekLink;

    /// Mornye on at an address, with `placement`, a stored row when `row` is given and a stored
    /// Asian scripts flag when `asian` is.
    fn mornye(
        placement: SpotiflacPlacement,
        row: Option<(&str, bool, bool)>,
        asian: Option<bool>,
    ) -> SpotiflacSettings {
        SpotiflacSettings {
            enabled: true,
            url: "http://mornye:8010".into(),
            placement,
            heart_step: row.map(|(after, song, album)| SpotiflacHeartStep {
                after: after.into(),
                song_enabled: song,
                album_enabled: album,
            }),
            asian_scripts_first: asian,
            ..Default::default()
        }
    }

    fn listed(list: &[(HeartDownloadSource, bool, bool)]) -> SubsonicSettings {
        SubsonicSettings {
            heart_download_sources: list
                .iter()
                .map(|&(source, song, album)| step(source, song, album))
                .collect(),
            ..Default::default()
        }
    }

    fn with_mornye(
        subsonic: SubsonicSettings,
        spotiflac: SpotiflacSettings,
        link: Option<Arc<dyn ISoulseekLink>>,
    ) -> (
        Arc<HeartAcquisitionCoordinator>,
        Arc<TrackAcquisitionQueue>,
        Arc<FakeDownloads>,
    ) {
        let queue = new_queue();
        let direct = Arc::new(FakeDownloads::default());
        let coordinator = HeartAcquisitionCoordinator::new(
            Arc::new(SettingsStore::for_tests(AppSettings {
                subsonic,
                spotiflac,
                ..Default::default()
            })),
            queue.clone(),
            direct.clone(),
            Arc::new(FakeLidarr::default()),
            HeartCoordinatorExtras {
                soulseek: link,
                ..Default::default()
            },
        );
        (coordinator, queue, direct)
    }

    /// slskd is offline; Soulseek's songs and albums are on, Mornye's stored row is `row`.
    fn offline_with_row(row: (&str, bool, bool)) -> Arc<HeartAcquisitionCoordinator> {
        with_mornye(
            listed(&[
                (Soulseek, true, true),
                (YouTube, false, false),
                (Lidarr, false, false),
            ]),
            mornye(AfterSoulseek, Some(row), None),
            Some(Arc::new(OfflineLink)),
        )
        .0
    }

    // T-R4c. Fails without the change because there is no Mornye step: the song walk is YouTube
    // alone and a play asks YouTube.
    #[tokio::test]
    async fn mornye_step_on_for_songs_walks_alone_when_soulseeks_song_switch_is_off() {
        let (coordinator, _, _) = with_mornye(
            listed(&[
                (Soulseek, false, true),
                (YouTube, true, false),
                (Lidarr, false, false),
            ]),
            mornye(BeforeSoulseek, Some(("", true, false)), None),
            None,
        );

        assert_eq!(coordinator.enabled_steps(false), [Mornye, YouTube]);
        assert_eq!(coordinator.enabled_steps(true), [Soulseek]);
        assert_eq!(
            coordinator.play_source(),
            Some((DownloadSource::SoulseekThenYouTube, Some(LosslessMember::Mornye)))
        );
    }

    // T-R4c. Fails without the change because there is no Mornye step.
    #[tokio::test]
    async fn mornye_step_beside_soulseeks_plays_as_one_lossless_source() {
        let (coordinator, _, _) = with_mornye(
            listed(&[
                (Soulseek, true, true),
                (YouTube, true, false),
                (Lidarr, false, false),
            ]),
            mornye(BeforeSoulseek, Some(("", true, false)), None),
            None,
        );

        assert_eq!(coordinator.enabled_steps(false), [Mornye, Soulseek, YouTube]);
        assert_eq!(
            coordinator.play_source(),
            Some((DownloadSource::SoulseekThenYouTube, None))
        );
    }

    // T-R4c with Mornye off. Fails without the change because `play_source` answers no member.
    #[tokio::test]
    async fn mornye_step_off_leaves_the_walk_to_the_other_sources() {
        let off = |subsonic| {
            with_mornye(
                subsonic,
                SpotiflacSettings {
                    enabled: false,
                    ..mornye(BeforeSoulseek, Some(("", true, true)), None)
                },
                None,
            )
            .0
        };
        let youtube = off(listed(&[
            (Soulseek, false, true),
            (YouTube, true, false),
            (Lidarr, false, false),
        ]));
        assert_eq!(youtube.enabled_steps(false), [YouTube]);
        assert_eq!(youtube.play_source(), Some((DownloadSource::YouTube, None)));

        let soulseek = off(listed(&[
            (Soulseek, true, true),
            (YouTube, false, false),
            (Lidarr, false, false),
        ]));
        assert_eq!(soulseek.enabled_steps(false), [Soulseek]);
        assert_eq!(
            soulseek.play_source(),
            Some((DownloadSource::Soulseek, Some(LosslessMember::Soulseek)))
        );
    }

    // Fails without the change because there are no lossless members.
    #[tokio::test]
    async fn mornye_step_with_asian_scripts_first_rides_the_soulseek_step() {
        let members = |subsonic, spotiflac| {
            let (coordinator, _, _) = with_mornye(subsonic, spotiflac, None);
            let steps = coordinator.enabled_steps(false);
            (steps.clone(), coordinator.lossless_members(&steps))
        };
        let both_on = || {
            listed(&[
                (Soulseek, true, true),
                (YouTube, false, false),
                (Lidarr, false, false),
            ])
        };

        assert_eq!(
            members(
                both_on(),
                mornye(
                    BeforeSoulseekForAsianScripts,
                    Some(("Soulseek", true, true)),
                    Some(true)
                )
            ),
            (
                vec![Soulseek, Mornye],
                vec![
                    Some(LosslessMember::SoulseekAsianFirst),
                    Some(LosslessMember::MornyeNotAsian)
                ]
            )
        );
        assert_eq!(
            members(both_on(), mornye(AfterSoulseek, None, None)),
            (
                vec![Soulseek, Mornye],
                vec![Some(LosslessMember::Soulseek), Some(LosslessMember::Mornye)]
            )
        );
        assert_eq!(
            members(both_on(), mornye(BeforeSoulseek, None, None)),
            (
                vec![Mornye, Soulseek],
                vec![Some(LosslessMember::Mornye), Some(LosslessMember::Soulseek)]
            )
        );
        assert_eq!(
            members(
                listed(&[
                    (Soulseek, true, true),
                    (YouTube, true, true),
                    (Lidarr, false, false)
                ]),
                mornye(
                    BeforeSoulseekForAsianScripts,
                    Some(("YouTube", true, true)),
                    Some(true)
                ),
            ),
            (
                vec![Soulseek, YouTube, Mornye],
                vec![
                    Some(LosslessMember::SoulseekAsianFirst),
                    None,
                    Some(LosslessMember::MornyeNotAsian)
                ]
            )
        );
    }

    // T-R4d. Fails without the change because the walk's only step is Soulseek's, asking both
    // sources, and the album walk carries no member.
    #[tokio::test]
    async fn mornye_step_is_asked_while_soulseeks_link_is_off() {
        let (coordinator, queue, direct) = with_mornye(
            listed(&[
                (Soulseek, true, true),
                (YouTube, false, false),
                (Lidarr, false, false),
            ]),
            mornye(AfterSoulseek, None, None),
            Some(Arc::new(OffLink)),
        );
        assert_eq!(coordinator.enabled_steps(false), [Mornye]);
        assert_eq!(coordinator.soulseek_deadline(&[Mornye], 0, None), None);

        let running = coordinator.clone();
        let track =
            tokio::spawn(async move { running.acquire_track("soulseek", "track-id", None, None).await });
        let request = queue.dequeue(&CancellationToken::new()).await.expect("a request");
        assert_eq!(request.source_override, Some(DownloadSource::Soulseek));
        assert_eq!(request.lossless_member, Some(LosslessMember::Mornye));
        request.completion.try_set_result("/music/track.flac");
        queue.release(&request);
        track.await.expect("joined").expect("ran");

        coordinator
            .acquire_album("soulseek", "album-id", None, None)
            .await
            .expect("ran");
        assert_eq!(direct.album_sources(), [DownloadSource::Soulseek]);
        assert_eq!(*direct.album_members.lock(), [Some(LosslessMember::Mornye)]);
    }

    // Fails without the change because Mornye on skipped Soulseek's outage wait even when Mornye
    // had no step in the walk.
    #[tokio::test]
    async fn mornye_step_in_the_walk_skips_soulseeks_outage_wait_and_only_then() {
        let without = offline_with_row(("Soulseek", false, false));
        let steps = without.enabled_steps(false);
        assert_eq!(steps, [Soulseek]);
        assert!(without.soulseek_deadline(&steps, 0, None).is_some());

        let with = offline_with_row(("Soulseek", true, false));
        let steps = with.enabled_steps(false);
        assert_eq!(steps, [Soulseek, Mornye]);
        assert_eq!(with.soulseek_deadline(&steps, 0, None), None);
    }
}

#[tokio::test]
async fn storage_write_error_stops_source_loop_without_trying_youtube_or_claiming_heard_gone() {
    use crate::services::common::base_download_service::placement::{
        STORAGE_FULL_MESSAGE, StorageWriteError,
    };
    use crate::services::gate::gated_fs::OsErrno;

    let queue = new_queue();
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = HeartAcquisitionCoordinator::new(
        store(steps(&[
            (HeartDownloadSource::Soulseek, true),
            (HeartDownloadSource::YouTube, true),
        ])),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            ..Default::default()
        },
    );
    tracker.begin("soulseek", "disk-full", None, Some("alice"), None, None, None);

    let running = coordinator.clone();
    let task = tokio::spawn(async move {
        running
            .acquire_track_outcome(
                "soulseek",
                "disk-full",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });

    let first = next_queued(&queue).await.expect("first source queued");
    assert_eq!(first.source_override, Some(DownloadSource::Soulseek));
    queue.release(&first);
    first
        .completion
        .try_set_error(anyhow::Error::new(StorageWriteError {
            user_message: STORAGE_FULL_MESSAGE,
            errno: Some(OsErrno::NoSpc),
            detail: "enospc".into(),
        }));

    let outcome = task.await.expect("joined").expect("outcome");
    assert_eq!(outcome, TrackOutcome::Failed(STORAGE_FULL_MESSAGE.to_string()));
    assert!(
        next_queued(&queue).await.is_none(),
        "must not burn a second YouTube download after a fatal storage error"
    );
    let row = tracker.detail("soulseek:disk-full", Some("alice")).expect("row");
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.error.as_deref(), Some(STORAGE_FULL_MESSAGE));
    assert_ne!(row.error.as_deref(), Some(HEARD_GONE));
}

#[tokio::test]
async fn storage_write_error_in_keep_heard_reports_storage_error_instead_of_heard_gone() {
    use async_trait::async_trait;
    use octo_core::fingerprint::heart_gate::{
        ExpectedSeconds, HeardReading, HeardRecord, HeardSource, HeartGate,
    };

    use crate::services::common::base_download_service::placement::{
        STORAGE_PERMISSION_MESSAGE, StorageWriteError,
    };
    use crate::services::common::soulseek_hold_store::Holder;
    use crate::services::gate::gated_fs::OsErrno;

    struct HeardGate;

    #[async_trait]
    impl HeartGates for HeardGate {
        async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
            GateStart::Ready(HeartGate {
                user: holder.user.clone(),
                origin,
                r: None,
                heard: Some(HeardRecord {
                    heard_at: Utc::now(),
                    source: HeardSource::Video {
                        id: "HEARDVID001".into(),
                        size: Some(1024),
                        content_type: "audio/mp4".into(),
                        itag: None,
                    },
                    sample_id: None,
                    seconds: Some(180),
                    server_made: false,
                }),
                heard_seconds: Some(180),
                expected_seconds: ExpectedSeconds::None,
                legacy_heard_seconds: None,
                keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
                reading: HeardReading::OnlyHeardOrMaster,
            })
        }
    }

    let queue = new_queue();
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = HeartAcquisitionCoordinator::new(
        store(steps(&[(HeartDownloadSource::Soulseek, true)])),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            gates: Some(Arc::new(HeardGate)),
            ..Default::default()
        },
    );
    tracker.begin("soulseek", "keep-perm", None, Some("alice"), None, None, None);

    let running = coordinator.clone();
    let task = tokio::spawn(async move {
        running
            .acquire_track_outcome(
                "soulseek",
                "keep-perm",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });

    // First source fails with a normal peer miss, falling into keep_heard_unlocked.
    let first = next_queued(&queue).await.expect("first source");
    queue.release(&first);
    first.completion.try_set_error(anyhow::anyhow!("no peers"));

    // keep_heard_unlocked enqueues a keeping download which fails with StorageWriteError.
    let keep_req = next_queued(&queue).await.expect("keep_heard queued");
    queue.release(&keep_req);
    keep_req
        .completion
        .try_set_error(anyhow::Error::new(StorageWriteError {
            user_message: STORAGE_PERMISSION_MESSAGE,
            errno: Some(OsErrno::Acces),
            detail: "eacces".into(),
        }));

    let outcome = task.await.expect("joined").expect("outcome");
    assert_eq!(
        outcome,
        TrackOutcome::Failed(STORAGE_PERMISSION_MESSAGE.to_string())
    );
    let row = tracker.detail("soulseek:keep-perm", Some("alice")).expect("row");
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.error.as_deref(), Some(STORAGE_PERMISSION_MESSAGE));
    assert_ne!(row.error.as_deref(), Some(HEARD_GONE));
}

#[tokio::test]
async fn dead_disk_root_file_io_aborts_source_loop_without_trying_youtube_or_claiming_heard_gone() {
    use crate::services::common::base_download_service::placement::STORAGE_WRITE_FAILED_MESSAGE;
    use crate::services::gate::gated_fs::{OsErrno, RootFileError, Target};

    let queue = new_queue();
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let coordinator = HeartAcquisitionCoordinator::new(
        store(steps(&[
            (HeartDownloadSource::Soulseek, true),
            (HeartDownloadSource::YouTube, true),
        ])),
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            ..Default::default()
        },
    );
    tracker.begin("soulseek", "dead-disk", None, Some("alice"), None, None, None);

    let running = coordinator.clone();
    let task = tokio::spawn(async move {
        running
            .acquire_track_outcome(
                "soulseek",
                "dead-disk",
                Some("alice"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Heart,
            )
            .await
    });

    let first = next_queued(&queue).await.expect("first source queued");
    assert_eq!(first.source_override, Some(DownloadSource::Soulseek));
    queue.release(&first);
    first.completion.try_set_error(anyhow::Error::new(RootFileError {
        target: Target::MusicRoot,
        errno: OsErrno::Io,
        op: "hard_link",
        path: std::path::PathBuf::from("/music/song.flac"),
        source: std::io::Error::other("input/output error"),
    }));

    let outcome = task.await.expect("joined").expect("outcome");
    assert_eq!(
        outcome,
        TrackOutcome::Failed(STORAGE_WRITE_FAILED_MESSAGE.to_string())
    );
    assert!(
        next_queued(&queue).await.is_none(),
        "dead-disk EIO must not burn YouTube retries"
    );
    let row = tracker.detail("soulseek:dead-disk", Some("alice")).expect("row");
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.error.as_deref(), Some(STORAGE_WRITE_FAILED_MESSAGE));
    assert_ne!(row.error.as_deref(), Some(HEARD_GONE));
}
