use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use octo_core::models::domain::Song;
use octo_core::notifications::{NotificationEventType, NotificationMessage};
use octo_core::settings::{
    AppSettings, DownloadSource, NotificationSettings, SettingsStore, SoulseekSettings, SubsonicSettings,
};
use octo_core::soulseek::SoulseekRouting;
use octo_media::audio::AudioFingerprinter;
use parking_lot::Mutex;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::common::QueueTakenBack;
use crate::services::common::base_download_service::{
    BaseDownloadService, DownloadBackend, DownloadCore, DownloadGateClosed, DownloadOptions,
    DownloadServices, TrackDownload,
};
use crate::services::common::music_folder::MusicFolder;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::fingerprint::{
    AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter, DownloadVerificationService,
};
use crate::services::gate::check::{GateCancel, GateOptions, PlacementGate, PointOneOutcome, TargetChecker};
use crate::services::gate::gated_fs::{
    FileOps, FileStat, GatedFsError, OpError, OpPath, OsErrno, PassSet, RealFileOps, Target,
};
use crate::services::gate::locks::Locks;
use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
use crate::services::gate::{GateCancelled, GateParts, RootSpawner};
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::local::DownloadHistoryService;
use crate::services::local::i_local_library_service::ILocalLibraryService;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::notifications::{INotificationSink, NotificationService};
use crate::services::soulseek::soulseek_client::{SoulseekClient, Timings};
use crate::services::soulseek::soulseek_download_service::spotiflac_download::sweep_spotiflac_folders_with_pass;
use crate::services::soulseek::soulseek_download_service::{
    INCOMING_FOLDER_NAME, SoulseekDownloadParts, SoulseekDownloadService, clean_album_job_folders_in,
    combine, sweep_incoming_with_pass, sweep_job_folders_in_with_pass,
};
use crate::services::soulseek::{ExternalIdRegistry, RejectedPeerRegistry};
use crate::services::spotiflac::SPOTIFLAC_FOLDER;
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::you_tube::YouTubeResolver;

fn op_path_contains(path: OpPath<'_>, needle: &str) -> bool {
    let text = match path {
        OpPath::Rooted { rel, .. } => rel.to_string_lossy().replace('\\', "/"),
        OpPath::Unrooted(p) => p.to_string_lossy().replace('\\', "/"),
    };
    text.contains(needle)
}

fn op_path_ends_with(path: OpPath<'_>, tail: &str) -> bool {
    let text = match path {
        OpPath::Rooted { rel, .. } => rel.to_string_lossy().replace('\\', "/"),
        OpPath::Unrooted(p) => p.to_string_lossy().replace('\\', "/"),
    };
    text.trim_end_matches('/').ends_with(tail)
}

#[derive(Clone, Copy)]
enum FaultOp {
    Rmdir,
    Unlink,
    RemoveDirAll,
    ReadDir,
}

struct SweepFaultOps {
    fault_needle: String,
    fault_op: FaultOp,
    fault_errno: OsErrno,
    fault_hits: AtomicUsize,
    age_under: String,
    on_fault: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SweepFaultOps {
    fn new(fault_needle: &str, fault_op: FaultOp, fault_errno: OsErrno, age_under: &str) -> Arc<Self> {
        Arc::new(Self {
            fault_needle: fault_needle.to_string(),
            fault_op,
            fault_errno,
            fault_hits: AtomicUsize::new(0),
            age_under: age_under.to_string(),
            on_fault: None,
        })
    }

    fn with_on_fault(
        fault_needle: &str,
        fault_op: FaultOp,
        fault_errno: OsErrno,
        age_under: &str,
        on_fault: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            fault_needle: fault_needle.to_string(),
            fault_op,
            fault_errno,
            fault_hits: AtomicUsize::new(0),
            age_under: age_under.to_string(),
            on_fault: Some(on_fault),
        })
    }

    fn maybe_fault(&self, op: FaultOp, path: OpPath<'_>) -> Result<(), OpError> {
        let matches_op = matches!(
            (self.fault_op, op),
            (FaultOp::Rmdir, FaultOp::Rmdir)
                | (FaultOp::Unlink, FaultOp::Unlink)
                | (FaultOp::RemoveDirAll, FaultOp::RemoveDirAll)
                | (FaultOp::ReadDir, FaultOp::ReadDir)
        );
        if matches_op
            && (op_path_contains(path, &self.fault_needle) || op_path_ends_with(path, &self.fault_needle))
        {
            self.fault_hits.fetch_add(1, Ordering::SeqCst);
            if let Some(cb) = &self.on_fault {
                cb();
            }
            return Err(OpError::from_errno(self.fault_errno));
        }
        Ok(())
    }
}

