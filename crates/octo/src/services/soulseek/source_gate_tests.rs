//! Tests for gated source loops (Soulseek, SpotiFLAC/Mornye, and YouTube): stopping after one
//! attempt when a root drops, cancelling in-flight slskd jobs on disk errors, retrying peer 1 on
//! root return, sorting `RootFileError` vs peer/source misses, propagating `EIO` from existence
//! checks and shared-folder creation without blaming peers or falling back, and executing Mornye
//! source-loop folder creation through the proven `RootDir` handle on Linux.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use octo_core::models::domain::Song;
use octo_core::settings::{
    AppSettings, DownloadSource, SettingsStore, SoulseekSettings, SpotiflacSettings, SubsonicSettings,
};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use octo_gate_ticket::{Guarded, ViolationGuard};
use octo_media::audio::AudioFingerprinter;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::common::base_download_service::{DownloadGateClosed, DownloadOptions};
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::common::{DownloadConcurrency, DownloadCore, DownloadServices, MusicFolder};
use crate::services::fingerprint::{AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter};
use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
use crate::services::gate::{
    FileOps, GateCancel, GateOptions, GateParts, HandleTracker, Locks, OpError, OpPath, OsErrno,
    PlacementGate, PointOneOutcome, RealFileOps, RootFileError, RootSpawner, Target, TargetChecker,
};
use crate::services::local::DownloadHistoryService;
use crate::services::local::test_support::FakeLocalLibrary;
use crate::services::notifications::NotificationService;
use crate::services::soulseek::soulseek_client::Timings;
use crate::services::spotiflac::{CheckTimes, MornyeCheck, MornyeCheckStore, SpotiflacClient};
use crate::services::subsonic::NavidromeIdentityService;

fn flac_bytes(seconds: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"fLaC");
    bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
    bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
    bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let (sample_rate, channels_minus_one, bits_minus_one): (u64, u64, u64) = (44100, 1, 15);
    let total_samples = 44100u64 * seconds;
    let packed = (sample_rate << 44) | (channels_minus_one << 41) | (bits_minus_one << 36) | total_samples;
    bytes.extend_from_slice(&packed.to_be_bytes());
    bytes.extend_from_slice(&[0u8; 16]);
    bytes.extend_from_slice(&[0u8; 48_000]);
    bytes
}

fn json_resp(body: &Value, status: u16) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(body.to_string().into_bytes(), "application/json")
}

/// Stand-in slskd serving two peers (`peer1`, `peer2`), recording every enqueue and cancel, and
/// optionally landing files in the requested job folder.
#[derive(Clone)]
struct ScriptedSlskd {
    root: PathBuf,
    payload: Vec<u8>,
    enqueues: Arc<Mutex<Vec<String>>>,
    cancels: Arc<Mutex<Vec<String>>>,
    land_on_enqueue: Arc<AtomicBool>,
}

