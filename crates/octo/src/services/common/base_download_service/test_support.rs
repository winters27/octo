//! What the download base's tests share: one test backend whose transfer lands whatever file
//! the test says, and a builder for the service around it.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{AppSettings, DownloadSource, SettingsStore};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::{BaseDownloadService, DownloadBackend, DownloadCore, DownloadServices, TrackDownload};
use crate::services::common::MusicFolder;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::local::{DownloadHistoryService, ILocalLibraryService};
use crate::services::notifications::NotificationService;
use crate::services::subsonic::NavidromeIdentityService;

/// How the test catalog's album ids start; the rest is the album's own id.
pub(crate) const TEST_ALBUM: &str = "test-album:";

/// What the transfer does with the song: correct it the way a backend would, and say where the
/// file landed.
pub(crate) type Landing = Arc<dyn Fn(&mut Song, &str) -> String + Send + Sync>;

/// The provider "test": the transfer is stubbed out, so placement and tagging can be driven
/// against real files in a temp folder.
#[derive(Default)]
pub(crate) struct TestBackend {
    pub landing: Mutex<Option<Landing>>,
    pub transfers: AtomicUsize,
    /// What the download's own gates say of a file that landed for someone else while it waited:
    /// None judges nothing, else each gate accepts it (true) or refuses it (false).
    pub landed_verdict: Mutex<Option<bool>>,
    /// The files of the song the download's gates judged that way.
    pub judged: Mutex<Vec<String>>,
    /// The catalog album ids every song was listed from, whatever its album's name.
    pub listed_albums: Mutex<Vec<String>>,
    /// While set, the next transfer is held: see [`TransferHold`].
    pub hold: Mutex<Option<TransferHold>>,
    /// While set, every transfer answers that its file waits in the hold path, with this.
    pub answers_held: Mutex<Option<crate::services::common::AcquisitionHeld>>,
    pub prepared_for: Mutex<Vec<Vec<String>>>,
    /// A file offered for a song as a Lidarr import: the song's external id and the file's path.
    pub offered: Mutex<Option<(String, String)>>,
}

/// One transfer held by the test: it says so on `reached`, then waits for a permit of `go`, or
/// for its token, which ends it canceled. The transfers after it land at once.
pub(crate) struct TransferHold {
    pub reached: tokio::sync::mpsc::UnboundedSender<()>,
    pub go: Arc<tokio::sync::Semaphore>,
}

/// What a test keeps of a held transfer: word that it was reached, and the gate that lets it go.
pub(crate) struct HeldTransfer {
    pub reached: tokio::sync::mpsc::UnboundedReceiver<()>,
    pub go: Arc<tokio::sync::Semaphore>,
}

impl HeldTransfer {
    /// Waits until the held transfer runs.
    pub async fn reached(&mut self) {
        self.reached.recv().await.expect("the transfer runs");
    }

    /// Lets the held transfer go on.
    pub fn go(&self) {
        self.go.add_permits(1);
    }
}

impl TestBackend {
    pub fn land(&self, landing: impl Fn(&mut Song, &str) -> String + Send + Sync + 'static) {
        *self.landing.lock() = Some(Arc::new(landing));
    }

    /// Holds the next transfer until the test lets it go.
    pub fn hold_next(&self) -> HeldTransfer {
        let (tell, reached) = tokio::sync::mpsc::unbounded_channel();
        let go = Arc::new(tokio::sync::Semaphore::new(0));
        *self.hold.lock() = Some(TransferHold {
            reached: tell,
            go: Arc::clone(&go),
        });
        HeldTransfer { reached, go }
    }

