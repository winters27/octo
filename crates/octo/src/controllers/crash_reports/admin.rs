//! The dashboard's Crashes page: the list, the detail, the downloads and the small changes a
//! person makes (viewed, opened on GitHub, the issue link, remove). The routes sit under
//! `/api/admin`, so the admin guard and the sign-in gate cover them with no registration.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use octo_core::common::details_scrub::mask_recovery_codes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{answer, refusal, text_file, with_store};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::crash_reports::model::{download_file_name, normalize_id};
use crate::services::crash_reports::store::{CrashStore, IssueChange};

/// A small JSON body: a time, or one link.
const SMALL_BODY: usize = 4 * 1024;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/crash-reports", get(list))
        .route(
            "/api/admin/crash-reports/viewed",
            post(viewed).layer(DefaultBodyLimit::max(SMALL_BODY)),
        )
        .route("/api/admin/crash-reports/{sig}", get(detail).delete(remove))
        .route("/api/admin/crash-reports/{sig}/reports/{id}", get(report_text))
        .route("/api/admin/crash-reports/{sig}/opened", post(opened))
        .route(
            "/api/admin/crash-reports/{sig}/issue",
            put(set_issue)
                .delete(clear_issue)
                .layer(DefaultBodyLimit::max(SMALL_BODY)),
        )
}

/// The signature in a path: sixteen lowercase hex characters, or nothing.
fn signature(raw: &str) -> Option<String> {
    (raw.len() == 16
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| raw.to_string())
}

/// `value` with the recovery code masked in every text it holds.
fn masked(value: Value, code: Option<&str>) -> Value {
    match value {
        Value::String(text) => Value::String(mask_recovery_codes(&text, code)),
        Value::Array(items) => Value::Array(items.into_iter().map(|item| masked(item, code)).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, item)| (key, masked(item, code)))
                .collect(),
        ),
        other => other,
    }
}

/// An answer as JSON with the recovery code masked: the store keeps reports from before the
/// code was masked on the way in.
fn masked_json(body: &impl Serialize, code: Option<&str>) -> Value {
    masked(serde_json::to_value(body).unwrap_or_default(), code)
}

fn not_here() -> Response {
    refusal(StatusCode::NOT_FOUND, "That crash is not here.")
}

/// `GET /api/admin/crash-reports`: the groups, newest report first, with how many are new, the
/// limits and the server's time.
pub async fn list(State(state): State<AppState>) -> Response {
    if let Err(words) = super::panics::ingest_pending(
        &state,
        crate::services::crash_reports::server_panic::IngestMode::Read,
    )
    .await
    {
        return refusal(StatusCode::SERVICE_UNAVAILABLE, &words);
    }
    match with_store(&state, CrashStore::list).await {
        Ok(view) => answer(StatusCode::OK, &view),
        Err(response) => response,
    }
}

/// How many groups are new, for the status answer; `None` when the store cannot answer.
pub async fn status_crashes(state: &AppState) -> Option<serde_json::Value> {
    super::panics::ingest_pending(
        state,
        crate::services::crash_reports::server_panic::IngestMode::Read,
    )
    .await
    .ok()?;
    let view = with_store(state, CrashStore::status).await.ok()?;
    serde_json::to_value(view).ok()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Viewed {
    up_to: i64,
}

/// `POST .../viewed`: the page has shown everything up to `upTo`. A time in the future would
/// hide what arrives later, so it is held at the store's own now.
pub async fn viewed(State(state): State<AppState>, body: Bytes) -> Response {
    let Ok(Viewed { up_to }) = serde_json::from_slice::<Viewed>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "upTo is missing.");
    };
    match with_store(&state, move |store| {
        let held = up_to.min(store.now_ms());
        store.viewed(held)
    })
    .await
    {
        Ok(viewed_at) => answer(StatusCode::OK, &json!({ "viewedAt": viewed_at })),
        Err(response) => response,
    }
}

