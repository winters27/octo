//! The heart gate at the sources, through the real download service against the fake slskd and
//! shim: each file's sound is named in its bytes, printed and decoded from that name, and looked
//! up at an AcoustID that answers each print by its name. A heart's file is kept only on A0, A1 or
//! A2; the heard master is checked against the heard video fetched once per round; the heard
//! video's own stream copy is the heard audio only at its heard format and size; a song fetched
//! ahead is the heard audio only as the very copy that played; and a heart that joins another
//! origin's download is judged by its own gate.

use std::path::PathBuf;

use octo_core::fingerprint::acoust_id_client::{AcoustIdOutcome, parse_answer};
use octo_core::fingerprint::heart_gate::{HeardAnswerReading, HeardRecord, HeardSource, read_heard_answer};
use wiremock::matchers::{path, query_param};

use super::*;
use crate::services::common::soulseek_hold_store::SoulseekHoldStore;
use crate::services::common::{AcquisitionPlace, GateLedger, GateOutcome, acquisition_key};
use crate::services::fingerprint::catalog_clip::CatalogClip;
use crate::services::fingerprint::download_verification_service::HeartParts;
use crate::services::fingerprint::heard_master_check::HeardMasterCheck;
use crate::services::fingerprint::heart_test_support::{
    AcoustIdByPrint, NoCatalog, SoundDecoder, SoundPrinter, flac_header, frozen_body, gate_fixture,
    sound_bytes, sound_flac,
};
use crate::services::metadata::deezer_metadata_service::DeezerMetadataService;
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
use crate::services::prefetch::heard_samples::tests::{Rig, items_of, rig_in};
use crate::services::prefetch::heard_samples::{HeardPrints, sample_id_of};
use crate::services::prefetch::{PrefetchStore, PrefetchedFiles};

/// The video the person heard.
const HEARD: &str = "HEARDVIDEO1";
const FIRST: &str = r"A\Drake\04 - Started.flac";
const SECOND: &str = r"B\Drake\04 - Started.flac";

/// A peer offering one file of a song, the faster peers tried first.
struct Peer {
    user: &'static str,
    file: &'static str,
    bytes: Vec<u8>,
    speed: i64,
    /// The song title whose search lists it, and the file's length.
    title: &'static str,
    seconds: i64,
}

/// A peer offering a 180 s file of "Started".
fn peer(user: &'static str, file: &'static str, bytes: Vec<u8>, speed: i64) -> Peer {
    Peer {
        user,
        file,
        bytes,
        speed,
        title: "Started",
        seconds: 180,
    }
}

/// How a gated walk is set up beyond its source and its peers.
#[derive(Default)]
struct Options {
    /// The user's AcoustID key, or `off`; empty uses Octo's own key on `limiter`'s lane.
    key: &'static str,
    /// The lanes Octo's own key's calls take turns on.
    limiter: Option<Arc<AcoustIdRateLimiter>>,
    /// Downloads nobody gates are verified as today.
    verify: bool,
    /// The gates of hearted albums' chains, which the walk of "album-1" files tracks by.
    album_gates: Option<Arc<crate::services::common::AlbumGates>>,
    /// The library landed files are registered in; a fake that keeps nothing by default.
    library: Option<Arc<dyn crate::services::local::ILocalLibraryService>>,
    /// The files a Lidarr heart brought in, offered to the download by song id.
    lidarr_imports: Option<Arc<LidarrImportHandoff>>,
    /// What fetches a replacement's song through Lidarr.
    lidarr_fetcher: Option<Arc<dyn ILidarrTrackFetcher>>,
    /// MusicBrainz, which the shipped checks ask what a file's own recording tag names.
    music_brainz: Option<Arc<crate::services::fingerprint::MusicBrainzClient>>,
    /// The ISRC the routing of "Started" carries, which a gate's identity asks MusicBrainz about.
    started_isrc: Option<&'static str>,
    /// A video whose whole copy the walk's preview copies hold ready from the start.
    heard_copy: Option<&'static str>,
    /// The person's own pasted AcoustID user key, which keeps a rig keyed after the owner's key is
    /// turned off. Empty pastes none.
    user_key: &'static str,
    /// The catalog's clips are fetched from the walk's own mock server.
    clip_host: bool,
    /// The length of "Started" in the walk's routing and song, in seconds, when it is not `TITLES`'s 180.
    started_seconds: Option<i32>,
    /// Search answers come only from a query that names no artist, so every hit is title-only.
    title_only: bool,
}

/// A 180 s FLAC whose sound is named, with `isrc` as its own tag.
fn named_flac(print: &str, master: &str, answer: &str, isrc: Option<&str>) -> Vec<u8> {
    flac_of(180, print, master, answer, isrc)
}

/// A FLAC of `seconds` whose sound is named, with `isrc` as its own tag.
fn flac_of(seconds: u64, print: &str, master: &str, answer: &str, isrc: Option<&str>) -> Vec<u8> {
    match isrc {
        None => {
            let mut bytes = flac_header(seconds);
            bytes.extend_from_slice(&sound_bytes(print, master, answer));
            bytes
        }
        Some(isrc) => {
            let dir = tempfile::tempdir().expect("a temp dir");
            let path = dir.path().join("tagged.flac");
            sound_flac(&path, seconds, &sound_bytes(print, master, answer), Some(isrc));
            std::fs::read(&path).expect("the tagged file")
        }
    }
}

struct Gated {
    walk: Walk,
    rig: Rig,
    printer: Arc<SoundPrinter>,
    answers: AcoustIdByPrint,
    verification: Arc<DownloadVerificationService>,
    holds: Arc<SoulseekHoldStore>,
    prefetch: Arc<PrefetchStore>,
    prefetch_dir: tempfile::TempDir,
    _dir: tempfile::TempDir,
}

/// The walk of [`build_all`], with the heart gate wired: heard samples over the fake shim printed
/// by name, the heard master decoded by name, the walk's own preview copies, and AcoustID answering
/// each print by its name with `key` (a user key, or `off`). Downloads nobody gates keep today's
/// checks with verification off; only gates judge.
async fn gated(root: &Root, source: DownloadSource, key: &'static str, peers: Vec<Peer>) -> Gated {
    gated_with(
        root,
        source,
        peers,
        Options {
            key,
            ..Default::default()
        },
    )
    .await
}