impl FileOps for SweepFaultOps {
    fn stat_at(&self, path: OpPath<'_>) -> Result<FileStat, OpError> {
        let mut stat = RealFileOps.stat_at(path)?;
        if op_path_contains(path, &self.age_under) {
            // Make test staging entries appear older than 24h without platform-specific utimens.
            stat.mtime_ns = 1_000_000_000;
        }
        Ok(stat)
    }

    fn read_dir_at(
        &self,
        path: OpPath<'_>,
    ) -> Result<Vec<crate::services::gate::gated_fs::DirEntryInfo>, OpError> {
        self.maybe_fault(FaultOp::ReadDir, path)?;
        RealFileOps.read_dir_at(path)
    }

    fn rmdir_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.maybe_fault(FaultOp::Rmdir, path)?;
        RealFileOps.rmdir_at(path)
    }

    fn unlink_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.maybe_fault(FaultOp::Unlink, path)?;
        RealFileOps.unlink_at(path)
    }

    fn remove_dir_all_at(&self, path: OpPath<'_>) -> Result<(), OpError> {
        self.maybe_fault(FaultOp::RemoveDirAll, path)?;
        RealFileOps.remove_dir_all_at(path)
    }
}

#[test]
fn sweep_job_folders_eio_backs_off_returns_stale_once_then_skips_and_sweeps_siblings() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let slskd = root.join(INCOMING_FOLDER_NAME).join("slskd");
    let stubborn = slskd.join("f5211fb24d8149d3ba38a89b0a327381");
    let clean = slskd.join("clean-stale-job");
    std::fs::create_dir_all(&stubborn).expect("stubborn");
    std::fs::create_dir_all(&clean).expect("clean");

    let ops = SweepFaultOps::new(
        "f5211fb24d8149d3ba38a89b0a327381",
        FaultOp::Rmdir,
        OsErrno::Io,
        ".octo-incoming/slskd/",
    );
    let backoff = SweepBackoff::new();
    let root_str = root.to_string_lossy().into_owned();

    let epoch = Arc::new(AtomicU64::new(1));
    let passes = PassSet::music_root_for_tests(&root, Arc::clone(&epoch), ops.clone());
    let first = sweep_job_folders_in_with_pass(Some(&passes), &root_str, &backoff);
    assert!(
        matches!(first, Err(GatedFsError::Stale(Target::MusicRoot))),
        "per-entry EIO must convert to Stale(MusicRoot) for point_one re-check, got {first:?}"
    );
    assert!(
        epoch.load(Ordering::Acquire) > 1,
        "gated_fs still advances lease_epoch on EIO"
    );
    assert!(backoff.is_backed_off(&stubborn.to_string_lossy()));
    assert_eq!(ops.fault_hits.load(Ordering::SeqCst), 1);

    // Retry with a fresh pass after point_one confirms the mount is healthy.
    let fresh_epoch = Arc::new(AtomicU64::new(2));
    let fresh_passes = PassSet::music_root_for_tests(&root, Arc::clone(&fresh_epoch), ops.clone());
    sweep_job_folders_in_with_pass(Some(&fresh_passes), &root_str, &backoff)
        .expect("retry skips backed-off stubborn folder and succeeds");
    assert_eq!(
        ops.fault_hits.load(Ordering::SeqCst),
        1,
        "stubborn folder must not be retried while backed off"
    );
    assert_eq!(
        fresh_epoch.load(Ordering::Acquire),
        2,
        "fresh pass epoch must not bump again"
    );
    assert!(stubborn.exists(), "stubborn folder left in place");
    assert!(!clean.exists(), "sibling clean stale folder was removed");
}

#[test]
fn sweep_incoming_eio_on_stale_file_backs_off_returns_stale_once_then_sweeps_siblings() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let incoming = root.join(INCOMING_FOLDER_NAME);
    std::fs::create_dir_all(&incoming).expect("incoming");
    let stubborn = incoming.join("stubborn.m4a");
    let clean = incoming.join("clean.m4a");
    std::fs::write(&stubborn, b"a").expect("stubborn file");
    std::fs::write(&clean, b"b").expect("clean file");

    let ops = SweepFaultOps::new("stubborn.m4a", FaultOp::Unlink, OsErrno::Io, ".octo-incoming/");
    let backoff = SweepBackoff::new();
    let incoming_str = incoming.to_string_lossy().into_owned();

    let epoch = Arc::new(AtomicU64::new(1));
    let passes = PassSet::music_root_for_tests(&root, Arc::clone(&epoch), ops.clone());
    let first = sweep_incoming_with_pass(Some(&passes), &incoming_str, &backoff);
    assert!(
        matches!(first, Err(GatedFsError::Stale(Target::MusicRoot))),
        "got {first:?}"
    );
    assert!(backoff.is_backed_off(&stubborn.to_string_lossy()));

    let fresh_passes = PassSet::music_root_for_tests(&root, Arc::new(AtomicU64::new(2)), ops.clone());
    sweep_incoming_with_pass(Some(&fresh_passes), &incoming_str, &backoff)
        .expect("retry skips stubborn file and sweeps clean sibling");
    assert_eq!(ops.fault_hits.load(Ordering::SeqCst), 1);
    assert!(stubborn.exists());
    assert!(!clean.exists());
}

