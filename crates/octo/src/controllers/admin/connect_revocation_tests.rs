//! Octo Connect streams end the moment a sign-in does, through the real routes: revoking an API
//! key, turning an account off, resetting its password and deleting it. Each stream signed in
//! another way, or by another person, stays open.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::test_app::{Reply, app, send};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;

struct Octo {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

fn octo() -> Octo {
    let dir = tempfile::tempdir().expect("tempdir");
    let settings = AppSettings {
        server: ServerSettings {
            mode: ServerMode::Octo,
            ..Default::default()
        },
        subsonic: SubsonicSettings {
            url: None,
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            sign_in: Some("required".to_string()),
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    let app = app((*state).clone());
    Octo {
        state,
        app,
        _dir: dir,
    }
}

async fn admin(app: &App, method: Method, uri: &str, body: Option<Value>, cookie: Option<&str>) -> Reply {
    let mut headers = vec![("X-Octo-Admin", "1")];
    if let Some(cookie) = cookie {
        headers.push(("Cookie", cookie));
    }
    let body = body.map(|b| b.to_string());
    send(app, method, uri, &headers, body.as_deref()).await
}

async fn account(app: &App, cookie: &str, name: &str, password: &str) -> String {
    let reply = admin(
        app,
        Method::POST,
        "/api/admin/accounts",
        Some(json!({ "username": name, "password": password, "isAdmin": false })),
        Some(cookie),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply.json()["user"]["id"].as_str().expect("an id").to_string()
}

/// Opens a device's event stream signed in with `query`.
async fn open(app: &App, query: &str, device: &str) -> Body {
    let request = Request::builder()
        .uri(format!("/rest/octoConnectEvents?{query}&v=1.16.1&c=test&f=json"))
        .header("X-Octo-Device-Id", device)
        .body(Body::empty())
        .expect("a request");
    let response = app.clone().oneshot(request).await.expect("answered");
    let kind = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert_eq!(kind, "text/event-stream", "{query}");
    response.into_body()
}

/// The next event's name, or None when the stream ended or stayed quiet for five seconds.
async fn next_event(body: &mut Body) -> Option<String> {
    loop {
        let frame = match tokio::time::timeout(Duration::from_secs(5), body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            _ => return None,
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Some(name) = text.lines().find_map(|l| l.strip_prefix("event: ")) {
            return Some(name.to_string());
        }
    }
}

async fn ends_revoked(body: &mut Body) -> bool {
    loop {
        match next_event(body).await.as_deref() {
            Some("revoked") => return true,
            Some(_) => continue,
            None => return false,
        }
    }
}

#[tokio::test]
async fn every_way_a_sign_in_ends_closes_its_connect_streams() {
    let f = octo();
    let boot = admin(
        &f.app,
        Method::POST,
        "/api/admin/accounts/bootstrap",
        Some(json!({ "username": "owner", "password": "OwnerSecret1" })),
        None,
    )
    .await;
    assert_eq!(boot.status, StatusCode::OK, "{}", boot.text());
    let cookie = boot
        .header("set-cookie")
        .and_then(|c| c.split(';').next())
        .expect("a cookie")
        .to_string();
    let owner_id = boot.json()["user"]["id"].as_str().expect("an id").to_string();
    let alice = account(&f.app, &cookie, "alice", "AlicePassword1").await;
    let bob = account(&f.app, &cookie, "bob", "BobPassword1").await;
    let carol = account(&f.app, &cookie, "carol", "CarolPassword1").await;
    let key = admin(
        &f.app,
        Method::POST,
        &format!("/api/admin/accounts/{owner_id}/api-keys"),
        Some(json!({ "label": "Car" })),
        Some(&cookie),
    )
    .await
    .json()["apiKey"]
        .clone();
    let raw_key = key["rawKey"].as_str().expect("a key").to_string();
    let key_id = key["id"].as_str().expect("an id").to_string();

    let mut car = open(&f.app, &format!("apiKey={raw_key}"), "car").await;
    let mut phone = open(&f.app, "u=owner&p=OwnerSecret1", "phone").await;
    assert_eq!(next_event(&mut car).await.as_deref(), Some("snapshot"));
    assert_eq!(next_event(&mut phone).await.as_deref(), Some("snapshot"));
    assert_eq!(f.state.connect.open_streams(), 2);

    let revoked = admin(
        &f.app,
        Method::DELETE,
        &format!("/api/admin/accounts/{owner_id}/api-keys/{key_id}"),
        None,
        Some(&cookie),
    )
    .await;
    assert_eq!(revoked.status, StatusCode::OK, "{}", revoked.text());
    assert!(ends_revoked(&mut car).await, "revoking the key closes its stream");
    assert_eq!(f.state.connect.open_streams(), 1, "the password stream stays");

    let mut a = open(&f.app, "u=alice&p=AlicePassword1", "alice-phone").await;
    let off = admin(
        &f.app,
        Method::PUT,
        &format!("/api/admin/accounts/{alice}"),
        Some(json!({ "disabled": true })),
        Some(&cookie),
    )
    .await;
    assert_eq!(off.status, StatusCode::OK, "{}", off.text());
    assert!(
        ends_revoked(&mut a).await,
        "turning an account off closes its streams"
    );

    let mut b = open(&f.app, "u=bob&p=BobPassword1", "bob-phone").await;
    let reset = admin(
        &f.app,
        Method::POST,
        &format!("/api/admin/accounts/{bob}/password"),
        Some(json!({ "password": "BobNewPassword2" })),
        Some(&cookie),
    )
    .await;
    assert_eq!(reset.status, StatusCode::OK, "{}", reset.text());
    assert!(
        ends_revoked(&mut b).await,
        "a new password closes the old streams"
    );

    let mut c = open(&f.app, "u=carol&p=CarolPassword1", "carol-phone").await;
    let gone = admin(
        &f.app,
        Method::DELETE,
        &format!("/api/admin/accounts/{carol}"),
        None,
        Some(&cookie),
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.text());
    assert!(
        ends_revoked(&mut c).await,
        "deleting an account closes its streams"
    );

    assert_eq!(
        f.state.connect.open_streams(),
        1,
        "only the owner's phone is left"
    );
    drop(phone);
    f.state.accounts.close().await;
}
