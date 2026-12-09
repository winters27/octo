//! Wanted's MusicBrainz questions against a fake MusicBrainz.

use std::time::Duration;

use octo_core::common::octo_user_agent;
use serde_json::json;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::fingerprint::music_brainz_client::tests::quick;

const OLD: &str = "11111111-1111-1111-1111-111111111111";
const NEW: &str = "22222222-2222-2222-2222-222222222222";
const RG: &str = "33333333-3333-3333-3333-333333333333";

fn group(n: usize) -> serde_json::Value {
    json!({
        "id": format!("{n:08}-0000-0000-0000-000000000000"),
        "title": format!("Record {n}"),
        "first-release-date": "2026-12",
        "primary-type": "Album",
        "secondary-types": if n == 0 { json!(["Live"]) } else { json!([]) },
        "artist-credit": [{"name": "Beyonce", "joinphrase": "", "artist": {"id": NEW}}]
    })
}

#[tokio::test]
async fn a_merged_artist_answers_under_its_new_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/artist/{OLD}")))
        .respond_with(ResponseTemplate::new(301).insert_header(
            "Location",
            format!("{}/ws/2/artist/{NEW}?fmt=json", server.uri()).as_str(),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/artist/{NEW}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": NEW, "name": "Beyoncé"})))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    assert_eq!(
        client.wanted_artist_now(OLD, Lane::Foreground).await,
        MbAnswer::Found(ArtistNow {
            mbid: NEW.into(),
            name: "Beyoncé".into()
        })
    );
}

#[tokio::test]
async fn a_browse_reads_every_page_and_keeps_secondary_types() {
    let server = MockServer::start().await;
    let first: Vec<_> = (0..100).map(group).collect();
    Mock::given(method("GET"))
        .and(path("/ws/2/release-group"))
        .and(query_param("offset", "0"))
        .and(query_param("type", "album|ep"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "release-group-count": 101, "release-group-offset": 0, "release-groups": first
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release-group"))
        .and(query_param("offset", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "release-group-count": 101, "release-group-offset": 100, "release-groups": [group(100)]
        })))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    let MbAnswer::Found(groups) = client.wanted_release_groups(NEW, Lane::Foreground).await else {
        panic!("the browse answered");
    };
    assert_eq!(groups.len(), 101, "both pages read");
    assert_eq!(groups[0].secondary_types, vec!["Live".to_string()]);
    assert_eq!(groups[0].first_artist, NEW);
    assert_eq!(groups[0].date, "2026-12");
}

#[tokio::test]
async fn busy_and_gone_are_told_apart() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/release-group/{RG}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/release-group/{NEW}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    assert_eq!(
        client.wanted_release_group(RG, Lane::Foreground).await,
        MbAnswer::Busy
    );
    assert_eq!(
        client.wanted_release_group(NEW, Lane::Foreground).await,
        MbAnswer::NotKnown
    );
}

#[tokio::test]
async fn a_busy_second_page_makes_the_whole_browse_busy() {
    let server = MockServer::start().await;
    let first: Vec<_> = (0..100).map(group).collect();
    Mock::given(method("GET"))
        .and(path("/ws/2/release-group"))
        .and(query_param("offset", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "release-group-count": 150, "release-groups": first
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release-group"))
        .and(query_param("offset", "100"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    assert_eq!(
        client.wanted_release_groups(NEW, Lane::Foreground).await,
        MbAnswer::Busy
    );
}

#[tokio::test]
async fn the_picker_search_carries_octos_user_agent_and_the_typed_name_only() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ws/2/artist/"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"artists": [
            {"id": NEW, "name": "Beyoncé", "disambiguation": "US R&B singer", "country": "US", "type": "Person"},
            {"id": "not-an-id", "name": "Someone"}
        ]})))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    let MbAnswer::Found(choices) = client.wanted_find_artists("Beyonce").await else {
        panic!("the search answered");
    };
    assert_eq!(choices.len(), 1, "an entry without a MusicBrainz id is left out");
    assert_eq!(choices[0].disambiguation, "US R&B singer");
    let asked = server.received_requests().await.unwrap_or_default();
    assert_eq!(
        asked[0].headers.get("user-agent").and_then(|v| v.to_str().ok()),
        Some(octo_user_agent::value())
    );
    let query = asked[0].url.query().unwrap_or("");
    assert!(query.contains("Beyonce"), "the typed name is asked");
    assert!(!query.contains("u="), "no sign-in rides along");
}

#[tokio::test]
async fn a_groups_track_counts_come_from_its_releases_media_and_are_kept() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release"))
        .and(query_param("release-group", RG))
        .and(query_param("inc", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"releases": [
            {"id": "a", "media": [{"track-count": 10}, {"track-count": 6}]},
            {"id": "b", "media": [{"track-count": 16}]},
            {"id": "c", "media": [{"track-count": 12}]},
            {"id": "d", "media": []}
        ]})))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    assert_eq!(
        client.wanted_group_track_counts(RG, Lane::Foreground).await,
        MbAnswer::Found(vec![12, 16]),
        "two discs add up; one count per size; a release with no media says nothing"
    );
    assert_eq!(
        client.wanted_group_track_counts(RG, Lane::Foreground).await,
        MbAnswer::Found(vec![12, 16])
    );
    let asked = server.received_requests().await.unwrap_or_default();
    assert_eq!(asked.len(), 1, "the second answer comes from the cache");
}

#[tokio::test]
async fn no_count_is_not_kept_and_busy_stays_busy() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release"))
        .and(query_param("release-group", RG))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"releases": []})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release"))
        .and(query_param("release-group", NEW))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = quick(&server, Duration::from_secs(5));
    assert_eq!(
        client.wanted_group_track_counts(RG, Lane::Foreground).await,
        MbAnswer::Found(Vec::new())
    );
    assert_eq!(
        client.wanted_group_track_counts(RG, Lane::Foreground).await,
        MbAnswer::Found(Vec::new())
    );
    let empty_asks = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.query().unwrap_or("").contains(RG))
        .count();
    assert_eq!(empty_asks, 2, "an empty answer is asked again");
    assert_eq!(
        client.wanted_group_track_counts(NEW, Lane::Foreground).await,
        MbAnswer::Busy
    );
}