#[test]
fn sweep_spotiflac_folders_eio_backs_off_returns_stale_once_then_sweeps_siblings() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let mornye = root.join(SPOTIFLAC_FOLDER);
    let stubborn = mornye.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let clean = mornye.join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    std::fs::create_dir_all(&stubborn).expect("stubborn");
    std::fs::create_dir_all(&clean).expect("clean");

    let ops = SweepFaultOps::new(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        FaultOp::RemoveDirAll,
        OsErrno::Io,
        ".octo-incoming/spotiflac/",
    );
    let backoff = SweepBackoff::new();
    let root_str = root.to_string_lossy().into_owned();

    let epoch = Arc::new(AtomicU64::new(1));
    let passes = PassSet::music_root_for_tests(&root, Arc::clone(&epoch), ops.clone());
    let first = sweep_spotiflac_folders_with_pass(Some(&passes), &root_str, &backoff);
    assert!(
        matches!(first, Err(GatedFsError::Stale(Target::MusicRoot))),
        "got {first:?}"
    );
    assert!(backoff.is_backed_off(&stubborn.to_string_lossy()));

    let fresh_passes = PassSet::music_root_for_tests(&root, Arc::new(AtomicU64::new(2)), ops.clone());
    sweep_spotiflac_folders_with_pass(Some(&fresh_passes), &root_str, &backoff)
        .expect("retry skips stubborn Mornye folder and removes sibling");
    assert_eq!(ops.fault_hits.load(Ordering::SeqCst), 1);
    assert!(stubborn.exists());
    assert!(!clean.exists());
}

#[test]
fn non_lost_disk_error_backs_off_and_still_sweeps_siblings_in_same_pass() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let slskd = root.join(INCOMING_FOLDER_NAME).join("slskd");
    let denied = slskd.join("a-denied-job");
    let clean = slskd.join("z-clean-job");
    std::fs::create_dir_all(&denied).expect("denied");
    std::fs::create_dir_all(&clean).expect("clean");

    let ops = SweepFaultOps::new(
        "a-denied-job",
        FaultOp::Rmdir,
        OsErrno::NotEmpty,
        ".octo-incoming/slskd/",
    );
    let backoff = SweepBackoff::new();
    let root_str = root.to_string_lossy().into_owned();

    let epoch = Arc::new(AtomicU64::new(1));
    let passes = PassSet::music_root_for_tests(&root, Arc::clone(&epoch), ops.clone());
    sweep_job_folders_in_with_pass(Some(&passes), &root_str, &backoff)
        .expect("ordinary non-gate error must continue sweeping siblings in the same pass");
    assert_eq!(
        epoch.load(Ordering::Acquire),
        1,
        "non-lost-disk error must not bump lease_epoch"
    );
    assert!(backoff.is_backed_off(&denied.to_string_lossy()));
    assert!(denied.exists());
    assert!(!clean.exists(), "sibling folder removed in the same pass");
}

#[test]
fn parent_root_eio_still_propagates_root_file_error_for_true_lost_disk() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let slskd = root.join(INCOMING_FOLDER_NAME).join("slskd");
    std::fs::create_dir_all(&slskd).expect("slskd");

    let ops = SweepFaultOps::new(
        ".octo-incoming/slskd",
        FaultOp::ReadDir,
        OsErrno::Io,
        ".octo-incoming/slskd/",
    );
    let backoff = SweepBackoff::new();
    let root_str = root.to_string_lossy().into_owned();
    let passes = PassSet::music_root_for_tests(&root, Arc::new(AtomicU64::new(1)), ops);

    let err = sweep_job_folders_in_with_pass(Some(&passes), &root_str, &backoff)
        .expect_err("parent root EIO must still surface RootFileError");
    assert!(
        err.as_root_file()
            .is_some_and(crate::services::gate::RootFileError::is_lost_disk),
        "expected lost-disk RootFileError on parent dir, got {err:?}"
    );
    assert_eq!(backoff.len(), 0, "parent root failure must not be backed off");
}

