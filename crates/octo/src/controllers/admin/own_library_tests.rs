use axum::http::{Method, StatusCode};
use octo_core::settings::AppSettings;

use super::test_app::{app, send};
use crate::app::AppState;
use crate::services::own_library::service::service_kit::{MUSIC, ServiceKit, Setup};
use crate::services::own_library::test_kit::song;

const ADMIN: (&str, &str) = ("X-Octo-Admin", "1");

#[tokio::test]
async fn while_off_status_answers_and_every_action_says_it_is_off() {
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = app((*_guarded_state).clone());
    let status = send(&app, Method::GET, "/api/admin/own-library/status", &[], None).await;
    assert_eq!(status.status, StatusCode::OK);
    let body = status.json();
    assert_eq!(body["enabled"], false);
    assert_eq!(body["card"]["tone"], "off");
    assert_eq!(body["card"]["headline"], "Off");

    for (method, uri, json) in [
        (
            Method::POST,
            "/api/admin/own-library/scan",
            Some(r#"{"full":false}"#),
        ),
        (
            Method::POST,
            "/api/admin/own-library/accept-root",
            Some(r#"{"mode":"preview"}"#),
        ),
        (Method::POST, "/api/admin/own-library/rebuild", None),
        (Method::GET, "/api/admin/own-library/report?kind=unreadable", None),
    ] {
        let reply = send(&app, method, uri, &[ADMIN], json).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{uri}");
        assert_eq!(
            reply.json()["error"],
            "Octo's own library is off. Turn it on under Library folder."
        );
    }
}

#[tokio::test]
async fn a_write_without_the_admin_header_is_refused() {
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = app((*_guarded_state).clone());
    let reply = send(&app, Method::POST, "/api/admin/own-library/scan", &[], Some("{}")).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn bad_asks_get_a_400_that_says_what_to_send() {
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = app((*_guarded_state).clone());
    let nameless = send(
        &app,
        Method::GET,
        "/api/admin/own-library/report?kind=nope",
        &[],
        None,
    )
    .await;
    assert_eq!(nameless.status, StatusCode::BAD_REQUEST);
    assert!(
        nameless.json()["error"]
            .as_str()
            .expect("words")
            .contains("unreadable, raw-cut")
    );

    for body in ["not json", r#"{"mode":"later"}"#, r#"{"mode":"apply"}"#] {
        let reply = send(
            &app,
            Method::POST,
            "/api/admin/own-library/accept-root",
            &[ADMIN],
            Some(body),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}");
    }
    let no_counts = send(
        &app,
        Method::POST,
        "/api/admin/own-library/accept-root",
        &[ADMIN],
        Some(r#"{"mode":"apply"}"#),
    )
    .await;
    assert_eq!(
        no_counts.json()["error"],
        "Send the counts you confirmed, so Octo applies only what you saw."
    );
    let scan = send(
        &app,
        Method::POST,
        "/api/admin/own-library/scan",
        &[ADMIN],
        Some(r#"{"full":"yes"}"#),
    )
    .await;
    assert_eq!(scan.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_running_library_answers_its_card_reports_and_actions() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/a.flac", &song("a", "A", "X", 1));
    fs.put("A/bad.flac", "unreadable");
    kit.apply().await;
    kit.wholes(1).await;
    let app = app(kit.state.clone());

    let status = send(&app, Method::GET, "/api/admin/own-library/status", &[], None)
        .await
        .json();
    assert_eq!(status["enabled"], true);
    assert_eq!(status["mode"], "octo");
    assert_eq!(status["library"]["mounted"], "proven");
    assert_eq!(status["card"]["headline"], "Up to date");
    assert_eq!(status["store"]["state"].as_str().map(str::is_empty), Some(false));

    let report = send(
        &app,
        Method::GET,
        "/api/admin/own-library/report?kind=unreadable&limit=0",
        &[],
        None,
    )
    .await;
    assert_eq!(report.status, StatusCode::OK);
    let reports = report.json()["reports"].as_array().expect("a list").clone();
    assert_eq!(reports.len(), 1, "a limit under 1 lists one");
    assert_eq!(reports[0]["kind"], "unreadable");
    assert!(reports[0]["createdUtc"].is_i64());
    assert_eq!(reports[0]["body"]["files"][0]["path"], "A/bad.flac");

    let scan = send(
        &app,
        Method::POST,
        "/api/admin/own-library/scan",
        &[ADMIN],
        Some(r#"{"full":true}"#),
    )
    .await;
    assert_eq!(
        (scan.status, scan.json()["asked"].clone()),
        (StatusCode::OK, serde_json::json!(true))
    );
    kit.wholes(2).await;
    let preview = send(
        &app,
        Method::POST,
        "/api/admin/own-library/accept-root",
        &[ADMIN],
        Some(r#"{"mode":"preview"}"#),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK);
    kit.wholes(3).await;
    let apply = send(
        &app,
        Method::POST,
        "/api/admin/own-library/accept-root",
        &[ADMIN],
        Some(r#"{"mode":"apply","expect":{"filesHere":2,"knownFound":2,"known":2}}"#),
    )
    .await;
    assert_eq!(
        apply.status,
        StatusCode::CONFLICT,
        "a proven root has nothing to accept"
    );
    let rebuild = send(
        &app,
        Method::POST,
        "/api/admin/own-library/rebuild",
        &[ADMIN],
        None,
    )
    .await;
    assert_eq!(rebuild.status, StatusCode::CONFLICT);
    assert_eq!(
        rebuild.json()["error"],
        "Only a damaged library database is rebuilt; this one is fine."
    );
    kit.stop().await;
}