/// `GET .../{sig}`: the group, the newest text kept and the issue draft made from both.
pub async fn detail(State(state): State<AppState>, Path(sig): Path<String>) -> Response {
    let Some(sig) = signature(&sig) else {
        return not_here();
    };
    let recovery = Arc::clone(&state.admin_recovery_code);
    match with_store(&state, move |store| Ok((store.detail(&sig)?, recovery.current()))).await {
        Ok((Some(detail), code)) => answer(StatusCode::OK, &masked_json(&detail, code.as_deref())),
        Ok((None, _)) => not_here(),
        Err(response) => response,
    }
}

/// `GET .../{sig}/reports/{id}`: one report's text as a download.
pub async fn report_text(State(state): State<AppState>, Path((sig, id)): Path<(String, String)>) -> Response {
    let (Some(sig), Some(id)) = (signature(&sig), normalize_id(&id)) else {
        return not_here();
    };
    let asked = sig.clone();
    let recovery = Arc::clone(&state.admin_recovery_code);
    match with_store(&state, move |store| {
        Ok((store.report_text(&asked, &id)?, recovery.current()))
    })
    .await
    {
        Ok((Some((text, received_at)), code)) => text_file(
            &download_file_name(&sig, received_at),
            mask_recovery_codes(&text, code.as_deref()),
        ),
        Ok((None, _)) => refusal(StatusCode::NOT_FOUND, "That report has no saved text."),
        Err(response) => response,
    }
}

/// `POST .../{sig}/opened`: the dashboard opened GitHub for this group.
pub async fn opened(State(state): State<AppState>, Path(sig): Path<String>) -> Response {
    let Some(sig) = signature(&sig) else {
        return not_here();
    };
    match with_store(&state, move |store| store.opened(&sig)).await {
        Ok(true) => answer(StatusCode::OK, &json!({ "opened": true })),
        Ok(false) => not_here(),
        Err(response) => response,
    }
}

#[derive(Deserialize)]
struct LinkBody {
    link: String,
}

/// `PUT .../{sig}/issue`: the issue a person pasted (a link on either repository, or a number).
pub async fn set_issue(State(state): State<AppState>, Path(sig): Path<String>, body: Bytes) -> Response {
    let Some(sig) = signature(&sig) else {
        return not_here();
    };
    let Ok(LinkBody { link }) = serde_json::from_slice::<LinkBody>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "link is missing.");
    };
    let recovery = Arc::clone(&state.admin_recovery_code);
    match with_store(&state, move |store| {
        Ok((store.set_issue(&sig, &link)?, recovery.current()))
    })
    .await
    {
        Ok((IssueChange::Set(issue), code)) => answer(
            StatusCode::OK,
            &masked_json(&json!({ "issue": issue }), code.as_deref()),
        ),
        Ok((IssueChange::NoGroup, _)) => not_here(),
        Ok((IssueChange::BadLink, _)) => refusal(
            StatusCode::BAD_REQUEST,
            "That is not an issue link. Paste the issue's address from GitHub, or its number.",
        ),
        Err(response) => response,
    }
}

/// `DELETE .../{sig}/issue`: forget the issue link.
pub async fn clear_issue(State(state): State<AppState>, Path(sig): Path<String>) -> Response {
    let Some(sig) = signature(&sig) else {
        return not_here();
    };
    match with_store(&state, move |store| store.clear_issue(&sig)).await {
        Ok(true) => answer(StatusCode::OK, &json!({ "cleared": true })),
        Ok(false) => not_here(),
        Err(response) => response,
    }
}

/// `DELETE .../{sig}`: remove the group and its texts.
pub async fn remove(State(state): State<AppState>, Path(sig): Path<String>) -> Response {
    let Some(sig) = signature(&sig) else {
        return not_here();
    };
    match with_store(&state, move |store| store.remove(&sig)).await {
        Ok(true) => answer(StatusCode::OK, &json!({ "removed": true })),
        Ok(false) => not_here(),
        Err(response) => response,
    }
}