#[test]
fn sweep_backoff_normalizes_separators_repeated_slashes_and_trailing_slashes() {
    let backoff = SweepBackoff::new();
    backoff.record_for_parent(
        r"C:\music\/.octo-incoming//slskd\",
        r"C:\music\/.octo-incoming//slskd\job-1/",
    );
    assert!(backoff.is_backed_off("C:/music/.octo-incoming/slskd/job-1"));
    assert!(backoff.is_backed_off(r"C:\music\.octo-incoming\slskd\job-1"));
    assert!(backoff.is_backed_off("C:/music//.octo-incoming///slskd/job-1///"));
    assert_eq!(
        SweepBackoff::normalize_key("/music//.octo-incoming/slskd/job-1/"),
        SweepBackoff::normalize_key("/music/.octo-incoming/slskd/job-1")
    );
}

#[test]
fn sweep_backoff_ttl_expiry_and_bounded_cap_eviction() {
    let clock = Arc::new(Mutex::new(Instant::now()));
    let clock_fn = {
        let c = Arc::clone(&clock);
        Arc::new(move || *c.lock())
    };
    let backoff = SweepBackoff::with_config(Duration::from_secs(3600), 3, 16, clock_fn);
    let parent = "/music/.octo-incoming/slskd";

    assert!(backoff.record_for_parent(parent, "/music/.octo-incoming/slskd/a"));
    *clock.lock() += Duration::from_secs(10);
    assert!(backoff.record_for_parent(parent, "/music/.octo-incoming/slskd/b"));
    *clock.lock() += Duration::from_secs(10);
    assert!(backoff.record_for_parent(parent, "/music/.octo-incoming/slskd/c"));
    assert_eq!(backoff.len(), 3);
    assert!(backoff.is_backed_off("/music/.octo-incoming/slskd/a/"));
    assert!(!backoff.is_parent_backed_off(parent));

    // Exceeding cap evicts oldest entry (`a`) and pauses the parent to prevent retry livelock.
    *clock.lock() += Duration::from_secs(10);
    assert!(backoff.record_for_parent(parent, "/music/.octo-incoming/slskd/d"));
    assert_eq!(backoff.len(), 3);
    assert!(!backoff.is_backed_off("/music/.octo-incoming/slskd/a"));
    assert!(backoff.is_backed_off("/music/.octo-incoming/slskd/b"));
    assert!(backoff.is_backed_off("/music/.octo-incoming/slskd/c"));
    assert!(backoff.is_backed_off("/music/.octo-incoming/slskd/d"));
    assert!(backoff.is_parent_backed_off(parent));

    // Advancing past TTL expires both entries and the parent pause so cleanup retries after 1 hour.
    *clock.lock() += Duration::from_secs(3600);
    assert!(!backoff.is_backed_off("/music/.octo-incoming/slskd/b"));
    assert!(!backoff.is_backed_off("/music/.octo-incoming/slskd/d"));
    assert!(!backoff.is_parent_backed_off(parent));
    assert_eq!(backoff.len(), 1, "expired entries are removed on lookup");
}

