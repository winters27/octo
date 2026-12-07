//! Admin REST API for migrating an existing Navidrome installation into Octo's own server:
//! - `POST /api/admin/migration/inspect`: read-only precheck returning counts, secret prompts, and rollback notes.
//! - `POST /api/admin/migration/run`: atomic idempotent import into `accounts.db`, `library.db`, and `userdata.db`.
//!
//! Protected by `admin_sign_in_gate` and `admin_guard` (deny-by-default).

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use tracing::info;

use super::plumbing::{error_json, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::admin::AdminCaller;
use crate::services::migration::{
    MigrationError, MigrationOptions, inspect_navidrome_db, run_navidrome_migration,
};

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/migration/inspect", post(inspect_migration))
        .route("/api/admin/migration/run", post(run_migration))
}

fn migration_error(err: &MigrationError) -> Response {
    let status = match err {
        MigrationError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        MigrationError::UnsupportedVersion(_) => StatusCode::UNPROCESSABLE_ENTITY,
        MigrationError::OpenFailed(_) => StatusCode::BAD_REQUEST,
        MigrationError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_json(status, &err.to_string())
}

async fn inspect_migration(body: Bytes) -> Response {
    let opts: MigrationOptions = match serde_json::from_slice(&body) {
        Ok(opts) => opts,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a dbPath field pointing to navidrome.db.",
            );
        }
    };
    let result = tokio::task::spawn_blocking(move || inspect_navidrome_db(&opts)).await;
    match result {
        Ok(Ok(preview)) => ok(&preview),
        Ok(Err(err)) => migration_error(&err),
        Err(e) => error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("Inspection task failed: {e}"),
        ),
    }
}

async fn run_migration(
    State(state): State<AppState>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    use std::sync::atomic::{AtomicBool, Ordering};

    static MIGRATION_RUNNING: AtomicBool = AtomicBool::new(false);
    struct MigrationBusyGuard;
    impl Drop for MigrationBusyGuard {
        fn drop(&mut self) {
            MIGRATION_RUNNING.store(false, Ordering::SeqCst);
        }
    }

    if MIGRATION_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return error_json(
            StatusCode::CONFLICT,
            "A Navidrome migration is already in progress. Wait for it to finish before starting another.",
        );
    }
    let _guard = MigrationBusyGuard;

    let opts: MigrationOptions = match serde_json::from_slice(&body) {
        Ok(opts) => opts,
        Err(_) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                "Send JSON with a dbPath field pointing to navidrome.db.",
            );
        }
    };
    match run_navidrome_migration(&state, &opts).await {
        Ok(report) => {
            info!(
                "{} ran Navidrome migration from {} (users_created={}, annotations={}, playlists={}, switched_to_octo={})",
                AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
                report.db_path,
                report.users_created,
                report.annotations_imported,
                report.playlists_imported,
                report.switched_to_octo_mode
            );
            ok(&report)
        }
        Err(err) => migration_error(&err),
    }
}
