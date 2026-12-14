//! The process and status actions: the service health dots and the downloads card (`status`), the
//! library path chain (`library-status`), server discovery, Lidarr's choices and connection test,
//! the restart, the fetched-songs log, the hearted downloads, and the two recovery levers (clear
//! rejected peers, clear the metadata caches).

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
use octo_core::lidarr::lidarr_client::LidarrErrorKind;
use octo_core::lidarr::lidarr_heart_acquisition_service::{IndexerHealth, indexer_health};
use octo_core::settings::HeartDownloadSource;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, info, warn};

use super::json_body::bind_body;
use super::json_body::{FromBody, Shape, text_record};
use super::libraries::MAIN_LIBRARY_ID;
use super::plumbing::{camel_case_value, cover_reply, object_result, ok};
use super::request_binding::query;
use crate::app::AppState;
use crate::http::error::{json_ok, problem};
use crate::middleware::admin_port_split::LocalPort;
use crate::middleware::admin_sign_in_gate::{Caller, caller_of};
use crate::middleware::forwarded::RequestScheme;
use crate::services::admin::AdminCaller;
use crate::services::admin::deploy_facts::DeployFacts;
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
use crate::services::own_library::card::grouped;
use crate::services::own_library::kinds::{PassKind, PassPhase};
use crate::services::own_library::libraries;
use crate::services::own_library::state::{Breaker, LibraryState, Mounted, PassNow, StoreState};
use crate::services::soulseek::soulseek_client::SoulseekBuilt;
use crate::services::soulseek::soulseek_link::{ISoulseekLink, SoulseekLinkState, SoulseekServerReading};
use crate::services::subsonic::subsonic_response_builder::acquisition_json;
use crate::services::updates::native_install::InstallKind;
use crate::services::you_tube::you_tube_resolver::FRESH_HEADER;

/// The downloads card's line while imported downloads go unchecked, with the switch that turns
/// the checks on.
pub const VERIFICATION_OFF: &str = "Octo is not checking imported downloads by their sound. Turn it on";
/// The downloads card's line while AcoustID is off.
pub const ACOUST_ID_OFF: &str = "AcoustID is off. Octo still checks each download's sound against the catalog's clip of the song; connect a free AcoustID account to name the exact recording.";
/// The downloads card's line while a heart waits for AcoustID to answer.
pub const ACOUST_ID_HOLDS: &str = "AcoustID isn't answering, so hearts wait for it.";
/// The song check row's words once AcoustID refused the user key pasted in Settings.
pub const SUBMISSION_KEY_REFUSED: &str = "AcoustID doesn't accept the user key you pasted. Fix or clear it on the Download checks page, under Paste a user key instead.";
/// The downloads card's line once AcoustID refused Octo's own application key, set aside until
/// the settings change.
pub const BUILT_IN_KEY_REFUSED: &str = "AcoustID refused Octo's own key, so the song check is off. Update Octo. Until then, your own AcoustID application works: set it on the Download checks page, under Use your own AcoustID application.";
/// The song check row's words while no AcoustID account is connected, before the date lookups
/// need one.
pub const ACOUST_ID_CONNECT_BEFORE: &str = "Octo checks each download's sound on its own. Connect a free AcoustID account before January 1, 2027 to keep naming the exact recording.";
/// The song check row's words from that date, or once lookups need a user key.
pub const ACOUST_ID_CONNECT_AFTER: &str = "Octo checks each download's sound on its own. Connect a free AcoustID account to name the exact recording.";
/// The song check row's words for a link made through another application key.
pub const ACOUST_ID_OTHER_APP: &str = "Your AcoustID account was connected for an older version of Octo. Connect again to keep the song check on.";
/// The YouTube downloader's card when it is too old to answer a fresh lookup.
pub const OLD_SHIM: &str = "This YouTube downloader is too old. Update its image so Octo can check YouTube.";
/// The Soulseek card's words while Use Soulseek was turned on after startup.
pub const SOULSEEK_TURNED_ON: &str = "Turned on. Restart Octo to apply.";
/// The Soulseek card's words while Use Soulseek was turned off after startup.
pub const SOULSEEK_TURNED_OFF: &str = "Turned off. Restart Octo to apply.";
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
    let proof = state.subsonic_proxy.navidrome_proof();
    let server = if mode == octo_core::settings::ServerMode::Octo {
        proof.ask().await
    } else {
        tokio::join!(proof.ask(), identity.detect_music_folder(false)).0
    };

    let reported = if mode == octo_core::settings::ServerMode::Octo {
        None
    } else {
        identity.detected_music_folder()
    };
    let effective = state.music_folder.current_string();
    let is_dir = |path: &str| std::path::Path::new(path).is_dir();
    let writable = !effective.is_empty()
        && is_dir(&effective)
        && state
            .library_folder_check
            .check_gated(&mut unlocked, &state.placement_gate, &effective, true)
            .await;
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
        "isNavidrome": server.is_navidrome(),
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

/// The dashboard addresses the cards' and rows' buttons open.
const MUSIC_SERVER_TAB: &str = "subsonic";
const SOULSEEK_TAB: &str = "soulseek";
const USE_SOULSEEK_TAB: &str = "soulseek/use-soulseek";
const LIDARR_TAB: &str = "lidarr";
const DOWNLOAD_SOURCES_TAB: &str = "downloads/download-sources";
const SOUND_ANALYSIS_TAB: &str = "radio/sound-analysis";
const LAST_FM_TAB: &str = "lastfm";
const MORNYE_TAB: &str = "spotiflac";
const LIBRARY_TAB: &str = "library";
const OWN_LIBRARY_TAB: &str = "libscan";
const OWN_LIBRARY_CARD_TAB: &str = "status/own-library";
const SONG_CHECK_TAB: &str = "checks/acoustid-account";
const CHECKS_TAB: &str = "checks";
const RADIO_TAB: &str = "radio";
const NOTIFICATIONS_TAB: &str = "notifications";

/// How a card reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ProbeState {
    Ok,
    Warn,
    Bad,
    Off,
}

/// The page a card's or a checklist row's button opens, and the button's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct ProbeFix {
    pub(super) tab: &'static str,
    pub(super) label: &'static str,
}

/// Health of one backing service. `configured` is false for an optional service nobody set
/// up, which the dashboard shows as off rather than as a failure. `indexers` (sent only when
/// set) says Lidarr answers and its warning is about its indexers, not its setup. `follows` (sent
/// only when there are any) lists the Lidarr follows Octo cannot settle, each with its line and
/// the album "Put Lidarr back" names. `state` is the card's tone and `fix` its button: none while
/// the card is fine or waits for a restart. `pendingRestart` (Soulseek's card only) says a saved
/// switch differs from the one in force since startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ServiceProbe {
    pub(super) ok: bool,
    pub(super) detail: String,
    pub(super) warning: bool,
    pub(super) configured: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) indexers: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) follows: Vec<serde_json::Value>,
    pub(super) state: ProbeState,
    pub(super) fix: Option<ProbeFix>,
    #[serde(rename = "pendingRestart", skip_serializing_if = "Option::is_none")]
    pub(super) pending_restart: Option<bool>,
    #[serde(rename = "blocksDownloads", skip_serializing_if = "std::ops::Not::not")]
    pub(super) cannot_download: bool,
}

