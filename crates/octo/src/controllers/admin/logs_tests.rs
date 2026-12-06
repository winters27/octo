//! The Server log routes: the last lines, the clamp, the text for an issue and the sign-in.

use axum::http::StatusCode;
use octo_core::settings::AppSettings;

use super::*;
use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::{app, get};
use crate::logging::LogFile;

fn state_with(
    dir: &std::path::Path,
    sign_in: Option<&str>,
) -> (octo_gate_ticket::Guarded<AppState>, LogFile) {
    let log = LogFile::at(dir.join("server.log"));
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.to_path_buf()),
            sign_in: sign_in.map(str::to_string),
            log_file: Some(log.clone()),
            ..Default::default()
        },
    );
    (state, log)
}

#[tokio::test]
async fn the_logs_route_returns_the_last_lines_redacted() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (state, log) = state_with(dir.path(), None);
    for n in 0..5 {
        log.write_event(&format!("line {n}\n"));
    }
    log.write_event("call https://example.test/rest/ping?t=SecretRoute321&v=1\n");
    let reply = get(&app((*state).clone()), "/api/admin/logs?lines=3").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    let lines = body["lines"].as_array().expect("lines");
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], "line 3");
    assert_eq!(lines[1], "line 4");
    assert!(lines[2].as_str().expect("a line").contains("t=***"));
    assert!(!reply.text().contains("SecretRoute321"));
    assert_eq!(body["available"], true);
    assert_eq!(body["paused"], false);
}

#[tokio::test]
async fn a_state_without_a_log_file_says_so() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (state, _) = state_with(dir.path(), None);
    state.set_log_file(LogFile::off());
    let reply = get(&app((*state).clone()), "/api/admin/logs").await;
    let body = reply.json();
    assert_eq!(body["lines"].as_array().expect("lines").len(), 0);
    assert_eq!(body["available"], false);
    assert_eq!(body["paused"], true);
}

#[test]
fn lines_are_clamped() {
    assert_eq!(lines_wanted(None), DEFAULT_LINES);
    assert_eq!(lines_wanted(Some("0")), DEFAULT_LINES);
    assert_eq!(lines_wanted(Some("abc")), DEFAULT_LINES);
    assert_eq!(lines_wanted(Some("-4")), DEFAULT_LINES);
    assert_eq!(lines_wanted(Some("7")), 7);
    assert_eq!(lines_wanted(Some("5000")), MAX_LINES);
}

#[tokio::test]
async fn for_issue_is_scrubbed_and_keeps_only_warnings_and_errors_under_the_notice() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (state, log) = state_with(dir.path(), None);
    state.family_store.set_owner("marigold");
    log.write_event("2026-12-03T10:00:00.000Z  INFO octo::a: plain information\n");
    log.write_event(
        "2026-12-03T10:00:01.000Z  WARN octo::b: could not reach \"A Song\" for marigold at /x?t=abc\n",
    );
    log.write_event("2026-12-03T10:00:02.000Z ERROR octo::c: failed hard\n");
    let reply = get(&app((*state).clone()), "/api/admin/logs/for-issue").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let body = reply.json();
    let text = body["text"].as_str().expect("text");
    assert!(text.starts_with(FOR_ISSUE_NOTICE), "{text}");
    assert!(text.contains("WARN") && text.contains("ERROR"));
    assert!(!text.contains("plain information"));
    assert!(!text.contains("marigold"), "{text}");
    assert!(!text.contains("A Song") && !text.contains("t=abc"), "{text}");
    assert_eq!(body["hasLines"], true);
}

#[test]
fn for_issue_text_says_so_when_there_is_nothing_to_show() {
    assert_eq!(for_issue_text("", &[], &[]), (NO_WARNINGS.to_string(), false));
    assert_eq!(
        for_issue_text("2026-12-03T10:00:00.000Z  INFO octo::a: fine\n", &[], &[]),
        (NO_WARNINGS.to_string(), false)
    );
}

#[tokio::test]
async fn the_log_routes_need_a_sign_in() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let (state, _) = state_with(dir.path(), Some("required"));
    let router = app((*state).clone());
    for uri in ["/api/admin/logs", "/api/admin/logs/for-issue"] {
        let reply = get(&router, uri).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{uri}: {}", reply.text());
    }
}
