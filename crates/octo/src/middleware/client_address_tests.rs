//! Who is asking, worked out once per request and carried to every call made for them: the
//! first layer of the pipeline, the sites that build a request for a person, both sign-in
//! posts, the player keys, the Settings answer's line about a proxy Octo does not trust, and the
//! Lidarr webhook's throttle.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::get;
use base64::Engine;
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, LidarrSettings, SubsonicSettings};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::client_address::ClientAddress;
use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::app;
use crate::http::pipeline::{App, build_with};
use crate::http::routes::RouteSet;

struct Answer {
    status: StatusCode,
    #[allow(dead_code)]
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.body))
    }
}

fn socket(peer: &str) -> SocketAddr {
    let text = if peer.contains(':') {
        format!("[{peer}]:50000")
    } else {
        format!("{peer}:50000")
    };
    text.parse().expect("an address")
}

/// One request through the app from `peer` (none: no connection at all).
async fn call(
    app: &App,
    peer: Option<&str>,
    verb: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Answer {
    let mut request = Request::builder().method(verb).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(Body::from(body.to_string())).expect("a request");
    if let Some(peer) = peer {
        request.extensions_mut().insert(ConnectInfo(socket(peer)));
    }
    let response = app.clone().oneshot(request).await.expect("the app is infallible");
    let (parts, body) = response.into_parts();
    let body = body.collect().await.expect("a body").to_bytes();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// A Navidrome that answers every call as a Subsonic server that took the sign-in.
async fn navidrome() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome"}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    server
}

fn octo_state(navidrome: &MockServer) -> octo_gate_ticket::Guarded<AppState> {
    AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(navidrome.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Every value of a header on a request Navidrome received.
fn values(request: &wiremock::Request, name: &str) -> Vec<String> {
    request
        .headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str().expect("text").to_string())
        .collect()
}

/// The requests Navidrome received at `route`.
async fn received_at(server: &MockServer, route: &str) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("recording is on")
        .into_iter()
        .filter(|request| request.url.path() == route)
        .collect()
}

async fn who(request: Request) -> String {
    match ClientAddress::of(request.extensions()) {
        Some(address) => address.to_string(),
        None => "nobody".to_string(),
    }
}

fn who_app(state: AppState) -> App {
    build_with(state, RouteSet::new().route("/test/who", get(who)))
}

// ---- the first layer ------------------------------------------------------------------------

/// Revert: `middleware/client_address.rs` and `http/pipeline.rs`.
#[tokio::test]
async fn the_client_is_worked_out_once_in_the_first_layer_of_the_pipeline() {
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = who_app((*_guarded_state).clone());
    // Straight to Octo: whoever connected, whatever the headers say.
    let direct = call(
        &app,
        Some("203.0.113.9"),
        Method::GET,
        "/test/who",
        &[("X-Forwarded-For", "10.9.9.9")],
        "",
    )
    .await;
    assert_eq!(direct.body, "203.0.113.9");
    // Behind a trusted proxy (the machine itself is one by default): the hop it wrote.
    let behind = call(
        &app,
        Some("127.0.0.1"),
        Method::GET,
        "/test/who",
        &[("X-Forwarded-For", "198.51.100.7")],
        "",
    )
    .await;
    assert_eq!(behind.body, "198.51.100.7");
    // An IPv4 address carried in IPv6 is that IPv4 address.
    let mapped = call(
        &app,
        Some("::ffff:203.0.113.5"),
        Method::GET,
        "/test/who",
        &[],
        "",
    )
    .await;
    assert_eq!(mapped.body, "203.0.113.5");
    // No connection, no client.
    let none = call(&app, None, Method::GET, "/test/who", &[], "").await;
    assert_eq!(none.body, "nobody");
}

/// Revert: `middleware/client_address.rs` (every line of the header is read).
#[tokio::test]
async fn a_forged_first_line_never_names_the_client() {
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = who_app((*_guarded_state).clone());
    // The client wrote a home address on a line of its own; the proxy beside Octo added the real
    // one as a line of its own.
    let reply = call(
        &app,
        Some("127.0.0.1"),
        Method::GET,
        "/test/who",
        &[
            ("X-Forwarded-For", "192.168.1.5"),
            ("X-Forwarded-For", "198.51.100.7"),
        ],
        "",
    )
    .await;
    assert_eq!(reply.body, "198.51.100.7");
}

/// Revert: `middleware/client_address.rs`, `member_bridge.rs` (the slot).
#[tokio::test]
async fn a_proxy_octo_does_not_trust_is_the_client_and_is_noted() {
    let state = AppState::for_tests(AppSettings::default());
    let app = who_app(state.clone());
    // A reverse proxy on a Docker bridge (home) that Family:TrustedProxies does not list.
    let reply = call(
        &app,
        Some("172.18.0.5"),
        Method::GET,
        "/test/who",
        &[("X-Forwarded-For", "198.51.100.7")],
        "",
    )
    .await;
    assert_eq!(reply.body, "172.18.0.5");
    assert_eq!(
        state.family_bridge.untrusted_proxy_seen(),
        Some("172.18.0.5".parse().expect("an address"))
    );
}

// ---- the sites that build a request for a person ---------------------------------------------

/// The catch-all's relay is built by `IncomingRequest::from_parts`. Revert:
/// `subsonic_proxy_service.rs`.
#[tokio::test]
async fn a_relayed_call_tells_navidrome_who_made_it_and_never_what_the_client_wrote() {
    let navidrome = navidrome().await;
    let app = octo_state(&navidrome).map(app);
    let reply = call(
        &app,
        Some("203.0.113.9"),
        Method::GET,
        "/rest/getMusicFolders?u=alice&p=pw&v=1.16.1&c=test",
        &[
            ("X-Forwarded-For", "1.2.3.4"),
            ("X-Real-IP", "5.5.5.5"),
            ("True-Client-IP", "6.6.6.6"),
            ("Remote-User", "admin"),
        ],
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let sent = received_at(&navidrome, "/rest/getMusicFolders").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(values(&sent[0], "x-forwarded-for"), ["203.0.113.9"]);
    assert_eq!(values(&sent[0], "x-real-ip"), ["203.0.113.9"]);
    assert!(sent[0].headers.get("true-client-ip").is_none());
    assert!(sent[0].headers.get("remote-user").is_none());
}

/// The dashboard's app gate builds its check by hand (`IncomingRequest::new`). Revert:
/// `admin_sign_in_gate.rs`.
#[tokio::test]
async fn the_dashboards_app_sign_in_check_tells_navidrome_who_asked() {
    let navidrome = navidrome().await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            sign_in: Some("required".to_string()),
            ..Default::default()
        },
    );
    let app = app((*state).clone());
    call(
        &app,
        Some("203.0.113.9"),
        Method::GET,
        "/api/admin/downloads?u=admin&p=pw&v=1.16.1&c=test",
        &[],
        "",
    )
    .await;
    let pings = received_at(&navidrome, "/rest/ping").await;
    assert!(!pings.is_empty(), "the check reached Navidrome");
    assert_eq!(values(&pings[0], "x-forwarded-for"), ["203.0.113.9"]);
    assert_eq!(values(&pings[0], "x-real-ip"), ["203.0.113.9"]);
}

