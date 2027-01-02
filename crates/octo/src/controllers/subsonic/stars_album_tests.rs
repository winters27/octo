//! DownloadAlbumOnSongStar: a heart on an outside song also queues its album down the
//! album-heart chain, with the album id the song row shows the client.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use http_body_util::BodyExt;
use octo_core::settings::{DownloadSource, HeartDownloadSource, HeartDownloadStep};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::app::{AppState, TestServices};
use crate::controllers::subsonic::test_app::{NAVIDROME_OK, navidrome_json, settings};
use crate::services::common::test_fakes::{FakeDownloads, until};
use crate::services::common::{AcquisitionRequest, TrackAcquisitionQueue};
use crate::services::i_music_metadata_service::IMusicMetadataService;

struct Fixture {
    state: octo_gate_ticket::Guarded<AppState>,
    _navidrome: MockServer,
    downloads: Arc<FakeDownloads>,
    song: String,
}

impl Fixture {
    /// Teardrop, on Mezzanine. YouTube only, so the chains start at once rather than waiting
    /// out Soulseek.
    async fn new(album_on_song_star: bool, album_hearts: bool) -> Fixture {
        Self::new_with_shim(album_on_song_star, album_hearts, None).await
    }

    async fn new_with_shim(album_on_song_star: bool, album_hearts: bool, shim_url: Option<&str>) -> Fixture {
        let navidrome = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(navidrome_json(NAVIDROME_OK))
            .mount(&navidrome)
            .await;
        let mut app = settings(&navidrome.uri());
        app.subsonic.download_album_on_song_star = album_on_song_star;
        app.subsonic.heart_download_sources = vec![HeartDownloadStep {
            source: HeartDownloadSource::YouTube,
            song_enabled: Some(true),
            album_enabled: Some(album_hearts),
            ..Default::default()
        }];
        let downloads = Arc::new(FakeDownloads::default());
        let mut services = TestServices {
            download_service: Some(downloads.clone()),
            ..Default::default()
        };
        if let Some(url) = shim_url {
            services.raw_settings.push(("YouTube:ShimUrl".into(), url.into()));
        }
        let state = AppState::for_tests_with(app, services);
        let song = register_song(&state, "Teardrop", Some("Mezzanine"));
        Fixture {
            state,
            _navidrome: navidrome,
            downloads,
            song,
        }
    }

    async fn star(&self, id: &str) -> serde_json::Value {
        self.star_all(&[id]).await
    }

    /// One star carrying every id.
    async fn star_all(&self, ids: &[&str]) -> serde_json::Value {
        let ids: String = ids.iter().map(|id| format!("id={id}&")).collect();
        let request = Request::builder()
            .uri(format!(
                "/rest/star.view?{ids}u=winters&t=tok&s=salt&v=1.16.1&c=test&f=json"
            ))
            .body(Body::empty())
            .expect("a request");
        let response = star(State((*self.state).clone()), request)
            .await
            .expect("answered");
        let body = response.into_body().collect().await.expect("read").to_bytes();
        serde_json::from_slice(&body).expect("JSON")
    }

    /// The songs queued, each finished as it is taken.
    async fn queued(&self) -> Vec<String> {
        let mut ids = Vec::new();
        while let Some(request) = next_queued(&self.state.track_acquisition_queue).await {
            self.state.track_acquisition_queue.release(&request);
            request
                .completion
                .try_set_result(format!("/music/{}.flac", request.external_id));
            ids.push(request.external_id.clone());
        }
        ids
    }

    /// The albums the download service was asked for, as (provider, album id, source).
    fn albums(&self) -> Vec<(String, String, DownloadSource)> {
        self.downloads
            .album_calls
            .lock()
            .iter()
            .map(|call| (call.0.clone(), call.1.clone(), call.2))
            .collect()
    }
}

fn register_song(state: &AppState, title: &str, album: Option<&str>) -> String {
    state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Massive Attack".into()),
        title: Some(title.into()),
        album: album.map(str::to_string),
        ..Default::default()
    })
}

fn register_discovery_song(
    state: &AppState,
    title: &str,
    album: Option<&str>,
    stream_ref: &str,
    source: &str,
    album_stream_ref: Option<&str>,
) -> String {
    state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Linguistics".into()),
        title: Some(title.into()),
        album: album.map(str::to_string),
        stream_ref: Some(stream_ref.into()),
        album_stream_ref: album_stream_ref.map(str::to_string),
        discovery_source: Some(source.into()),
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..Default::default()
    })
}

/// The album id a song row on `album` shows the client.
fn album_id(state: &AppState, album: &str) -> String {
    state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        artist: Some("Massive Attack".into()),
        album: Some(album.into()),
        ..Default::default()
    })
}