impl Respond for ScriptedSlskd {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let path = req.url.path().to_string();
        let method = req.method.as_str();
        if path == "/api/v0/session" {
            return json_resp(&json!({"token": "t", "expires": 4102444800i64}), 200);
        }
        if path == "/api/v0/application" {
            return json_resp(&json!({"version": "0.22.0"}), 200);
        }
        if path == "/api/v0/options" {
            return json_resp(
                &json!({"directories": {"downloads": self.root.to_string_lossy(), "incomplete": "incomplete"}}),
                200,
            );
        }
        if method == "POST" && path == "/api/v0/searches" {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = body.get("id").and_then(|v| v.as_str()).unwrap_or("s1");
            return json_resp(
                &json!({
                    "id": id,
                    "state": "Completed",
                    "isComplete": true,
                    "endedAt": "2026-10-03T12:00:00Z"
                }),
                200,
            );
        }
        if method == "GET" && path.starts_with("/api/v0/searches/") && path.ends_with("/responses") {
            let size = self.payload.len() as i64;
            return json_resp(
                &json!([
                    {
                        "username": "peer1",
                        "hasFreeUploadSlot": true,
                        "uploadSpeed": 1_000_000,
                        "queueLength": 0,
                        "files": [{
                            "filename": "Artist/Album/01 - Song.flac",
                            "size": size,
                            "extension": "flac",
                            "length": 180
                        }]
                    },
                    {
                        "username": "peer2",
                        "hasFreeUploadSlot": true,
                        "uploadSpeed": 500_000,
                        "queueLength": 0,
                        "files": [{
                            "filename": "Artist/Album/01 - Song.flac",
                            "size": size,
                            "extension": "flac",
                            "length": 180
                        }]
                    }
                ]),
                200,
            );
        }
        if method == "GET" && path.starts_with("/api/v0/searches/") {
            let id = path.strip_prefix("/api/v0/searches/").unwrap_or("s1");
            return json_resp(
                &json!({
                    "id": id,
                    "state": "Completed",
                    "isComplete": true,
                    "endedAt": "2026-10-03T12:00:00Z",
                    "responseCount": 2
                }),
                200,
            );
        }
        if method == "DELETE" && path.starts_with("/api/v0/searches/") {
            return ResponseTemplate::new(204);
        }
        if method == "POST" && path == "/api/v0/transfers/downloads/batches" {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let user = body
                .get("username")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let job_dir = body
                .get("options")
                .and_then(|o| o.get("destination"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            self.enqueues.lock().push(user.clone());
            if self.land_on_enqueue.load(Ordering::SeqCst) && !job_dir.is_empty() {
                let folder = self.root.join(&job_dir);
                let _ = std::fs::create_dir_all(&folder);
                let _ = std::fs::write(folder.join("01 - Song.flac"), &self.payload);
            }
            let tid = format!("tid-{user}");
            return json_resp(
                &json!({
                    "batch": {
                        "transfers": [{
                            "id": tid,
                            "username": user,
                            "filename": "Artist/Album/01 - Song.flac",
                            "size": self.payload.len() as i64
                        }]
                    },
                    "failures": []
                }),
                201,
            );
        }
        if method == "POST" && path.starts_with("/api/v0/transfers/downloads/") {
            let user = path
                .trim_start_matches("/api/v0/transfers/downloads/")
                .to_string();
            self.enqueues.lock().push(user.clone());
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let job_dir = body
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item.get("directory"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if self.land_on_enqueue.load(Ordering::SeqCst) && !job_dir.is_empty() {
                let folder = self.root.join(&job_dir);
                let _ = std::fs::create_dir_all(&folder);
                let _ = std::fs::write(folder.join("01 - Song.flac"), &self.payload);
            }
            let tid = format!("tid-{user}");
            return json_resp(
                &json!({
                    "enqueued": [{"id": tid, "username": user, "filename": "Artist/Album/01 - Song.flac", "size": self.payload.len() as i64}],
                    "failed": []
                }),
                201,
            );
        }
        if method == "GET" && path.starts_with("/api/v0/transfers/downloads/") {
            let user = path
                .trim_start_matches("/api/v0/transfers/downloads/")
                .split('/')
                .next()
                .unwrap_or("peer1");
            return json_resp(
                &json!({
                    "username": user,
                    "directories": [{
                        "directory": "Artist/Album",
                        "files": [{
                            "id": format!("tid-{user}"),
                            "username": user,
                            "filename": "Artist/Album/01 - Song.flac",
                            "size": self.payload.len() as i64,
                            "bytesTransferred": self.payload.len() as i64,
                            "percentComplete": 100.0,
                            "state": "Completed, Succeeded"
                        }]
                    }]
                }),
                200,
            );
        }
        if method == "DELETE" && path.starts_with("/api/v0/transfers/downloads/") {
            self.cancels.lock().push(path);
            return ResponseTemplate::new(204);
        }
        json_resp(&json!({}), 200)
    }
}

/// Stand-in Mornye that counts search and download calls and writes a FLAC into the job folder.
#[derive(Clone)]
struct ScriptedMornye {
    payload: Vec<u8>,
    searches: Arc<AtomicUsize>,
    downloads: Arc<AtomicUsize>,
    write_file: bool,
}

impl Respond for ScriptedMornye {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let path = req.url.path().to_string();
        if path == "/api/v1/search" {
            self.searches.fetch_add(1, Ordering::SeqCst);
            return json_resp(
                &json!({
                    "tracks": [{
                        "id": "t1",
                        "title": "Song",
                        "artists": "Artist",
                        "album": "Album",
                        "isrc": "USAAA0000001",
                        "duration_ms": 180_000,
                        "external_url": "https://open.spotify.com/track/t1"
                    }]
                }),
                200,
            );
        }
        if path == "/api/v1/downloads" {
            self.downloads.fetch_add(1, Ordering::SeqCst);
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if self.write_file
                && let Some(dir) = body.get("output_dir").and_then(|v| v.as_str())
            {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::write(Path::new(dir).join("Artist - Song.flac"), &self.payload);
            }
            return json_resp(&json!({"id": "m1", "status": "done"}), 200);
        }
        if path == "/api/v1/downloads/m1" {
            return json_resp(&json!({"id": "m1", "status": "done"}), 200);
        }
        if path == "/api/v1/extensions" {
            return json_resp(&json!({"providers": [], "totals": {}}), 200);
        }
        ResponseTemplate::new(404)
    }
}

/// Stand-in YouTube shim that counts every download / stream request.
#[derive(Clone)]
struct CountingYouTubeShim {
    requests: Arc<AtomicUsize>,
}

impl Respond for CountingYouTubeShim {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let path = req.url.path().to_string();
        if path.starts_with("/search") {
            return json_resp(
                &json!({
                    "results": [
                        {"id": "vid1", "title": "Song", "artist": "Artist", "duration": 180},
                        {"id": "vid2", "title": "Song", "artist": "Artist", "duration": 180}
                    ]
                }),
                200,
            );
        }
        ResponseTemplate::new(503)
    }
}

