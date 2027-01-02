//! `stream` and `getCoverArt` through the app: outside playback, the sign-in check in front of
//! outside songs, plain covers for the Octo app, and a mix's cover.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use indexmap::IndexMap;
use octo_core::settings::{
    AppSettings, GeneratedPlaylistSettings, HeartDownloadSource, HeartDownloadStep, SubsonicSettings,
};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_subsonic::xml::XElement;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::caller_checks::is_first_byte_request;
use super::media::{draws_its_own_marks_in, wants_plain_cover_in};
use super::test_app::*;
use crate::services::common::listening_plays::ListeningPlays;
use crate::services::fingerprint::music_brainz_client::MusicBrainzClient;

/// Navidrome accepting every sign-in: these tests are about what plays, not who.
async fn ping_ok() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(navidrome_json(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#,
        ))
        .mount(&server)
        .await;
    server
}

fn playback_settings(url: &str, wait_for_lossless: bool, download_on_play: bool) -> AppSettings {
    let mut settings = settings(url);
    settings.subsonic = SubsonicSettings {
        wait_for_lossless_on_play: wait_for_lossless,
        download_on_play,
        ..settings.subsonic
    };
    // A play first looks at slskd's login; nothing answers there, and it must say so at once
    // (slskd's default, localhost:5030, can wait out a timeout instead; see refused_address).
    settings.soulseek.base_url = Some(format!(
        "http://{}",
        crate::services::test_support::refused_address()
    ));
    // AcoustID on, by a key of the user's own: a play's copy can be proven.
    settings.soulseek.acoust_id_api_key = "user-key".into();
    settings
}

// ---- Outside playback --------------------------------------------------------------------

#[tokio::test]
async fn external_playback_uses_you_tube_regardless_of_legacy_storage_mode() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), [1, 2, 3]);
    assert_eq!(
        downloads.stream_calls(),
        [("soulseek".to_string(), "track-id".to_string(), None)]
    );
    assert_eq!(*downloads.download_and_stream_calls.lock(), 0);
}

#[tokio::test]
async fn an_outside_song_downloads_as_it_streams() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    for uri in [
        "/rest/download?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Amperfy",
        "/rest/download.view?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Amperfy",
    ] {
        let response = get(&app, uri).await;
        assert_eq!(response.status, StatusCode::OK, "{uri}");
        assert_eq!(response.body.as_ref(), [1, 2, 3], "{uri}");
        assert_eq!(response.header("content-type"), Some("audio/mp4"), "{uri}");
    }
    assert_eq!(downloads.stream_calls().len(), 2);
}

#[tokio::test]
async fn an_outside_download_sent_as_a_form_is_the_song_too() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[4, 5],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = send(
        &app,
        Method::POST,
        "/rest/download",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Body::from("id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test"),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), [4, 5]);
}

/// Playback settings whose Lidarr takes album hearts, and song hearts too when `song_hearts`,
/// with its address and key set when `set_up`.
fn lidarr_heart_settings(url: &str, song_hearts: bool, set_up: bool) -> AppSettings {
    let mut settings = playback_settings(url, false, false);
    settings.subsonic.heart_download_sources = vec![HeartDownloadStep {
        source: HeartDownloadSource::Lidarr,
        enabled: None,
        song_enabled: Some(song_hearts),
        album_enabled: Some(true),
    }];
    if set_up {
        settings.lidarr.base_url = Some(format!(
            "http://{}",
            crate::services::test_support::refused_address()
        ));
        settings.lidarr.api_key = Some("key".into());
    }
    settings
}

/// A play of an outside song from its first byte asks ahead what a heart of it asks MusicBrainz
/// first, and only while song hearts can go to Lidarr.
#[tokio::test]
async fn a_play_warms_a_hearts_questions_only_while_song_hearts_can_go_to_lidarr() {
    let navidrome = ping_ok().await;
    for (song_hearts, set_up, warms) in [(true, true, true), (false, true, false), (true, false, false)] {
        // MusicBrainz knows nothing, so the code lookup is the warm-up's one question.
        let music_brainz = MockServer::start().await;
        let base = url::Url::parse(&format!("{}/ws/2/", music_brainz.uri())).expect("parses");
        let pace = Duration::from_millis(10);
        let client =
            Arc::new(MusicBrainzClient::with_base_url(base).with_pace(pace, Duration::from_secs(5), pace));
        let library = Arc::new(FakeLibrary::default());
        let state = state_with(
            lidarr_heart_settings(&navidrome.uri(), song_hearts, set_up),
            |inner| {
                inner.download_service = Arc::new(FakeStreams::default());
                inner.local_library = library.clone();
                inner.music_brainz = client.clone();
            },
        );
        let id = state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("The Beatles".into()),
            title: Some("Yesterday".into()),
            isrc: Some("GBAYE0601477".into()),
            ..Default::default()
        });
        library.add_external("external-track", "soulseek", &id);
        let app = app(&state);
        let uri = "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test";
        let asked = || async {
            music_brainz
                .received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .map(|request| format!("{}?{}", request.url.path(), request.url.query().unwrap_or("")))
                .collect::<Vec<String>>()
        };

        // A later range is no play.
        send(&app, Method::GET, uri, &[("Range", "bytes=100-")], Body::empty()).await;
        client.warmed_up().await;
        assert!(asked().await.is_empty(), "{song_hearts} {set_up}");

        get(&app, uri).await;
        client.warmed_up().await;
        let expected: &[&str] = if warms {
            &["/ws/2/isrc/GBAYE0601477?inc=artist-credits&fmt=json"]
        } else {
            &[]
        };
        assert_eq!(asked().await, expected, "{song_hearts} {set_up}");
    }
}

#[tokio::test]
async fn a_library_download_still_goes_to_navidromes_download() {
    let navidrome = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/rest/download"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![9, 8, 7], "audio/flac"))
        .mount(&navidrome)
        .await;
    Mock::given(any())
        .respond_with(navidrome_json(NAVIDROME_OK))
        .mount(&navidrome)
        .await;
    let downloads = Arc::new(FakeStreams::default());
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = Arc::new(FakeLibrary::default());
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/download?id=lib-1&u=alice&t=good&s=salt&v=1.16.1&c=Amperfy",
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), [9, 8, 7]);
    assert!(
        received_paths(&navidrome)
            .await
            .iter()
            .any(|path| path == "/rest/download"),
        "relayed to Navidrome's download"
    );
    assert!(downloads.stream_calls().is_empty());
}

#[tokio::test]
async fn wait_for_lossless_still_acquires_before_playback_when_enabled() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), true, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let response = tokio::spawn(async move {
        get(
            &app,
            "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
        )
        .await
    });

    let queue = state.track_acquisition_queue.clone();
    let request = tokio::time::timeout(Duration::from_secs(30), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("the stream queued an acquisition")
        .expect("a request");
    assert!(!request.is_star);
    assert!(!request.trigger_album_download);
    assert!(request.force_permanent);

    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("octo-playback.flac");
    std::fs::write(&path, [4, 5, 6]).expect("written");
    request
        .completion
        .try_set_result(path.to_string_lossy().into_owned());
    queue.release(&request);

    let response = response.await.expect("the request ran");
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), [4, 5, 6]);
    assert_eq!(response.header("content-type"), Some("audio/flac"));
    assert!(downloads.stream_calls().is_empty());
}

#[tokio::test]
async fn head_on_an_outside_song_gives_the_play_headers_without_a_body_or_a_play() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[7, 8, 9, 10],
        "audio/flac",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, true), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });

    for endpoint in ["stream", "stream.view"] {
        let url = format!("/rest/{endpoint}?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test");
        let reply = send(&app(&state), Method::HEAD, &url, &[], Body::empty()).await;

        assert_eq!(reply.status, StatusCode::OK, "{endpoint}");
        assert_eq!(reply.header("content-type"), Some("audio/flac"), "{endpoint}");
        assert!(reply.body.is_empty(), "{endpoint}");
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(state.track_acquisition_queue.waiting_plays(), 0);
    let relayed: Vec<String> = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert!(
        !relayed.iter().any(|path| path.starts_with("/rest/stream")),
        "{relayed:?}"
    );
}

#[tokio::test]
async fn head_on_a_library_song_is_relayed_to_navidrome() {
    let navidrome = ping_ok().await;
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |_| {});

    let reply = send(
        &app(&state),
        Method::HEAD,
        "/rest/stream?id=library-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
        &[],
        Body::empty(),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK);
    let relayed: Vec<(String, String)> = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_string()))
        .collect();
    assert!(
        relayed.contains(&("HEAD".to_string(), "/rest/stream".to_string())),
        "{relayed:?}"
    );
}

#[tokio::test]
async fn streaming_an_outside_song_queues_its_download_only_from_the_first_byte() {
    for (range, waiting) in [(None, 1), (Some("bytes=0-"), 1), (Some("bytes=4096-"), 0)] {
        let navidrome = ping_ok().await;
        let downloads = Arc::new(FakeStreams::streaming(
            "soulseek",
            "track-id",
            &[1, 2, 3],
            "audio/mp4",
        ));
        let library = Arc::new(FakeLibrary::with_external(
            "external-track",
            "soulseek",
            "track-id",
        ));
        let state = state_with(playback_settings(&navidrome.uri(), false, true), |inner| {
            inner.download_service = downloads.clone();
            inner.local_library = library.clone();
        });
        let headers: Vec<(&str, &str)> = range.map(|r| ("Range", r)).into_iter().collect();

        let response = send(
            &app(&state),
            Method::GET,
            "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
            &headers,
            Body::empty(),
        )
        .await;

        assert_eq!(response.status, StatusCode::OK, "{range:?}");
        // The play is queued behind a look at slskd's login, which the request does not wait
        // for, so give it a moment.
        for _ in 0..100 {
            if state.track_acquisition_queue.waiting_plays() == waiting && waiting > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            state.track_acquisition_queue.waiting_plays(),
            waiting,
            "{range:?}"
        );
    }
}

/// The play's player key names the client behind the proxy, not the proxy.
#[tokio::test]
async fn listen_first_keys_a_play_by_the_client_behind_the_proxy() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let mut settings = playback_settings(&navidrome.uri(), false, true);
    settings.subsonic.download_on_play_after_seconds = 30;
    let state = state_with(settings, |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let listening = state.heart_acquisition_coordinator.listening();
    let player =
        |client: &str| ListeningPlays::player_key("alice", Some(client.parse().expect("an address")), "test");
    let mut request = axum::http::Request::builder()
        .method(Method::GET)
        .uri("/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test")
        .header("X-Forwarded-For", "198.51.100.7")
        .body(Body::empty())
        .expect("a request");
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo::<std::net::SocketAddr>(
            "127.0.0.1:50000".parse().expect("an address"),
        ));
    let response = tower::ServiceExt::oneshot(app.clone(), request)
        .await
        .expect("infallible");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        listening.waiting_song(&player("198.51.100.7")).as_deref(),
        Some("external-track")
    );
    assert!(listening.waiting_song(&player("127.0.0.1")).is_none());
}