/// The native caller's own calls are built by hand (`caller_proxy`). Revert: `native.rs`.
#[tokio::test]
async fn the_native_callers_own_calls_tell_navidrome_who_asked() {
    let navidrome = navidrome().await;
    let state = octo_state(&navidrome);
    let proxy = crate::controllers::subsonic::native::caller_proxy(
        &state,
        &HeaderMap::new(),
        Some("203.0.113.9".parse().expect("an address")),
        Method::GET,
        None,
    );
    proxy
        .relay_raw("api/playlist/p1", std::iter::empty::<(&str, &str)>())
        .await
        .expect("relayed");
    let sent = received_at(&navidrome, "/api/playlist/p1").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(values(&sent[0], "x-forwarded-for"), ["203.0.113.9"]);
    assert_eq!(values(&sent[0], "x-real-ip"), ["203.0.113.9"]);
}

/// A call made with no client sends nothing. Revert: `native.rs` (the argument).
#[tokio::test]
async fn a_native_call_made_for_nobody_sends_no_forwarding_headers() {
    let navidrome = navidrome().await;
    let state = octo_state(&navidrome);
    crate::controllers::subsonic::native::caller_proxy(&state, &HeaderMap::new(), None, Method::GET, None)
        .relay_raw("api/playlist/p1", std::iter::empty::<(&str, &str)>())
        .await
        .expect("relayed");
    let sent = received_at(&navidrome, "/api/playlist/p1").await;
    assert!(sent[0].headers.get("x-forwarded-for").is_none());
    assert!(sent[0].headers.get("x-real-ip").is_none());
}