async fn gated_with(root: &Root, source: DownloadSource, peers: Vec<Peer>, options: Options) -> Gated {
    let key = options.key;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let songs: Vec<Song> = TITLES
        .iter()
        .enumerate()
        .map(|(i, (title, seconds))| {
            let length = options
                .started_seconds
                .filter(|_| *title == "Started")
                .unwrap_or(*seconds);
            let id = registry.register(SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some("Drake".into()),
                title: Some(title.to_string()),
                album: Some("Nothing Was the Same".into()),
                duration: Some(length),
                catalog_seconds: options.started_seconds.filter(|_| *title == "Started"),
                catalog_seconds_from: options
                    .started_seconds
                    .filter(|_| *title == "Started")
                    .map(|_| octo_core::soulseek::catalog_length::CatalogSource::Deezer),
                track: Some(i as i32 + 1),
                isrc: options
                    .started_isrc
                    .filter(|_| *title == "Started")
                    .map(str::to_string),
                ..Default::default()
            });
            Song {
                id: format!("ext-soulseek-{id}"),
                external_provider: Some("soulseek".into()),
                external_id: Some(id),
                title: title.to_string(),
                artist: "Drake".into(),
                album: "Nothing Was the Same".into(),
                duration: Some(length),
                track: Some(i as i32 + 1),
                ..Default::default()
            }
        })
        .collect();

    let listed: Vec<(&'static str, Value)> = peers
        .iter()
        .map(|peer| {
            (
                peer.title,
                json!({
                    "username": peer.user, "uploadSpeed": peer.speed, "queueLength": 0, "hasFreeUploadSlot": true,
                    "files": [{"filename": peer.file, "size": peer.bytes.len() as i64, "length": peer.seconds, "extension": "flac"}],
                }),
            )
        })
        .collect();
    let title_only = options.title_only;
    let slskd = FakeSlskd {
        root: root.path(),
        responses_for: Arc::new(move |text: &str| {
            listed
                .iter()
                .filter(|(title, _)| text.contains(title) && (!title_only || !text.contains("Drake")))
                .map(|(_, listing)| listing.clone())
                .collect()
        }),
        folders: Arc::new(Mutex::new(None)),
        state: Arc::new(Mutex::new(SlskdState::default())),
    };
    {
        let mut state = slskd.state.lock();
        for peer in &peers {
            state.sound.insert(peer.file.to_string(), peer.bytes.clone());
        }
    }
    let server = MockServer::builder().start().await;
    let answers = AcoustIdByPrint::default();
    Mock::given(path("/v2/lookup"))
        .respond_with(answers.clone())
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(slskd.clone())
        .mount(&server)
        .await;

    let soulseek = SoulseekSettings {
        enabled: true,
        base_url: Some(server.uri()),
        username: Some("u".into()),
        password: Some("p".into()),
        min_file_size_bytes: 0,
        album_folders: false,
        parallel_downloads: 3,
        detect_transcodes: false,
        verify_downloads: options.verify,
        acoust_id_api_key: key.into(),
        acoust_id_user_api_key: options.user_key.into(),
        download_timeout_seconds: 30,
        ..Default::default()
    };
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: soulseek.clone(),
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            download_source: source,
            heart_download_sources: vec![octo_core::settings::HeartDownloadStep {
                source: octo_core::settings::HeartDownloadSource::Soulseek,
                song_enabled: Some(true),
                album_enabled: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some(&root.path()));
    let client = SoulseekClient::with_timings(
        &soulseek,
        Timings {
            search_poll_interval: Duration::from_millis(5),
            poll_interval: Duration::from_millis(5),
            min_search_spacing: Duration::ZERO,
            ..Default::default()
        },
    );
    let metadata = FakeMetadata::default();
    for song in &songs {
        metadata.songs.lock().insert(
            ("soulseek".into(), song.external_id.clone().expect("an id")),
            song.clone(),
        );
    }
    metadata.albums.lock().insert(
        ("soulseek".into(), "album-1".into()),
        Album {
            id: "album-1".into(),
            title: "Nothing Was the Same".into(),
            artist: "Drake".into(),
            songs: songs.clone(),
            ..Default::default()
        },
    );
    let core = DownloadCore {
        settings: Arc::clone(&settings),
        local_library: options
            .library
            .clone()
            .unwrap_or_else(|| Arc::new(FakeLocalLibrary::default())),
        metadata: Arc::new(metadata),
        navidrome_identity: NavidromeIdentityService::new(Arc::clone(&settings), reqwest::Client::new()),
        history: Arc::new(DownloadHistoryService::new(root.0.path().join("history.json"))),
        notifications: Arc::new(NotificationService::new(Vec::new(), Arc::clone(&settings), None)),
    };
    let prefetch_dir = tempfile::tempdir().expect("the prefetch folder");
    let in_folder = prefetch_dir.path().to_path_buf();
    let prefetch = Arc::new(PrefetchStore::new(
        Arc::new(move || in_folder.clone()),
        octo_core::common::Clock::system(),
    ));
    let reviews = Arc::new(AskedReviews::default());
    let services = DownloadServices {
        concurrency: Some(Arc::new(DownloadConcurrency::new(Arc::clone(&settings)))),
        review_queue: Some(reviews.clone()),
        prefetched: Some(prefetch.clone() as Arc<dyn PrefetchedFiles>),
        album_gates: options.album_gates.clone(),
        id_registry: Some(Arc::clone(&registry)),
        ..Default::default()
    };
    let acoust_id = url::Url::parse(&format!("{}/", server.uri())).expect("parses");
    let acoust_id_client = match options.limiter {
        Some(limiter) => AcoustIdClient::with_built_in_key(
            Arc::new(AcoustIdRateLimitHandler::with_base_url(limiter, acoust_id)),
            Arc::clone(&settings),
            Some(crate::services::fingerprint::heart_test_support::OCTO_KEY),
        ),
        None => AcoustIdClient::new(
            Arc::new(AcoustIdRateLimitHandler::with_base_url(
                Arc::new(AcoustIdRateLimiter::new()),
                acoust_id,
            )),
            Arc::clone(&settings),
        ),
    };
    let verification = Arc::new(DownloadVerificationService::new(
        Arc::new(AudioFingerprinter::new()),
        Arc::new(acoust_id_client),
        Arc::clone(&settings),
        options.music_brainz.clone(),
        None,
    ));
    let dir = tempfile::tempdir().expect("the heard samples' folder");
    if let Some(video) = options.heard_copy {
        std::fs::create_dir_all(dir.path().join("copies")).expect("made");
        std::fs::write(
            dir.path().join("copies").join(format!("{video}.preview")),
            vec![0u8; 10],
        )
        .expect("written");
    }
    let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let rig = rig_in(dir.path(), &server.uri(), holds.clone(), 16, 64 << 20);
    let printer = Arc::new(SoundPrinter::default());
    rig.samples.use_printer(printer.clone());
    let master = Arc::new(HeardMasterCheck::new(rig.samples.clone()));
    master.use_decoder(Arc::new(SoundDecoder::default()));
    let youtube = Arc::new(YouTubeResolver::with_base_url(Some(&server.uri())));
    let rejected = Arc::new(RejectedPeerRegistry::in_memory());
    let catalog_clip = CatalogClip::new(
        Arc::new(DeezerMetadataService::with_base_url(
            Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
            settings.clone(),
            server.uri(),
        )),
        rig.samples.clone(),
        youtube.clone(),
    );
    if options.clip_host {
        let cdn = url::Url::parse(&server.uri()).expect("the shim's address");
        catalog_clip.use_clip_hosts(Arc::new(move |url: &url::Url| {
            url.host_str() == cdn.host_str() && url.port() == cdn.port()
        }));
    }
    verification.use_heart(HeartParts {
        registry: registry.clone(),
        samples: rig.samples.clone(),
        master,
        clip: Arc::new(catalog_clip),
        catalog: Arc::new(NoCatalog),
        holds: holds.clone(),
        rejected: rejected.clone(),
        picker: crate::services::soulseek::song_video_pick::VideoPicker::new(
            youtube.clone(),
            registry.clone(),
            Some(rig.samples.clone()),
            rejected.clone(),
        ),
        copies: rig.copies.clone(),
        lane: Arc::new(crate::services::fingerprint::imitation_play::ImitationLane::new()),
        checked: Arc::new(crate::services::fingerprint::checked_videos::CheckedVideos::for_tests()),
    });
    let parts = SoulseekDownloadParts {
        slskd: client,
        rejected_peers: Arc::clone(&rejected),
        verification: verification.clone(),
        youtube,
        id_registry: registry.clone(),
        soulseek_link: None,
        lidarr_imports: options.lidarr_imports.clone(),
        lidarr_fetcher: options.lidarr_fetcher.clone(),
        spotiflac: None,
        preview_copies: Some(rig.copies.clone()),
    };
    let (service, backend) = SoulseekDownloadService::build(core, services, parts);
    Gated {
        walk: Walk {
            service,
            backend,
            registry,
            slskd,
            songs,
            album_id: "album-1".into(),
            rejected,
            settings,
            reviews,
            _preview_dir: None,
            _server: server,
        },
        rig,
        printer,
        answers,
        verification,
        holds,
        prefetch,
        prefetch_dir,
        _dir: dir,
    }
}

impl Gated {
    fn started(&self) -> String {
        self.walk.songs[3].external_id.clone().expect("an id")
    }

    /// `HEARD` at `size`, whose stored whole print is `print`'s, and whose fresh stream the shim
    /// sends as `master` (at any format, unless `itag` names one).
    async fn heard_video(&self, size: u64, itag: Option<u32>, print: &str, master: &str) -> HeardRecord {
        let source = HeardSource::Video {
            id: HEARD.into(),
            size: Some(size),
            content_type: "audio/mp4".into(),
            itag,
        };
        let sample = sample_id_of(&source);
        self.rig.samples.store(
            &sample,
            &HeardPrints {
                raw: self.printer.items(print),
                compressed: "heard".into(),
                seconds: 240,
                whole: true,
                reaches_end: false,
            },
            Some(HEARD),
        );
        self.shim_streams(HEARD, None, sound_bytes(print, master, "heard"))
            .await;
        HeardRecord {
            heard_at: Utc::now(),
            source,
            sample_id: Some(sample),
            seconds: None,
            server_made: false,
        }
    }

    /// The shim's fresh `/stream` of `video` (at `itag` when named) sends `bytes`.
    async fn shim_streams(&self, video: &str, itag: Option<u32>, bytes: Vec<u8>) {
        let mut mock = Mock::given(path("/stream"))
            .and(query_param("id", video))
            .and(query_param("fresh", "1"));
        if let Some(itag) = itag {
            mock = mock.and(query_param("itag", itag.to_string()));
        }
        mock.respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(bytes, "audio/mp4"),
        )
        .with_priority(1)
        .mount(&self.walk._server)
        .await;
    }

    /// How often the shim's fresh `/stream` of `video` was asked.
    async fn fresh_streams(&self, video: &str) -> usize {
        self.walk
            ._server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/stream")
            .filter(|r| r.url.query_pairs().any(|(k, v)| k == "id" && v == video))
            .filter(|r| r.url.query_pairs().any(|(k, v)| k == "fresh" && v == "1"))
            .count()
    }

    fn batch_users(&self) -> Vec<String> {
        self.walk.slskd.batches().into_iter().map(|(u, ..)| u).collect()
    }
}

/// The heart gate of `user` for "Started", who heard `heard` and whose heard answer reads `reading`.
fn gate_of(user: &str, heard: Option<HeardRecord>, reading: HeardReading) -> HeartGate {
    HeartGate {
        user: user.into(),
        heard,
        reading,
        ..started_gate()
    }
}

/// Runs the song's acquisition for `place`'s origin and gates, from `source`.
async fn acquire_as(g: &Gated, source: DownloadSource, place: AcquisitionPlace) -> anyhow::Result<String> {
    tokio::time::timeout(
        Duration::from_secs(60),
        g.walk.service.execute_acquisition_to(
            "soulseek",
            &g.started(),
            false,
            true,
            Some(source),
            &CancellationToken::new(),
            None,
            false,
            None,
            place,
        ),
    )
    .await
    .expect("within a minute")
}

fn heart_place(gates: Vec<HeartGate>, ledger: &GateLedger) -> AcquisitionPlace {
    AcquisitionPlace {
        origin: Some(AcquisitionOrigin::Heart),
        gates,
        ledger: ledger.clone(),
        ..Default::default()
    }
}

/// A clear AcoustID answer for "Started": its catalog recording, by many submissions.
fn started_clear() -> String {
    json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": [{
        "id": "rec-started", "title": "Started", "artists": [{"name": "Drake"}],
        "duration": 180, "sources": 40,
    }]}]})
    .to_string()
}

// ---- A2 at Soulseek ------------------------------------------------------------------------------

// ---- Ids before names in the shipped checks --------------------------------------------------

/// "千葉雄喜 - 踊りたくなる", 163 s, by `sources` submissions.
fn odori(sources: i32) -> octo_core::fingerprint::AcoustIdRecording {
    octo_core::fingerprint::AcoustIdRecording {
        sources,
        duration_seconds: Some(163),
        ..octo_core::fingerprint::AcoustIdRecording::new(
            "rec-odori",
            "踊りたくなる",
            ["千葉雄喜"],
            None,
            None,
        )
    }
}

/// A 163 s file AcoustID names "rec-odori" in another script, with `recordings` in its answer.
fn named_in_another_script(recordings: Vec<octo_core::fingerprint::AcoustIdRecording>) -> VerificationResult {
    VerificationResult {
        verdict: VerificationVerdict::Inconclusive,
        reason: InconclusiveReason::OtherScript,
        recording_id: Some("rec-odori".into()),
        duration_seconds: 163,
        lookup: Some(octo_core::fingerprint::AcoustIdLookup::new(
            true,
            None,
            vec![octo_core::fingerprint::AcoustIdResult::new(1.0, recordings)],
        )),
        ..Default::default()
    }
}

/// A short silent MP3 titled "Karma" whose tags credit `artists` and `album_artists`.
fn credited_mp3(path: &std::path::Path, artists: &[&str], album_artists: &[&str]) {
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("written");
    let mut file = TagFile::open(path).expect("an MP3");
    file.set_title(Some("Karma"));
    file.set_performers(&artists.iter().map(|name| name.to_string()).collect::<Vec<_>>());
    file.set_album_artists(
        &album_artists
            .iter()
            .map(|name| name.to_string())
            .collect::<Vec<_>>(),
    );
    file.save_fixture().expect("saved");
}

/// A romanized request, "Yuki Chiba - Odoritakunaru", AcoustID naming "千葉雄喜 - 踊りたくなる" at
/// 100%. Its names neither confirm nor refuse it: it is kept unproven, so nothing is remembered
/// against it, and Review stores it as a source that disagreed, in its own words.
#[test]
fn romanized_request_against_native_names_is_kept_for_review() {
    let lookup = octo_core::fingerprint::AcoustIdLookup::new(
        true,
        None,
        vec![octo_core::fingerprint::AcoustIdResult::new(1.0, vec![odori(12)])],
    );
    let verdict = VerificationResult {
        duration_seconds: 163,
        ..DownloadVerificationService::decide(
            &lookup,
            Some("Yuki Chiba"),
            Some("Odoritakunaru"),
            0.85,
            true,
            163,
            &Takes::Any,
        )
    };
    assert_eq!(verdict.verdict, VerificationVerdict::Inconclusive);
    assert_eq!(verdict.reason, InconclusiveReason::OtherScript);
    assert!(verdict.needs_review());
    let OtherScriptSays::Settled(kept) = settle_other_script(verdict, None, None, Some(163)) else {
        panic!("kept unproven");
    };
    assert_eq!(kept.verdict, VerificationVerdict::Inconclusive);
    assert_eq!(
        kept.proof,
        octo_core::fingerprint::verification::RecordingProof::SongNotProven
    );
    let queue = crate::services::library::NoticeQueue::new();
    let song = Song {
        artist: "Yuki Chiba".into(),
        title: "Odoritakunaru".into(),
        ..Default::default()
    };
    assert!(queue.add_review("alice", "/music/odori.flac", &song, &kept));
    let entry = queue
        .for_user("alice", octo_core::settings::NoticeKind::Review)
        .remove(0);
    assert_eq!(entry.cause, InconclusiveReason::SourceDisagreed);
    assert_eq!(
        entry.reason,
        "AcoustID names it in another script ('千葉雄喜 - 踊りたくなる'); Octo could not tell whether it is this song"
    );
}