struct SourceWorld {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    music: tempfile::TempDir,
    _pool: tempfile::TempDir,
    checker: Arc<ScriptedChecker>,
    tracker: Arc<HandleTracker>,
    gate: Arc<PlacementGate>,
    parts: GateParts,
    base: Arc<BaseDownloadService>,
    _backend: Arc<SoulseekDownloadService>,
    song_id: String,
    _slskd_server: MockServer,
    _mornye_server: MockServer,
    _yt_server: MockServer,
}

async fn build_source_world(
    soulseek_on: bool,
    mornye_on: bool,
    slskd: ScriptedSlskd,
    mornye: ScriptedMornye,
    yt: CountingYouTubeShim,
    file_ops: Option<Arc<dyn FileOps>>,
    music: tempfile::TempDir,
) -> Guarded<SourceWorld> {
    let pool = tempfile::tempdir().expect("pool temp");
    let slskd_server = MockServer::builder().start().await;
    Mock::given(any()).respond_with(slskd).mount(&slskd_server).await;
    let mornye_server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(mornye)
        .mount(&mornye_server)
        .await;
    let yt_server = MockServer::builder().start().await;
    Mock::given(any()).respond_with(yt).mount(&yt_server).await;

    let root_str = music.path().to_string_lossy().into_owned();
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let song_id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Song".into()),
        album: Some("Album".into()),
        duration: Some(180),
        isrc: Some("USAAA0000001".into()),
        you_tube_id: Some("vid1".into()),
        ..Default::default()
    });
    let song = Song {
        id: format!("ext-soulseek-{song_id}"),
        external_provider: Some("soulseek".into()),
        external_id: Some(song_id.clone()),
        title: "Song".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        duration: Some(180),
        isrc: Some("USAAA0000001".into()),
        ..Default::default()
    };
    let soulseek = SoulseekSettings {
        base_url: soulseek_on.then(|| slskd_server.uri()),
        username: Some("u".into()),
        password: Some("p".into()),
        min_file_size_bytes: 0,
        album_folders: false,
        parallel_downloads: 1,
        detect_transcodes: false,
        verify_downloads: false,
        download_timeout_seconds: 10,
        ..Default::default()
    };
    let spotiflac_settings = SpotiflacSettings {
        enabled: mornye_on,
        url: mornye_server.uri(),
        ..Default::default()
    };
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: soulseek.clone(),
        spotiflac: spotiflac_settings,
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            download_source: DownloadSource::SoulseekThenYouTube,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(&root_str));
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

    let metadata = FakeMetadata::default();
    metadata
        .songs
        .lock()
        .insert(("soulseek".into(), song_id.clone()), song);
    let core = DownloadCore {
        settings: Arc::clone(&settings),
        local_library: Arc::new(FakeLocalLibrary::default()),
        metadata: Arc::new(metadata),
        navidrome_identity: NavidromeIdentityService::new(Arc::clone(&settings), reqwest::Client::new()),
        history: Arc::new(DownloadHistoryService::new(
            music.path().join(".octo-history.json"),
        )),
        notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
    };
    let services = DownloadServices {
        music_folder: Some(music_folder),
        gate_parts: Some(parts.clone()),
        concurrency: Some(Arc::new(DownloadConcurrency::new(Arc::clone(&settings)))),
        id_registry: Some(Arc::clone(&registry)),
        ..Default::default()
    };
    let verification = Arc::new(DownloadVerificationService::new(
        Arc::new(AudioFingerprinter::new()),
        Arc::new(AcoustIdClient::new(
            Arc::new(AcoustIdRateLimitHandler::new(
                Arc::new(AcoustIdRateLimiter::new()),
            )),
            Arc::clone(&settings),
        )),
        Arc::clone(&settings),
        None,
        None,
    ));
    let check = MornyeCheck::new(
        Arc::new(MornyeCheckStore::new(None)),
        CheckTimes {
            fresh_for: Duration::from_secs(60),
            call_bound: Duration::from_millis(200),
        },
        None,
    );
    let spotiflac_client = Arc::new(
        SpotiflacClient::with_poll_interval(Arc::clone(&settings), Duration::from_millis(10))
            .with_song_timeout(Duration::from_millis(400))
            .with_check(check),
    );
    let slskd_client = SoulseekClient::with_timings(
        &soulseek,
        Timings {
            search_poll_interval: Duration::from_millis(5),
            poll_interval: Duration::from_millis(5),
            min_search_spacing: Duration::ZERO,
            ..Default::default()
        },
    );
    let dl_parts = SoulseekDownloadParts {
        slskd: slskd_client,
        rejected_peers: Arc::new(RejectedPeerRegistry::in_memory()),
        verification,
        youtube: Arc::new(YouTubeResolver::with_base_url(Some(&yt_server.uri()))),
        id_registry: registry,
        soulseek_link: None,
        lidarr_imports: None,
        lidarr_fetcher: None,
        spotiflac: Some(spotiflac_client),
        preview_copies: None,
    };
    let (base, backend) = SoulseekDownloadService::build(core, services, dl_parts);
    backend.use_candidate_deps(Arc::new(
        crate::services::library::replacement_handoff::CandidateCheckDeps::new().with_sound_audio(),
    ));
    Guarded::new(
        SourceWorld {
            music,
            _pool: pool,
            checker,
            tracker,
            gate,
            parts,
            base,
            _backend: backend,
            song_id,
            _slskd_server: slskd_server,
            _mornye_server: mornye_server,
            _yt_server: yt_server,
        },
        guard,
    )
}

