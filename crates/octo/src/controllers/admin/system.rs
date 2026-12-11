//! The process and status actions: the service health dots and the downloads card (`status`), the
//! library path chain (`library-status`), server discovery, Lidarr's choices and connection test,
//! the restart, the test notification, the fetched-songs log, the hearted downloads, and the two
//! recovery levers (clear rejected peers, clear the metadata caches).

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use chrono::Utc;
use octo_core::common::dotnet::is_blank;
use octo_core::fingerprint::heart_gate::WaitingFor;
use octo_core::lidarr::lidarr_heart_acquisition_service::{IndexerHealth, indexer_health};
use octo_core::settings::HeartDownloadSource;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, info, warn};

use super::json_body::bind_body;
use super::json_body::{FromBody, Shape, text_record};
use super::plumbing::{camel_case_value, cover_reply, object_result, ok};
use super::request_binding::query;
use crate::app::AppState;
use crate::http::error::{json_ok, problem};
use crate::middleware::admin_port_split::LocalPort;
use crate::middleware::admin_sign_in_gate::{Caller, caller_of};
use crate::middleware::forwarded::RequestScheme;
use crate::services::admin::AdminCaller;
use crate::services::admin::directory_browser::is_writable_gated;
use crate::services::admin::fetched_covers::{entry_cover_path, side_for};
use crate::services::common::acquisition_tracker::key_of;
use crate::services::common::heart_acquisition_coordinator::waiting_line;
use crate::services::common::shown_names;
use crate::services::fingerprint::acoust_id_link::LinkView;
use crate::services::gate::Unlocked;
use crate::services::http_client_factory::{connect_failure_message, timeout_message};
use crate::services::last_fm::last_fm_key::{self, KeyVerdict};
use crate::services::lidarr::{CANNOT_SEE, NO_INDEXER_SEARCHES};
use crate::services::metadata::Reach;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::state::PassNow;
use crate::services::soulseek::soulseek_link::ISoulseekLink;
use crate::services::subsonic::subsonic_response_builder::acquisition_json;
use crate::services::you_tube::you_tube_resolver::FRESH_HEADER;

/// The downloads card's line while imported downloads go unchecked, with the switch that turns
/// the checks on.
pub const VERIFICATION_OFF: &str = "Octo is not checking imported downloads by their sound. Turn it on";
/// The downloads card's line while AcoustID is off.
pub const ACOUST_ID_OFF: &str = "AcoustID is off: Octo checks what played against the catalog's own clip of each song, and keeps a copy only when it is the very master you played";
/// The downloads card's line while a heart waits for AcoustID to answer.
pub const ACOUST_ID_HOLDS: &str = "AcoustID is not answering; hearts wait for it";
/// The downloads card's line once AcoustID refused the user key pasted in Settings.
pub const SUBMISSION_KEY_REFUSED: &str = "AcoustID does not accept the user key you pasted. Fix or clear it under Soulseek, Verify downloads, Paste a user key instead";
/// The downloads card's line once AcoustID refused Octo's own application key, set aside until
/// the settings change.
pub const BUILT_IN_KEY_REFUSED: &str = "AcoustID refused Octo's application key, so AcoustID is off. Update Octo; meanwhile an application key under Soulseek, Verify downloads, Use your own AcoustID application works";
/// The downloads card's account line before the date lookups need a user key.
pub const ACOUST_ID_CONNECT_BEFORE: &str =
    "Connect your AcoustID account before January 1, 2027, so Octo keeps checking downloads by their sound";
/// The downloads card's account line from that date.
pub const ACOUST_ID_CONNECT_AFTER: &str =
    "AcoustID now needs your AcoustID account to check downloads. Connect it";
/// The downloads card's account line while AcoustID is off for want of a user key.
pub const ACOUST_ID_NEEDS_KEY: &str = "AcoustID is off until you connect your AcoustID account";
/// The downloads card's account line while a link waits for the person's approval.
pub const ACOUST_ID_PENDING: &str = "Waiting for you to approve Octo on acoustid.org";
/// The downloads card's account line for a link made through another application key.
pub const ACOUST_ID_OTHER_APP: &str = "Your AcoustID account was connected through a different application key than Octo uses now. Connect again";
/// The yt-dlp shim's line when it is too old to answer a fresh lookup.
pub const OLD_SHIM: &str = "Update the yt-dlp shim so Octo can check YouTube";
/// The setting the verification line's switch turns on.
const VERIFY_DOWNLOADS_SETTING: &str = "Soulseek.VerifyDownloads";

/// `GET /api/admin/discover-servers`: scans the local network for Subsonic/Navidrome servers so
/// the setup UI can offer a detected upstream URL instead of requiring it typed by hand. Empty
/// when Octo cannot see the LAN (a Docker bridge network, for example).
pub async fn discover_servers(State(state): State<AppState>) -> Response {
    let servers = state.subsonic_discovery.scan().await;
    ok(&json!({ "servers": servers }))
}

/// `GET /api/admin/library-status`: where downloads will actually land, and why. Octo fronts
/// Navidrome, so the library Navidrome scans is the source of truth and the default; this
/// states the whole chain (what Navidrome reports, whether Octo can see it, what is therefore
/// in effect) so "my downloads went nowhere" is answerable from the UI instead of the logs.
pub async fn library_status(State(state): State<AppState>, mut unlocked: Unlocked) -> Response {
    let settings = state.settings.current();
    let mode = state.settings.startup_mode().mode();
    let subsonic = settings.subsonic.clone();
    let configured = state.settings.raw("Library:DownloadPath").unwrap_or_default();
    let identity = &state.navidrome_identity;

    // Cheap when already detected: this is cached inside the service.
    // Skipped in Octo mode because Octo serves its own library directly.
    if mode != octo_core::settings::ServerMode::Octo {
        identity.detect_music_folder(false).await;
    }

    let reported = if mode == octo_core::settings::ServerMode::Octo {
        None
    } else {
        identity.detected_music_folder()
    };
    let effective = state.music_folder.current_string();
    let is_dir = |path: &str| std::path::Path::new(path).is_dir();
    let writable = !effective.is_empty()
        && is_dir(&effective)
        && is_writable_gated(&mut unlocked, &state.placement_gate, &effective).await;
    let libraries: Vec<serde_json::Value> = identity
        .known_libraries()
        .into_iter()
        .map(|library| {
            json!({
                "id": library.id,
                "name": library.name,
                "folder": library.folder,
                "visible": is_dir(&library.folder),
            })
        })
        .collect();

    ok(&json!({
        "serverMode": mode.as_str(),
        "autoDetect": subsonic.auto_detect_download_path,
        "pinnedLibraryPath": subsonic.library_path,
        "navidromeReports": reported,
        // Navidrome describes paths as IT sees them. Whether Octo can see the same path is the
        // difference between downloads being scanned and vanishing, so it is stated rather than
        // implied.
        "visibleToOcto": if mode == octo_core::settings::ServerMode::Octo {
            !effective.is_empty() && is_dir(&effective)
        } else {
            reported.as_deref().is_some_and(|r| !r.is_empty() && is_dir(r))
        },
        "configuredFallback": configured,
        "effectiveDownloadPath": effective,
        "writable": writable,
        "rescanAuthenticated": mode == octo_core::settings::ServerMode::Octo || identity.get_scan_auth().is_some(),
        "libraries": libraries,
    }))
}

/// `POST /api/admin/test-notification`: sends a test notification through every sink so URLs
/// and tokens can be verified without waiting for a real download. Reports each sink's outcome,
/// including the transport's real error text on failure.
pub async fn test_notification(State(state): State<AppState>) -> Response {
    let results = state.notifications.send_test().await;
    ok(&json!({ "results": results }))
}

/// `GET /api/admin/downloads`: the running log of songs Octo has fetched, newest first. Each
/// entry's saved download log stays out of the list (it can run to hundreds of lines); `hasLog`
/// says one was kept, and `downloads/log` reads it. With `q`, the kept entries matching every
/// word of it instead (artist, title, album or path), so an older download can be looked up.
/// `requestedBy` names who asked only while Show who asked is on; `nameHidden` says an entry keeps
/// a name that is held back, so the page can say Hidden.
pub async fn downloads(State(state): State<AppState>, uri: Uri) -> Response {
    let recent = match query(&uri, "q").filter(|q| !is_blank(q)) {
        Some(q) => state.download_history.search(&q, DOWNLOAD_SEARCH_LIMIT),
        None => state.download_history.get_recent(200),
    };
    // The entries are written to disk PascalCase; the API answer is camelCase, with the
    // report's dictionaries keeping their keys.
    let settings = state.settings.current();
    let downloads: Vec<serde_json::Value> = recent
        .iter()
        .map(|entry| {
            let value = serde_json::to_value(entry).unwrap_or_default();
            let mut value = camel_case_value(value, &["fields", "stageSeconds"]);
            if let Some(fields) = value.as_object_mut() {
                fields.remove("log");
                let stored = entry.requested_by.as_deref().unwrap_or_default();
                let askers = shown_names::shown(&settings, stored);
                fields.insert(
                    "nameHidden".into(),
                    serde_json::Value::Bool(askers.is_empty() && stored.iter().any(|name| !is_blank(name))),
                );
                fields.insert(
                    "requestedBy".into(),
                    if askers.is_empty() {
                        serde_json::Value::Null
                    } else {
                        json!(askers)
                    },
                );
                fields.insert(
                    "hasLog".into(),
                    serde_json::Value::Bool(entry.log.as_ref().is_some_and(|log| !log.is_empty())),
                );
                // Where Octo serves the song's cover (read from its file, else the saved
                // address), so no page loads a cover from another host.
                fields.insert(
                    "cover".into(),
                    serde_json::Value::String(entry_cover_path(&entry.downloaded_at)),
                );
            }
            value
        })
        .collect();
    ok(&json!({ "downloads": downloads }))
}