/// A file named in another script is confirmed when the song's video now is proven by its sound
/// to be that very recording, never by a proof of another video; and a stream proven to be one of
/// the asked recordings confirms it, never one proven to be another.
#[test]
fn proven_ids_confirm_other_script() {
    let verdict = named_in_another_script(vec![odori(12)]);
    let proven = octo_core::soulseek::ProvenIds {
        video: "VIDEO1".into(),
        recording: Some("rec-odori".into()),
        ..Default::default()
    };
    let OtherScriptSays::Settled(confirmed) =
        settle_other_script(verdict.clone(), Some(&proven), Some("VIDEO1"), Some(163))
    else {
        panic!("confirmed");
    };
    assert_eq!(confirmed.verdict, VerificationVerdict::Confirmed);
    assert_eq!(confirmed.recording_id.as_deref(), Some("rec-odori"));
    let OtherScriptSays::Settled(unproven) =
        settle_other_script(verdict, Some(&proven), Some("VIDEO2"), Some(163))
    else {
        panic!("kept unproven");
    };
    assert_eq!(unproven.verdict, VerificationVerdict::Inconclusive);

    let routing = SoulseekRouting {
        proven: Some(octo_core::soulseek::ProvenIds {
            video: "VIDEO1".into(),
            recording: Some("rec-r".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let identity = AskedIdentity {
        recordings: vec!["rec-r".into()],
        ..Default::default()
    };
    assert_eq!(
        proven_asked(&routing, "VIDEO1", &identity).as_deref(),
        Some("rec-r")
    );
    assert_eq!(proven_asked(&routing, "VIDEO2", &identity), None);
    assert_eq!(proven_asked(&routing, "VIDEO1", &AskedIdentity::default()), None);
}

/// The song's YouTube stream is asked about a file named in another script and never about one
/// checked by names alone; a believed stream that sounds nothing like it refuses it, and one that
/// is not believed refuses nothing.
#[test]
fn a_trusted_stream_mismatch_refuses_other_script() {
    let other_script = VerificationResult {
        verdict: VerificationVerdict::Inconclusive,
        reason: InconclusiveReason::OtherScript,
        ..Default::default()
    };
    assert!(preview_check::wanted(&other_script, true));
    let names_only = VerificationResult {
        reason: InconclusiveReason::NamesOnly,
        ..other_script
    };
    assert!(!preview_check::wanted(&names_only, false));
    let apart = preview_check::Comparison {
        bit_error: 0.45,
        offset_seconds: 0.0,
    };
    assert_eq!(preview_check::judge(&apart, true), Heard::Mismatch);
    assert_eq!(preview_check::judge(&apart, false), Heard::Unclear);
}

/// A replacement of "Drake - Started" through the walk: its own gate's R carries the song's
/// recording and artist id, and AcoustID names "Started" by another artist with an id of its own.
/// The shipped checks refuse it as not the song at all, so the peer's file is remembered for the
/// song (a refusal only one asker's gate made would be kept for that asker instead), and only for
/// this song: never for every song, nor for another song of the album.
#[tokio::test]
async fn a_replacement_refuses_a_same_title_by_another_artist() {
    let root = Root::new("octo-gate-replacement-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![peer(
            "otherartist",
            FIRST,
            named_flac("other-started", "other-master", "other-started", None),
            1_000_000,
        )],
        Options {
            key: "key",
            verify: true,
            ..Default::default()
        },
    )
    .await;
    g.answers.answer(
        "other-started",
        &json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": [{
            "id": "rec-other-started", "title": "Started",
            "artists": [{"id": "art-taylor", "name": "Taylor Swift"}],
            "duration": 180, "sources": 40,
        }]}]})
        .to_string(),
    );
    let gate = HeartGate {
        origin: AcquisitionOrigin::Replacement,
        r: Some(HeardRecording {
            ids: vec!["rec-started".into()],
            artist_ids: vec!["art-drake".into()],
            title: "Started".into(),
            artist: "Drake".into(),
            ..Default::default()
        }),
        ..import_gate(&[])
    };
    let identity =
        soulseek_gate::asked_identity(Some(AcquisitionOrigin::Replacement), std::slice::from_ref(&gate));
    assert!(identity.holds_recording("rec-started"));
    assert_eq!(identity.artist_ids, vec!["art-drake".to_string()]);
    let refused = acquire_as(
        &g,
        DownloadSource::Soulseek,
        AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Replacement),
            gates: vec![gate],
            ledger: GateLedger::default(),
            ..Default::default()
        },
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        g.answers.asked(),
        ["other-started"],
        "its own print was looked up"
    );
    let rejected = &g.walk.rejected;
    assert!(rejected.is_denied_for_song(Some(&started_scope(&g.walk)), Some("otherartist"), Some(FIRST)));
    assert!(
        !rejected.is_denied_for_song(None, Some("otherartist"), Some(FIRST)),
        "not for every song"
    );
    let intro = &g.walk.songs[0];
    let intro_scope = SongScope::of(
        "soulseek",
        intro.external_id.as_deref().expect("an id"),
        &intro.artist,
        &intro.title,
        Some(&intro.album),
        intro.duration,
    );
    assert!(!rejected.is_denied_for_song(Some(&intro_scope), Some("otherartist"), Some(FIRST)));
}

/// "Maignardi - Karma" from a search by title alone with no AcoustID answer: refused when its tags
/// name another artist, kept as it was when they name the song's, and asked about when they name
/// none. Its own artist is its ARTIST, else its ALBUMARTIST, a placeholder read as none.
#[test]
fn a_title_only_file_is_held_to_the_artist() {
    let unanswered = VerificationResult {
        reason: InconclusiveReason::LookupFailed,
        ..Default::default()
    };
    let none = AskedIdentity::default();
    assert!(matches!(
        soulseek_gate::title_only_says(
            unanswered.clone(),
            Some("Taylor Swift"),
            "Maignardi",
            "Karma",
            &none
        ),
        soulseek_gate::TitleOnlySays::Refuse(_)
    ));
    assert_eq!(
        soulseek_gate::title_only_says(unanswered.clone(), Some("Maignardi"), "Maignardi", "Karma", &none),
        soulseek_gate::TitleOnlySays::Keep(unanswered.clone())
    );
    let soulseek_gate::TitleOnlySays::Keep(asked) =
        soulseek_gate::title_only_says(unanswered.clone(), None, "Maignardi", "Karma", &none)
    else {
        panic!("kept for Review");
    };
    assert_eq!(asked.verdict, VerificationVerdict::Inconclusive);
    assert_eq!(asked.reason, InconclusiveReason::SourceDisagreed);
    assert!(asked.needs_review());
    assert_eq!(
        asked.proof,
        octo_core::fingerprint::verification::RecordingProof::SongNotProven
    );

    let dir = tempfile::tempdir().expect("a temp dir");
    let tagged = dir.path().join("tagged.mp3");
    credited_mp3(&tagged, &["Unknown Artist"], &["Taylor Swift"]);
    let tagged = tagged.to_string_lossy().into_owned();
    assert_eq!(
        soulseek_gate::own_artist(&tagged, &LabelSource::TheFile).as_deref(),
        Some("Taylor Swift")
    );
    assert_eq!(soulseek_gate::own_artist(&tagged, &LabelSource::None), None);
    let bare = dir.path().join("bare.mp3");
    credited_mp3(&bare, &[], &[]);
    assert_eq!(
        soulseek_gate::own_artist(&bare.to_string_lossy(), &LabelSource::TheFile),
        None
    );
}

/// A joiner's R never becomes the asked identity: only the gates of the download's own origin
/// count.
#[test]
fn a_joiners_r_changes_nothing() {
    let joiner = HeartGate {
        user: "anna".into(),
        r: Some(HeardRecording {
            ids: vec!["rec-joiner".into()],
            ..Default::default()
        }),
        ..started_gate()
    };
    let identity = soulseek_gate::asked_identity(
        Some(AcquisitionOrigin::Import),
        &[joiner, import_gate(&["rec-started"])],
    );
    assert_eq!(identity.recordings, vec!["rec-started".to_string()]);
    assert!(!identity.holds_recording("rec-joiner"));
}

/// A download whose R came from names alone (a request, or a replacement while MusicBrainz was
/// silent) is never confirmed by names: kept for Review, stored as a source that disagreed. An
/// ISRC still confirms it, and so do names once R has recordings.
#[test]
fn a_request_checked_by_names_only_goes_to_review() {
    let names_only = AskedIdentity {
        names_only: true,
        ..Default::default()
    };
    let confirmed = VerificationResult {
        verdict: VerificationVerdict::Confirmed,
        matched_title: Some("Started".into()),
        matched_artist: Some("Drake".into()),
        recording_id: Some("rec-started".into()),
        ..Default::default()
    };
    let asked = names_only_settled(confirmed.clone(), &names_only);
    assert_eq!(asked.verdict, VerificationVerdict::Inconclusive);
    assert_eq!(asked.reason, InconclusiveReason::NamesOnly);
    assert!(asked.needs_review());
    assert_eq!(
        asked.proof,
        octo_core::fingerprint::verification::RecordingProof::SongNotProven
    );
    let by_code = DownloadVerificationService::with_tagged_isrc(
        VerificationResult {
            verdict: VerificationVerdict::Inconclusive,
            reason: InconclusiveReason::NoEntry,
            ..confirmed.clone()
        },
        Some("USCM51400001"),
        true,
    );
    assert!(by_code.by_code);
    assert_eq!(names_only_settled(by_code.clone(), &names_only), by_code);
    // Words that mention an ISRC are no confirmation by it.
    let worded = VerificationResult {
        evidence: Some("AcoustID agrees; the ISRC was not asked".into()),
        ..confirmed.clone()
    };
    assert_eq!(
        names_only_settled(worded, &names_only).reason,
        InconclusiveReason::NamesOnly
    );
    let known = AskedIdentity {
        names_only: true,
        recordings: vec!["rec-started".into()],
        ..Default::default()
    };
    assert_eq!(names_only_settled(confirmed.clone(), &known), confirmed);
    assert_eq!(
        names_only_settled(confirmed.clone(), &AskedIdentity::default()),
        confirmed
    );
    let queue = crate::services::library::NoticeQueue::new();
    let song = Song {
        artist: "Drake".into(),
        title: "Started".into(),
        ..Default::default()
    };
    assert!(queue.add_review("alice", "/music/started.flac", &song, &asked));
    let entry = queue
        .for_user("alice", octo_core::settings::NoticeKind::Review)
        .remove(0);
    assert_eq!(entry.reason, "Checked by names only: MusicBrainz did not answer");
    assert_eq!(entry.cause, InconclusiveReason::SourceDisagreed);
}

