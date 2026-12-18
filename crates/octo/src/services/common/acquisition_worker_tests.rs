//! Parallel downloads, the worker part: the worker runs several requests only once slskd has
//! proven it files each download in its own folder, and never more than the width.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use octo_core::models::download::DownloadInfo;
use octo_core::settings::{AppSettings, DownloadSource, SettingsStore, SoulseekSettings};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::test_fakes::until;
use crate::services::i_download_service::{AudioStream, DirectStreamInfo};
use crate::services::library::ReplacementHandoff;

/// A stand-in `IDownloadService` whose acquisitions wait for one release, counting how many run.
struct HeldDownloads {
    inside: AtomicI32,
    most: AtomicI32,
    started: AtomicI32,
    release: watch::Receiver<bool>,
}

#[async_trait]
impl IDownloadService for HeldDownloads {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        anyhow::bail!("not set up")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {}

    async fn execute_acquisition(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        ct: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        let mut release = self.release.clone();
        let outcome = tokio::select! {
            _ = ct.cancelled() => Err(crate::services::common::OperationCanceled.into()),
            _ = release.wait_for(|released| *released) => Ok("/music/x.flac".to_string()),
        };
        self.inside.fetch_sub(1, Ordering::SeqCst);
        outcome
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
        Ok(false)
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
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
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

struct Running {
    queue: Arc<TrackAcquisitionQueue>,
    downloads: Arc<HeldDownloads>,
    release: watch::Sender<bool>,
    stopping: CancellationToken,
    worker: tokio::task::JoinHandle<anyhow::Result<()>>,
    settings: Arc<SettingsStore>,
}

fn start_worker(width: i32) -> Running {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let (release, released) = watch::channel(false);
    let downloads = Arc::new(HeldDownloads {
        inside: AtomicI32::new(0),
        most: AtomicI32::new(0),
        started: AtomicI32::new(0),
        release: released,
    });
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            parallel_downloads: width,
            ..Default::default()
        },
        ..Default::default()
    }));
    let concurrency = Arc::new(DownloadConcurrency::new(Arc::clone(&settings)));
    concurrency.prove();
    let worker = Arc::new(AcquisitionWorker::new(
        Arc::clone(&queue),
        Arc::clone(&downloads) as Arc<dyn IDownloadService>,
        Arc::new(ExternalIdRegistry::in_memory()),
        Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
        Some(concurrency),
        Arc::clone(&settings),
    ));
    let stopping = CancellationToken::new();
    let worker = tokio::spawn(worker.run(stopping.clone()));
    Running {
        queue,
        downloads,
        release,
        stopping,
        worker,
        settings,
    }
}

async fn run(width: i32, requests: usize) {
    let running = start_worker(width);
    let done: Vec<_> = (0..requests)
        .map(|i| {
            running.queue.enqueue(
                "soulseek",
                &format!("song-{i}"),
                true,
                false,
                true,
                None,
                true,
                None,
                false,
                None,
            )
        })
        .collect();

    let downloads = Arc::clone(&running.downloads);
    until(move || downloads.started.load(Ordering::SeqCst) == width).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(running.downloads.started.load(Ordering::SeqCst), width);
    running.release.send_replace(true);
    let all = futures::future::join_all(
        done.iter()
            .map(|completion| completion.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())),
    );
    for outcome in tokio::time::timeout(Duration::from_secs(10), all)
        .await
        .expect("every request finishes")
    {
        outcome.expect("the request succeeded");
    }
    assert_eq!(running.downloads.most.load(Ordering::SeqCst), width);
    running.stopping.cancel();
    running
        .worker
        .await
        .expect("the worker ran")
        .expect("the worker stopped cleanly");
}

#[tokio::test]
async fn the_worker_runs_up_to_the_width_and_the_rest_wait() {
    run(3, 5).await;
}

#[tokio::test]
async fn at_width_one_the_worker_is_strictly_one_at_a_time() {
    run(1, 3).await;
}

/// Downloads that fail: song "kept" because Mornye's check is paused, any other plainly.
struct FailingDownloads;

