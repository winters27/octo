//! The crash report routes: the apps' signed upload (`app`) and the dashboard's page (`admin`),
//! and what both read from the server's own settings (its folders, and the names its own text
//! is scrubbed for).

pub mod admin;
pub mod app;
pub mod panics;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use serde::Serialize;
use tracing::warn;

use crate::app::AppState;
use crate::http::error::json_status;
use crate::http::routes::RouteSet;
use crate::services::crash_reports::needles::{FolderInputs, NeedleSources, host_only};
use crate::services::crash_reports::store::{CrashStore, StoreError};
use crate::services::family::public_address::public_url;

/// Every crash report route.
pub fn routes() -> RouteSet {
    RouteSet::new().merge(app::routes()).merge(admin::routes())
}

/// A JSON answer no cache keeps. Crash data goes through the default escaping (`<`, `>`, `&`,
/// `'` and `+` as `\u` escapes), so a page that ever put the text in markup would still get
/// inert characters.
pub(crate) fn answer(status: StatusCode, body: &impl Serialize) -> Response {
    let mut response = json_status(status, body);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `{"error": words}` with a status.
pub(crate) fn refusal(status: StatusCode, words: &str) -> Response {
    answer(status, &serde_json::json!({ "error": words }))
}

/// Runs `work` on the blocking pool: the store is synchronous and holds one lock for a whole
/// change, so it is never called from an async task directly. A store that cannot answer is a
/// 503 with the store's own words (the dashboard shows them to an admin); a worker that died is
/// a 500.
#[allow(clippy::result_large_err)] // the error is the answer itself, sent at once
pub(crate) async fn with_store<T, F>(state: &AppState, work: F) -> Result<T, Response>
where
    T: Send + 'static,
    F: FnOnce(&CrashStore) -> Result<T, StoreError> + Send + 'static,
{
    let store = Arc::clone(&state.crash_reports);
    match tokio::task::spawn_blocking(move || work(store.as_ref())).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(refusal(StatusCode::SERVICE_UNAVAILABLE, &error.to_string())),
        Err(error) => {
            warn!("The crash report store's worker stopped: {error}");
            Err(refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The crash report store stopped answering.",
            ))
        }
    }
}

/// The server's own folders as the settings give them, for the scrub of an upload: Navidrome's
/// detected music folder when auto-detect found one (else the configured download folder), the
/// configured download folder as written, `Subsonic:LibraryPath`, and the members folder only
/// when `Family:MembersPath` is not `Auto`. Memory reads only.
pub fn folder_inputs(state: &AppState) -> FolderInputs {
    let settings = state.settings.current();
    let raw_download = state.settings.raw("Library:DownloadPath").unwrap_or_default();
    let configured = if raw_download.trim().is_empty() {
        "./downloads".to_string()
    } else {
        raw_download.clone()
    };
    let effective_download = state.navidrome_identity.effective_download_path(&configured);
    let members = (!settings.family.members_path_is_auto())
        .then(|| settings.family.members_path_in(&effective_download));
    FolderInputs {
        effective_download,
        raw_download,
        library: settings.subsonic.library_path.clone(),
        members,
    }
}

/// Everything the server's own text is scrubbed for, read from its stores and settings: the
/// Family owner and members (user names and display names), the Subsonic admin name, the names
/// in the crash store, the Soulseek and Last.fm account names, device names, Navidrome's host
/// and the public address's host, the machine's host name and its `os-release` id. Reads two
/// small files, so call it on the blocking pool.
pub fn needle_sources(state: &AppState) -> NeedleSources {
    let settings = state.settings.current();
    let mut users: Vec<String> = vec![state.family_store.owner()];
    for member in state.family_store.members() {
        users.push(member.username);
        users.push(member.display_name);
    }
    users.extend(settings.subsonic.admin_username.clone());
    users.extend(crash_people(&state.crash_reports));
    users.extend(state.listening.names_only());
    let mut last_fm_names = settings
        .last_fm
        .user_sessions
        .values()
        .map(|session| session.last_fm_user.clone())
        .filter(|name| !name.trim().is_empty());
    let last_fm_user = last_fm_names.next();
    users.extend(last_fm_names);
    users.retain(|name| !name.trim().is_empty());
    let devices: Vec<String> = state
        .family_store
        .devices()
        .into_iter()
        .map(|device| device.name)
        .filter(|name| !name.trim().is_empty())
        .collect();
    let mut hosts: Vec<String> = Vec::new();
    if let Some(url) = settings.subsonic.url.as_deref() {
        hosts.push(host_only(url));
    }
    if let Some(url) = public_url(state) {
        hosts.push(host_only(&url));
    }
    hosts.retain(|host| !host.is_empty());
    let host_file = std::fs::read_to_string("/etc/hostname").ok();
    let host_env = std::env::var("HOSTNAME").ok();
    NeedleSources {
        users,
        soulseek_user: settings
            .soulseek
            .username
            .clone()
            .filter(|name| !name.trim().is_empty()),
        last_fm_user,
        devices,
        hosts,
        computers: host_name_from(host_file.as_deref(), host_env.as_deref())
            .into_iter()
            .collect(),
        os_release_id: std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| os_release_id(&text)),
    }
}

/// The people the crash store already knows: every group's people and every key of the
/// per-person window. Empty when the store cannot be read.
fn crash_people(store: &CrashStore) -> Vec<String> {
    store
        .read(|index, _| {
            let mut names: Vec<String> = index
                .groups
                .iter()
                .flat_map(|group| group.people.iter().cloned())
                .collect();
            names.extend(index.per_user.keys().cloned());
            names
        })
        .unwrap_or_default()
}

/// The first non-blank of the host name file and the `HOSTNAME` variable, trimmed.
pub fn host_name_from(file: Option<&str>, env: Option<&str>) -> Option<String> {
    [file, env]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(str::to_string)
}

/// The `ID` of an `os-release` file (`ID=debian`, `ID="alpine"`); `ID_LIKE` and the other keys
/// are not it.
pub fn os_release_id(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("ID=")?;
        let value = value.trim().trim_matches(['"', '\'']);
        (!value.is_empty()).then(|| value.to_string())
    })
}

/// A plain text file answer, for the download of one report's text.
pub(crate) fn text_file(file_name: &str, text: String) -> Response {
    let mut response = Response::new(Body::from(text));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{file_name}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}