    pub fn transfers(&self) -> usize {
        self.transfers.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DownloadBackend for TestBackend {
    fn provider_name(&self) -> &str {
        "test"
    }

    async fn is_available(&self, _: &BaseDownloadService) -> bool {
        true
    }

    async fn download_track(
        &self,
        _: &BaseDownloadService,
        download: &mut TrackDownload,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        let hold = self.hold.lock().take();
        if let Some(hold) = hold {
            let _ = hold.reached.send(());
            tokio::select! {
                _ = cancellation_token.cancelled() => return Err(super::OperationCanceled.into()),
                go = hold.go.acquire() => go.expect("never closed").forget(),
            }
        }
        let held = self.answers_held.lock().clone();
        if let Some(held) = held {
            return Err(held.into());
        }
        let landing = self.landing.lock().clone();
        match landing {
            Some(landing) => Ok(landing(&mut download.song, &download.track_id)),
            None => anyhow::bail!("Specified method is not supported."),
        }
    }

    async fn prepare_album(
        &self,
        _base: &BaseDownloadService,
        _album: &Album,
        tracks: &[Song],
        _source: Option<DownloadSource>,
        _cancellation_token: &CancellationToken,
    ) -> Vec<String> {
        self.prepared_for
            .lock()
            .push(tracks.iter().map(|track| track.title.clone()).collect());
        Vec::new()
    }

    /// An album id the test catalog gives as `test-album:<id>`.
    fn extract_external_id_from_album_id(&self, album_id: &str) -> Option<String> {
        album_id.strip_prefix(TEST_ALBUM).map(str::to_string)
    }

    fn listed_album_ids(&self, _external_id: &str, _album: &str) -> Vec<String> {
        self.listed_albums.lock().clone()
    }

    fn offered_import(&self, external_id: &str) -> Option<String> {
        self.offered
            .lock()
            .as_ref()
            .filter(|(id, _)| id == external_id)
            .map(|(_, path)| path.clone())
    }

    async fn judge_landed(
        &self,
        _: &BaseDownloadService,
        download: &mut TrackDownload,
        path: &str,
    ) -> Option<bool> {
        let passes = (*self.landed_verdict.lock())?;
        self.judged.lock().push(path.to_string());
        for gate in &download.gates {
            let outcome = if passes {
                crate::services::common::GateOutcome::Accepted
            } else {
                crate::services::common::GateOutcome::NotAccepted("another version".into())
            };
            download.ledger.record(&gate.user, gate.origin, outcome);
        }
        Some(passes)
    }
}

/// One service under test and what the tests read back.
pub(crate) struct Harness {
    pub service: Arc<BaseDownloadService>,
    pub backend: Arc<TestBackend>,
    pub history: Arc<DownloadHistoryService>,
}

/// Runs `service.download_song_internal` with a fresh root and point-1 pass for unit tests that
/// exercise `DownloadOptions` directly.
pub(crate) async fn run_download_internal(
    service: &BaseDownloadService,
    provider: &str,
    id: &str,
    options: super::DownloadOptions,
    cancellation_token: &tokio_util::sync::CancellationToken,
) -> anyhow::Result<String> {
    let targets = service.targets_for(&options);
    let cancel = crate::services::gate::GateCancel::none().with_run(cancellation_token.clone());
    service
        .gate_parts()
        .gate
        .run_root(|mut unlocked| async move {
            let point_one = match service
                .gate_parts()
                .gate
                .point_one(&mut unlocked, targets, &cancel)
                .await
            {
                crate::services::gate::PointOneOutcome::Pass(pass) => pass,
                crate::services::gate::PointOneOutcome::Closed(wait) => {
                    return Err(super::DownloadGateClosed::from_wait(
                        wait,
                        format!("ext-{provider}-{id}"),
                        options.owner.unwrap_or_else(|| service.next_outside_owner()),
                        false,
                        None,
                    )
                    .into());
                }
                crate::services::gate::PointOneOutcome::Cancelled => {
                    return Err(crate::services::gate::GateCancelled::new().into());
                }
                crate::services::gate::PointOneOutcome::TakenBack => {
                    return Err(crate::services::common::QueueTakenBack.into());
                }
            };
            service
                .download_song_internal(
                    &mut unlocked,
                    point_one,
                    provider,
                    id,
                    options,
                    cancellation_token,
                )
                .await
        })
        .await
}

/// The service over `root`, its music folder, with these settings (auto-detect off) and these
/// services. A library or catalog left out knows nothing.
pub(crate) fn build(
    root: &Path,
    mut settings: AppSettings,
    library: Option<Arc<dyn ILocalLibraryService>>,
    metadata: Option<Arc<dyn IMusicMetadataService>>,
    mut services: DownloadServices,
) -> Harness {
    settings.subsonic.auto_detect_download_path = false;
    let settings = Arc::new(SettingsStore::for_tests(settings));
    settings.set_raw("Library:DownloadPath", Some(&root.to_string_lossy()));
    let history = Arc::new(DownloadHistoryService::new(root.join("history.json")));
    let backend = Arc::new(TestBackend::default());
    let navidrome_identity = NavidromeIdentityService::new(Arc::clone(&settings), reqwest::Client::new());
    services
        .music_folder
        .get_or_insert_with(|| MusicFolder::with_identity(&settings, navidrome_identity.clone()));
    let core = DownloadCore {
        settings: Arc::clone(&settings),
        local_library: library.unwrap_or_else(|| Arc::new(FakeLocalLibrary::default())),
        metadata: metadata.unwrap_or_else(|| Arc::new(FakeMetadata::default())),
        navidrome_identity,
        history: Arc::clone(&history),
        notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
    };
    let service = BaseDownloadService::new(core, services, Arc::clone(&backend) as Arc<dyn DownloadBackend>);
    Harness {
        service,
        backend,
        history,
    }
}

/// A catalog that knows these songs by id under the provider "test".
pub(crate) fn catalog(songs: Vec<(&str, Song)>) -> Arc<FakeMetadata> {
    let metadata = FakeMetadata::default();
    for (id, song) in songs {
        metadata
            .songs
            .lock()
            .insert(("test".to_string(), id.to_string()), song);
    }
    Arc::new(metadata)
}