impl ServiceProbe {
    /// A card that is ok when `ok`, else bad.
    pub(super) fn new(ok: bool, detail: impl Into<String>) -> Self {
        ServiceProbe {
            ok,
            detail: detail.into(),
            warning: false,
            configured: true,
            indexers: false,
            follows: Vec::new(),
            state: if ok { ProbeState::Ok } else { ProbeState::Bad },
            fix: None,
            pending_restart: None,
            cannot_download: false,
        }
    }

    /// The service answers but a heart cannot download through it yet.
    fn blocks_downloads(mut self) -> Self {
        self.cannot_download = true;
        self
    }

    /// A card that works but has something to say turns from ok to warn.
    pub(super) fn warning(mut self, warning: bool) -> Self {
        self.warning = warning;
        if warning && self.state == ProbeState::Ok {
            self.state = ProbeState::Warn;
        }
        self
    }

    /// A service nobody set up: off, not failing.
    pub(super) fn unconfigured(mut self) -> Self {
        self.configured = false;
        if self.state == ProbeState::Ok {
            self.state = ProbeState::Off;
        }
        self
    }

    /// The card's tone, set outright.
    fn tone(mut self, state: ProbeState) -> Self {
        self.state = state;
        self
    }

    /// The button to the page at `tab`, worded by the card's tone: none while it is ok.
    pub(super) fn fix(mut self, tab: &'static str) -> Self {
        self.fix = match self.state {
            ProbeState::Ok => None,
            ProbeState::Warn | ProbeState::Bad => Some(ProbeFix { tab, label: "Fix" }),
            ProbeState::Off => Some(ProbeFix { tab, label: "Set up" }),
        };
        self
    }

    /// Off by a switch the person can turn back on at `tab`.
    pub(super) fn switched_off(mut self, tab: &'static str) -> Self {
        self.configured = false;
        self.state = ProbeState::Off;
        self.fix = Some(ProbeFix {
            tab,
            label: "Turn on",
        });
        self
    }

    /// Whether a saved switch waits for a restart. While one does, the card warns and the
    /// restart is its action, so it has no button of its own.
    pub(super) fn restart_pending(mut self, pending: bool) -> Self {
        self.pending_restart = Some(pending);
        if pending {
            self.warning = true;
            self.state = ProbeState::Warn;
            self.fix = None;
        }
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

/// Why a probe's request got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeMiss {
    /// The address makes no request.
    BadAddress,
    /// Nothing answered in time.
    NoAnswer,
}

/// A GET with the default client and a 5 second timeout: the status, or why there is none.
/// What went wrong is logged at debug; the card says it in plain words.
async fn probe_get(state: &AppState, url: &str) -> Result<reqwest::StatusCode, ProbeMiss> {
    let request = match state.http.get(url).timeout(PROBE_TIMEOUT).build() {
        Ok(request) => request,
        Err(e) => {
            debug!("A status probe has no request for its address: {e}");
            return Err(ProbeMiss::BadAddress);
        }
    };
    match state.http.execute(request).await {
        Ok(response) => Ok(response.status()),
        Err(e) => {
            debug!("A status probe got no answer: {}", probe_failure(&e));
            Err(ProbeMiss::NoAnswer)
        }
    }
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
        let songs = lib_state.live_present_count() + songs_elsewhere(state).await;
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
        return navidrome_row(&url, None);
    }
    // Navidrome's /rest/ping requires auth, but it returns 200 with an error body even on bad
    // credentials, which proves connectivity.
    let target = format!(
        "{}/rest/ping?u=probe&p=probe&v=1.16.1&c=octo&f=json",
        url.trim_end_matches('/')
    );
    let answer = probe_get(state, &target).await;
    let row = navidrome_row(&url, Some(answer));
    if row.ok && state.subsonic_proxy.navidrome_proof().ask().await.is_navidrome() == Some(false) {
        return other_server_row(&url);
    }
    row
}

/// The Music server card for a server at `url` that answers and has not shown it is Navidrome.
pub(super) fn other_server_row(url: &str) -> ServiceProbe {
    ServiceProbe::new(
        true,
        format!(
            "Connected to {url}. Music can still play, but it doesn't say it's Navidrome, so its accounts can't open this dashboard."
        ),
    )
    .warning(true)
    .fix(MUSIC_SERVER_TAB)
}

/// The Music server card for Navidrome at `url`: `answer` is None while no address is set.
pub(super) fn navidrome_row(
    url: &str,
    answer: Option<Result<reqwest::StatusCode, ProbeMiss>>,
) -> ServiceProbe {
    let probe = match answer {
        None => ServiceProbe::new(
            false,
            "Not set up yet. Add your Navidrome address on Music server.",
        ),
        Some(Ok(status)) if status.is_success() => ServiceProbe::new(true, format!("Connected to {url}.")),
        Some(Ok(_)) => ServiceProbe::new(
            false,
            "Navidrome answered with an error. Check the address on Music server.",
        ),
        Some(Err(ProbeMiss::BadAddress)) => ServiceProbe::new(
            false,
            "The Navidrome address isn't valid. Check it on Music server.",
        ),
        Some(Err(ProbeMiss::NoAnswer)) => ServiceProbe::new(
            false,
            format!("Octo can't reach Navidrome at {url}. Check the address on Music server."),
        ),
    };
    probe.fix(MUSIC_SERVER_TAB)
}

/// Whether the saved Use Soulseek switch differs from the one the Soulseek link was built with
/// at startup: only a restart applies it.
pub(super) fn soulseek_restart_pending(
    settings: &octo_core::settings::AppSettings,
    link: &dyn ISoulseekLink,
) -> bool {
    settings.soulseek.enabled != link.built().switched_on
}

/// The Soulseek card. Its cause is the link as built at startup, never the saved settings.
async fn probe_slskd(state: &AppState) -> ServiceProbe {
    let link = state.soulseek_link.as_ref();
    let settings = state.settings.current();
    let restart = soulseek_restart_pending(&settings, link).then_some(settings.soulseek.enabled);
    // slskd answering is not slskd able to search: it can be up and out of Soulseek.
    let reading = if link.is_off() {
        None
    } else {
        Some(link.read(true).await)
    };
    slskd_row(link.built(), restart, reading)
}

