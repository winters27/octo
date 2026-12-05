//! The connection test routes over stub servers: the notification test of typed values, the
//! Lidarr kinds, and the Navidrome and Soulseek checks, with their contract fixtures.

use axum::http::{Method, StatusCode};
use octo_core::settings::{AppSettings, NotificationSettings, SoulseekSettings, SubsonicSettings};
use serde_json::{Value, json};
use wiremock::matchers::{any, body_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::AppState;
use crate::controllers::admin::connection_checks::NAVIDROME_UNREACHABLE;
use crate::controllers::admin::plumbing::SECRET_PLACEHOLDER;
use crate::controllers::admin::test_app::{Reply, admin_write, app};
use crate::http::pipeline::App;
use crate::services::test_support::{received, refused_address};

const NOTIFY: &str = "/api/admin/test-notification";
const NAVIDROME: &str = "/api/admin/navidrome/test";
const SOULSEEK: &str = "/api/admin/soulseek/test";
const LIDARR: &str = "/api/admin/lidarr/test";
const NTFY_TOKEN_REFUSED: &str =
    "ntfy refused the access token. Check it, or clear it if your ntfy server needs no sign-in.";
const DISCORD_REFUSED: &str = "Discord refused the webhook. Copy it again from the channel's settings.";

fn test_app(settings: AppSettings) -> (AppState, App) {
    let state = AppState::for_tests(settings);
    (state.clone(), app(state))
}

async fn post(app: &App, uri: &str, body: Option<Value>) -> Reply {
    let text = body.map(|body| body.to_string());
    admin_write(app, Method::POST, uri, text.as_deref()).await
}

/// A server answering every request with `status`.
async fn answering(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status))
        .mount(&server)
        .await;
    server
}

/// A contract fixture from `octo/wwwroot/admin/tests/fixtures/contract/`.
fn fixture(name: &str) -> Value {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../octo/wwwroot/admin/tests/fixtures/contract")
        .join(name);
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

/// True when `actual` has exactly the fixture's fields and values, where the fixture's string
/// `"<any>"` matches any string.
fn fixture_matches(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::String(_), Value::String(wildcard)) if wildcard == "<any>" => true,
        (Value::Object(got), Value::Object(want)) => {
            got.len() == want.len()
                && want
                    .iter()
                    .all(|(key, value)| got.get(key).is_some_and(|found| fixture_matches(found, value)))
        }
        (Value::Array(got), Value::Array(want)) => {
            got.len() == want.len()
                && got
                    .iter()
                    .zip(want)
                    .all(|(found, value)| fixture_matches(found, value))
        }
        _ => actual == expected,
    }
}

fn assert_fixture(actual: &Value, name: &str) {
    let expected = fixture(name);
    assert!(
        fixture_matches(actual, &expected),
        "{name}\nactual:   {actual}\nexpected: {expected}"
    );
}

fn saved_notifications(notifications: NotificationSettings) -> AppSettings {
    AppSettings {
        notifications,
        ..Default::default()
    }
}

// ---- notifications (T-R7a to T-R7g) ------------------------------------------------------------