/// The names-only R is asked of MusicBrainz once per download: a silent answer leaves it, and a
/// second file asks nothing; on another download an answer within the wait takes R's place; an
/// answer past the wait leaves R as it was.
#[tokio::test]
async fn names_only_reruns_once() {
    let names_only = || HeartGate {
        origin: AcquisitionOrigin::Request,
        r: Some(HeardRecording {
            title: "Started".into(),
            artist: "Drake".into(),
            names_only: true,
            ..Default::default()
        }),
        ..import_gate(&[])
    };
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let silent = |_: HeartGate| {
        let asked = Arc::clone(&asked);
        async move {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None::<HeardRecording>
        }
    };
    let mut gates = vec![names_only()];
    let mut done = false;
    let wait = Duration::from_millis(200);
    let first = soulseek_gate::rerun_names_only(
        &mut gates,
        Some(AcquisitionOrigin::Request),
        &mut done,
        wait,
        &silent,
    )
    .await;
    assert!(first.is_empty());
    assert!(done);
    let second = soulseek_gate::rerun_names_only(
        &mut gates,
        Some(AcquisitionOrigin::Request),
        &mut done,
        wait,
        &silent,
    )
    .await;
    assert!(second.is_empty());
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);

    let mut fresh = vec![names_only()];
    let mut fresh_done = false;
    let rebuilt = soulseek_gate::rerun_names_only(
        &mut fresh,
        Some(AcquisitionOrigin::Request),
        &mut fresh_done,
        wait,
        |_: HeartGate| async {
            Some(HeardRecording {
                ids: vec!["rec-started".into()],
                title: "Started".into(),
                artist: "Drake".into(),
                ..Default::default()
            })
        },
    )
    .await;
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(
        fresh[0].r.as_ref().map(|r| r.ids.clone()),
        Some(vec!["rec-started".to_string()])
    );

    let mut slow = vec![names_only()];
    let mut slow_done = false;
    soulseek_gate::rerun_names_only(
        &mut slow,
        Some(AcquisitionOrigin::Request),
        &mut slow_done,
        Duration::from_millis(20),
        |_: HeartGate| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Some(HeardRecording {
                ids: vec!["rec-late".into()],
                ..Default::default()
            })
        },
    )
    .await;
    assert!(
        slow[0]
            .r
            .as_ref()
            .is_some_and(|r| r.names_only && r.ids.is_empty())
    );
}

/// The first file named in another script that is not refused lands for Review only when its
/// recording can be believed and the file runs the song's catalog length; otherwise it is not
/// kept and nothing is remembered. Every other verdict passes as it is.
#[test]
fn other_script_lands_only_when_it_fits() {
    let believed = named_in_another_script(vec![odori(12)]);
    assert!(matches!(
        settle_other_script(believed.clone(), None, None, Some(165)),
        OtherScriptSays::Settled(_)
    ));
    assert!(matches!(
        settle_other_script(believed.clone(), None, None, Some(240)),
        OtherScriptSays::Drop(_)
    ));
    assert!(matches!(
        settle_other_script(believed, None, None, None),
        OtherScriptSays::Drop(_)
    ));
    let dwarfed = named_in_another_script(vec![
        odori(1),
        octo_core::fingerprint::AcoustIdRecording {
            sources: 50,
            duration_seconds: Some(163),
            ..octo_core::fingerprint::AcoustIdRecording::new("rec-bon", "盆踊り", ["千葉雄喜"], None, None)
        },
    ]);
    assert!(matches!(
        settle_other_script(dwarfed, None, None, Some(163)),
        OtherScriptSays::Drop(_)
    ));
    let plain = VerificationResult {
        reason: InconclusiveReason::NoEntry,
        ..Default::default()
    };
    assert_eq!(
        settle_other_script(plain.clone(), None, None, None),
        OtherScriptSays::Settled(plain)
    );
}

/// With Review off (the default) a file named in another script, one checked by names alone and
/// a title-only file short of agreement land with no recording tags and the row "not proven to be
/// this song".
#[test]
fn review_off_lands_unproven_files_marked() {
    let OtherScriptSays::Settled(other_script) =
        settle_other_script(named_in_another_script(vec![odori(12)]), None, None, Some(163))
    else {
        panic!("kept unproven");
    };
    let names_only = names_only_settled(
        VerificationResult {
            verdict: VerificationVerdict::Confirmed,
            recording_id: Some("rec-started".into()),
            ..Default::default()
        },
        &AskedIdentity {
            names_only: true,
            ..Default::default()
        },
    );
    let soulseek_gate::TitleOnlySays::Keep(title_only) = soulseek_gate::title_only_says(
        VerificationResult {
            reason: InconclusiveReason::LookupFailed,
            ..Default::default()
        },
        None,
        "Maignardi",
        "Karma",
        &AskedIdentity::default(),
    ) else {
        panic!("kept unproven");
    };
    for verdict in [other_script, names_only, title_only] {
        assert_eq!(
            verdict.proof.row_mark(),
            Some("not proven to be this song"),
            "{verdict:?}"
        );
        assert!(!verdict.proof.allows_recording_tags(), "{verdict:?}");
        let mut song = Song::default();
        verdict.apply_tags_to(&mut song);
        assert_eq!(song.music_brainz_recording_id, None, "{verdict:?}");
    }
}

/// The import rule reads only the gates of the download's own origin, and a replacement's only
/// when its R is the original's own recording or it is a Wrong version.
#[test]
fn import_refuses_reads_the_downloads_own_origin() {
    let joiner = HeartGate {
        user: "anna".into(),
        r: Some(HeardRecording {
            ids: vec!["rec-joiner".into()],
            ..Default::default()
        }),
        ..started_gate()
    };
    let own = import_gate(&["rec-own"]);
    let r =
        soulseek_gate::import_r(Some(AcquisitionOrigin::Import), &[joiner.clone(), own], false).expect("R");
    assert_eq!(r.ids, vec!["rec-own".to_string()]);
    assert_eq!(
        soulseek_gate::import_r(Some(AcquisitionOrigin::Import), &[joiner], false),
        None
    );
    let replacement = HeartGate {
        origin: AcquisitionOrigin::Replacement,
        ..import_gate(&["rec-catalog"])
    };
    assert_eq!(
        soulseek_gate::import_r(
            Some(AcquisitionOrigin::Replacement),
            std::slice::from_ref(&replacement),
            false
        ),
        None
    );
    assert_eq!(
        soulseek_gate::import_r(Some(AcquisitionOrigin::Replacement), &[replacement], true).map(|r| r.ids),
        Some(vec!["rec-catalog".to_string()])
    );
}

/// R ids taken from an unclear reading never become the asked recordings; their artist ids
/// still count.
#[test]
fn unclear_ids_never_join_the_asked_identity() {
    let mut unclear = import_gate(&["rec-unclear"]);
    if let Some(r) = unclear.r.as_mut() {
        r.from_unclear = true;
        r.artist_ids = vec!["art-1".into()];
    }
    let identity = soulseek_gate::asked_identity(Some(AcquisitionOrigin::Import), &[unclear]);
    assert!(identity.recordings.is_empty());
    assert_eq!(identity.artist_ids, vec!["art-1".to_string()]);
}

/// Only a hit no search with the artist also returned is title-only; such a file short of
/// agreement goes to Review, a lookup that failed included.
#[test]
fn a_hit_the_artist_query_found_is_not_title_only() {
    let hit = |user: &str| SoulseekFileHit {
        username: user.into(),
        filename: format!(r"{user}\Karma.flac"),
        ..Default::default()
    };
    let marked = title_only_hits(&[
        (false, vec![hit("both")]),
        (true, vec![hit("both"), hit("titleonly")]),
    ]);
    assert!(marked.contains(&("titleonly".to_string(), r"titleonly\Karma.flac".to_string())));
    assert!(!marked.contains(&("both".to_string(), r"both\Karma.flac".to_string())));
    assert_eq!(marked.len(), 1);
    let soulseek_gate::TitleOnlySays::Keep(asked) = soulseek_gate::title_only_says(
        VerificationResult {
            reason: InconclusiveReason::LookupFailed,
            ..Default::default()
        },
        Some("千葉雄喜"),
        "Yuki Chiba",
        "Odoritakunaru",
        &AskedIdentity::default(),
    ) else {
        panic!("kept for Review");
    };
    assert!(asked.needs_review());
}

/// With an empty heard answer only A0 or A2 can keep a file: the first peer's upload of the song,
/// another master, is not kept, and since nothing could decide which version it is it is
/// remembered as refused by nobody (a later play may still prove it); the second peer's file, the
/// very master that played, is kept as the heard master. Both are checked against one fetch of the
/// heard video, the round this pass opened.
#[tokio::test]
async fn an_empty_heard_answer_keeps_the_soulseek_file_that_passes_a2_and_not_the_one_that_fails() {
    let root = Root::new("octo-gate-a2-");
    let g = gated(
        &root,
        DownloadSource::Soulseek,
        "key",
        vec![
            peer(
                "wrongpeer",
                FIRST,
                named_flac("started", "another-master", "nothing", None),
                2_000_000,
            ),
            peer(
                "rightpeer",
                SECOND,
                named_flac("started", "heard-master", "nothing", None),
                1_000_000,
            ),
        ],
    )
    .await;
    let heard = g.heard_video(4_000_000, None, "started", "heard-master").await;
    let gate = gate_of("brandon", Some(heard), HeardReading::OnlyHeardOrMaster);
    let key = acquisition_key("soulseek", &g.started(), false);
    let gates: &dyn crate::services::common::heart_acquisition_coordinator::HeartGates =
        g.verification.as_ref();
    let round = gates.open_rounds(&key, std::slice::from_ref(&gate));
    let ledger = GateLedger::default();

    let path = acquire_as(
        &g,
        DownloadSource::Soulseek,
        heart_place(vec![gate.clone()], &ledger),
    )
    .await
    .expect("the heard master lands");
    drop(round);
    assert!(std::path::Path::new(&path).is_file(), "{path}");
    assert_eq!(g.batch_users(), names(&["wrongpeer", "rightpeer"]));
    assert_eq!(g.fresh_streams(HEARD).await, 1, "one heard copy for the round");
    assert_eq!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Heart),
        Some(GateOutcome::Accepted)
    );
    let song = g.started();
    let r = gate.r.clone().expect("R");
    assert!(
        !g.walk.rejected.is_denied(Some("wrongpeer"), Some(FIRST)),
        "never for imports"
    );
    assert!(
        !g.walk
            .rejected
            .is_denied_for_heart(&song, &r, Some("wrongpeer"), Some(FIRST)),
        "an undecided file is no refusal"
    );
    assert!(
        !g.walk
            .rejected
            .is_denied_for_heart(&song, &r, Some("rightpeer"), Some(SECOND))
    );
}

/// Three people who heard one video hearted the song: one download judges its file with each
/// person's gate in turn, each needing the heard master, and the file lands for all three. Their
/// rounds take turns at one heard-copy place, so the download never waits on itself.
#[tokio::test]
async fn three_heard_gates_needing_the_heard_master_in_one_download_finish() {
    let root = Root::new("octo-gate-three-");
    let g = gated(
        &root,
        DownloadSource::Soulseek,
        "key",
        vec![peer(
            "rightpeer",
            FIRST,
            named_flac("started", "heard-master", "nothing", None),
            1_000_000,
        )],
    )
    .await;
    let heard = g.heard_video(4_000_000, None, "started", "heard-master").await;
    let people = ["anna", "ben", "cleo"];
    let gates: Vec<HeartGate> = people
        .iter()
        .map(|user| gate_of(user, Some(heard.clone()), HeardReading::OnlyHeardOrMaster))
        .collect();
    let key = acquisition_key("soulseek", &g.started(), false);
    let builder: &dyn crate::services::common::heart_acquisition_coordinator::HeartGates =
        g.verification.as_ref();
    let rounds = builder.open_rounds(&key, &gates);
    let ledger = GateLedger::default();

    let path = acquire_as(&g, DownloadSource::Soulseek, heart_place(gates, &ledger))
        .await
        .expect("the heard master lands");
    drop(rounds);
    assert!(std::path::Path::new(&path).is_file(), "{path}");
    for user in people {
        assert_eq!(
            ledger.outcome_for(user, AcquisitionOrigin::Heart),
            Some(GateOutcome::Accepted),
            "{user}"
        );
    }
    assert_eq!(
        g.rig.samples.scratch_use().0,
        0,
        "no heard copy outlives the pass"
    );
}

