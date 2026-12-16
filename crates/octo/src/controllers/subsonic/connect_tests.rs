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
            if query_of(request).get("t").map(String::as_str) != Some("good") {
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

#[test]
fn two_tabs_of_one_browser_are_two_devices() {
    let one = super::connect::tab_device_id("x_base", "tab-1");
    let two = super::connect::tab_device_id("x_base", "tab-2");
    assert_ne!(one, two);
    assert!(one.starts_with("c_"));
}
