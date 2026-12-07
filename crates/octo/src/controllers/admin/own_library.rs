//! Octo's own library on the dashboard: its state and card, its reports, a check now, the
//! accept-root flow and the rebuild of a damaged database. Behind the same guard as the rest of
//! `/api/admin`; every write needs `X-Octo-Admin`.

use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;

use super::plumbing::{error_json, ok, query_value};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::gate::Target;
use crate::services::own_library::card::{Expect, WaitingWork};
use crate::services::own_library::kinds::ReportKind;
use crate::services::own_library::service::{AcceptAsk, Refusal};

/// Reports one answer lists at most (the store keeps 50 of each kind).
pub const REPORT_LIMIT: usize = 50;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/own-library/status", get(status))
        .route("/api/admin/own-library/report", get(report))
        .route("/api/admin/own-library/scan", post(scan))
        .route("/api/admin/own-library/accept-root", post(accept_root))
        .route("/api/admin/own-library/rebuild", post(rebuild))
        .route("/api/admin/own-library/retry", post(retry))
}

fn refused(refusal: &Refusal) -> Response {
    error_json(refusal.status_code(), &refusal.words())
}

/// Collects waiting work counts, measured closed durations, and persisted waiting-work store
/// health for the dashboard status card without performing any I/O.
pub(crate) fn waiting_work_snapshot(state: &AppState) -> WaitingWork {
    let gate = &state.placement_gate;
    WaitingWork {
        queue: state.track_acquisition_queue.parked_summary(),
        probe_tickets: [gate.parked(Target::MusicRoot), gate.parked(Target::Pool)],
        last_answers: [
            gate.last_answer(Target::MusicRoot),
            gate.last_answer(Target::Pool),
        ],
        closed_ms: [
            gate.current_outage(Target::MusicRoot)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            gate.current_outage(Target::Pool)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        ],
        parked_store: state.gate_parked_store.status(),
        album_walks: state.album_walks.status(),
    }
}

/// `GET status`: on or off, the library's state, the store's facts and the card.
async fn status(State(state): State<AppState>) -> Response {
    let waiting = waiting_work_snapshot(&state);
    ok(&state.own_library.status_with_waiting(Some(&waiting)).await)
}

/// `GET report?kind=unreadable&limit=1`: the newest reports of one kind, newest first.
async fn report(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(kind) = query_value(query.as_deref(), "kind").and_then(|kind| ReportKind::parse(&kind)) else {
        let kinds: Vec<&str> = ReportKind::ALL.iter().map(|kind| kind.name()).collect();
        return error_json(
            StatusCode::BAD_REQUEST,
            &format!("Name a report: {}.", kinds.join(", ")),
        );
    };
    let limit = query_value(query.as_deref(), "limit")
        .and_then(|limit| limit.parse::<usize>().ok())
        .unwrap_or(10)
        .clamp(1, REPORT_LIMIT);
    match state.own_library.reports(kind, limit).await {
        Ok(reports) => ok(&json!({ "reports": reports })),
        Err(refusal) => refused(&refusal),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ScanAsk {
    #[serde(default)]
    full: bool,
}

/// `POST scan` `{"full": false}`: a whole check now; `full` reads every file again.
async fn scan(State(state): State<AppState>, body: Bytes) -> Response {
    let ask = if body.is_empty() {
        ScanAsk::default()
    } else {
        match serde_json::from_slice::<ScanAsk>(&body) {
            Ok(ask) => ask,
            Err(_) => {
                return error_json(
                    StatusCode::BAD_REQUEST,
                    r#"Send {"full": false} or {"full": true}."#,
                );
            }
        }
    };
    match state.own_library.scan(ask.full) {
        Ok(()) => ok(&json!({ "asked": true })),
        Err(refusal) => refused(&refusal),
    }
}

#[derive(Debug, Deserialize)]
struct AcceptBody {
    mode: String,
    expect: Option<Expect>,
}

/// `POST accept-root`: `{"mode": "preview"}` checks the folder and shows its counts;
/// `{"mode": "apply", "expect": {..}}` makes it the library while it still shows those counts.
async fn accept_root(State(state): State<AppState>, body: Bytes) -> Response {
    let Ok(asked) = serde_json::from_slice::<AcceptBody>(&body) else {
        return error_json(
            StatusCode::BAD_REQUEST,
            r#"Send {"mode": "preview"} or {"mode": "apply", "expect": {..}}."#,
        );
    };
    let ask = match (asked.mode.as_str(), asked.expect) {
        ("preview", _) => AcceptAsk::Preview,
        ("apply", Some(expect)) => AcceptAsk::Apply(expect.into()),
        ("apply", None) => return refused(&Refusal::NoCounts),
        _ => return error_json(StatusCode::BAD_REQUEST, r#"The mode is "preview" or "apply"."#),
    };
    match state.own_library.accept(ask) {
        Ok(()) => ok(&json!({ "asked": true })),
        Err(refusal) => refused(&refusal),
    }
}

/// `POST rebuild`: a damaged database is moved aside and the folder indexed again.
async fn rebuild(State(state): State<AppState>) -> Response {
    match state.own_library.rebuild().await {
        Ok(()) => ok(&json!({ "rebuilt": true })),
        Err(refusal) => refused(&refusal),
    }
}

/// `POST retry`: retries opening the library database after an initial open error.
async fn retry(State(state): State<AppState>) -> Response {
    match state.own_library.retry_open().await {
        Ok(()) => ok(&json!({ "retried": true })),
        Err(refusal) => refused(&refusal),
    }
}
