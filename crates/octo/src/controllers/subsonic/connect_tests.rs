//! The Octo Connect endpoints as the apps call them: the device header and JSON are required, a
//! refused sign-in never opens a stream, a good one streams a snapshot, the extension is
//! listed, and a client cannot send the server's own actions.

use axum::body::Body;
use axum::extract::Request;
use axum::http::Method;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request as MockRequest};

use super::test_app::*;
use crate::app::AppState;
use crate::http::pipeline::App;

const DEVICE: (&str, &str) = ("X-Octo-Device-Id", "install-1");

async fn navidrome() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(|request: &MockRequest| {
            let query = query_of(request);
            let signed_in = query.get("t").map(String::as_str) == Some("good")
                || query.get("jwt").is_some_and(|jwt| jwt.ends_with(".good"))
                || query.contains_key("apiKey");
            if !signed_in {
                return navidrome_json(NAVIDROME_WRONG_PASSWORD);
            }
            match request.url.path() {
                "/rest/getOpenSubsonicExtensions" | "/rest/getOpenSubsonicExtensions.view" => navidrome_json(
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","openSubsonic":true,"openSubsonicExtensions":[]}}"#,
                ),
                _ => navidrome_json(NAVIDROME_OK),
            }
        })
        .mount(&server)
        .await;
    server
}

struct Harness {
    app: App,
    state: octo_gate_ticket::Guarded<AppState>,
    _navidrome: MockServer,
}

async fn harness() -> Harness {
    let navidrome = navidrome().await;
    let state = state_with(settings(&navidrome.uri()), |_| {});
    Harness {
        app: app(&state),
        state,
        _navidrome: navidrome,
    }
}

fn uri(endpoint: &str, token: &str) -> String {
    format!("/rest/{endpoint}?{}&f=json", auth("sam", token, "octo-test"))
}

async fn post_json(app: &App, endpoint: &str, body: Value) -> Value {
    send(
        app,
        Method::POST,
        &uri(endpoint, "good"),
        &[DEVICE, ("Content-Type", "application/json")],
        Body::from(body.to_string()),
    )
    .await
    .envelope()
}

#[tokio::test]
async fn a_request_without_its_device_is_refused() {
    let h = harness().await;
    let reply = get(&h.app, &uri("octoConnectDevices", "good")).await;
    assert_eq!(reply.envelope()["status"], "failed");
    assert_eq!(reply.envelope()["error"]["code"], 10);
}

#[tokio::test]
async fn connect_answers_json_only() {
    let h = harness().await;
    let xml = format!("/rest/octoConnectDevices?{}", auth("sam", "good", "octo-test"));
    let reply = send(&h.app, Method::GET, &xml, &[DEVICE], Body::empty()).await;
    assert_eq!(reply.envelope()["error"]["code"], 10);
}

#[tokio::test]
async fn a_wrong_password_gets_an_error_and_no_stream() {
    let h = harness().await;
    let reply = send(
        &h.app,
        Method::GET,
        &uri("octoConnectEvents", "bad"),
        &[DEVICE],
        Body::empty(),
    )
    .await;
    assert_ne!(reply.media_type().as_deref(), Some("text/event-stream"));
    assert_eq!(reply.envelope()["error"]["code"], 40);
    assert_eq!(h.state.connect.open_streams(), 0);
}

#[tokio::test]
async fn a_signed_in_device_streams_a_snapshot_of_itself() {
    let h = harness().await;
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri("octoConnectEvents", "good"))
        .header(DEVICE.0, DEVICE.1)
        .header("X-Octo-Device-Name", "Sam%27s%20phone")
        .body(Body::empty())
        .expect("a request");
    let response = h.app.clone().oneshot(request).await.expect("answered");
    assert_eq!(
        response.headers()["content-type"].to_str().ok(),
        Some("text/event-stream")
    );
    let mut body = response.into_body();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
        .await
        .expect("a frame soon")
        .expect("a frame")
        .expect("readable");
    let text = String::from_utf8_lossy(frame.data_ref().expect("data")).into_owned();
    assert!(text.starts_with("event: snapshot\n"), "{text}");
    let data: Value = serde_json::from_str(
        text.lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line"),
    )
    .expect("json");
    assert_eq!(data["devices"][0]["name"], "Sam's phone");
    assert_eq!(h.state.connect.open_streams(), 1);

    let devices = post_json(&h.app, "octoConnectDevices", json!({})).await;
    assert_eq!(devices["octoConnect"]["selfDeviceId"], data["selfDeviceId"]);
    drop(body);
}

#[tokio::test]
async fn a_report_without_a_stream_is_refused_plainly() {
    let h = harness().await;
    let answer = post_json(&h.app, "octoConnectState", json!({ "playing": true })).await;
    assert_eq!(answer["status"], "ok");
    assert_eq!(answer["octoConnect"]["ok"], false);
    assert_eq!(answer["octoConnect"]["errorCode"], "not_connected");
}