#[tokio::test]
async fn listen_first_holds_the_plays_download_until_the_player_starts_another_song() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let mut settings = playback_settings(&navidrome.uri(), false, true);
    settings.subsonic.download_on_play_after_seconds = 30;
    let state = state_with(settings, |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let listening = state.heart_acquisition_coordinator.listening();
    let player = ListeningPlays::player_key("alice", None, "test");

    let response = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(listening.waiting_song(&player).as_deref(), Some("external-track"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        state.track_acquisition_queue.waiting_plays(),
        0,
        "not before it is listened to"
    );

    // A later range of the same song, a download and another app's stream are not this player
    // starting another song.
    send(
        &app,
        Method::GET,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
        &[("Range", "bytes=4096-")],
        Body::empty(),
    )
    .await;
    get(
        &app,
        "/rest/download?id=library-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;
    get(
        &app,
        "/rest/stream?id=library-track&u=alice&t=good&s=salt&v=1.16.1&c=other",
    )
    .await;
    assert_eq!(listening.waiting_song(&player).as_deref(), Some("external-track"));

    get(
        &app,
        "/rest/stream?id=library-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;
    assert!(
        listening.waiting_song(&player).is_none(),
        "another song started first"
    );
}

#[test]
fn only_a_request_from_the_first_byte_is_a_play() {
    for (method, range, play) in [
        ("GET", None, true),
        ("GET", Some(""), true),
        ("GET", Some("bytes=0-"), true),
        ("GET", Some("bytes=0-1"), true),
        ("GET", Some("bytes=10-20"), false),
        ("HEAD", None, false),
    ] {
        assert_eq!(is_first_byte_request(method, range), play, "{method} {range:?}");
    }
}

#[tokio::test]
async fn report_playback_marked_feeds_wait_answers_json_and_xml_and_never_relays() {
    let navidrome = MockServer::start().await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/ping"))
        .and(wiremock::matchers::query_param("t", "good"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "subsonic-response": { "status": "ok", "version": "1.16.1" }
        })))
        .mount(&navidrome)
        .await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/ping"))
        .and(wiremock::matchers::query_param("t", "bad"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "subsonic-response": {
                "status": "failed",
                "version": "1.16.1",
                "error": { "code": 40, "message": "Wrong username or password" }
            }
        })))
        .mount(&navidrome)
        .await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/reportPlayback"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "subsonic-response": { "status": "ok", "version": "1.16.1" }
        })))
        .mount(&navidrome)
        .await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let mut settings = playback_settings(&navidrome.uri(), false, true);
    settings.subsonic.download_on_play_after_seconds = 30;
    let state = state_with(settings, |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let listening = state.heart_acquisition_coordinator.listening();
    let clock = listening.hand_clock();

    // Open marked stream with octoBeats=1 & octoPlay=e1.0.
    let res = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo&octoPlay=e1.0&octoBeats=1",
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);

    // Bad credentials on marked report: touches nothing, returns 200 with octoListening: false (no 500).
    let bad = get(
        &app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=0&octoPlay=e1.0&octoBeats=1&f=json&u=alice&t=bad&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(bad.status, StatusCode::OK);
    assert_eq!(
        bad.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","octoListening":false}}"#
    );

    // Valid marked JSON report returns exact top-level octoListening: true.
    let r1 = get(
        &app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=0&octoPlay=e1.0&octoBeats=1&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(r1.status, StatusCode::OK);
    assert_eq!(
        r1.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","octoListening":true}}"#
    );

    // Valid marked XML report returns <reportPlayback octoListening="true" />.
    clock.advance(10);
    let r2 = get(
        &app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=10000&octoPlay=e1.0&octoBeats=1&f=xml&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(r2.status, StatusCode::OK);
    assert!(
        r2.text().contains(r#"<reportPlayback octoListening="true" />"#),
        "{}",
        r2.text()
    );

    // Marked report for a library song is answered directly by Octo (octoListening: false) and NEVER relayed.
    let lib_marked = get(
        &app,
        "/rest/reportPlayback?mediaId=library-track&state=playing&positionMs=0&octoPlay=l1.0&octoBeats=1&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(lib_marked.status, StatusCode::OK);
    assert_eq!(
        lib_marked.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","octoListening":false}}"#
    );
    let relayed_reports = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/rest/reportPlayback"))
        .count();
    assert_eq!(
        relayed_reports, 0,
        "marked reports must never be relayed to Navidrome"
    );

    // Reach 30 s -> octoListening flips false and download is queued.
    clock.advance(20);
    let r3 = get(
        &app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=30000&octoPlay=e1.0&octoBeats=1&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(
        r3.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","octoListening":false}}"#
    );

    // Unmarked reportPlayback keeps exact legacy ok body for outside ids and relays library ids (warming reporting_keys).
    let unmarked_ext = get(
        &app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=0&f=json&u=alice&t=good&s=salt&v=1.16.1&c=feishin",
    )
    .await;
    assert_eq!(
        unmarked_ext.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#
    );
    let unmarked_lib = get(
        &app,
        "/rest/reportPlayback?mediaId=library-track&state=playing&positionMs=0&f=json&u=alice&t=good&s=salt&v=1.16.1&c=feishin",
    )
    .await;
    assert_eq!(unmarked_lib.status, StatusCode::OK);
    let relayed_after = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path().ends_with("/rest/reportPlayback"))
        .count();
    assert_eq!(relayed_after, 1, "unmarked library report relays to Navidrome");
    // Unmarked library relay must warm reporting_keys for `feishin` so an unmarked outside hold
    // starts pending instead of using a Timer.
    let feishin_key = ListeningPlays::player_key("alice", None, "feishin");
    let feishin_wait = tokio::spawn(
        listening
            .hold_play(
                &feishin_key,
                "alice",
                "ext-warm",
                None,
                None,
                Duration::from_secs(30),
                false,
            )
            .unwrap()
            .listened(),
    );
    clock.advance(35);
    tokio::task::yield_now().await;
    assert!(
        !feishin_wait.is_finished(),
        "warmed unmarked reporter should wait for reports, not Timer"
    );
    let s_stop = listening.next_seq();
    listening.reported(
        &feishin_key,
        "alice",
        "ext-warm",
        crate::services::common::listening_plays::ReportState::Stopped,
        0,
        1.0,
        None,
        false,
        listening.now(),
        s_stop,
    );
    assert!(!feishin_wait.await.unwrap());
}

#[tokio::test]
async fn octo_beats_stream_does_not_drop_existing_timer_wait_and_extension_is_advertised() {
    let navidrome = MockServer::start().await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/getOpenSubsonicExtensions"))
        .and(wiremock::matchers::query_param("f", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "subsonic-response": { "status": "ok", "version": "1.16.1", "openSubsonicExtensions": [] }
        })))
        .mount(&navidrome)
        .await;
    Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/getOpenSubsonicExtensions"))
        .and(wiremock::matchers::query_param("f", "xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/xml")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="UTF-8"?><subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1" type="navidrome" serverVersion="0.54.0" openSubsonic="true"></subsonic-response>"#,
                ),
        )
        .mount(&navidrome)
        .await;
    Mock::given(any())
        .respond_with(navidrome_json(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#,
        ))
        .mount(&navidrome)
        .await;
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let mut settings = playback_settings(&navidrome.uri(), false, true);
    settings.subsonic.download_on_play_after_seconds = 30;
    let state = state_with(settings, |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let listening = state.heart_acquisition_coordinator.listening();
    let player = ListeningPlays::player_key("alice", None, "octo");

    // Advertises octoPlaybackReport v1 in both JSON and XML.
    let ext = get(
        &app,
        "/rest/getOpenSubsonicExtensions?f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(ext.status, StatusCode::OK);
    assert!(
        ext.text().contains(r#""name":"octoPlaybackReport""#),
        "{}",
        ext.text()
    );
    let ext_xml = get(
        &app,
        "/rest/getOpenSubsonicExtensions?f=xml&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(ext_xml.status, StatusCode::OK);
    assert!(
        ext_xml.text().contains(r#"name="octoPlaybackReport""#),
        "{}",
        ext_xml.text()
    );

    // Older app starts Timer wait on `player`.
    let _timer = listening
        .hold(&player, "older-song", Duration::from_secs(30))
        .unwrap();
    // New app opens a library stream with octoBeats=1 on same `player` -> must NOT drop Timer wait.
    get(
        &app,
        "/rest/stream?id=library-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo&octoPlay=l1.0&octoBeats=1",
    )
    .await;
    // New app opens an outside stream with octoBeats=1 on same `player` -> must NOT drop Timer wait.
    get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo&octoPlay=e2.0&octoBeats=1",
    )
    .await;
    assert!(
        listening.could_match(
            "older-song",
            crate::services::common::listening_plays::ReportState::Playing,
            None,
            false
        ),
        "older Timer wait must still be alive"
    );

    // Without a play source (only Lidarr enabled, which is never a song play source),
    // stream skips hold_play so reportPlayback answers octoListening: false.
    let mut no_source_settings = playback_settings(&navidrome.uri(), false, true);
    no_source_settings.subsonic.download_on_play_after_seconds = 30;
    no_source_settings.soulseek.enabled = false;
    no_source_settings.subsonic.heart_download_sources = vec![octo_core::settings::HeartDownloadStep {
        source: octo_core::settings::HeartDownloadSource::Lidarr,
        enabled: Some(true),
        song_enabled: Some(true),
        album_enabled: Some(true),
    }];
    let no_source_state = state_with(no_source_settings, |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let no_source_app = self::app(&no_source_state);
    let s_res = get(
        &no_source_app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo&octoPlay=ns1.0&octoBeats=1",
    )
    .await;
    assert_eq!(s_res.status, StatusCode::OK);
    let rp = get(
        &no_source_app,
        "/rest/reportPlayback?mediaId=external-track&state=playing&positionMs=0&octoPlay=ns1.0&octoBeats=1&f=json&u=alice&t=good&s=salt&v=1.16.1&c=octo",
    )
    .await;
    assert_eq!(
        rp.text(),
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","octoListening":false}}"#
    );
}

// ---- The sign-in check in front of outside songs -----------------------------------------

/// Navidrome as these calls need it: a ping that accepts the token "good" or the API key
/// "bob-key", tokenInfo for that key, and a library stream.
struct SignInNavidrome;

impl Respond for SignInNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let query = query_of(request);
        let path = request.url.path();
        if path.ends_with("/rest/ping") {
            let ok = query.get("t").map(String::as_str) == Some("good")
                || query.get("apiKey").map(String::as_str) == Some("bob-key");
            return navidrome_json(if ok {
                NAVIDROME_OK
            } else {
                NAVIDROME_WRONG_PASSWORD
            });
        }
        if path.ends_with("/rest/tokenInfo") {
            return navidrome_json(if query.get("apiKey").map(String::as_str) == Some("bob-key") {
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","tokenInfo":{"username":"bob"}}}"#
            } else {
                r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":44,"message":"Invalid API key"}}}"#
            });
        }
        if path.ends_with("/rest/stream") {
            return ResponseTemplate::new(200).set_body_raw(vec![7, 8, 9], "audio/flac");
        }
        ResponseTemplate::new(404)
    }
}

struct SignIn {
    navidrome: MockServer,
    state: octo_gate_ticket::Guarded<crate::app::AppState>,
    downloads: Arc<FakeStreams>,
}

impl SignIn {
    async fn new() -> SignIn {
        let navidrome = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(SignInNavidrome)
            .mount(&navidrome)
            .await;
        let downloads = Arc::new(FakeStreams::streaming(
            "soulseek",
            "track-id",
            &[1, 2, 3],
            "audio/mp4",
        ));
        let library = Arc::new(FakeLibrary::with_external(
            "external-track",
            "soulseek",
            "track-id",
        ));
        let state = state_with(settings(&navidrome.uri()), |inner| {
            inner.download_service = downloads.clone();
            inner.local_library = library.clone();
        });
        SignIn {
            navidrome,
            state,
            downloads,
        }
    }

    async fn pings(&self) -> usize {
        received_paths(&self.navidrome)
            .await
            .iter()
            .filter(|p| p.ends_with("/rest/ping"))
            .count()
    }

    async fn streams(&self) -> usize {
        received_paths(&self.navidrome)
            .await
            .iter()
            .filter(|p| p.ends_with("/rest/stream"))
            .count()
    }

    /// Navidrome off: every call fails as a refused connection does.
    fn navidrome_down(&self, down: bool) {
        let url = if down {
            "http://127.0.0.1:1".to_string()
        } else {
            self.navidrome.uri()
        };
        self.state.settings.set(settings(&url));
    }
}

fn sign_in(token: &str) -> String {
    format!("u=alice&t={token}&s=salt&v=1.16.1&c=test")
}

fn json_error_code(reply: &Reply) -> i64 {
    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "failed", "{}", reply.text());
    envelope["error"]["code"].as_i64().expect("a code")
}

#[tokio::test]
async fn star_on_an_outside_song_with_a_wrong_password_starts_nothing() {
    let fixture = SignIn::new().await;

    let response = get(
        &app(&fixture.state),
        &format!("/rest/star.view?id=external-track&{}&f=json", sign_in("bad")),
    )
    .await;

    assert_eq!(json_error_code(&response), 40);
    assert!(fixture.state.acquisition_tracker.all().is_empty());
}

#[tokio::test]
async fn star_with_no_sign_in_is_refused_without_a_ping() {
    let fixture = SignIn::new().await;

    let response = get(
        &app(&fixture.state),
        "/rest/star.view?id=external-track&u=alice&v=1.16.1&c=test&f=json",
    )
    .await;

    assert_eq!(json_error_code(&response), 40);
    assert_eq!(fixture.pings().await, 0);
    assert!(fixture.state.acquisition_tracker.all().is_empty());
}

#[tokio::test]
async fn star_on_an_outside_album_with_a_wrong_password_starts_nothing() {
    let fixture = SignIn::new().await;
    let album_id = fixture.state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        artist: Some("Massive Attack".into()),
        album: Some("Mezzanine".into()),
        ..Default::default()
    });

    let response = get(
        &app(&fixture.state),
        &format!("/rest/star.view?albumId={album_id}&{}&f=json", sign_in("bad")),
    )
    .await;

    assert_eq!(json_error_code(&response), 40);
    assert!(fixture.state.acquisition_tracker.all().is_empty());
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Nothing was queued for the album: the acquisition queue holds no request.
    assert!(fixture.state.track_acquisition_queue.is_idle());
}

#[tokio::test]
async fn stream_of_an_outside_song_with_a_wrong_password_serves_nothing() {
    let fixture = SignIn::new().await;

    // No f: the error comes back in XML, as the client asked.
    let response = get(
        &app(&fixture.state),
        &format!("/rest/stream?id=external-track&{}", sign_in("bad")),
    )
    .await;

    let xml = XElement::parse(&response.text()).expect("XML");
    assert_eq!(xml.attribute("status"), Some("failed"));
    let error = xml.elements().find(|e| e.name == "error").expect("an error");
    assert_eq!(error.attribute("code"), Some("40"));
    assert!(fixture.downloads.stream_calls().is_empty());
}

#[tokio::test]
async fn stream_of_an_outside_song_same_address_twice_pings_once() {
    let fixture = SignIn::new().await;
    let app = app(&fixture.state);
    let url = format!("/rest/stream?id=external-track&{}&f=json", sign_in("good"));

    let first = get(&app, &url).await;
    let second = get(&app, &url).await;

    assert_eq!(first.body.as_ref(), [1, 2, 3]);
    assert_eq!(second.body.as_ref(), [1, 2, 3]);
    assert_eq!(fixture.pings().await, 1);
}

#[tokio::test]
async fn stream_while_navidrome_is_down_is_refused_and_recovers_at_once() {
    let fixture = SignIn::new().await;
    let app = app(&fixture.state);
    let url = format!("/rest/stream?id=external-track&{}&f=json", sign_in("good"));

    fixture.navidrome_down(true);
    let refused = get(&app, &url).await;
    assert_eq!(json_error_code(&refused), 0);
    assert!(fixture.downloads.stream_calls().is_empty());

    fixture.navidrome_down(false);
    let served = get(&app, &url).await;
    assert_eq!(served.body.as_ref(), [1, 2, 3]);
}

#[tokio::test]
async fn stream_of_a_library_song_is_left_to_navidrome() {
    let fixture = SignIn::new().await;

    let response = get(
        &app(&fixture.state),
        &format!("/rest/stream?id=library-track&{}", sign_in("good")),
    )
    .await;

    assert_eq!(response.body.as_ref(), [7, 8, 9]);
    assert_eq!(fixture.pings().await, 0);
    assert_eq!(fixture.streams().await, 1);
}

#[tokio::test]
async fn star_from_an_api_key_is_filed_under_the_keys_owner() {
    let fixture = SignIn::new().await;

    let response = get(
        &app(&fixture.state),
        "/rest/star.view?id=external-track&apiKey=bob-key&v=1.16.1&c=test&f=json",
    )
    .await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(fixture.state.acquisition_tracker.for_user("bob").len(), 1);
}

// ---- Plain covers for the Octo app -------------------------------------------------------

fn parameters(pairs: &[(&str, &str)]) -> octo_subsonic::Parameters {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn only_the_octo_app_gets_plain_covers() {
    for (client, plain) in [
        ("Octo", true),
        ("octo", true),
        (" Octo ", true),
        ("Symfonium", false),
        ("Feishin", false),
        ("OctoPlayer", false),
        ("", false),
    ] {
        assert_eq!(
            draws_its_own_marks_in(&parameters(&[("id", "abc"), ("c", client)])),
            plain,
            "{client:?}"
        );
    }
}

#[test]
fn a_request_without_a_client_name_keeps_the_badge() {
    assert!(!draws_its_own_marks_in(&parameters(&[("id", "abc")])));
}

#[test]
fn octo_and_octo_web_get_plain_covers() {
    for (client, plain) in [
        ("Octo", true),
        ("octo", true),
        (" Octo ", true),
        ("OctoWeb", true),
        ("octoweb", true),
        (" OctoWeb ", true),
        ("Symfonium", false),
        ("Feishin", false),
        ("OctoPlayer", false),
        ("", false),
    ] {
        assert_eq!(
            wants_plain_cover_in(&parameters(&[("id", "abc"), ("c", client)])),
            plain,
            "{client:?}"
        );
    }
    assert!(!wants_plain_cover_in(&parameters(&[("id", "abc")])));
}

// ---- getCoverArt -------------------------------------------------------------------------

/// A library with 40 Rock songs, and a cover for each.
struct LibraryNavidrome;

fn library_ok(inner: &str) -> String {
    format!(r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1",{inner}}}}}"#)
}

impl Respond for LibraryNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path().trim_matches('/').to_string();
        let songs = (0..40)
            .map(|i| {
                format!(
                    r#"{{"id":"lib{i}","title":"Track {i}","artist":"Artist {}","artistId":"ar{}","coverArt":"al-{}","duration":200,"playCount":5,"suffix":"flac","bitRate":900}}"#,
                    i % 20,
                    i % 20,
                    i % 5
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let body = match path.as_str() {
            "rest/getGenres" => library_ok(
                r#""genres":{"genre":[{"value":"Rock","songCount":40},{"value":"Polka","songCount":3}]}"#,
            ),
            "rest/getSongsByGenre" => library_ok(&format!(r#""songsByGenre":{{"song":[{songs}]}}"#)),
            "rest/getRandomSongs" => library_ok(r#""randomSongs":{"song":[]}"#),
            "rest/getCoverArt" => {
                let mut image = image::RgbImage::new(8, 8);
                for pixel in image.pixels_mut() {
                    *pixel = image::Rgb([200, 40, 40]);
                }
                let mut jpeg = Vec::new();
                image::DynamicImage::ImageRgb8(image)
                    .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
                    .expect("encoded");
                return ResponseTemplate::new(200).set_body_raw(jpeg, "image/jpeg");
            }
            _ => library_ok(r#""ping":{}"#),
        };
        ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "application/json")
    }
}

#[tokio::test]
async fn get_cover_art_for_a_mix_is_an_image() {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(LibraryNavidrome)
        .mount(&navidrome)
        .await;
    let state = state_with(
        AppSettings {
            generated_playlists: GeneratedPlaylistSettings {
                enabled: true,
                ..Default::default()
            },
            ..settings(&navidrome.uri())
        },
        |_| {},
    );
    let auth: IndexMap<String, String> = [
        ("u", "alice"),
        ("t", "token"),
        ("s", "salt"),
        ("v", "1.16.1"),
        ("c", "test"),
        ("f", "json"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    // getPlaylists lists the mixes; the service is what it asks.
    let mixes = state.generated_playlists.list("alice", &auth).await;
    let mix = mixes
        .iter()
        .find(|mix| mix.name == "Rock Mix")
        .unwrap_or_else(|| {
            panic!(
                "a Rock Mix in {:?}",
                mixes.iter().map(|m| &m.name).collect::<Vec<_>>()
            )
        });

    let cover = get(
        &app(&state),
        &format!(
            "/rest/getCoverArt.view?u=alice&t=token&s=salt&v=1.16.1&c=test&f=json&id={}",
            mix.id
        ),
    )
    .await;

    assert_eq!(cover.status, StatusCode::OK);
    assert_eq!(cover.media_type().as_deref(), Some("image/jpeg"));
    assert!(image::load_from_memory(&cover.body).is_ok(), "a picture");
}

/// The local relay, the octo-radio and placeholder answers, and a missing id.
#[tokio::test]
async fn get_cover_art_answers_each_kind_of_id() {
    let navidrome = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/rest/getCoverArt"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], "image/png"))
        .mount(&navidrome)
        .await;
    let state = state_with(settings(&navidrome.uri()), |_| {});
    let app = app(&state);

    let local = get(&app, "/rest/getCoverArt?id=al-1&u=a&t=good&s=s").await;
    assert_eq!(local.status, StatusCode::OK);
    assert_eq!(local.header("content-type"), Some("image/png"));
    assert_eq!(local.body.as_ref(), [1, 2, 3]);

    let missing = get(&app, "/rest/getCoverArt?u=a").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        missing.header("content-type"),
        Some("application/problem+json; charset=utf-8")
    );

    for id in ["octo-radio", "ext-album-unknown"] {
        let placeholder = get(&app, &format!("/rest/getCoverArt?id={id}")).await;
        assert_eq!(placeholder.status, StatusCode::OK, "{id}");
        assert_eq!(placeholder.header("content-type"), Some("image/jpeg"), "{id}");
        assert!(image::load_from_memory(&placeholder.body).is_ok(), "{id}");
    }
    // The Octo app draws its own tile for a cover Octo cannot find.
    let plain = get(&app, "/rest/getCoverArt?id=ext-album-unknown&c=Octo").await;
    assert_eq!(plain.status, StatusCode::NOT_FOUND);

    // A relay failure is the unbranded placeholder, still a 200.
    state.settings.set(settings("http://127.0.0.1:1"));
    let unreachable = get(&app, "/rest/getCoverArt?id=al-1").await;
    assert_eq!(unreachable.status, StatusCode::OK);
    assert_eq!(unreachable.header("content-type"), Some("image/jpeg"));
}

struct FallbackPicture;

#[async_trait::async_trait]
impl crate::services::cover_art::ICoverArtSource for FallbackPicture {
    fn name(&self) -> &str {
        "fallback"
    }

    async fn try_fetch(&self, _: &SoulseekRouting, _: bool) -> Option<bytes::Bytes> {
        Some(bytes::Bytes::from_static(b"fallback"))
    }
}

/// Discovery song, album and artist ids serve their source artwork first; a failed source
/// image falls through to the next cover source.
#[tokio::test]
async fn get_cover_art_serves_discovery_source_artwork_before_fallback_sources() {
    let artwork = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/art.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![9, 8, 7], "image/jpeg"))
        .mount(&artwork)
        .await;
    Mock::given(wiremock::matchers::path("/missing.jpg"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&artwork)
        .await;
    let navidrome = ping_ok().await;
    let state = state_with(settings(&navidrome.uri()), |inner| {
        inner.cover_art_aggregator = Arc::new(crate::services::cover_art::CoverArtAggregator::new(vec![
            Arc::new(crate::services::cover_art::SourceArtworkLookup::new()),
            Arc::new(FallbackPicture),
        ]));
    });
    let art_url = format!("{}/art.jpg", artwork.uri());
    let missing_url = format!("{}/missing.jpg", artwork.uri());
    let registry = &state.external_id_registry;
    let song_id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        stream_ref: Some("sc:101".into()),
        discovery_source: Some("SoundCloud".into()),
        artist: Some("Artist".into()),
        artist_ref: Some("sc:u:1".into()),
        title: Some("Song".into()),
        artwork_url: Some(art_url.clone()),
        ..Default::default()
    });
    let album_id = registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        stream_ref: Some("bc:a:album".into()),
        discovery_source: Some("Bandcamp".into()),
        artist: Some("Artist".into()),
        artist_ref: Some("bc:b:band".into()),
        album: Some("Album".into()),
        artwork_url: Some(art_url.clone()),
        ..Default::default()
    });
    let artist_id = registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        stream_ref: Some("ytm:artist:UC1".into()),
        discovery_source: Some("YouTube Music".into()),
        artist: Some("Artist".into()),
        artwork_url: Some(art_url),
        ..Default::default()
    });
    let failed_id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        stream_ref: Some("sc:102".into()),
        discovery_source: Some("SoundCloud".into()),
        artist: Some("Artist".into()),
        title: Some("Missing".into()),
        artwork_url: Some(missing_url),
        ..Default::default()
    });
    let app = app(&state);

    for id in [&song_id, &album_id, &artist_id] {
        let reply = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=Octo")).await;
        assert_eq!(reply.status, StatusCode::OK, "{id}");
        assert_eq!(reply.body.as_ref(), [9, 8, 7], "{id}");
    }
    let versioned_album = format!("al-{album_id}_9cd43115f8df3b88");
    let reply = get(
        &app,
        &format!("/rest/getCoverArt?id={versioned_album}&size=300&c=Octo"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), [9, 8, 7]);
    let fallback = get(&app, &format!("/rest/getCoverArt?id={failed_id}&size=300&c=Octo")).await;
    assert_eq!(fallback.status, StatusCode::OK);
    assert_eq!(fallback.body.as_ref(), b"fallback");
}

