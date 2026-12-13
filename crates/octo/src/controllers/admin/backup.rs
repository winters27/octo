//! Backup, on-box snapshot, and encrypted restore admin API endpoints.
//!
//! All routes sit behind `admin_guard` (requiring `X-Octo-Admin` on writes) and
//! `admin_sign_in_gate` (default-deny). Sensitive download and restore endpoints additionally
//! require a recent dashboard admin sign-in within the last 15 minutes (unless sign-in is off)
//! and never accept a recovery-code session.

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use chrono::TimeDelta;
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use super::plumbing::{
    BROWSE_COOKIE_NAME, BROWSE_TOKEN_HEADER, error_json, header_value, object_result, ok, request_cookie,
};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::backup::archive::MAX_BACKUP_UPLOAD_BYTES;
use crate::services::backup::{BackupError, SnapshotReason};

/// The largest upload taken: the largest backup and the form around it.
const MAX_UPLOAD_BYTES: usize = MAX_BACKUP_UPLOAD_BYTES + 1024 * 1024;

/// Maximum age of an admin sign-in session allowed for sensitive backup/restore endpoints.
pub const RECENT_SIGN_IN_WINDOW: TimeDelta = TimeDelta::minutes(15);

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/backup/status", get(status))
        .route("/api/admin/backup/snapshot", post(snapshot))
        .route("/api/admin/backup/download", post(download))
        .route(
            "/api/admin/backup/restore/preview",
            post(restore_preview).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route(
            "/api/admin/backup/restore/stage",
            post(restore_stage).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/admin/backup/restore/cancel", post(restore_cancel))
        .route("/api/admin/backup/dismiss-notice", post(dismiss_notice))
}

fn backup_error(err: &BackupError) -> Response {
    error_json(err.status_code(), &err.to_string())
}

fn require_recent_admin_sign_in(
    state: &AppState,
    headers: &HeaderMap,
    caller: Option<&AdminCaller>,
) -> Result<(), Box<Response>> {
    match caller.map(|c| c.kind) {
        Some(AdminCallerKind::SignInOff) => Ok(()),
        Some(AdminCallerKind::Recovery) => Err(Box::new(error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to download or restore backups.",
        ))),
        Some(AdminCallerKind::Dashboard) => {
            let token = request_cookie(headers, BROWSE_COOKIE_NAME)
                .filter(|c| !c.is_empty())
                .or_else(|| header_value(headers, BROWSE_TOKEN_HEADER));
            if state
                .browse_sessions
                .is_recent(token.as_deref(), RECENT_SIGN_IN_WINDOW)
            {
                Ok(())
            } else {
                Err(Box::new(object_result(
                    StatusCode::FORBIDDEN,
                    &json!({
                        "code": "reauth_required",
                        "error": "Please sign in again before downloading or restoring a backup (sign-in must be within the last 15 minutes).",
                    }),
                )))
            }
        }
        _ => Err(Box::new(error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to download or restore backups.",
        ))),
    }
}

/// `GET /api/admin/backup/status`: current snapshot schedule, completed snapshots, staged restore
/// metadata, and any startup restore result notice.
async fn status(State(state): State<AppState>) -> Response {
    ok(&state.backup.status())
}

/// `POST /api/admin/backup/snapshot`: takes a manual on-box SQLite snapshot immediately.
async fn snapshot(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>) -> Response {
    if caller
        .as_ref()
        .is_some_and(|Extension(c)| c.kind == AdminCallerKind::Recovery)
    {
        return error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to manage backups.",
        );
    }
    match state.backup.take_snapshot(SnapshotReason::Manual).await {
        Ok(info) => {
            info!(
                "{} took a manual database snapshot {} ({} databases)",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                info.id,
                info.database_count
            );
            ok(&json!({ "snapshot": info }))
        }
        Err(err) => backup_error(&err),
    }
}

#[derive(Debug, Deserialize)]
struct DownloadRequest {
    passphrase: String,
}

/// `POST /api/admin/backup/download`: builds and returns a passphrase-encrypted Octo backup archive.
async fn download(
    State(state): State<AppState>,
    headers: HeaderMap,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    let caller_ref = caller.as_ref().map(|Extension(c)| c);
    if let Err(refused) = require_recent_admin_sign_in(&state, &headers, caller_ref) {
        return *refused;
    }
    let req: DownloadRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return error_json(StatusCode::BAD_REQUEST, r#"Send JSON with a "passphrase" field."#);
        }
    };
    match state.backup.create_encrypted_backup(&req.passphrase).await {
        Ok((bytes, manifest)) => {
            let filename = format!(
                "octo-backup-{}.octobkp",
                manifest.created_utc.format("%Y-%m-%d-%H%M%S")
            );
            info!(
                "{} downloaded an encrypted backup ({} bytes, {} databases, {} files)",
                AdminCaller::describe(caller_ref),
                bytes.len(),
                manifest.databases.len(),
                manifest.files.len()
            );
            let mut res = Response::new(Body::from(bytes));
            *res.status_mut() = StatusCode::OK;
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            if let Ok(disposition) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
                res.headers_mut().insert(header::CONTENT_DISPOSITION, disposition);
            }
            res
        }
        Err(err) => backup_error(&err),
    }
}