#[tokio::test]
async fn clean_album_job_folders_backs_off_eio_folder_and_exits_cleanly_on_lost_mount() {
    // Part 1: healthy mount removes clean sibling and backs off stubborn EIO folder.
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let slskd = music.path().join(INCOMING_FOLDER_NAME).join("slskd");
    let stubborn = slskd.join("stubborn-album");
    let clean = slskd.join("clean-album");
    std::fs::create_dir_all(&stubborn).expect("stubborn");
    std::fs::create_dir_all(&clean).expect("clean");

    let ops = SweepFaultOps::new(
        "stubborn-album",
        FaultOp::Rmdir,
        OsErrno::Io,
        ".octo-incoming/slskd/",
    );
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    settings.set_raw("Library:DownloadPath", Some(&music.path().to_string_lossy()));
    let music_folder = MusicFolder::new(&settings);
    let locks = Locks::new();
    let app_token = CancellationToken::new();
    let spawner = RootSpawner::new(locks.clone(), app_token.clone());
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    let gate = PlacementGate::with_options(
        settings,
        music_folder,
        locks,
        spawner,
        app_token,
        GateOptions {
            checker: Some(checker),
            sleeper: None,
            file_ops: Some(ops.clone()),
            handle_tracker: None,
            violations: None,
        },
    );
    let backoff = Arc::new(SweepBackoff::new());
    let job_root = combine(&music.path().to_string_lossy(), INCOMING_FOLDER_NAME);
    clean_album_job_folders_in(
        &gate,
        vec!["slskd/stubborn-album".into(), "slskd/clean-album".into()],
        vec![job_root],
        &backoff,
    )
    .await;

    assert_eq!(
        ops.fault_hits.load(Ordering::SeqCst),
        1,
        "outer_loop retries once with fresh pass and never hammers stubborn EIO folder"
    );
    assert!(backoff.is_backed_off(&stubborn.to_string_lossy()));
    assert!(stubborn.exists());
    assert!(!clean.exists(), "sibling album job folder was cleaned");

    // Part 2: truly lost mount exits via LoopOutcome::GateClosed without touching sibling folders.
    let music2 = tempfile::tempdir().expect("music2");
    let pool2 = tempfile::tempdir().expect("pool2");
    let slskd2 = music2.path().join(INCOMING_FOLDER_NAME).join("slskd");
    let stubborn2 = slskd2.join("stubborn-album");
    let clean2 = slskd2.join("clean-album");
    std::fs::create_dir_all(&stubborn2).expect("stubborn2");
    std::fs::create_dir_all(&clean2).expect("clean2");

    let checker2 = Arc::new(ScriptedChecker::new(
        music2.path().to_path_buf(),
        pool2.path().to_path_buf(),
    ));
    let checker2_cb = Arc::clone(&checker2);
    let ops2 = SweepFaultOps::with_on_fault(
        "stubborn-album",
        FaultOp::Rmdir,
        OsErrno::Io,
        ".octo-incoming/slskd/",
        Arc::new(move || {
            checker2_cb.set_wait(Target::MusicRoot, "Music folder went offline", false);
        }),
    );
    let settings2 = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    settings2.set_raw("Library:DownloadPath", Some(&music2.path().to_string_lossy()));
    let music_folder2 = MusicFolder::new(&settings2);
    let locks2 = Locks::new();
    let app_token2 = CancellationToken::new();
    let spawner2 = RootSpawner::new(locks2.clone(), app_token2.clone());
    let gate2 = PlacementGate::with_options(
        settings2,
        music_folder2,
        locks2,
        spawner2,
        app_token2,
        GateOptions {
            checker: Some(Arc::clone(&checker2) as Arc<dyn TargetChecker>),
            sleeper: None,
            file_ops: Some(ops2.clone()),
            handle_tracker: None,
            violations: None,
        },
    );
    let backoff2 = Arc::new(SweepBackoff::new());
    let job_root2 = combine(&music2.path().to_string_lossy(), INCOMING_FOLDER_NAME);
    clean_album_job_folders_in(
        &gate2,
        vec!["slskd/stubborn-album".into(), "slskd/clean-album".into()],
        vec![job_root2],
        &backoff2,
    )
    .await;
    assert_eq!(ops2.fault_hits.load(Ordering::SeqCst), 1);
    assert!(
        clean2.exists(),
        "sibling folder must not be touched once point_one sees the mount is closed"
    );
}

struct SweepProbeBackend {
    backoff: Arc<SweepBackoff>,
    attempts: AtomicUsize,
}

#[async_trait]
impl DownloadBackend for SweepProbeBackend {
    fn provider_name(&self) -> &str {
        "soulseek"
    }

    async fn is_available(&self, _base: &BaseDownloadService) -> bool {
        true
    }

    async fn download_track(
        &self,
        base: &BaseDownloadService,
        download: &mut TrackDownload,
        _cancellation_token: &CancellationToken,
    ) -> anyhow::Result<String> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let download_path = base.download_path();
        sweep_job_folders_in_with_pass(download.passes.as_ref(), &download_path, &self.backoff)
            .map_err(GatedFsError::into_anyhow)?;
        let passes = download.passes.as_ref().expect("pass present");
        let staged = Path::new(&download_path)
            .join(INCOMING_FOLDER_NAME)
            .join("new-song.flac");
        crate::services::gate::gated_fs::write(passes, &staged, b"fake-audio-bytes")
            .map_err(GatedFsError::into_anyhow)?;
        Ok(staged.to_string_lossy().into_owned())
    }

    fn extract_external_id_from_album_id(&self, _album_id: &str) -> Option<String> {
        None
    }
}