/// A local file served for an outside id under WaitForLosslessOnPlay honors one byte range,
/// and types the file by its extension.
#[tokio::test]
async fn a_lossless_copy_on_disk_is_served_with_ranges() {
    let navidrome = ping_ok().await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("song.m4a");
    std::fs::write(&path, (0u8..100).collect::<Vec<_>>()).expect("written");
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    library.local_paths.lock().insert(
        ("soulseek".into(), "track-id".into()),
        path.to_string_lossy().into_owned(),
    );
    let state = state_with(playback_settings(&navidrome.uri(), true, false), |inner| {
        inner.local_library = library.clone();
    });
    let app = app(&state);
    let url = "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test";

    let whole = get(&app, url).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(whole.body.len(), 100);
    assert_eq!(whole.header("content-type"), Some("audio/mp4"));
    assert_eq!(whole.header("accept-ranges"), Some("bytes"));

    let mut cases: HashMap<&str, (StatusCode, Option<&str>, usize)> = HashMap::new();
    cases.insert(
        "bytes=10-19",
        (StatusCode::PARTIAL_CONTENT, Some("bytes 10-19/100"), 10),
    );
    cases.insert(
        "bytes=-5",
        (StatusCode::PARTIAL_CONTENT, Some("bytes 95-99/100"), 5),
    );
    cases.insert(
        "bytes=200-",
        (StatusCode::RANGE_NOT_SATISFIABLE, Some("bytes */100"), 0),
    );
    for (range, (status, content_range, length)) in cases {
        let reply = send(&app, Method::GET, url, &[("Range", range)], Body::empty()).await;
        assert_eq!(reply.status, status, "{range}");
        assert_eq!(reply.header("content-range"), content_range, "{range}");
        assert_eq!(reply.body.len(), length, "{range}");
    }
}

/// One picture, the same every time it is asked.
struct OnePicture;

#[async_trait::async_trait]
impl crate::services::cover_art::ICoverArtSource for OnePicture {
    fn name(&self) -> &str {
        "one"
    }

    async fn try_fetch(&self, _: &SoulseekRouting, _: bool) -> Option<bytes::Bytes> {
        let mut picture = Vec::new();
        image::DynamicImage::new_rgb8(64, 64)
            .write_to(&mut std::io::Cursor::new(&mut picture), image::ImageFormat::Jpeg)
            .ok()?;
        Some(picture.into())
    }
}

/// A badged outside cover is kept by id and cover design and served from memory the next time,
/// at any size asked (the badge is drawn on the same picture whatever the size); the Octo app's
/// plain covers are never the badged ones.
#[tokio::test]
async fn a_badged_outside_cover_is_kept_and_served_again_from_memory() {
    let navidrome = MockServer::start().await;
    let state = state_with(settings(&navidrome.uri()), |inner| {
        inner.cover_art_aggregator = Arc::new(crate::services::cover_art::CoverArtAggregator::new(vec![
            Arc::new(OnePicture),
        ]));
        // The logo the badge is drawn from, as the image ships it.
        let logo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Assets/octo_logo.png");
        inner.cover_art_service =
            Arc::new(octo_media::cover::CoverArtService::new(None).with_logo_paths(vec![logo]));
    });
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Title".into()),
        ..Default::default()
    });
    let app = app(&state);
    let key = state.cover_art_service.badged_key(&id);

    let first = get(&app, &format!("/rest/getCoverArt?id={id}&size=300")).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(
        state.cover_art_service.kept_badged(&key).as_deref(),
        Some(first.body.as_ref())
    );

    // What is kept is what the next request gets.
    state.cover_art_service.keep_badged(key.clone(), b"kept");
    let second = get(&app, &format!("/rest/getCoverArt?id={id}&size=300")).await;
    assert_eq!(second.body.as_ref(), b"kept");
    // Another size is the same picture.
    let other = get(&app, &format!("/rest/getCoverArt?id={id}&size=600")).await;
    assert_eq!(other.body.as_ref(), b"kept");
    // The Octo app gets the plain picture, never the badged one.
    let plain = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=Octo")).await;
    assert_ne!(plain.body.as_ref(), b"kept");
}

#[test]
fn a_badged_cover_is_kept_by_design_version_and_id() {
    let service = octo_media::cover::CoverArtService::new(None);
    let version = octo_media::cover::CoverBook::shipped().version;

    assert_eq!(service.badged_key("ext-1"), format!("{version}|ext-1"));
}

/// A picture that is not one the badge can be drawn on.
struct NotAPicture;

#[async_trait::async_trait]
impl crate::services::cover_art::ICoverArtSource for NotAPicture {
    fn name(&self) -> &str {
        "broken"
    }

    async fn try_fetch(&self, _: &SoulseekRouting, _: bool) -> Option<bytes::Bytes> {
        Some(bytes::Bytes::from_static(b"not a picture"))
    }
}

/// A cover the badge could not be drawn on goes out as it came, and is not kept: the next
/// request tries the badge again.
#[tokio::test]
async fn a_cover_the_badge_failed_on_is_not_kept() {
    let navidrome = MockServer::start().await;
    let state = state_with(settings(&navidrome.uri()), |inner| {
        inner.cover_art_aggregator = Arc::new(crate::services::cover_art::CoverArtAggregator::new(vec![
            Arc::new(NotAPicture),
        ]));
    });
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Broken".into()),
        ..Default::default()
    });
    let app = app(&state);

    let reply = get(&app, &format!("/rest/getCoverArt?id={id}")).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), b"not a picture");
    assert_eq!(
        state
            .cover_art_service
            .kept_badged(&state.cover_art_service.badged_key(&id)),
        None
    );
}

#[tokio::test]
async fn the_covers_of_an_imported_lists_rows_register_nothing() {
    let navidrome = MockServer::start().await;
    let state = state_with(settings(&navidrome.uri()), |inner| {
        inner.cover_art_aggregator = Arc::new(crate::services::cover_art::CoverArtAggregator::new(vec![
            Arc::new(OnePicture),
        ]));
    });
    let tracks: Vec<crate::services::imports::ImportTrack> = (0..12)
        .map(|i| crate::services::imports::ImportTrack {
            key: format!("cover-{i}"),
            title: format!("Song {i}"),
            artist: format!("Artist {}", i % 3),
            album: (i % 2 == 0).then(|| format!("Album {i}")),
            seconds: Some(200),
            ..Default::default()
        })
        .collect();
    state.imports.store().save(crate::services::imports::ImportList {
        id: "file-covers".into(),
        owner: "alice".into(),
        name: "Covers".into(),
        source: crate::services::imports::import_models::import_sources::FILE.into(),
        stream_without_downloading: true,
        tracks: tracks.clone(),
        ..Default::default()
    });
    let rows: Vec<octo_core::models::domain::Song> = tracks
        .iter()
        .map(crate::services::imports::import_streaming::preview_song)
        .collect();
    let ids: Vec<String> = rows
        .iter()
        .flat_map(|row| [Some(row.id.clone()), row.album_id.clone(), row.artist_id.clone()])
        .flatten()
        .collect();
    let registry = &state.external_id_registry;
    let before = registry.count();
    let app = app(&state);
    for id in &ids {
        for asked in [id.clone(), format!("al-{id}")] {
            let cover = get(&app, &format!("/rest/getCoverArt?id={asked}&size=300&c=Octo")).await;
            assert_eq!(cover.status, StatusCode::OK, "{asked}");
        }
    }
    assert_eq!(
        registry.count(),
        before,
        "drawing covers registers none of the rows"
    );
    assert!(
        registry
            .lookup(rows[0].album_id.as_deref().expect("an album id"))
            .is_some(),
        "opening a row's album still finds it through the import"
    );
    assert_eq!(registry.count(), before + 1);
}

