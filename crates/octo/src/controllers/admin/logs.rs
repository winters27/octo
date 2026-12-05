//! The dashboard's Server log: the last lines of the server's own log file, and the same log as
//! text that is safe to paste into a GitHub issue (warnings and errors only, scrubbed).

use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::response::Response;
use octo_core::common::details_scrub::mask_recovery_codes;
use serde_json::json;

use super::plumbing::query_value;
use crate::app::AppState;
use crate::controllers::crash_reports::{folder_inputs, needle_sources};
use crate::http::error::json_ok;
use crate::logging::TAIL_BYTES;
use crate::services::crash_reports::needles::{scrub_server_tail, server_needles, upload_folders};

pub const DEFAULT_LINES: usize = 500;
pub const MAX_LINES: usize = 2_000;
pub use crate::services::crash_reports::server_panic::FOR_ISSUE_NOTICE;
pub const NO_WARNINGS: &str = "No warnings or errors are in the log yet.";

/// How many lines a `lines` query asks for: the number, held to [`MAX_LINES`]; anything missing,
/// zero or not a number is [`DEFAULT_LINES`].
pub fn lines_wanted(raw: Option<&str>) -> usize {
    raw.and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|count| *count > 0)
        .map_or(DEFAULT_LINES, |count| count.min(MAX_LINES))
}

/// The text for an issue from the end of the log: its warnings and errors scrubbed by the
/// server's names and folders, under a notice, and whether there were any lines.
pub fn for_issue_text(
    tail: &str,
    folders: &[String],
    needles: &[String],
    recovery: Option<&str>,
) -> (String, bool) {
    let scrubbed = scrub_server_tail(tail, folders, needles, recovery);
    if scrubbed.trim().is_empty() {
        return (NO_WARNINGS.to_string(), false);
    }
    (format!("{FOR_ISSUE_NOTICE}\n\n{scrubbed}"), true)
}

/// `GET /api/admin/logs?lines=N`: the last lines, redacted, and whether the file is being
/// written.
pub async fn get_logs(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let wanted = lines_wanted(query_value(query.as_deref(), "lines").as_deref());
    let log = state.log_file();
    let reader = log.clone();
    let recovery = Arc::clone(&state.admin_recovery_code);
    let lines = tokio::task::spawn_blocking(move || {
        let code = recovery.current();
        reader
            .recent_lines(wanted)
            .into_iter()
            .map(|line| mask_recovery_codes(&line, code.as_deref()))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    json_ok(&json!({
        "lines": lines,
        "available": log.is_enabled(),
        "paused": log.is_off(),
    }))
}

/// `GET /api/admin/logs/for-issue`: the text to paste into an issue.
pub async fn get_for_issue(State(state): State<AppState>) -> Response {
    let work = state.clone();
    let made = tokio::task::spawn_blocking(move || {
        let tail = work.log_file().tail_text(TAIL_BYTES);
        let folders = upload_folders(&folder_inputs(&work));
        let needles = server_needles(&needle_sources(&work));
        let recovery = work.admin_recovery_code.current();
        for_issue_text(&tail, &folders, &needles, recovery.as_deref())
    })
    .await
    .unwrap_or_else(|_| (NO_WARNINGS.to_string(), false));
    json_ok(&json!({ "text": made.0, "hasLines": made.1 }))
}

#[cfg(test)]
#[path = "logs_tests.rs"]
mod tests;