/// The most entries a search of the fetched-songs log answers with.
const DOWNLOAD_SEARCH_LIMIT: usize = 50;

/// `GET /api/admin/downloads/cover?at=<downloadedAt>&size=`: a fetched song's cover as a JPEG,
/// read from its file, else from the cover address saved with it, fetched by Octo. Small unless
/// more than 200 px is asked for; 404 when Octo has no picture for it. Reaches whoever may read
/// the list it belongs to.
pub async fn download_cover(State(state): State<AppState>, uri: Uri) -> Response {
    let Some(entry) = query(&uri, "at").and_then(|at| state.download_history.find_written(at.trim())) else {
        return problem(StatusCode::NOT_FOUND);
    };
    let side = side_for(query(&uri, "size").as_deref());
    match state.fetched_covers.entry_cover(&entry, side).await {
        Some(picture) => cover_reply(picture),
        None => problem(StatusCode::NOT_FOUND),
    }
}

/// `GET /api/admin/acquisitions`: every hearted download in flight or ended in the last half
/// hour, everyone's, newest first. The rows the app reads through getAcquisitions, plus the
/// provider key, and who asked only while Show who asked is on, the rule the fetched-songs
/// log follows too. A row says `keepAnyway` while someone waiting in its holds may keep it
/// anyway, and `heldTracks` on a hearted album holding tracks; who may keep it is read from
/// `acquisitions/holders`. A row says `removable` while anyone's heart on it can be taken back;
/// whose is read from the same menu (`removers`).
pub async fn acquisitions(State(state): State<AppState>) -> Response {
    let settings = state.settings.current();
    let coordinator = &state.heart_acquisition_coordinator;
    let held = coordinator.keep_marks("");
    // The rows someone may keep anyway now, read once for every row.
    let keepable: HashSet<String> = coordinator.keepable_rows();
    let read = coordinator.remove_read();
    let rows: Vec<serde_json::Value> = state
        .acquisition_tracker
        .all()
        .into_iter()
        .map(|mut row| {
            // The holds decide, never the row's own flag, which stays set after a keep is asked.
            row.keep_anyway = keepable.contains(&key_of(&row.provider, &row.external_id));
            row.held_tracks = held
                .held_tracks(&row.key)
                .map(|count| i32::try_from(count).unwrap_or(i32::MAX));
            // The line says a replay will not change it only while that holds for everyone.
            held.mark_line(&mut row);
            row.removable = !coordinator.removers_in(&read, &row.key).is_empty();
            row
        })
        .map(|row| {
            let mut fields = acquisition_json(&row);
            fields.insert("provider".into(), json!(row.provider));
            fields.insert("externalId".into(), json!(row.external_id));
            let askers = shown_names::shown(&settings, &row.requested_by);
            if !askers.is_empty() {
                fields.insert("requestedBy".into(), json!(askers));
            }
            serde_json::Value::Object(fields)
        })
        .collect();
    ok(&json!({ "acquisitions": rows }))
}

/// Health of one backing service. `configured` is false for an optional service nobody set
/// up, which the dashboard shows as off rather than as a failure. `indexers` (sent only when
/// set) says Lidarr answers and its warning is about its indexers, not its setup. `follows` (sent
/// only when there are any) lists the Lidarr follows Octo cannot settle, each with its line and
/// the album "Put Lidarr back" names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ServiceProbe {
    ok: bool,
    detail: String,
    warning: bool,
    configured: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    indexers: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    follows: Vec<serde_json::Value>,
}

impl ServiceProbe {
    fn new(ok: bool, detail: impl Into<String>) -> Self {
        ServiceProbe {
            ok,
            detail: detail.into(),
            warning: false,
            configured: true,
            indexers: false,
            follows: Vec::new(),
        }
    }

    fn warning(mut self, warning: bool) -> Self {
        self.warning = warning;
        self
    }

    fn unconfigured(mut self) -> Self {
        self.configured = false;
        self
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The message of an HTTP client failure, for a probe's detail.
fn probe_failure(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        timeout_message(PROBE_TIMEOUT)
    } else {
        connect_failure_message(error)
    }
}

/// A GET with the default client and a 5 second timeout: the status, or what went wrong.
async fn probe_get(state: &AppState, url: &str) -> Result<reqwest::StatusCode, String> {
    let request = state
        .http
        .get(url)
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|e| format!("An invalid request URI was provided. {e}"))?;
    state
        .http
        .execute(request)
        .await
        .map(|response| response.status())
        .map_err(|e| probe_failure(&e))
}

fn octo_library_scan_detail(pass: &PassNow, songs: u64) -> String {
    match pass.phase {
        PassPhase::Listing => {
            format!(
                "Octo built-in library: finding music files ({} found)",
                pass.listed
            )
        }
        PassPhase::Reading if pass.to_read > 0 => {
            format!(
                "Octo built-in library: scanning ({} of {} songs)",
                pass.read, pass.to_read
            )
        }
        PassPhase::Reading => format!("Octo built-in library: scanning ({songs} songs)"),
        PassPhase::Reconciling => {
            format!("Octo built-in library: finishing scan ({songs} songs)")
        }
    }
}

async fn probe_navidrome(state: &AppState) -> ServiceProbe {
    if state.settings.startup_mode().is_octo() {
        let lib_state = state.own_library.state().get();
        let songs = lib_state.live_present_count();
        let detail = if let Some(pass) = &lib_state.pass {
            octo_library_scan_detail(pass, songs)
        } else {
            let albums = match state.own_library.live_store() {
                Some(store) => crate::services::library_server::query::LibraryQuery::new(store)
                    .library_counts(crate::services::library_server::query::LibraryScope::All)
                    .await
                    .map(|(_, albums)| albums)
                    .unwrap_or(0),
                None => 0,
            };
            format!("Octo built-in library ({songs} songs, {albums} albums)")
        };
        return ServiceProbe::new(true, detail);
    }
    let url = state.settings.current().subsonic.url.clone().unwrap_or_default();
    if is_blank(&url) {
        return ServiceProbe::new(false, "Not set up yet. Enter your server under Music server.");
    }
    // Navidrome's /rest/ping requires auth, but it returns 200 with an error body even on bad
    // credentials, which proves connectivity.
    let target = format!(
        "{}/rest/ping?u=probe&p=probe&v=1.16.1&c=octo&f=json",
        url.trim_end_matches('/')
    );
    match probe_get(state, &target).await {
        Ok(status) => ServiceProbe::new(
            status.is_success(),
            format!("HTTP {} from {url}", status.as_u16()),
        ),
        Err(message) => ServiceProbe::new(false, message),
    }
}

async fn probe_slskd(state: &AppState) -> ServiceProbe {
    if state.soulseek_link.is_off() {
        return ServiceProbe::new(true, "Off. Optional.").unconfigured();
    }
    // slskd answering is not slskd able to search: it can be up and out of Soulseek.
    let reading = state.soulseek_link.read(true).await;
    let hold = state.settings.current().soulseek.effective_outage_hold_hours();
    let (up, warning, detail) = octo_core::soulseek::soulseek_link::describe(reading.as_ref(), hold);
    ServiceProbe::new(up, detail).warning(warning)
}

/// Lidarr's card: how Lidarr answers, and the follows Octo cannot settle, whatever Lidarr answers
/// now (a follow outlives a Lidarr cleared from the settings).
async fn probe_lidarr(state: &AppState) -> ServiceProbe {
    let mut probe = probe_lidarr_service(state).await;
    probe.follows = state
        .lidarr_hearts
        .unsettled_follows()
        .into_iter()
        .map(|follow| {
            json!({
                "follow": follow.follow,
                "artist": follow.artist,
                "album": follow.album,
                "text": CANNOT_SEE,
            })
        })
        .collect();
    probe
}

