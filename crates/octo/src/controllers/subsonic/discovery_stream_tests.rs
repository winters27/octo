use axum::http::StatusCode;
use octo_core::models::domain::Song;
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use wiremock::matchers::{any, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::test_app::{NAVIDROME_OK, app, get, navidrome_json, settings};
use crate::app::{AppState, TestServices};
use crate::services::soulseek::soulseek_metadata_service::register_discovery_row;

fn stream_song(ref_value: &str, source: &str) -> (Song, SoulseekRouting) {
    let (artist, title) = if source == "SoundCloud" {
        ("Linguistics", "Free Speech")
    } else {
        ("Linguistics & Charlie P", "Linguistics")
    };
    (
        Song {
            artist: artist.into(),
            title: title.into(),
            duration: Some(195),
            ..Default::default()
        },
        SoulseekRouting {
            kind: RoutingKind::Song,
            stream_ref: Some(ref_value.into()),
            discovery_source: Some(source.into()),
            artist: Some(artist.into()),
            title: Some(title.into()),
            duration: Some(195),
            video_pick: SoulseekRouting::VIDEO_NAMED,
            ..Default::default()
        },
    )
}

async fn streaming_state(
    ref_value: &str,
    source: &str,
    audio: &'static [u8],
) -> (
    MockServer,
    String,
    octo_gate_ticket::Guarded<AppState>,
    crate::http::pipeline::App,
) {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(navidrome_json(NAVIDROME_OK))
        .mount(&navidrome)
        .await;
    let shim = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/stream"))
        .and(query_param("id", ref_value))
        .respond_with(ResponseTemplate::new(200).set_body_raw(audio, "audio/mp4"))
        .mount(&shim)
        .await;
    let state = AppState::for_tests_with(
        settings(&navidrome.uri()),
        TestServices {
            raw_settings: vec![("YouTube:ShimUrl".into(), shim.uri())],
            ..Default::default()
        },
    );
    let (song, routing) = stream_song(ref_value, source);
    let id = register_discovery_row(&state.external_id_registry, song, routing).id;
    let web = app(&state);
    (shim, id, state, web)
}

async fn shim_paths(shim: &MockServer) -> Vec<(String, Option<String>)> {
    let requests = shim.received_requests().await.unwrap_or_default();
    requests
        .iter()
        .map(|request| {
            (
                request.url.path().to_string(),
                request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key == "id")
                    .map(|(_, value)| value.into_owned()),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_soundcloud_row_streams_through_the_shim_without_a_youtube_search() {
    let (shim, id, _state, web) = streaming_state("sc:123", "SoundCloud", b"sc-audio").await;

    let response = get(
        &web,
        &format!("/rest/stream?id={id}&u=alice&t=good&s=salt&v=1.16.1&c=test"),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.body.as_ref(), b"sc-audio");
    let requests = shim_paths(&shim).await;
    assert!(
        requests
            .iter()
            .any(|(path, id)| path == "/stream" && id.as_deref() == Some("sc:123"))
    );
    assert!(
        requests
            .iter()
            .all(|(path, _)| path != "/search" && path != "/ytm/search")
    );
}

#[tokio::test]
async fn a_bandcamp_row_streams_through_the_shim() {
    let (shim, id, _state, web) = streaming_state("bc:t:abc", "Bandcamp", b"bc-audio").await;

    let response = get(
        &web,
        &format!("/rest/stream?id={id}&u=alice&t=good&s=salt&v=1.16.1&c=test"),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    assert_eq!(response.body.as_ref(), b"bc-audio");
    let requests = shim_paths(&shim).await;
    assert!(
        requests
            .iter()
            .any(|(path, id)| path == "/stream" && id.as_deref() == Some("bc:t:abc"))
    );
    assert!(
        requests
            .iter()
            .all(|(path, _)| path != "/search" && path != "/ytm/search")
    );
}

#[tokio::test]
async fn stream_versions_skips_stream_ref_rows_without_youtube_calls() {
    let (shim, id, _state, web) = streaming_state("sc:321", "SoundCloud", b"").await;

    let reply = get(
        &web,
        &format!("/rest/getStreamVersions?id={id}&u=alice&t=good&s=salt&v=1.16.1&c=test"),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let json = reply.json();
    assert_eq!(json["subsonic-response"]["status"], "failed", "{json}");
    assert_eq!(json["subsonic-response"]["error"]["code"], 70, "{json}");
    assert!(
        shim.received_requests().await.unwrap_or_default().is_empty(),
        "no YouTube lookup for a stream_ref row"
    );
}

#[tokio::test]
async fn pin_recheck_does_not_list_stream_ref_rows() {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(navidrome_json(NAVIDROME_OK))
        .mount(&navidrome)
        .await;
    let state = AppState::for_tests_with(settings(&navidrome.uri()), TestServices::default());
    let (song, routing) = stream_song("sc:999", "SoundCloud");
    let id = register_discovery_row(&state.external_id_registry, song, routing).id;

    let stale = state.external_id_registry.stale_pins();

    assert!(!stale.contains(&id), "{stale:?}");
}
