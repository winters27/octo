//! search3 when Deezer goes quiet mid-search: the outside artists and albums come from Apple's
//! catalog after a short head start instead of an empty list after the full wait.

use std::time::Duration;

use axum::http::StatusCode;
use octo_core::metadata::apple_as_deezer::code_apple_id;
use serde_json::Value;
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::test_app::*;
use crate::app::{AppState, TestServices};
use crate::services::metadata::race_rig::{EMPTY_LIST, HANS_ZIMMER, SOUNDTRACK, ok, recorded};

const AUTH: &str = "u=alice&t=good&s=salt&v=1.16.1&c=test";

/// A library with nothing in it: it answers a search with no rows and a ping with OK.
#[derive(Clone)]
struct EmptyLibrary;

impl Respond for EmptyLibrary {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path();
        if path.ends_with("/rest/search3") {
            return ok(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","searchResult3":{}}}"#,
            );
        }
        if path.ends_with("/rest/ping") {
            return ok(NAVIDROME_OK);
        }
        ResponseTemplate::new(404)
    }
}

fn state_over(
    library: &MockServer,
    deezer: &MockServer,
    apple: &MockServer,
) -> octo_gate_ticket::Guarded<AppState> {
    let refused = "http://127.0.0.1:0".to_string();
    AppState::for_tests_with(
        settings(&library.uri()),
        TestServices {
            deezer_base_url: Some(deezer.uri()),
            apple_catalog_base_url: Some(apple.uri()),
            raw_settings: vec![
                ("YouTube:ShimUrl".into(), refused.clone()),
                ("Soulseek:BaseUrl".into(), refused),
            ],
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn search3_lists_apples_artists_and_albums_when_deezer_goes_quiet() {
    let library = MockServer::start().await;
    Mock::given(any())
        .respond_with(EmptyLibrary)
        .mount(&library)
        .await;
    // Deezer takes the connection and says nothing for far longer than a request's time.
    let deezer = MockServer::start().await;
    for at in ["/search/artist", "/search/album"] {
        Mock::given(path(at))
            .respond_with(ok(EMPTY_LIST).set_delay(Duration::from_secs(60)))
            .mount(&deezer)
            .await;
    }
    let apple = MockServer::start().await;
    Mock::given(path("/search"))
        .and(query_param("entity", "musicArtist"))
        .respond_with(ok(recorded("search-artist-hans-zimmer-in.json")))
        .mount(&apple)
        .await;
    Mock::given(path("/search"))
        .and(query_param("entity", "album"))
        .respond_with(ok(recorded("search-album-interstellar-in.json")))
        .mount(&apple)
        .await;
    let state = state_over(&library, &deezer, &apple);

    let reply = get(
        &app(&state),
        &format!(
            "/rest/search3.view?{AUTH}&f=json&query=hans%20zimmer&artistCount=20&albumCount=20&songCount=0"
        ),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    // Apple answered after Deezer was asked, while Deezer's requests were still on their way:
    // not after their time was up.
    let asked: Vec<String> = deezer
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert!(
        asked.iter().any(|at| at == "/search/artist") && asked.iter().any(|at| at == "/search/album"),
        "Deezer was asked first: {asked:?}"
    );
    assert!(
        state.deezer_client.sent_board_len() > 0,
        "Deezer's requests are still on their way"
    );
    let body: Value = reply.json();
    let result = &body["subsonic-response"]["searchResult3"];
    let artists = result["artist"].as_array().expect("outside artists are listed");
    let hans = artists
        .iter()
        .find(|artist| artist["name"] == "Hans Zimmer")
        .expect("Apple's Hans Zimmer");
    let albums = result["album"].as_array().expect("outside albums are listed");
    assert!(
        albums.iter().any(|album| album["name"] == SOUNDTRACK),
        "Apple's soundtrack is listed: {albums:?}"
    );
    // The artist's choice is settled nowhere: the name stays open for Deezer's own artist.
    let id = hans["id"].as_str().expect("an id");
    let settled = state
        .external_id_registry
        .lookup(id)
        .expect("registered")
        .snapshot()
        .external_artist_id;
    assert_eq!(
        settled,
        None,
        "an Apple artist ({}) is not settled in a blip",
        code_apple_id(HANS_ZIMMER)
    );
}