async fn run_download_with_sweep_fault(
    lose_mount_on_eio: bool,
    backoff: Arc<SweepBackoff>,
    stubborn_names: &[&str],
) -> (anyhow::Result<String>, usize, bool, bool) {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let slskd = music.path().join(INCOMING_FOLDER_NAME).join("slskd");
    for name in stubborn_names {
        std::fs::create_dir_all(slskd.join(name)).expect("stubborn");
    }
    let clean = slskd.join("clean-stale");
    std::fs::create_dir_all(&clean).expect("clean");

    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    settings.set_raw("Library:DownloadPath", Some(&music.path().to_string_lossy()));
    let music_folder = MusicFolder::new(&settings);
    let locks = Locks::new();
    let app_token = CancellationToken::new();
    let spawner = RootSpawner::new(locks.clone(), app_token.clone());
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    let ops = if lose_mount_on_eio {
        let checker_cb = Arc::clone(&checker);
        SweepFaultOps::with_on_fault(
            "stubborn-",
            FaultOp::Rmdir,
            OsErrno::Io,
            ".octo-incoming/slskd/",
            Arc::new(move || {
                checker_cb.set_wait(Target::MusicRoot, "Music folder went offline", false);
            }),
        )
    } else {
        SweepFaultOps::new("stubborn-", FaultOp::Rmdir, OsErrno::Io, ".octo-incoming/slskd/")
    };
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
            handle_tracker: None,
            violations: None,
        },
    );
    let parts = GateParts::new(Arc::clone(&gate), locks.clone(), spawner);

    let metadata = Arc::new(FakeMetadata::default());
    metadata.songs.lock().insert(
        ("soulseek".to_string(), "iknow".to_string()),
        Song {
            id: "ext-soulseek-iknow".into(),
            artist: "Travis Scott".into(),
            title: "I KNOW ?".into(),
            album: "UTOPIA".into(),
            external_provider: Some("soulseek".into()),
            external_id: Some("iknow".into()),
            ..Default::default()
        },
    );
    let local_library = Arc::new(FakeLocalLibrary::default());
    let http = crate::services::http_client_factory::default_client();
    let history = Arc::new(DownloadHistoryService::new(
        music.path().join(".octo-history-test.json"),
    ));
    let notifications = Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None));
    let navidrome_identity = NavidromeIdentityService::new(Arc::clone(&settings), http);
    let core = DownloadCore {
        settings: Arc::clone(&settings),
        metadata: metadata as Arc<dyn IMusicMetadataService>,
        local_library: local_library as Arc<dyn ILocalLibraryService>,
        history,
        notifications,
        navidrome_identity,
    };
    let services = DownloadServices {
        music_folder: Some(music_folder),
        gate_parts: Some(parts.clone()),
        ..Default::default()
    };
    let backend = Arc::new(SweepProbeBackend {
        backoff,
        attempts: AtomicUsize::new(0),
    });
    let base = BaseDownloadService::new(core, services, Arc::clone(&backend) as Arc<dyn DownloadBackend>);

    let mut unlocked = TestGate::mint_unlocked_with(locks);
    let options = DownloadOptions::default();
    let targets = base.targets_for(&options);
    let cancel = GateCancel::none();
    let result = match gate.point_one(&mut unlocked, targets, &cancel).await {
        PointOneOutcome::Pass(pass) => {
            base.download_song_internal(
                &mut unlocked,
                pass,
                "soulseek",
                "iknow",
                options,
                &CancellationToken::new(),
            )
            .await
        }
        PointOneOutcome::Closed(wait) => Err(DownloadGateClosed::from_wait(
            wait,
            "ext-soulseek-iknow".into(),
            base.next_outside_owner(),
            false,
            None,
        )
        .into()),
        PointOneOutcome::Cancelled => Err(GateCancelled::new().into()),
        PointOneOutcome::TakenBack => Err(QueueTakenBack.into()),
    };

    (
        result,
        backend.attempts.load(Ordering::SeqCst),
        slskd.join(stubborn_names[0]).exists(),
        clean.exists(),
    )
}

#[tokio::test]
async fn download_recovers_from_single_stale_folder_eio_when_mount_healthy_and_parks_when_mount_lost() {
    // Healthy mount: stubborn rclone folder EIO triggers one Stale -> point_one re-check, then
    // retry skips the backed-off stale folder, removes clean sibling, and lands the new song.
    let (healthy_res, healthy_attempts, stubborn_exists, clean_exists) =
        run_download_with_sweep_fault(false, Arc::new(SweepBackoff::new()), &["stubborn-f5211f"]).await;
    let landed = healthy_res.expect("download succeeds on healthy mount despite stubborn stale folder EIO");
    assert!(
        landed.contains("I KNOW"),
        "expected placed Travis Scott track, got {landed}"
    );
    assert_eq!(healthy_attempts, 2, "initial attempt hit Stale, retry succeeded");
    assert!(stubborn_exists, "stubborn folder left untouched");
    assert!(!clean_exists, "clean sibling stale folder swept on retry");

    // Truly lost mount: EIO triggers Stale -> point_one sees offline mount -> DownloadGateClosed.
    let (lost_res, lost_attempts, _, _) =
        run_download_with_sweep_fault(true, Arc::new(SweepBackoff::new()), &["stubborn-f5211f"]).await;
    let err = lost_res.expect_err("lost mount must close/park the download");
    assert!(
        err.downcast_ref::<DownloadGateClosed>().is_some(),
        "expected DownloadGateClosed on lost mount, got {err:?}"
    );
    assert_eq!(lost_attempts, 1, "stopped at point_one without retrying download");
}

