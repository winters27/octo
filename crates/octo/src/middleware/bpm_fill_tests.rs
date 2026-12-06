//! The measured tempo on library song rows: what is filled and what is left in each answer
//! shape, the validators dropped while any tempo is known, conditional requests that never get
//! a "not modified" over a body without the tempo, and the same through the whole pipeline with
//! Family on and off.

use std::cell::Cell;
use std::net::SocketAddr;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::middleware::from_fn_with_state;
use axum::routing::any;
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, FamilySettings, SubsonicSettings};
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{header_exists, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::app::TestServices;
use crate::http::pipeline::{App, build_with};

const PLAY_QUEUE: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","playQueue":{"current":"nd-1","entry":[{"id":"nd-1","title":"A","isDir":false},{"id":"nd-2","title":"B","bpm":97},{"id":"ext-x","title":"X","isExternal":true},{"id":"nd-1","title":"A again","bpm":0},{"id":"nd-9","title":"N"}]}}}"#;
const DIRECTORY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"><directory id="d-1" name="A"><child id="nd-1" isDir="true" title="Folder"/><child id="nd-1" isDir="false" title="A"/><child id="nd-2" isDir="false" title="B" bpm="97"/><child id="nd-2" isDir="false" title="B again" bpm="0"/><child id="ext-x" isDir="false" title="X" isExternal="true"/></directory></subsonic-response>"#;
const XML_DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;
const JSONP_SONG: &str = r#"cb({"subsonic-response":{"status":"ok","song":{"id":"nd-1","title":"A"}}});"#;
const NATIVE_TRACKS: &str = r#"[{"id":"1","mediaFileId":"nd-1","title":"A"},{"id":"2","mediaFileId":"nd-9","title":"N"},{"id":"3","mediaFileId":"nd-2","bpm":97}]"#;
const UNKNOWN_SONG: &str =
    r#"{"subsonic-response":{"status":"ok","randomSongs":{"song":[{"id":"nd-9","title":"N"}]}}}"#;
const SAVED_AT: &str = "Sun, 15 Nov 2026 10:00:00 GMT";

fn trusted(bpm: f64) -> Value {
    json!({
        "version": 1, "revision": 2, "durationMs": 200_000, "head": {}, "tail": {},
        "tempo": { "bpm": bpm, "trusted": true, "beatMs": 500.0 }
    })
}

/// `nd-1` at 127.98 (128), `nd-2` at 120 and `ext-x` at 90, as their saved profiles say.
fn seed(state: &AppState) {
    let store = state.sonic_worker.transitions();
    store.set_current_version(1);
    for (key, bpm) in [("nd-1", 127.98), ("nd-2", 120.0), ("ext-x", 90.0)] {
        assert!(store.put(key, "1:1", None, &trusted(bpm)));
    }
    assert!(store.has_bpm());
}

fn known() -> HashMap<String, u16> {
    HashMap::from([
        ("nd-1".to_string(), 128),
        ("nd-2".to_string(), 120),
        ("ext-x".to_string(), 90),
    ])
}

fn filled(body: &str, native: bool) -> Option<String> {
    fill(body.as_bytes(), native, |ids| {
        let known = known();
        ids.iter()
            .filter_map(|id| known.get(*id).map(|bpm| (id.to_string(), *bpm)))
            .collect()
    })
    .map(|bytes| String::from_utf8(bytes).expect("UTF-8"))
}

/// The tempo of each row of a play queue answer, None where it has none.
fn queue_bpms(answer: &Value) -> Vec<Option<i64>> {
    answer["subsonic-response"]["playQueue"]["entry"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row.get("bpm").and_then(Value::as_i64))
        .collect()
}

// ---- the fill ---------------------------------------------------------------------------------

#[test]
fn library_rows_without_a_tempo_get_it_as_a_whole_number() {
    let out = filled(PLAY_QUEUE, false).expect("changed");
    let answer: Value = serde_json::from_str(&out).expect("JSON");
    assert_eq!(queue_bpms(&answer), [Some(128), Some(97), None, Some(128), None]);
    assert!(out.contains(r#""bpm":128"#), "{out}");
    assert!(!out.contains("128.0"), "{out}");
}

#[test]
fn failed_answers_folders_outside_rows_and_rows_that_say_their_tempo_are_left() {
    let failed = r#"{"subsonic-response":{"status":"failed","song":{"id":"nd-1"}}}"#;
    assert_eq!(filled(failed, false), None);
    let folder =
        r#"{"subsonic-response":{"status":"ok","directory":{"child":[{"id":"nd-1","isDir":true}]}}}"#;
    assert_eq!(filled(folder, false), None);
    let tagged = r#"{"subsonic-response":{"status":"ok","song":{"id":"nd-1","bpm":97}}}"#;
    assert_eq!(filled(tagged, false), None);
    let outside = r#"{"subsonic-response":{"status":"ok","song":{"id":"ext-x","isExternal":true}}}"#;
    assert_eq!(filled(outside, false), None);
    let album = r#"{"subsonic-response":{"status":"ok","album":{"id":"nd-1","name":"A"}}}"#;
    assert_eq!(filled(album, false), None);
}

#[test]
fn an_answer_naming_no_known_song_is_never_parsed() {
    let before = PARSED.with(Cell::get);
    let unknown = r#"{"subsonic-response":{"status":"ok","song":{"id":"nd-9","title":"N"}}}"#;
    let mut asked: Vec<String> = Vec::new();
    let out = fill(unknown.as_bytes(), false, |ids| {
        asked = ids.iter().map(|id| id.to_string()).collect();
        HashMap::new()
    });
    assert_eq!(out, None);
    assert_eq!(asked, ["nd-9"]);
    assert_eq!(PARSED.with(Cell::get), before);
    // An answer with no song id asks nothing.
    let mut looked = false;
    let out = fill(br#"{"subsonic-response":{"status":"ok"}}"#, false, |_| {
        looked = true;
        HashMap::new()
    });
    assert_eq!(out, None);
    assert!(!looked);
    assert_eq!(PARSED.with(Cell::get), before);
    // A hit is parsed.
    assert!(
        filled(
            r#"{"subsonic-response":{"status":"ok","song":{"id":"nd-1"}}}"#,
            false
        )
        .is_some()
    );
    assert_eq!(PARSED.with(Cell::get), before + 1);
}

#[test]
fn the_byte_pass_finds_song_ids_in_json_xml_and_native_rows() {
    let json = r#"{"song":{"id" : "nd-1","albumId":"al-1","title":"say \"id\": \"nd-7\""}}"#;
    assert_eq!(song_ids(json), ["nd-1"]);
    let xml = r#"<song id="nd-2" albumId="al-2" parent="p"/><child  id="nd-3"/>"#;
    assert_eq!(song_ids(xml), ["nd-2", "nd-3"]);
    let native = r#"[{"id":"1","mediaFileId":"nd-4"}]"#;
    assert_eq!(song_ids(native), ["1", "nd-4"]);
}

#[test]
fn xml_song_rows_get_the_tempo_and_folders_do_not() {
    let out = filled(DIRECTORY, false).expect("changed");
    let rest = out.strip_prefix(XML_DECLARATION).expect("the declaration kept");
    let root = XElement::parse(rest).expect("XML");
    let directory = root.elements().next().expect("the directory");
    let bpms: Vec<Option<&str>> = directory.elements().map(|child| child.attribute("bpm")).collect();
    assert_eq!(bpms, [None, Some("128"), Some("97"), Some("120"), None]);
}

#[test]
fn jsonp_is_filled_inside_its_callback() {
    let out = filled(JSONP_SONG, false).expect("changed");
    let inner = out
        .strip_prefix("cb(")
        .and_then(|rest| rest.strip_suffix(");"))
        .expect("the callback kept");
    let answer: Value = serde_json::from_str(inner).expect("JSON");
    assert_eq!(answer["subsonic-response"]["song"]["bpm"], 128);
}

#[test]
fn native_rows_get_the_tempo_by_their_song_id() {
    let rows: Value = serde_json::from_str(&filled(NATIVE_TRACKS, true).expect("changed")).expect("JSON");
    assert_eq!(rows[0]["bpm"], 128);
    assert!(rows[1].get("bpm").is_none());
    assert_eq!(rows[2]["bpm"], 97);
    let song = r#"{"id":"nd-2","title":"B","bpm":0}"#;
    let row: Value = serde_json::from_str(&filled(song, true).expect("changed")).expect("JSON");
    assert_eq!(row["bpm"], 120);
}

#[test]
fn native_numbers_keep_the_text_navidrome_wrote() {
    let song = r#"{"id":"nd-1","rgTrackGain":-7.50,"duration":231.0,"size":1e3,"bpm":0.0}"#;
    let out = filled(song, true).expect("changed");
    for kept in ["-7.50", "231.0", "1e3"] {
        assert!(out.contains(kept), "{kept} in {out}");
    }
    let row = Node::parse(&out).expect("JSON");
    assert_eq!(row.get("bpm"), Some(&Node::Number("128".into())));
}

// ---- the layer --------------------------------------------------------------------------------

fn answer(content_type: &'static str, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(ETAG, HeaderValue::from_static("\"v1\""));
    headers.insert(LAST_MODIFIED, HeaderValue::from_static(SAVED_AT));
    response
}

/// The layer over a few handlers; the play queue says whether it was asked conditionally.
fn layered(state: &AppState) -> Router {
    Router::new()
        .route(
            "/rest/getPlayQueue",
            any(|request: Request| async move {
                let conditional = request.headers().contains_key(IF_NONE_MATCH)
                    || request.headers().contains_key(IF_MODIFIED_SINCE);
                let mut response = answer("application/json", PLAY_QUEUE);
                response.headers_mut().insert(
                    "X-Asked-Conditionally",
                    HeaderValue::from_static(if conditional { "yes" } else { "no" }),
                );
                response
            }),
        )
        .route(
            "/rest/getSong.view",
            any(|| async { answer("application/javascript", JSONP_SONG) }),
        )
        .route(
            "/rest/getMusicDirectory",
            any(|| async { answer("text/xml; charset=utf-8", DIRECTORY) }),
        )
        .route(
            "/api/playlist/pl-1/tracks",
            any(|| async { answer("application/json", NATIVE_TRACKS) }),
        )
        .route(
            "/rest/getRandomSongs",
            any(|| async { answer("application/json", UNKNOWN_SONG) }),
        )
        .route(
            "/rest/stream",
            any(|| async { answer("application/json", PLAY_QUEUE) }),
        )
        .layer(from_fn_with_state(state.clone(), bpm_fill))
        .with_state(state.clone())
}

struct Sent {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Sent {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }
}

async fn read(response: Response) -> Sent {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("body").to_bytes();
    Sent {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn send(app: &Router, method: Method, uri: &str, headers: &[(&str, &str)]) -> Sent {
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).expect("request"))
        .await
        .expect("infallible");
    read(response).await
}

const VALIDATORS: [(&str, &str); 2] = [("If-None-Match", "\"v1\""), ("If-Modified-Since", SAVED_AT)];

#[tokio::test]
async fn with_no_tempo_known_every_answer_passes_untouched() {
    let state = AppState::for_tests(AppSettings::default());
    let app = layered(&state);
    let sent = send(&app, Method::GET, "/rest/getPlayQueue?f=json", &VALIDATORS).await;
    assert_eq!(sent.header("X-Asked-Conditionally"), Some("yes"));
    assert_eq!(sent.header("ETag"), Some("\"v1\""));
    assert_eq!(sent.header("Last-Modified"), Some(SAVED_AT));
    assert_eq!(sent.body, PLAY_QUEUE);
}

#[tokio::test]
async fn library_rows_get_the_tempo_and_no_validator_goes_either_way() {
    let state = AppState::for_tests(AppSettings::default());
    seed(&state);
    let app = layered(&state);
    let sent = send(&app, Method::GET, "/rest/getPlayQueue?f=json", &VALIDATORS).await;
    assert_eq!(sent.status, StatusCode::OK);
    assert_eq!(sent.header("X-Asked-Conditionally"), Some("no"));
    assert!(sent.header("ETag").is_none() && sent.header("Last-Modified").is_none());
    assert_eq!(
        sent.header("Content-Length"),
        Some(sent.body.len().to_string().as_str())
    );
    assert_eq!(
        queue_bpms(&sent.json()),
        [Some(128), Some(97), None, Some(128), None]
    );
}

#[tokio::test]
async fn an_answer_naming_no_known_song_keeps_its_bytes_and_loses_its_validators() {
    let state = AppState::for_tests(AppSettings::default());
    seed(&state);
    let sent = send(&layered(&state), Method::GET, "/rest/getRandomSongs?f=json", &[]).await;
    assert_eq!(sent.body, UNKNOWN_SONG);
    assert!(sent.header("ETag").is_none() && sent.header("Last-Modified").is_none());
}

#[tokio::test]
async fn jsonp_xml_and_native_answers_are_filled_through_the_layer() {
    let state = AppState::for_tests(AppSettings::default());
    seed(&state);
    let app = layered(&state);
    let jsonp = send(
        &app,
        Method::GET,
        "/rest/getSong.view?id=nd-1&f=jsonp&callback=cb",
        &[],
    )
    .await;
    assert!(
        jsonp.body.starts_with("cb(") && jsonp.body.contains(r#""bpm":128"#),
        "{}",
        jsonp.body
    );
    let xml = send(&app, Method::GET, "/rest/getMusicDirectory?id=d-1", &[]).await;
    assert!(xml.body.contains(r#"title="A" bpm="128""#), "{}", xml.body);
    let native = send(&app, Method::GET, "/api/playlist/pl-1/tracks", &[]).await;
    assert_eq!(native.json()[0]["bpm"], 128);
    for sent in [&jsonp, &xml, &native] {
        assert!(sent.header("ETag").is_none(), "{}", sent.body);
    }
}

#[tokio::test]
async fn head_and_endpoints_outside_the_listing_pass_through() {
    let state = AppState::for_tests(AppSettings::default());
    seed(&state);
    let app = layered(&state);
    let head = send(&app, Method::HEAD, "/rest/getPlayQueue", &VALIDATORS).await;
    assert_eq!(head.header("X-Asked-Conditionally"), Some("yes"));
    assert_eq!(head.header("ETag"), Some("\"v1\""));
    let stream = send(&app, Method::GET, "/rest/stream?id=nd-1", &VALIDATORS).await;
    assert_eq!(stream.body, PLAY_QUEUE);
    assert_eq!(stream.header("ETag"), Some("\"v1\""));
}

// ---- the pipeline -----------------------------------------------------------------------------

struct Relay {
    server: MockServer,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

/// The whole pipeline over a Navidrome whose play queue answers "not modified" to a request with
/// `If-None-Match`, with Family on (the owner `winters`) or off.
async fn relay(family: bool) -> Relay {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let settings = AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        family: FamilySettings {
            enabled: family,
            members_path: dir.path().join("members").to_string_lossy().into_owned(),
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().join("config")),
            ..Default::default()
        },
    );
    if family {
        assert!(state.family_vault.create_key_if_missing().expect("a key"));
        state.family_store.set_owner("winters");
    }
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "admin-jwt", "isAdmin": true, "username": "admin",
            "subsonicToken": "tok", "subsonicSalt": "salt"
        })))
        .mount(&server)
        .await;
    Mock::given(path("/rest/getPlayQueue"))
        .and(header_exists("If-None-Match"))
        .respond_with(ResponseTemplate::new(304).insert_header("ETag", "\"v1\""))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/rest/getPlayQueue"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(PLAY_QUEUE, "application/json")
                .insert_header("ETag", "\"v1\"")
                .insert_header("Last-Modified", SAVED_AT),
        )
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(path_regex("^/(rest|api)/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#,
            "application/json",
        ))
        .with_priority(10)
        .mount(&server)
        .await;
    let app = build_with((*state).clone(), crate::controllers::subsonic::routes());
    Relay {
        server,
        state,
        app,
        _dir: dir,
    }
}

