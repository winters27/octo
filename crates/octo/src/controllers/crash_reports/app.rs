//! `POST /api/apps/crash-reports`: an Octo app uploads the report of a crash. The call is signed
//! like a Subsonic call (the app's own sign-in, no cookie, no header), works with Family off,
//! and is read in this order: who is asking, then the body (at most 512 KiB).

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use serde_json::json;
use tracing::warn;

use super::{answer, folder_inputs, refusal};
use crate::app::AppState;
use crate::controllers::family::Web;
use crate::http::routes::RouteSet;
use crate::services::crash_reports::model::{
    Refusal, UPLOAD_BODY_BYTES, UploadOutcome, parse_upload, prepare_upload,
};
use crate::services::crash_reports::needles::{scrub_upload_text, upload_folders};
use crate::services::crash_reports::store::StoreError;

/// The address the apps post to.
pub const UPLOAD_PATH: &str = "/api/apps/crash-reports";

pub fn routes() -> RouteSet {
    RouteSet::new().route(
        UPLOAD_PATH,
        post(upload).layer(DefaultBodyLimit::max(UPLOAD_BODY_BYTES)),
    )
}

/// Why the blocking work did not end in an answer from the store.
enum Failed {
    Refused(String),
    Store(StoreError),
}

/// Stores one report. Only a Subsonic-signed call is accepted (`signed_call`): the Family
/// page's cookie session is not an app and is refused here, whatever it can do elsewhere. The
/// check, the second scrub and the store all run on the blocking pool, outside the store's lock.
pub async fn upload(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let Some(signed) = web.signed_call.as_ref() else {
        return answer(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Sign in first.", "signIn": true }),
        );
    };
    let user = signed.user().to_string();
    let parsed = match parse_upload(&body) {
        Ok(parsed) => parsed,
        Err(Refusal(words)) => return refusal(StatusCode::BAD_REQUEST, &words),
    };
    let folders = upload_folders(&folder_inputs(&state));
    let recovery_code = Arc::clone(&state.admin_recovery_code);
    let store = Arc::clone(&state.crash_reports);
    let work = tokio::task::spawn_blocking(move || -> Result<UploadOutcome, Failed> {
        let recovery = recovery_code.current();
        let clean = |text: &str| scrub_upload_text(text, &folders, recovery.as_deref());
        let report =
            prepare_upload(parsed, &user, &clean).map_err(|Refusal(words)| Failed::Refused(words))?;
        store.upload(&report).map_err(Failed::Store)
    });
    match work.await {
        Ok(Ok(outcome)) => upload_reply(&outcome),
        Ok(Err(Failed::Refused(words))) => refusal(StatusCode::BAD_REQUEST, &words),
        Ok(Err(Failed::Store(error))) => {
            warn!("A crash report could not be stored: {error}");
            refusal(
                StatusCode::SERVICE_UNAVAILABLE,
                "Octo could not save the report. Try again later.",
            )
        }
        Err(error) => {
            warn!("The crash report upload's worker stopped: {error}");
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Octo could not save the report. Try again later.",
            )
        }
    }
}

/// The store's answer as the apps read it: its own JSON text and status, and for a 429 the
/// wait in `Retry-After` too.
fn upload_reply(outcome: &UploadOutcome) -> Response {
    let status = StatusCode::from_u16(outcome.status()).unwrap_or(StatusCode::OK);
    let mut response = Response::new(Body::from(outcome.body()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let UploadOutcome::Limited { retry_after } = outcome {
        headers.insert(header::RETRY_AFTER, HeaderValue::from(*retry_after));
    }
    response
}