/// Another upload of the heard recording that AcoustID has no entry for, and that is not the master
/// that played, is refused for the heart, though it prints like what played.
#[tokio::test]
async fn another_upload_of_the_heard_recording_with_no_acoust_id_entry_is_refused() {
    let root = Root::new("octo-gate-upload-");
    let g = gated(
        &root,
        DownloadSource::Soulseek,
        "key",
        vec![peer(
            "uploader",
            FIRST,
            named_flac("started", "another-upload", "nothing", None),
            1_000_000,
        )],
    )
    .await;
    let heard = g.heard_video(4_000_000, None, "started", "heard-master").await;
    let gate = gate_of("brandon", Some(heard), HeardReading::RStays { tag: None });
    let ledger = GateLedger::default();
    let refused = acquire_as(
        &g,
        DownloadSource::Soulseek,
        heart_place(vec![gate.clone()], &ledger),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(g.answers.asked(), ["nothing"], "its own print was looked up");
    assert_eq!(
        g.fresh_streams(HEARD).await,
        1,
        "its master was compared with what played"
    );
    assert!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Heart) != Some(GateOutcome::Accepted),
        "never kept for the heart"
    );
    assert!(g.walk.rejected.is_denied_for_heart(
        &g.started(),
        gate.r.as_ref().expect("R"),
        Some("uploader"),
        Some(FIRST)
    ));
    assert!(!g.walk.rejected.is_denied(Some("uploader"), Some(FIRST)));
}

/// A 2009 Help! heart, its heard answer read from the frozen 2009 stream: the first peer's 2015
/// mix, tagged as the 2015 mix, is refused by its own label and the next peer is tried; the second
/// peer's 2009 file is the master that played and lands.
#[tokio::test]
async fn a_2015_help_peer_is_refused_for_a_2009_heart_and_the_next_peer_is_tried() {
    let root = Root::new("octo-gate-help-");
    let g = gated(
        &root,
        DownloadSource::Soulseek,
        "key",
        vec![
            peer(
                "mix2015",
                FIRST,
                named_flac(
                    "help-2015-120",
                    "help-2015-master",
                    "help-2015-120",
                    Some("GBUM71505900"),
                ),
                2_000_000,
            ),
            peer(
                "mix2009",
                SECOND,
                named_flac(
                    "help-2009-120",
                    "help-2009-master",
                    "help-2009-120",
                    Some("GBAYE0601465"),
                ),
                1_000_000,
            ),
        ],
    )
    .await;
    let frozen = |name: &str| items_of(&gate_fixture(&format!("prints/{name}.json")));
    for name in ["help-2015-120", "help-2009-120", "help-2009-240"] {
        g.printer.register(name, frozen(name));
        g.answers.answer(name, &frozen_body(name));
    }
    let r = HeardRecording {
        ids: vec!["4416d38e-0f68-4c75-93b9-c1a793fccb49".into()],
        duplicates: vec!["4416d38e-0f68-4c75-93b9-c1a793fccb49".into()],
        isrcs: vec!["GBAYE0601465".into()],
        title: "Help! (Remastered 2009)".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    };
    let heard_answer = AcoustIdOutcome::Answered(
        parse_answer(&serde_json::from_str(&frozen_body("help-2009-240")).expect("JSON"))
            .expect("reads")
            .expect("ok"),
    );
    let reading = match read_heard_answer(&heard_answer, &r, 0.85) {
        HeardAnswerReading::RStays { tag } => HeardReading::RStays { tag },
        other => panic!("the 2009 stream for a 2009 row: {other:?}"),
    };
    let heard = g
        .heard_video(4_000_000, None, "help-2009-240", "help-2009-master")
        .await;
    let gate = HeartGate {
        r: Some(r.clone()),
        ..gate_of("brandon", Some(heard), reading)
    };
    let ledger = GateLedger::default();
    let path = acquire_as(&g, DownloadSource::Soulseek, heart_place(vec![gate], &ledger))
        .await
        .expect("the 2009 master lands");
    assert!(std::path::Path::new(&path).is_file(), "{path}");
    assert_eq!(g.batch_users(), names(&["mix2015", "mix2009"]));
    assert!(
        g.walk
            .rejected
            .is_denied_for_heart(&g.started(), &r, Some("mix2015"), Some(FIRST))
    );
    assert!(!g.walk.rejected.is_denied(Some("mix2015"), Some(FIRST)));
    let (recording, _) = octo_media::tags::tag_writer_extras::read_identity(std::path::Path::new(&path));
    assert_eq!(recording, None, "kept as heard: no recording tag claimed");
}

// ---- A0: the heard video's own stream -----------------------------------------------------------

/// Real AAC audio in mp4, as YouTube serves a stream at format 140.
fn aac_stream() -> Vec<u8> {
    let dir = tempfile::tempdir().expect("a temp dir");
    let out = dir.path().join("stream.mp4");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
        ])
        .args(["-c:a", "aac", "-b:a", "128k", "-f", "mp4"])
        .arg(&out)
        .status()
        .expect("ffmpeg runs: the gate needs it");
    assert!(made.success());
    std::fs::read(&out).expect("made")
}

/// Real MP3 audio, as Bandcamp serves a stream.
fn mp3_stream() -> Vec<u8> {
    let dir = tempfile::tempdir().expect("a temp dir");
    let out = dir.path().join("stream.mp3");
    let made = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
        ])
        .args(["-c:a", "libmp3lame", "-b:a", "128k", "-f", "mp3"])
        .arg(&out)
        .status()
        .expect("ffmpeg runs: the gate needs it");
    assert!(made.success());
    std::fs::read(&out).expect("made")
}

/// What a discovery heart keeps from the heard pinned stream, with AcoustID off.
async fn extra_stream_copy_kept(
    media_ref: &str,
    source_label: &str,
    stream: Vec<u8>,
    content_type: &str,
) -> anyhow::Result<String> {
    let root = Root::new("octo-gate-extra-");
    let g = gated(&root, DownloadSource::YouTube, "off", Vec::new()).await;
    {
        let routing = g.walk.registry.lookup(&g.started()).expect("known");
        let mut r = routing.lock();
        r.stream_ref = Some(media_ref.into());
        r.discovery_source = Some(source_label.into());
    }
    let size = stream.len() as u64;
    Mock::given(path("/stream"))
        .and(query_param("id", media_ref))
        .and(query_param("fresh", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(stream, content_type),
        )
        .with_priority(1)
        .mount(&g.walk._server)
        .await;
    let heard = HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: media_ref.into(),
            size: Some(size),
            content_type: content_type.into(),
            itag: None,
        },
        sample_id: None,
        seconds: None,
        server_made: false,
    };
    let gate = gate_of("brandon", Some(heard), HeardReading::OnlyHeardOrMaster);
    let kept = acquire_as(
        &g,
        DownloadSource::YouTube,
        heart_place(vec![gate], &GateLedger::default()),
    )
    .await;
    assert!(
        g.walk.slskd.state.lock().you_tube_downloads.is_empty(),
        "the heard stream is used, not the shim's /download"
    );
    if let Ok(path) = &kept {
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
    kept
}

/// A discovery heart whose AcoustID answer proves only what played keeps the pinned stream itself,
/// as the heard audio: SoundCloud's m4a and Bandcamp's MP3, never asked to fetch a YouTube format.
#[tokio::test]
async fn a_discovery_heart_keeps_the_pinned_stream_it_heard_with_acoustid_off() {
    let m4a = extra_stream_copy_kept("sc:123", "SoundCloud", aac_stream(), "audio/mp4")
        .await
        .expect("the SoundCloud heard stream is kept");
    assert!(m4a.ends_with(".m4a"), "{m4a}");

    let mp3 = extra_stream_copy_kept("bc:t:abc", "Bandcamp", mp3_stream(), "audio/mpeg")
        .await
        .expect("the Bandcamp heard stream is kept");
    assert!(mp3.ends_with(".mp3"), "{mp3}");
}

/// What a YouTube heart kept from the heard video's own stream, with AcoustID off: the heard video
/// heard at `heard_size` and `heard_itag`, the shim serving it at format 140 only.
async fn stream_copy_kept(heard_size: Option<u64>, heard_itag: u32) -> anyhow::Result<String> {
    let root = Root::new("octo-gate-a0-");
    let g = gated(&root, DownloadSource::YouTube, "off", Vec::new()).await;
    let stream = aac_stream();
    let size = heard_size.unwrap_or(stream.len() as u64);
    g.shim_streams(HEARD, Some(140), stream).await;
    Mock::given(path("/stream"))
        .and(query_param("id", HEARD))
        .and(query_param("fresh", "1"))
        .and(query_param("itag", "251"))
        .respond_with(
            ResponseTemplate::new(404)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(r#"{"error":"itag_unavailable","fresh":true}"#, "application/json"),
        )
        .with_priority(1)
        .mount(&g.walk._server)
        .await;
    let heard = HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: HEARD.into(),
            size: Some(size),
            content_type: "audio/mp4".into(),
            itag: Some(heard_itag),
        },
        sample_id: None,
        seconds: None,
        server_made: false,
    };
    let gate = gate_of("brandon", Some(heard), HeardReading::OnlyHeardOrMaster);
    let kept = acquire_as(
        &g,
        DownloadSource::YouTube,
        heart_place(vec![gate], &GateLedger::default()),
    )
    .await;
    assert!(
        g.walk.slskd.state.lock().you_tube_downloads.is_empty(),
        "the shim's MP3 is never the heard audio"
    );
    if let Ok(path) = &kept {
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
    kept
}

/// The heard video's own stream copy at the heard format and size is the very audio that played:
/// kept with AcoustID off, as an m4a. At another size or another format it is not the heard file,
/// and nothing is kept.
#[tokio::test]
async fn the_heard_videos_own_stream_is_kept_only_at_its_heard_format_and_size() {
    let kept = stream_copy_kept(None, 140)
        .await
        .expect("the heard stream is kept");
    assert!(kept.ends_with(".m4a"), "{kept}");

    let other_size = stream_copy_kept(Some(1), 140).await;
    assert!(other_size.is_err(), "another size: {other_size:?}");
    let other_format = stream_copy_kept(None, 251).await;
    assert!(other_format.is_err(), "another format: {other_format:?}");
}

/// What a YouTube heart keeps of the record Octo made of `HEARD` (named at size 1 and format 251,
/// so only its id names the video) with AcoustID off, the song playing `plays` now: the shim's
/// fresh stream of `HEARD`, at any format, is real AAC marked fresh, and no copy of it is stored.
/// `low_disk` puts the disk under the copies' floor.
async fn made_keep(plays: &str, low_disk: bool) -> (Root, Gated, anyhow::Result<String>) {
    made_keep_with(plays, low_disk, |_| {}).await
}

/// [`made_keep`], `prepare` run on the rig before the keep.
async fn made_keep_with(
    plays: &str,
    low_disk: bool,
    prepare: impl FnOnce(&Gated),
) -> (Root, Gated, anyhow::Result<String>) {
    let root = Root::new("octo-gate-made-");
    let g = gated(&root, DownloadSource::YouTube, "off", Vec::new()).await;
    g.walk.registry.set_you_tube_id(&g.started(), plays);
    if low_disk {
        g.rig.copies.set_disk_for_tests(1, 2);
    }
    prepare(&g);
    // A fresh fetch counts only with the shim's fresh mark, which the rig's helper sends.
    g.shim_streams(HEARD, None, aac_stream()).await;
    let made = HeardRecord {
        heard_at: Utc::now(),
        source: HeardSource::Video {
            id: HEARD.into(),
            size: Some(1),
            content_type: "audio/mp4".into(),
            itag: Some(251),
        },
        sample_id: None,
        seconds: None,
        server_made: true,
    };
    let gate = gate_of("brandon", Some(made), HeardReading::OnlyHeardOrMaster);
    let kept = acquire_as(
        &g,
        DownloadSource::YouTube,
        heart_place(vec![gate], &GateLedger::default()),
    )
    .await;
    (root, g, kept)
}