/// The Soulseek card from the link as built at startup (`built`), the saved switch while it waits
/// for a restart (`restart`), and slskd's reading: None while the link is off, `Some(None)` when
/// slskd did not answer.
pub(super) fn slskd_row(
    built: SoulseekBuilt,
    restart: Option<bool>,
    reading: Option<Option<SoulseekServerReading>>,
) -> ServiceProbe {
    let probe = match reading {
        None if !built.switched_on => ServiceProbe::new(true, "Off.").switched_off(USE_SOULSEEK_TAB),
        None => ServiceProbe::new(true, "Not set up.").unconfigured().fix(SOULSEEK_TAB),
        Some(None) => ServiceProbe::new(
            false,
            "Can't connect. Check the address, user name and password on the Soulseek page.",
        )
        .fix(SOULSEEK_TAB),
        Some(Some(reading)) => match reading.link {
            SoulseekLinkState::LoggedIn => {
                match reading.username.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
                    Some(name) => ServiceProbe::new(true, format!("Connected. Logged in to Soulseek as {name}.")),
                    None => ServiceProbe::new(true, "Connected."),
                }
            }
            SoulseekLinkState::NotLoggedIn => ServiceProbe::new(
                true,
                "Not signed in to the Soulseek network, so hearts can't download from it. Your Soulseek username and password go in the .env file beside docker-compose.yml (SLSKD_SOULSEEK_USERNAME and SLSKD_SOULSEEK_PASSWORD). Then restart Octo.",
            )
            .warning(true)
            .blocks_downloads()
            .fix(SOULSEEK_TAB),
            SoulseekLinkState::Unknown => ServiceProbe::new(true, "Connected."),
        },
    };
    match restart {
        None => probe.restart_pending(false),
        Some(saved_on) => {
            let words = if saved_on {
                SOULSEEK_TURNED_ON
            } else {
                SOULSEEK_TURNED_OFF
            };
            ServiceProbe {
                detail: words.to_string(),
                ..probe
            }
            .restart_pending(true)
        }
    }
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
    let lidarr_enabled = settings.heart_steps_in_use().iter().any(|step| {
        step.source == HeartDownloadSource::Lidarr
            && (step.song_enabled == Some(true) || step.album_enabled == Some(true))
    });
    // Never set up is off, not a warning: most installs never configure Lidarr. A heart step
    // that uses it without an address or key is a fault to fix.
    if !lidarr_set_up(lidarr) {
        return lidarr_row(if lidarr_enabled {
            LidarrFinding::SourceNotSetUp
        } else {
            LidarrFinding::NotSetUp
        });
    }
    if lidarr_enabled
        && (lidarr.root_folder_path.as_deref().is_none_or(is_blank)
            || lidarr.quality_profile_id <= 0
            || lidarr.metadata_profile_id <= 0)
    {
        return lidarr_row(LidarrFinding::NoChoices);
    }
    if !state.lidarr_client.is_reachable().await {
        return lidarr_row(LidarrFinding::NoAnswer);
    }
    let stuck = lidarr
        .keeps_hearted_albums()
        .then(|| state.lidarr_hearts.stuck_favorites())
        .filter(|items| !items.is_empty())
        .map(|items| stuck_favorites_line(&items));
    lidarr_row(match (lidarr_indexer_lines(state).await, stuck) {
        (Some(lines), Some(stuck)) => LidarrFinding::Indexers(format!("{lines}. {stuck}")),
        (Some(lines), None) => LidarrFinding::Indexers(lines),
        (None, Some(stuck)) => LidarrFinding::StuckFavorites(stuck),
        (None, None) => LidarrFinding::Answers,
    })
}

fn stuck_favorites_line(stuck: &[crate::services::lidarr::StuckKeptFavorite]) -> String {
    let first = &stuck[0];
    if stuck.len() == 1 {
        format!(
            "'{} - {}' landed in Lidarr, but Octo hasn't starred it yet: {}",
            first.artist, first.title, first.reason
        )
    } else {
        format!(
            "{} albums landed in Lidarr, but Octo hasn't starred them yet: {}",
            stuck.len(),
            first.reason
        )
    }
}

/// Lidarr is set up: it has an address and an API key.
pub(super) fn lidarr_set_up(lidarr: &octo_core::settings::LidarrSettings) -> bool {
    !lidarr.base_url.as_deref().is_none_or(is_blank) && !lidarr.api_key.as_deref().is_none_or(is_blank)
}

/// What the Lidarr card found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LidarrFinding {
    /// No address or key, and no heart step uses it.
    NotSetUp,
    /// No address or key, though a heart step uses it.
    SourceNotSetUp,
    /// A heart step uses it with no root folder or profiles picked.
    NoChoices,
    /// It does not answer, or refuses the key.
    NoAnswer,
    /// It answers, and these are its indexers' lines.
    Indexers(String),
    /// A landed Lidarr album could not be matched in the library yet to star it.
    StuckFavorites(String),
    /// It answers, with nothing to say.
    Answers,
}

/// The Lidarr card for what was found.
pub(super) fn lidarr_row(finding: LidarrFinding) -> ServiceProbe {
    let probe = match finding {
        LidarrFinding::NotSetUp => ServiceProbe::new(true, "Not set up.").unconfigured(),
        LidarrFinding::SourceNotSetUp => ServiceProbe::new(
            false,
            "Switched on as a download source but not set up. Add its address and API key on the Lidarr page.",
        ),
        LidarrFinding::NoChoices => {
            ServiceProbe::new(true, "Pick a root folder and profiles on the Lidarr page.").warning(true)
        }
        LidarrFinding::NoAnswer => ServiceProbe::new(
            false,
            "Can't connect. Check the address and API key on the Lidarr page.",
        ),
        LidarrFinding::Indexers(lines) => ServiceProbe {
            indexers: true,
            ..ServiceProbe::new(true, lines).warning(true)
        },
        LidarrFinding::StuckFavorites(line) => ServiceProbe::new(true, line).warning(true),
        LidarrFinding::Answers => ServiceProbe::new(true, "Connected."),
    };
    probe.fix(LIDARR_TAB)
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
    let answer = probe_get(state, &target).await;
    let old = matches!(answer, Ok(status) if status.is_success()) && shim_is_old(state, &shim).await;
    shim_row(&shim, answer, old)
}

/// The YouTube downloader card for the helper at `shim`: its health answer, and whether it is
/// too old (`old`, asked only of one that answers).
pub(super) fn shim_row(
    shim: &str,
    answer: Result<reqwest::StatusCode, ProbeMiss>,
    old: bool,
) -> ServiceProbe {
    let probe = match answer {
        Ok(status) if status.is_success() && old => ServiceProbe::new(true, OLD_SHIM).warning(true),
        Ok(status) if status.is_success() => ServiceProbe::new(true, "Connected."),
        Ok(_) => ServiceProbe::new(
            false,
            "The YouTube downloader answered with an error. Check its container's log.",
        ),
        Err(ProbeMiss::BadAddress) => ServiceProbe::new(
            false,
            "The YouTube downloader address isn't valid. Check the YouTube helper address in Streams & hearts.",
        ),
        Err(ProbeMiss::NoAnswer) => ServiceProbe::new(
            false,
            format!(
                "Octo can't reach the YouTube downloader at {shim}. Check the YouTube helper address in Streams & hearts."
            ),
        ),
    };
    probe.fix(DOWNLOAD_SOURCES_TAB)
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
    sonic_row(&radio.sonic_url, sonic_finding(state, &radio).await)
}

/// What octo-sonic's health answer says.
async fn sonic_finding(state: &AppState, radio: &octo_core::settings::RadioSourceSettings) -> SonicFinding {
    let target = format!("{}/health", radio.sonic_url.trim_end_matches('/'));
    let request = match state.http.get(&target).timeout(PROBE_TIMEOUT).build() {
        Ok(request) => request,
        Err(e) => {
            debug!("The Sound analysis probe has no request for its address: {e}");
            return SonicFinding::BadAddress;
        }
    };
    let response = match state.http.execute(request).await {
        Ok(response) => response,
        Err(e) => {
            debug!("The Sound analysis probe got no answer: {}", probe_failure(&e));
            return SonicFinding::NoAnswer;
        }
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
        return SonicFinding::Runs {
            sound: radio.sounds_alike && says("soundsAlike") != Some(false),
            profiles: document
                .as_ref()
                .and_then(|d| d.get("transitionVersion"))
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|v| v > 0),
            switched_on: radio.sounds_alike,
        };
    }
    // An octo-sonic from before transition profiles, turned off in .env
    // (RADIO_SOUNDS_ALIKE=false): off, like the switch, not a fault.
    if says("off") == Some(true) {
        return SonicFinding::OffInEnv;
    }
    if status.as_u16() == 503 {
        SonicFinding::CannotSee
    } else {
        SonicFinding::Error
    }
}