/// The badged-cover state: the shipped logo and one picture for every outside cover.
fn badging_state(settings: AppSettings) -> octo_gate_ticket::Guarded<crate::app::AppState> {
    state_with(settings, |inner| {
        inner.cover_art_aggregator = Arc::new(crate::services::cover_art::CoverArtAggregator::new(vec![
            Arc::new(OnePicture),
        ]));
        let logo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Assets/octo_logo.png");
        inner.cover_art_service =
            Arc::new(octo_media::cover::CoverArtService::new(None).with_logo_paths(vec![logo]));
    })
}

/// OnePicture's bytes, as an outside cover with no badge goes out.
async fn one_picture() -> Vec<u8> {
    use crate::services::cover_art::ICoverArtSource;
    OnePicture
        .try_fetch(&SoulseekRouting::default(), false)
        .await
        .expect("picture")
        .to_vec()
}

/// With the badge turned off, every app gets the plain picture and nothing badged is kept.
#[tokio::test]
async fn with_the_badge_off_outside_covers_go_out_plain() {
    let navidrome = MockServer::start().await;
    let mut off = settings(&navidrome.uri());
    off.subsonic.cover_badge = false;
    let state = badging_state(off);
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Title".into()),
        ..Default::default()
    });
    let app = app(&state);
    let key = state.cover_art_service.badged_key(&id);
    // A copy badged while the badge was on is not served once it is off.
    state
        .cover_art_service
        .keep_badged(key.clone(), b"badged earlier");

    let reply = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=Symfonium")).await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), one_picture().await.as_slice());
    // A missing outside cover is still the drawn placeholder for an app that needs a picture.
    let missing = get(&app, "/rest/getCoverArt?id=ext-album-unknown&c=Symfonium").await;
    assert_eq!(missing.status, StatusCode::OK);
    assert!(image::load_from_memory(&missing.body).is_ok());

    // Turned back on, the badged copy is served again.
    let mut on = settings(&navidrome.uri());
    on.subsonic.cover_badge = true;
    state.settings.set(on);
    let badged = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=Symfonium")).await;
    assert_eq!(badged.body.as_ref(), b"badged earlier");
}

#[tokio::test]
async fn octo_web_gets_unbadged_outside_cover_and_404_when_missing() {
    let navidrome = MockServer::start().await;
    let mut on = settings(&navidrome.uri());
    on.subsonic.cover_badge = true;
    let state = badging_state(on);
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Artist".into()),
        title: Some("Title".into()),
        ..Default::default()
    });
    let app = app(&state);
    let key = state.cover_art_service.badged_key(&id);
    state.cover_art_service.keep_badged(key, b"badged earlier");

    let reply = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=OctoWeb")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), one_picture().await.as_slice());

    let third_party = get(&app, &format!("/rest/getCoverArt?id={id}&size=300&c=Symfonium")).await;
    assert_eq!(third_party.status, StatusCode::OK);
    assert_eq!(third_party.body.as_ref(), b"badged earlier");

    let missing_web = get(&app, "/rest/getCoverArt?id=ext-album-unknown&c=OctoWeb").await;
    assert_eq!(missing_web.status, StatusCode::NOT_FOUND);

    let missing_third_party = get(&app, "/rest/getCoverArt?id=ext-album-unknown&c=Symfonium").await;
    assert_eq!(missing_third_party.status, StatusCode::OK);
    assert!(image::load_from_memory(&missing_third_party.body).is_ok());
}

/// Navidrome's own web UI asks for `mf-<id>`, `al-<id>` and `ar-<id>` whatever id it was given.
/// An outside id under one of them is Octo's cover; a library id under one is still Navidrome's.
#[tokio::test]
async fn navidromes_web_ui_ids_of_outside_items_get_their_covers() {
    let navidrome = MockServer::start().await;
    Mock::given(wiremock::matchers::path("/rest/getCoverArt"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1, 2, 3], "image/png"))
        .mount(&navidrome)
        .await;
    let mut plain = settings(&navidrome.uri());
    plain.subsonic.cover_badge = false;
    let state = badging_state(plain);
    let register = |kind| {
        state.external_id_registry.register(SoulseekRouting {
            kind,
            artist: Some("Dua Lipa".into()),
            title: Some("Future Nostalgia".into()),
            album: Some("Future Nostalgia".into()),
            ..Default::default()
        })
    };
    let song = register(RoutingKind::Song);
    let album = register(RoutingKind::Album);
    let artist = register(RoutingKind::Artist);
    let app = app(&state);

    for id in [
        format!("mf-{song}"),
        format!("al-{album}"),
        format!("ar-{artist}"),
    ] {
        let reply = get(
            &app,
            &format!("/rest/getCoverArt?id={id}&size=300&_=2026-10-16T09:00:00Z&c=NavidromeUI"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{id}");
        assert_eq!(reply.header("content-type"), Some("image/jpeg"), "{id}");
        assert_eq!(reply.body.as_ref(), one_picture().await.as_slice(), "{id}");
    }

    // A library id keeps its prefix and is Navidrome's to answer.
    let library = get(&app, "/rest/getCoverArt?id=al-1&u=a&t=good&s=s&c=NavidromeUI").await;
    assert_eq!(library.body.as_ref(), [1, 2, 3]);
    // So is a prefix before an id Octo does not know.
    let unknown = get(
        &app,
        "/rest/getCoverArt?id=mf-0123456789abcdefghijkl&u=a&t=good&s=s",
    )
    .await;
    assert_eq!(unknown.body.as_ref(), [1, 2, 3]);
}

// ---- An outside stream that cannot play, or a range past its end ---------------------------

#[tokio::test]
async fn an_unplayable_outside_stream_is_a_404_with_the_subsonic_error() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_slice(&response.body).expect("JSON");
    assert_eq!(body["subsonic-response"]["status"], "failed");
    assert_eq!(body["subsonic-response"]["error"]["code"], 70);
}

#[tokio::test]
async fn a_rate_limited_outside_stream_is_a_429_that_names_when_to_try_again() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    downloads.rate_limit("soulseek", "track-id", 120);
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;

    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.header("retry-after"), Some("120"));
    let body: serde_json::Value = serde_json::from_slice(&response.body).expect("JSON");
    assert_eq!(body["subsonic-response"]["status"], "failed");
    assert_eq!(body["subsonic-response"]["error"]["code"], 0);
    assert_eq!(downloads.stream_calls().len(), 1);
}

#[tokio::test]
async fn a_blocked_outside_stream_is_a_404_that_says_songs_from_the_web_are_blocked() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    downloads.block("soulseek", "track-id");
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.header("retry-after"), None);
    let body: serde_json::Value = serde_json::from_slice(&response.body).expect("JSON");
    assert_eq!(body["subsonic-response"]["status"], "failed");
    assert_eq!(body["subsonic-response"]["error"]["code"], 70);
    assert_eq!(
        body["subsonic-response"]["error"]["message"],
        "Songs from the web are blocked on this server right now."
    );
    assert_eq!(downloads.stream_calls().len(), 1);
}

#[tokio::test]
async fn a_size_no_play_has_confirmed_never_refuses_a_range() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    let library = Arc::new(FakeLibrary::default());
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Daft Punk".into()),
        title: Some("Veridis Quo".into()),
        ..Default::default()
    });
    state.external_id_registry.set_you_tube_id(&id, "vid-b");
    // A size a lookup reported, before any of the stream was played.
    state.external_id_registry.remember_stream(
        &id,
        "vid-b",
        &octo_core::soulseek::StreamFacts {
            size: Some(1000),
            ..Default::default()
        },
    );
    library.add_external("external-track", "soulseek", &id);
    let app = app(&state);

    let past = send(
        &app,
        Method::GET,
        "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
        &[("Range", "bytes=1000-")],
        Body::empty(),
    )
    .await;

    assert_ne!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(downloads.stream_calls().len(), 1, "relayed");
}

#[tokio::test]
async fn a_range_past_the_end_of_a_known_stream_is_a_416_with_its_size() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    let library = Arc::new(FakeLibrary::default());
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Daft Punk".into()),
        title: Some("Emotion".into()),
        ..Default::default()
    });
    state.external_id_registry.set_you_tube_id(&id, "vid-a");
    // A size the bytes of a play confirmed.
    state.external_id_registry.remember_stream(
        &id,
        "vid-a",
        &octo_core::soulseek::StreamFacts {
            size: Some(1000),
            size_confirmed: true,
            ..Default::default()
        },
    );
    library.add_external("external-track", "soulseek", &id);
    let app = app(&state);

    let past = send(
        &app,
        Method::GET,
        "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
        &[("Range", "bytes=1000-")],
        Body::empty(),
    )
    .await;
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(past.header("content-range"), Some("bytes */1000"));
    assert!(downloads.stream_calls().is_empty(), "nothing relayed");

    // A range inside the stream is relayed as before.
    send(
        &app,
        Method::GET,
        "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test",
        &[("Range", "bytes=999-")],
        Body::empty(),
    )
    .await;
    assert_eq!(downloads.stream_calls().len(), 1);
}

// ---- What a play heard ---------------------------------------------------------------------

mod heard {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use octo_core::fingerprint::heart_gate::HeardSource;

    use super::*;
    use crate::services::i_download_service::DirectStreamInfo;
    use crate::services::prefetch::heard_samples::tests::{BytePrinter, song_bytes};
    use crate::services::prefetch::sample_id_of;
    use crate::services::soulseek::soulseek_metadata_service::SoulseekMetadataService;

    pub(super) const VIDEO_A: &str = "AAAAAAAAAA1";
    pub(super) const VIDEO_B: &str = "BBBBBBBBBB2";
    const SIGNED: &str = "u=alice&t=good&s=salt&v=1.16.1&c=test";

    /// A direct stream of `video`: `bytes`, whole (200) or as the first-byte range `range_end`.
    pub(super) fn video_stream(video: &str, bytes: &[u8], range_end: Option<usize>) -> DirectStreamInfo {
        let total = bytes.len();
        let (status, sent, content_range) = match range_end {
            Some(end) => (206, &bytes[..=end], Some(format!("bytes 0-{end}/{total}"))),
            None => (200, bytes, None),
        };
        let chunks: Vec<std::io::Result<Bytes>> =
            sent.chunks(1024).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
        DirectStreamInfo {
            audio_stream: Box::pin(futures::stream::iter(chunks)),
            content_type: "audio/mp4".into(),
            content_length: Some(sent.len() as u64),
            quality: None,
            status_code: status,
            content_range,
            video_id: Some(video.to_string()),
            itag: None,
            seconds: None,
        }
    }

    pub(super) struct Played {
        pub state: octo_gate_ticket::Guarded<crate::app::AppState>,
        pub downloads: Arc<FakeStreams>,
        pub library: Arc<FakeLibrary>,
        pub id: String,
        _navidrome: MockServer,
    }

    /// A registered outside song, Help!, listed as `external-track`, its plays heard by alice.
    pub(super) async fn played(wait_for_lossless: bool) -> Played {
        played_with(wait_for_lossless, true, None).await
    }

