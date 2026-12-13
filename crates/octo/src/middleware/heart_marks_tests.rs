use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::any;
use chrono::TimeZone;
use http_body_util::BodyExt;
use octo_core::settings::AppSettings;
use tower::ServiceExt;

use super::*;
use axum::http::StatusCode;

fn marks() -> Vec<(String, DateTime<Utc>)> {
    vec![(
        "ext-a".to_string(),
        Utc.with_ymd_and_hms(2026, 10, 14, 22, 0, 0).unwrap(),
    )]
}

#[test]
fn a_marked_song_anywhere_in_a_json_answer_reads_as_a_favorite() {
    let body = br#"{"subsonic-response":{"status":"ok","album":{"id":"al-1","song":[{"id":"ext-a","title":"A"},{"id":"nd-b","title":"B"}]}}}"#;

    let marked = mark(body, &marks(), None).expect("changed");
    let value: Value = serde_json::from_slice(&marked).expect("JSON");
    let songs = &value["subsonic-response"]["album"]["song"];
    assert_eq!(songs[0]["starred"], "2026-10-14T22:00:00.000Z");
    assert!(songs[1].get("starred").is_none());
    assert!(value["subsonic-response"]["album"].get("starred").is_none());
}

#[test]
fn a_single_song_and_xml_answers_are_marked_too() {
    let json = br#"{"subsonic-response":{"status":"ok","song":{"id":"ext-a","title":"A"}}}"#;
    let marked: Value = serde_json::from_slice(&mark(json, &marks(), None).expect("changed")).expect("JSON");
    assert_eq!(
        marked["subsonic-response"]["song"]["starred"],
        "2026-10-14T22:00:00.000Z"
    );

    let xml = br#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok"><searchResult3><song id="ext-a" title="A"></song><song id="nd-b" title="B"></song></searchResult3></subsonic-response>"#;
    let marked = String::from_utf8(mark(xml, &marks(), None).expect("changed")).expect("UTF-8");
    assert!(
        marked.contains(r#"id="ext-a" title="A" starred="2026-10-14T22:00:00.000Z""#),
        "{marked}"
    );
    assert_eq!(marked.matches("starred=").count(), 1, "{marked}");
}

#[test]
fn a_song_that_says_when_it_was_starred_keeps_it_and_nothing_else_changes() {
    let starred =
        br#"{"subsonic-response":{"status":"ok","song":{"id":"ext-a","starred":"2020-01-01T00:00:00Z"}}}"#;
    assert!(mark(starred, &marks(), None).is_none());
    let folder =
        br#"{"subsonic-response":{"status":"ok","directory":{"child":[{"id":"ext-a","isDir":true}]}}}"#;
    assert!(mark(folder, &marks(), None).is_none());
    let failed = br#"{"subsonic-response":{"status":"failed","song":{"id":"ext-a"}}}"#;
    assert!(mark(failed, &marks(), None).is_none());
    assert!(mark(b"not an answer", &marks(), None).is_none());
}

/// The body's length as the handler read it, up to 70 MB.
async fn read_length(request: Request) -> String {
    match axum::body::to_bytes(request.into_body(), 70 * 1024 * 1024).await {
        Ok(bytes) => bytes.len().to_string(),
        Err(_) => "unread".to_string(),
    }
}

/// With a heart's mark waiting, a 40 MB import reaches its handler whole.
#[tokio::test]
async fn a_large_import_reaches_its_handler_while_a_mark_waits() {
    let state = AppState::for_tests(AppSettings::default());
    state.star_on_arrival.remember_landed("ext-a", "nd-a", "alex");
    assert!(state.star_on_arrival.marks_anyone());
    let app = Router::new()
        .route("/rest/importFile", any(read_length))
        .route("/rest/importFile.view", any(read_length))
        .route("/rest/importText", any(read_length))
        .layer(from_fn_with_state(state.clone(), heart_marks))
        .with_state(state.clone());
    let size = 40 * 1024 * 1024;
    for path in ["/rest/importFile", "/rest/importFile.view", "/rest/importText"] {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{path}?u=alex&p=pw&v=1.16.1&c=test"))
            .header("Content-Type", "multipart/form-data; boundary=b")
            .body(Body::from(vec![b'x'; size]))
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("infallible");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let read = response.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(read.as_ref(), size.to_string().as_bytes(), "{path}");
    }
}

fn likes() -> LikedIndex {
    let rows = [r#"{"id":"nd-angel","title":"Angel","artist":"Massive Attack","duration":379,"starred":"2024-03-01T10:00:00Z"}"#]
        .map(|row| octo_core::json::dom::Node::parse(row).expect("a row"));
    LikedIndex::new(&rows)
}

#[test]
fn an_online_row_of_a_song_they_like_shows_its_heart_and_a_library_row_is_left_alone() {
    let body = br#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[
        {"id":"ext-1","isDir":false,"title":"Angel","artist":"Massive Attack","duration":380,"isExternal":true},
        {"id":"ext-2","isDir":false,"title":"Angel","artist":"Massive Attack","duration":380,"isExternal":false},
        {"id":"ext-3","isDir":false,"title":"Teardrop","artist":"Massive Attack","duration":331,"isExternal":true}],
        "album":[{"id":"ext-al","isDir":true,"title":"Angel","artist":"Massive Attack","isExternal":true}]}}}"#;
    let marked = mark(body, &[], Some(&likes())).expect("changed");
    let value: Value = serde_json::from_slice(&marked).expect("JSON");
    let found = &value["subsonic-response"]["searchResult3"];
    assert_eq!(found["song"][0]["starred"], "2024-03-01T10:00:00Z");
    assert!(found["song"][1].get("starred").is_none());
    assert!(found["song"][2].get("starred").is_none());
    assert!(found["album"][0].get("starred").is_none());

    let xml = br#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok"><searchResult3><song id="ext-1" isDir="false" title="Angel" artist="Massive Attack" duration="380" isExternal="true"></song></searchResult3></subsonic-response>"#;
    let marked = String::from_utf8(mark(xml, &[], Some(&likes())).expect("changed")).expect("UTF-8");
    assert!(marked.contains(r#"starred="2024-03-01T10:00:00Z""#), "{marked}");
}