async fn probe_lidarr_service(state: &AppState) -> ServiceProbe {
    let settings = state.settings.current();
    let lidarr = &settings.lidarr;
    let lidarr_enabled = settings
        .subsonic
        .effective_heart_download_sources()
        .iter()
        .any(|step| {
            step.source == HeartDownloadSource::Lidarr
                && (step.song_enabled == Some(true) || step.album_enabled == Some(true))
        });
    // An absent optional service is a calm state, not a warning: most installs never configure
    // Lidarr and their dashboard should not carry a permanent yellow dot for it. Yellow means
    // "you enabled it but haven't finished setting it up": incomplete config, as opposed to an
    // outage.
    if lidarr.base_url.as_deref().is_none_or(is_blank) || lidarr.api_key.as_deref().is_none_or(is_blank) {
        return if lidarr_enabled {
            ServiceProbe::new(true, "selected but not configured").warning(true)
        } else {
            ServiceProbe::new(true, "Not set up. Optional.").unconfigured()
        };
    }
    if lidarr_enabled
        && (lidarr.root_folder_path.as_deref().is_none_or(is_blank)
            || lidarr.quality_profile_id <= 0
            || lidarr.metadata_profile_id <= 0)
    {
        return ServiceProbe::new(true, "select a root folder and profiles").warning(true);
    }
    if !state.lidarr_client.is_reachable().await {
        return ServiceProbe::new(false, "unreachable / API key invalid");
    }
    match lidarr_indexer_lines(state).await {
        Some(lines) => {
            let mut probe = ServiceProbe::new(true, lines).warning(true);
            probe.indexers = true;
            probe
        }
        None => ServiceProbe::new(true, "reachable"),
    }
}

/// What Lidarr's card says of its indexers, or None when nothing is wrong with them: hearts
/// waiting for them (their holds), and Lidarr's own health read now saying no indexer can search.
/// A health read that fails says nothing; the card already says Lidarr answers.
async fn lidarr_indexer_lines(state: &AppState) -> Option<String> {
    let waiting = state
        .soulseek_holds
        .snapshot()
        .iter()
        .any(|record| record.waiting_for == Some(WaitingFor::LidarrIndexers));
    let none_can_search = state
        .lidarr_client
        .health()
        .await
        .is_ok_and(|checks| indexer_health(&checks) == IndexerHealth::NoneCanSearch);
    let lines: Vec<&str> = [
        waiting.then(|| waiting_line(WaitingFor::LidarrIndexers)),
        none_can_search.then_some(NO_INDEXER_SEARCHES),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!lines.is_empty()).then(|| lines.join(". "))
}

async fn probe_you_tube_shim(state: &AppState) -> ServiceProbe {
    let shim = state
        .settings
        .raw("YouTube:ShimUrl")
        .unwrap_or_else(|| "http://yt-dlp-shim:8080".to_string());
    let target = format!("{}/health", shim.trim_end_matches('/'));
    match probe_get(state, &target).await {
        Ok(status) if status.is_success() && shim_is_old(state, &shim).await => {
            ServiceProbe::new(true, OLD_SHIM).warning(true)
        }
        Ok(status) => ServiceProbe::new(status.is_success(), format!("HTTP {}", status.as_u16())),
        Err(message) => ServiceProbe::new(false, message),
    }
}

/// Whether the shim is one from before fresh lookups, which hearts need to check what played: a
/// shim that has them marks every answer to `fresh=1` with its header, its refusal of a request
/// naming no video included, so asking that resolves nothing. An older shim answers without it.
/// A shim that does not answer the question is not called old: its health already said it works.
async fn shim_is_old(state: &AppState, shim: &str) -> bool {
    let target = format!("{}/facts?fresh=1&bg=1", shim.trim_end_matches('/'));
    let Ok(request) = state.http.get(&target).timeout(PROBE_TIMEOUT).build() else {
        return false;
    };
    match state.http.execute(request).await {
        Ok(answer) => answer.headers().get(FRESH_HEADER).and_then(|v| v.to_str().ok()) != Some("1"),
        Err(_) => false,
    }
}

/// octo-sonic, which reads every song for its transition profile and, while Sounds alike is
/// on, for how it sounds. Probed either way: it runs for transitions with Sounds alike off.
async fn probe_sonic(state: &AppState) -> ServiceProbe {
    let radio = state.settings.current().radio_sources.clone();
    let target = format!("{}/health", radio.sonic_url.trim_end_matches('/'));
    let request = match state.http.get(&target).timeout(PROBE_TIMEOUT).build() {
        Ok(request) => request,
        Err(e) => return ServiceProbe::new(false, format!("An invalid request URI was provided. {e}")),
    };
    let response = match state.http.execute(request).await {
        Ok(response) => response,
        Err(e) => return ServiceProbe::new(false, probe_failure(&e)),
    };
    let status = response.status();
    let body = response.bytes().await.unwrap_or_default();
    let document =
        serde_json::from_slice::<serde_json::Value>(if body.is_empty() { b"{}" } else { &body }).ok();
    let says = |name: &str| {
        document
            .as_ref()
            .and_then(|d| d.get(name))
            .and_then(serde_json::Value::as_bool)
    };
    if status.is_success() {
        let sound = radio.sounds_alike && says("soundsAlike") != Some(false);
        let profiles = document
            .as_ref()
            .and_then(|d| d.get("transitionVersion"))
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|v| v > 0);
        return match (sound, profiles) {
            (true, _) => ServiceProbe::new(true, "reachable"),
            (false, true) => ServiceProbe::new(true, "running for transitions; Sounds alike is off"),
            (false, false) => ServiceProbe::new(true, "Sounds alike is off").unconfigured(),
        };
    }
    // An octo-sonic from before transition profiles, turned off in .env
    // (RADIO_SOUNDS_ALIKE=false): off, like the switch, not a fault.
    if says("off") == Some(true) {
        return ServiceProbe::new(true, "Sounds alike is off in .env").unconfigured();
    }
    ServiceProbe::new(
        false,
        if status.as_u16() == 503 {
            "cannot see the music folder".to_string()
        } else {
            format!("HTTP {}", status.as_u16())
        },
    )
}

async fn probe_last_fm(state: &AppState) -> ServiceProbe {
    let key = state.settings.current().last_fm.api_key.clone();
    // Optional: without a key search still finds outside songs and albums through Deezer, and
    // radio uses its other sources. Red here read as a broken install.
    if key.is_empty() {
        return ServiceProbe::new(
            true,
            "No API key. Search finds outside songs through Deezer; Last.fm radio and scrobbling are off. Optional.",
        )
        .unconfigured();
    }
    // A key Last.fm refuses is asked nothing more here: the background probe asks again.
    let record = state.last_fm.key();
    if !record.usable("track.getinfo") {
        return ServiceProbe::new(true, LAST_FM_REFUSED).warning(true);
    }
    let target = format!(
        "https://ws.audioscrobbler.com/2.0/?method=track.getInfo&artist=cher&track=believe&api_key={key}&format=json"
    );
    let seq = record.begin();
    let request = match state.http.get(&target).timeout(PROBE_TIMEOUT).build() {
        Ok(request) => request,
        Err(e) => return ServiceProbe::new(false, format!("An invalid request URI was provided. {e}")),
    };
    let answer = match state.http.execute(request).await {
        Ok(response) => match crate::services::framework::HttpAnswer::read(response).await {
            Ok(answer) => answer,
            Err(e) => return ServiceProbe::new(false, e.to_string()),
        },
        Err(e) => return ServiceProbe::new(false, probe_failure(&e)),
    };
    let verdict = last_fm_key::classify(&answer);
    record.note(&key, "track.getinfo", seq, verdict);
    match verdict {
        KeyVerdict::Refused(_) => ServiceProbe::new(true, LAST_FM_REFUSED).warning(true),
        _ => ServiceProbe::new(answer.is_success(), format!("HTTP {}", answer.status.as_u16())),
    }
}

/// The status line for a key Last.fm refuses: not a failure, since radio and search go on without
/// it.
pub const LAST_FM_REFUSED: &str = "Last.fm refused this API key. From December 1, 2026 a key works only on an account with Last.fm Pro. Search finds outside songs through Deezer, and your stations keep their songs until Last.fm takes the key again.";

/// Where albums, artists and song details come from: Deezer, or Apple Music's catalog standing in
/// where Deezer does not serve the server or cannot be reached. Read from the reach; asks nothing.
fn probe_catalog(state: &AppState) -> ServiceProbe {
    catalog_probe(state.deezer_reach.as_ref().map(|reach| reach.reach()))
}