/// What octo-sonic's health answer said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SonicFinding {
    /// The address makes no request.
    BadAddress,
    /// Nothing answered in time.
    NoAnswer,
    /// It runs: reading how songs sound (`sound`), making transition profiles (`profiles`), with
    /// the Radio page's Sounds alike switch as saved (`switched_on`).
    Runs {
        sound: bool,
        profiles: bool,
        switched_on: bool,
    },
    /// An octo-sonic from before transition profiles, turned off in .env.
    OffInEnv,
    /// It can't see the music folder.
    CannotSee,
    /// Any other error answer.
    Error,
}

/// The Sound analysis card for octo-sonic at `url`.
pub(super) fn sonic_row(url: &str, finding: SonicFinding) -> ServiceProbe {
    match finding {
        SonicFinding::BadAddress => ServiceProbe::new(
            false,
            "The Sound analysis address isn't valid. Check it in the Sound analysis settings on the Radio page.",
        )
        .fix(SOUND_ANALYSIS_TAB),
        SonicFinding::NoAnswer => ServiceProbe::new(
            false,
            format!(
                "Octo can't reach Sound analysis at {url}. Check its address in the Sound analysis settings on the Radio page."
            ),
        )
        .fix(SOUND_ANALYSIS_TAB),
        SonicFinding::Runs { sound: true, .. } => ServiceProbe::new(true, "Connected."),
        SonicFinding::Runs { profiles: true, .. } => {
            ServiceProbe::new(true, "Running for transitions. Sounds alike is off.")
                .warning(true)
                .fix(SOUND_ANALYSIS_TAB)
        }
        SonicFinding::Runs { switched_on: false, .. } => {
            ServiceProbe::new(true, "Off.").switched_off(SOUND_ANALYSIS_TAB)
        }
        SonicFinding::Runs { .. } | SonicFinding::OffInEnv => {
            ServiceProbe::new(true, "Off in .env.").switched_off(SOUND_ANALYSIS_TAB)
        }
        SonicFinding::CannotSee => ServiceProbe::new(
            false,
            "Can't see the music folder. Mount it into the Sound analysis container.",
        )
        .fix(SOUND_ANALYSIS_TAB),
        SonicFinding::Error => ServiceProbe::new(
            false,
            "Sound analysis answered with an error. Check its container's log.",
        )
        .fix(SOUND_ANALYSIS_TAB),
    }
}

async fn probe_last_fm(state: &AppState) -> ServiceProbe {
    last_fm_row(last_fm_finding(state).await)
}

/// What asking Last.fm with the saved key found. Nothing logged here carries the key or the
/// address that holds it.
async fn last_fm_finding(state: &AppState) -> LastFmFinding {
    let key = state.settings.current().last_fm.api_key.clone();
    if key.is_empty() {
        return LastFmFinding::NoKey;
    }
    // A key Last.fm refuses is asked nothing more here: the background probe asks again.
    let record = state.last_fm.key();
    if !record.usable("track.getinfo") {
        return LastFmFinding::Refused;
    }
    let target = format!(
        "https://ws.audioscrobbler.com/2.0/?method=track.getInfo&artist=cher&track=believe&api_key={key}&format=json"
    );
    let seq = record.begin();
    let Ok(request) = state.http.get(&target).timeout(PROBE_TIMEOUT).build() else {
        debug!("The Last.fm probe has no request");
        return LastFmFinding::Error;
    };
    let answer = match state.http.execute(request).await {
        Ok(response) => match crate::services::framework::HttpAnswer::read(response).await {
            Ok(answer) => answer,
            Err(_) => {
                debug!("The Last.fm probe's answer did not read");
                return LastFmFinding::Error;
            }
        },
        Err(e) => {
            debug!("The Last.fm probe got no answer (timed out: {})", e.is_timeout());
            return LastFmFinding::Error;
        }
    };
    let verdict = last_fm_key::classify(&answer);
    record.note(&key, "track.getinfo", seq, verdict);
    match verdict {
        KeyVerdict::Refused(_) => LastFmFinding::Refused,
        _ if answer.is_success() => LastFmFinding::Answers,
        _ => LastFmFinding::Error,
    }
}

/// What the Last.fm probe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LastFmFinding {
    /// No key is saved.
    NoKey,
    /// Last.fm refuses the key.
    Refused,
    /// Last.fm answers.
    Answers,
    /// Last.fm had an error, or nothing answered.
    Error,
}

/// The Last.fm card for what the probe found. A refused key keeps `ok`: radio and search go on
/// without it.
pub(super) fn last_fm_row(finding: LastFmFinding) -> ServiceProbe {
    match finding {
        LastFmFinding::NoKey => ServiceProbe::new(true, LASTFM_KEY_WORDS)
            .unconfigured()
            .fix(LAST_FM_TAB),
        LastFmFinding::Refused => ServiceProbe::new(true, LAST_FM_REFUSED)
            .warning(true)
            .tone(ProbeState::Bad)
            .fix(LAST_FM_TAB),
        LastFmFinding::Answers => ServiceProbe::new(true, "Connected."),
        LastFmFinding::Error => {
            ServiceProbe::new(false, "Last.fm had an error. Try again in a while.").fix(LAST_FM_TAB)
        }
    }
}

/// The Last.fm card's and the radio row's words for a key Last.fm refuses.
pub const LAST_FM_REFUSED: &str = "Last.fm refused this key. Since December 1, 2026 a key needs Last.fm Pro.";
/// What a working Last.fm key adds, on the Last.fm card and the radio row while no key is set.
pub const LASTFM_KEY_WORDS: &str = "A working key adds Last.fm to radio, artist mixes and search, and lets Octo scrobble. Since December 1, 2026 a key needs Last.fm Pro.";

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
        Reach::Unreachable { .. } => ServiceProbe::new(
            true,
            "Octo can't reach Deezer right now, so albums, artists and song details come from Apple Music's catalog. It tries again on its own.",
        )
        .warning(true),
    }
}

/// Where the music apps reach this Octo, without the host: the page adds the host it was opened
/// on. Made from the facts read at startup and the saved outside address, never from a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppAddress {
    /// The dashboard has a port of its own.
    pub split: bool,
    /// That port as bound at startup, when split.
    pub admin_port: Option<u16>,
    /// `OCTO_APP_PORT`, else the main listener's port.
    pub app_port: u16,
    /// The port is the container's, which may not be the one Docker publishes.
    pub app_port_guessed: bool,
    /// `Server:PublicUrl`, trimmed; `None` when blank.
    pub public_url: Option<String>,
}