    /// [`played`] with AcoustID `on` or off, and the preview copies `copies` when given.
    pub(super) async fn played_with(
        wait_for_lossless: bool,
        on: bool,
        copies: Option<Arc<crate::services::prefetch::PreviewCopies>>,
    ) -> Played {
        let navidrome = ping_ok().await;
        let downloads = Arc::new(FakeStreams::default());
        let library = Arc::new(FakeLibrary::default());
        let mut settings = playback_settings(&navidrome.uri(), wait_for_lossless, false);
        if !on {
            settings.soulseek.acoust_id_api_key = "off".into();
        }
        let state = state_with(settings, |inner| {
            inner.download_service = downloads.clone();
            inner.local_library = library.clone();
            if let Some(copies) = copies {
                inner.preview_copies = copies;
            }
        });
        state.heard_samples.use_printer(Arc::new(BytePrinter));
        let id = state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("The Beatles".into()),
            title: Some("Help!".into()),
            duration: Some(200),
            ..Default::default()
        });
        library.add_external("external-track", "soulseek", &id);
        Played {
            state,
            downloads,
            library,
            id,
            _navidrome: navidrome,
        }
    }

    pub(super) async fn stream(state: &crate::app::AppState, range: Option<&str>) -> Reply {
        let headers: Vec<(&str, &str)> = range.map(|r| ("Range", r)).into_iter().collect();
        send(
            &app(state),
            Method::GET,
            &format!("/rest/stream?id=external-track&{SIGNED}"),
            &headers,
            Body::empty(),
        )
        .await
    }

    fn heard_video(state: &crate::app::AppState, id: &str) -> Option<String> {
        state
            .external_id_registry
            .heard_by(id, "alice")
            .and_then(|record| record.source.video_id().map(str::to_string))
    }

    async fn until(condition: impl Fn() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the condition never held");
    }

    #[tokio::test]
    async fn a_stream_keeps_the_video_that_played_and_a_later_re_pin_does_not_change_it() {
        let p = played(false).await;
        let bytes = song_bytes(200.0, 1);
        let answer = bytes.clone();
        p.downloads.answer_with(
            "soulseek",
            &p.id,
            Box::new(move || Some(video_stream(VIDEO_A, &answer, None))),
        );
        let reply = stream(&p.state, None).await;
        assert_eq!(reply.status, StatusCode::OK);
        let record = p
            .state
            .external_id_registry
            .heard_by(&p.id, "alice")
            .expect("heard");
        assert_eq!(
            record.source,
            HeardSource::Video {
                id: VIDEO_A.into(),
                size: Some(bytes.len() as u64),
                content_type: "audio/mp4".into(),
                itag: None,
            }
        );
        p.state.external_id_registry.set_you_tube_id(&p.id, VIDEO_B);
        p.state.external_id_registry.refuse_video(&p.id, VIDEO_A);
        assert_eq!(heard_video(&p.state, &p.id).as_deref(), Some(VIDEO_A));
        // A later range of the same play is no new play.
        stream(&p.state, Some("bytes=1000-")).await;
        assert_eq!(heard_video(&p.state, &p.id).as_deref(), Some(VIDEO_A));
    }

    #[tokio::test]
    async fn a_probe_then_an_open_read_that_swaps_in_another_video_keeps_the_swapped_in_one() {
        let p = played(false).await;
        let bytes = song_bytes(200.0, 1);
        let calls = Arc::new(AtomicUsize::new(0));
        let (answer, count) = (bytes.clone(), calls.clone());
        p.downloads.answer_with(
            "soulseek",
            &p.id,
            Box::new(move || {
                // The probe plays the pinned video; the open read that follows swaps in the
                // pending one.
                Some(match count.fetch_add(1, Ordering::SeqCst) {
                    0 => video_stream(VIDEO_A, &answer, Some(1)),
                    _ => video_stream(VIDEO_B, &answer, None),
                })
            }),
        );
        stream(&p.state, Some("bytes=0-1")).await;
        assert_eq!(heard_video(&p.state, &p.id).as_deref(), Some(VIDEO_A));
        stream(&p.state, Some("bytes=0-")).await;
        assert_eq!(heard_video(&p.state, &p.id).as_deref(), Some(VIDEO_B));
    }

    #[tokio::test]
    async fn a_stream_of_a_decoded_id_then_a_heart_of_the_raw_id_finds_what_was_heard() {
        let p = played(false).await;
        let raw = SoulseekMetadataService::encode_external_id(&SoulseekRouting {
            kind: RoutingKind::Song,
            you_tube_id: Some(VIDEO_A.into()),
            artist: Some("The Beatles".into()),
            title: Some("Yesterday".into()),
            duration: Some(125),
            ..Default::default()
        });
        p.library.add_external("external-track", "soulseek", &raw);
        let answer = song_bytes(125.0, 2);
        p.downloads.answer_with(
            "soulseek",
            &raw,
            Box::new(move || Some(video_stream(VIDEO_A, &answer, None))),
        );
        assert_eq!(
            p.state
                .external_id_registry
                .resolve_song(&raw, false)
                .map(|r| r.lock().you_tube_id.clone()),
            Some(Some(VIDEO_A.into()))
        );
        let before = p.state.external_id_registry.count();
        stream(&p.state, None).await;
        assert_eq!(
            p.state.external_id_registry.count(),
            before + 1,
            "the stream registered it"
        );
        // A heart holds the raw id too, and finds the record through the same resolver.
        assert_eq!(heard_video(&p.state, &raw).as_deref(), Some(VIDEO_A));
    }

    #[tokio::test]
    async fn a_search_re_registering_mid_stream_keeps_the_print_on_the_registered_routing() {
        let p = played(false).await;
        let bytes = song_bytes(200.0, 3);
        let (sender, receiver) = futures::channel::mpsc::unbounded::<std::io::Result<Bytes>>();
        let receiver = Arc::new(parking_lot::Mutex::new(Some(receiver)));
        let total = bytes.len();
        p.downloads.answer_with(
            "soulseek",
            &p.id,
            Box::new(move || {
                let body = receiver.lock().take()?;
                Some(DirectStreamInfo {
                    audio_stream: Box::pin(body),
                    content_type: "audio/mp4".into(),
                    content_length: Some(total as u64),
                    quality: None,
                    status_code: 200,
                    content_range: None,
                    video_id: Some(VIDEO_A.into()),
                    itag: None,
                    seconds: None,
                })
            }),
        );
        let state = p.state.clone();
        let reply = tokio::spawn(async move { stream(&state, None).await });
        let (first, rest) = bytes.split_at(bytes.len() / 2);
        sender.unbounded_send(Ok(Bytes::copy_from_slice(first))).unwrap();
        until(|| p.state.external_id_registry.heard_by(&p.id, "alice").is_some()).await;
        // A search lists the song meanwhile: a new routing object takes the id.
        let before = p.state.external_id_registry.lookup(&p.id).unwrap();
        let again = p.state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Song,
            artist: Some("The Beatles".into()),
            title: Some("Help!".into()),
            duration: Some(200),
            ..Default::default()
        });
        assert_eq!(again, p.id);
        let after = p.state.external_id_registry.lookup(&p.id).unwrap();
        assert!(!before.ptr_eq(&after), "the search swapped in a new routing");
        sender.unbounded_send(Ok(Bytes::copy_from_slice(rest))).unwrap();
        drop(sender);
        assert_eq!(reply.await.unwrap().body.len(), bytes.len());
        let id = p.id.clone();
        let registry = p.state.external_id_registry.clone();
        until(move || {
            registry
                .lookup(&id)
                .and_then(|r| r.lock().heard_by("alice").and_then(|h| h.sample_id.clone()))
                .is_some()
        })
        .await;
        let sample = after
            .lock()
            .heard_by("alice")
            .and_then(|h| h.sample_id.clone())
            .unwrap();
        let prints = p
            .state
            .heard_samples
            .prints(&sample)
            .expect("the print is stored");
        assert!(prints.whole && prints.reaches_end);
    }

    #[tokio::test]
    async fn a_whole_play_then_a_short_read_from_the_first_byte_keeps_the_whole_print() {
        let p = played(false).await;
        let bytes = song_bytes(200.0, 4);
        let calls = Arc::new(AtomicUsize::new(0));
        let (answer, count) = (bytes.clone(), calls.clone());
        p.downloads.answer_with(
            "soulseek",
            &p.id,
            Box::new(move || {
                Some(match count.fetch_add(1, Ordering::SeqCst) {
                    0 => video_stream(VIDEO_A, &answer, None),
                    _ => video_stream(VIDEO_A, &answer, Some(1023)),
                })
            }),
        );
        stream(&p.state, None).await;
        let id = sample_id_of(&HeardSource::Video {
            id: VIDEO_A.into(),
            size: Some(bytes.len() as u64),
            content_type: "audio/mp4".into(),
            itag: None,
        });
        let samples = p.state.heard_samples.clone();
        let whole_id = id.clone();
        until(move || samples.prints(&whole_id).is_some_and(|prints| prints.whole)).await;
        let whole = p.state.heard_samples.prints(&id).unwrap();

        stream(&p.state, Some("bytes=0-1023")).await;
        // Its sample is printed short, and never takes the whole one's place.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(p.state.heard_samples.prints(&id), Some(whole));
        let record = p.state.external_id_registry.heard_by(&p.id, "alice").unwrap();
        assert_eq!(record.sample_id.as_deref(), Some(id.as_str()));
    }
}

// ---- Play outcomes ---------------------------------------------------------------------------

mod outcomes {
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin;

    use super::heard::{VIDEO_A, played_with, stream};
    use super::*;
    use crate::services::common::track_acquisition_queue::PlayOutcome;
    use crate::services::prefetch::PreviewCopies;

    /// The pinned preview's whole copy, a real WAV ffmpeg can make a FLAC of, in its own copies
    /// folder.
    fn copies_with_preview(dir: &std::path::Path) -> Arc<PreviewCopies> {
        let folder = dir.join("copies");
        std::fs::create_dir_all(&folder).unwrap();
        let rate = 8_000u32;
        let frames: Vec<i16> = (0..rate * 3)
            .map(|i| {
                ((f64::from(i) * 2.0 * std::f64::consts::PI * 440.0 / f64::from(rate)).sin() * 8_000.0) as i16
            })
            .collect();
        let data = frames.len() as u32 * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        for frame in frames {
            wav.extend_from_slice(&frame.to_le_bytes());
        }
        std::fs::write(folder.join(format!("{VIDEO_A}.preview")), wav).unwrap();
        PreviewCopies::new(
            folder,
            Arc::new(crate::services::you_tube::YouTubeResolver::with_base_url(Some(
                "http://127.0.0.1:1",
            ))),
            octo_core::common::Clock::system(),
            || 0,
        )
    }

    /// A Wait for lossless play of the song pinned to its preview, with the preview's copy at
    /// hand and AcoustID `on` or off.
    async fn lossless_play(on: bool, dir: &std::path::Path) -> super::heard::Played {
        let p = played_with(true, on, Some(copies_with_preview(dir))).await;
        p.state.external_id_registry.set_you_tube_id(&p.id, VIDEO_A);
        p
    }

    fn is_flac(reply: &Reply) -> bool {
        reply.body.starts_with(b"fLaC")
    }

    /// With AcoustID off, Wait for lossless still queues the play's lossless copy and the play
    /// waits for it: the file that lands is what streams, never the stand-in.
    ///
    /// Fails without the change because the wait was skipped at once and the FLAC stand-in
    /// streamed, with nothing queued.
    #[tokio::test]
    async fn with_acoust_id_off_wait_for_lossless_still_waits_for_the_lossless_copy() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(false, dir.path()).await;
        assert!(!p.state.acoust_id.is_on(), "AcoustID is off in this play");
        let state = p.state.clone();
        let reply = tokio::spawn(async move { stream(&state, None).await });
        let request = tokio::time::timeout(
            Duration::from_secs(30),
            p.state.track_acquisition_queue.dequeue(&CancellationToken::new()),
        )
        .await
        .expect("the play queued its lossless copy")
        .expect("a request");
        assert_eq!(request.origin, Some(AcquisitionOrigin::Play));
        let landed = dir.path().join("landed.flac");
        std::fs::write(&landed, [4, 5, 6]).unwrap();
        request
            .completion
            .try_set_result(landed.to_string_lossy().into_owned());
        p.state.track_acquisition_queue.release(&request);
        let reply = tokio::time::timeout(Duration::from_secs(30), reply)
            .await
            .expect("the play is answered")
            .unwrap();
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(
            reply.body.as_ref(),
            [4, 5, 6],
            "the copy that landed, not the stand-in"
        );
        assert_eq!(reply.header("content-type"), Some("audio/flac"));
    }

    /// With AcoustID off, a copy the gate could not prove ends the wait at once and the FLAC
    /// stand-in streams, with the video the play heard.
    ///
    /// Fails without the change only through its helper: the play must queue before it can be
    /// answered.
    #[tokio::test]
    async fn with_acoust_id_off_an_unproven_copy_ends_the_wait_and_the_flac_stand_in_streams() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(false, dir.path()).await;
        let _answers = answer_waits_unproven(&p.state);
        let reply = stream(&p.state, None).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.header("content-type"), Some("audio/flac"));
        assert!(is_flac(&reply));
        assert!(
            dir.path()
                .join("copies")
                .join("flac")
                .join(format!("{VIDEO_A}.flac"))
                .is_file()
        );
        // The play heard the preview's video.
        let heard = p.state.external_id_registry.heard_by(&p.id, "alice").unwrap();
        assert_eq!(heard.source.video_id(), Some(VIDEO_A));
    }

    /// A stand-in play start asks its song's loudness as a play, for the listener's player, once.
    #[tokio::test]
    async fn a_stand_in_play_start_asks_its_loudness_as_a_play() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(false, dir.path()).await;
        let _answers = answer_waits_unproven(&p.state);
        let reply = stream(&p.state, None).await;
        assert!(is_flac(&reply));
        let player = ListeningPlays::player_key("alice", None, "test");
        assert_eq!(
            p.state
                .stream_size_warmer
                .asked_videos(&player, crate::services::you_tube::LoudnessClass::Play),
            [VIDEO_A],
            "one play ask, of the stand-in's video"
        );
    }

    #[tokio::test]
    async fn a_copy_the_gate_could_not_prove_resolves_the_wait_at_once_and_the_flac_stand_in_streams() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(true, dir.path()).await;
        let state = p.state.clone();
        let reply = tokio::spawn(async move { stream(&state, None).await });
        let request = tokio::time::timeout(
            Duration::from_secs(30),
            p.state.track_acquisition_queue.dequeue(&CancellationToken::new()),
        )
        .await
        .expect("queued")
        .expect("a request");
        assert_eq!(request.origin, Some(AcquisitionOrigin::Play));
        p.state.track_acquisition_queue.release(&request);
        // Refused, held or not proven: the gate resolves the play's completion at once.
        request
            .completion
            .try_set_error(anyhow::Error::new(PlayOutcome::NotProven));
        let reply = tokio::time::timeout(Duration::from_secs(30), reply)
            .await
            .expect("the play is answered")
            .unwrap();
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.header("content-type"), Some("audio/flac"));
        assert!(is_flac(&reply));
    }

    /// With Show who asked off, a Wait for lossless play still queues its copy under the person
    /// who played it.
    #[tokio::test]
    async fn a_lossless_plays_copy_carries_the_listener_with_show_who_asked_off() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(true, dir.path()).await;
        let mut settings = (*p.state.settings.current()).clone();
        settings.subsonic.record_requested_by = false;
        p.state.settings.set(settings);
        let state = p.state.clone();
        let reply = tokio::spawn(async move { stream(&state, None).await });
        let request = tokio::time::timeout(
            Duration::from_secs(30),
            p.state.track_acquisition_queue.dequeue(&CancellationToken::new()),
        )
        .await
        .expect("queued")
        .expect("a request");
        assert_eq!(request.requested_by(), ["alice"]);
        p.state.track_acquisition_queue.release(&request);
        request
            .completion
            .try_set_error(anyhow::Error::new(PlayOutcome::NotProven));
        let reply = tokio::time::timeout(Duration::from_secs(30), reply)
            .await
            .expect("the play is answered")
            .unwrap();
        assert_eq!(reply.status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_flac_stand_in_answers_a_probe_a_seek_and_a_head_as_a_file_does() {
        let dir = tempfile::tempdir().unwrap();
        let p = lossless_play(false, dir.path()).await;
        let _answers = answer_waits_unproven(&p.state);
        let url = "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=test";
        // Before it is built, a HEAD gets the type alone and builds nothing.
        let head = send(&app(&p.state), Method::HEAD, url, &[], Body::empty()).await;
        assert_eq!(head.status, StatusCode::OK);
        assert_eq!(head.header("content-type"), Some("audio/flac"));
        assert_eq!(head.header("content-length"), None);
        let flac = dir
            .path()
            .join("copies")
            .join("flac")
            .join(format!("{VIDEO_A}.flac"));
        assert!(!flac.exists());

        // The probe counts as the first byte: it builds the file and gets its first two bytes.
        let probe = stream(&p.state, Some("bytes=0-1")).await;
        assert_eq!(probe.status, StatusCode::PARTIAL_CONTENT);
        let length = std::fs::metadata(&flac).expect("built").len();
        assert_eq!(
            probe.header("content-range"),
            Some(format!("bytes 0-1/{length}").as_str())
        );
        assert_eq!(probe.body.as_ref(), b"fL");
        let seek = stream(&p.state, Some("bytes=100-")).await;
        assert_eq!(seek.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            seek.header("content-range"),
            Some(format!("bytes 100-{}/{length}", length - 1).as_str())
        );
        assert_eq!(seek.body.len() as u64, length - 100);
        let head = send(&app(&p.state), Method::HEAD, url, &[], Body::empty()).await;
        assert_eq!(head.header("content-length"), Some(length.to_string().as_str()));
        assert!(head.body.is_empty());
    }

    #[tokio::test]
    async fn a_play_with_no_playable_source_still_queues_its_download() {
        let navidrome = ping_ok().await;
        let library = Arc::new(FakeLibrary::with_external(
            "external-track",
            "soulseek",
            "track-id",
        ));
        let state = state_with(playback_settings(&navidrome.uri(), false, true), |inner| {
            inner.download_service = Arc::new(FakeStreams::default());
            inner.local_library = library.clone();
        });
        let reply = stream(&state, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        for _ in 0..100 {
            if state.track_acquisition_queue.waiting_plays() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state.track_acquisition_queue.waiting_plays(), 1);
    }
}

// ---- A kept outside song in Octo's apps --------------------------------------------------

/// An outside song with a preview to stream, a library that can be given its file, and the
/// state over both, with getting songs ahead off.
fn kept_song_state(
    navidrome: &MockServer,
    wait_for_lossless: bool,
) -> (
    octo_gate_ticket::Guarded<crate::app::AppState>,
    Arc<FakeStreams>,
    Arc<FakeLibrary>,
) {
    let downloads = Arc::new(FakeStreams::streaming(
        "soulseek",
        "track-id",
        &[1, 2, 3],
        "audio/mp4",
    ));
    let library = Arc::new(FakeLibrary::with_external(
        "external-track",
        "soulseek",
        "track-id",
    ));
    let state = state_with(
        playback_settings(&navidrome.uri(), wait_for_lossless, false),
        |inner| {
            inner.download_service = downloads.clone();
            inner.local_library = library.clone();
        },
    );
    (state, downloads, library)
}

/// The song's file in the library, as a heart leaves it.
fn keep_file(library: &FakeLibrary, dir: &tempfile::TempDir) {
    let path = dir.path().join("song.mp3");
    std::fs::write(&path, [7, 7, 7, 7]).expect("written");
    library.local_paths.lock().insert(
        ("soulseek".into(), "track-id".into()),
        path.to_string_lossy().into_owned(),
    );
}

#[tokio::test]
async fn an_octo_app_plays_a_kept_songs_file_with_getting_songs_ahead_off() {
    let navidrome = ping_ok().await;
    let (state, downloads, library) = kept_song_state(&navidrome, false);
    let dir = tempfile::tempdir().expect("a temp dir");
    keep_file(&library, &dir);
    let app = app(&state);

    let reply = get(
        &app,
        "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Octo",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), [7, 7, 7, 7]);
    assert_eq!(reply.header("content-type"), Some("audio/mpeg"));
    assert!(downloads.stream_calls().is_empty(), "no preview opened");
}