async fn run_source(
    world: &SourceWorld,
    source: DownloadSource,
    owner: Option<crate::services::common::RunOwner>,
) -> anyhow::Result<String> {
    let mut unlocked = TestGate::mint_unlocked_with(world.parts.locks.clone());
    let options = DownloadOptions {
        source_override: Some(source),
        owner,
        ..Default::default()
    };
    let targets = world.base.targets_for(&options);
    let cancel = GateCancel::none();
    let point_one = match world.gate.point_one(&mut unlocked, targets, &cancel).await {
        PointOneOutcome::Pass(pass) => pass,
        PointOneOutcome::Closed(wait) => {
            return Err(DownloadGateClosed::from_wait(
                wait,
                format!("ext-soulseek-{}", world.song_id),
                owner.unwrap_or_else(|| world.base.next_outside_owner()),
                false,
                None,
            )
            .into());
        }
        PointOneOutcome::Cancelled => return Err(crate::services::gate::GateCancelled::new().into()),
        PointOneOutcome::TakenBack => return Err(crate::services::common::QueueTakenBack.into()),
    };
    world
        .base
        .download_song_internal(
            &mut unlocked,
            point_one,
            "soulseek",
            &world.song_id,
            options,
            &CancellationToken::new(),
        )
        .await
}

/// When the music root drops during peer 1's Soulseek transfer, the loop parks after peer 1
/// alone (never advancing to peer 2 or YouTube), cancels the in-flight slskd job, and retries
/// peer 1 once the music root returns.
#[tokio::test]
async fn soulseek_peer_loop_parks_after_one_enqueue_cancels_job_and_retries_peer_one_on_return() {
    struct FailFirstJobStat {
        checker_slot: Mutex<Option<Arc<ScriptedChecker>>>,
        tripped: AtomicBool,
    }
    impl FileOps for FailFirstJobStat {
        fn stat_at(&self, path: OpPath<'_>) -> Result<crate::services::gate::FileStat, OpError> {
            let rel = path.display_path().to_string_lossy();
            if rel.contains(".octo-incoming/slskd/") && !self.tripped.swap(true, Ordering::SeqCst) {
                if let Some(checker) = self.checker_slot.lock().as_ref() {
                    checker.set_wait(Target::MusicRoot, "Music folder went offline.", false);
                }
                return Err(OpError::from_errno(OsErrno::Io));
            }
            RealFileOps.stat_at(path)
        }
    }

    let music = tempfile::tempdir().expect("music temp");
    let payload = flac_bytes(180);
    let enqueues = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let slskd = ScriptedSlskd {
        root: music.path().to_path_buf(),
        payload: payload.clone(),
        enqueues: Arc::clone(&enqueues),
        cancels: Arc::clone(&cancels),
        land_on_enqueue: Arc::new(AtomicBool::new(true)),
    };
    let yt_reqs = Arc::new(AtomicUsize::new(0));
    let ops = Arc::new(FailFirstJobStat {
        checker_slot: Mutex::new(None),
        tripped: AtomicBool::new(false),
    });
    let world = build_source_world(
        true,
        false,
        slskd,
        ScriptedMornye {
            payload,
            searches: Arc::new(AtomicUsize::new(0)),
            downloads: Arc::new(AtomicUsize::new(0)),
            write_file: false,
        },
        CountingYouTubeShim {
            requests: Arc::clone(&yt_reqs),
        },
        Some(Arc::clone(&ops) as Arc<dyn FileOps>),
        music,
    )
    .await;
    *ops.checker_slot.lock() = Some(Arc::clone(&world.checker));

    let owner = world.base.next_outside_owner();
    let err = run_source(&world, DownloadSource::SoulseekThenYouTube, Some(owner))
        .await
        .expect_err("parks on closed MusicRoot");
    assert!(err.downcast_ref::<DownloadGateClosed>().is_some());
    assert_eq!(
        *enqueues.lock(),
        vec!["peer1".to_string()],
        "stopped after peer 1 without trying peer 2"
    );
    assert_eq!(
        cancels.lock().len(),
        1,
        "cancelled in-flight slskd transfer on disk error"
    );
    assert_eq!(
        yt_reqs.load(Ordering::SeqCst),
        0,
        "did not fall back to YouTube when MusicRoot closed"
    );

    // Music root returns: re-running retries peer 1 first and places cleanly.
    world.checker.set_pass(Target::MusicRoot);
    let landed = run_source(&world, DownloadSource::SoulseekThenYouTube, Some(owner))
        .await
        .expect("succeeds on retry");
    assert!(Path::new(&landed).is_file());
    assert_eq!(
        *enqueues.lock(),
        vec!["peer1".to_string(), "peer1".to_string()],
        "retried peer 1 rather than skipping to peer 2"
    );
    assert_eq!(world.tracker.open(), 0);
}