fn catalog_probe(reach: Option<Reach>) -> ServiceProbe {
    let Some(reach) = reach else {
        return ServiceProbe::new(true, "Deezer answers.");
    };
    match reach {
        Reach::Unknown => ServiceProbe::new(true, "Checking Deezer…"),
        Reach::Open { .. } => ServiceProbe::new(true, "Deezer answers."),
        Reach::Closed { country, .. } => ServiceProbe::new(
            true,
            format!(
                "Deezer does not serve {}, so albums, artists and song details come from Apple Music's catalog.",
                if country.is_empty() { "this server's country" } else { country.as_str() }
            ),
        ),
        Reach::Unreachable { error } => ServiceProbe::new(
            true,
            format!(
                "Octo cannot reach Deezer ({error}), so albums, artists and song details come from Apple Music's catalog."
            ),
        )
        .warning(true),
    }
}

/// `now` in the round-trip form with an offset: seven fraction digits and `+00:00`.
fn round_trip_offset(now: chrono::DateTime<Utc>) -> String {
    format!(
        "{}.{:07}+00:00",
        now.format("%Y-%m-%dT%H:%M:%S"),
        now.timestamp_subsec_nanos() / 100
    )
}

/// `GET /api/admin/status`: a quick health snapshot of each backing service, so the dashboard
/// shows at a glance whether Octo can reach Navidrome, slskd, Lidarr, the yt-dlp shim, octo-sonic
/// and Last.fm, and the downloads card's lines (`downloads`, see [`download_lines`]), and whether
/// this build carries Octo's own AcoustID key (`acoustIdBuiltInKey`, which the AcoustID key's
/// setting says), and how many crash reports are new (`crashes.new`, left out when the crash
/// store cannot answer). Open without a sign-in, but then it answers only `ok` and `configured` per
/// service (see [`anonymous_status`]).
pub async fn get_status(
    State(state): State<AppState>,
    caller: Caller,
    local_port: Option<Extension<LocalPort>>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
) -> Response {
    if !caller_of(&caller).is_some_and(AdminCaller::is_admin) {
        return json_ok(&anonymous_status(&state).await);
    }
    let (mut services, mornye) = tokio::join!(probe_all(&state), mornye_row(&state));
    // Only for an admin, so a signed-out caller never learns that a Mornye exists, and only while
    // Mornye is switched on: a server that never set it up lists no row for it.
    if let Some(mornye) = mornye {
        services.insert("mornye".to_string(), mornye);
    }
    let mode = state.settings.current().server.mode;
    let mut body = json!({
        "serverMode": mode.as_str(),
        "octo": ServiceProbe::new(true, "Octo is responding"),
        "services": services,
        "downloads": download_lines(&state),
        "acoustIdBuiltInKey": state.acoust_id.has_built_in_key(),
        "acoustIdLink": state.acoust_id.link_view(),
        "memory": memory_json(&state, process_rss_bytes()),
        "time": round_trip_offset(Utc::now()),
    });
    body["startupMode"] = json!(state.settings.startup_mode().mode().as_str());
    body["pendingMode"] = json!(pending_mode_words(state.settings.pending_mode()));
    body["playerUrl"] = json!(player_url_for(
        &state,
        local_port.as_deref(),
        scheme.as_deref(),
        &headers
    ));
    if state.settings.startup_mode().is_octo() {
        let library = own_library_json(&state).await;
        let streaming_tracks = state
            .user_data
            .hybrid_progress()
            .await
            .ok()
            .map(|p| p.streaming_count)
            .filter(|&n| n > 0);
        let detail = services
            .get("navidrome")
            .and_then(|v| v.get("detail"))
            .and_then(|v| v.as_str())
            .unwrap_or("Octo built-in library");
        body["musicBackend"] = json!({
            "kind": "octo",
            "name": "Octo Web Player",
            "connected": true,
            "configured": true,
            "scanning": library["scanning"],
            "scanPhase": library["scanPhase"],
            "scanListed": library["scanListed"],
            "scanRead": library["scanRead"],
            "scanTotal": library["scanTotal"],
            "webUrl": "/player/",
            "tracks": library["songs"],
            "albums": library["albums"],
            "artists": library["artists"],
            "streamingTracks": streaming_tracks,
            "detail": detail,
        });
        body["library"] = library;
        body["rescanAuthenticated"] = json!(true);
    } else {
        body["musicBackend"] = external_music_backend_json(&state, services.get("navidrome")).await;
    }
    // How many crash groups are new, for the dashboard's badge; left out when the store cannot
    // answer, so a broken store never takes the status page down.
    if let Some(crashes) = crate::controllers::crash_reports::admin::status_crashes(&state).await {
        body["crashes"] = crashes;
    }
    json_ok(&body)
}

/// Octo's own library and its scan as the status names them. `scanRead` counts reads as they
/// finish, ahead of the committed `songs`, so a scan can be followed song by song.
async fn own_library_json(state: &AppState) -> serde_json::Value {
    let lib_cell = state.own_library.state();
    let lib_state = lib_cell.get();
    let pass = lib_state.pass.as_ref();
    let (albums, artists) = match state.own_library.live_store() {
        Some(store) => crate::services::library_server::query::LibraryQuery::new(store)
            .album_and_artist_counts()
            .await
            .unwrap_or((0, 0)),
        None => (0, 0),
    };
    json!({
        "songs": lib_state.live_present_count(),
        "albums": albums,
        "artists": artists,
        "scanning": pass.is_some(),
        "scanPhase": pass.map(|p| match p.phase {
            PassPhase::Listing => "listing",
            PassPhase::Reading => "reading",
            PassPhase::Reconciling => "reconciling",
        }),
        "scanKind": pass.map(|p| p.kind.name()),
        "scanListed": pass.map(|p| p.listed),
        "scanRead": pass.map(|p| p.read.max(lib_cell.reads_finished(p.lib, p.pass)).min(p.to_read.max(p.read))),
        "scanTotal": pass.map(|p| p.to_read),
        "scanElapsedMs": pass.map(|p| (Utc::now().timestamp_millis() - p.started_ms).max(0)),
    })
}

/// `GET /api/admin/library-scan`: the running mode, the player's address and, in Octo mode, Octo's
/// own library with its scan. It probes no service, so the Library scan page can ask twice a second.
pub async fn library_scan(
    State(state): State<AppState>,
    local_port: Option<Extension<LocalPort>>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
) -> Response {
    let mut body = json!({
        "startupMode": state.settings.startup_mode().mode().as_str(),
        "playerUrl": player_url_for(&state, local_port.as_deref(), scheme.as_deref(), &headers),
    });
    if state.settings.startup_mode().is_octo() {
        body["library"] = own_library_json(&state).await;
    }
    json_ok(&body)
}

/// What the dashboard says while a saved server mode waits on a restart: nothing when the saved
/// mode is the one this process runs in.
fn pending_mode_words(pending: Option<octo_core::settings::ServerMode>) -> Option<&'static str> {
    match pending? {
        octo_core::settings::ServerMode::Octo => Some("Restart to finish moving to Octo's own library."),
        octo_core::settings::ServerMode::Navidrome => Some("Restart to finish moving back to Navidrome."),
    }
}

/// Where the dashboard's links into the web player go. On the main port a path is enough. On the
/// dashboard's own port they name the main port: the public address when one is set, else this
/// request's host on the main port.
fn player_url(
    public_url: Option<String>,
    on_admin_port: bool,
    scheme: &str,
    host: Option<&str>,
    main_port: u16,
) -> String {
    const PLAYER_PATH: &str = "/player/";
    if !on_admin_port {
        return PLAYER_PATH.to_string();
    }
    if let Some(public) = public_url {
        return format!("{}{PLAYER_PATH}", public.trim_end_matches('/'));
    }
    // A Host header is a host and an optional port. One naming a user, a path, a query or a
    // fragment is not followed.
    let Some(host) = host
        .map(str::trim)
        .filter(|host| !host.is_empty() && !host.contains(['@', '/', '\\', '?', '#']))
    else {
        return PLAYER_PATH.to_string();
    };
    // The forwarded scheme can name anything; only the two web schemes are written.
    let scheme = if scheme.trim().eq_ignore_ascii_case("https") {
        "https"
    } else {
        "http"
    };
    let Ok(mut url) = url::Url::parse(&format!("{scheme}://{host}/")) else {
        return PLAYER_PATH.to_string();
    };
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return PLAYER_PATH.to_string();
    }
    if url.set_port(Some(main_port)).is_err() {
        return PLAYER_PATH.to_string();
    }
    url.set_path(PLAYER_PATH);
    url.to_string()
}

/// The web player's address as this request should link to it (see [`player_url`]). A request
/// without a [`LocalPort`] came in on the main port.
pub(crate) fn player_url_for(
    state: &AppState,
    local_port: Option<&LocalPort>,
    scheme: Option<&RequestScheme>,
    headers: &HeaderMap,
) -> String {
    let main_port = crate::host::bind_address(std::env::var("ASPNETCORE_URLS").ok().as_deref()).port();
    player_url(
        crate::services::family::public_address::public_url(state),
        local_port.is_some_and(|port| port.0 != main_port),
        scheme.map_or("http", |scheme| scheme.0.as_str()),
        headers
            .get(axum::http::header::HOST)
            .and_then(|value| value.to_str().ok()),
        main_port,
    )
}