#[tokio::test]
async fn other_apps_keep_a_kept_songs_preview() {
    let navidrome = ping_ok().await;
    let (state, downloads, library) = kept_song_state(&navidrome, false);
    let dir = tempfile::tempdir().expect("a temp dir");
    keep_file(&library, &dir);
    let app = app(&state);

    let reply = get(
        &app,
        "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=NaviBeat",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_ref(), [1, 2, 3]);
    assert_eq!(reply.header("content-type"), Some("audio/mp4"));
    assert_eq!(downloads.stream_calls().len(), 1);
}

#[tokio::test]
async fn an_octo_app_play_that_started_on_the_preview_keeps_it_once_the_file_lands() {
    let navidrome = ping_ok().await;
    let (state, downloads, library) = kept_song_state(&navidrome, false);
    let app = app(&state);
    let url = "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Octo";

    let first = send(&app, Method::GET, url, &[("Range", "bytes=0-")], Body::empty()).await;
    assert_eq!(first.body.as_ref(), [1, 2, 3]);

    let dir = tempfile::tempdir().expect("a temp dir");
    keep_file(&library, &dir);
    let later = send(&app, Method::GET, url, &[("Range", "bytes=2-")], Body::empty()).await;

    assert_eq!(later.body.as_ref(), [1, 2, 3], "still the preview");
    assert_eq!(later.header("content-type"), Some("audio/mp4"));
    assert_eq!(downloads.stream_calls().len(), 2);
}

#[tokio::test]
async fn an_octo_app_still_waits_for_lossless_on_a_song_not_kept_yet() {
    let navidrome = ping_ok().await;
    let (state, downloads, _library) = kept_song_state(&navidrome, true);
    let app = app(&state);
    let response = tokio::spawn(async move {
        get(
            &app,
            "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Octo",
        )
        .await
    });

    let queue = state.track_acquisition_queue.clone();
    let request = tokio::time::timeout(Duration::from_secs(30), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("the stream queued an acquisition")
        .expect("a request");
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("octo-playback.flac");
    std::fs::write(&path, [4, 5, 6]).expect("written");
    request
        .completion
        .try_set_result(path.to_string_lossy().into_owned());
    queue.release(&request);

    let response = response.await.expect("the request ran");
    assert_eq!(response.body.as_ref(), [4, 5, 6]);
    assert_eq!(response.header("content-type"), Some("audio/flac"));
    assert!(
        downloads.stream_calls().is_empty(),
        "the play waited for the lossless copy"
    );
}

#[tokio::test]
async fn an_octo_app_play_served_its_lossless_copy_keeps_it_on_the_next_range() {
    let navidrome = ping_ok().await;
    let (state, downloads, library) = kept_song_state(&navidrome, true);
    let app = app(&state);
    let url = "/rest/stream?id=external-track&u=alice&t=good&s=salt&v=1.16.1&c=Octo";
    let first = {
        let app = app.clone();
        tokio::spawn(async move { get(&app, url).await })
    };
    let queue = state.track_acquisition_queue.clone();
    let request = tokio::time::timeout(Duration::from_secs(30), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("the stream queued an acquisition")
        .expect("a request");
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("octo-playback.flac");
    std::fs::write(&path, [4, 5, 6]).expect("written");
    request
        .completion
        .try_set_result(path.to_string_lossy().into_owned());
    queue.release(&request);
    assert_eq!(first.await.expect("ran").body.as_ref(), [4, 5, 6]);
    // The copy is now the song's file in the library.
    library.local_paths.lock().insert(
        ("soulseek".into(), "track-id".into()),
        path.to_string_lossy().into_owned(),
    );

    let later = send(&app, Method::GET, url, &[("Range", "bytes=2-")], Body::empty()).await;
    assert_eq!(later.header("content-type"), Some("audio/flac"));
    assert_eq!(later.body.as_ref(), [6]);
    assert!(downloads.stream_calls().is_empty(), "never the preview");
}

/// The app's state with an outside song (`outside-song`) the registry holds, whose stream the
/// fake answers from `video`; with Navidrome, the fake streams and the song's registry id.
async fn outside_with_video(
    video: &'static str,
) -> (
    MockServer,
    octo_gate_ticket::Guarded<crate::app::AppState>,
    Arc<FakeStreams>,
    String,
) {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    let library = Arc::new(FakeLibrary::default());
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let id = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Started".into()),
        ..Default::default()
    });
    library.add_external("outside-song", "soulseek", &id);
    downloads.answer_with(
        "soulseek",
        &id,
        Box::new(move || {
            let chunk: std::io::Result<bytes::Bytes> = Ok(bytes::Bytes::from_static(&[1, 2, 3]));
            Some(crate::services::i_download_service::DirectStreamInfo {
                audio_stream: Box::pin(futures::stream::iter([chunk])),
                content_type: "audio/mp4".into(),
                content_length: Some(3),
                quality: None,
                status_code: 200,
                content_range: None,
                video_id: Some(video.to_string()),
                itag: None,
                seconds: None,
            })
        }),
    );
    (navidrome, state, downloads, id)
}

#[tokio::test]
async fn an_outside_stream_names_its_video_and_hands_the_service_its_play() {
    let (_navidrome, state, downloads, id) = outside_with_video("v1").await;
    let app = app(&state);
    let url = format!(
        "/rest/stream?id=outside-song&{}&octoPlay=e7.0",
        auth("alice", "good", "Octo")
    );
    let reply = send(
        &app,
        Method::GET,
        &url,
        &[("X-Octo-Device-Id", "install-1")],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("x-octo-video"), Some("v1"));

    let offline = send(
        &app,
        Method::GET,
        &url,
        &[("X-Octo-Device-Id", "install-1"), ("X-Octo-Purpose", "offline")],
        Body::empty(),
    )
    .await;
    assert_eq!(offline.status, StatusCode::OK);

    let plays: Vec<_> = downloads.stream_plays().into_iter().flatten().collect();
    assert_eq!(plays.len(), 2, "every outside stream hands its play on");
    assert_eq!(plays[0].token.as_deref(), Some("e7.0"));
    assert!(plays[0].octo_device);
    assert!(
        !plays[0].key.contains('\n'),
        "an Octo device's key carries no address"
    );
    assert_eq!(
        plays[1].key,
        format!("{}\noffline", plays[0].key),
        "an offline copy is a play of its own"
    );
    let heard = state
        .external_id_registry
        .heard_by(&id, "alice")
        .and_then(|record| record.source.video_id().map(str::to_string));
    assert_eq!(heard.as_deref(), Some("v1"), "heard names the video served");
}

#[tokio::test]
async fn a_scout_read_is_heard_by_nobody() {
    let (_navidrome, state, downloads, id) = outside_with_video("v1").await;
    let app = app(&state);
    let url = format!(
        "/rest/stream?id=outside-song&{}&octoPlay=e7.0",
        auth("alice", "good", "Octo")
    );
    let reply = send(
        &app,
        Method::GET,
        &url,
        &[
            ("X-Octo-Device-Id", "install-1"),
            ("X-Octo-Purpose", "scout"),
            ("Range", "bytes=0-"),
        ],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("x-octo-video"), Some("v1"));
    assert_eq!(
        state.external_id_registry.heard_by(&id, "alice"),
        None,
        "a look is heard by nobody"
    );
    let plays: Vec<_> = downloads.stream_plays().into_iter().flatten().collect();
    assert!(plays[0].peeks());
}