/// The app address from the facts read at startup and `public_url` (`Server:PublicUrl`).
pub fn app_address(facts: &DeployFacts, public_url: &str) -> AppAddress {
    let split = facts.admin_port > 0;
    let public_url = public_url.trim();
    AppAddress {
        split,
        admin_port: split.then_some(facts.admin_port),
        app_port: facts.app_port_env.unwrap_or(facts.listener_port),
        app_port_guessed: facts.install == InstallKind::Docker && facts.app_port_env.is_none(),
        public_url: (!public_url.is_empty()).then(|| public_url.to_string()),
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
/// setting says), whether AcoustID can answer now (`acoustIdUsable`, which the page reads to
/// mark what only an account does), and how many crash reports are new (`crashes.new`, left out when the crash
/// store cannot answer). Open without a sign-in, but then it answers only `ok` and `configured` per
/// service (see [`anonymous_status`]).
pub async fn get_status(
    State(state): State<AppState>,
    caller: Caller,
    local_port: Option<Extension<LocalPort>>,
    scheme: Option<Extension<RequestScheme>>,
    headers: HeaderMap,
    mut unlocked: Unlocked,
) -> Response {
    if !caller_of(&caller).is_some_and(AdminCaller::is_admin) {
        return json_ok(&anonymous_status(&state).await);
    }
    let (mut services, mornye, folder) = tokio::join!(
        probe_all(&state),
        mornye_row(&state),
        library_folder_row(&state, &mut unlocked)
    );
    // Only for an admin, so a signed-out caller never learns that a Mornye exists, and only while
    // Mornye is switched on: a server that never set it up lists no row for it.
    if let Some(mornye) = mornye {
        services.insert("mornye".to_string(), mornye);
    }
    let mode = state.settings.current().server.mode;
    let mut body = json!({
        "serverMode": mode.as_str(),
        "octo": {"ok": true, "detail": "Octo is responding", "warning": false, "configured": true},
        "services": services,
        "downloads": download_lines(&state),
        "acoustIdBuiltInKey": state.acoust_id.has_built_in_key(),
        "acoustIdUsable": state.acoust_id.is_on(),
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
    // Where the music apps reach Octo, how it was installed, and the build, for an admin only.
    let facts = state.deploy_facts();
    body["appAddress"] = json!(app_address(&facts, &state.settings.current().server.public_url));
    body["install"] = json!(facts.install.as_str());
    body["version"] = json!(octo_core::VERSION);
    // The setup checklist reads the cards above; the heart sources read the walk hearts take now.
    let setup = setup_json(&state, &body["services"], &folder, songs_elsewhere(&state).await);
    body["setup"] = setup;
    body["heartSources"] = heart_sources(&state);
    // How many crash groups are new, for the dashboard's badge; left out when the store cannot
    // answer, so a broken store never takes the status page down.
    if let Some(crashes) = crate::controllers::crash_reports::admin::status_crashes(&state).await {
        body["crashes"] = crashes;
    }
    json_ok(&body)
}

/// How many songs are in the libraries besides the music folder, whose own count the library state
/// holds.
async fn songs_elsewhere(state: &AppState) -> u64 {
    match state.own_library.live_store() {
        Some(store) => libraries::songs_outside(&store, MAIN_LIBRARY_ID)
            .await
            .unwrap_or(0),
        None => 0,
    }
}

/// Octo's own library and its scan as the status names them. The counts cover every library, the
/// scan the music folder. `scanRead` counts reads as they finish, ahead of the committed `songs`,
/// so a scan can be followed song by song.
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
        "songs": lib_state.live_present_count() + songs_elsewhere(state).await,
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
    let warning = nav_probe
        .and_then(|v| v.get("warning"))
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

    let mut kind = if warning { "subsonic" } else { "navidrome" };
    let mut name = if warning {
        "Music Server".to_string()
    } else {
        "Navidrome".to_string()
    };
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
        "warning": warning,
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
            .fix(MORNYE_TAB)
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
            .unwrap_or_else(mornye_not_answered),
    )
}

/// Mornye's row while it has not answered within the keeper's wait.
fn mornye_not_answered() -> serde_json::Value {
    json!(
        ServiceProbe::new(true, "Mornye has not answered yet.")
            .warning(true)
            .fix(MORNYE_TAB)
    )
}

/// Mornye's row: off, unreachable, its check paused (with "pass" when the dashboard can pass it),
/// its utilities extension missing, or its name and version.
pub(super) async fn probe_mornye(state: &AppState) -> serde_json::Value {
    if !state.spotiflac.settings().is_on() {
        return json!(ServiceProbe::new(true, "Off.").switched_off(MORNYE_TAB));
    }
    let status = match tokio::time::timeout(PROBE_TIMEOUT, super::spotiflac::mornye_status(state, "")).await {
        Ok(status) => status,
        Err(_) => {
            return json!(
                ServiceProbe::new(false, "Mornye did not answer within 5 seconds.").fix(MORNYE_TAB)
            );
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
        return json!(ServiceProbe::new(false, text("problem")).fix(MORNYE_TAB));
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
            .fix(MORNYE_TAB)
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
        let mut row = json!(ServiceProbe::new(true, detail).warning(true).fix(MORNYE_TAB));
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
/// now, in the order the card shows them, each with its `id` and whether it is a `warning`. The
/// line for imported downloads going unchecked names the setting its switch turns on (`turnOn`),
/// the same one the Verify downloads card's switch saves. The AcoustID account, AcoustID switched
/// off and a refused pasted key are the setup checklist's song check row. Empty when there is
/// nothing to say.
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
    if waits_for_acoust_id {
        lines.push(line("acoustIdHolds", ACOUST_ID_HOLDS, true));
    }
    lines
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

/// How a setup checklist row reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SetupState {
    Ok,
    Warn,
    Bad,
    Off,
    Pending,
}

/// One row of the setup checklist: what it is about, how it stands, whether it counts toward the
/// summary (`required`), its words, the page its button opens, and the button the page draws
/// instead (`action`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct SetupRow {
    pub(super) id: &'static str,
    pub(super) title: &'static str,
    pub(super) state: SetupState,
    pub(super) required: bool,
    pub(super) text: String,
    pub(super) fix: ProbeFix,
    pub(super) action: Option<&'static str>,
}

impl SetupRow {
    /// A row whose button opens `tab`, worded by its state.
    pub(super) fn new(
        id: &'static str,
        title: &'static str,
        required: bool,
        state: SetupState,
        text: impl Into<String>,
        tab: &'static str,
    ) -> Self {
        let label = match state {
            SetupState::Ok | SetupState::Pending => "Open",
            SetupState::Warn | SetupState::Bad => "Fix",
            SetupState::Off => "Set up",
        };
        SetupRow {
            id,
            title,
            state,
            required,
            text: text.into(),
            fix: ProbeFix { tab, label },
            action: None,
        }
    }

    /// Off by a switch the person can turn back on at `tab`.
    fn turn_on(mut self, tab: &'static str) -> Self {
        self.fix = ProbeFix {
            tab,
            label: "Turn on",
        };
        self
    }

    /// The page draws a Connect button for the AcoustID account instead of the row's button.
    fn connect(mut self) -> Self {
        self.action = Some("acoustidConnect");
        self
    }
}

/// The song check row's words while Verify downloads is off.
pub(super) const SONG_CHECKS_OFF: &str = "Song checks are off, so downloads aren't checked by their sound.";
/// The song check row's words for a build with no AcoustID application key.
pub(super) const NO_APP_KEY: &str = "This build of Octo has no AcoustID application key. Set your own on the Download checks page, under Use your own AcoustID application.";

/// The Octo mode music server row's words while its library database is damaged.
pub(super) const OWN_LIBRARY_DAMAGED: &str = "Octo's library database is damaged, so your apps can't reach your music. Rebuild it from Octo's own library, further down this page.";
/// The Octo mode music server row's words while another Octo took the library over.
pub(super) const OWN_LIBRARY_TAKEN_OVER: &str = "Another Octo took over this library, so this server stopped serving it. Octo's own library, further down this page, says which one.";
/// The Octo mode music server row's words while another Octo holds the library.
pub(super) const OWN_LIBRARY_HELD: &str = "Another Octo is using this library, so this server waits for it to be free before serving it. Octo's own library, further down this page, says which one.";
/// The Octo mode music server row's words while the library database is not open.
pub(super) const OWN_LIBRARY_OPENING: &str = "Octo is opening its library database. If this doesn't clear, Octo's own library, further down this page, says why.";
/// The Octo mode music server row's words while the music folder does not answer.
pub(super) const OWN_LIBRARY_FOLDER_SILENT: &str = "Your music folder stopped answering, so Octo changes nothing in the library until it does. Octo's own library, further down this page, says more.";
/// The Octo mode music server row's words while the music folder is not the one Octo knows.
pub(super) const OWN_LIBRARY_FOLDER_CHANGED: &str = "Your music folder looks different from the library Octo knows, so Octo changes nothing until you choose. Octo's own library, further down this page, has the choices.";
/// The Octo mode music server row's words before the library's first look at the music folder.
pub(super) const OWN_LIBRARY_FIRST_LOOK: &str = "Waiting for Octo's first look at your music folder.";

/// What the library folder row knows of the folder new songs are saved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FolderRow {
    /// Octo can write to the folder at this path.
    Writable(String),
    /// Octo can't write to the folder at this path, empty when there is none.
    NotWritable(String),
    /// Navidrome has not said which folder it scans yet.
    Checking,
}

/// Where new songs are saved, worked out as `library-status` does, and whether Octo can write
/// there, from the kept answer (`AppState::library_folder_check`), which asks the folder at most
/// once every ten minutes. In Octo mode that is Octo's own music folder, and no Navidrome is asked;
/// otherwise Checking while Navidrome has not answered within the probe budget.
async fn library_folder_row(state: &AppState, unlocked: &mut Unlocked) -> FolderRow {
    let path = if state.settings.startup_mode().is_octo() {
        state.music_folder.current_string()
    } else {
        let identity = &state.navidrome_identity;
        if tokio::time::timeout(PROBE_TIMEOUT, identity.detect_music_folder(false))
            .await
            .is_err()
        {
            return FolderRow::Checking;
        }
        let configured = state.settings.raw("Library:DownloadPath").unwrap_or_default();
        identity.effective_download_path(&configured)
    };
    if state
        .library_folder_check
        .check_gated(unlocked, &state.placement_gate, &path, false)
        .await
    {
        FolderRow::Writable(path)
    } else {
        FolderRow::NotWritable(path)
    }
}

/// The music server row: the Music server card's answer and words.
pub(super) fn music_server_row(services: &serde_json::Value) -> SetupRow {
    let navidrome = &services["navidrome"];
    let state = if navidrome["ok"] != true {
        SetupState::Bad
    } else if navidrome["warning"] == true {
        SetupState::Warn
    } else {
        SetupState::Ok
    };
    let text = navidrome["detail"].as_str().unwrap_or_default();
    SetupRow::new("musicServer", "Music server", true, state, text, MUSIC_SERVER_TAB)
}

/// The Octo mode music server row: Octo's own library serves the apps, so the row reads the
/// library's state instead of a Navidrome card. Its button opens Your Octo library while the
/// library serves or scans, and Octo's own library card on the Status page while it needs a hand.
/// `elsewhere` is how many songs the other libraries hold.
pub(super) fn own_library_row(library: &LibraryState, elsewhere: u64) -> SetupRow {
    let row =
        |state, text: String, tab| SetupRow::new("musicServer", "Your music library", true, state, text, tab);
    let on_the_card = |state, text: &str| row(state, text.to_string(), OWN_LIBRARY_CARD_TAB);
    match library.store {
        StoreState::Corrupt => return on_the_card(SetupState::Bad, OWN_LIBRARY_DAMAGED),
        StoreState::Fenced => return on_the_card(SetupState::Bad, OWN_LIBRARY_TAKEN_OVER),
        StoreState::Held => return on_the_card(SetupState::Bad, OWN_LIBRARY_HELD),
        StoreState::Closed => return on_the_card(SetupState::Pending, OWN_LIBRARY_OPENING),
        StoreState::Open => {}
    }
    if let Breaker::Open { .. } = library.breaker {
        return on_the_card(SetupState::Warn, OWN_LIBRARY_FOLDER_SILENT);
    }
    let serving = serving_words(library.live_present_count() + elsewhere);
    if let Some(pass) = &library.pass {
        if library.last_pass.is_none() && pass.kind == PassKind::Whole {
            let progress = if pass.to_read > 0 {
                format!("{} of {} read", grouped(pass.read), files(pass.to_read))
            } else {
                format!("{} found so far", files(pass.listed))
            };
            return row(
                SetupState::Ok,
                format!("Octo is indexing your music folder for the first time: {progress}."),
                OWN_LIBRARY_TAB,
            );
        }
        return row(
            SetupState::Ok,
            format!("{serving} It's checking your music folder for changes now."),
            OWN_LIBRARY_TAB,
        );
    }
    match library.mounted {
        Mounted::Unproven => on_the_card(SetupState::Warn, OWN_LIBRARY_FOLDER_CHANGED),
        Mounted::Unknown => row(
            SetupState::Pending,
            OWN_LIBRARY_FIRST_LOOK.to_string(),
            OWN_LIBRARY_TAB,
        ),
        Mounted::Proven => row(SetupState::Ok, serving, OWN_LIBRARY_TAB),
    }
}

/// How Octo's own library serves the apps, with its song count.
fn serving_words(songs: u64) -> String {
    match songs {
        0 => "Octo serves your library to your apps itself, over OpenSubsonic. Your music folder has no songs yet.".to_string(),
        1 => "Octo serves your 1 song to your apps itself, over OpenSubsonic.".to_string(),
        n => format!(
            "Octo serves your {} songs to your apps itself, over OpenSubsonic.",
            grouped(n)
        ),
    }
}

/// A count of files: "1 file", "1,200 files".
fn files(count: u64) -> String {
    let word = if count == 1 { "file" } else { "files" };
    format!("{} {word}", grouped(count))
}

/// The library folder row.
pub(super) fn library_folder_setup_row(folder: &FolderRow) -> SetupRow {
    let (state, text) = match folder {
        FolderRow::Writable(path) => (SetupState::Ok, format!("New songs are saved to {path}.")),
        FolderRow::NotWritable(path) if path.is_empty() => (
            SetupState::Bad,
            "Octo has no folder to save songs in. Pick one on the Library folder page.".to_string(),
        ),
        FolderRow::NotWritable(path) => (
            SetupState::Bad,
            format!("Octo can't write to {path}. Check the folder's permissions, or pick another folder."),
        ),
        FolderRow::Checking => (SetupState::Pending, "Checking the folder…".to_string()),
    };
    SetupRow::new(
        "libraryFolder",
        "A folder to save songs in",
        true,
        state,
        text,
        LIBRARY_TAB,
    )
}

/// The download source row, from the heart sources in use (`in_use`, the songs' walk then what
/// the albums' adds) and the cards: ok while any of them answers, read from its card's `ok`.
pub(super) fn download_source_row(in_use: &[HeartDownloadSource], services: &serde_json::Value) -> SetupRow {
    let row = |state, text: String| {
        SetupRow::new(
            "downloadSource",
            "Somewhere to download songs from",
            true,
            state,
            text,
            DOWNLOAD_SOURCES_TAB,
        )
    };
    if in_use.is_empty() {
        return row(
            SetupState::Bad,
            "No download source is switched on, so hearting a song downloads nothing.".to_string(),
        );
    }
    let answering: Vec<HeartDownloadSource> = in_use
        .iter()
        .copied()
        .filter(|source| {
            let card = &services[service_of(*source)];
            card["ok"] == true && card["blocksDownloads"] != true
        })
        .collect();
    if answering.is_empty() {
        let (signed_out, silent): (Vec<HeartDownloadSource>, Vec<HeartDownloadSource>) = in_use
            .iter()
            .copied()
            .partition(|source| services[service_of(*source)]["blocksDownloads"] == true);
        let mut text = String::new();
        if !signed_out.is_empty() {
            text.push_str(
                "Soulseek is switched on but isn't signed in to the Soulseek network, so hearts can't download from it.",
            );
        }
        if !silent.is_empty() {
            let (is, isnt) = if silent.len() == 1 {
                ("is", "isn't")
            } else {
                ("are", "aren't")
            };
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&format!(
                "{} {is} switched on but {isnt} answering.",
                names(&silent)
            ));
        }
        return row(SetupState::Bad, text);
    }
    let is = if answering.len() == 1 { "is" } else { "are" };
    row(
        SetupState::Ok,
        format!(
            "Hearting a song in your app downloads it. {} {is} answering.",
            names(&answering)
        ),
    )
}

/// The card a heart source's answer is read from.
fn service_of(source: HeartDownloadSource) -> &'static str {
    match source {
        HeartDownloadSource::Soulseek => "slskd",
        HeartDownloadSource::Mornye => "mornye",
        HeartDownloadSource::YouTube => "ytDlpShim",
        HeartDownloadSource::Lidarr => "lidarr",
    }
}