const EXTERNAL_META_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_EXTERNAL_META_BYTES: usize = 256 * 1024;

async fn read_capped_json_response(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Option<serde_json::Value> {
    if !resp.status().is_success() {
        return None;
    }
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return None;
    }
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return None;
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).ok()
}

/// Builds honest launchpad metadata for an external Navidrome or OpenSubsonic server without
/// ever fabricating zero counts when the remote server does not expose them.
async fn external_music_backend_json(
    state: &AppState,
    nav_probe: Option<&serde_json::Value>,
) -> serde_json::Value {
    let settings = state.settings.current();
    let raw_url = settings.subsonic.url.as_deref().unwrap_or("").trim();
    let configured = !is_blank(raw_url);
    let safe_web_url = if configured {
        url::Url::parse(raw_url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|mut u| {
                let _ = u.set_username("");
                let _ = u.set_password(None);
                u.as_str().trim_end_matches('/').to_string()
            })
    } else {
        None
    };
    let connected = configured
        && nav_probe
            .and_then(|v| v.get("ok"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let detail = nav_probe
        .and_then(|v| v.get("detail"))
        .and_then(|v| v.as_str())
        .unwrap_or(if configured {
            ""
        } else {
            "Not set up yet. Enter your server under Music server."
        });

    let mut kind = "navidrome";
    let mut name = "Navidrome".to_string();
    let mut tracks: Option<u64> = None;
    let mut scanning = false;

    if connected && let Some(base) = safe_web_url.as_deref() {
        let admin_user = settings
            .subsonic
            .admin_username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let admin_pass = settings
            .subsonic
            .admin_password
            .as_deref()
            .filter(|s| !s.is_empty());

        if let (Some(u), Some(p)) = (admin_user, admin_pass) {
            let salt_full = uuid::Uuid::new_v4().simple().to_string();
            let salt = &salt_full[..12];
            let token = {
                use md5::Digest as _;
                hex::encode(md5::Md5::digest(format!("{p}{salt}").as_bytes()))
            };
            if let Ok(resp) = state
                .http
                .get(format!("{base}/rest/getScanStatus"))
                .query(&[
                    ("u", u),
                    ("t", token.as_str()),
                    ("s", salt),
                    ("v", "1.16.1"),
                    ("c", "octo"),
                    ("f", "json"),
                ])
                .timeout(EXTERNAL_META_TIMEOUT)
                .send()
                .await
                && let Some(val) = read_capped_json_response(resp, MAX_EXTERNAL_META_BYTES).await
                && let Some(sr) = val.get("subsonic-response")
            {
                if let Some(server_type) = sr.get("type").and_then(|v| v.as_str()).map(str::trim)
                    && !server_type.is_empty()
                    && !server_type.to_ascii_lowercase().contains("navidrome")
                {
                    kind = "subsonic";
                    name = server_type.to_string();
                }
                if let Some(scan) = sr.get("scanStatus") {
                    tracks = scan.get("count").and_then(|v| v.as_u64());
                    scanning = scan.get("scanning").and_then(|v| v.as_bool()).unwrap_or(false);
                }
            }
        }
    }

    json!({
        "kind": kind,
        "name": name,
        "connected": connected,
        "configured": configured,
        "scanning": scanning,
        "webUrl": safe_web_url,
        "tracks": tracks,
        "albums": serde_json::Value::Null,
        "artists": serde_json::Value::Null,
        "streamingTracks": serde_json::Value::Null,
        "detail": detail,
    })
}

/// The big caches' sizes and the process's resident memory, for an admin. `processRssBytes` is
/// left out when it could not be read, and `appleCatalog` when the server wires no catalog.
fn memory_json(state: &AppState, rss_bytes: Option<u64>) -> serde_json::Value {
    let covers = state.cover_art_aggregator.stats();
    let badged = state.cover_art_service.badged_stats();
    let cuts = state.local_cover_cache.cut_stats();
    let lists = state.animated_art.playlist_stats();
    let mut memory = json!({
        "coverArt": { "entries": covers.entries, "bytes": covers.size, "limitBytes": covers.limit },
        "badgedCovers": { "entries": badged.entries, "bytes": badged.bytes, "limitBytes": badged.limit_bytes },
        "coverCuts": { "entries": cuts.entries, "bytes": cuts.bytes, "limitBytes": cuts.limit_bytes },
        "animatedArtLists": { "entries": lists.entries, "bytes": lists.size, "limitBytes": lists.limit },
    });
    if let Some(apple) = &state.apple_catalog {
        let kept = apple.cache_stats();
        memory["appleCatalog"] = json!({ "entries": kept.entries, "kib": kept.size, "limitKib": kept.limit });
    }
    if let Some(rss) = rss_bytes {
        memory["processRssBytes"] = json!(rss);
    }
    memory
}

/// The process's resident memory in bytes, `VmRSS` in `/proc/self/status`.
fn process_rss_bytes() -> Option<u64> {
    process_rss_bytes_at(Path::new("/proc/self/status"))
}

/// [`process_rss_bytes`] from the status file at `path`. `None` when it cannot be read or has no
/// `VmRSS` line, said once at debug.
fn process_rss_bytes_at(path: &Path) -> Option<u64> {
    static UNREAD_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let rss = std::fs::read_to_string(path)
        .ok()
        .as_deref()
        .and_then(vm_rss_bytes);
    if rss.is_none() && !UNREAD_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        debug!(
            "The process's resident memory could not be read from {}",
            path.display()
        );
    }
    rss
}

/// The `VmRSS:` line of a `/proc/<pid>/status` text, in bytes (the file counts in kB of 1024).
fn vm_rss_bytes(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut words = line.split_whitespace();
    let kib: u64 = words.next()?.parse().ok()?;
    (words.next() == Some("kB")).then_some(kib * 1024)
}

/// Mornye's row of the admin status, kept between answers so a slow Mornye never holds the
/// status up: one probe at a time, each keeping its row for Mornye's settings as they were when
/// it was asked.
pub struct MornyeRowKeeper {
    kept: parking_lot::Mutex<Option<KeptRow>>,
    asking: std::sync::atomic::AtomicBool,
    #[allow(
        clippy::disallowed_types,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    answered: tokio::sync::Notify,
    /// How long a status answer waits for a probe, in milliseconds.
    wait_ms: std::sync::atomic::AtomicU64,
}

/// A row a probe kept: the address it asked, how many times Mornye's settings had changed when
/// it was asked (`SettingsStore::spotiflac_changes`), and the row.
struct KeptRow {
    url: String,
    changes: u64,
    row: serde_json::Value,
}

impl Default for MornyeRowKeeper {
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    fn default() -> Self {
        MornyeRowKeeper {
            kept: parking_lot::Mutex::new(None),
            asking: std::sync::atomic::AtomicBool::new(false),
            answered: tokio::sync::Notify::new(),
            wait_ms: std::sync::atomic::AtomicU64::new(Self::WAIT.as_millis() as u64),
        }
    }
}

impl MornyeRowKeeper {
    /// How long a status answer waits for a probe of Mornye before it uses the kept row.
    pub const WAIT: Duration = Duration::from_secs(1);

    fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Waits `wait` for a probe instead (tests).
    #[cfg(test)]
    pub(super) fn set_wait(&self, wait: Duration) {
        self.wait_ms
            .store(wait.as_millis() as u64, std::sync::atomic::Ordering::Relaxed);
    }

    /// The row the last probe of the Mornye at `url` kept, while Mornye's settings have not
    /// changed since it was asked (`changes` is the count now): any change, a switch off and on
    /// again included, wants a new probe. Other settings changing does not.
    pub(super) fn kept_for(&self, url: &str, changes: u64) -> Option<serde_json::Value> {
        self.kept
            .lock()
            .as_ref()
            .filter(|kept| kept.url == url && kept.changes == changes)
            .map(|kept| kept.row.clone())
    }

    /// Keeps `row`, from a probe of the Mornye at `asked` begun when Mornye's settings had
    /// changed `changes` times. One that outlived a change is kept too, but [`Self::kept_for`]
    /// never shows it. Each probe reads the count while it alone may probe, so a later probe
    /// never keeps an older count.
    pub(super) fn keep(&self, changes: u64, asked: String, row: serde_json::Value) {
        *self.kept.lock() = Some(KeptRow {
            url: asked,
            changes,
            row,
        });
    }
}

/// Ends a probe: lets the next one start and wakes the answers waiting for it, also when the
/// probe stopped short.
struct ProbeDone(AppState);

impl Drop for ProbeDone {
    fn drop(&mut self) {
        let keeper = &self.0.mornye_row;
        keeper.asking.store(false, std::sync::atomic::Ordering::Release);
        keeper.answered.notify_waiters();
    }
}

/// Mornye's row for an admin: None while Mornye is switched off. Switched on with no address, a
/// warning that says so. Otherwise the row of a probe that answers within the keeper's wait
/// ([`MornyeRowKeeper::WAIT`]), else the row the last probe kept while Mornye's settings stayed
/// as they are, else a warning that Mornye has not answered yet; a probe still asking keeps its
/// row for the next answer.
async fn mornye_row(state: &AppState) -> Option<serde_json::Value> {
    let snapshot = state.settings.current();
    let settings = &snapshot.spotiflac;
    if !settings.enabled {
        return None;
    }
    if !settings.is_on() {
        return Some(json!(
            ServiceProbe::new(
                true,
                "Switched on, but it has no address. Set it on the Mornye page."
            )
            .warning(true)
        ));
    }
    let url = settings.effective_url();
    let keeper = &state.mornye_row;
    #[allow(
        clippy::disallowed_methods,
        reason = "a network fetch's or encoder's progress, never a root's result"
    )]
    let answered = keeper.answered.notified();
    tokio::pin!(answered);
    answered.as_mut().enable();
    if !keeper.asking.swap(true, std::sync::atomic::Ordering::AcqRel) {
        let state = state.clone();
        // Read while this probe alone may probe: the count first, so a change after it makes the
        // row one no status shows.
        let changes = state.settings.spotiflac_changes();
        let asked = state.settings.current().spotiflac.effective_url();
        tokio::spawn(async move {
            let done = ProbeDone(state.clone());
            let row = probe_mornye(&state).await;
            state.mornye_row.keep(changes, asked, row);
            drop(done);
        });
    }
    let _ = tokio::time::timeout(keeper.wait(), answered).await;
    Some(
        keeper
            .kept_for(&url, state.settings.spotiflac_changes())
            .unwrap_or_else(|| json!(ServiceProbe::new(true, "Mornye has not answered yet.").warning(true))),
    )
}