#[tokio::test]
async fn the_flac_stand_in_keeps_a_running_plays_video_and_gives_a_new_play_the_choice() {
    let (_navidrome, state, _downloads, id) = outside_with_video("v1").await;
    let registry = &state.external_id_registry;
    registry.set_you_tube_id(&id, "old");
    let running = crate::services::i_download_service::StreamPlay {
        key: "x_phone".into(),
        token: Some("e1.0".into()),
        method: "GET".into(),
        ..Default::default()
    };
    registry.bind_play(&id, &running, "old");
    registry.confirm_play_size(&id, &running, 4_000_000);
    registry
        .choose_stream_video(
            &id,
            crate::services::soulseek::StreamChoice {
                video: "new".into(),
                by: "alice".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");

    let (decision, video, size) = super::media::stand_in_video(&state, &running, Some("bytes=500-"), &id);
    assert_eq!(
        decision,
        crate::services::you_tube::pin_recheck::PlayStart::Continue
    );
    assert_eq!(
        (video.as_deref(), size),
        (Some("old"), Some(4_000_000)),
        "the running play's FLAC"
    );

    let restarted = crate::services::i_download_service::StreamPlay {
        token: Some("e1.1".into()),
        ..running.clone()
    };
    let (decision, video, size) = super::media::stand_in_video(&state, &restarted, Some("bytes=0-"), &id);
    assert_eq!(
        decision,
        crate::services::you_tube::pin_recheck::PlayStart::Start { switch: true }
    );
    assert_eq!(
        (video.as_deref(), size),
        (Some("new"), None),
        "the choice's FLAC, of no known size yet"
    );
}

#[test]
fn a_pinned_chart_cover_says_its_country() {
    use super::media::chart_cover_words;
    assert_eq!(
        chart_cover_words("34", Some("jp"), "Popular right now · Japan").as_deref(),
        Some("Popular · Japan")
    );
    assert_eq!(
        chart_cover_words("34", Some("ae"), "Popular right now · United Arab Emirates").as_deref(),
        Some("Popular · United Arab Emirates")
    );
    assert_eq!(
        chart_cover_words("15", Some("jp"), "Top R&B/Soul · Japan").as_deref(),
        Some("Top R&B/Soul · Japan")
    );
    // The listener's own lists say what they always said.
    assert_eq!(
        chart_cover_words("34", None, "Popular right now").as_deref(),
        Some("Popular")
    );
    assert_eq!(chart_cover_words("18", None, "Top Hip-Hop/Rap"), None);
}

// ---- Chart lists for an app that signs in with an API key ----------------------------------

mod api_key_charts {
    use std::sync::Arc;
    use std::time::Duration;

    use octo_core::common::Clock;
    use octo_core::settings::GeneratedPlaylistSettings;
    use octo_subsonic::subsonic_request_parser::Parameters;
    use wiremock::matchers::{method, path, query_param_is_missing};

    use super::*;
    use crate::services::charts::ChartCountryStore;
    use crate::services::charts::apple_music_pages::AppleMusicPages;
    use crate::services::common::TopSongsService;
    use crate::services::common::test_fakes::FakeMetadata;
    use crate::services::cover_art::ArtworkHints;
    use crate::services::library::ChartPlaylistService;
    use crate::services::metadata::deezer_metadata_service::DeezerMetadataService;
    use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
    use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
    use crate::services::subsonic::SubsonicProxyService;

    const US_ALL: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/rust-migration/fixtures/apple-music/us_all.html"
    ));

    /// Navidrome with one API key, "alice-key", that tokenInfo names alice; a normal sign-in
    /// with the token "good" is accepted too. Every library search finds nothing.
    struct ChartNavidrome;

    impl Respond for ChartNavidrome {
        fn respond(&self, request: &MockRequest) -> ResponseTemplate {
            let query = query_of(request);
            let path = request.url.path();
            let key_ok = query.get("apiKey").map(String::as_str) == Some("alice-key");
            if path.ends_with("/rest/ping") {
                let ok = key_ok || query.get("t").map(String::as_str) == Some("good");
                return navidrome_json(if ok {
                    NAVIDROME_OK
                } else {
                    NAVIDROME_WRONG_PASSWORD
                });
            }
            if path.ends_with("/rest/tokenInfo") {
                return navidrome_json(if key_ok {
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","tokenInfo":{"username":"alice"}}}"#
                } else {
                    r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":44,"message":"Invalid API key"}}}"#
                });
            }
            if path.ends_with("/rest/getPlaylists") {
                return navidrome_json(
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","playlists":{"playlist":[]}}}"#,
                );
            }
            if path.ends_with("/rest/search3") {
                return navidrome_json(
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","searchResult3":{}}}"#,
                );
            }
            ResponseTemplate::new(404)
        }
    }

    struct Fixture {
        navidrome: MockServer,
        state: octo_gate_ticket::Guarded<crate::app::AppState>,
        _apple: MockServer,
    }

    impl Fixture {
        async fn new() -> Fixture {
            let navidrome = MockServer::builder().start().await;
            Mock::given(any())
                .respond_with(ChartNavidrome)
                .mount(&navidrome)
                .await;
            let apple = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/us/new/top-charts/songs"))
                .and(query_param_is_missing("genreId"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(US_ALL.as_bytes().to_vec(), "text/html"),
                )
                .mount(&apple)
                .await;
            let mut settings = settings(&navidrome.uri());
            settings.subsonic.enable_search_discovery = true;
            settings.generated_playlists = GeneratedPlaylistSettings {
                charts: String::new(),
                chart_country: "us".to_string(),
                ..Default::default()
            };
            let apple_url = apple.uri();
            let state = state_with(settings, |inner| {
                let settings = Arc::clone(&inner.settings);
                let registry = Arc::clone(&inner.external_id_registry);
                let http = Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new())));
                let deezer = DeezerMetadataService::with_base_url(
                    http,
                    Arc::clone(&settings),
                    format!("http://{}", crate::services::test_support::refused_address()),
                );
                let top_songs = TopSongsService::new(
                    deezer,
                    None,
                    Arc::new(FakeMetadata::default()),
                    Arc::clone(&registry),
                    Arc::new(AppleMusicPages::with_base_url(&apple_url, Duration::ZERO)),
                    Arc::new(ArtworkHints::new()),
                    Arc::clone(&settings),
                )
                .with_listeners(Arc::new(ChartCountryStore::new(None)));
                inner.chart_playlists = Arc::new(ChartPlaylistService::new(
                    top_songs.clone(),
                    Arc::clone(&inner.subsonic_response_builder),
                    registry,
                    SubsonicProxyService::new(Arc::clone(&settings)),
                    settings,
                    Clock::system(),
                ));
                inner.top_songs = top_songs;
            });
            Fixture {
                navidrome,
                state,
                _apple: apple,
            }
        }

        async fn token_infos(&self) -> usize {
            received_paths(&self.navidrome)
                .await
                .iter()
                .filter(|p| p.ends_with("/rest/tokenInfo"))
                .count()
        }

        /// alice's chart list id, with the list made for her.
        async fn alices_list(&self) -> String {
            let sign_in: Parameters = [
                ("u", "alice"),
                ("t", "good"),
                ("s", "salt"),
                ("v", "1.16.1"),
                ("c", "test"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            self.state
                .chart_playlists
                .songs("alice", octo_core::charts::chart_settings::OVERALL, &sign_in)
                .await;
            let lists = self.state.chart_playlists.list("alice", &sign_in).await;
            assert_eq!(lists.len(), 1, "one chart list is made");
            lists[0].id.clone()
        }
    }

    const KEY: &str = "apiKey=alice-key&v=1.16.1&c=test&f=json";

    #[tokio::test]
    async fn an_api_key_app_lists_its_chart_lists_and_mixes() {
        let fixture = Fixture::new().await;
        let id = fixture.alices_list().await;

        let reply = get(&app(&fixture.state), &format!("/rest/getPlaylists.view?{KEY}")).await;

        let text = reply.text();
        assert!(text.contains("Popular right now"), "{text}");
        assert!(text.contains(&id), "{text}");
    }

    #[tokio::test]
    async fn an_api_key_app_opens_a_chart_list() {
        let fixture = Fixture::new().await;
        let id = fixture.alices_list().await;

        let reply = get(
            &app(&fixture.state),
            &format!("/rest/getPlaylist.view?id={id}&{KEY}"),
        )
        .await;

        let envelope = reply.envelope();
        assert_eq!(envelope["status"], "ok", "{}", reply.text());
        assert_eq!(
            envelope["playlist"]["name"],
            "Popular right now",
            "{}",
            reply.text()
        );
        assert!(
            !envelope["playlist"]["entry"]
                .as_array()
                .expect("songs")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn an_api_key_app_gets_a_chart_cover() {
        let fixture = Fixture::new().await;
        let id = fixture.alices_list().await;

        let reply = get(
            &app(&fixture.state),
            &format!("/rest/getCoverArt.view?id={id}&size=64&{KEY}"),
        )
        .await;

        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.header("content-type"), Some("image/jpeg"));
        assert!(
            !received_paths(&fixture.navidrome)
                .await
                .iter()
                .any(|p| p.ends_with("/rest/getCoverArt")),
            "the chart cover is Octo's own"
        );
    }

    #[tokio::test]
    async fn an_unsigned_cover_request_never_asks_token_info() {
        let fixture = Fixture::new().await;
        let id = fixture.alices_list().await;
        let before = fixture.token_infos().await;

        get(
            &app(&fixture.state),
            &format!("/rest/getCoverArt.view?id={id}&apiKey=wrong-key&v=1.16.1&c=test"),
        )
        .await;
        get(
            &app(&fixture.state),
            &format!("/rest/getCoverArt.view?id={id}&v=1.16.1&c=test"),
        )
        .await;

        assert_eq!(fixture.token_infos().await, before, "tokenInfo was never asked");
    }

    #[tokio::test]
    async fn a_normal_sign_in_never_asks_token_info() {
        let fixture = Fixture::new().await;
        let id = fixture.alices_list().await;

        let lists = get(
            &app(&fixture.state),
            "/rest/getPlaylists.view?u=alice&t=good&s=salt&v=1.16.1&c=test&f=json",
        )
        .await;
        let cover = get(
            &app(&fixture.state),
            &format!("/rest/getCoverArt.view?id={id}&size=64&u=alice&t=good&s=salt&v=1.16.1&c=test"),
        )
        .await;

        assert!(lists.text().contains("Popular right now"), "{}", lists.text());
        assert_eq!(cover.header("content-type"), Some("image/jpeg"));
        assert_eq!(fixture.token_infos().await, 0);
    }
}

// ---- Placement gate play path tests ------------------------------------------------------

mod play_gate_tests {
    use super::*;
    use octo_core::fingerprint::heart_gate::AcquisitionOrigin;
    use octo_gate_ticket::TimerSeam;

    use crate::services::common::AcquisitionTarget;
    use crate::services::common::track_acquisition_queue::{
        CompletionLevel, ParkResult, ParkStage, QueueGateClosed,
    };
    use crate::services::gate::test_kit::{ScriptedChecker, TestGate};
    use crate::services::gate::{
        CheckAnswer, GateCancel, LastAnswer, PointOneOutcome, Target, TargetSet, gated_fs,
    };

    const PREVIEW_BYTES: &[u8] = &[1, 2, 3];

    struct GatePlayWorld {
        _navidrome: MockServer,
        _music: tempfile::TempDir,
        _pool: tempfile::TempDir,
        state: octo_gate_ticket::Guarded<crate::app::AppState>,
        downloads: Arc<FakeStreams>,
        checker: Arc<ScriptedChecker>,
    }

    async fn build_world(timeout_secs: i32, check_ms: i64) -> GatePlayWorld {
        let navidrome = ping_ok().await;
        let music = tempfile::tempdir().expect("music root");
        let pool = tempfile::tempdir().expect("pool root");
        let downloads = Arc::new(FakeStreams::streaming(
            "soulseek",
            "track-id",
            PREVIEW_BYTES,
            "audio/mp4",
        ));
        let library = Arc::new(FakeLibrary::with_external(
            "external-track",
            "soulseek",
            "track-id",
        ));
        let mut settings = playback_settings(&navidrome.uri(), true, false);
        settings.subsonic.lossless_wait_timeout_seconds = timeout_secs;
        settings.gate.placement_check_ms = check_ms;
        let state = state_with(settings, |inner| {
            inner.download_service = downloads.clone();
            inner.local_library = library.clone();
        });
        let checker = Arc::new(ScriptedChecker::new(
            music.path().to_path_buf(),
            pool.path().to_path_buf(),
        ));
        state.placement_gate.set_checker(checker.clone());
        GatePlayWorld {
            _navidrome: navidrome,
            _music: music,
            _pool: pool,
            state,
            downloads,
            checker,
        }
    }

    #[tokio::test]
    async fn a_heart_joined_to_a_play_parks_on_closed_pool_and_places_after_return() {
        let w = build_world(0, 20).await;
        w.checker.set_pass(Target::MusicRoot);
        w.checker.set_wait(Target::Pool, "Pool folder unavailable", false);

        let queue = &w.state.track_acquisition_queue;
        let member = AcquisitionTarget::Member("alice".to_string());

        // Member's play arrives first, then the same member hearts it before dispatch.
        let play_comp = queue.enqueue_as(
            Some(AcquisitionOrigin::Play),
            Vec::new(),
            &member,
            false,
            "soulseek",
            "track-id",
            false,
            false,
            true,
            None,
            true,
            Some("alice"),
            false,
            None,
        );
        let heart_comp = queue.enqueue_as(
            Some(AcquisitionOrigin::Heart),
            vec![octo_core::fingerprint::heart_gate::HeartGate {
                user: "alice".to_string(),
                origin: AcquisitionOrigin::Heart,
                r: None,
                heard: None,
                heard_seconds: None,
                expected_seconds: octo_core::fingerprint::heart_gate::ExpectedSeconds::NotComputed,
                legacy_heard_seconds: None,
                reading: octo_core::fingerprint::heart_gate::HeardReading::NotHeard,
                keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
            }],
            &member,
            false,
            "soulseek",
            "track-id",
            true,
            false,
            true,
            None,
            true,
            Some("alice"),
            false,
            None,
        );
        assert!(play_comp.same_as(&heart_comp));

        let req = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("dequeued request");
        let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());
        let wait = match w
            .state
            .placement_gate
            .point_one(&mut unlocked, TargetSet::both(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Closed(wait) => wait,
            other => panic!("expected closed pool, got {other:?}"),
        };
        assert_eq!(wait.target, Target::Pool);

        let parked = queue
            .park(
                Arc::clone(&req),
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert!(matches!(parked, ParkResult::Parked { .. }));
        assert_eq!(queue.parked_for_target(Target::Pool), 1);
        assert_eq!(
            play_comp.level(),
            CompletionLevel::Parked { target: Target::Pool }
        );
        assert!(!heart_comp.is_completed(), "parked heart must not fail");

        // Pool returns: check releases the parked ticket and the worker dequeues and completes it.
        w.checker.set_pass(Target::Pool);
        let _ = w
            .state
            .placement_gate
            .check_now(&mut unlocked, Target::Pool, &GateCancel::none())
            .await;
        let resumed = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("released heart re-dispatched");
        assert!(resumed.completion.same_as(&heart_comp));
        resumed.completion.try_set_result("/music/alice/placed.flac");
        queue.release(&resumed);

        let placed = heart_comp
            .wait_unlocked(&mut unlocked)
            .await
            .expect("placed after return");
        assert_eq!(placed, "/music/alice/placed.flac");
        assert_eq!(queue.parked_count(), 0);
    }

    #[tokio::test]
    async fn a_pure_play_at_a_closed_gate_ends_gate_closed_and_a_play_on_an_open_target_runs() {
        let w = build_world(0, 20).await;
        w.checker
            .set_wait(Target::MusicRoot, "Music folder offline", false);

        // Lossless play with timeout 0 still falls back to preview on a closed gate (never error 70).
        let app = app(&w.state);
        let reply = get(
            &app,
            "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(reply.body.as_ref(), PREVIEW_BYTES);

        // The play-only request dequeued while MusicRoot is closed ends QueueGateClosed, never parks.
        let queue = &w.state.track_acquisition_queue;
        let play_req = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("queued play");
        let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());
        let wait = match w
            .state
            .placement_gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Closed(wait) => wait,
            other => panic!("expected closed music root, got {other:?}"),
        };
        let park_res = queue
            .park(
                Arc::clone(&play_req),
                ParkStage::Start,
                wait.target,
                wait.line.clone(),
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert_eq!(park_res, ParkResult::PlayOnlyClosed);
        assert_eq!(queue.parked_count(), 0);
        let err = play_req
            .completion
            .wait_unlocked(&mut unlocked)
            .await
            .expect_err("play-only ends GateClosed");
        let closed = err
            .downcast_ref::<QueueGateClosed>()
            .expect("typed QueueGateClosed");
        assert_eq!(closed.target, Target::MusicRoot);
        assert_eq!(closed.line, "Music folder offline");

        // Now MusicRoot opens while Pool is closed: a member heart parks on Pool, a member play
        // ends QueueGateClosed, and a shared play runs and succeeds while the member heart stays parked.
        w.checker.set_pass(Target::MusicRoot);
        w.checker.set_wait(Target::Pool, "Pool offline", false);
        let member = AcquisitionTarget::Member("bob".to_string());
        let _member_heart = queue.enqueue_as(
            Some(AcquisitionOrigin::Heart),
            Vec::new(),
            &member,
            false,
            "soulseek",
            "member-song",
            false,
            true,
            true,
            None,
            true,
            Some("bob"),
            false,
            None,
        );
        let heart_req = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("member heart");
        let pool_wait = match w
            .state
            .placement_gate
            .point_one(&mut unlocked, TargetSet::both(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Closed(wait) => wait,
            other => panic!("expected closed pool, got {other:?}"),
        };
        assert!(matches!(
            queue
                .park(
                    Arc::clone(&heart_req),
                    ParkStage::Start,
                    pool_wait.target,
                    pool_wait.line,
                    pool_wait.ticket,
                    false,
                    false,
                    None,
                )
                .await,
            ParkResult::Parked { .. }
        ));

        // Shared play whose own target (MusicRoot) is open runs and completes.
        let shared_comp = queue.enqueue_as(
            Some(AcquisitionOrigin::Play),
            Vec::new(),
            &AcquisitionTarget::Shared,
            false,
            "soulseek",
            "open-shared-song",
            false,
            false,
            true,
            None,
            true,
            Some("alice"),
            false,
            None,
        );
        let shared_req = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("shared play");
        assert_eq!(shared_req.external_id, "open-shared-song");
        let pass = w
            .state
            .placement_gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await;
        assert!(matches!(pass, PointOneOutcome::Pass(_)));
        shared_req.completion.try_set_result("/music/shared/open.flac");
        queue.release(&shared_req);
        assert_eq!(
            shared_comp
                .wait_unlocked(&mut unlocked)
                .await
                .expect("shared play ran"),
            "/music/shared/open.flac"
        );
        assert_eq!(queue.parked_for_target(Target::Pool), 1);
    }

    #[tokio::test]
    async fn plays_dispatch_ahead_of_released_stars_with_star_every_fourth() {
        let w = build_world(0, 20).await;
        w.checker
            .set_wait(Target::MusicRoot, "Music folder offline", false);

        let queue = &w.state.track_acquisition_queue;
        let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());

        // Park 200 stars on MusicRoot.
        for idx in 0..200 {
            let id = format!("star-{idx}");
            let _ = queue.enqueue_as(
                Some(AcquisitionOrigin::Heart),
                Vec::new(),
                &AcquisitionTarget::Shared,
                false,
                "soulseek",
                &id,
                true,
                false,
                true,
                None,
                true,
                Some("alice"),
                false,
                None,
            );
            let req = queue
                .dequeue(&CancellationToken::new())
                .await
                .expect("star dequeued");
            let wait = match w
                .state
                .placement_gate
                .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
                .await
            {
                PointOneOutcome::Closed(wait) => wait,
                other => panic!("expected closed music root, got {other:?}"),
            };
            assert!(matches!(
                queue
                    .park(
                        Arc::clone(&req),
                        ParkStage::Start,
                        wait.target,
                        wait.line,
                        wait.ticket,
                        false,
                        false,
                        None,
                    )
                    .await,
                ParkResult::Parked { .. }
            ));
        }
        assert_eq!(queue.parked_count(), 200);

        // MusicRoot returns and releases all 200 stars.
        w.checker.set_pass(Target::MusicRoot);
        let _ = w
            .state
            .placement_gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await;

        // A lossless play arrives: it dispatches before all 200 released stars.
        let _ = queue.enqueue_as(
            Some(AcquisitionOrigin::Play),
            Vec::new(),
            &AcquisitionTarget::Shared,
            false,
            "soulseek",
            "play-first",
            false,
            false,
            true,
            None,
            true,
            Some("alice"),
            false,
            None,
        );
        let first = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("first dispatched");
        assert_eq!(first.external_id, "play-first");
        assert!(!first.is_star);
        queue.release(&first);

        // Enqueue 4 plays while released stars wait: star dispatches after the third play
        // (counting the first play above, every third consecutive play yields to a star).
        for n in 0..4 {
            let _ = queue.enqueue_as(
                Some(AcquisitionOrigin::Play),
                Vec::new(),
                &AcquisitionTarget::Shared,
                false,
                "soulseek",
                &format!("burst-play-{n}"),
                false,
                false,
                true,
                None,
                true,
                Some("alice"),
                false,
                None,
            );
        }
        let mut dispatched_stars = Vec::new();
        for _ in 0..4 {
            let req = queue
                .dequeue(&CancellationToken::new())
                .await
                .expect("dispatched");
            dispatched_stars.push(req.is_star);
            queue.release(&req);
        }
        // First play already incremented streak to 1, so burst picks: Play (2), Play (3), Star (0), Play (1).
        assert_eq!(dispatched_stars, vec![false, false, true, false]);
    }

    #[tokio::test]
    async fn play_budget_slow_healthy_root_keeps_lossless_wait_and_serves_flac_while_wait_falls_back_immediately()
     {
        // Part 1: timeout 0 with held check -> stays waiting past budget, falls back immediately on Wait.
        {
            let w = build_world(0, 20).await;
            let hold = w.checker.hold_next(Target::MusicRoot);
            let app = app(&w.state);
            let task = tokio::spawn(async move {
                get(
                    &app,
                    "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
                )
                .await
            });
            hold.wait_entered().await;
            w.checker
                .set_wait(Target::MusicRoot, "Music folder offline", false);
            hold.release();

            let reply = task.await.expect("stream task");
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
            assert_eq!(reply.body.as_ref(), PREVIEW_BYTES);
        }

        // Part 2: slow healthy root, timeout 30 -> NotYet keeps lossless wait; check passes and
        // acquisition finishes with FLAC -> serves FLAC, 0 stand-ins, last_answer & lease_epoch unchanged.
        {
            let seam = TimerSeam::new();
            let _seam_guard = seam.install_on_thread();
            let w = build_world(30, 20).await;
            let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());
            let _ = w
                .state
                .placement_gate
                .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
                .await;
            let epoch_before = w.state.placement_gate.lease_epoch(Target::MusicRoot);

            let flac_file = w._music.path().join("landed.flac");
            std::fs::write(&flac_file, b"fLaC-lossless-bytes").expect("flac file");

            let hold = w.checker.hold_next(Target::MusicRoot);
            let app = app(&w.state);
            let task = tokio::spawn(async move {
                get(
                    &app,
                    "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
                )
                .await
            });
            hold.wait_entered().await;
            let armed = seam.wait_armed("lossless-wait").await;
            assert_eq!(armed.duration, Duration::from_secs(30));

            // Budget elapsed (NotYet), yet root state is completely unchanged and no stand-in was served.
            assert_eq!(
                w.state.placement_gate.last_answer(Target::MusicRoot),
                LastAnswer::Pass
            );
            assert_eq!(
                w.state.placement_gate.lease_epoch(Target::MusicRoot),
                epoch_before
            );
            assert_eq!(
                w.state.placement_gate.closed_total_now(Target::MusicRoot),
                Duration::ZERO
            );
            assert!(w.downloads.stream_calls().is_empty());

            // Check passes and acquisition completes with the lossless file.
            w.checker.set_pass(Target::MusicRoot);
            hold.release();
            let req = w
                .state
                .track_acquisition_queue
                .dequeue(&CancellationToken::new())
                .await
                .expect("play acquisition");
            req.completion
                .try_set_result(flac_file.to_string_lossy().into_owned());
            w.state.track_acquisition_queue.release(&req);

            let reply = task.await.expect("stream task");
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
            assert_eq!(reply.header("content-type"), Some("audio/flac"));
            assert_eq!(reply.body.as_ref(), b"fLaC-lossless-bytes");
            assert!(w.downloads.stream_calls().is_empty(), "0 stand-ins served");
            assert_eq!(
                w.state.placement_gate.last_answer(Target::MusicRoot),
                LastAnswer::Pass
            );
            assert_eq!(
                w.state.placement_gate.lease_epoch(Target::MusicRoot),
                epoch_before
            );
        }

        // Part 3: stat never released and acquisition held -> stand-in arrives only when the
        // play's own lossless wait ends, not at the budget.
        {
            let seam = TimerSeam::new();
            let _seam_guard = seam.install_on_thread();
            let w = build_world(30, 20).await;
            let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());
            let _ = w
                .state
                .placement_gate
                .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
                .await;
            let epoch_before = w.state.placement_gate.lease_epoch(Target::MusicRoot);

            let hold = w.checker.hold_next(Target::MusicRoot);
            let app = app(&w.state);
            let task = tokio::spawn(async move {
                get(
                    &app,
                    "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
                )
                .await
            });
            hold.wait_entered().await;
            seam.wait_armed("lossless-wait").await;
            assert!(!task.is_finished(), "must not fall back at budget");
            assert!(seam.fire_label("lossless-wait"));

            let reply = task.await.expect("stream task");
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
            assert_eq!(reply.body.as_ref(), PREVIEW_BYTES);
            assert_eq!(
                w.state.placement_gate.last_answer(Target::MusicRoot),
                LastAnswer::Pass
            );
            assert_eq!(
                w.state.placement_gate.lease_epoch(Target::MusicRoot),
                epoch_before
            );
            hold.release();
        }
    }

    #[tokio::test]
    async fn cache_fill_play_at_closed_gate_ends_gate_closed_and_never_parks() {
        let w = build_world(0, 20).await;
        w.checker
            .set_wait(Target::MusicRoot, "Music folder offline", false);

        let app = app(&w.state);
        let reply = get(
            &app,
            "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(reply.body.as_ref(), PREVIEW_BYTES);

        let queue = &w.state.track_acquisition_queue;
        let req = queue
            .dequeue(&CancellationToken::new())
            .await
            .expect("queued play");
        let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());
        let wait = match w
            .state
            .placement_gate
            .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Closed(wait) => wait,
            other => panic!("expected closed music root, got {other:?}"),
        };
        let result = queue
            .park(
                Arc::clone(&req),
                ParkStage::Start,
                wait.target,
                wait.line,
                wait.ticket,
                false,
                false,
                None,
            )
            .await;
        assert_eq!(result, ParkResult::PlayOnlyClosed);
        assert_eq!(queue.parked_count(), 0);
        assert_eq!(w.state.placement_gate.parked(Target::MusicRoot), 0);
    }

    #[tokio::test]
    async fn slow_play_leaves_root_pass_and_in_flight_heart_pass_valid() {
        let seam = TimerSeam::new();
        let _seam_guard = seam.install_on_thread();
        let w = build_world(30, 20).await;
        let mut unlocked = TestGate::mint_unlocked_with(w.state.gate_locks.clone());

        // Heart acquires a valid pass on MusicRoot and completes its first gated_fs op.
        let heart_pass = match w
            .state
            .placement_gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await
            .expect("check succeeded")
        {
            CheckAnswer::Pass(pass) | CheckAnswer::NoGuard(pass) => pass,
            CheckAnswer::Wait(wait) => panic!("unexpected wait: {}", wait.line),
        };
        let epoch_before = w.state.placement_gate.lease_epoch(Target::MusicRoot);
        let staged = w._music.path().join("heart.part");
        let placed = w._music.path().join("heart.flac");
        gated_fs::write(&heart_pass, &staged, b"heart-bytes").expect("first heart op");

        // A lossless play starts while the next check is held slow; the play times out on its own
        // lossless wait and serves the stand-in without changing any shared gate state.
        let hold = w.checker.hold_next(Target::MusicRoot);
        let app = app(&w.state);
        let play_task = tokio::spawn(async move {
            get(
                &app,
                "/rest/stream?id=external-track&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
            )
            .await
        });
        hold.wait_entered().await;
        seam.wait_armed("lossless-wait").await;
        assert!(seam.fire_label("lossless-wait"));

        let reply = play_task.await.expect("play finished");
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        assert_eq!(reply.body.as_ref(), PREVIEW_BYTES);

        assert_eq!(
            w.state.placement_gate.last_answer(Target::MusicRoot),
            LastAnswer::Pass
        );
        assert_eq!(
            w.state.placement_gate.lease_epoch(Target::MusicRoot),
            epoch_before
        );
        assert_eq!(
            w.state.placement_gate.closed_total_now(Target::MusicRoot),
            Duration::ZERO
        );
        assert_eq!(w.checker.proof_asks_for(Target::MusicRoot), 0);
        assert_eq!(w.state.placement_gate.parked(Target::MusicRoot), 0);

        // The in-flight heart resumes and runs its second op on the exact same pass with 0 Stale errors.
        gated_fs::rename(&heart_pass, &staged, &placed).expect("second heart op succeeds on same pass");
        assert!(placed.is_file());

        // Releasing the slow play's stat answering Pass still leaves 0 parks and 0 proof asks.
        w.checker.set_pass(Target::MusicRoot);
        hold.release();
        let _ = w
            .state
            .placement_gate
            .check_now(&mut unlocked, Target::MusicRoot, &GateCancel::none())
            .await;
        assert_eq!(w.state.placement_gate.parked(Target::MusicRoot), 0);
        assert_eq!(w.checker.proof_asks_for(Target::MusicRoot), 0);
    }
}

