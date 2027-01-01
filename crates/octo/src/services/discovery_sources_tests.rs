use std::time::Duration;

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn client(server: &MockServer, timeout: Duration) -> DiscoverySourcesClient {
    DiscoverySourcesClient::with_shim_url_and_timeout(Some(&server.uri()), timeout)
}

#[tokio::test]
async fn soundcloud_search_maps_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("q", "KMAC White Rhino"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:133642975","title":"White Rhino (Higher)","artists":["KMAC (G4B)"],
                 "album":null,"durationSeconds":151,"url":"https://soundcloud.com/x/y","artworkUrl":null},
                {"mediaRef":"sc:4","title":"No duration","artists":["X"],"durationSeconds":null}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_soundcloud("KMAC White Rhino", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows,
        vec![
            DiscoveryRow {
                source: SOUNDCLOUD_LABEL,
                media_ref: "sc:133642975".into(),
                album_ref: None,
                title: "White Rhino (Higher)".into(),
                artists: vec!["KMAC (G4B)".into()],
                album: None,
                duration_seconds: Some(151),
                track_number: None,
            },
            DiscoveryRow {
                source: SOUNDCLOUD_LABEL,
                media_ref: "sc:4".into(),
                album_ref: None,
                title: "No duration".into(),
                artists: vec!["X".into()],
                album: None,
                duration_seconds: None,
                track_number: None,
            },
        ]
    );
}

#[tokio::test]
async fn bandcamp_search_maps_rows_with_album_ref() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Linguistics",
                 "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                 "durationSeconds":193,"url":"https://linguistics.bandcamp.com/track/linguistics-2"}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_bandcamp("Linguistics Free Speech", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows,
        vec![DiscoveryRow {
            source: BANDCAMP_LABEL,
            media_ref: "bc:t:abc".into(),
            album_ref: Some("bc:a:def".into()),
            title: "Linguistics".into(),
            artists: vec!["Linguistics & Charlie P".into()],
            album: Some("Free Speech EP".into()),
            duration_seconds: Some(193),
            track_number: None,
        }]
    );
}

#[tokio::test]
async fn bandcamp_album_maps_ordered_tracks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/album"))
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
                   "durationSeconds":208,"trackNumber":2}
                ]}"#,
        ))
        .mount(&server)
        .await;

    let album = client(&server, Duration::from_secs(2))
        .bandcamp_album("bc:a:def")
        .await
        .expect("no transport error")
        .expect("an album");

    assert_eq!(album.title, "Free Speech EP");
    assert_eq!(album.artist, "Linguistics & Charlie P");
    assert_eq!(
        album.cover_art_url.as_deref(),
        Some("https://f4.bcbits.com/img/3718120825_10.jpg")
    );
    assert_eq!(
        album
            .tracks
            .iter()
            .map(|t| {
                (
                    t.media_ref.as_str(),
                    t.title.as_str(),
                    t.duration_seconds,
                    t.track_number,
                )
            })
            .collect::<Vec<_>>(),
        vec![
            ("bc:t:abc", "Linguistics", Some(193), Some(1)),
            ("bc:t:second", "In-sight", Some(208), Some(2)),
        ]
    );
    assert!(album.tracks.iter().all(|t| t.source == BANDCAMP_LABEL));
}

#[tokio::test]
async fn rows_with_malformed_refs_are_dropped_and_bad_album_refs_are_ignored() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "bad"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"not-a-ref","title":"Bad ref","artists":["X"]},
                {"mediaRef":"sc:123","title":"Wrong source","artists":["X"]},
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def",
                 "title":"Good","artists":["X"],"album":"Album","durationSeconds":100},
                {"mediaRef":"bc:t:xyz","albumRef":"bad-album",
                 "title":"Bad album ref","artists":["X"]}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_bandcamp("bad", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows.iter()
            .map(|row| (row.media_ref.as_str(), row.album_ref.as_deref()))
            .collect::<Vec<_>>(),
        vec![("bc:t:abc", Some("bc:a:def")), ("bc:t:xyz", None),]
    );
}

#[test]
fn media_file_tokens_are_short_safe_and_reversible_for_youtube_ids() {
    assert_eq!(media_file_token("dQw4w9WgXcQ"), "dQw4w9WgXcQ");
    let long = format!("bc:t:{}", "A".repeat(1000));
    let token = media_file_token(&long);
    assert!(token.len() < 32, "{token}");
    assert!(token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    assert_eq!(token, media_file_token(&long));
    assert_ne!(token, media_file_token(&format!("bc:t:{}", "B".repeat(1000))));
    assert!(is_extra_album_ref("bc:a:def"));
    assert!(!is_extra_album_ref("bc:t:def"));
    assert!(
        is_extra_media_ref(&long),
        "a long valid Bandcamp ref is still playable"
    );
}

#[tokio::test]
async fn busy_failed_malformed_and_missing_answers_return_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("q", "busy"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "bad"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"bc_failed"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/album"))
        .and(query_param("ref", "bc:a:bad"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;

    let c = client(&server, Duration::from_secs(2));
    assert_eq!(c.search_soundcloud("busy", 5).await.expect("ok"), None);
    assert_eq!(c.search_bandcamp("bad", 5).await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:bad").await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:missing").await.expect("ok"), None);
}

#[tokio::test]
async fn a_slow_source_times_out_to_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_string(r#"{"tracks":[]}"#),
        )
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_millis(40))
        .search_soundcloud("slow", 5)
        .await
        .expect("no propagated error");

    assert_eq!(rows, None);
}

#[tokio::test]
async fn no_shim_url_answers_none() {
    let c = DiscoverySourcesClient::with_shim_url(None);
    assert_eq!(c.search_soundcloud("x", 5).await.expect("ok"), None);
    assert_eq!(c.search_bandcamp("x", 5).await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:x").await.expect("ok"), None);
}