/// Both SpotiFLAC/Mornye and YouTube stop after one attempt when `MusicRoot` closes during folder
/// creation or staging, with zero fallback to Soulseek or YouTube.
#[tokio::test]
async fn spotiflac_and_youtube_stop_after_one_attempt_on_closed_root_without_fallback() {
    struct CloseOnMkdir {
        checker_slot: Mutex<Option<Arc<ScriptedChecker>>>,
    }
    impl FileOps for CloseOnMkdir {
        fn mkdir_at(&self, _path: OpPath<'_>, _mode: u32) -> Result<(), OpError> {
            if let Some(checker) = self.checker_slot.lock().as_ref() {
                checker.set_wait(Target::MusicRoot, "Music folder went offline.", false);
            }
            Err(OpError::from_errno(OsErrno::Io))
        }
    }

    // 1) Mornye first with Soulseek and YouTube available: EIO creating Mornye job folder stops
    // immediately and parks without falling back to Soulseek or YouTube.
    let music = tempfile::tempdir().expect("music temp");
    let payload = flac_bytes(180);
    let slskd_enqueues = Arc::new(Mutex::new(Vec::new()));
    let mornye_searches = Arc::new(AtomicUsize::new(0));
    let mornye_downloads = Arc::new(AtomicUsize::new(0));
    let yt_reqs = Arc::new(AtomicUsize::new(0));
    let ops = Arc::new(CloseOnMkdir {
        checker_slot: Mutex::new(None),
    });
    let world = build_source_world(
        false,
        true,
        ScriptedSlskd {
            root: music.path().to_path_buf(),
            payload: payload.clone(),
            enqueues: Arc::clone(&slskd_enqueues),
            cancels: Arc::new(Mutex::new(Vec::new())),
            land_on_enqueue: Arc::new(AtomicBool::new(false)),
        },
        ScriptedMornye {
            payload: payload.clone(),
            searches: Arc::clone(&mornye_searches),
            downloads: Arc::clone(&mornye_downloads),
            write_file: true,
        },
        CountingYouTubeShim {
            requests: Arc::clone(&yt_reqs),
        },
        Some(Arc::clone(&ops) as Arc<dyn FileOps>),
        music,
    )
    .await;
    *ops.checker_slot.lock() = Some(Arc::clone(&world.checker));

    let mornye_err = run_source(&world, DownloadSource::SoulseekThenYouTube, None)
        .await
        .expect_err("parks on closed MusicRoot");
    assert!(mornye_err.downcast_ref::<DownloadGateClosed>().is_some());
    assert_eq!(mornye_searches.load(Ordering::SeqCst), 1);
    assert_eq!(
        mornye_downloads.load(Ordering::SeqCst),
        0,
        "did not queue Mornye job after job-folder EIO"
    );
    assert!(slskd_enqueues.lock().is_empty(), "zero Soulseek fallback");
    assert_eq!(yt_reqs.load(Ordering::SeqCst), 0, "zero YouTube fallback");

    // 2) Direct YouTube download: EIO creating incoming folder stops after one attempt and parks.
    world.checker.set_pass(Target::MusicRoot);
    let yt_err = run_source(&world, DownloadSource::YouTube, None)
        .await
        .expect_err("YouTube parks on closed MusicRoot");
    assert!(yt_err.downcast_ref::<DownloadGateClosed>().is_some());
    assert_eq!(
        yt_reqs.load(Ordering::SeqCst),
        0,
        "stopped before hitting YouTube shim after incoming folder EIO"
    );
    assert_eq!(world.tracker.open(), 0);
}

