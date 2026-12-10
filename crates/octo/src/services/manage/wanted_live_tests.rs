//! Wanted on the server: ListenBrainz against a fake address, download ends, and the worker's wiring.

use octo_core::common::octo_user_agent;
use octo_core::settings::AppSettings;
use octo_subsonic::subsonic_request_parser::Parameters;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::release_worker::WORKER_NAME;
use super::wanted::EndWant;
use super::wanted_live::*;
use crate::app::AppState;
use crate::services::common::acquisition_tracker::WantOutcome;

#[tokio::test]
async fn fresh_releases_are_read_from_a_fake_listenbrainz_with_octos_user_agent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/explore/fresh-releases/"))
        .and(query_param("future", "true"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"payload": {"releases": [
                {
                    "artist_credit_name": "Beyoncé",
                    "artist_mbids": ["22222222-2222-2222-2222-222222222222"],
                    "release_date": "2026-12-20",
                    "release_group_mbid": "88888888-8888-8888-8888-888888888888",
                    "release_group_primary_type": "Album",
                    "release_group_secondary_type": "Live",
                    "release_name": "Fresh"
                },
                {"release_name": "No ids"}
            ]}})),
        )
        .mount(&server)
        .await;
    let client = super::wanted_live::fresh_client();
    let url = format!(
        "{}/1/explore/fresh-releases/?days=30&future=true&sort=release_date",
        server.uri()
    );
    let fresh = fetch_fresh(&client, &url).await.expect("answered");
    assert_eq!(fresh.len(), 1, "a release without ids is left out");
    assert_eq!(fresh[0].secondary_type.as_deref(), Some("Live"));
    assert_eq!(fresh[0].date, "2026-12-20");
    let asked = server.received_requests().await.unwrap_or_default();
    assert_eq!(
        asked[0].headers.get("user-agent").and_then(|v| v.to_str().ok()),
        Some(octo_user_agent::value())
    );
    assert!(FRESH_URL.starts_with("https://api.listenbrainz.org/"));
}

#[tokio::test]
async fn a_listenbrainz_error_is_could_not_ask_not_nothing_new() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = reqwest::Client::new();
    assert!(
        fetch_fresh(&client, &format!("{}/1/explore/fresh-releases/", server.uri()))
            .await
            .is_none()
    );
}

#[test]
fn each_persons_download_outcome_is_kept() {
    assert_eq!(
        want_of(&WantOutcome::Failed("No copy.".into())),
        EndWant::Failed("No copy.".into())
    );
    assert_eq!(want_of(&WantOutcome::Later("Waiting.".into())), EndWant::Open);
    assert_eq!(want_of(&WantOutcome::Left), EndWant::Left);
    assert_eq!(
        want_of(&WantOutcome::Landed {
            path: None,
            library_id: None
        }),
        EndWant::Landed
    );
}

#[tokio::test]
async fn the_server_wires_the_release_worker() {
    let state = AppState::for_tests(AppSettings::default());
    assert!(
        !state.workers.status().iter().any(|w| w.name == WORKER_NAME),
        "the test builder wires nothing"
    );
    wire(&state, true);
    assert!(state.workers.status().iter().any(|w| w.name == WORKER_NAME));
}

#[tokio::test]
async fn only_a_call_carrying_a_secret_can_ask_as_its_person() {
    let state = AppState::for_tests(AppSettings::default());
    let signed = |user: &str, pairs: &[(&str, &str)]| {
        let call: Parameters = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        RelaySearch::of_call(user, state.subsonic_proxy.for_client(None), &call).is_some()
    };
    assert!(
        !signed(
            "sam",
            &[
                ("u", "sam"),
                ("s", "salt"),
                ("v", "1.16.1"),
                ("c", "forged"),
                ("f", "json")
            ]
        ),
        "a bare user name with a salt, version and client asks nothing"
    );
    assert!(
        !signed("sam", &[("u", "sam"), ("t", "")]),
        "an empty token is no secret"
    );
    for secret in ["t", "p", "apiKey", "jwt"] {
        assert!(
            signed("sam", &[("u", "sam"), (secret, "x")]),
            "{secret} signs the call in"
        );
    }
    assert!(!signed(" ", &[("t", "x")]), "a call nobody made asks nothing");
}

#[test]
fn here_looks_only_in_the_libraries_the_person_can_see() {
    use crate::services::own_library::schema::test_db;
    let conn = test_db::conn();
    let shared = test_db::add_library(&conn);
    let theirs = test_db::add_library(&conn);
    let ak = test_db::add_album(&conn, theirs, "al-1");
    conn.execute(
        "UPDATE album SET name = 'Renaissance', album_artist = 'Beyonce', max_year = 2026,
             mbz_release_group_id = '33333333-3333-3333-3333-333333333333' WHERE ak = ?1",
        [ak],
    )
    .expect("the album's facts");
    let rg = "33333333-3333-3333-3333-333333333333";
    let here = |filter: LibFilter| {
        album_in_libraries(&conn, &filter, rg, "Beyonce", "Renaissance", 2026).expect("reads")
    };
    assert!(here(LibFilter::default()), "every library");
    assert!(
        !here(LibFilter {
            only: Some(vec![shared]),
            not: Vec::new()
        }),
        "granted only the shared library"
    );
    assert!(here(LibFilter {
        only: Some(vec![shared, theirs]),
        not: Vec::new()
    }));
    assert!(
        !here(LibFilter {
            only: None,
            not: vec![theirs]
        }),
        "another member's own library"
    );
    assert!(
        !here(LibFilter {
            only: Some(Vec::new()),
            not: Vec::new()
        }),
        "no grants, nothing is here"
    );
    assert!(
        album_in_libraries(
            &conn,
            &LibFilter {
                only: Some(vec![theirs]),
                not: Vec::new()
            },
            "",
            "BEYONCE",
            "renaissance",
            0
        )
        .expect("reads"),
        "by artist and title without a release-group id"
    );
}