async fn read_backup_multipart(
    state: &AppState,
    request: Request,
) -> Result<(Vec<u8>, String, Option<AdminCaller>), Box<Response>> {
    let caller = request.extensions().get::<AdminCaller>().cloned();
    require_recent_admin_sign_in(state, request.headers(), caller.as_ref())?;

    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("multipart/form-data"));
    if !is_multipart {
        return Err(Box::new(error_json(
            StatusCode::BAD_REQUEST,
            "Send a multipart form with 'file' and 'passphrase' fields.",
        )));
    }

    let mut form = match axum::extract::Multipart::from_request(request, state).await {
        Ok(form) => form,
        Err(_) => {
            return Err(Box::new(error_json(
                StatusCode::BAD_REQUEST,
                "Could not read the uploaded backup form.",
            )));
        }
    };

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut passphrase: Option<String> = None;

    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => {
                return Err(Box::new(error_json(
                    StatusCode::BAD_REQUEST,
                    "Could not read the uploaded backup form.",
                )));
            }
        };
        let Some(name) = field.name() else {
            continue;
        };
        if name.eq_ignore_ascii_case("file") && file_bytes.is_none() {
            let bytes = match field.bytes().await {
                Ok(b) => b.to_vec(),
                Err(_) => {
                    return Err(Box::new(error_json(
                        StatusCode::BAD_REQUEST,
                        "Could not read the uploaded backup file.",
                    )));
                }
            };
            file_bytes = Some(bytes);
        } else if name.eq_ignore_ascii_case("passphrase") && passphrase.is_none() {
            let text = match field.text().await {
                Ok(t) => t,
                Err(_) => {
                    return Err(Box::new(error_json(
                        StatusCode::BAD_REQUEST,
                        "Could not read the backup passphrase.",
                    )));
                }
            };
            passphrase = Some(text);
        }
    }

    let Some(bytes) = file_bytes.filter(|b| !b.is_empty()) else {
        return Err(Box::new(error_json(
            StatusCode::BAD_REQUEST,
            "Choose a backup file first.",
        )));
    };
    let Some(passphrase) = passphrase.filter(|p| !p.is_empty()) else {
        return Err(Box::new(error_json(
            StatusCode::BAD_REQUEST,
            "Enter the backup passphrase.",
        )));
    };

    Ok((bytes, passphrase, caller))
}

/// `POST /api/admin/backup/restore/preview`: decrypts and verifies an uploaded backup in an
/// isolated temp folder without modifying `<config_dir>`.
async fn restore_preview(State(state): State<AppState>, request: Request) -> Response {
    let (bytes, passphrase, _caller) = match read_backup_multipart(&state, request).await {
        Ok(parsed) => parsed,
        Err(refused) => return *refused,
    };
    match state.backup.preview_restore(bytes, passphrase).await {
        Ok(preview) => ok(&preview),
        Err(err) => backup_error(&err),
    }
}

/// `POST /api/admin/backup/restore/stage`: decrypts, verifies, and stages an uploaded backup into
/// `<config_dir>/pending-restore/` to apply on the next server restart.
async fn restore_stage(State(state): State<AppState>, request: Request) -> Response {
    let (bytes, passphrase, caller) = match read_backup_multipart(&state, request).await {
        Ok(parsed) => parsed,
        Err(refused) => return *refused,
    };
    match state.backup.stage_restore(bytes, passphrase).await {
        Ok(staged) => {
            info!(
                "{} staged a backup restore ({} databases, {} files) for the next restart",
                AdminCaller::describe(caller.as_ref()),
                staged.database_count,
                staged.file_count
            );
            ok(&json!({ "staged": staged }))
        }
        Err(err) => backup_error(&err),
    }
}

/// `POST /api/admin/backup/restore/cancel`: deletes a staged restore awaiting restart.
async fn restore_cancel(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>) -> Response {
    if caller
        .as_ref()
        .is_some_and(|Extension(c)| c.kind == AdminCallerKind::Recovery)
    {
        return error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to manage backups.",
        );
    }
    match state.backup.cancel_staged_restore() {
        Ok(cancelled) => {
            if cancelled {
                info!(
                    "{} cancelled a staged backup restore",
                    AdminCaller::describe(caller.as_ref().map(|Extension(c)| c))
                );
            }
            ok(&json!({ "cancelled": cancelled }))
        }
        Err(err) => backup_error(&err),
    }
}

/// `POST /api/admin/backup/dismiss-notice`: clears the persisted startup restore outcome notice.
async fn dismiss_notice(State(state): State<AppState>) -> Response {
    match state.backup.dismiss_restore_notice() {
        Ok(dismissed) => ok(&json!({ "dismissed": dismissed })),
        Err(err) => backup_error(&err),
    }
}
