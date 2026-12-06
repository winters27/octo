//! The dashboard reads of the server's panic notes: the list and the status ingest what is
//! waiting, and a read that stops answers and leaves the server up.

use axum::http::StatusCode;
use octo_core::settings::AppSettings;

use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::{app, get};
use crate::services::crash_reports::server_panic::Note;

const LIST: &str = "/api/admin/crash-reports";
const STATUS: &str = "/api/admin/status";

fn state_in(dir: &std::path::Path) -> octo_gate_ticket::Guarded<AppState> {
    AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.to_path_buf()),
            ..Default::default()
        },
    )
}

fn put_note(state: &AppState, stem: &str, file: &str) {
    let pending = state.crash_reports.pending_dir();
    std::fs::create_dir_all(&pending).expect("the pending folder");
    let note = Note {
        schema: 1,
        thread: "main".into(),
        file: file.into(),
        line: 7,
        column: 3,
        message: "boom in a test".into(),
        tail: String::new(),
        version: "2026.12.02".into(),
        started_ms: 1_800_000_000_000 - 5_000,
        panicked_ms: 1_800_000_000_000,
    };
    std::fs::write(
        pending.join(format!("{stem}.json")),
        serde_json::to_vec(&note).expect("a note"),
    )
    .expect("a note file");
    state.server_panics.table().add_waiting(1);
}

#[tokio::test]
async fn the_admin_list_ingests_a_pending_note() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = state_in(dir.path());
    put_note(&state, "0000000000001-1-1", "crates/octo/src/a.rs");
    let router = app(state.clone());
    let reply = get(&router, LIST).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let view = reply.json();
    let groups = view["groups"].as_array().expect("groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["platform"], "server");
    assert_eq!(groups[0]["kind"], "panic");
    assert_eq!(state.server_panics.table().waiting(), 0);
}

#[tokio::test]
async fn status_leaves_crashes_out_after_a_join_error_and_the_server_keeps_answering() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = state_in(dir.path());
    put_note(&state, "0000000000001-1-1", "crates/octo/src/a.rs");
    state.server_panics.set_panic_on(Some("0000000000001-1-1"));
    let router = app(state.clone());

    let stopped = get(&router, STATUS).await;
    assert_eq!(stopped.status, StatusCode::OK, "{}", stopped.text());
    assert!(
        stopped.json().get("crashes").is_none(),
        "the page is up and crashes is left out"
    );
    let pending = state.crash_reports.pending_dir();
    assert!(
        pending.join("0000000000001-1-1.bad").is_file(),
        "the note being read was set aside"
    );

    state.server_panics.set_panic_on(None);
    put_note(&state, "0000000000002-1-1", "crates/octo/src/b.rs");
    let again = get(&router, STATUS).await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.json()["crashes"]["new"], 1, "the next read is fine");
}

#[tokio::test]
async fn the_admin_list_answers_503_when_a_read_stops() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let state = state_in(dir.path());
    put_note(&state, "0000000000001-1-1", "crates/octo/src/a.rs");
    state.server_panics.set_panic_on(Some("0000000000001-1-1"));
    let router = app(state.clone());
    let reply = get(&router, LIST).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["error"], super::UNREADABLE);
}