/// Octo's own background calls (the admin sign-in, a library walk) carry no forwarding header.
/// Guard (passes on revert by design): it keeps the null case from being lost.
#[tokio::test]
async fn octos_own_calls_send_no_forwarding_headers() {
    let navidrome = navidrome().await;
    let state = octo_state(&navidrome);
    let params: indexmap::IndexMap<String, String> =
        [("u".to_string(), "admin".to_string())].into_iter().collect();
    state
        .subsonic_proxy
        .relay("rest/ping", &params)
        .await
        .expect("relayed");
    state
        .subsonic_proxy
        .relay_raw("api/song", &params)
        .await
        .expect("relayed");
    for request in navidrome.received_requests().await.expect("recording") {
        assert!(
            request.headers.get("x-forwarded-for").is_none(),
            "{}",
            request.url
        );
        assert!(request.headers.get("x-real-ip").is_none(), "{}", request.url);
    }
}

// ---- the two sign-in posts --------------------------------------------------------------------

async fn login_navidrome(is_admin: bool) -> MockServer {
    let server = MockServer::start().await;
    crate::services::test_support::says_it_is_navidrome(&server).await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "isAdmin": is_admin, "token": "x" })))
        .mount(&server)
        .await;
    server
}

/// Revert: `controllers/admin/browse.rs`.
#[tokio::test]
async fn the_dashboard_sign_in_post_tells_navidrome_who_signed_in() {
    let navidrome = login_navidrome(true).await;
    let app = octo_state(&navidrome).map(app);
    let reply = call(
        &app,
        Some("203.0.113.9"),
        Method::POST,
        "/api/admin/browse/auth",
        &[
            ("X-Octo-Admin", "1"),
            ("Content-Type", "application/json"),
            ("X-Forwarded-For", "1.2.3.4"),
        ],
        r#"{"username":"admin","password":"pw"}"#,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let sent = received_at(&navidrome, "/auth/login").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(values(&sent[0], "x-forwarded-for"), ["203.0.113.9"]);
    assert_eq!(values(&sent[0], "x-real-ip"), ["203.0.113.9"]);
}

/// Revert: `controllers/family/account.rs`.
#[tokio::test]
async fn the_family_page_sign_in_post_tells_navidrome_who_signed_in() {
    let navidrome = login_navidrome(false).await;
    let app = octo_state(&navidrome).map(app);
    call(
        &app,
        Some("203.0.113.9"),
        Method::POST,
        "/api/family/auth",
        &[
            ("X-Octo-Family", "1"),
            ("X-Octo-Admin", "1"),
            ("Content-Type", "application/json"),
        ],
        r#"{"username":"sam","password":"pw"}"#,
    )
    .await;
    let sent = received_at(&navidrome, "/auth/login").await;
    assert_eq!(sent.len(), 1);
    assert_eq!(values(&sent[0], "x-forwarded-for"), ["203.0.113.9"]);
    assert_eq!(values(&sent[0], "x-real-ip"), ["203.0.113.9"]);
}

// ---- the readers of the client ---------------------------------------------------------------

/// `SubsonicCall.address` feeds the player keys of the stream and the cover. Revert:
/// `caller_checks.rs`.
#[tokio::test]
async fn a_subsonic_calls_address_is_the_resolved_client_not_the_peer() {
    use crate::controllers::subsonic::caller_checks::SubsonicCall;
    let state = AppState::for_tests(AppSettings::default());
    let client: std::net::IpAddr = "198.51.100.7".parse().expect("an address");
    let parts_with = |client: Option<ClientAddress>| {
        let (mut parts, ()) = Request::builder()
            .uri("/rest/ping?u=a")
            .body(())
            .expect("a request")
            .into_parts();
        parts.extensions.insert(ConnectInfo(socket("127.0.0.1")));
        if let Some(client) = client {
            parts.extensions.insert(client);
        }
        parts
    };
    let named = SubsonicCall::from_parts(
        &state,
        &parts_with(Some(ClientAddress(client))),
        axum::body::Bytes::new(),
    );
    assert_eq!(named.address, Some(client));
    // The connection alone no longer names the player.
    let peer_only = SubsonicCall::from_parts(&state, &parts_with(None), axum::body::Bytes::new());
    assert_eq!(peer_only.address, None);
}

/// Revert: `playlists.rs`.
#[test]
fn a_station_lists_player_key_uses_the_resolved_client() {
    use crate::controllers::subsonic::playlists::list_player;
    let mut extensions = axum::http::Extensions::new();
    extensions.insert(ConnectInfo(socket("127.0.0.1")));
    assert_eq!(list_player(&extensions, "Bob", "Octo"), "bob||octo");
    extensions.insert(ClientAddress("198.51.100.7".parse().expect("an address")));
    assert_eq!(list_player(&extensions, "Bob", "Octo"), "bob|198.51.100.7|octo");
}

/// Revert: `internet_radio.rs`.
#[tokio::test]
async fn a_radio_stream_is_made_for_the_client_that_asked_for_it() {
    use crate::controllers::subsonic::internet_radio::radio_stream_proxy;
    let state = AppState::for_tests(AppSettings::default());
    let client: std::net::IpAddr = "203.0.113.9".parse().expect("an address");
    let mut extensions = axum::http::Extensions::new();
    assert_eq!(radio_stream_proxy(&state, &extensions).client(), None);
    extensions.insert(ClientAddress(client));
    assert_eq!(radio_stream_proxy(&state, &extensions).client(), Some(client));
}

// ---- the Settings answer's line --------------------------------------------------------------

async fn trusted_proxies_meta(app: &App) -> Value {
    call(
        app,
        Some("127.0.0.1"),
        Method::GET,
        "/api/admin/settings",
        &[],
        "",
    )
    .await
    .json()["_meta"]["TrustedProxies"]
        .clone()
}

/// Revert: `settings.rs`, `settings/family.rs`, `client_address.rs`, `member_bridge.rs`.
#[tokio::test]
async fn settings_name_a_proxy_octo_met_while_it_is_untrusted_and_name_the_field() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app((*state).clone());
    // An app request through a reverse proxy on a Docker bridge that is not trusted.
    call(
        &app,
        Some("172.18.0.5"),
        Method::GET,
        "/rest/ping?u=a&p=b&v=1.16.1&c=t",
        &[("X-Forwarded-For", "198.51.100.7")],
        "",
    )
    .await;
    let meta = trusted_proxies_meta(&app).await;
    let fix = meta["Fix"].as_str().expect("a line");
    assert!(
        fix.contains("172.18.0.5") && fix.contains("Trusted proxies below"),
        "{fix}"
    );
    assert!(
        !fix.contains("FAMILY__TRUSTEDPROXIES"),
        "the field is named, not the variable: {fix}"
    );
    assert_eq!(meta["Value"], "127.0.0.0/8, ::1/128");
    assert_eq!(meta["FromEnvironment"], false);

    // Trusted now: the line goes.
    let mut settings = (*state.settings.current()).clone();
    settings.family.trusted_proxies = "127.0.0.0/8, ::1/128, 172.18.0.5".to_string();
    state.settings.set(settings);
    let meta = trusted_proxies_meta(&app).await;
    assert!(meta["Fix"].is_null(), "{meta}");
    assert_eq!(meta["Value"], "127.0.0.0/8, ::1/128, 172.18.0.5");
}