/// T-R7a. Fails without the change because the route ignores the body and answers "not
/// configured" with no `words`.
#[tokio::test]
async fn a_typed_ntfy_topic_is_tested_with_nothing_saved() {
    let ntfy = answering(200).await;
    let (_, app) = test_app(AppSettings::default());

    let reply = post(
        &app,
        NOTIFY,
        Some(json!({ "ntfyUrl": format!("{}/octo", ntfy.uri()) })),
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let answer = reply.json();
    assert_eq!(answer["results"][0]["sink"], "ntfy");
    assert_eq!(answer["results"][0]["detail"], "delivered");
    assert_eq!(answer["results"][0]["words"], "ntfy: sent. Check your phone.");
    assert_eq!(answer["results"][1]["words"], "Discord: not set up.");
    assert!(answer["words"].is_null());
    assert_eq!(received(&ntfy).await.len(), 1);
}

/// T-R7b (guard): no body tests the saved values, as a stale tab sends.
#[tokio::test]
async fn no_body_tests_the_saved_values() {
    let ntfy = answering(200).await;
    let (_, app) = test_app(saved_notifications(NotificationSettings {
        ntfy_url: format!("{}/octo", ntfy.uri()),
        ..Default::default()
    }));

    let answer = post(&app, NOTIFY, None).await.json();

    assert_eq!(answer["results"][0]["ok"], true);
    assert_eq!(answer["results"][0]["words"], "ntfy: sent. Check your phone.");
    assert_eq!(received(&ntfy).await.len(), 1);
}

/// T-R7c. Fails without the change because the body is ignored, so no 400 is answered.
#[tokio::test]
async fn the_saved_token_follows_the_saved_address_only() {
    let ntfy = answering(200).await;
    let saved_url = format!("{}/octo", ntfy.uri());
    let (_, app) = test_app(saved_notifications(NotificationSettings {
        ntfy_url: saved_url.clone(),
        ntfy_token: "tk_saved".into(),
        ..Default::default()
    }));

    let mixed = format!("{SECRET_PLACEHOLDER}x");
    let reply = post(
        &app,
        NOTIFY,
        Some(json!({ "ntfyUrl": saved_url, "ntfyToken": mixed })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text(), r#"{"error":"Retype the whole ntfy access token."}"#);

    let elsewhere = json!({ "ntfyUrl": "http://127.0.0.1:9/octo", "ntfyToken": SECRET_PLACEHOLDER });
    let reply = post(&app, NOTIFY, Some(elsewhere)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.text(),
        r#"{"error":"Retype the ntfy access token for the new address."}"#
    );
    assert!(received(&ntfy).await.is_empty(), "nothing was sent");

    let same = json!({ "ntfyUrl": saved_url, "ntfyToken": SECRET_PLACEHOLDER });
    let answer = post(&app, NOTIFY, Some(same)).await.json();
    assert_eq!(answer["results"][0]["ok"], true);
    let sent = received(&ntfy).await;
    assert_eq!(
        sent[0].headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer tk_saved")
    );
}

/// T-R7d. Fails without the change because there is no top `words`.
#[tokio::test]
async fn both_blank_says_to_add_one_first() {
    let (_, app) = test_app(saved_notifications(NotificationSettings {
        ntfy_url: "http://127.0.0.1:9/octo".into(),
        ..Default::default()
    }));

    let answer = post(&app, NOTIFY, Some(json!({}))).await.json();

    assert_eq!(answer["words"], "Add an ntfy topic or a Discord webhook first.");
    assert_eq!(answer["results"][0]["words"], "ntfy: not set up.");
    assert_eq!(answer["results"][1]["words"], "Discord: not set up.");
}

/// T-R7e. Fails without the change because there are no `words`.
#[tokio::test]
async fn each_refusal_has_its_words_and_none_holds_a_status_code() {
    let cases = [
        (Some(401), NTFY_TOKEN_REFUSED, DISCORD_REFUSED),
        (Some(403), NTFY_TOKEN_REFUSED, DISCORD_REFUSED),
        (
            Some(404),
            "ntfy has no such topic. Check the address.",
            DISCORD_REFUSED,
        ),
        (
            None,
            "Octo can't reach ntfy. Check the address.",
            "Octo can't reach Discord. Check the webhook address.",
        ),
    ];
    for (status, ntfy_words, discord_words) in cases {
        let server = match status {
            Some(status) => Some(answering(status).await),
            None => None,
        };
        let base = match &server {
            Some(server) => server.uri(),
            None => format!("http://{}", refused_address()),
        };
        let (_, app) = test_app(AppSettings::default());
        let body = json!({
            "ntfyUrl": format!("{base}/octo"),
            "discordWebhookUrl": format!("{base}/api/webhooks/1/abc"),
        });

        let answer = post(&app, NOTIFY, Some(body)).await.json();

        assert_eq!(answer["results"][0]["words"], ntfy_words, "{status:?}");
        assert_eq!(answer["results"][1]["words"], discord_words, "{status:?}");
        for result in answer["results"].as_array().expect("results") {
            let words = result["words"].as_str().expect("words");
            let digits = words
                .as_bytes()
                .windows(3)
                .any(|w| w.iter().all(u8::is_ascii_digit));
            assert!(!digits, "{words}");
        }
    }
}

/// T-R7f. Fails without the change because the saved webhook is tested instead.
#[tokio::test]
async fn a_left_out_webhook_is_blank_and_the_placeholder_means_the_saved_one() {
    let discord = answering(204).await;
    let (_, app) = test_app(saved_notifications(NotificationSettings {
        discord_webhook_url: format!("{}/api/webhooks/1/abc", discord.uri()),
        ..Default::default()
    }));

    let answer = post(&app, NOTIFY, Some(json!({ "ntfyUrl": "" }))).await.json();
    assert_eq!(answer["results"][1]["words"], "Discord: not set up.");
    assert!(received(&discord).await.is_empty());

    let kept = json!({ "discordWebhookUrl": SECRET_PLACEHOLDER });
    let answer = post(&app, NOTIFY, Some(kept)).await.json();
    assert_eq!(answer["results"][1]["words"], "Discord: sent. Check the channel.");
    assert_eq!(received(&discord).await.len(), 1);
}

/// T-R7g: the answer `test-notification.json` holds. Fails without the change because the
/// answer has no `words`.
#[tokio::test]
async fn the_notification_answer_matches_its_fixture() {
    let ntfy = answering(200).await;
    let (_, app) = test_app(AppSettings::default());

    let answer = post(
        &app,
        NOTIFY,
        Some(json!({ "ntfyUrl": format!("{}/octo", ntfy.uri()) })),
    )
    .await
    .json();

    assert_fixture(&answer, "test-notification.json");
}

// ---- Lidarr (T-R8a to T-R8e, T-R8l) --------------------------------------------------------------

/// One Lidarr test's refusal.
async fn lidarr_refusal(app: &App, body: Value) -> Value {
    let reply = post(app, LIDARR, Some(body)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    reply.json()
}

/// T-R8a to T-R8e and the unreachable fixture. Fails without the change because the answer has
/// no `kind` and its `error` is the client's internal text.
#[tokio::test]
async fn t_r8_lidarr_failures_have_their_kind_and_words() {
    let (_, app) = test_app(AppSettings::default());
    let refusing = answering(401).await;
    let html = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>Plex</html>"))
        .mount(&html)
        .await;
    let broken = answering(500).await;
    let closed = format!("http://{}", refused_address());

    let cases = [
        (
            json!({ "baseUrl": refusing.uri(), "apiKey": "k" }),
            "keyRefused",
            "Lidarr refused this API key. Copy it again from Settings, General, Security in Lidarr.",
        ),
        (
            json!({ "baseUrl": "lidarr:8686", "apiKey": "k" }),
            "badAddress",
            "Start the address with http:// or https://.",
        ),
        (
            json!({ "baseUrl": closed, "apiKey": "k" }),
            "unreachable",
            "Nothing answered at that address. Use the address you open Lidarr at, such as http://192.168.1.10:8686.",
        ),
        (
            json!({ "baseUrl": html.uri(), "apiKey": "k" }),
            "notLidarr",
            "Something answered, but it isn't Lidarr. Check the address and port.",
        ),
        (
            json!({ "baseUrl": broken.uri(), "apiKey": "k" }),
            "serverError",
            "Lidarr had an error. Check Lidarr's own log, then try again.",
        ),
        (json!({}), "missing", "Add Lidarr's address and API key first."),
    ];
    for (body, kind, words) in cases {
        let answer = lidarr_refusal(&app, body).await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["kind"], kind);
        assert_eq!(answer["error"], words, "{kind}");
        let error = answer["error"].as_str().expect("error");
        assert!(!error.contains("URI") && !error.contains("HTTP "), "{error}");
    }

    let answer = lidarr_refusal(&app, json!({ "baseUrl": closed, "apiKey": "k" })).await;
    assert_fixture(&answer, "lidarr-test-unreachable.json");
}

// ---- Navidrome (T-R8h, T-R8i, T-R8l) ---------------------------------------------------------------

/// A Navidrome whose ping answers as Navidrome 0.53.3 does without credentials, and whose sign-in
/// answers `login`.
async fn navidrome(login: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    let ping = json!({ "subsonic-response": {
        "status": "failed",
        "version": "1.16.1",
        "type": "navidrome",
        "serverVersion": "0.53.3 (13af8ed4)",
        "openSubsonic": true,
        "error": { "code": 10, "message": "Missing required parameter \"u\"" },
    }});
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ping))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(login)
        .mount(&server)
        .await;
    server
}

fn signed_in(is_admin: bool) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_json(json!({ "username": "admin", "isAdmin": is_admin, "token": "t" }))
}