/// The keep of the version Octo plays checks the song still plays that video: the song moved on,
/// so nothing is kept and the heart runs again for the new video.
#[tokio::test]
async fn the_keep_checks_the_video() {
    let (_root, _g, kept) = made_keep("OTHERVIDEO1", false).await;
    let failure = kept.expect_err("another video plays now");
    let held = failure
        .downcast_ref::<crate::services::common::AcquisitionHeld>()
        .expect("held");
    assert_eq!(
        held.waiting_for,
        octo_core::fingerprint::heart_gate::WaitingFor::NotYetProven
    );
    assert_eq!(
        held.line,
        crate::services::common::heart_acquisition_coordinator::VIDEO_CHANGED
    );
}

/// Nobody heard particular bytes of the stream Octo made its record of: a copy of that very video
/// is kept whatever its size and format.
#[tokio::test]
async fn a_server_made_keep_takes_the_video_by_id() {
    let (_root, _g, kept) = made_keep(HEARD, false).await;
    let kept = kept.expect("the video's stream is kept");
    assert!(kept.ends_with(".m4a"), "{kept}");
    assert!(std::path::Path::new(&kept).is_file(), "{kept}");
}

/// With the disk under the copies' floor the stream goes straight into the download's incoming
/// folder and is kept from there; nothing is written to the copies.
#[tokio::test]
async fn no_room_keeps_into_the_incoming_folder() {
    let (_root, g, kept) = made_keep(HEARD, true).await;
    let kept = kept.expect("kept under the floor");
    assert!(std::path::Path::new(&kept).is_file(), "{kept}");
    assert_eq!(g.rig.copies.sizes(), (0, 0), "nothing in the copies");
}

/// The song still pins a video the person's imitation may not take (denied for the song's
/// hearts, or one they tried): the video the imitation took instead is the version Octo plays,
/// kept at once, with no run again for a video that never changed.
#[tokio::test]
async fn a_keep_of_the_video_taken_past_a_skipped_pin_is_kept_once() {
    const PIN: &str = "OTHERVIDEO1";
    let (_root, _g, kept) = made_keep_with(PIN, false, |g| {
        g.walk.rejected.deny_for_heart(
            &g.started(),
            &octo_core::fingerprint::heart_gate::HeardRecording::default(),
            Some(crate::services::fingerprint::download_verification_service::YOUTUBE_PEER),
            Some(PIN),
            "another take",
        );
    })
    .await;
    assert!(kept.expect("kept past a denied pin").ends_with(".m4a"));

    let (_root, _g, kept) = made_keep_with(PIN, false, |g| {
        g.holds.hold(crate::services::common::HeldAcquisition {
            kind: crate::services::common::HeldKind::Track,
            provider: "soulseek".into(),
            external_id: g.started(),
            requested_by: Some("brandon".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(octo_core::fingerprint::heart_gate::WaitingFor::NotYetProven),
            holders: vec![crate::services::common::Holder {
                user: "brandon".into(),
                imitation_tries: vec![PIN.into()],
                ..Default::default()
            }],
            ..Default::default()
        });
    })
    .await;
    assert!(kept.expect("kept past a tried pin").ends_with(".m4a"));

    let (_root, _g, kept) = made_keep_with(PIN, false, |g| {
        g.rig.samples.note_imitation_tries(
            &crate::services::common::heart_acquisition_coordinator::track_base_key("soulseek", &g.started()),
            "brandon",
            &[PIN.to_string()],
        );
    })
    .await;
    assert!(
        kept.expect("kept past a pin the running chain tried")
            .ends_with(".m4a")
    );

    // Nothing skips the pin: the song plays another video, and the keep checks that one.
    let (_root, _g, kept) = made_keep(PIN, false).await;
    let failure = kept.expect_err("a pin it may take is the version Octo plays");
    let held = failure
        .downcast_ref::<crate::services::common::AcquisitionHeld>()
        .expect("held");
    assert_eq!(
        held.waiting_for,
        octo_core::fingerprint::heart_gate::WaitingFor::NotYetProven
    );
    assert_eq!(
        held.line,
        crate::services::common::heart_acquisition_coordinator::VIDEO_CHANGED
    );
}

/// A YouTube video other than the one heard, which AcoustID has no entry for and which is not the
/// master that played, is refused for this heart (each such video in turn), never for every user.
#[tokio::test]
async fn another_youtube_video_with_no_clear_reading_is_refused_for_the_heart() {
    let root = Root::new("octo-gate-yt-");
    let g = gated(&root, DownloadSource::YouTube, "key", Vec::new()).await;
    {
        let mut state = g.walk.slskd.state.lock();
        state.search_videos = vec!["OTHERVIDEO1".into(), "OTHERVIDEO2".into()];
        state.download_audio = Some(sound_bytes("started", "another-master", "nothing"));
    }
    // Heard at a size the shim no longer serves: no stream copy of it, but its master for A2.
    let heard = g.heard_video(1, None, "started", "heard-master").await;
    let gate = gate_of("brandon", Some(heard), HeardReading::RStays { tag: None });
    let refused = acquire_as(
        &g,
        DownloadSource::YouTube,
        heart_place(vec![gate.clone()], &GateLedger::default()),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(g.walk.slskd.state.lock().you_tube_downloads.len(), 2);
    let song = g.started();
    let r = gate.r.clone().expect("R");
    let routing = g
        .walk
        .registry
        .resolve_song(&song, false)
        .expect("registered")
        .snapshot();
    for video in ["OTHERVIDEO1", "OTHERVIDEO2"] {
        assert!(
            g.walk
                .rejected
                .is_denied_for_heart(&song, &r, Some(YOUTUBE_PEER), Some(video)),
            "{video}"
        );
        assert!(!routing.refuses_video(video), "{video} stays for everyone else");
    }
}

// ---- Songs fetched ahead -------------------------------------------------------------------------

/// The song fetched ahead: its copy and the facts it was made ready with.
async fn fetched_ahead(g: &Gated) -> (PathBuf, HeardSource) {
    let ahead = g
        .walk
        .service
        .download_ahead(
            "soulseek",
            &g.started(),
            g.prefetch_dir.path(),
            &CancellationToken::new(),
        )
        .await
        .expect("fetched ahead");
    let crate::services::i_download_service::Ahead::Kept { path } = ahead else {
        panic!("kept ahead");
    };
    let facts: crate::services::prefetch::AheadSidecar = serde_json::from_slice(
        &std::fs::read(crate::services::prefetch::sidecar_path(&path)).expect("the facts"),
    )
    .expect("JSON");
    let copy = HeardSource::Copy {
        key: format!("soulseek:{}", g.started()),
        ready_at: facts.ready_at,
        source_file: facts.source_file,
    };
    (path, copy)
}

fn heard_copy(source: HeardSource) -> HeardRecord {
    HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: None,
        seconds: None,
        server_made: false,
    }
}

async fn ahead_walk(root: &Root, answer: &str) -> Gated {
    gated(
        root,
        DownloadSource::Soulseek,
        "key",
        vec![peer(
            "aheadpeer",
            FIRST,
            named_flac("started", "ahead-master", answer, None),
            1_000_000,
        )],
    )
    .await
}

/// The copy fetched ahead that the person heard is the very audio that played: kept with no second
/// transfer, though AcoustID has no entry for it.
#[tokio::test]
async fn a_heard_copy_fetched_ahead_is_kept_as_it_is() {
    let root = Root::new("octo-gate-ahead-");
    let g = ahead_walk(&root, "nothing").await;
    let (_, copy) = fetched_ahead(&g).await;
    assert_eq!(g.batch_users().len(), 1);
    let gate = gate_of(
        "brandon",
        Some(heard_copy(copy)),
        HeardReading::RStays { tag: None },
    );
    let ledger = GateLedger::default();
    let kept = acquire_as(&g, DownloadSource::Soulseek, heart_place(vec![gate], &ledger))
        .await
        .expect("the heard copy is kept");
    assert!(std::path::Path::new(&kept).is_file(), "{kept}");
    assert_eq!(g.batch_users().len(), 1, "no second transfer");
    assert_eq!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Heart),
        Some(GateOutcome::Accepted)
    );
}

/// A copy fetched again under the heard key is another copy than the one that played: with no clear
/// AcoustID reading it is passed over and the chain runs.
#[tokio::test]
async fn a_copy_fetched_again_under_the_heard_key_needs_a_clear_reading() {
    let root = Root::new("octo-gate-ahead-");
    let g = ahead_walk(&root, "nothing").await;
    let (_, copy) = fetched_ahead(&g).await;
    let HeardSource::Copy { key, source_file, .. } = copy else {
        unreachable!("a copy");
    };
    let earlier = HeardSource::Copy {
        key,
        ready_at: Some(Utc::now() - chrono::Duration::hours(1)),
        source_file,
    };
    let gate = gate_of(
        "brandon",
        Some(heard_copy(earlier)),
        HeardReading::RStays { tag: None },
    );
    let refused = acquire_as(
        &g,
        DownloadSource::Soulseek,
        heart_place(vec![gate], &GateLedger::default()),
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        g.batch_users().len(),
        2,
        "the chain ran after the copy was passed over"
    );
    assert!(
        g.prefetch.ready("soulseek", &g.started()).is_none(),
        "the copy is gone"
    );
}

/// Another person's copy fetched ahead is not what this person heard: it is kept for them only by
/// its own clear AcoustID reading, and passed over without one.
#[tokio::test]
async fn another_persons_copy_fetched_ahead_needs_a_clear_reading() {
    for (answer, kept) in [("clear", true), ("nothing", false)] {
        let root = Root::new("octo-gate-ahead-");
        let g = ahead_walk(&root, answer).await;
        g.answers.answer("clear", &started_clear());
        fetched_ahead(&g).await;
        let heard = g.heard_video(4_000_000, None, "started", "anna-heard").await;
        let gate = gate_of("anna", Some(heard), HeardReading::RStays { tag: None });
        let ledger = GateLedger::default();
        let got = acquire_as(&g, DownloadSource::Soulseek, heart_place(vec![gate], &ledger)).await;
        if kept {
            got.expect("kept by its own reading");
            assert_eq!(g.batch_users().len(), 1, "{answer}: no second transfer");
            assert_eq!(
                ledger.outcome_for("anna", AcquisitionOrigin::Heart),
                Some(GateOutcome::Accepted)
            );
        } else {
            assert!(got.is_err(), "{answer}: {got:?}");
            assert_eq!(g.batch_users().len(), 2, "{answer}: the chain ran");
        }
    }
}

// ---- A heart joining another origin's download --------------------------------------------------