#[tokio::test]
async fn a_client_cannot_send_the_servers_own_actions() {
    let h = harness().await;
    let answer = post_json(
        &h.app,
        "octoConnectCommand",
        json!({ "targetDeviceId": "x", "commandId": "c1", "action": { "type": "loadTransfer" } }),
    )
    .await;
    assert_eq!(answer["status"], "failed");
    assert_eq!(answer["error"]["code"], 10);
}

#[tokio::test]
async fn the_extension_is_listed() {
    let h = harness().await;
    let reply = get(
        &h.app,
        &format!(
            "/rest/getOpenSubsonicExtensions?{}&f=json",
            auth("sam", "good", "octo-test")
        ),
    )
    .await;
    let names: Vec<String> = reply.envelope()["openSubsonicExtensions"]
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|e| e["name"].as_str().map(str::to_string))
        .collect();
    assert!(names.iter().any(|n| n == "octoConnect"), "{names:?}");
}

/// A Navidrome token whose payload is `claims`; the stand-in Navidrome accepts it.
fn token(claims: Value) -> String {
    use base64::Engine;
    let encode = |text: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
    format!(
        "{}.{}.good",
        encode(r#"{"alg":"HS256","typ":"JWT"}"#.to_string()),
        encode(claims.to_string())
    )
}

async fn stream_for(app: &App, query: &str) -> axum::response::Response {
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!(
            "/rest/octoConnectEvents?{query}&v=1.16.1&c=octo-test&f=json"
        ))
        .header(DEVICE.0, DEVICE.1)
        .body(Body::empty())
        .expect("a request");
    app.clone().oneshot(request).await.expect("answered")
}

#[tokio::test]
async fn a_navidrome_token_signs_in_as_its_subject() {
    let h = harness().await;
    let response = stream_for(&h.app, &format!("jwt={}", token(json!({ "sub": "sam" })))).await;
    assert_eq!(
        response.headers()["content-type"].to_str().ok(),
        Some("text/event-stream")
    );
    let listed = h.state.connect.devices("sam");
    assert_eq!(listed["devices"].as_array().map(Vec::len), Some(1), "{listed}");
    drop(response);
}

#[tokio::test]
async fn a_token_without_a_subject_opens_nothing() {
    let h = harness().await;
    let response = stream_for(&h.app, &format!("jwt={}", token(json!({ "sub": "" })))).await;
    let body = response.into_body().collect().await.expect("a body").to_bytes();
    let answer: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(answer["subsonic-response"]["error"]["code"], 40);
    assert_eq!(h.state.connect.open_streams(), 0);
}

#[tokio::test]
async fn a_name_and_an_api_key_together_are_refused() {
    let h = harness().await;
    let response = stream_for(&h.app, "u=alex&apiKey=sams-key").await;
    let body = response.into_body().collect().await.expect("a body").to_bytes();
    let answer: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(answer["subsonic-response"]["error"]["code"], 43);
    assert_eq!(h.state.connect.open_streams(), 0);
}

#[tokio::test]
async fn two_people_never_see_each_others_devices() {
    let h = harness().await;
    let sam = stream_for(&h.app, "u=sam&t=good&s=salt").await;
    let alex = stream_for(&h.app, "u=alex&t=good&s=salt").await;
    for (who, other) in [("sam", "alex"), ("alex", "sam")] {
        let listed = h.state.connect.devices(who);
        assert_eq!(
            listed["devices"].as_array().map(Vec::len),
            Some(1),
            "{who}: {listed}"
        );
        assert!(h.state.connect.devices(other)["devices"][0]["deviceId"] != listed["devices"][0]["deviceId"]);
    }
    drop((sam, alex));
}

#[tokio::test]
async fn connect_extension_lists_1_and_2() {
    let h = harness().await;
    let reply = get(
        &h.app,
        &format!(
            "/rest/getOpenSubsonicExtensions?{}&f=json",
            auth("sam", "good", "octo-test")
        ),
    )
    .await;
    let connect = reply.envelope()["openSubsonicExtensions"]
        .as_array()
        .expect("a list")
        .iter()
        .find(|e| e["name"] == "octoConnect")
        .cloned()
        .expect("listed");
    assert_eq!(connect["versions"], json!([1, 2]), "{connect}");
}

#[test]
fn connect_endpoints_are_in_every_list() {
    use octo_core::family::endpoints::{EndpointClass, rest_class};
    assert!(super::connect::ENDPOINTS.contains(&"octoconnectresume"));
    for name in super::connect::ENDPOINTS {
        let excluded = crate::middleware::serve_context::EXCLUDED
            .iter()
            .find(|(listed, _)| listed.eq_ignore_ascii_case(name))
            .map(|(listed, _)| *listed)
            .unwrap_or_else(|| panic!("{name} is left out of the serve context"));
        assert_eq!(
            rest_class(excluded),
            Some(EndpointClass::Read),
            "{name} is in the Family table"
        );
        assert!(
            crate::middleware::heart_marks::UNMARKED
                .iter()
                .any(|listed| listed.eq_ignore_ascii_case(name)),
            "{name} is left unmarked"
        );
    }
}