async fn ask(relay: &Relay, headers: &[(&str, &str)]) -> Sent {
    let mut request = Request::builder().uri("/rest/getPlayQueue?u=winters&p=pw&v=1.16.1&c=test&f=json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::empty()).expect("request");
    let address: SocketAddr = "192.168.1.5:50000".parse().expect("an address");
    request.extensions_mut().insert(ConnectInfo(address));
    let response = relay.app.clone().oneshot(request).await.expect("infallible");
    read(response).await
}

#[tokio::test]
async fn a_relayed_answer_gets_the_tempo_with_family_on_and_off() {
    for family in [false, true] {
        let relay = relay(family).await;
        let before = ask(&relay, &[]).await;
        assert_eq!(before.status, StatusCode::OK, "{family}: {}", before.body);
        assert_eq!(
            queue_bpms(&before.json()),
            [None, Some(97), None, Some(0), None],
            "{family}"
        );
        assert_eq!(before.header("ETag"), Some("\"v1\""), "{family}");
        seed(&relay.state);
        let after = ask(&relay, &[]).await;
        assert_eq!(
            queue_bpms(&after.json()),
            [Some(128), Some(97), None, Some(128), None],
            "{family}"
        );
        assert!(
            after.header("ETag").is_none() && after.header("Last-Modified").is_none(),
            "{family}"
        );
    }
}

#[tokio::test]
async fn a_conditional_request_is_never_answered_not_modified_over_a_body_without_the_tempo() {
    for family in [false, true] {
        let relay = relay(family).await;
        // With no tempo known, the app's validators reach Navidrome, which says "not modified".
        let control = ask(&relay, &VALIDATORS).await;
        assert_eq!(control.status, StatusCode::NOT_MODIFIED, "{family}");
        seed(&relay.state);
        let fresh = ask(&relay, &VALIDATORS).await;
        assert_eq!(fresh.status, StatusCode::OK, "{family}: {}", fresh.body);
        assert_eq!(queue_bpms(&fresh.json())[0], Some(128), "{family}");
        assert!(fresh.header("ETag").is_none(), "{family}");
        let asked = relay.server.received_requests().await.unwrap_or_default();
        let last = asked
            .iter()
            .rev()
            .find(|request| request.url.path() == "/rest/getPlayQueue")
            .expect("relayed");
        assert!(
            !last.headers.contains_key("if-none-match") && !last.headers.contains_key("if-modified-since"),
            "{family}"
        );
    }
}