/// Revert: the line's call in `settings.rs`.
#[tokio::test]
async fn settings_name_the_variable_alone_while_the_environment_sets_the_proxies() {
    for from_environment in [true, false] {
        let environment = if from_environment {
            vec![("FAMILY__TRUSTEDPROXIES".to_string(), "10.0.0.0/8".to_string())]
        } else {
            Vec::new()
        };
        let mut settings = AppSettings::default();
        settings.family.trusted_proxies = "10.0.0.0/8".to_string();
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                environment,
                ..Default::default()
            },
        );
        state
            .family_bridge
            .note_untrusted_proxy("172.18.0.5".parse().expect("an address"));

        let meta = trusted_proxies_meta(&app((*state).clone())).await;

        assert_eq!(meta["FromEnvironment"], from_environment);
        let fix = meta["Fix"].as_str().expect("a line");
        assert!(fix.contains("\"10.0.0.0/8, 172.18.0.5\""), "{fix}");
        assert_eq!(fix.contains("FAMILY__TRUSTEDPROXIES"), from_environment, "{fix}");
        assert_eq!(fix.contains("Trusted proxies below"), !from_environment, "{fix}");
        assert!(!fix.contains("Family:TrustedProxies"), "{fix}");
    }
}

/// Revert: `settings.rs`.
#[tokio::test]
async fn settings_show_the_parts_of_the_field_octo_cannot_read() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app((*state).clone());
    let mut settings = (*state.settings.current()).clone();
    settings.family.trusted_proxies = "10.0.0.0/8, nonsense 192.168.1.0/33".to_string();
    state.settings.set(settings);
    let meta = trusted_proxies_meta(&app).await;
    assert_eq!(meta["Rejected"], json!(["nonsense", "192.168.1.0/33"]));
}