#[async_trait]
impl IDownloadService for FailingDownloads {
    async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
    }

    async fn download_and_stream(
        &self,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> anyhow::Result<AudioStream> {
        anyhow::bail!("not set up")
    }

    fn download_remaining_album_tracks_in_background(&self, _: &str, _: &str, _: &str) {}

    async fn execute_acquisition(
        &self,
        _: &str,
        external_id: &str,
        _: bool,
        _: bool,
        _: Option<DownloadSource>,
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        if external_id == "kept" {
            let pause = octo_core::spotiflac::check::CheckPause {
                until_utc: chrono::Utc::now(),
                labels: vec!["Example".into()],
                holding: Vec::new(),
                url: String::new(),
            };
            return Err(
                crate::services::spotiflac::MornyeWaiting::new(pause, false, chrono::Utc::now()).into_error(),
            );
        }
        anyhow::bail!("No Soulseek FLAC found")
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
        Ok(false)
    }

    fn get_download_status(&self, _: &str) -> Option<DownloadInfo> {
        None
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
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        Ok(None)
    }
}

/// Every push sent, by its kind.
#[derive(Default)]
struct SentPushes(parking_lot::Mutex<Vec<NotificationEventType>>);

#[async_trait]
impl crate::services::notifications::INotificationSink for SentPushes {
    fn name(&self) -> &str {
        "recorded"
    }

    fn is_configured(&self) -> bool {
        true
    }