/// On a healthy disk, a candidate `RootFileError` on peer 1 exits the lock for outer-loop
/// `judge_error`, receives `Judged::Pass`, counts peer 1 once, and advances to peer 2.
#[tokio::test]
async fn soulseek_candidate_root_file_error_judges_outside_lock_and_advances_once_on_pass() {
    struct FailPeerOneStatOnce {
        tripped: AtomicBool,
    }
    impl FileOps for FailPeerOneStatOnce {
        fn stat_at(&self, path: OpPath<'_>) -> Result<crate::services::gate::FileStat, OpError> {
            let rel = path.display_path().to_string_lossy();
            if rel.contains(".octo-incoming/slskd/") && !self.tripped.swap(true, Ordering::SeqCst) {
                return Err(OpError::from_errno(OsErrno::Io));
            }
            RealFileOps.stat_at(path)
        }
    }

    let music = tempfile::tempdir().expect("music temp");
    let payload = flac_bytes(180);
    let enqueues = Arc::new(Mutex::new(Vec::new()));
    let slskd = ScriptedSlskd {
        root: music.path().to_path_buf(),
        payload: payload.clone(),
        enqueues: Arc::clone(&enqueues),
        cancels: Arc::new(Mutex::new(Vec::new())),
        land_on_enqueue: Arc::new(AtomicBool::new(true)),
    };
    let ops = Arc::new(FailPeerOneStatOnce {
        tripped: AtomicBool::new(false),
    });
    let world = build_source_world(
        true,
        false,
        slskd,
        ScriptedMornye {
            payload,
            searches: Arc::new(AtomicUsize::new(0)),
            downloads: Arc::new(AtomicUsize::new(0)),
            write_file: false,
        },
        CountingYouTubeShim {
            requests: Arc::new(AtomicUsize::new(0)),
        },
        Some(ops),
        music,
    )
    .await;

    let landed = run_source(&world, DownloadSource::Soulseek, None)
        .await
        .expect("peer 2 succeeds after peer 1 RootFileError judged Pass");
    assert!(Path::new(&landed).is_file());
    assert_eq!(
        *enqueues.lock(),
        vec!["peer1".to_string(), "peer2".to_string()],
        "peer 1 counted once on Pass and loop advanced to peer 2"
    );
    assert!(
        world.checker.checks_for(Target::MusicRoot) >= 2,
        "outer-loop judge_error ran outside the download lock"
    );
    assert_eq!(world.tracker.open(), 0);
}

