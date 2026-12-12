//! The stream service end to end over fakes. These pin the orchestration: snapshot order, the
//! ready pool, failures rejected and skipped, plays recorded, profiles written, and the startup
//! warm.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use bytes::Bytes;
use octo_core::models::domain::Song;
use octo_core::models::download::DownloadInfo;
use octo_core::settings::{AppSettings, DownloadSource, LastFmSettings, SubsonicSettings};
use tempfile::TempDir;
use tokio::io::AsyncWrite;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::common::test_fakes::FakeMetadata;
use crate::services::i_download_service::AudioStream;
use crate::services::library::ReplacementHandoff;
use crate::services::local::LocalLibraryService;
use crate::services::subsonic::NavidromeIdentityService;

/// Direct streams: the id's own bytes (and `padding` zeros), except for the ids that are broken.
#[derive(Default)]
struct Downloads {
    broken: Mutex<HashSet<String>>,
    asked: Mutex<Vec<(String, String)>>,
    padding: Mutex<usize>,
    /// The YouTube video every stream says it came from.
    video: Mutex<Option<String>>,
}

#[async_trait]
impl IDownloadService for Downloads {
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
        _: &CancellationToken,
        _: Option<Vec<String>>,
        _: bool,
        _: Option<Arc<ReplacementHandoff>>,
    ) -> anyhow::Result<String> {
        anyhow::bail!("not set up")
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
        provider: &str,
        id: &str,
        _: Option<&str>,
        _: Option<&crate::services::i_download_service::StreamPlay>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<DirectStreamInfo>> {
        self.asked.lock().push((provider.to_string(), id.to_string()));
        if self.broken.lock().contains(id) {
            anyhow::bail!("no peer has {id}");
        }
        let mut body = format!("<{id}>").into_bytes();
        body.resize(body.len() + *self.padding.lock(), 0);
        Ok(Some(DirectStreamInfo {
            audio_stream: Box::pin(futures::stream::iter([Ok(Bytes::from(body))])),
            content_type: "audio/flac".into(),
            content_length: None,
            quality: None,
            status_code: 200,
            content_range: None,
            video_id: self.video.lock().clone(),
            itag: None,
            seconds: None,
        }))
    }
}

/// "MP3:" and the input, with a profile when there is a target.
struct Transcoder;

#[async_trait]
impl ILastFmRadioAudioTranscoder for Transcoder {
    async fn transcode_to_mp3(
        &self,
        mut input: AudioStream,
        output: &mut (dyn AsyncWrite + Unpin + Send),
        _: i32,
        target_lufs: Option<f64>,
        _: &CancellationToken,
    ) -> anyhow::Result<Option<RadioAudioProfile>> {
        use futures::StreamExt;
        output.write_all(b"MP3:").await?;
        while let Some(chunk) = input.next().await {
            output.write_all(&chunk?).await?;
        }
        Ok(target_lufs.map(|_| RadioAudioProfile::new(-12.0, 6.0, -1.0, -4.0, 2000.0, 0.1, 6000.0)))
    }
}

/// Always starts at the same place.
struct FixedStart(usize);

impl IRadioTuneInSelector for FixedStart {
    fn start(&self, _: usize) -> usize {
        self.0
    }
}

/// A client: collects what it is sent and hangs up after `limit` bytes.
struct Client {
    received: Arc<Mutex<Vec<u8>>>,
    limit: usize,
    hang_up: CancellationToken,
}

