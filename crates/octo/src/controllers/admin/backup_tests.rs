//! HTTP contract and recent sign-in gate tests for `/api/admin/backup/*`.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{TimeDelta, TimeZone, Utc};
use http_body_util::BodyExt;
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, SubsonicSettings};
use parking_lot::Mutex;
use serde_json::json;
use tower::ServiceExt;

use super::test_app::{Reply, admin_write, app, get, send};
use crate::app::{AppState, TestServices};

async fn fake_nav_handler(req: Request<Body>) -> Response {
    let path = req.uri().path().to_string();
    if path == "/auth/login" {
        return (
            [("content-type", "application/json")],
            json!({
                "id": "admin",
                "name": "admin",
                "username": "admin",
                "isAdmin": true,
                "token": "jwt-admin",
                "subsonicSalt": "s",
                "subsonicToken": "t",
            })
            .to_string(),
        )
            .into_response();
    }
    if path == "/api/user" {
        return (
            [("content-type", "application/json")],
            json!([{ "userName": "admin", "isAdmin": true }]).to_string(),
        )
            .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

async fn fake_navidrome_for_backup() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("local addr");
    let router = Router::new().fallback(fake_nav_handler);
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}

fn multipart_backup_body(boundary: &str, file_bytes: &[u8], passphrase: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"backup.octobkp\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(file_bytes);
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"passphrase\"\r\n\r\n{passphrase}\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    out
}

async fn post_multipart(
    router: &crate::http::pipeline::App,
    path: &str,
    headers: &[(&str, &str)],
    file_bytes: &[u8],
    passphrase: &str,
) -> Reply {
    let boundary = "octoBackupTestBoundary9876";
    let body = multipart_backup_body(boundary, file_bytes, passphrase);
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("X-Octo-Admin", "1")
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        );
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let response: Response = router
        .clone()
        .oneshot(builder.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("body bytes").to_bytes().to_vec();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: bytes,
    }
}