fn navidrome_body(url: &str, username: &str, password: &str) -> Value {
    json!({ "url": url, "adminUsername": username, "adminPassword": password })
}

/// T-R8h. Fails without the change because the route does not exist (404).
#[tokio::test]
async fn t_r8h_navidrome_checks_answer_in_plain_words() {
    let (_, app) = test_app(AppSettings::default());

    let server = navidrome(signed_in(true)).await;
    let answer = post(&app, NAVIDROME, Some(navidrome_body(&server.uri(), "", "")))
        .await
        .json();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["version"], "0.53.3");
    assert_eq!(answer["message"], "Connected to Navidrome 0.53.3.");
    assert_eq!(
        answer["checks"],
        json!([{ "state": "ok", "text": "Navidrome answers at this address." }])
    );

    let answer = post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&server.uri(), "admin", "pw")),
    )
    .await
    .json();
    assert_eq!(answer["ok"], true);
    assert_eq!(
        answer["checks"][1]["text"],
        "Signed in as admin, a Navidrome admin."
    );

    let server = navidrome(signed_in(false)).await;
    let answer = post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&server.uri(), "admin", "pw")),
    )
    .await
    .json();
    assert_eq!(
        answer["checks"][1]["text"],
        "That account isn't a Navidrome admin."
    );
    assert_fixture(&answer, "navidrome-test.json");

    let server = navidrome(ResponseTemplate::new(401)).await;
    let answer = post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&server.uri(), "admin", "pw")),
    )
    .await
    .json();
    assert_eq!(answer["ok"], false);
    assert!(answer["message"].is_null());
    assert_eq!(
        answer["checks"][1],
        json!({ "state": "fail", "text": "That username or password is wrong." })
    );

    let server = navidrome(ResponseTemplate::new(429)).await;
    let answer = post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&server.uri(), "admin", "pw")),
    )
    .await
    .json();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["checks"][1]["state"], "warn");
    assert_eq!(
        answer["checks"][1]["text"],
        "Navidrome is limiting sign-ins. Wait half a minute and test again."
    );

    let other = answering(404).await;
    let answer = post(&app, NAVIDROME, Some(navidrome_body(&other.uri(), "admin", "pw")))
        .await
        .json();
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["checks"],
        json!([{ "state": "fail", "text": "Something answered, but it isn't Navidrome. Check the address and port." }])
    );

    let closed = format!("http://{}", refused_address());
    let answer = post(&app, NAVIDROME, Some(navidrome_body(&closed, "admin", "pw")))
        .await
        .json();
    assert_eq!(
        answer["checks"],
        json!([{ "state": "fail", "text": NAVIDROME_UNREACHABLE }])
    );
    assert!(answer["version"].is_null());
}