async fn next_queued(queue: &TrackAcquisitionQueue) -> Option<Arc<AcquisitionRequest>> {
    tokio::time::timeout(
        Duration::from_millis(500),
        queue.dequeue(&CancellationToken::new()),
    )
    .await
    .ok()
    .flatten()
}

#[tokio::test]
async fn a_song_heart_fetches_only_the_song_by_default() {
    let fixture = Fixture::new(false, true).await;

    let reply = fixture.star(&fixture.song).await;

    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    assert_eq!(fixture.queued().await, vec![fixture.song.clone()]);
    assert!(fixture.albums().is_empty());
}

#[tokio::test]
async fn a_song_heart_also_fetches_the_rest_of_its_album_when_asked() {
    let fixture = Fixture::new(true, true).await;

    let reply = fixture.star(&fixture.song).await;

    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    // The song goes first; the album waits until it is in and shows in the library.
    let request = next_queued(&fixture.state.track_acquisition_queue)
        .await
        .expect("the song is queued");
    assert_eq!(request.external_id, fixture.song);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fixture.albums().is_empty(), "the album waits for the song");
    fixture.state.track_acquisition_queue.release(&request);
    request
        .completion
        .try_set_result(format!("/music/{}.flac", request.external_id));
    fixture
        .state
        .acquisition_tracker
        .complete("soulseek", &fixture.song, Some("nd-1"));
    until(|| !fixture.albums().is_empty()).await;
    assert_eq!(
        fixture.albums(),
        [(
            "soulseek".to_string(),
            album_id(&fixture.state, "Mezzanine"),
            DownloadSource::YouTube
        )]
    );
}

#[tokio::test]
async fn a_song_heart_leaves_the_album_alone_when_no_source_takes_album_hearts() {
    let fixture = Fixture::new(true, false).await;

    fixture.star(&fixture.song).await;

    assert_eq!(fixture.queued().await, vec![fixture.song.clone()]);
    assert!(fixture.albums().is_empty());
}

#[tokio::test]
async fn the_album_is_the_one_the_song_row_names() {
    let fixture = Fixture::new(true, true).await;
    let single = register_song(&fixture.state, "Unfinished Sympathy", None);

    assert_eq!(
        album_of_song(&fixture.state, &fixture.song),
        Some(album_id(&fixture.state, "Mezzanine"))
    );
    // A song with no album name is shown as a single named after itself.
    assert_eq!(
        album_of_song(&fixture.state, &single),
        Some(album_id(&fixture.state, "Unfinished Sympathy"))
    );
    assert_eq!(album_of_song(&fixture.state, "never-registered"), None);
}

/// Lands a queued song and closes its row, as the worker and the library would.
fn land(fixture: &Fixture, request: &Arc<AcquisitionRequest>) {
    fixture.state.track_acquisition_queue.release(request);
    request
        .completion
        .try_set_result(format!("/music/{}.flac", request.external_id));
    fixture
        .state
        .acquisition_tracker
        .complete("soulseek", &request.external_id, Some("nd-1"));
}

#[tokio::test]
async fn songs_of_one_album_hearted_together_bring_the_album_once() {
    let fixture = Fixture::new(true, true).await;
    let angel = register_song(&fixture.state, "Angel", Some("Mezzanine"));

    let reply = fixture.star_all(&[&fixture.song, &angel]).await;

    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    let queue = &fixture.state.track_acquisition_queue;
    let first = next_queued(queue).await.expect("a song is queued");
    let second = next_queued(queue).await.expect("both songs are queued");
    let mut songs = vec![first.external_id.clone(), second.external_id.clone()];
    songs.sort();
    let mut hearted = vec![fixture.song.clone(), angel.clone()];
    hearted.sort();
    assert_eq!(songs, hearted);

    // The album waits for both songs, then is walked once.
    land(&fixture, &first);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        fixture.albums().is_empty(),
        "the album waits for every hearted song"
    );
    land(&fixture, &second);
    until(|| !fixture.albums().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        fixture.albums(),
        [(
            "soulseek".to_string(),
            album_id(&fixture.state, "Mezzanine"),
            DownloadSource::YouTube
        )]
    );
}

#[tokio::test]
async fn a_song_hearted_with_its_album_brings_the_album_once() {
    let fixture = Fixture::new(true, true).await;
    let album = album_id(&fixture.state, "Mezzanine");

    let reply = fixture.star_all(&[&fixture.song, &album]).await;

    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    let request = next_queued(&fixture.state.track_acquisition_queue)
        .await
        .expect("the song is queued");
    land(&fixture, &request);
    until(|| !fixture.albums().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fixture.albums().len(), 1, "{:?}", fixture.albums());
}