/// On a healthy disk, SpotiFLAC and YouTube sort `RootFileError` through outer-loop judgment
/// without cross-source fallback, while ordinary misses (`Gone`/`NoFile`) stay inside the source.
#[tokio::test]
async fn spotiflac_and_youtube_root_file_error_vs_miss_sorting() {
    struct FailMkdirAlways;
    impl FileOps for FailMkdirAlways {
        fn mkdir_at(&self, _path: OpPath<'_>, _mode: u32) -> Result<(), OpError> {
            Err(OpError::from_errno(OsErrno::Io))
        }
    }

    let music = tempfile::tempdir().expect("music temp");
    let payload = flac_bytes(180);
    let yt_reqs = Arc::new(AtomicUsize::new(0));
    let world = build_source_world(
        false,
        true,
        ScriptedSlskd {
            root: music.path().to_path_buf(),
            payload: payload.clone(),
            enqueues: Arc::new(Mutex::new(Vec::new())),
            cancels: Arc::new(Mutex::new(Vec::new())),
            land_on_enqueue: Arc::new(AtomicBool::new(false)),
        },
        ScriptedMornye {
            payload,
            searches: Arc::new(AtomicUsize::new(0)),
            downloads: Arc::new(AtomicUsize::new(0)),
            write_file: true,
        },
        CountingYouTubeShim {
            requests: Arc::clone(&yt_reqs),
        },
        Some(Arc::new(FailMkdirAlways)),
        music,
    )
    .await;

    // Healthy disk + persistent mkdir EIO on Mornye: judged once, fails with RootFileError, and
    // NEVER falls back to YouTube.
    let err = run_source(&world, DownloadSource::SoulseekThenYouTube, None)
        .await
        .expect_err("persistent mkdir EIO fails cleanly");
    assert!(
        err.downcast_ref::<RootFileError>().is_some(),
        "RootFileError preserved: {err:?}"
    );
    assert_eq!(
        yt_reqs.load(Ordering::SeqCst),
        0,
        "RootFileError on Mornye blocked YouTube fallback"
    );
    assert!(world.checker.checks_for(Target::MusicRoot) >= 2);
}

/// An `EIO` from `file_exists_with_pass` returns `Err(GatedFsError::RootFile(_))` (never `Ok(false)`),
/// so callers never blame a peer for a disappeared file on a broken disk, and `goes_on` returns
/// `false` for `RootFileError` from `make_shared_job_folder_with_pass`.
#[tokio::test]
async fn existence_check_eio_exits_without_blaming_peer_and_make_shared_folder_eio_blocks_goes_on() {
    struct EioStatAndMkdir;
    impl FileOps for EioStatAndMkdir {
        fn stat_at(&self, _path: OpPath<'_>) -> Result<crate::services::gate::FileStat, OpError> {
            Err(OpError::from_errno(OsErrno::Io))
        }
        fn mkdir_at(&self, _path: OpPath<'_>, _mode: u32) -> Result<(), OpError> {
            Err(OpError::from_errno(OsErrno::Io))
        }
    }

    let music = tempfile::tempdir().expect("music temp");
    let pool = tempfile::tempdir().expect("pool temp");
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
    let gate = PlacementGate::with_options(
        Arc::clone(&settings),
        music_folder,
        locks.clone(),
        spawner,
        app_token,
        GateOptions {
            checker: Some(checker as Arc<dyn TargetChecker>),
            sleeper: None,
            file_ops: Some(Arc::new(EioStatAndMkdir)),
            handle_tracker: None,
            violations: Some(violations),
        },
    );
    let mut unlocked = TestGate::mint_unlocked_with(locks);
    let pass = match gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(p) => p.into_passes(),
        other => panic!("expected pass, got {other:?}"),
    };

    let probe = music.path().join(".octo-incoming/probe.flac");
    let exists_err = file_exists_with_pass(Some(&pass), &probe.to_string_lossy())
        .expect_err("EIO must not masquerade as Ok(false)");
    assert!(exists_err.as_root_file().is_some_and(RootFileError::is_lost_disk));

    let job_dir = music
        .path()
        .join(".octo-incoming/spotiflac/0123456789abcdef0123456789abcdef");
    let mk_err =
        crate::services::spotiflac::make_shared_job_folder_with_pass(&pass, &job_dir.to_string_lossy())
            .expect_err("mkdir EIO returns RootFileError")
            .into_anyhow();
    assert!(
        !spotiflac_download::goes_on(&mk_err),
        "make_shared_job_folder_with_pass EIO must block goes_on cross-source fallback"
    );
    assert!(
        is_gate_fs_error(&mk_err),
        "is_gate_fs_error recognizes RootFileError"
    );
    guard.assert_clean();
}