/// A heart source's name as the dashboard shows it.
fn source_name(source: HeartDownloadSource) -> &'static str {
    match source {
        HeartDownloadSource::Soulseek => "Soulseek",
        HeartDownloadSource::Mornye => "Mornye",
        HeartDownloadSource::YouTube => "YouTube",
        HeartDownloadSource::Lidarr => "Lidarr",
    }
}

/// Source names joined for a sentence: "A", "A and B", "A, B and C".
fn names(sources: &[HeartDownloadSource]) -> String {
    let words: Vec<&str> = sources.iter().map(|source| source_name(*source)).collect();
    match words.split_last() {
        None => String::new(),
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// The sources hearts walk: the songs' steps, then any the albums' add.
fn sources_in_use(song: &[HeartDownloadSource], album: &[HeartDownloadSource]) -> Vec<HeartDownloadSource> {
    let mut in_use = song.to_vec();
    for source in album {
        if !in_use.contains(source) {
            in_use.push(*source);
        }
    }
    in_use
}

/// The song check row, from the AcoustID account row (`view`) and the Verify downloads switch. An
/// unconnected account is an optional offer both before and after the date lookups need a user key,
/// because Octo checks each download's sound against the catalog's clip without one; a broken or
/// refused connection warns before that date and counts as a fault after.
pub(super) fn song_check_row(view: &LinkView, verify_downloads: bool) -> SetupRow {
    let after = view.deadline_passed || view.needs_key;
    let miss = if after { SetupState::Bad } else { SetupState::Warn };
    let row = |required, state, text: &str| {
        SetupRow::new(
            "songCheck",
            "Song check account (AcoustID)",
            required,
            state,
            text,
            SONG_CHECK_TAB,
        )
    };
    if !verify_downloads || view.state == "off" {
        return row(after, SetupState::Off, SONG_CHECKS_OFF).turn_on(CHECKS_TAB);
    }
    match view.state {
        "connected" | "pasted" => row(after, SetupState::Ok, "Connected."),
        "pending" | "checking" => row(after, SetupState::Pending, "Waiting for AcoustID to answer."),
        "declined" => row(
            after,
            miss,
            "Connecting to AcoustID was cancelled. Connect again to keep the song check on.",
        )
        .connect(),
        "expired" => row(
            after,
            miss,
            "The AcoustID connection ran out. Connect again to keep the song check on.",
        )
        .connect(),
        "revoked" | "notTaking" => row(
            after,
            miss,
            "AcoustID access was taken back. Connect again to keep the song check on.",
        )
        .connect(),
        "otherApp" => row(after, miss, ACOUST_ID_OTHER_APP).connect(),
        "pastedRefused" => row(after, miss, SUBMISSION_KEY_REFUSED),
        "appKeyRefused" => row(after, miss, BUILT_IN_KEY_REFUSED),
        "noAppKey" => row(after, miss, NO_APP_KEY),
        _ if after => row(false, SetupState::Off, ACOUST_ID_CONNECT_AFTER).connect(),
        _ => row(false, SetupState::Off, ACOUST_ID_CONNECT_BEFORE).connect(),
    }
}

/// The radio row: the Last.fm radio switch, then the Last.fm card.
pub(super) fn radio_row(radio_on: bool, last_fm: &serde_json::Value) -> SetupRow {
    let row = |state, text: &str, tab| SetupRow::new("radio", "Radio and Last.fm", false, state, text, tab);
    if !radio_on {
        return row(SetupState::Off, "Radio is off.", RADIO_TAB).turn_on(RADIO_TAB);
    }
    if last_fm["configured"] == false {
        return row(SetupState::Off, LASTFM_KEY_WORDS, LAST_FM_TAB);
    }
    if last_fm["detail"] == LAST_FM_REFUSED {
        return row(SetupState::Warn, LAST_FM_REFUSED, LAST_FM_TAB);
    }
    row(SetupState::Ok, "Last.fm answers.", RADIO_TAB)
}

/// The notifications row: set up when ntfy or Discord has an address.
pub(super) fn notifications_row(ntfy_url: &str, discord_webhook_url: &str) -> SetupRow {
    let (state, text) = if ntfy_url.trim().is_empty() && discord_webhook_url.trim().is_empty() {
        (SetupState::Off, "A message on your phone when a heart fails.")
    } else {
        (
            SetupState::Ok,
            "Messages are set up. Send a test from Notifications.",
        )
    };
    SetupRow::new(
        "notifications",
        "Notifications",
        false,
        state,
        text,
        NOTIFICATIONS_TAB,
    )
}

/// The setup checklist from the cards (`services`) and the library folder's facts. In Octo mode
/// the music server row reads Octo's own library, never the Navidrome card.
fn setup_json(
    state: &AppState,
    services: &serde_json::Value,
    folder: &FolderRow,
    elsewhere: u64,
) -> serde_json::Value {
    let settings = state.settings.current();
    let coordinator = &state.heart_acquisition_coordinator;
    let in_use = sources_in_use(
        &coordinator.enabled_steps(false),
        &coordinator.enabled_steps(true),
    );
    let music_server = if state.settings.startup_mode().is_octo() {
        own_library_row(&state.own_library.state().get(), elsewhere)
    } else {
        music_server_row(services)
    };
    setup_answer(vec![
        music_server,
        library_folder_setup_row(folder),
        download_source_row(&in_use, services),
        song_check_row(&state.acoust_id.link_view(), settings.soulseek.verify_downloads),
        radio_row(settings.last_fm.enable_radio, &services["lastfm"]),
        notifications_row(
            &settings.notifications.ntfy_url,
            &settings.notifications.discord_webhook_url,
        ),
    ])
}

/// The checklist's answer: the rows, and the summary of the required ones, where `missing`
/// counts those that are bad, `checking` those still pending, and any required warnings hold back
/// the "Setup complete" wording.
pub(super) fn setup_answer(rows: Vec<SetupRow>) -> serde_json::Value {
    let required = rows.iter().filter(|row| row.required).count();
    let count = |state| {
        rows.iter()
            .filter(|row| row.required && row.state == state)
            .count()
    };
    let missing = count(SetupState::Bad);
    let checking = count(SetupState::Pending);
    let warned = count(SetupState::Warn);
    let text = match (missing, checking, warned) {
        (0, 0, 0) => "Setup complete. Point your music apps at the address below.".to_string(),
        (0, 0, 1) => "1 step needs attention.".to_string(),
        (0, 0, n) => format!("{n} steps need attention."),
        (0, _, _) => "Checking setup…".to_string(),
        (1, _, _) => "1 step left before hearts work.".to_string(),
        (n, _, _) => format!("{n} steps left before hearts work."),
    };
    json!({
        "rows": rows,
        "summary": {
            "required": required,
            "done": required - missing - checking,
            "missing": missing,
            "checking": checking,
            "text": text,
        },
    })
}

/// The heart sources in order, each with its own switches, whether hearts use it now, why not,
/// and its place in each walk. Soulseek's entry reads the link as built at startup.
fn heart_sources(state: &AppState) -> serde_json::Value {
    let settings = state.settings.current();
    let link = state.soulseek_link.as_ref();
    let coordinator = &state.heart_acquisition_coordinator;
    json!(heart_source_entries(
        &settings,
        link.built(),
        soulseek_restart_pending(&settings, link),
        &coordinator.enabled_steps(false),
        &coordinator.enabled_steps(true),
    ))
}

/// The `heartSources` entries, one per row of `heart_download_order`, with the walks hearts take
/// now (`song`, `album`) and the Soulseek link as built (`built`, `restart_pending`).
pub(super) fn heart_source_entries(
    settings: &octo_core::settings::AppSettings,
    built: SoulseekBuilt,
    restart_pending: bool,
    song: &[HeartDownloadSource],
    album: &[HeartDownloadSource],
) -> Vec<serde_json::Value> {
    let place = |walk: &[HeartDownloadSource], source| {
        walk.iter()
            .position(|step| *step == source)
            .map(|at| json!({ "position": at + 1, "of": walk.len() }))
    };
    settings
        .heart_download_order()
        .into_iter()
        .map(|step| {
            let source = step.source;
            let song_on = step.song_enabled == Some(true);
            let album_on = step.album_enabled == Some(true);
            let (in_song, in_album) = (place(song, source), place(album, source));
            let in_use = in_song.is_some() || in_album.is_some();
            let why = if in_use {
                None
            } else {
                why_not_tried(settings, built, source, song_on || album_on)
            };
            let mut entry = json!({
                "source": source_name(source),
                "stepOn": { "song": song_on, "album": album_on },
                "inUse": in_use,
                "why": why,
                "song": in_song,
                "album": in_album,
            });
            if source == HeartDownloadSource::Soulseek {
                entry["pendingRestart"] = json!(restart_pending);
            }
            entry
        })
        .collect()
}

/// Why hearts skip a source, the first that applies: its own switches are off, Soulseek was off
/// when the link was built, Mornye is off, or it isn't set up (for Soulseek, the address was
/// blank when the link was built).
fn why_not_tried(
    settings: &octo_core::settings::AppSettings,
    built: SoulseekBuilt,
    source: HeartDownloadSource,
    step_on: bool,
) -> Option<&'static str> {
    if !step_on {
        return Some("switchedOff");
    }
    match source {
        HeartDownloadSource::Soulseek if !built.switched_on => Some("serviceOff"),
        HeartDownloadSource::Soulseek if !built.address_set => Some("notSetUp"),
        HeartDownloadSource::Mornye if !settings.spotiflac.is_on() => Some("mornyeOff"),
        HeartDownloadSource::Lidarr if !lidarr_set_up(&settings.lidarr) => Some("notSetUp"),
        _ => None,
    }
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
        Err(e) => {
            warn!("Lidarr's choices could not be read: {e}");
            object_result(
                StatusCode::BAD_REQUEST,
                &json!({ "error": lidarr_words(e.kind()) }),
            )
        }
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
    // A typed address without a scheme ("lidarr:8686") reads as a URL of scheme "lidarr" and
    // fails as nothing answering, so it is told here.
    let address = request.base_url.as_deref().unwrap_or("").trim();
    let lowered = address.to_ascii_lowercase();
    if !address.is_empty() && !lowered.starts_with("http://") && !lowered.starts_with("https://") {
        return lidarr_refusal(LidarrErrorKind::BadAddress);
    }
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
        Err(e) => {
            warn!("The Lidarr test failed: {e}");
            lidarr_refusal(e.kind())
        }
    }
}