impl AsyncWrite for Client {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buffer: &[u8]) -> Poll<std::io::Result<usize>> {
        let mut received = self.received.lock();
        received.extend_from_slice(buffer);
        if received.len() >= self.limit {
            self.hang_up.cancel();
        }
        Poll::Ready(Ok(buffer.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct Fixture {
    _dir: TempDir,
    _navidrome: MockServer,
    state: Arc<LastFmRadioStateStore>,
    sessions: Arc<LastFmRadioStreamSessionStore>,
    downloads: Arc<Downloads>,
    cache: Arc<LastFmRadioTrackCache>,
    refresh_queue: Arc<LastFmRadioRefreshQueue>,
    service: LastFmRadioStreamService,
}

/// Eight tracks: the flow picker's window of four never wraps round to the track playing.
const TITLES: [&str; 8] = ["One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight"];

async fn fixture(loudness_target: i32) -> Fixture {
    let dir = TempDir::new().unwrap();
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[]}}}"#),
        )
        .mount(&navidrome)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            ..Default::default()
        },
        last_fm: LastFmSettings {
            enable_radio: true,
            expose_radio_as_streams: true,
            radio_loudness_target_lufs: loudness_target,
            ..Default::default()
        },
        ..Default::default()
    }));
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let state = Arc::new(LastFmRadioStateStore::new(
        dir.path().join("state.json"),
        settings.clone(),
        registry.clone(),
    ));
    let metadata = Arc::new(FakeMetadata::default());
    for (index, title) in TITLES.iter().enumerate() {
        metadata.hits.lock().insert(
            (format!("Artist {index}"), title.to_string()),
            Song {
                id: format!("ext-soulseek-song-{title}"),
                artist: format!("Artist {index}"),
                title: title.to_string(),
                ..Default::default()
            },
        );
    }
    let http = reqwest::Client::new();
    let library = Arc::new(LocalLibraryService::new(
        settings.clone(),
        http.clone(),
        registry.clone(),
        NavidromeIdentityService::new(settings.clone(), http),
    ));
    let downloads = Arc::new(Downloads::default());
    let cache = Arc::new(LastFmRadioTrackCache::with_root(dir.path().join("radio")));
    let sessions = Arc::new(LastFmRadioStreamSessionStore::new());
    let refresh_queue = Arc::new(LastFmRadioRefreshQueue::new());
    let service = LastFmRadioStreamService::new(LastFmRadioStreamServiceParts {
        state: state.clone(),
        settings: settings.clone(),
        library,
        proxy: SubsonicProxyService::new(settings.clone()),
        downloads: downloads.clone(),
        transcoder: Arc::new(Transcoder),
        cache: cache.clone(),
        sessions: sessions.clone(),
        registry,
        metadata,
        queues: Arc::new(RadioQueueStore::new()),
        refresh_queue: refresh_queue.clone(),
        tune_in: Arc::new(FixedStart(0)),
        last_fm: None,
        listen_brainz: None,
        last_fm_scrobbles: None,
        recommendations: None,
    });
    state.replace_stations(
        "alice",
        &[LastFmRadioStation {
            id: "or-station".into(),
            name: "Your Radio".into(),
            owner: "alice".into(),
            personalized: true,
            tracks: TITLES
                .iter()
                .enumerate()
                .map(|(index, title)| LastFmRadioTrack {
                    artist: format!("Artist {index}"),
                    title: title.to_string(),
                    genre: Some("Rock".into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }],
    );
    Fixture {
        _dir: dir,
        _navidrome: navidrome,
        state,
        sessions,
        downloads,
        cache,
        refresh_queue,
        service,
    }
}

fn session(fixture: &Fixture) -> LastFmRadioStreamSession {
    let token = fixture
        .sessions
        .issue("alice", "or-station", [("u", "alice")], None);
    fixture.sessions.get(&token, None).unwrap()
}

#[tokio::test]
async fn a_station_streams_in_snapshot_order_and_records_what_played() {
    let fixture = fixture(-16).await;
    let session = session(&fixture);
    let hang_up = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut client = Client {
        received: received.clone(),
        limit: "MP3:<One>MP3:<Two>MP3:<Three>".len(),
        hang_up: hang_up.clone(),
    };
    fixture
        .service
        .stream(&session, &mut client, &hang_up, false)
        .await
        .expect("the stream ends when the client hangs up");

    let text = String::from_utf8(received.lock().clone()).unwrap();
    assert_eq!(text, "MP3:<One>MP3:<Two>MP3:<Three>");
    let plays = fixture.state.get_user("alice").plays;
    assert!(plays.len() >= 2, "{plays:?}");
    assert!(
        plays
            .iter()
            .all(|play| play.source == "internet-radio" && !play.is_local)
    );
    // The producer measured each track, and the sidecar carries the genre and (no Last.fm) no tags.
    let key = fixture.cache.key(
        "alice",
        "",
        fixture.state.get_user("alice").stations[0].tracks[0]
            .resolved_id
            .as_deref()
            .unwrap(),
        192,
    );
    let path = fixture.cache.get_ready_path(&key).expect("cached");
    let profile = fixture.cache.get_profile(&path).expect("a profile");
    assert_eq!(profile.genre.as_deref(), Some("Rock"));
    assert_eq!(profile.tags, Some(Vec::new()));
}

/// A failed track is rejected from the station, so the candidates the next replenishment counts
/// from are one shorter: the next pick starts at the old index in the new list, so "Four" (now
/// at the index "Five" had) is passed over.
#[tokio::test]
async fn an_unplayable_track_is_rejected_and_skipped() {
    let fixture = fixture(0).await;
    fixture.downloads.broken.lock().insert("Two".into());
    let session = session(&fixture);
    let hang_up = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut client = Client {
        received: received.clone(),
        limit: "MP3:<One>MP3:<Three>MP3:<Five>".len(),
        hang_up: hang_up.clone(),
    };
    fixture
        .service
        .stream(&session, &mut client, &hang_up, false)
        .await
        .unwrap();

    assert_eq!(
        String::from_utf8(received.lock().clone()).unwrap(),
        "MP3:<One>MP3:<Three>MP3:<Five>"
    );
    let user = fixture.state.get_user("alice");
    assert_eq!(user.unavailable_tracks.len(), 1);
    assert_eq!(user.unavailable_tracks[0].title, "Two");
    assert!(!user.stations[0].tracks.iter().any(|track| track.title == "Two"));
    // The listener's stations are refreshed to fill the gap.
    let job = fixture
        .refresh_queue
        .dequeue(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(job.username, "alice");
    // No loudness target, no profile.
    let key = fixture.cache.key(
        "alice",
        "",
        user.stations[0].tracks[0].resolved_id.as_deref().unwrap(),
        192,
    );
    let path = fixture.cache.get_ready_path(&key).unwrap();
    assert!(fixture.cache.get_profile(&path).is_none());
}

#[tokio::test]
async fn icy_metadata_names_the_track_that_is_playing() {
    let fixture = fixture(0).await;
    *fixture.downloads.padding.lock() = 7000;
    let session = session(&fixture);
    let hang_up = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut client = Client {
        received: received.clone(),
        limit: DEFAULT_INTERVAL + 1,
        hang_up: hang_up.clone(),
    };
    // Nothing is framed until 16 KiB of audio have gone out; the third track crosses it.
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        fixture.service.stream(&session, &mut client, &hang_up, true),
    )
    .await;
    assert!(result.is_ok(), "the stream ended");
    let bytes = received.lock().clone();
    let block = &bytes[DEFAULT_INTERVAL..];
    let length = block[0] as usize * 16;
    let title = String::from_utf8_lossy(&block[1..1 + length]);
    assert!(title.starts_with("StreamTitle='Artist 2 - Three';"), "{title}");
}

#[tokio::test]
async fn nothing_playable_ends_the_stream_with_the_reason() {
    let fixture = fixture(0).await;
    for title in TITLES {
        fixture.downloads.broken.lock().insert(title.into());
    }
    let session = session(&fixture);
    let hang_up = CancellationToken::new();
    let mut client = Client {
        received: Arc::new(Mutex::new(Vec::new())),
        limit: usize::MAX,
        hang_up: hang_up.clone(),
    };
    let error = fixture
        .service
        .stream(&session, &mut client, &hang_up, false)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Radio station has no cached ready track");
    // The next attempt finds the station emptied out.
    let error = fixture
        .service
        .stream(&session, &mut client, &hang_up, false)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Radio station is no longer available");
}

#[tokio::test]
async fn the_ready_pool_rotates_from_the_tune_in_start_and_the_warm_uses_external_routes() {
    let fixture = fixture(0).await;
    let result = fixture
        .service
        .warm_stored_stations("alice", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        result,
        RadioWarmupResult {
            station_count: 1,
            ready_station_count: 1,
            ready_track_count: 3,
        }
    );
    // The warm asked for the registered routes, never the listener's library.
    let asked = fixture.downloads.asked.lock().clone();
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|(provider, _)| provider == "soulseek"));

    let session = session(&fixture);
    let pool: Vec<String> = fixture
        .service
        .get_ready_pool(&session)
        .into_iter()
        .map(|item| item.track.title)
        .collect();
    assert_eq!(pool, ["One", "Two", "Three"]);
    let rotated = LastFmRadioStreamService {
        shared: Arc::new(Shared_ {
            tune_in: Arc::new(FixedStart(2)),
            ..clone_shared(&fixture.service.shared)
        }),
        ..fixture.service.clone()
    };
    let pool: Vec<String> = rotated
        .get_ready_pool(&session)
        .into_iter()
        .map(|item| item.track.title)
        .collect();
    assert_eq!(pool, ["Three", "One", "Two"]);
    let published = fixture
        .service
        .prepare_for_publication(&session, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(published.len(), 3);
}

/// The bodies of the listens `server` took.
async fn listen_bodies(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == "/1/submit-listens")
        .map(|request| String::from_utf8_lossy(&request.body).to_string())
        .collect()
}