/// Mornye's row: off (optional), unreachable, its check paused (with "pass" when the dashboard can
/// pass it), its utilities extension missing, or its name and version.
pub(super) async fn probe_mornye(state: &AppState) -> serde_json::Value {
    if !state.spotiflac.settings().is_on() {
        return json!(ServiceProbe::new(true, "Off. Optional.").unconfigured());
    }
    let status = match tokio::time::timeout(PROBE_TIMEOUT, super::spotiflac::mornye_status(state, "")).await {
        Ok(status) => status,
        Err(_) => {
            return json!(ServiceProbe::new(
                false,
                "Mornye did not answer within 5 seconds."
            ));
        }
    };
    let text = |key: &str| {
        status
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    if !status.get("reachable").and_then(|v| v.as_bool()).unwrap_or(false) {
        return json!(ServiceProbe::new(false, text("problem")));
    }
    if status
        .get("utilitiesMissing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return json!(
            ServiceProbe::new(
                true,
                "Mornye needs its utilities extension, which your registry does not list."
            )
            .warning(true)
        );
    }
    let now = Utc::now();
    let next_try = status
        .get("checks")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|check| check.get("pausedUntilUtc").and_then(|v| v.as_str()))
        .filter_map(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|t| t.with_timezone(&Utc))
        .min();
    let flag = |key: &str| status.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    if flag("paused") {
        let detail = match next_try {
            Some(until) => format!(
                "Check paused; next try {}",
                octo_core::spotiflac::check::until_words(until, now)
            ),
            None => "Check paused".to_string(),
        };
        let mut row = json!(ServiceProbe::new(true, detail).warning(true));
        // The same rule as the dashboard's Pass button, decided once in the status.
        if flag("passable")
            && let Some(object) = row.as_object_mut()
        {
            object.insert("action".to_string(), json!("pass"));
        }
        return row;
    }
    let version = text("version");
    json!(ServiceProbe::new(
        true,
        if version.is_empty() {
            "Mornye".to_string()
        } else {
            format!("Mornye {version}")
        }
    ))
}

/// The downloads card's lines: what Octo's checks of downloads by their sound cannot do right
/// now, in the order the card shows them, each with its `id` and whether it is a `warning` (AcoustID
/// switched off is a choice, so it only informs). The line for imported downloads going unchecked
/// names the setting its switch turns on (`turnOn`), the same one the Verify downloads card's
/// switch saves. Empty when there is nothing to say.
fn download_lines(state: &AppState) -> Vec<serde_json::Value> {
    let holds = state.soulseek_holds.snapshot();
    let waits_for_acoust_id = holds
        .iter()
        .any(|record| record.waiting_for == Some(WaitingFor::AcoustId));
    let line = |id: &str, text: &str, warning: bool| json!({ "id": id, "text": text, "warning": warning });
    let mut lines = Vec::new();
    if !state.settings.current().soulseek.verify_downloads {
        let mut off = line("verificationOff", VERIFICATION_OFF, true);
        off["turnOn"] = json!(VERIFY_DOWNLOADS_SETTING);
        lines.push(off);
    }
    if state.acoust_id.built_in_key_refused() {
        lines.push(line("builtInKeyRefused", BUILT_IN_KEY_REFUSED, true));
    }
    lines.extend(account_line(&state.acoust_id.link_view()));
    // Off by its setting or for want of an application key; off for want of a user key has the
    // account line instead.
    if !state.acoust_id.is_on() && !state.acoust_id.needs_user_key() {
        lines.push(line("acoustIdOff", ACOUST_ID_OFF, false));
    }
    if waits_for_acoust_id {
        lines.push(line("acoustIdHolds", ACOUST_ID_HOLDS, true));
    }
    if state.acoust_id.submission_key_refused() {
        lines.push(line("submissionKeyRefused", SUBMISSION_KEY_REFUSED, true));
    }
    lines
}

/// The downloads card's one AcoustID account line, read from the account row's state alone: a
/// prompt to connect while no user key is in use (a warning once lookups need one, or from the
/// date), a wait while a link waits for the person, a link made through another application key.
/// None while a key is in use or AcoustID is off for another reason. `connect` marks a line whose
/// button runs Connect; a waiting line carries the page to approve on.
pub fn account_line(view: &LinkView) -> Option<serde_json::Value> {
    let (id, text, warning, connect) = match view.state {
        "idle" | "pastedRefused" | "declined" | "expired" | "revoked" | "unknown" if view.needs_key => {
            ("acoustIdNeedsKey", ACOUST_ID_NEEDS_KEY, true, true)
        }
        "idle" | "pastedRefused" | "declined" | "expired" | "revoked" | "unknown" => {
            if view.deadline_passed {
                ("acoustIdConnect", ACOUST_ID_CONNECT_AFTER, true, true)
            } else {
                ("acoustIdConnect", ACOUST_ID_CONNECT_BEFORE, false, true)
            }
        }
        "pending" | "checking" => ("acoustIdPending", ACOUST_ID_PENDING, false, false),
        "otherApp" => ("acoustIdOtherApp", ACOUST_ID_OTHER_APP, true, true),
        _ => return None,
    };
    let mut line = json!({ "id": id, "text": text, "warning": warning });
    if connect {
        line["connect"] = json!(true);
    }
    if let Some(url) = view.url.as_deref().filter(|_| id == "acoustIdPending") {
        line["url"] = json!(url);
    }
    Some(line)
}

/// Every service's probe, by name. They run in parallel: the total is the slowest, not the sum.
async fn probe_all(state: &AppState) -> serde_json::Map<String, serde_json::Value> {
    let (navidrome, slskd, lidarr, shim, sonic, lastfm) = tokio::join!(
        probe_navidrome(state),
        probe_slskd(state),
        probe_lidarr(state),
        probe_you_tube_shim(state),
        probe_sonic(state),
        probe_last_fm(state),
    );
    [
        ("navidrome", navidrome),
        ("slskd", slskd),
        ("lidarr", lidarr),
        ("ytDlpShim", shim),
        ("sonic", sonic),
        ("lastfm", lastfm),
        ("catalog", probe_catalog(state)),
    ]
    .into_iter()
    .map(|(name, probe)| (name.to_string(), json!(probe)))
    .collect()
}

/// The signed-out status answer, kept ten seconds (`AnonymousStatusFor`), with when it was made.
pub struct AnonymousStatusCache {
    kept: tokio::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>,
}

impl Default for AnonymousStatusCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AnonymousStatusCache {
    pub const KEPT_FOR: Duration = Duration::from_secs(10);

    pub fn new() -> Self {
        AnonymousStatusCache {
            kept: tokio::sync::Mutex::new(None),
        }
    }
}