#[tokio::test]
async fn outside_stream_emits_truthful_duration_headers_and_request_cancel_drops_cleanly() {
    let navidrome = ping_ok().await;
    let downloads = Arc::new(FakeStreams::default());
    downloads.answer_with(
        "soulseek",
        "track-dur",
        Box::new(|| {
            let chunk: std::io::Result<bytes::Bytes> = Ok(bytes::Bytes::from_static(&[1, 2, 3, 4]));
            Some(crate::services::i_download_service::DirectStreamInfo {
                audio_stream: Box::pin(futures::stream::iter([chunk])),
                content_type: "audio/mp4".to_string(),
                content_length: Some(4),
                quality: None,
                status_code: 200,
                content_range: None,
                video_id: Some("vid-dur".to_string()),
                itag: Some(140),
                seconds: Some(215),
            })
        }),
    );
    let library = Arc::new(FakeLibrary::with_external(
        "external-dur",
        "soulseek",
        "track-dur",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = downloads.clone();
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let response = get(
        &app,
        "/rest/stream?id=external-dur&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body.as_ref(), [1, 2, 3, 4]);
    assert_eq!(response.header("x-octo-duration-ms"), Some("215000"));
    assert_eq!(response.header("x-content-duration"), Some("215"));
    assert_eq!(response.header("x-octo-seconds"), Some("215"));

    // Only HTTP 200 full responses with positive length can seed PreviewCopies.
    let partial = crate::services::i_download_service::DirectStreamInfo {
        audio_stream: Box::pin(futures::stream::empty()),
        content_type: "audio/mp4".to_string(),
        content_length: Some(2),
        quality: None,
        status_code: 206,
        content_range: Some("bytes 0-1/4".to_string()),
        video_id: Some("vid-dur".to_string()),
        itag: Some(140),
        seconds: Some(215),
    };
    assert!(super::media::whole_preview_of(partial).is_none());

    let whole = crate::services::i_download_service::DirectStreamInfo {
        audio_stream: Box::pin(futures::stream::empty()),
        content_type: "audio/mp4".to_string(),
        content_length: Some(4),
        quality: None,
        status_code: 200,
        content_range: None,
        video_id: Some("vid-dur".to_string()),
        itag: Some(140),
        seconds: Some(215),
    };
    let seeded = super::media::whole_preview_of(whole).expect("200 whole stream seeds preview copy");
    assert_eq!(seeded.total, 4);
    assert_eq!(seeded.length.seconds, Some(215));
}

#[tokio::test]
#[allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; no gate guard held"
)]
async fn dropping_an_in_flight_stream_request_abandons_the_upstream_open() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use octo_core::models::download::DownloadInfo;
    use octo_core::settings::DownloadSource;
    use tokio::sync::Notify;

    use crate::services::i_download_service::{AudioStream, DirectStreamInfo, IDownloadService, StreamPlay};
    use crate::services::library::ReplacementHandoff;

    struct PendingOpen {
        started: Arc<Notify>,
        dropped: Arc<AtomicBool>,
    }

    #[async_trait]
    impl IDownloadService for PendingOpen {
        async fn download_song(&self, _: &str, _: &str, _: &CancellationToken) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn download_and_stream(
            &self,
            _: &str,
            _: &str,
            _: &CancellationToken,
        ) -> anyhow::Result<AudioStream> {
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
            _: Option<Arc<ReplacementHandoff>>,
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
            struct Guard(Arc<AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _guard = Guard(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    let navidrome = ping_ok().await;
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let library = Arc::new(FakeLibrary::with_external(
        "external-drop",
        "soulseek",
        "track-drop",
    ));
    let state = state_with(playback_settings(&navidrome.uri(), false, false), |inner| {
        inner.download_service = Arc::new(PendingOpen {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });
        inner.local_library = library.clone();
    });
    let app = app(&state);

    let in_flight = tokio::spawn(async move {
        get(
            &app,
            "/rest/stream?id=external-drop&f=json&u=alice&t=good&s=salt&v=1.16.1&c=test",
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("upstream open started");
    assert!(!dropped.load(Ordering::SeqCst));
    in_flight.abort();
    let _ = in_flight.await;
    assert!(
        dropped.load(Ordering::SeqCst),
        "dropping the HTTP request future must immediately drop the pending upstream open"
    );
}