// ---- the Lidarr webhook's throttle -----------------------------------------------------------

const SECRET: &str = "hush-1234";
const TEST_EVENT: &str = r#"{"eventType":"Test"}"#;

fn basic(password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("lidarr:{password}"))
    )
}

fn webhook_state(lidarr_url: Option<&str>) -> octo_gate_ticket::Guarded<AppState> {
    AppState::for_tests(AppSettings {
        lidarr: LidarrSettings {
            webhook_secret: Some(SECRET.to_string()),
            base_url: lidarr_url.map(str::to_string),
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn webhook(app: &App, peer: &str, forwarded: Option<&str>, password: &str) -> Answer {
    let auth = basic(password);
    let mut headers = vec![("authorization", auth.as_str())];
    if let Some(forwarded) = forwarded {
        headers.push(("X-Forwarded-For", forwarded));
    }
    call(
        app,
        Some(peer),
        Method::POST,
        "/api/lidarr/webhook",
        &headers,
        TEST_EVENT,
    )
    .await
}

/// Revert: `lidarr_webhook.rs`.
#[tokio::test]
async fn wrong_webhook_passwords_count_per_client_behind_a_trusted_proxy() {
    let app = webhook_state(None).map(app);
    for _ in 0..10 {
        let wrong = webhook(&app, "127.0.0.1", Some("198.51.100.7"), "guess").await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    }
    let held = webhook(&app, "127.0.0.1", Some("198.51.100.7"), SECRET).await;
    assert_eq!(held.status, StatusCode::TOO_MANY_REQUESTS);
    // Another client behind the same proxy is not held back.
    let other = webhook(&app, "127.0.0.1", Some("198.51.100.8"), SECRET).await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.body);
}

/// A hundred wrong passwords from strangers use up the account's tries, and the address the
/// configured Lidarr is at still gets its webhook in. Revert: `lidarr_webhook.rs`.
#[tokio::test]
async fn strangers_cannot_lock_the_configured_lidarr_out_of_its_webhook() {
    let app = webhook_state(Some("http://203.0.113.50:8686")).map(app);
    for n in 0..100 {
        let stranger = format!("198.51.{}.{}", n / 200, n % 200 + 1);
        let wrong = webhook(&app, &stranger, None, "guess").await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    }
    let held = webhook(&app, "192.0.2.77", None, SECRET).await;
    assert_eq!(held.status, StatusCode::TOO_MANY_REQUESTS, "a stranger waits");
    let lidarr = webhook(&app, "203.0.113.50", None, SECRET).await;
    assert_eq!(lidarr.status, StatusCode::OK, "{}", lidarr.body);
    // Known after that, without the lookup.
    let again = webhook(&app, "203.0.113.50", None, SECRET).await;
    assert_eq!(again.status, StatusCode::OK);
}