#[tokio::test]
async fn disabled_heart_sources_and_external_playlists_return_clear_errors() {
    let fixture = Fixture::new(false, false).await;
    let album = album_id(&fixture.state, "Mezzanine");

    // Album downloads on heart are disabled: starring an outside album returns a clear Subsonic
    // error instead of fake 200 OK (for both `id=` and `albumId=`).
    let by_id = fixture.star(&album).await;
    assert_eq!(by_id["subsonic-response"]["status"], "failed", "{by_id}");
    assert_eq!(
        by_id["subsonic-response"]["error"]["message"],
        "Album downloads on heart are turned off on this server."
    );
    let album_param_req = Request::builder()
        .uri(format!(
            "/rest/star.view?albumId={album}&u=winters&t=tok&s=salt&v=1.16.1&c=test&f=json"
        ))
        .body(Body::empty())
        .expect("a request");
    let album_param_resp = star(State(fixture.state.clone()), album_param_req)
        .await
        .expect("answered");
    let album_param: serde_json::Value = serde_json::from_slice(
        &album_param_resp
            .into_body()
            .collect()
            .await
            .expect("read")
            .to_bytes(),
    )
    .expect("JSON");
    assert_eq!(
        album_param["subsonic-response"]["status"], "failed",
        "{album_param}"
    );
    assert_eq!(
        album_param["subsonic-response"]["error"]["message"],
        "Album downloads on heart are turned off on this server."
    );

    // Song downloads on heart turned off: starring an outside song returns a clear Subsonic error
    // instead of forwarding the unknown external ID to Navidrome.
    let no_songs = {
        let navidrome = MockServer::start().await;
        Mock::given(path("/rest/ping"))
            .respond_with(navidrome_json(NAVIDROME_OK))
            .mount(&navidrome)
            .await;
        let mut app = settings(&navidrome.uri());
        app.subsonic.heart_download_sources = vec![HeartDownloadStep {
            source: HeartDownloadSource::YouTube,
            song_enabled: Some(false),
            album_enabled: Some(true),
            ..Default::default()
        }];
        let state = AppState::for_tests(app);
        let song = register_song(&state, "Teardrop", Some("Mezzanine"));
        let req = Request::builder()
            .uri(format!(
                "/rest/star.view?id={song}&u=winters&t=tok&s=salt&v=1.16.1&c=test&f=json"
            ))
            .body(Body::empty())
            .expect("a request");
        let resp = star(State((*state).clone()), req).await.expect("answered");
        let body = resp.into_body().collect().await.expect("read").to_bytes();
        serde_json::from_slice::<serde_json::Value>(&body).expect("JSON")
    };
    assert_eq!(no_songs["subsonic-response"]["status"], "failed", "{no_songs}");
    assert_eq!(
        no_songs["subsonic-response"]["error"]["message"],
        "Song downloads on heart are turned off on this server."
    );

    // Starring an external playlist returns a clear message.
    let ext_playlist = fixture.star("pl-deezer-12345").await;
    assert_eq!(
        ext_playlist["subsonic-response"]["status"], "failed",
        "{ext_playlist}"
    );
    assert_eq!(
        ext_playlist["subsonic-response"]["error"]["message"],
        "External playlists cannot be favorited."
    );
}

#[tokio::test]
async fn a_soundcloud_heart_saves_only_the_track_and_never_guesses_an_album() {
    let fixture = Fixture::new(true, true).await;
    let song = register_discovery_song(&fixture.state, "Free Speech", None, "sc:123", "SoundCloud", None);
    let sources = fixture
        .state
        .settings
        .current()
        .subsonic
        .heart_download_sources
        .clone();

    assert_eq!(album_to_follow(&fixture.state, &sources, "item", &song), None);
    let reply = fixture.star(&song).await;
    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    assert_eq!(fixture.queued().await, vec![song.clone()]);
    assert!(fixture.albums().is_empty());
}

#[tokio::test]
async fn a_blank_album_discovery_row_does_not_fall_back_to_its_title() {
    let fixture = Fixture::new(true, true).await;
    let song = fixture.state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Tree".into()),
        title: Some("Tully".into()),
        you_tube_id: Some("vid12345678".into()),
        discovery_source: Some("YouTube Music (video)".into()),
        video_pick: SoulseekRouting::VIDEO_NAMED,
        ..Default::default()
    });
    let sources = fixture
        .state
        .settings
        .current()
        .subsonic
        .heart_download_sources
        .clone();

    assert_eq!(album_to_follow(&fixture.state, &sources, "item", &song), None);
}