/// A heart that joined an import's download is judged by its own gate: the import lands by its own
/// checks, and the heart counts the file as its own only when its gate passes it.
#[tokio::test]
async fn a_heart_joining_an_import_is_judged_by_its_own_gate() {
    for (master, accepted) in [("another-master", false), ("heard-master", true)] {
        let root = Root::new("octo-gate-join-");
        let g = gated(
            &root,
            DownloadSource::Soulseek,
            "key",
            vec![peer(
                "onlypeer",
                FIRST,
                named_flac("started", master, "nothing", None),
                1_000_000,
            )],
        )
        .await;
        let heard = g.heard_video(4_000_000, None, "started", "heard-master").await;
        let joiner = gate_of("anna", Some(heard), HeardReading::RStays { tag: None });
        let ledger = GateLedger::default();
        let place = AcquisitionPlace {
            origin: Some(AcquisitionOrigin::Import),
            gates: vec![import_gate(&["rec-started"]), joiner],
            ledger: ledger.clone(),
            ..Default::default()
        };
        let landed = acquire_as(&g, DownloadSource::Soulseek, place)
            .await
            .expect("the import lands by its own checks");
        assert!(std::path::Path::new(&landed).is_file(), "{landed}");
        assert_eq!(
            ledger.outcome_for("brandon", AcquisitionOrigin::Import),
            Some(GateOutcome::Accepted),
            "{master}"
        );
        let heart = ledger.outcome_for("anna", AcquisitionOrigin::Heart);
        if accepted {
            assert_eq!(heart, Some(GateOutcome::Accepted), "{master}");
            assert!(
                ledger.acceptance_for("anna", AcquisitionOrigin::Heart).is_some(),
                "{master}: which acceptance passed the joiner is recorded"
            );
        } else {
            assert!(
                matches!(heart, Some(GateOutcome::NotAccepted(_))),
                "{master}: {heart:?}"
            );
        }
        assert_eq!(
            g.fresh_streams(HEARD).await,
            1,
            "{master}: the heart's own check ran"
        );
    }
}

/// A song fetched ahead that an import keeps is judged by the gate of a heart that joined it: the
/// import keeps the copy, and the heart counts it as its own only when its own gate passes it.
#[tokio::test]
async fn a_heart_joining_an_import_of_a_song_fetched_ahead_is_judged_by_its_own_gate() {
    let root = Root::new("octo-gate-join-ahead-");
    let g = ahead_walk(&root, "nothing").await;
    fetched_ahead(&g).await;
    let heard = g.heard_video(4_000_000, None, "started", "not-the-copy").await;
    let joiner = gate_of("anna", Some(heard), HeardReading::RStays { tag: None });
    let ledger = GateLedger::default();
    let place = AcquisitionPlace {
        origin: Some(AcquisitionOrigin::Import),
        gates: vec![import_gate(&["rec-started"]), joiner],
        ledger: ledger.clone(),
        ..Default::default()
    };
    let kept = acquire_as(&g, DownloadSource::Soulseek, place)
        .await
        .expect("the import keeps the copy");
    assert!(std::path::Path::new(&kept).is_file(), "{kept}");
    assert_eq!(g.batch_users().len(), 1, "no second transfer");
    assert_eq!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Import),
        Some(GateOutcome::Accepted)
    );
    let heart = ledger.outcome_for("anna", AcquisitionOrigin::Heart);
    assert!(matches!(heart, Some(GateOutcome::NotAccepted(_))), "{heart:?}");
}

// ---- A Wait for lossless play ---------------------------------------------------------------------

/// A Wait for lossless play is queued with no gate and builds its own inside its acquisition: the
/// request's gates, none, never take its place, so the play's file is judged by it. The faster
/// peer's file, another recording by its sound, is refused, and the next peer's, the song's own
/// recording, lands as the play's.
#[tokio::test]
async fn a_wait_for_lossless_play_queued_with_no_gate_is_judged_by_the_gate_it_builds() {
    use crate::services::common::{AcquisitionTarget, TrackAcquisitionQueue};
    use crate::services::fingerprint::heart_test_support::MusicBrainzByQuestion;

    const CODE: &str = "USCM51300001";
    let music_brainz = MockServer::builder().start().await;
    let questions = MusicBrainzByQuestion::default();
    questions.code(
        CODE,
        &json!({"recordings": [{
            "id": "rec-started", "title": "Started", "length": 180_000, "disambiguation": "",
            "isrcs": [CODE], "artist-credit": [{"name": "Drake", "artist": {"id": "drake", "name": "Drake"}}],
        }]})
        .to_string(),
    );
    Mock::given(any())
        .respond_with(questions)
        .mount(&music_brainz)
        .await;
    let base = url::Url::parse(&format!("{}/ws/2/", music_brainz.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(500),
            quick,
        ),
    );
    let root = Root::new("octo-gate-lossless-play-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![
            peer(
                "wrongpeer",
                FIRST,
                named_flac("other", "other-master", "another", None),
                2_000_000,
            ),
            peer(
                "rightpeer",
                SECOND,
                named_flac("started", "started-master", "started", None),
                1_000_000,
            ),
        ],
        Options {
            key: "key",
            music_brainz: Some(client),
            started_isrc: Some(CODE),
            ..Default::default()
        },
    )
    .await;
    g.answers.answer(
        "another",
        &json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": [{
            "id": "rec-other", "title": "Another Song", "artists": [{"name": "Someone Else"}],
            "duration": 180, "sources": 40,
        }]}]})
        .to_string(),
    );
    g.answers.answer("started", &started_clear());
    // Queued as Wait for lossless queues it: a play, with no gate of its own yet.
    let queue = TrackAcquisitionQueue::new();
    let _play = queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "soulseek",
        &g.started(),
        false,
        false,
        true,
        None,
        true,
        Some("brandon"),
        false,
        None,
    );
    let request = queue.dequeue(&CancellationToken::new()).await.expect("the play");
    let place = request.place();
    assert!(place.gates.is_empty());
    let ledger = place.ledger.clone();

    // Run as the acquisition worker runs it: for the play's own requester.
    let landed = tokio::time::timeout(
        Duration::from_secs(60),
        g.walk.service.execute_acquisition_to(
            "soulseek",
            &g.started(),
            false,
            true,
            Some(DownloadSource::Soulseek),
            &CancellationToken::new(),
            Some(request.requested_by()),
            false,
            None,
            place,
        ),
    )
    .await
    .expect("within a minute")
    .expect("the song's own recording lands");
    assert!(std::path::Path::new(&landed).is_file(), "{landed}");
    assert_eq!(g.batch_users(), names(&["wrongpeer", "rightpeer"]));
    assert_eq!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Play),
        Some(GateOutcome::Accepted)
    );
}

/// MusicBrainz as `inner` answers it, with a sweep of the preview copies run as each question is
/// asked, noting whether the heard copy was still there after.
struct SweepingQuestions {
    inner: crate::services::fingerprint::heart_test_support::MusicBrainzByQuestion,
    copies: Arc<std::sync::OnceLock<Arc<crate::services::prefetch::PreviewCopies>>>,
    kept: Arc<Mutex<Vec<bool>>>,
}

impl wiremock::Respond for SweepingQuestions {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        if let Some(copies) = self.copies.get() {
            copies.drop_copy(HEARD);
            self.kept.lock().push(copies.is_ready(HEARD));
        }
        self.inner.respond(request)
    }
}

/// A Wait for lossless play's own gate is built from what its asker heard of the song, and the copy
/// of it is held from before the gate is built until the download returns: a sweep while the gate
/// is built leaves it, and it goes free once the download is over.
#[tokio::test]
async fn a_wait_for_lossless_plays_heard_copy_is_held_while_its_gate_is_built() {
    use crate::services::common::{AcquisitionTarget, TrackAcquisitionQueue};
    use crate::services::fingerprint::heart_test_support::MusicBrainzByQuestion;

    const CODE: &str = "USCM51300001";
    let music_brainz = MockServer::builder().start().await;
    let questions = MusicBrainzByQuestion::default();
    questions.code(
        CODE,
        &json!({"recordings": [{
            "id": "rec-started", "title": "Started", "length": 180_000, "disambiguation": "",
            "isrcs": [CODE], "artist-credit": [{"name": "Drake", "artist": {"id": "drake", "name": "Drake"}}],
        }]})
        .to_string(),
    );
    let copies = Arc::new(std::sync::OnceLock::new());
    let kept = Arc::new(Mutex::new(Vec::new()));
    Mock::given(any())
        .respond_with(SweepingQuestions {
            inner: questions,
            copies: copies.clone(),
            kept: kept.clone(),
        })
        .mount(&music_brainz)
        .await;
    let base = url::Url::parse(&format!("{}/ws/2/", music_brainz.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(500),
            quick,
        ),
    );
    let root = Root::new("octo-gate-lossless-heard-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![peer(
            "rightpeer",
            FIRST,
            named_flac("started", "started-master", "started", None),
            1_000_000,
        )],
        Options {
            key: "key",
            music_brainz: Some(client),
            started_isrc: Some(CODE),
            heard_copy: Some(HEARD),
            ..Default::default()
        },
    )
    .await;
    g.answers.answer("started", &started_clear());
    g.answers.answer("heard", &started_clear());
    let heard = g.heard_video(10, None, "started", "started-master").await;
    g.walk
        .registry
        .remember_heard(&g.started(), "brandon", heard, None);
    assert!(g.rig.copies.is_ready(HEARD));
    let _ = copies.set(g.rig.copies.clone());
    let queue = TrackAcquisitionQueue::new();
    let _play = queue.enqueue_as(
        Some(AcquisitionOrigin::Play),
        Vec::new(),
        &AcquisitionTarget::Shared,
        false,
        "soulseek",
        &g.started(),
        false,
        false,
        true,
        None,
        true,
        Some("brandon"),
        false,
        None,
    );
    let request = queue.dequeue(&CancellationToken::new()).await.expect("the play");

    let landed = tokio::time::timeout(
        Duration::from_secs(60),
        g.walk.service.execute_acquisition_to(
            "soulseek",
            &g.started(),
            false,
            true,
            Some(DownloadSource::Soulseek),
            &CancellationToken::new(),
            Some(request.requested_by()),
            false,
            None,
            request.place(),
        ),
    )
    .await
    .expect("within a minute");

    let kept = kept.lock().clone();
    assert!(
        !kept.is_empty(),
        "MusicBrainz was asked while the gate was built: {landed:?}"
    );
    assert!(kept.iter().all(|kept| *kept), "the sweep left the heard copy");
    assert!(!g.rig.copies.is_held(HEARD), "free once the download is over");
}

/// A Wait for lossless play's download that carries another gate of its person (their heart's) still
/// builds the play's own gate: its file is judged by the play's own gate too.
#[tokio::test]
async fn a_wait_for_lossless_play_carrying_another_gate_still_builds_its_own() {
    use crate::services::fingerprint::heart_test_support::MusicBrainzByQuestion;

    const CODE: &str = "USCM51300001";
    let music_brainz = MockServer::builder().start().await;
    let questions = MusicBrainzByQuestion::default();
    questions.code(
        CODE,
        &json!({"recordings": [{
            "id": "rec-started", "title": "Started", "length": 180_000, "disambiguation": "",
            "isrcs": [CODE], "artist-credit": [{"name": "Drake", "artist": {"id": "drake", "name": "Drake"}}],
        }]})
        .to_string(),
    );
    Mock::given(any())
        .respond_with(questions)
        .mount(&music_brainz)
        .await;
    let base = url::Url::parse(&format!("{}/ws/2/", music_brainz.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(500),
            quick,
        ),
    );
    let root = Root::new("octo-gate-lossless-joined-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![peer(
            "rightpeer",
            FIRST,
            named_flac("started", "started-master", "started", None),
            1_000_000,
        )],
        Options {
            key: "key",
            music_brainz: Some(client),
            started_isrc: Some(CODE),
            ..Default::default()
        },
    )
    .await;
    g.answers.answer("started", &started_clear());
    let ledger = GateLedger::default();
    let place = AcquisitionPlace {
        origin: Some(AcquisitionOrigin::Play),
        gates: vec![gate_of("brandon", None, HeardReading::NotHeard)],
        ledger: ledger.clone(),
        ..Default::default()
    };

    tokio::time::timeout(
        Duration::from_secs(60),
        g.walk.service.execute_acquisition_to(
            "soulseek",
            &g.started(),
            false,
            true,
            Some(DownloadSource::Soulseek),
            &CancellationToken::new(),
            Some(vec!["brandon".to_string()]),
            false,
            None,
            place,
        ),
    )
    .await
    .expect("within a minute")
    .expect("the song's own recording lands");
    assert_eq!(
        ledger.outcome_for("brandon", AcquisitionOrigin::Play),
        Some(GateOutcome::Accepted),
        "the play's own gate judged it"
    );
}