/// T-R8h, the placeholder rule. Fails without the change because the route does not exist.
#[tokio::test]
async fn t_r8h_the_saved_navidrome_password_follows_the_saved_address_and_user() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/ping"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({ "subsonic-response": { "status": "failed", "type": "navidrome", "serverVersion": "0.53.3" } }),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .and(body_json(json!({ "username": "admin", "password": "saved-pw" })))
        .respond_with(signed_in(true))
        .mount(&server)
        .await;
    let (_, app) = test_app(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("saved-pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });

    let body = navidrome_body(&format!("{}/", server.uri()), "admin", SECRET_PLACEHOLDER);
    let answer = post(&app, NAVIDROME, Some(body)).await.json();
    assert_eq!(answer["checks"][1]["state"], "ok", "{answer}");

    let refused =
        r#"{"ok":false,"error":"Retype the Navidrome admin password for the new address or user name."}"#;
    for body in [
        navidrome_body(&server.uri(), "someone", SECRET_PLACEHOLDER),
        navidrome_body("http://127.0.0.1:9", "admin", SECRET_PLACEHOLDER),
    ] {
        let reply = post(&app, NAVIDROME, Some(body)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.text(), refused);
    }
}

/// T-R8i. Fails without the change because the route does not exist; with it, a test that
/// counted a refusal or kept the sign-in would fail here.
#[tokio::test]
async fn t_r8i_the_navidrome_test_keeps_nothing_and_counts_nothing() {
    let (state, app) = test_app(AppSettings::default());

    let refusing = navidrome(ResponseTemplate::new(401)).await;
    post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&refusing.uri(), "admin", "wrong")),
    )
    .await;
    let server = navidrome(signed_in(true)).await;
    let answer = post(
        &app,
        NAVIDROME,
        Some(navidrome_body(&server.uri(), "admin", "pw")),
    )
    .await
    .json();
    assert_eq!(answer["ok"], true);

    assert!(state.sign_in_throttle.is_empty());
    assert!(!state.navidrome_identity.has_admin_identity());
    assert!(state.navidrome_identity.get_scan_auth().is_none());
}