/// Before a sign-in, status says only whether each service is up: enough for install.sh and for
/// the app to tell this is Octo, and nothing about addresses or errors. Kept ten seconds, because
/// the Last.fm probe spends the API key and this answers anyone. One probe round at a time: a
/// caller arriving meanwhile waits for it and gets its answer.
async fn anonymous_status(state: &AppState) -> serde_json::Value {
    let mut kept = state.anonymous_status.kept.lock().await;
    if let Some((at, answer)) = kept.as_ref()
        && at.elapsed() < AnonymousStatusCache::KEPT_FOR
    {
        return answer.clone();
    }
    let probes = probe_all(state).await;
    // configured too, so an optional service nobody set up reads as off, not as working.
    let services: serde_json::Map<String, serde_json::Value> = probes
        .into_iter()
        .map(|(name, probe)| {
            let ok = probe.get("ok").cloned().unwrap_or(serde_json::Value::Bool(false));
            let configured = probe
                .get("configured")
                .cloned()
                .unwrap_or(serde_json::Value::Bool(true));
            (name, json!({ "ok": ok, "configured": configured }))
        })
        .collect();
    let answer = json!({
        "serverMode": state.settings.current().server.mode.as_str(),
        "octo": { "ok": true },
        "services": services,
        "time": round_trip_offset(Utc::now()),
        "signedIn": false,
    });
    *kept = Some((std::time::Instant::now(), answer.clone()));
    answer
}

/// `GET /api/admin/lidarr/options`: the choices the connected Lidarr offers for add-album
/// defaults.
pub async fn get_lidarr_options(State(state): State<AppState>) -> Response {
    match state.lidarr_client.get_options().await {
        Ok(options) => json_ok(&options),
        Err(e) => object_result(StatusCode::BAD_REQUEST, &json!({ "error": e.to_string() })),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LidarrConnectionTestRequest {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

impl FromBody for LidarrConnectionTestRequest {
    const SHAPE: &'static Shape = text_record!(
        "Octo.Controllers.AdminController+LidarrConnectionTestRequest",
        "baseUrl",
        "apiKey"
    );
}

/// `POST /api/admin/lidarr/test`: tests entered credentials without saving them.
pub async fn test_lidarr_connection(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request: LidarrConnectionTestRequest = match bind_body(&headers, &body, "request") {
        Ok(request) => request,
        Err(res) => return res,
    };
    let current = state.settings.current();
    let key = match lidarr_test_key(
        request.api_key.as_deref(),
        request.base_url.as_deref(),
        current.lidarr.api_key.as_deref(),
        current.lidarr.base_url.as_deref(),
    ) {
        Ok(key) => key,
        Err(words) => {
            return object_result(StatusCode::BAD_REQUEST, &json!({ "ok": false, "error": words }));
        }
    };
    match state
        .lidarr_client
        .test_connection(request.base_url.as_deref().unwrap_or(""), key.unwrap_or(""))
        .await
    {
        Ok(options) => ok(&json!({
            "ok": true,
            "message": "Connected to Lidarr. Choices loaded.",
            "options": options,
        })),
        Err(e) => object_result(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": e.to_string() }),
        ),
    }
}

/// The key `lidarr/test` sends: the page only ever holds the placeholder for a saved key, and
/// testing it means the saved one, but only at the saved address. Sending the saved key to
/// whatever address the request named would let anyone who can reach the admin API have it
/// sent to a server of their own, so the saved key follows the saved address alone, as a save's
/// does (`secrets::secret_sent_elsewhere`, the same comparison), and a new address needs the
/// key typed. Anything other than the placeholder is the key as typed.
fn lidarr_test_key<'a>(
    typed_key: Option<&'a str>,
    typed_url: Option<&str>,
    saved_key: Option<&'a str>,
    saved_url: Option<&str>,
) -> Result<Option<&'a str>, &'static str> {
    if typed_key != Some(super::plumbing::SECRET_PLACEHOLDER) {
        return Ok(typed_key);
    }
    let address = |url: Option<&str>| url.unwrap_or("").trim().trim_end_matches('/').to_string();
    if octo_core::common::dotnet::eq_ignore_case(&address(typed_url), &address(saved_url)) {
        Ok(saved_key)
    } else {
        Err("Retype the Lidarr API key for the new address.")
    }
}

/// `POST /api/admin/restart`: exits the process so docker compose's restart policy brings the
/// container back up with refreshed config. The caller gets its 202 before the shutdown fires.
pub async fn restart(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>) -> Response {
    warn!(
        "{} restarted Octo from the dashboard; it exits in 1s",
        AdminCaller::describe(caller_of(&caller))
    );
    // Fire-and-forget so the response can be returned first.
    let inner = state.inner.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        inner.stop_application();
        tokio::time::sleep(Duration::from_secs(2)).await;
        // Belt and braces: if the graceful stop has not finished in 2s, exit hard so
        // docker-compose treats it as a crash and restarts.
        std::process::exit(1);
    });
    object_result(
        StatusCode::ACCEPTED,
        &json!({ "ok": true, "message": "restarting" }),
    )
}

/// `POST /api/admin/soulseek/rejected-peers/clear`: forgets every peer and file that download
/// verification rejected. The recovery lever for a wrong denial: entries lapse on their own
/// after 30 days, but a user watching a track stop being fetchable should not have to wait a
/// month to find out whether this list is why.
pub async fn clear_rejected_peers(State(state): State<AppState>) -> Response {
    let cleared = state.rejected_peers.clear();
    info!("Rejected-peer memory cleared by admin request ({cleared} entries)");
    ok(&json!({ "cleared": cleared }))
}