/// `lidarr/test`'s refusal: the plain words for `kind`, and the kind's name for the page.
fn lidarr_refusal(kind: LidarrErrorKind) -> Response {
    object_result(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": lidarr_words(kind), "kind": kind.name() }),
    )
}

/// The dashboard's words for a Lidarr failure. None holds a status code.
fn lidarr_words(kind: LidarrErrorKind) -> &'static str {
    match kind {
        LidarrErrorKind::KeyRefused => {
            "Lidarr refused this API key. Copy it again from Settings, General, Security in Lidarr."
        }
        LidarrErrorKind::BadAddress => "Start the address with http:// or https://.",
        LidarrErrorKind::Unreachable => {
            "Nothing answered at that address. Use the address you open Lidarr at, such as http://192.168.1.10:8686."
        }
        LidarrErrorKind::TimedOut => "Lidarr took too long to answer. Check the address, then try again.",
        LidarrErrorKind::NotLidarr => "Something answered, but it isn't Lidarr. Check the address and port.",
        LidarrErrorKind::ServerError => "Lidarr had an error. Check Lidarr's own log, then try again.",
        LidarrErrorKind::Missing => "Add Lidarr's address and API key first.",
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
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        state.stop_application();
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
        let unlocked =
            crate::services::gate::test_kit::TestGate::mint_unlocked_with(state.gate_locks.clone());
        let reply = get_status(
            State(state.clone()),
            caller,
            None,
            None,
            HeaderMap::new(),
            unlocked,
        )
        .await;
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
        assert_eq!(
            unreachable.detail,
            "Octo can't reach Deezer right now, so albums, artists and song details come from Apple Music's catalog. It tries again on its own."
        );
        assert!(
            !unreachable.detail.contains("connection refused"),
            "the engine's own error stays in the log"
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