#[tokio::test]
async fn recent_sign_in_gate_enforces_15_minute_window_and_blocks_recovery_sessions() {
    let nav_url = fake_navidrome_for_backup().await;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"Backup":{"KeepSnapshots":7}}"#,
    )
    .expect("settings");

    let start = Utc.with_ymd_and_hms(2026, 12, 6, 10, 0, 0).unwrap();
    let now = Arc::new(Mutex::new(start));
    let clock = {
        let now = Arc::clone(&now);
        Clock::new(move || *now.lock())
    };

    let settings = AppSettings {
        subsonic: SubsonicSettings {
            url: Some(nav_url.clone()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            sign_in: Some("required".into()),
            config_dir: Some(dir.path().to_path_buf()),
            browse_sessions_clock: Some(clock),
            raw_settings: vec![("Subsonic:Url".into(), nav_url)],
            ..Default::default()
        },
    );
    let router = app((*state).clone());

    let admin_token = state.browse_sessions.create("admin");
    let recovery_token = state.browse_sessions.create_recovery();

    // 1. Fresh admin session (< 15 min) can download, preview, stage, and cancel.
    let dl = send(
        &router,
        Method::POST,
        "/api/admin/backup/download",
        &[("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", &admin_token)],
        Some(r#"{"passphrase":"my-secure-passphrase"}"#),
    )
    .await;
    assert_eq!(dl.status, StatusCode::OK, "{}", dl.text());
    assert_eq!(dl.header("content-type"), Some("application/octet-stream"));
    assert_eq!(dl.header("cache-control"), Some("no-store"));
    assert!(
        dl.header("content-disposition")
            .unwrap_or("")
            .contains(".octobkp")
    );
    let archive_bytes = dl.body.clone();

    let preview = post_multipart(
        &router,
        "/api/admin/backup/restore/preview",
        &[("X-Octo-Browse-Token", &admin_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text());
    let held = preview.json()["files"].to_string();
    assert!(held.contains("\"stream-choices.json\""), "{held}");
    assert_eq!(preview.json()["olderAndPartial"], false);

    let stage = post_multipart(
        &router,
        "/api/admin/backup/restore/stage",
        &[("X-Octo-Browse-Token", &admin_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(stage.status, StatusCode::OK, "{}", stage.text());
    assert!(stage.json().get("staged").is_some());

    let cancel = send(
        &router,
        Method::POST,
        "/api/admin/backup/restore/cancel",
        &[("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", &admin_token)],
        Some("{}"),
    )
    .await;
    assert_eq!(cancel.status, StatusCode::OK);
    assert_eq!(cancel.json()["cancelled"], true);

    // 2. Recovery session is refused with HTTP 403 on download, preview, and stage.
    let rec_dl = send(
        &router,
        Method::POST,
        "/api/admin/backup/download",
        &[("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", &recovery_token)],
        Some(r#"{"passphrase":"my-secure-passphrase"}"#),
    )
    .await;
    assert_eq!(rec_dl.status, StatusCode::FORBIDDEN);
    assert_eq!(
        rec_dl.json()["error"],
        "Sign in with your admin account to download or restore backups."
    );

    let rec_prev = post_multipart(
        &router,
        "/api/admin/backup/restore/preview",
        &[("X-Octo-Browse-Token", &recovery_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(rec_prev.status, StatusCode::FORBIDDEN);

    let rec_stage = post_multipart(
        &router,
        "/api/admin/backup/restore/stage",
        &[("X-Octo-Browse-Token", &recovery_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(rec_stage.status, StatusCode::FORBIDDEN);

    // 3. Advance session clock past 15 minutes -> HTTP 403 with `code: "reauth_required"`.
    *now.lock() = start + TimeDelta::minutes(16);

    let stale_dl = send(
        &router,
        Method::POST,
        "/api/admin/backup/download",
        &[("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", &admin_token)],
        Some(r#"{"passphrase":"my-secure-passphrase"}"#),
    )
    .await;
    assert_eq!(stale_dl.status, StatusCode::FORBIDDEN);
    assert_eq!(stale_dl.json()["code"], "reauth_required");

    let stale_prev = post_multipart(
        &router,
        "/api/admin/backup/restore/preview",
        &[("X-Octo-Browse-Token", &admin_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(stale_prev.status, StatusCode::FORBIDDEN);
    assert_eq!(stale_prev.json()["code"], "reauth_required");

    let stale_stage = post_multipart(
        &router,
        "/api/admin/backup/restore/stage",
        &[("X-Octo-Browse-Token", &admin_token)],
        &archive_bytes,
        "my-secure-passphrase",
    )
    .await;
    assert_eq!(stale_stage.status, StatusCode::FORBIDDEN);
    assert_eq!(stale_stage.json()["code"], "reauth_required");
}

#[tokio::test]
async fn sign_in_off_allows_backup_status_snapshot_download_and_dismiss_notice() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        dir.path().join("settings.json"),
        r#"{"Subsonic":{"Url":"http://nd:4533"}}"#,
    )
    .expect("settings");

    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    let router = app((*state).clone());

    let status = get(&router, "/api/admin/backup/status").await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.json()["snapshotEnabled"], true);
    assert_eq!(status.json()["keepSnapshots"], 7);

    let snap = admin_write(&router, Method::POST, "/api/admin/backup/snapshot", Some("{}")).await;
    assert_eq!(snap.status, StatusCode::OK, "{}", snap.text());
    assert!(snap.json()["snapshot"]["id"].as_str().is_some());

    let dl = admin_write(
        &router,
        Method::POST,
        "/api/admin/backup/download",
        Some(r#"{"passphrase":"sign-in-off-passphrase"}"#),
    )
    .await;
    assert_eq!(dl.status, StatusCode::OK, "{}", dl.text());

    let preview = post_multipart(
        &router,
        "/api/admin/backup/restore/preview",
        &[],
        &dl.body,
        "sign-in-off-passphrase",
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text());

    let dismiss = admin_write(
        &router,
        Method::POST,
        "/api/admin/backup/dismiss-notice",
        Some("{}"),
    )
    .await;
    assert_eq!(dismiss.status, StatusCode::OK);
    assert_eq!(dismiss.json()["dismissed"], false);
}