/// `POST /api/admin/clear-metadata-cache`: drops every cached metadata answer and cover image.
/// Cached entries expire on their own, so this is a recovery lever rather than routine
/// maintenance: it turns "wait for the TTL" into "fixed now" when a run of throttled upstream
/// calls has left albums or covers looking wrong.
pub async fn clear_metadata_cache(State(state): State<AppState>) -> Response {
    state.deezer_metadata.clear_caches();
    state.cover_art_aggregator.clear_cache();
    info!("Metadata and cover-art caches cleared by admin request");
    ok(&json!({ "cleared": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// A test server whose Navidrome, slskd and shim refuse at once, so the status probes end
    /// quickly.
    fn status_state() -> octo_gate_ticket::Guarded<AppState> {
        let url = format!("http://{}", crate::services::test_support::refused_address());
        let state = AppState::for_tests(octo_core::settings::AppSettings {
            subsonic: octo_core::settings::SubsonicSettings {
                url: Some(url.clone()),
                ..Default::default()
            },
            ..Default::default()
        });
        state.settings.set_raw("Soulseek:BaseUrl", Some(url.as_str()));
        state.settings.set_raw("YouTube:ShimUrl", Some(url.as_str()));
        state
    }

    fn caller(kind: crate::services::admin::AdminCallerKind) -> Caller {
        Some(Extension(AdminCaller::new(Some("someone".into()), kind)))
    }

    async fn status_as(state: &AppState, caller: Caller) -> serde_json::Value {
        use http_body_util::BodyExt;
        let reply = get_status(State(state.clone()), caller, None, None, HeaderMap::new()).await;
        let body = reply.into_body().collect().await.expect("the body").to_bytes();
        serde_json::from_slice(&body).expect("a JSON answer")
    }

    fn repo_file(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{} reads: {e}", path.display()))
    }

    /// The lines of `text` from the first one starting with `from` up to the next one starting
    /// with `to`.
    fn section<'a>(text: &'a str, from: &str, to: &str) -> Vec<&'a str> {
        let mut lines = text.lines().skip_while(|line| !line.starts_with(from));
        let first = lines
            .next()
            .unwrap_or_else(|| panic!("no line starts with {from}"));
        std::iter::once(first)
            .chain(lines.take_while(|line| !line.starts_with(to)))
            .collect()
    }

    fn count_lines<'a>(lines: impl IntoIterator<Item = &'a str>, wanted: &str) -> usize {
        lines.into_iter().filter(|line| line.trim() == wanted).count()
    }

    #[tokio::test]
    async fn only_an_admin_sees_the_memory_object() {
        let state = status_state();
        let admin = status_as(&state, caller(crate::services::admin::AdminCallerKind::Dashboard)).await;
        assert!(admin["memory"]["coverArt"]["entries"].is_u64(), "{admin}");
        assert_eq!(admin["memory"]["coverArt"]["limitBytes"], json!(134_217_728));
        assert_eq!(admin["memory"]["badgedCovers"]["limitBytes"], json!(134_217_728));
        assert_eq!(admin["memory"]["coverCuts"]["limitBytes"], json!(67_108_864));
        assert_eq!(
            admin["memory"]["animatedArtLists"]["limitBytes"],
            json!(16_777_216)
        );

        let listener = status_as(&state, caller(crate::services::admin::AdminCallerKind::Listener)).await;
        assert!(listener.get("memory").is_none(), "{listener}");
        let anyone = status_as(&state, None).await;
        assert!(anyone.get("memory").is_none(), "{anyone}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_admin_reads_the_processs_resident_memory_on_linux() {
        let state = status_state();
        let admin = status_as(&state, caller(crate::services::admin::AdminCallerKind::Dashboard)).await;
        assert!(
            admin["memory"]["processRssBytes"]
                .as_u64()
                .is_some_and(|rss| rss > 0),
            "{admin}"
        );
    }

    #[test]
    fn resident_memory_is_vm_rss_in_bytes() {
        let status = "Name:\tocto\nVmPeak:\t  999999 kB\nVmRSS:\t  123456 kB\nThreads:\t9\n";
        assert_eq!(vm_rss_bytes(status), Some(123_456 * 1024));
        assert_eq!(vm_rss_bytes("Name:\tocto\nThreads:\t9\n"), None);
    }

    #[tokio::test]
    async fn memory_that_cannot_be_read_leaves_its_key_out() {
        let folder = tempfile::tempdir().expect("a temp dir");
        assert_eq!(process_rss_bytes_at(&folder.path().join("status")), None);
        let state = status_state();
        let memory = memory_json(&state, None);
        assert!(memory.get("processRssBytes").is_none(), "{memory}");
        assert_eq!(memory_json(&state, Some(4096))["processRssBytes"], json!(4096));
    }

    #[test]
    fn the_large_allocation_threshold_is_pinned_where_the_server_starts() {
        let pinned_env = "ENV GLIBC_TUNABLES=glibc.malloc.mmap_threshold=131072";
        let pinned_unit = "Environment=GLIBC_TUNABLES=glibc.malloc.mmap_threshold=131072";

        let dockerfile = repo_file("Dockerfile");
        let runtime = dockerfile
            .rsplit("FROM debian:bookworm-slim")
            .next()
            .expect("text after the last runtime FROM");
        assert_ne!(
            runtime.len(),
            dockerfile.len(),
            "the Dockerfile has a bookworm-slim stage"
        );
        assert_eq!(count_lines(runtime.lines(), pinned_env), 1);
        assert_eq!(
            dockerfile.matches("GLIBC_TUNABLES").count(),
            1,
            "named once, in the runtime stage"
        );

        let unit = repo_file("deploy/native/octo.service");
        assert_eq!(count_lines(unit.lines(), pinned_unit), 1);

        let readme = repo_file("README.md");
        let units = section(&readme, "<summary>The example units</summary>", "</details>");
        assert_eq!(count_lines(units.iter().copied(), pinned_unit), 1);
    }

    #[test]
    fn status_time_is_written_as_round_trip_with_an_offset() {
        let now = Utc.with_ymd_and_hms(2026, 10, 4, 8, 7, 57).unwrap()
            + chrono::TimeDelta::nanoseconds(635_173_300);
        assert_eq!(round_trip_offset(now), "2026-10-04T08:07:57.6351733+00:00");
    }

    #[test]
    fn the_music_catalog_card_says_where_albums_come_from_in_each_state() {
        let checking = catalog_probe(Some(Reach::Unknown));
        assert!(checking.ok && !checking.warning);
        assert_eq!(checking.detail, "Checking Deezer…");
        assert_eq!(catalog_probe(None).detail, "Deezer answers.");
        let open = catalog_probe(Some(Reach::Open {
            country_iso: "US".into(),
            country: "United States of America".into(),
        }));
        assert!(open.ok && !open.warning);
        assert_eq!(open.detail, "Deezer answers.");
        let closed = catalog_probe(Some(Reach::Closed {
            country_iso: "IN".into(),
            country: "India".into(),
        }));
        assert!(closed.ok && !closed.warning, "a closed country is no fault");
        assert_eq!(
            closed.detail,
            "Deezer does not serve India, so albums, artists and song details come from Apple Music's catalog."
        );
        let unreachable = catalog_probe(Some(Reach::Unreachable {
            error: "connection refused".into(),
        }));
        assert!(unreachable.ok && unreachable.warning);
        assert!(
            unreachable
                .detail
                .starts_with("Octo cannot reach Deezer (connection refused)")
        );
    }

    #[test]
    fn player_url_names_the_main_port_only_on_the_dashboard_port() {
        assert_eq!(
            player_url(None, false, "http", Some("192.168.1.5:5275"), 5275),
            "/player/"
        );
        assert_eq!(
            player_url(None, true, "http", Some("192.168.1.5:5276"), 5275),
            "http://192.168.1.5:5275/player/"
        );
        assert_eq!(
            player_url(None, true, "https", Some("[::1]:5276"), 5275),
            "https://[::1]:5275/player/"
        );
        assert_eq!(
            player_url(None, true, "http", Some("octo.lan"), 5275),
            "http://octo.lan:5275/player/"
        );
        assert_eq!(
            player_url(
                Some("https://music.example.com".to_string()),
                true,
                "http",
                Some("10.0.0.2:5276"),
                5275
            ),
            "https://music.example.com/player/"
        );
        assert_eq!(player_url(None, true, "http", None, 5275), "/player/");
    }

    #[test]
    fn player_url_writes_only_web_schemes_and_a_bare_host() {
        assert_eq!(
            player_url(None, true, "javascript", Some("octo.lan:5276"), 5275),
            "http://octo.lan:5275/player/"
        );
        assert_eq!(
            player_url(None, true, " HTTPS ", Some("octo.lan:5276"), 5275),
            "https://octo.lan:5275/player/"
        );
        for host in [
            "evil@octo.lan:5276",
            "user:pass@octo.lan",
            "octo.lan/elsewhere",
            "octo.lan\\elsewhere",
            "octo.lan?next=evil",
            "octo.lan#top",
        ] {
            assert_eq!(
                player_url(None, true, "http", Some(host), 5275),
                "/player/",
                "{host}"
            );
        }
    }

    #[test]
    fn pending_mode_words_name_the_mode_waiting_on_a_restart() {
        use octo_core::settings::ServerMode;
        assert_eq!(pending_mode_words(None), None);
        assert_eq!(
            pending_mode_words(Some(ServerMode::Octo)),
            Some("Restart to finish moving to Octo's own library.")
        );
        assert_eq!(
            pending_mode_words(Some(ServerMode::Navidrome)),
            Some("Restart to finish moving back to Navidrome.")
        );
    }

    #[test]
    fn octo_library_scan_detail_formats_each_phase() {
        use crate::services::own_library::kinds::PassKind;

        let listing = PassNow {
            lib: 1,
            pass: 1,
            kind: PassKind::Whole,
            phase: PassPhase::Listing,
            started_ms: 1_000,
            listed: 512,
            to_read: 0,
            read: 0,
        };
        assert_eq!(
            octo_library_scan_detail(&listing, 0),
            "Octo built-in library: finding music files (512 found)"
        );

        let reading_with_total = PassNow {
            phase: PassPhase::Reading,
            listed: 2827,
            to_read: 2827,
            read: 120,
            ..listing.clone()
        };
        assert_eq!(
            octo_library_scan_detail(&reading_with_total, 120),
            "Octo built-in library: scanning (120 of 2827 songs)"
        );

        let reading_without_total = PassNow {
            phase: PassPhase::Reading,
            listed: 0,
            to_read: 0,
            read: 85,
            ..listing.clone()
        };
        assert_eq!(
            octo_library_scan_detail(&reading_without_total, 85),
            "Octo built-in library: scanning (85 songs)"
        );

        let reconciling = PassNow {
            phase: PassPhase::Reconciling,
            listed: 2827,
            to_read: 2827,
            read: 2827,
            ..listing
        };
        assert_eq!(
            octo_library_scan_detail(&reconciling, 2827),
            "Octo built-in library: finishing scan (2827 songs)"
        );
    }
}

#[cfg(test)]
mod lidarr_test_key_tests {
    use super::lidarr_test_key;
    use crate::controllers::admin::plumbing::SECRET_PLACEHOLDER;

    /// The saved key follows the saved address only; a typed key goes anywhere it is sent.
    #[test]
    fn the_saved_key_follows_the_saved_address_only() {
        let saved = (Some("saved-key"), Some("http://lidarr:8686"));
        let test = |key, url| lidarr_test_key(key, url, saved.0, saved.1);
        assert_eq!(
            test(Some(SECRET_PLACEHOLDER), Some("http://lidarr:8686")),
            Ok(Some("saved-key"))
        );
        assert_eq!(
            test(Some(SECRET_PLACEHOLDER), Some(" HTTP://LIDARR:8686/ ")),
            Ok(Some("saved-key"))
        );
        assert_eq!(
            test(Some(SECRET_PLACEHOLDER), Some("http://evil.example:8686")),
            Err("Retype the Lidarr API key for the new address.")
        );
        assert_eq!(
            test(Some(SECRET_PLACEHOLDER), None),
            Err("Retype the Lidarr API key for the new address.")
        );
        assert_eq!(
            test(Some("typed"), Some("http://evil.example:8686")),
            Ok(Some("typed"))
        );
        assert_eq!(test(None, Some("http://lidarr:8686")), Ok(None));
    }
}