#[tokio::test]
async fn sweep_backoff_parent_circuit_breaker_terminates_when_failing_entries_exceed_cap() {
    // Cap is 2, but 3 stubborn folders return EIO: parent pause kicks in on eviction so
    // BaseDownloadService terminates in at most 4 attempts instead of livelocking forever.
    let backoff = Arc::new(SweepBackoff::with_config(
        Duration::from_secs(3600),
        2,
        16,
        Arc::new(Instant::now),
    ));
    let (res, attempts, _, _) =
        run_download_with_sweep_fault(false, backoff, &["stubborn-1", "stubborn-2", "stubborn-3"]).await;
    let landed = res.expect("parent circuit breaker prevents livelock and download succeeds");
    assert!(landed.contains("I KNOW"), "got {landed}");
    assert!(
        attempts <= 4,
        "must terminate in bounded retries (cap + 2), took {attempts}"
    );
}

struct CountingSink {
    events: Mutex<Vec<NotificationEventType>>,
}

#[async_trait]
impl INotificationSink for CountingSink {
    fn name(&self) -> &str {
        "counting"
    }

    fn is_configured(&self) -> bool {
        true
    }

    async fn send(&self, message: &NotificationMessage) -> anyhow::Result<()> {
        self.events.lock().push(message.r#type);
        Ok(())
    }
}

#[tokio::test]
async fn soulseek_then_youtube_stale_retry_does_not_replay_soulseek_or_double_notify_fallback() {
    let music = tempfile::tempdir().expect("music");
    let pool = tempfile::tempdir().expect("pool");
    let incoming = music.path().join(INCOMING_FOLDER_NAME);
    std::fs::create_dir_all(&incoming).expect("incoming");
    let stubborn_file = incoming.join("stubborn-stale.m4a");
    std::fs::write(&stubborn_file, b"stale").expect("stubborn");

    let slskd_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v0/session$"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "token": "test-jwt", "expires": 4102444800i64 })),
        )
        .mount(&slskd_server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v0/options$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "directories": {
                "downloads": music.path().to_string_lossy(),
                "incomplete": "/app/incomplete"
            }
        })))
        .mount(&slskd_server)
        .await;
    let search_hits = Arc::new(AtomicUsize::new(0));
    let search_hits_in = Arc::clone(&search_hits);
    Mock::given(method("POST"))
        .and(path_regex(r"^/api/v0/searches$"))
        .respond_with(move |_req: &wiremock::Request| {
            search_hits_in.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({}))
        })
        .mount(&slskd_server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v0/searches/[^/]+/responses$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&slskd_server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v0/searches/[^/]+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "state": "Completed, ResponseLimitReached",
            "endedAt": "2026-10-03T12:00:00Z",
            "responseCount": 0
        })))
        .mount(&slskd_server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(r"^/api/v0/searches/"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&slskd_server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/api/v0/application$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "server": { "isLoggedIn": true }
        })))
        .mount(&slskd_server)
        .await;

    let yt_server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/search$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "videos": [] })))
        .mount(&yt_server)
        .await;

    let ops = SweepFaultOps::new(
        "stubborn-stale.m4a",
        FaultOp::Unlink,
        OsErrno::Io,
        ".octo-incoming/",
    );
    let soulseek_cfg = SoulseekSettings {
        enabled: true,
        base_url: Some(slskd_server.uri()),
        username: Some("u".into()),
        password: Some("p".into()),
        search_wait_seconds: 1,
        ..Default::default()
    };
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: soulseek_cfg.clone(),
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            download_source: DownloadSource::SoulseekThenYouTube,
            ..Default::default()
        },
        notifications: NotificationSettings {
            notify_lossless_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(&music.path().to_string_lossy()));
    let music_folder = MusicFolder::new(&settings);
    let locks = Locks::new();
    let app_token = CancellationToken::new();
    let spawner = RootSpawner::new(locks.clone(), app_token.clone());
    let checker = Arc::new(ScriptedChecker::new(
        music.path().to_path_buf(),
        pool.path().to_path_buf(),
    ));
    let gate = PlacementGate::with_options(
        Arc::clone(&settings),
        music_folder.clone(),
        locks.clone(),
        spawner.clone(),
        app_token,
        GateOptions {
            checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            sleeper: None,
            file_ops: Some(ops.clone()),
            handle_tracker: None,
            violations: None,
        },
    );
    let parts_gate = GateParts::new(Arc::clone(&gate), locks.clone(), spawner);

    let registry = Arc::new(ExternalIdRegistry::new(Some(
        music.path().join(".octo-registry-test.json"),
    )));
    let ext_id = registry.register(SoulseekRouting {
        artist: Some("Travis Scott".into()),
        title: Some("I KNOW ?".into()),
        album: Some("UTOPIA".into()),
        duration: Some(211),
        ..Default::default()
    });
    let metadata = Arc::new(FakeMetadata::default());
    metadata.songs.lock().insert(
        ("soulseek".to_string(), ext_id.clone()),
        Song {
            id: format!("ext-soulseek-{ext_id}"),
            artist: "Travis Scott".into(),
            title: "I KNOW ?".into(),
            album: "UTOPIA".into(),
            duration: Some(211),
            external_provider: Some("soulseek".into()),
            external_id: Some(ext_id.clone()),
            ..Default::default()
        },
    );
    let sink = Arc::new(CountingSink {
        events: Mutex::new(Vec::new()),
    });
    let notifications = Arc::new(NotificationService::new(
        vec![Arc::clone(&sink) as Arc<dyn INotificationSink>],
        Arc::clone(&settings),
        None,
    ));
    let http = crate::services::http_client_factory::default_client();
    let core = DownloadCore {
        settings: Arc::clone(&settings),
        metadata: metadata as Arc<dyn IMusicMetadataService>,
        local_library: Arc::new(FakeLocalLibrary::default()),
        history: Arc::new(DownloadHistoryService::new(
            music.path().join(".octo-history-test.json"),
        )),
        notifications,
        navidrome_identity: NavidromeIdentityService::new(Arc::clone(&settings), http),
    };
    let services = DownloadServices {
        music_folder: Some(music_folder),
        gate_parts: Some(parts_gate),
        id_registry: Some(Arc::clone(&registry)),
        ..Default::default()
    };
    let slskd = SoulseekClient::with_timings(
        &soulseek_cfg,
        Timings {
            search_poll_interval: Duration::from_millis(5),
            poll_interval: Duration::from_millis(5),
            min_search_spacing: Duration::ZERO,
            ..Default::default()
        },
    );
    let acoust_url = url::Url::parse(&format!("{}/", yt_server.uri())).expect("url");
    let verification = Arc::new(DownloadVerificationService::new(
        Arc::new(AudioFingerprinter::new()),
        Arc::new(AcoustIdClient::new(
            Arc::new(AcoustIdRateLimitHandler::with_base_url(
                Arc::new(AcoustIdRateLimiter::new()),
                acoust_url,
            )),
            Arc::clone(&settings),
        )),
        Arc::clone(&settings),
        None,
        None,
    ));
    let (base, _backend) = SoulseekDownloadService::build(
        core,
        services,
        SoulseekDownloadParts {
            slskd,
            rejected_peers: Arc::new(RejectedPeerRegistry::in_memory()),
            verification,
            youtube: Arc::new(YouTubeResolver::with_base_url(Some(&yt_server.uri()))),
            id_registry: registry,
            soulseek_link: None,
            lidarr_imports: None,
            lidarr_fetcher: None,
            spotiflac: None,
            preview_copies: None,
        },
    );

    let mut unlocked = TestGate::mint_unlocked_with(locks);
    let options = DownloadOptions::default();
    let targets = base.targets_for(&options);
    let pass = match gate.point_one(&mut unlocked, targets, &GateCancel::none()).await {
        PointOneOutcome::Pass(pass) => pass,
        other => panic!("expected Pass, got {other:?}"),
    };
    // YouTube returns no videos so the download ends with FileNotFound AFTER retrying past the
    // EIO sweep on stubborn-stale.m4a.
    let err = base
        .download_song_internal(
            &mut unlocked,
            pass,
            "soulseek",
            &ext_id,
            options,
            &CancellationToken::new(),
        )
        .await
        .expect_err("YouTube returns no videos");
    assert!(
        !crate::services::soulseek::soulseek_download_service::is_gate_fs_error(&err),
        "must recover past stale sweep EIO and reach YouTube search, got {err:?}"
    );
    assert_eq!(
        ops.fault_hits.load(Ordering::SeqCst),
        1,
        "stubborn stale file hit EIO once then backed off"
    );
    let single_pass_queries =
        super::super::planned_queries("I KNOW ?", "Travis Scott", Some("UTOPIA"), Some(211)).len();
    assert_eq!(
        search_hits.load(Ordering::SeqCst),
        single_pass_queries,
        "Stale retry inside YouTube fallback must NOT re-run Soulseek search"
    );

    // Let the spawned notification task finish.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fallbacks = sink
        .events
        .lock()
        .iter()
        .filter(|e| **e == NotificationEventType::LosslessFallback)
        .count();
    assert_eq!(
        fallbacks, 1,
        "LosslessFallback notification must fire once, not duplicate on Stale retry"
    );
}