#[tokio::test]
async fn resume_answers_inside_the_connect_envelope() {
    let h = harness().await;
    let stream = stream_for(&h.app, "u=sam&t=good&s=salt").await;
    let answer = post_json(
        &h.app,
        "octoConnectResume",
        json!({ "fromBaseDeviceId": "nobody", "expectTrackId": null, "capabilities": {} }),
    )
    .await;
    assert_eq!(answer["status"], "ok", "{answer}");
    assert_eq!(answer["octoConnect"]["ok"], false);
    assert_eq!(answer["octoConnect"]["errorCode"], "no_place");
    let devices = post_json(&h.app, "octoConnectDevices", json!({})).await;
    assert!(
        devices["octoConnect"]["selfBaseDeviceId"].is_string(),
        "{devices}"
    );
    assert!(devices["octoConnect"]["places"].is_array(), "{devices}");
    drop(stream);
}

#[tokio::test]
async fn an_ack_needs_ok_or_progress() {
    let h = harness().await;
    let stream = stream_for(&h.app, "u=sam&t=good&s=salt").await;
    let neither = post_json(&h.app, "octoConnectAck", json!({ "commandId": "c1" })).await;
    assert_eq!(neither["status"], "failed", "{neither}");
    assert_eq!(neither["error"]["code"], 10);
    let progress = post_json(
        &h.app,
        "octoConnectAck",
        json!({ "commandId": "c1", "progress": true }),
    )
    .await;
    assert_eq!(progress["status"], "ok", "{progress}");
    assert_eq!(progress["octoConnect"]["ok"], false);
    assert_eq!(progress["octoConnect"]["errorCode"], "unknown_command");
    drop(stream);
}

/// An own-library app, signed in as its owner.
struct OwnLibrary {
    _dir: tempfile::TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
}

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=octo-test";

async fn own_library() -> OwnLibrary {
    use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
    let dir = tempfile::tempdir().expect("a folder");
    let music = dir.path().join("music");
    std::fs::create_dir_all(&music).expect("a music folder");
    let settings = AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: Some(String::new()),
            auto_detect_download_path: false,
            enable_search_discovery: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let overrides = crate::app::TestServices {
        config_dir: Some(dir.path().join("config")),
        deezer_base_url: Some("http://127.0.0.1:1".to_string()),
        last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
        raw_settings: vec![(
            "Library:DownloadPath".to_string(),
            music.to_string_lossy().into_owned(),
        )],
        ..Default::default()
    };
    let state = AppState::for_tests_with(settings, overrides);
    state
        .accounts
        .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
        .await
        .expect("an owner");
    let app = crate::http::pipeline::build_with(
        (*state).clone(),
        crate::http::pipeline::app_routes(&crate::http::static_files::StaticAssets::default()),
    );
    OwnLibrary {
        _dir: dir,
        state,
        app,
    }
}

impl OwnLibrary {
    async fn close(self) {
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

#[tokio::test]
async fn save_play_queue_records_device_name() {
    let own = own_library().await;
    let reply = send(
        &own.app,
        Method::GET,
        &format!("/rest/savePlayQueue?{OWNER}&f=json&id=s1&id=s2&current=s2&position=42000"),
        &[("X-Octo-Device-Name", "Sam%27s%20laptop")],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    let queue = own
        .state
        .user_data
        .get_play_queue("owner")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(queue.changed_by, "Sam's laptop");
    let plain = send(
        &own.app,
        Method::GET,
        &format!("/rest/savePlayQueue?{OWNER}&f=json&id=s1&current=s1"),
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(plain.envelope()["status"], "ok");
    let queue = own
        .state
        .user_data
        .get_play_queue("owner")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(
        queue.changed_by, "octo-test",
        "without the header the client name stays"
    );
    own.close().await;
}

#[tokio::test]
async fn save_play_queue_reply_carries_changed() {
    let own = own_library().await;
    let reply = send(
        &own.app,
        Method::GET,
        &format!("/rest/savePlayQueue?{OWNER}&f=json&id=s1&current=s1&position=1000"),
        &[],
        Body::empty(),
    )
    .await;
    let queue = own
        .state
        .user_data
        .get_play_queue("owner")
        .await
        .expect("reads")
        .expect("a queue");
    assert_eq!(
        reply.envelope()["octoChanged"],
        queue.changed_utc.as_str(),
        "{}",
        reply.text()
    );
    let xml = send(
        &own.app,
        Method::GET,
        &format!("/rest/savePlayQueue?{OWNER}&f=xml&id=s1&current=s1&position=2000"),
        &[],
        Body::empty(),
    )
    .await;
    let queue = own
        .state
        .user_data
        .get_play_queue("owner")
        .await
        .expect("reads")
        .expect("a queue");
    assert!(
        xml.text()
            .contains(&format!("octoChanged=\"{}\"", queue.changed_utc)),
        "{}",
        xml.text()
    );
    own.close().await;
}

#[test]
fn two_tabs_of_one_browser_are_two_devices() {
    let one = super::connect::tab_device_id("x_base", "tab-1");
    let two = super::connect::tab_device_id("x_base", "tab-2");
    assert_ne!(one, two);
    assert!(one.starts_with("c_"));
}