/// A radio track's ListenBrainz listen carries the proof's recording, artists and one ISRC only
/// when the video its stream came from is the proven one; a stream of another video carries none.
#[tokio::test]
async fn the_radio_listen_carries_proven_ids_only_for_the_proven_video() {
    for (streamed, carries) in [("AAAAAAAAAA1", true), ("BBBBBBBBBB2", false)] {
        let fixture = fixture(-16).await;
        let listen_brainz = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&listen_brainz)
            .await;
        let settings = fixture.service.shared.settings.clone();
        let mut tokened = settings.current().as_ref().clone();
        tokened.listen_brainz.token = "lb-token".into();
        settings.set(tokened);
        let registry = fixture.service.shared.registry.clone();
        let one = registry.register(octo_core::soulseek::SoulseekRouting {
            kind: octo_core::soulseek::RoutingKind::Song,
            artist: Some("Artist 0".into()),
            title: Some("One".into()),
            ..Default::default()
        });
        registry.set_you_tube_id(&one, "AAAAAAAAAA1");
        assert!(registry.set_proven(
            &one,
            octo_core::soulseek::ProvenIds {
                video: "AAAAAAAAAA1".into(),
                recording: Some("rec-1".into()),
                artist_ids: vec!["artist-1".into()],
                isrcs: vec!["GBAAA0000001".into()],
            }
        ));
        let metadata = Arc::new(FakeMetadata::default());
        for (index, title) in TITLES.iter().enumerate() {
            metadata.hits.lock().insert(
                (format!("Artist {index}"), title.to_string()),
                Song {
                    id: format!("ext-soulseek-song-{title}"),
                    external_id: (index == 0).then(|| one.clone()),
                    artist: format!("Artist {index}"),
                    title: title.to_string(),
                    ..Default::default()
                },
            );
        }
        *fixture.downloads.video.lock() = Some(streamed.to_string());
        let shared = Shared_ {
            metadata: metadata.clone(),
            listen_brainz: Some(Arc::new(
                crate::services::listen_brainz::ListenBrainzService::with_parts(
                    reqwest::Client::new(),
                    &listen_brainz.uri(),
                    settings.clone(),
                ),
            )),
            ..clone_shared(&fixture.service.shared)
        };
        let service = LastFmRadioStreamService {
            resolver: LastFmRadioTrackResolver::new(
                fixture.service.proxy.clone(),
                metadata,
                shared.registry.clone(),
            ),
            shared: Arc::new(shared),
            ..fixture.service.clone()
        };
        let session = session(&fixture);
        let hang_up = CancellationToken::new();
        let mut client = Client {
            received: Arc::default(),
            limit: usize::MAX,
            hang_up: hang_up.clone(),
        };
        // The stream runs until the first track's listen arrives.
        let listened = async {
            loop {
                let found = listen_bodies(&listen_brainz)
                    .await
                    .into_iter()
                    .find(|body| body.contains(r#""track_name":"One""#));
                if let Some(body) = found {
                    hang_up.cancel();
                    return body;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let (_, body) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(service.stream(&session, &mut client, &hang_up, false), listened)
        })
        .await
        .expect("the first track's listen arrives");

        assert_eq!(
            body.contains(r#""recording_mbid":"rec-1""#),
            carries,
            "{streamed}: {body}"
        );
        assert_eq!(
            body.contains(r#""artist_mbids":["artist-1"]"#),
            carries,
            "{streamed}: {body}"
        );
        assert_eq!(
            body.contains(r#""isrc":"GBAAA0000001""#),
            carries,
            "{streamed}: {body}"
        );
    }
}

/// Continuous Radio routes external listens through ListenBrainz's paced queue (`enqueue_listen`),
/// so an HTTP 429 on the first attempt is retained and retried instead of dropped.
#[tokio::test]
async fn radio_listen_routes_through_listen_brainz_paced_queue() {
    let fixture = fixture(-16).await;
    let listen_brainz = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("X-RateLimit-Reset-In", "0.05")
                .set_body_string("rate limited"),
        )
        .up_to_n_times(1)
        .mount(&listen_brainz)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
        .mount(&listen_brainz)
        .await;

    let settings = fixture.service.shared.settings.clone();
    let mut tokened = settings.current().as_ref().clone();
    tokened.listen_brainz.token = "lb-token".into();
    settings.set(tokened);
    let metadata = Arc::new(FakeMetadata::default());
    for (index, title) in TITLES.iter().enumerate() {
        metadata.hits.lock().insert(
            (format!("Artist {index}"), title.to_string()),
            Song {
                id: format!("ext-soulseek-song-{title}"),
                artist: format!("Artist {index}"),
                title: title.to_string(),
                ..Default::default()
            },
        );
    }
    let lb_service = Arc::new(
        crate::services::listen_brainz::ListenBrainzService::with_parts(
            reqwest::Client::new(),
            &listen_brainz.uri(),
            settings.clone(),
        )
        .with_pacing(std::time::Duration::from_millis(50)),
    );
    let shared = Shared_ {
        metadata: metadata.clone(),
        listen_brainz: Some(Arc::clone(&lb_service)),
        ..clone_shared(&fixture.service.shared)
    };
    let service = LastFmRadioStreamService {
        resolver: LastFmRadioTrackResolver::new(
            fixture.service.proxy.clone(),
            metadata,
            shared.registry.clone(),
        ),
        shared: Arc::new(shared),
        ..fixture.service.clone()
    };
    let session = session(&fixture);
    let hang_up = CancellationToken::new();
    let mut client = Client {
        received: Arc::default(),
        limit: usize::MAX,
        hang_up: hang_up.clone(),
    };

    // Wait until the queue has both hit the initial 429 and retried "One" cleanly (2 POSTs).
    let retried = async {
        let mut saw_busy = false;
        loop {
            if !lb_service.is_idle() {
                saw_busy = true;
            }
            let hits: Vec<String> = listen_bodies(&listen_brainz)
                .await
                .into_iter()
                .filter(|body| body.contains(r#""track_name":"One""#))
                .collect();
            if hits.len() >= 2 {
                hang_up.cancel();
                return (saw_busy, hits.len());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    let (_, (saw_busy, attempts)) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(service.stream(&session, &mut client, &hang_up, false), retried)
    })
    .await
    .expect("radio listen retried through ListenBrainz queue");
    assert!(saw_busy, "radio listen should enter the ListenBrainz queue");
    assert!(
        attempts >= 2,
        "expected 429 retry through queue, got {attempts} attempt(s)"
    );
}

fn clone_shared(shared: &Shared_) -> Shared_ {
    Shared_ {
        state: shared.state.clone(),
        settings: shared.settings.clone(),
        library: shared.library.clone(),
        downloads: shared.downloads.clone(),
        transcoder: shared.transcoder.clone(),
        cache: shared.cache.clone(),
        sessions: shared.sessions.clone(),
        registry: shared.registry.clone(),
        metadata: shared.metadata.clone(),
        queues: shared.queues.clone(),
        refresh_queue: shared.refresh_queue.clone(),
        tune_in: shared.tune_in.clone(),
        last_fm: shared.last_fm.clone(),
        listen_brainz: shared.listen_brainz.clone(),
        last_fm_scrobbles: shared.last_fm_scrobbles.clone(),
        recommendations: shared.recommendations.clone(),
        family: shared.family.clone(),
        listening: shared.listening.clone(),
        streamed: Default::default(),
    }
}

/// A station whose kind is switched off, or radio streams switched off, is not served.
#[tokio::test]
async fn switched_off_stations_are_not_served() {
    let fixture = fixture(0).await;
    let session = session(&fixture);
    assert!(fixture.service.resolve(&session).is_some());
    fixture.service.shared.settings.set(AppSettings {
        last_fm: LastFmSettings {
            enable_radio: true,
            expose_radio_as_streams: true,
            enable_personalized_stations: false,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(fixture.service.resolve(&session).is_none());
    assert!(fixture.service.get_ready_pool(&session).is_empty());
}

/// The warmers of one service instance collapse; another instance has its own.
#[tokio::test]
async fn a_scope_warms_a_station_once() {
    let fixture = fixture(0).await;
    let session = session(&fixture);
    fixture.service.warm_ready_pool(&session);
    assert_eq!(fixture.service.pool_warmers.lock().len(), 1);
    fixture.service.warm_ready_pool(&session);
    assert_eq!(fixture.service.pool_warmers.lock().len(), 1);
    let other = fixture
        .service
        .scoped(SubsonicProxyService::new(fixture.service.shared.settings.clone()));
    assert!(other.pool_warmers.lock().is_empty());
    crate::services::common::test_fakes::until(|| fixture.service.pool_warmers.lock().is_empty()).await;
    assert_eq!(fixture.service.get_ready_pool(&session).len(), READY_POOL_SIZE);
}

/// LastFmRadioWarmupService: a persisted profile is warmed at startup without a listener, and
/// the queue holds a listener once, whatever the case of the name.
#[tokio::test]
async fn the_warmup_readies_persisted_stations_at_startup() {
    use crate::services::last_fm::last_fm_radio_warmup_service::LastFmRadioWarmupService;

    let fixture = fixture(0).await;
    let warmup = Arc::new(LastFmRadioWarmupService::new(
        fixture.service.clone(),
        fixture.state.clone(),
    ));
    assert!(!warmup.queue_user("  "));
    let stopping = CancellationToken::new();
    let run = tokio::spawn(warmup.clone().run(stopping.clone()));
    let session = session(&fixture);
    crate::services::common::test_fakes::until(|| {
        fixture.service.get_ready_pool(&session).len() == READY_POOL_SIZE
    })
    .await;
    // Taken off the queue once warmed, so it can be queued again; twice is once.
    crate::services::common::test_fakes::until(|| warmup.queue_user("Alice")).await;
    assert!(!warmup.queue_user("alice"));
    stopping.cancel();
    run.await.unwrap().unwrap();
    // The warm never records a play.
    assert!(fixture.state.get_user("alice").plays.is_empty());
}

/// The fixture's stream service with the stations' picker over a Last.fm fake whose rock chart
/// is twenty "Tag" songs, each found outside, and the station made a rock station. The fake
/// server rides along so it lives as long as the service.
async fn with_picker(
    fixture: &Fixture,
) -> (
    LastFmRadioStreamService,
    Arc<LastFmRadioRecommendationService>,
    MockServer,
) {
    let last_fm_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(|request: &wiremock::Request| {
            let method = request
                .url
                .query_pairs()
                .find(|(key, _)| key == "method")
                .map(|(_, value)| value.into_owned())
                .unwrap_or_default();
            let body = if method == "tag.gettoptracks" {
                let tracks: Vec<serde_json::Value> = (0..20)
                    .map(|index| {
                        serde_json::json!({
                            "name": format!("Tag{index}"), "duration": 180000,
                            "artist": {"name": format!("Tag Artist {index}")}
                        })
                    })
                    .collect();
                serde_json::json!({"tracks": {"track": tracks}})
            } else {
                serde_json::json!({})
            };
            ResponseTemplate::new(200).set_body_string(body.to_string())
        })
        .mount(&last_fm_server)
        .await;
    let settings = fixture.service.shared.settings.clone();
    let mut keyed = settings.current().as_ref().clone();
    keyed.last_fm.api_key = "key".into();
    settings.set(keyed);
    let metadata = Arc::new(FakeMetadata::default());
    for (index, title) in TITLES.iter().enumerate() {
        metadata.hits.lock().insert(
            (format!("Artist {index}"), title.to_string()),
            Song {
                id: format!("ext-soulseek-song-{title}"),
                artist: format!("Artist {index}"),
                title: title.to_string(),
                ..Default::default()
            },
        );
    }
    for index in 0..20 {
        metadata.hits.lock().insert(
            (format!("Tag Artist {index}"), format!("Tag{index}")),
            Song {
                id: format!("ext-soulseek-song-Tag{index}"),
                artist: format!("Tag Artist {index}"),
                title: format!("Tag{index}"),
                ..Default::default()
            },
        );
    }
    let mut station = fixture.state.get_user("alice").stations[0].clone();
    station.kind = octo_core::models::radio::LastFmRadioStationKind::Genre;
    station.seeds = vec!["rock".into()];
    fixture.state.replace_stations("alice", &[station]);
    let last_fm = Arc::new(LastFmService::with_base_url(
        settings.clone(),
        &format!("{}/", last_fm_server.uri()),
    ));
    let recommendations = Arc::new(LastFmRadioRecommendationService::new(
        last_fm,
        fixture.state.clone(),
        settings.clone(),
        None,
    ));
    let shared = Shared_ {
        metadata: metadata.clone(),
        recommendations: Some(recommendations.clone()),
        ..clone_shared(&fixture.service.shared)
    };
    let service = LastFmRadioStreamService {
        resolver: LastFmRadioTrackResolver::new(
            fixture.service.proxy.clone(),
            metadata,
            shared.registry.clone(),
        ),
        shared: Arc::new(shared),
        ..fixture.service.clone()
    };
    (service, recommendations, last_fm_server)
}

/// What a client hears from the stream until it has `limit` bytes.
async fn listen(
    service: &LastFmRadioStreamService,
    session: &LastFmRadioStreamSession,
    limit: usize,
) -> String {
    let hang_up = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::new()));
    let mut client = Client {
        received: received.clone(),
        limit,
        hang_up: hang_up.clone(),
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        service.stream(session, &mut client, &hang_up, false),
    )
    .await
    .expect("the stream ended")
    .expect("the stream ends when the client hangs up");
    String::from_utf8(received.lock().clone()).unwrap()
}

/// Past the snapshot's last song the stream goes on with new songs of the station's kind, asked
/// of the stations' picker, instead of starting again from the first song.
#[tokio::test]
async fn the_stream_goes_on_past_the_snapshot_with_new_songs() {
    let fixture = fixture(0).await;
    let (service, _, _last_fm) = with_picker(&fixture).await;

    let session = session(&fixture);
    let snapshot: String = TITLES.iter().map(|title| format!("MP3:<{title}>")).collect();
    let text = listen(&service, &session, snapshot.len() + "MP3:<Tag".len()).await;

    assert!(text.starts_with(&snapshot), "{text}");
    assert!(text[snapshot.len()..].starts_with("MP3:<Tag"), "{text}");
}

/// After a getStationSongs page served the whole snapshot, a new stream plays its first ready
/// song at once and goes straight on with new songs: the songs served lately are passed over
/// before they are prepared, never prepared and then dropped.
#[tokio::test]
async fn a_stream_after_a_served_page_plays_at_once_and_prepares_no_served_song() {
    let fixture = fixture(0).await;
    let (service, recommendations, _last_fm) = with_picker(&fixture).await;
    let station = fixture.state.get_user("alice").stations[0].clone();
    recommendations.record_station_served("alice", &station.id, station.tracks.iter().cloned());

    let session = session(&fixture);
    let text = listen(&service, &session, "MP3:<One>".len() + "MP3:<Tag".len()).await;

    assert!(text.starts_with("MP3:<One>MP3:<Tag"), "{text}");
    let asked: Vec<String> = fixture
        .downloads
        .asked
        .lock()
        .iter()
        .map(|(_, id)| id.clone())
        .collect();
    for title in &TITLES[1..] {
        assert!(
            !asked.iter().any(|id| id == title),
            "{title} was prepared: {asked:?}"
        );
    }
}

/// A song the stream could not send whole is not remembered as served by the station.
#[tokio::test]
async fn a_song_cut_off_is_not_remembered_as_served() {
    let fixture = fixture(0).await;
    let (service, recommendations, _last_fm) = with_picker(&fixture).await;
    let station = fixture.state.get_user("alice").stations[0].clone();

    let session = session(&fixture);
    let text = listen(&service, &session, "MP3:<One>MP3:<Tw".len()).await;
    assert!(text.starts_with("MP3:<One>MP3:<Tw"), "{text}");

    let served: Vec<String> = recommendations
        .station_served("alice", &station.id)
        .into_iter()
        .map(|track| track.title)
        .collect();
    assert_eq!(served, ["One"]);
}

/// Radio's resolve of a song pinned to a video its takes mark offers the video a source named as
/// no song row: the marked pin stays and is queued for the recheck. Fails if radio's video is
/// offered as the song's row: the one writer over a marked pin replaces the pin with it.
#[tokio::test]
async fn a_radio_resolve_keeps_a_marked_pin_and_queues_the_recheck() {
    let fixture = fixture(-16).await;
    let registry = fixture.service.shared.registry.clone();
    let id = registry.register(octo_core::soulseek::SoulseekRouting {
        kind: octo_core::soulseek::RoutingKind::Song,
        artist: Some("Massive Attack".into()),
        title: Some("Teardrop".into()),
        isrc: Some("GBAAA9800001".into()),
        ..Default::default()
    });
    assert!(registry.set_you_tube_id(&id, "markedtake1"));
    assert!(registry.mark_take(&id, "markedtake1", &["rec-teardrop".to_string()]));
    registry.take_rechecks();
    let metadata = Arc::new(FakeMetadata::default());
    metadata.hits.lock().insert(
        ("Massive Attack".to_string(), "Teardrop".to_string()),
        Song {
            id: id.clone(),
            artist: "Massive Attack".into(),
            title: "Teardrop".into(),
            ..Default::default()
        },
    );
    let resolver = LastFmRadioTrackResolver::new(fixture.service.proxy.clone(), metadata, registry.clone());

    let song = resolver
        .resolve(
            "Massive Attack",
            &[],
            "Teardrop",
            None,
            None,
            &IndexMap::new(),
            Some(("songrow0001", Some(330))),
        )
        .await;

    assert_eq!(song.map(|song| song.id), Some(id.clone()));
    assert_eq!(
        registry
            .peek(&id)
            .expect("registered")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("markedtake1"),
        "radio never replaces a marked pin"
    );
    assert_eq!(registry.take_rechecks(), vec![id]);
}

/// A warm that panics lets go of its station's key, so the next warm of that station runs.
#[tokio::test]
async fn a_warm_that_panics_lets_the_station_warm_again() {
    use std::sync::atomic::Ordering::SeqCst;

    use crate::services::common::test_fakes::until;

    let fixture = fixture(0).await;
    let session = session(&fixture);
    let hook = Arc::clone(&fixture.service.warm_hook);
    hook.panic.store(true, SeqCst);

    fixture.service.warm_ready_pool(&session);
    until(|| hook.runs.load(SeqCst) == 1).await;
    until(|| fixture.service.pool_warmers.lock().is_empty()).await;

    fixture.service.warm_ready_pool(&session);
    until(|| hook.runs.load(SeqCst) == 2).await;
    until(|| fixture.service.pool_warmers.lock().is_empty()).await;
    assert_eq!(fixture.service.get_ready_pool(&session).len(), READY_POOL_SIZE);
}

/// Continuous radio paces writes to the configured MP3 bitrate after the initial startup burst, so
/// an aggressively buffering client cannot consume tracks and generate scrobbles faster than
/// realtime.
#[tokio::test(start_paused = true)]
async fn continuous_radio_stream_is_paced_to_realtime_after_startup_burst() {
    let mut pacer = StreamPacer::new(128);
    let cancel = CancellationToken::new();
    let start = tokio::time::Instant::now();

    // 128 kbps = 16,000 B/s. First 10 seconds (160,000 B) burst immediately.
    pacer.wait_for(160_000, &cancel).await.expect("burst");
    assert_eq!(start.elapsed(), Duration::ZERO);

    // Next 320,000 B (20 seconds of audio) pace to 20 seconds of virtual time.
    for _ in 0..20 {
        pacer.wait_for(16_000, &cancel).await.expect("paced chunk");
    }
    assert!(
        start.elapsed() >= Duration::from_secs(19) && start.elapsed() <= Duration::from_secs(21),
        "expected ~20s pacing, got {:?}",
        start.elapsed()
    );

    // Cancelling while waiting exits promptly as OperationCanceled.
    let cancel_soon = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_soon.cancel();
    });
    let err = pacer.wait_for(160_000, &cancel).await.expect_err("cancelled");
    assert!(err.is::<OperationCanceled>());
}