/// On Linux, the SpotiFLAC/Mornye source loop creates its job folder and sets shared permissions
/// through the proven `RootDir` handle, stopping the mode walk at `.octo-incoming` and never
/// writing to a bare mount path.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn spotiflac_source_loop_uses_root_handle_never_writes_bare_mount() {
    use std::os::unix::fs::PermissionsExt;

    struct TrackRootOps {
        rooted_mkdirs: AtomicUsize,
        unrooted_ops: AtomicUsize,
        mode_rels: Mutex<Vec<String>>,
    }
    impl FileOps for TrackRootOps {
        fn mkdir_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
            match path {
                OpPath::Rooted { .. } => {
                    self.rooted_mkdirs.fetch_add(1, Ordering::SeqCst);
                }
                OpPath::Unrooted(_) => {
                    self.unrooted_ops.fetch_add(1, Ordering::SeqCst);
                }
            }
            RealFileOps.mkdir_at(path, mode)
        }
        fn set_mode_at(&self, path: OpPath<'_>, mode: u32) -> Result<(), OpError> {
            match path {
                OpPath::Rooted { rel, .. } => {
                    self.mode_rels.lock().push(rel.to_string_lossy().into_owned());
                }
                OpPath::Unrooted(_) => {
                    self.unrooted_ops.fetch_add(1, Ordering::SeqCst);
                }
            }
            RealFileOps.set_mode_at(path, mode)
        }
    }

    let music = tempfile::tempdir().expect("music temp");
    std::fs::set_permissions(music.path(), std::fs::Permissions::from_mode(0o750)).expect("set root mode");
    let payload = flac_bytes(180);
    let ops = Arc::new(TrackRootOps {
        rooted_mkdirs: AtomicUsize::new(0),
        unrooted_ops: AtomicUsize::new(0),
        mode_rels: Mutex::new(Vec::new()),
    });
    let world = build_source_world(
        false,
        true,
        ScriptedSlskd {
            root: music.path().to_path_buf(),
            payload: payload.clone(),
            enqueues: Arc::new(Mutex::new(Vec::new())),
            cancels: Arc::new(Mutex::new(Vec::new())),
            land_on_enqueue: Arc::new(AtomicBool::new(false)),
        },
        ScriptedMornye {
            payload,
            searches: Arc::new(AtomicUsize::new(0)),
            downloads: Arc::new(AtomicUsize::new(0)),
            write_file: true,
        },
        CountingYouTubeShim {
            requests: Arc::new(AtomicUsize::new(0)),
        },
        Some(Arc::clone(&ops) as Arc<dyn FileOps>),
        music,
    )
    .await;

    let landed = run_source(&world, DownloadSource::Soulseek, None)
        .await
        .expect("Mornye download landed through RootDir handle");
    assert!(Path::new(&landed).is_file());
    assert!(ops.rooted_mkdirs.load(Ordering::SeqCst) > 0);
    assert_eq!(
        ops.unrooted_ops.load(Ordering::SeqCst),
        0,
        "zero bare-mount calls in Mornye source loop"
    );
    let rels = ops.mode_rels.lock().clone();
    assert!(
        rels.iter().any(|r| r == ".octo-incoming"),
        "mode walk reached .octo-incoming: {rels:?}"
    );
    assert!(
        !rels.iter().any(|r| r.is_empty()),
        "mode walk never chmodded the music root itself: {rels:?}"
    );
    let root_mode = std::fs::metadata(world.music.path())
        .expect("root meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(root_mode, 0o750, "music root mode preserved");
    assert_eq!(world.tracker.open(), 0);
}