#[tokio::test]
async fn a_bandcamp_heart_follows_its_album_through_the_shim() {
    let shim = MockServer::start().await;
    Mock::given(path("/bc/album"))
        .and(query_param("ref", "bc:a:def"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"title":"Free Speech EP","artist":"Linguistics & Charlie P",
                "coverArtUrl":"https://f4.bcbits.com/img/3718120825_10.jpg",
                "tracks":[
                  {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Linguistics",
                   "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                   "durationSeconds":193,"trackNumber":1},
                  {"mediaRef":"bc:t:second","albumRef":"bc:a:def","title":"In-sight",
                   "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                   "durationSeconds":208,"trackNumber":2},
                  {"mediaRef":"bc:t:third","albumRef":"bc:a:def","title":"Free Speech",
                   "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                   "durationSeconds":217,"trackNumber":3}
                ]}"#,
        ))
        .mount(&shim)
        .await;
    let fixture = Fixture::new_with_shim(true, true, Some(&shim.uri())).await;
    let song = register_discovery_song(
        &fixture.state,
        "Free Speech EP",
        Some("Free Speech EP"),
        "bc:t:abc",
        "Bandcamp",
        Some("bc:a:def"),
    );
    let sources = fixture
        .state
        .settings
        .current()
        .subsonic
        .heart_download_sources
        .clone();

    let album = album_to_follow(&fixture.state, &sources, "item", &song).expect("the album follows");
    let routing = fixture
        .state
        .external_id_registry
        .lookup(&album)
        .expect("registered")
        .snapshot();
    assert_eq!(routing.stream_ref.as_deref(), Some("bc:a:def"));

    let reply = fixture.star(&song).await;
    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    let request = next_queued(&fixture.state.track_acquisition_queue)
        .await
        .expect("the hearted track is queued");
    assert_eq!(request.external_id, song);
    land(&fixture, &request);
    until(|| !fixture.albums().is_empty()).await;
    assert_eq!(
        fixture.albums(),
        [("soulseek".to_string(), album.clone(), DownloadSource::YouTube)]
    );

    let listed = fixture
        .state
        .music_metadata
        .get_album("soulseek", &album)
        .await
        .expect("the Bandcamp album");
    assert_eq!(listed.title, "Free Speech EP");
    assert_eq!(listed.artist, "Linguistics & Charlie P");
    assert_eq!(
        listed
            .songs
            .iter()
            .map(|s| (s.title.as_str(), s.track))
            .collect::<Vec<_>>(),
        vec![
            ("Linguistics", Some(1)),
            ("In-sight", Some(2)),
            ("Free Speech", Some(3))
        ]
    );
    for (track, expected_ref) in listed.songs.iter().zip(["bc:t:abc", "bc:t:second", "bc:t:third"]) {
        let track_routing = fixture
            .state
            .external_id_registry
            .lookup(&track.id)
            .expect("track registered")
            .snapshot();
        assert_eq!(track_routing.stream_ref.as_deref(), Some(expected_ref));
    }
}

#[tokio::test]
async fn a_bandcamp_row_without_an_album_page_saves_only_the_song() {
    let fixture = Fixture::new(true, true).await;
    let song = register_discovery_song(
        &fixture.state,
        "Free Speech EP",
        Some("Free Speech EP"),
        "bc:t:abc",
        "Bandcamp",
        None,
    );
    let sources = fixture
        .state
        .settings
        .current()
        .subsonic
        .heart_download_sources
        .clone();

    assert_eq!(album_to_follow(&fixture.state, &sources, "item", &song), None);
    let reply = fixture.star(&song).await;
    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    assert_eq!(fixture.queued().await, vec![song]);
    assert!(fixture.albums().is_empty());
}

#[tokio::test]
async fn a_challenged_bandcamp_album_still_saves_the_hearted_song() {
    let shim = MockServer::start().await;
    Mock::given(path("/bc/album"))
        .respond_with(ResponseTemplate::new(404).set_body_string(r#"{"error":"bc_album_missing"}"#))
        .mount(&shim)
        .await;
    let fixture = Fixture::new_with_shim(true, true, Some(&shim.uri())).await;
    let song = register_discovery_song(
        &fixture.state,
        "Free Speech EP",
        Some("Free Speech EP"),
        "bc:t:abc",
        "Bandcamp",
        Some("bc:a:def"),
    );

    let reply = fixture.star(&song).await;
    assert_eq!(reply["subsonic-response"]["status"], "ok", "{reply}");
    assert_eq!(fixture.queued().await, vec![song.clone()]);
    let sources = fixture
        .state
        .settings
        .current()
        .subsonic
        .heart_download_sources
        .clone();
    let album = album_to_follow(&fixture.state, &sources, "item", &song).expect("album id exists");
    assert!(
        fixture
            .state
            .music_metadata
            .get_album("soulseek", &album)
            .await
            .is_none()
    );
    assert!(fixture.albums().is_empty(), "no album walk was queued");
    assert!(
        !fixture
            .state
            .heart_acquisition_coordinator
            .has_album_heart("soulseek", &album),
        "no saved album heart is left behind"
    );
}