/// What the file's ISRC tag reads back as, so a tagged peer file is known to carry its label.
#[test]
fn a_named_flac_keeps_its_isrc_tag_and_its_sound() {
    let bytes = named_flac("p", "m", "a", Some("GBUM71505900"));
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("t.flac");
    std::fs::write(&path, &bytes).expect("written");
    let facts = octo_media::tags::tag_writer_extras::read_facts(&path.to_string_lossy(), true);
    assert_eq!(facts.isrcs, ["GBUM71505900"]);
    assert!(
        bytes
            .windows(b"OCTO-SOUND[p|m|a]".len())
            .any(|w| w == b"OCTO-SOUND[p|m|a]")
    );
}

// ---- The bulk turn ------------------------------------------------------------------------------

/// Octo's own key's bulk pace backed off to its outage ceiling (640 s, scaled down here to 3.2 s
/// with the floors), an import queued first and a heart behind it, one download worker: the
/// import's file cannot have its bulk turn now, so it waits in the hold path and its job ends; the
/// heart starts at once and lands while the import still waits; the import lands only once its
/// bulk turn comes.
#[tokio::test]
async fn a_heart_behind_an_import_on_a_backed_off_bulk_gap_starts_at_once_and_the_import_lands_after_its_turn()
 {
    use crate::services::common::{
        AcquisitionTarget, AcquisitionTracker, AcquisitionWorker, HeartAcquisitionCoordinator,
        HeartCoordinatorExtras, HeartGates, TrackAcquisitionQueue, TrackOutcome,
    };
    use crate::services::fingerprint::acoust_id_rate_limiter::{BusyKind, CallEnd, KeyLane, LookupClass};

    let limiter = Arc::new(
        AcoustIdRateLimiter::with_gaps(Duration::from_millis(200), Duration::from_millis(100))
            .with_jitter(|| 1.0),
    );
    let root = Root::new("octo-gate-bulk-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![
            Peer {
                title: "Intro",
                seconds: 90,
                ..peer(
                    "importpeer",
                    r"C\Drake\01 - Intro.flac",
                    flac_of(90, "intro", "intro-master", "intro", None),
                    1_000_000,
                )
            },
            peer(
                "heartpeer",
                SECOND,
                named_flac("started", "heard-master", "started", None),
                1_000_000,
            ),
        ],
        Options {
            limiter: Some(limiter.clone()),
            verify: true,
            ..Default::default()
        },
    )
    .await;
    let named = |id: &str, title: &str, seconds: i32| {
        json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": [{
            "id": id, "title": title, "artists": [{"name": "Drake"}], "duration": seconds, "sources": 40,
        }]}]})
        .to_string()
    };
    g.answers.answer("intro", &named("rec-intro", "Intro", 90));
    g.answers.answer("started", &named("rec-started", "Started", 180));
    g.answers.answer("heard", &named("rec-started", "Started", 180));
    let heard = g.heard_video(4_000_000, None, "started", "heard-master").await;
    let started = g.started();
    let intro = g.walk.songs[0].external_id.clone().expect("an id");
    assert!(g.walk.registry.remember_heard(&started, "anna", heard, None));

    let queue = Arc::new(TrackAcquisitionQueue::new());
    let coordinator = HeartAcquisitionCoordinator::new(
        g.walk.settings.clone(),
        queue.clone(),
        g.walk.service.clone(),
        Arc::new(crate::services::common::test_fakes::FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(Arc::new(AcquisitionTracker::new(
                None,
                octo_core::common::Clock::system(),
            ))),
            id_registry: Some(g.walk.registry.clone()),
            holds: Some(g.holds.clone()),
            gates: Some(g.verification.clone() as Arc<dyn HeartGates>),
            ..Default::default()
        },
    );
    let resumer = Arc::downgrade(&coordinator);
    g.verification.on_resume(Arc::new(move |key: &str| {
        if let Some(coordinator) = resumer.upgrade() {
            coordinator.resume_held(key);
        }
    }));
    let stop = CancellationToken::new();
    let worker = Arc::new(AcquisitionWorker::new(
        queue.clone(),
        g.walk.service.clone(),
        g.walk.registry.clone(),
        Arc::new(NotificationService::new(
            Vec::new(),
            g.walk.settings.clone(),
            None,
        )),
        None,
        g.walk.settings.clone(),
    ));
    tokio::spawn(worker.run(stop.clone()));

    // AcoustID failed five bulk calls in a row: the bulk pace is at its outage ceiling.
    for _ in 0..5 {
        limiter
            .permit(KeyLane::BuiltIn, LookupClass::Bulk, true)
            .await
            .expect("a turn")
            .end(CallEnd::Busy(BusyKind::Outage));
    }
    let turn = std::time::Instant::now() + Duration::from_millis(3200);
    assert_eq!(
        limiter.gap(KeyLane::BuiltIn, LookupClass::Bulk),
        Duration::from_millis(3200)
    );

    let importing = coordinator.clone();
    let import_id = intro.clone();
    let import = tokio::spawn(async move {
        importing
            .acquire_track_for(
                "soulseek",
                &import_id,
                Some("brandon"),
                None,
                &AcquisitionTarget::Shared,
                AcquisitionOrigin::Import,
                None,
            )
            .await
    });
    for _ in 0..200 {
        if queue.is_in_flight("soulseek", &intro) || !g.holds.snapshot().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let hearted = coordinator
        .acquire_track_outcome(
            "soulseek",
            &started,
            Some("anna"),
            None,
            &AcquisitionTarget::Shared,
            AcquisitionOrigin::Heart,
        )
        .await
        .expect("the heart ran");
    assert!(matches!(hearted, TrackOutcome::Landed(_)), "{hearted:?}");
    // The heart never waited for the import's bulk turn: the import still waits for it.
    assert_eq!(placed_flacs(&root), 1, "only the heart's file is placed yet");
    let held: Vec<String> = g.holds.snapshot().iter().map(|record| record.key()).collect();
    assert_eq!(held, [format!("Track:soulseek:{intro}:AcoustId")]);
    import
        .await
        .expect("joined")
        .expect("the import's job ended without an error");

    for _ in 0..1000 {
        if placed_flacs(&root) == 2 && g.holds.snapshot().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(placed_flacs(&root), 2, "the import landed after its turn");
    assert!(g.holds.snapshot().is_empty());
    assert!(std::time::Instant::now() >= turn);
    stop.cancel();
}

/// On the import rule, a conflicting-ISRC AcoustID recording whose MBID MusicBrainz merged into
/// R's recording lands; when MusicBrainz is temporarily busy (503), the conflicting-ISRC recording
/// stays refused rather than being silently accepted.
#[tokio::test]
async fn an_import_resolves_merged_recording_on_musicbrainz_and_refuses_when_mb_busy() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const MERGED_OLD: &str = "11111111-1111-4111-8111-111111111111";
    const CURRENT_R: &str = "22222222-2222-4222-8222-222222222222";
    const BUSY_OTHER: &str = "33333333-3333-4333-8333-333333333333";

    let mb = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/recording/{MERGED_OLD}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": CURRENT_R })))
        .mount(&mb)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/recording/{BUSY_OTHER}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mb)
        .await;
    let base = url::Url::parse(&format!("{}/ws/2/", mb.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let client = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(200),
            quick,
        ),
    );

    let root = Root::new("octo-import-mb-merge-");
    let g = gated_with(
        &root,
        DownloadSource::Soulseek,
        vec![peer(
            "rightpeer",
            FIRST,
            named_flac("started", "started-master", "started", None),
            1_000_000,
        )],
        Options {
            key: "key",
            verify: true,
            music_brainz: Some(client),
            ..Default::default()
        },
    )
    .await;

    // 1. Conflicting ISRC on a merged-away MBID resolves via MusicBrainz and lands.
    g.answers.answer(
        "started",
        &json!({"status": "ok", "results": [{
            "id": "result", "score": 0.97,
            "recordings": [{
                "id": MERGED_OLD,
                "title": "Started",
                "artists": [{"name": "Drake"}],
                "duration": 180,
                "sources": 12,
                "isrcs": ["USCM51400099"],
            }],
        }]})
        .to_string(),
    );
    let merged_ok = tokio::time::timeout(
        Duration::from_secs(60),
        g.walk.service.execute_acquisition_to(
            "soulseek",
            &g.started(),
            false,
            true,
            Some(DownloadSource::Soulseek),
            &CancellationToken::new(),
            None,
            false,
            None,
            AcquisitionPlace {
                origin: Some(AcquisitionOrigin::Import),
                gates: vec![import_gate(&[CURRENT_R])],
                ..Default::default()
            },
        ),
    )
    .await
    .expect("within a minute")
    .expect("merged MBID lands");
    assert!(std::path::Path::new(&merged_ok).is_file(), "{merged_ok}");

    // 2. Conflicting ISRC on an unmerged MBID when MusicBrainz answers 503 Busy stays refused.
    let root_busy = Root::new("octo-import-mb-busy-");
    let base_busy = url::Url::parse(&format!("{}/ws/2/", mb.uri())).expect("parses");
    let client_busy = Arc::new(
        crate::services::fingerprint::MusicBrainzClient::with_base_url(base_busy).with_pace(
            quick,
            Duration::from_millis(200),
            quick,
        ),
    );
    let g_busy = gated_with(
        &root_busy,
        DownloadSource::Soulseek,
        vec![peer(
            "rightpeer",
            FIRST,
            named_flac("started", "started-master", "started", None),
            1_000_000,
        )],
        Options {
            key: "key",
            verify: true,
            music_brainz: Some(client_busy),
            ..Default::default()
        },
    )
    .await;
    g_busy.answers.answer(
        "started",
        &json!({"status": "ok", "results": [{
            "id": "result", "score": 0.97,
            "recordings": [{
                "id": BUSY_OTHER,
                "title": "Started",
                "artists": [{"name": "Drake"}],
                "duration": 180,
                "sources": 12,
                "isrcs": ["USCM51400099"],
            }],
        }]})
        .to_string(),
    );
    let busy_err = tokio::time::timeout(
        Duration::from_secs(60),
        g_busy.walk.service.execute_acquisition_to(
            "soulseek",
            &g_busy.started(),
            false,
            true,
            Some(DownloadSource::Soulseek),
            &CancellationToken::new(),
            None,
            false,
            None,
            AcquisitionPlace {
                origin: Some(AcquisitionOrigin::Import),
                gates: vec![import_gate(&[CURRENT_R])],
                ..Default::default()
            },
        ),
    )
    .await
    .expect("within a minute")
    .expect_err("busy MB must not accept conflicting ISRC");
    assert!(
        busy_err.to_string().contains("another recording"),
        "expected another recording refusal, got: {busy_err:?}"
    );
}

#[path = "soulseek_album_gate_tests.rs"]
mod album;

#[path = "soulseek_keep_anyway_tests.rs"]
mod keep_anyway;

#[path = "soulseek_lidarr_gate_tests.rs"]
mod lidarr;

#[path = "soulseek_gate_keyless_tests.rs"]
mod keyless;