    async fn send(&self, message: &octo_core::notifications::NotificationMessage) -> anyhow::Result<()> {
        self.0.lock().push(message.r#type);
        Ok(())
    }
}

#[tokio::test]
async fn a_star_mornyes_check_kept_sends_no_failure_push_of_its_own() {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        notifications: octo_core::settings::NotificationSettings {
            notify_download_failed: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    let sent = Arc::new(SentPushes::default());
    let worker = Arc::new(AcquisitionWorker::new(
        Arc::clone(&queue),
        Arc::new(FailingDownloads) as Arc<dyn IDownloadService>,
        Arc::new(ExternalIdRegistry::in_memory()),
        Arc::new(NotificationService::new(
            vec![Arc::clone(&sent) as Arc<dyn crate::services::notifications::INotificationSink>],
            Arc::clone(&settings),
            None,
        )),
        None,
        settings,
    ));
    let stopping = CancellationToken::new();
    let running = tokio::spawn(worker.run(stopping.clone()));
    for id in ["kept", "missing"] {
        let done = queue.enqueue("soulseek", id, true, false, true, None, true, None, false, None);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            done.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
        )
        .await
        .expect("the request finishes");
        assert!(outcome.is_err());
    }
    until({
        let sent = Arc::clone(&sent);
        move || !sent.0.lock().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // One push, the plain failure's: the check has its own push, once per stretch.
    assert_eq!(*sent.0.lock(), vec![NotificationEventType::DownloadFailed]);
    stopping.cancel();
    running
        .await
        .expect("the worker ran")
        .expect("the worker stopped cleanly");
}

/// A finished download frees its heard-copy places before its waiters hear of it, so a chain that
/// queues its next step never keeps one.
#[tokio::test]
async fn a_finished_download_ends_its_rounds_before_it_completes() {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let (release, released) = watch::channel(true);
    let downloads = Arc::new(HeldDownloads {
        inside: AtomicI32::new(0),
        most: AtomicI32::new(0),
        started: AtomicI32::new(0),
        release: released,
    });
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let ended: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&ended);
    let worker = Arc::new(
        AcquisitionWorker::new(
            Arc::clone(&queue),
            downloads as Arc<dyn IDownloadService>,
            Arc::new(ExternalIdRegistry::in_memory()),
            Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
            None,
            settings,
        )
        .with_end_rounds(Arc::new(move |key: &str| seen.lock().push(key.to_string()))),
    );
    let stopping = CancellationToken::new();
    let running = tokio::spawn(worker.run(stopping.clone()));
    let completion = queue.enqueue(
        "soulseek", "song-1", true, false, true, None, true, None, false, None,
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        completion.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
    )
    .await
    .expect("the request finishes");
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(*ended.lock(), ["soulseek:song-1"]);
    drop(release);
    stopping.cancel();
    running.await.expect("the worker ran").expect("it stopped");
}

/// A failed download's push names who asked only while Show who asked is on.
#[tokio::test]
async fn a_failed_downloads_push_names_who_asked_only_while_show_who_asked_is_on() {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    let worker = AcquisitionWorker::new(
        Arc::clone(&queue),
        Arc::new(FailingDownloads) as Arc<dyn IDownloadService>,
        Arc::new(ExternalIdRegistry::in_memory()),
        Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
        None,
        Arc::clone(&settings),
    );
    let _ = queue.enqueue(
        "soulseek",
        "song-1",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    let request = queue.dequeue(&CancellationToken::new()).await.expect("a request");
    let failure = anyhow::anyhow!("no copy found");

    let named = worker.failed_event(&request, &failure).expect("a push");
    assert_eq!(named.requested_by, Some(vec!["alice".to_string()]));

    let mut off = AppSettings::default();
    off.subsonic.record_requested_by = false;
    settings.set(off);
    let unnamed = worker.failed_event(&request, &failure).expect("a push");
    assert_eq!(unnamed.requested_by, None);
}

#[tokio::test]
async fn the_worker_takes_nothing_while_saves_are_off_and_runs_both_after() {
    use crate::services::outside_music::{counted, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let running = start_worker(1);
    set_outside_music(&running.settings, OutsideMusic::StreamOnly);
    running.release.send_replace(true);
    let queued: Vec<_> = ["song-0", "song-1"]
        .iter()
        .map(|id| {
            running
                .queue
                .enqueue("soulseek", id, true, false, true, None, true, None, false, None)
        })
        .collect();

    until(|| counted::waited() == 1).await;
    assert_eq!(running.downloads.started.load(Ordering::SeqCst), 0);
    assert!(
        running.queue.is_in_flight("soulseek", "song-0"),
        "still queued, row honest"
    );

    set_outside_music(&running.settings, OutsideMusic::StreamAndSave);
    for completion in &queued {
        tokio::time::timeout(
            Duration::from_secs(10),
            completion.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
        )
        .await
        .expect("in time")
        .expect("the request succeeded");
    }
    assert_eq!(running.downloads.started.load(Ordering::SeqCst), 2);
    running.stopping.cancel();
}

#[tokio::test]
async fn cancelling_an_active_acquisition_aborts_its_worker_and_releases_the_slot() {
    let running = start_worker(1);
    let first = running.queue.enqueue(
        "soulseek",
        "stuck-1",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    let second = running.queue.enqueue(
        "soulseek",
        "next-2",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );

    // Wait until the first request is actively running inside the worker.
    until(|| running.downloads.inside.load(Ordering::SeqCst) == 1).await;

    // Cancel the running song; its cancellation token aborts the active execution and frees the slot.
    let detached = running.queue.cancel_song("soulseek", "stuck-1");
    drop(detached);

    let first_err = tokio::time::timeout(
        Duration::from_secs(5),
        first.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
    )
    .await
    .expect("cancelled waiter settles promptly")
    .expect_err("cancelled request resolves with QueueCancelled");
    assert!(
        first_err
            .downcast_ref::<crate::services::common::QueueCancelled>()
            .is_some(),
        "got {first_err:?}"
    );
    assert!(!running.queue.is_in_flight("soulseek", "stuck-1"));

    // The next queued song now enters the freed slot and succeeds once released.
    until(|| running.downloads.started.load(Ordering::SeqCst) == 2).await;
    running.release.send_replace(true);
    let second_ok = tokio::time::timeout(
        Duration::from_secs(5),
        second.wait_unlocked(crate::services::gate::test_kit::leaked_unlocked()),
    )
    .await
    .expect("second completes")
    .expect("second succeeds");
    assert_eq!(second_ok, "/music/x.flac");
    running.stopping.cancel();
}