// ---- Soulseek (T-R8f, T-R8g, T-R8l) ----------------------------------------------------------------

/// An slskd that signs in `octo` with `pw` and is logged in to Soulseek as `octo-user` when
/// `logged_in`.
async fn slskd(logged_in: bool) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v0/session"))
        .and(body_json(json!({ "username": "octo", "password": "pw" })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "token": "jwt", "expires": 4_102_444_800_i64 })),
        )
        .mount(&server)
        .await;
    let application = json!({
        "server": { "isConnected": true, "isLoggedIn": logged_in, "state": "Connected, LoggedIn" },
        "user": { "username": "octo-user" },
    });
    Mock::given(method("GET"))
        .and(path("/api/v0/application"))
        .and(header("authorization", "Bearer jwt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(application))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v0/application"))
        .respond_with(ResponseTemplate::new(401))
        .with_priority(2)
        .mount(&server)
        .await;
    server
}

fn soulseek_body(base: &str, username: &str, password: &str) -> Value {
    json!({ "baseUrl": base, "username": username, "password": password })
}

/// T-R8f and the fixture. Fails without the change because the route does not exist.
#[tokio::test]
async fn t_r8f_soulseek_checks_answer_in_plain_words() {
    let (_, app) = test_app(AppSettings::default());

    let server = slskd(true).await;
    let answer = post(&app, SOULSEEK, Some(soulseek_body(&server.uri(), "octo", "pw")))
        .await
        .json();
    assert_fixture(&answer, "soulseek-test.json");

    let answer = post(
        &app,
        SOULSEEK,
        Some(soulseek_body(&server.uri(), "octo", "wrong")),
    )
    .await
    .json();
    assert_eq!(answer["ok"], false);
    assert!(answer["message"].is_null());
    assert_eq!(
        answer["checks"].as_array().map(Vec::len),
        Some(2),
        "no third check"
    );
    assert_eq!(
        answer["checks"][1]["text"],
        "slskd refused this user name and password. They are slskd's web sign-in, not your Soulseek account."
    );

    let away = slskd(false).await;
    let answer = post(&app, SOULSEEK, Some(soulseek_body(&away.uri(), "octo", "pw")))
        .await
        .json();
    assert_eq!(answer["ok"], true);
    assert!(answer["message"].is_null());
    assert_eq!(answer["checks"][2]["state"], "warn");

    let closed = format!("http://{}", refused_address());
    let answer = post(&app, SOULSEEK, Some(soulseek_body(&closed, "octo", "pw")))
        .await
        .json();
    assert_eq!(answer["checks"].as_array().map(Vec::len), Some(1));
    assert_eq!(answer["checks"][0]["state"], "fail");
}

/// T-R8g. Fails without the change because the route does not exist.
#[tokio::test]
async fn t_r8g_the_saved_slskd_password_follows_the_saved_address_and_user() {
    let server = slskd(true).await;
    let (_, app) = test_app(AppSettings {
        soulseek: SoulseekSettings {
            base_url: Some(server.uri()),
            username: Some("octo".into()),
            password: Some("pw".into()),
            ..Default::default()
        },
        ..Default::default()
    });

    let answer = post(
        &app,
        SOULSEEK,
        Some(soulseek_body(&server.uri(), "octo", SECRET_PLACEHOLDER)),
    )
    .await
    .json();
    assert_eq!(answer["message"], "slskd is ready.", "{answer}");

    let refused = r#"{"ok":false,"error":"Retype the slskd password for the new address or user name."}"#;
    for body in [
        soulseek_body(&server.uri(), "someone", SECRET_PLACEHOLDER),
        soulseek_body("http://127.0.0.1:9", "octo", SECRET_PLACEHOLDER),
    ] {
        let reply = post(&app, SOULSEEK, Some(body)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.text(), refused);
    }
}
