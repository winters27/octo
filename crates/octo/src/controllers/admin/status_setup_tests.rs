//! The status answer's cards, setup checklist and heart sources: each card's tone, plain words and
//! button, the checklist's rows and summary, the library folder's kept answer, the Soulseek link as
//! built at startup against the saved switch, and the contract fixtures the dashboard's tests read.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Extension;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use http_body_util::BodyExt;
use octo_core::common::Clock;
use octo_core::settings::{
    AppSettings, DownloadSource, HeartDownloadSource, LidarrSettings, ServerMode, SettingsStore,
    SoulseekSettings, SubsonicSettings,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::contract_fixtures::assert_matches_fixture;
use super::system::{
    ACOUST_ID_CONNECT_AFTER, ACOUST_ID_CONNECT_BEFORE, ACOUST_ID_OTHER_APP, BUILT_IN_KEY_REFUSED, FolderRow,
    LAST_FM_REFUSED, LASTFM_KEY_WORDS, LastFmFinding, LidarrFinding, NO_APP_KEY, OLD_SHIM,
    OWN_LIBRARY_DAMAGED, OWN_LIBRARY_FIRST_LOOK, OWN_LIBRARY_FOLDER_CHANGED, OWN_LIBRARY_FOLDER_SILENT,
    OWN_LIBRARY_HELD, OWN_LIBRARY_OPENING, OWN_LIBRARY_TAKEN_OVER, ProbeMiss, SONG_CHECKS_OFF,
    SOULSEEK_TURNED_OFF, SOULSEEK_TURNED_ON, SUBMISSION_KEY_REFUSED, ServiceProbe, SetupRow, SetupState,
    SonicFinding, download_source_row, get_status, heart_source_entries, last_fm_row,
    library_folder_setup_row, library_status, lidarr_row, lidarr_set_up, music_server_row, navidrome_row,
    notifications_row, other_server_row, own_library_row, probe_mornye, radio_row, setup_answer, shim_row,
    slskd_row, song_check_row, sonic_row, soulseek_restart_pending,
};
use crate::app::{AppState, TestServices};
use crate::middleware::admin_sign_in_gate::Caller;
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::admin::library_folder_check::LibraryFolderCheck;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::common::test_fakes::OffLink;
use crate::services::fingerprint::acoust_id_link::{Clock as AccountClock, LinkView};
use crate::services::fingerprint::{AcoustIdClient, AcoustIdRateLimitHandler, AcoustIdRateLimiter};
use crate::services::gate::test_kit::TestGate;
use crate::services::own_library::kinds::{PassKind, PassPhase};
use crate::services::own_library::seam_types::CallKind;
use crate::services::own_library::state::{
    Breaker, Counts, LibraryState, Mounted, PassEnd, PassNow, StoreState,
};
use crate::services::soulseek::soulseek_client::{SoulseekBuilt, SoulseekClient};
use crate::services::soulseek::soulseek_link::{
    ISoulseekLink, SoulseekLink, SoulseekLinkState, SoulseekServerReading,
};
use crate::services::test_support::refused_address;
use crate::services::updates::native_install::InstallKind;

const NAVIDROME: &str = "http://navidrome:4533";
const SHIM: &str = "http://yt-dlp-shim:8080";
const SONIC: &str = "http://octo-sonic:8000";

/// A port that refuses at once, as an address.
fn closed() -> String {
    format!("http://{}", refused_address())
}

/// A moment before the date lookups need a user key.
fn before_the_date() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

/// The date lookups need a user key from.
fn the_date() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
}

/// The AcoustID account's clock, stopped at `now`.
fn at(now: DateTime<Utc>) -> AccountClock {
    Arc::new(move || now)
}

/// Settings whose services all point at `closed`, hearting downloads from Soulseek with Use
/// Soulseek at `soulseek_on`, song checks on, and no AcoustID key of the person's own.
fn settings(closed: &str, soulseek_on: bool) -> AppSettings {
    let mut settings = AppSettings {
        subsonic: SubsonicSettings {
            url: Some(closed.to_string()),
            auto_detect_download_path: false,
            download_on_star: true,
            download_album_on_star: true,
            download_source: DownloadSource::Soulseek,
            ..Default::default()
        },
        soulseek: SoulseekSettings {
            enabled: soulseek_on,
            base_url: Some(closed.to_string()),
            verify_downloads: true,
            ..Default::default()
        },
        ..Default::default()
    };
    settings.radio_sources.sonic_url = closed.to_string();
    settings
}

/// A Docker install's facts, listening on 8080.
fn docker(app_port_env: Option<u16>, admin_port: u16) -> DeployFacts {
    DeployFacts {
        install: InstallKind::Docker,
        app_port_env,
        listener_port: 8080,
        admin_port,
    }
}

/// A Docker install on one port, with `OCTO_APP_PORT=5274`.
fn shared_port() -> DeployFacts {
    docker(Some(5274), 0)
}

/// A test state over `settings`, the YouTube downloader at `closed`, an AcoustID client with Octo's
/// own key asking `closed` and reading the time from `clock`, a library folder that takes files,
/// and these install facts.
fn state_at(
    settings: AppSettings,
    closed: &str,
    clock: AccountClock,
    facts: DeployFacts,
) -> octo_gate_ticket::Guarded<AppState> {
    let mut state = AppState::for_tests_with(
        settings,
        TestServices {
            raw_settings: vec![("YouTube:ShimUrl".into(), closed.to_string())],
            ..Default::default()
        },
    );
    let acoust_id = AcoustIdClient::with_built_in_key(
        Arc::new(AcoustIdRateLimitHandler::with_base_url(
            Arc::new(AcoustIdRateLimiter::new()),
            url::Url::parse(&format!("{closed}/")).expect("an address"),
        )),
        state.settings.clone(),
        Some("octo-key"),
    )
    .with_clock(clock);
    {
        let inner = state
            .services_mut()
            .expect("nothing else holds a fresh test state");
        inner.acoust_id = Arc::new(acoust_id);
        inner.library_folder_check = Arc::new(LibraryFolderCheck::new().with_probe(|_| true));
    }
    assert!(state.deploy.set(facts).is_ok(), "the install facts are set once");
    state
}

/// [`state_at`] before the date, on a shared port.
fn ready(settings: AppSettings, closed: &str) -> octo_gate_ticket::Guarded<AppState> {
    state_at(settings, closed, at(before_the_date()), shared_port())
}

/// A signed-in dashboard admin.
fn admin() -> Caller {
    Some(Extension(AdminCaller::new(
        Some("admin".into()),
        AdminCallerKind::Dashboard,
    )))
}

async fn json_of(response: Response) -> Value {
    let bytes = response.into_body().collect().await.expect("a body").to_bytes();
    serde_json::from_slice(&bytes).expect("a JSON answer")
}

/// The status answer for `caller`.
async fn status_as(state: &AppState, caller: Caller) -> Value {
    let unlocked = TestGate::mint_unlocked_with(state.gate_locks.clone());
    json_of(
        get_status(
            State(state.clone()),
            caller,
            None,
            None,
            HeaderMap::new(),
            unlocked,
        )
        .await,
    )
    .await
}

/// The admin status answer without the crash badge, which depends on the crash store.
async fn admin_status(state: &AppState) -> Value {
    let mut body = status_as(state, admin()).await;
    body.as_object_mut().expect("an object").remove("crashes");
    body
}

/// The checklist row `id`.
fn setup_row<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["setup"]["rows"]
        .as_array()
        .expect("the rows")
        .iter()
        .find(|row| row["id"] == id)
        .expect("the row")
}

/// The heart source entry for `source`.
fn source_entry<'a>(body: &'a Value, source: &str) -> &'a Value {
    body["heartSources"]
        .as_array()
        .expect("the entries")
        .iter()
        .find(|entry| entry["source"] == source)
        .expect("the entry")
}

/// A card's tone, words and button.
#[track_caller]
fn assert_card(probe: &ServiceProbe, state: &str, detail: &str, fix: Option<(&str, &str)>) {
    let card = json!(probe);
    assert_eq!(card["state"], state, "{card}");
    assert_eq!(card["detail"], detail, "{card}");
    let fix = fix.map_or(Value::Null, |(tab, label)| json!({"tab": tab, "label": label}));
    assert_eq!(card["fix"], fix, "{card}");
}

/// A checklist row's tone, whether it counts, its words, its button and its action.
#[track_caller]
fn assert_row(
    row: SetupRow,
    state: &str,
    required: bool,
    text: &str,
    fix: (&str, &str),
    action: Option<&str>,
) {
    let row = json!(row);
    assert_eq!(row["state"], state, "{row}");
    assert_eq!(row["required"], required, "{row}");
    assert_eq!(row["text"], text, "{row}");
    assert_eq!(row["fix"], json!({"tab": fix.0, "label": fix.1}), "{row}");
    assert_eq!(row["action"], json!(action), "{row}");
}

/// The AcoustID account row in `state`.
fn view(state: &'static str, deadline_passed: bool, needs_key: bool) -> LinkView {
    LinkView {
        state,
        code: None,
        url: None,
        expires_utc: None,
        device: None,
        was_approved: false,
        can_connect: true,
        needs_key,
        pasted_set: false,
        pasted_refused: false,
        own_app_key_set: false,
        deadline_passed,
        saved: true,
    }
}

/// Every card each probe can draw, in the order `every_card_reads_as_its_cause` lists.
fn every_card() -> Vec<ServiceProbe> {
    let built = |switched_on, address_set| SoulseekBuilt {
        switched_on,
        address_set,
    };
    let reading = |link, name: Option<&str>| {
        Some(Some(SoulseekServerReading::new(
            link,
            None,
            name.map(str::to_string),
            None,
        )))
    };
    let runs = |sound, profiles, switched_on| SonicFinding::Runs {
        sound,
        profiles,
        switched_on,
    };
    vec![
        navidrome_row("", None),
        navidrome_row(NAVIDROME, Some(Ok(reqwest::StatusCode::OK))),
        navidrome_row(NAVIDROME, Some(Ok(reqwest::StatusCode::INTERNAL_SERVER_ERROR))),
        navidrome_row(NAVIDROME, Some(Err(ProbeMiss::BadAddress))),
        navidrome_row(NAVIDROME, Some(Err(ProbeMiss::NoAnswer))),
        slskd_row(built(false, true), None, None),
        slskd_row(built(true, false), None, None),
        slskd_row(built(true, true), None, Some(None)),
        slskd_row(
            built(true, true),
            None,
            reading(SoulseekLinkState::LoggedIn, Some(" dj ")),
        ),
        slskd_row(
            built(true, true),
            None,
            reading(SoulseekLinkState::LoggedIn, Some(" ")),
        ),
        slskd_row(
            built(true, true),
            None,
            reading(SoulseekLinkState::NotLoggedIn, None),
        ),
        slskd_row(built(true, true), None, reading(SoulseekLinkState::Unknown, None)),
        slskd_row(built(false, true), Some(true), None),
        slskd_row(built(true, true), Some(false), Some(None)),
        lidarr_row(LidarrFinding::NotSetUp),
        lidarr_row(LidarrFinding::SourceNotSetUp),
        lidarr_row(LidarrFinding::NoChoices),
        lidarr_row(LidarrFinding::NoAnswer),
        lidarr_row(LidarrFinding::Indexers("Waiting for Lidarr's indexers".into())),
        lidarr_row(LidarrFinding::StuckFavorites(
            "'Artist - Album' landed in Lidarr, but Octo hasn't starred it yet: Octo can't see Lidarr's imported files in its music folder; check that both mount the same folder"
                .into(),
        )),
        lidarr_row(LidarrFinding::Answers),
        shim_row(SHIM, Ok(reqwest::StatusCode::OK), true),
        shim_row(SHIM, Ok(reqwest::StatusCode::OK), false),
        shim_row(SHIM, Ok(reqwest::StatusCode::BAD_GATEWAY), false),
        shim_row(SHIM, Err(ProbeMiss::BadAddress), false),
        shim_row(SHIM, Err(ProbeMiss::NoAnswer), false),
        sonic_row(SONIC, SonicFinding::BadAddress),
        sonic_row(SONIC, SonicFinding::NoAnswer),
        sonic_row(SONIC, runs(true, false, true)),
        sonic_row(SONIC, runs(false, true, false)),
        sonic_row(SONIC, runs(false, false, false)),
        sonic_row(SONIC, runs(false, false, true)),
        sonic_row(SONIC, SonicFinding::OffInEnv),
        sonic_row(SONIC, SonicFinding::CannotSee),
        sonic_row(SONIC, SonicFinding::Error),
        last_fm_row(LastFmFinding::NoKey),
        last_fm_row(LastFmFinding::Refused),
        last_fm_row(LastFmFinding::Answers),
        last_fm_row(LastFmFinding::Error),
    ]
}

/// Whether `text` holds a status code, "reachable", "credentials" or "Optional".
fn says_a_banned_word(text: &str) -> bool {
    let status_code = text.match_indices("HTTP ").any(|(at, _)| {
        let rest = &text.as_bytes()[at + 5..];
        rest.len() >= 3 && rest[..3].iter().all(u8::is_ascii_digit)
    });
    status_code
        || ["reachable", "credentials", "Optional"]
            .iter()
            .any(|word| text.contains(word))
}

/// Every card reads as its cause: its tone, its plain words and its button, by the table of
/// services and states.
// Fails without the change because the cards carry "HTTP 200", "reachable" and "Optional" words
// and no `state` or `fix`.
#[test]
fn every_card_reads_as_its_cause() {
    let fix = |tab| Some((tab, "Fix"));
    let expected: Vec<(&str, &str, Option<(&str, &str)>)> = vec![
        (
            "bad",
            "Not set up yet. Add your Navidrome address on Music server.",
            fix("subsonic"),
        ),
        ("ok", "Connected to http://navidrome:4533.", None),
        (
            "bad",
            "Navidrome answered with an error. Check the address on Music server.",
            fix("subsonic"),
        ),
        (
            "bad",
            "The Navidrome address isn't valid. Check it on Music server.",
            fix("subsonic"),
        ),
        (
            "bad",
            "Octo can't reach Navidrome at http://navidrome:4533. Check the address on Music server.",
            fix("subsonic"),
        ),
        ("off", "Off.", Some(("soulseek/use-soulseek", "Turn on"))),
        ("off", "Not set up.", Some(("soulseek", "Set up"))),
        (
            "bad",
            "Can't connect. Check the address, user name and password on the Soulseek page.",
            fix("soulseek"),
        ),
        ("ok", "Connected. Logged in to Soulseek as dj.", None),
        ("ok", "Connected.", None),
        (
            "warn",
            "Not signed in to the Soulseek network, so hearts can't download from it. Your Soulseek username and password go in the .env file beside docker-compose.yml (SLSKD_SOULSEEK_USERNAME and SLSKD_SOULSEEK_PASSWORD). Then restart Octo.",
            fix("soulseek"),
        ),
        ("ok", "Connected.", None),
        ("warn", SOULSEEK_TURNED_ON, None),
        ("warn", SOULSEEK_TURNED_OFF, None),
        ("off", "Not set up.", Some(("lidarr", "Set up"))),
        (
            "bad",
            "Switched on as a download source but not set up. Add its address and API key on the Lidarr page.",
            fix("lidarr"),
        ),
        (
            "warn",
            "Pick a root folder and profiles on the Lidarr page.",
            fix("lidarr"),
        ),
        (
            "bad",
            "Can't connect. Check the address and API key on the Lidarr page.",
            fix("lidarr"),
        ),
        ("warn", "Waiting for Lidarr's indexers", fix("lidarr")),
        (
            "warn",
            "'Artist - Album' landed in Lidarr, but Octo hasn't starred it yet: Octo can't see Lidarr's imported files in its music folder; check that both mount the same folder",
            fix("lidarr"),
        ),
        ("ok", "Connected.", None),
        ("warn", OLD_SHIM, fix("downloads/download-sources")),
        ("ok", "Connected.", None),
        (
            "bad",
            "The YouTube downloader answered with an error. Check its container's log.",
            fix("downloads/download-sources"),
        ),
        (
            "bad",
            "The YouTube downloader address isn't valid. Check the YouTube helper address in Streams & hearts.",
            fix("downloads/download-sources"),
        ),
        (
            "bad",
            "Octo can't reach the YouTube downloader at http://yt-dlp-shim:8080. Check the YouTube helper address in Streams & hearts.",
            fix("downloads/download-sources"),
        ),
        (
            "bad",
            "The Sound analysis address isn't valid. Check it in the Sound analysis settings on the Radio page.",
            fix("radio/sound-analysis"),
        ),
        (
            "bad",
            "Octo can't reach Sound analysis at http://octo-sonic:8000. Check its address in the Sound analysis settings on the Radio page.",
            fix("radio/sound-analysis"),
        ),
        ("ok", "Connected.", None),
        (
            "warn",
            "Running for transitions. Sounds alike is off.",
            fix("radio/sound-analysis"),
        ),
        ("off", "Off.", Some(("radio/sound-analysis", "Turn on"))),
        ("off", "Off in .env.", Some(("radio/sound-analysis", "Turn on"))),
        ("off", "Off in .env.", Some(("radio/sound-analysis", "Turn on"))),
        (
            "bad",
            "Can't see the music folder. Mount it into the Sound analysis container.",
            fix("radio/sound-analysis"),
        ),
        (
            "bad",
            "Sound analysis answered with an error. Check its container's log.",
            fix("radio/sound-analysis"),
        ),
        ("off", LASTFM_KEY_WORDS, Some(("lastfm", "Set up"))),
        ("bad", LAST_FM_REFUSED, fix("lastfm")),
        ("ok", "Connected.", None),
        (
            "bad",
            "Last.fm had an error. Try again in a while.",
            fix("lastfm"),
        ),
    ];
    let cards = every_card();
    assert_eq!(cards.len(), expected.len());
    for (card, (state, detail, fix)) in cards.iter().zip(expected) {
        assert_card(card, state, detail, fix);
    }
    // The Soulseek card always says whether a restart is owed; the others never do.
    assert_eq!(json!(cards[5])["pendingRestart"], false);
    assert_eq!(json!(cards[12])["pendingRestart"], true);
    assert!(json!(cards[0]).get("pendingRestart").is_none());
    // A refused Last.fm key keeps `ok`: radio and search go on without it.
    assert_eq!(json!(cards[36])["ok"], true);
    assert_eq!(json!(cards[36])["warning"], true);
    // The indexers card still marks its warning as one about the indexers.
    assert_eq!(json!(cards[18])["indexers"], true);
    assert_eq!(json!(cards[19])["warning"], true);
    // Lidarr is set up only with both an address and a key, neither blank.
    let lidarr = |base_url: Option<&str>, api_key: Option<&str>| LidarrSettings {
        base_url: base_url.map(str::to_string),
        api_key: api_key.map(str::to_string),
        ..Default::default()
    };
    assert!(lidarr_set_up(&lidarr(Some("http://lidarr:8686"), Some("key"))));
    assert!(!lidarr_set_up(&lidarr(None, Some("key"))), "no address");
    assert!(
        !lidarr_set_up(&lidarr(Some("http://lidarr:8686"), None)),
        "no key"
    );
    assert!(
        !lidarr_set_up(&lidarr(Some("  "), Some("key"))),
        "a blank address"
    );
    assert!(
        !lidarr_set_up(&lidarr(Some("http://lidarr:8686"), Some(" "))),
        "a blank key"
    );
}

/// An address that makes no request reads as not valid on the Music server, YouTube downloader
/// and Sound analysis cards.
// Fails without the change because those cards carry reqwest's "An invalid request URI was
// provided" text.
#[tokio::test]
async fn an_address_that_makes_no_request_reads_as_not_valid() {
    let closed = closed();
    let bad = "http://exa mple";
    let mut typed = settings(&closed, true);
    typed.subsonic.url = Some(bad.to_string());
    typed.radio_sources.sonic_url = bad.to_string();
    let state = AppState::for_tests_with(
        typed,
        TestServices {
            raw_settings: vec![("YouTube:ShimUrl".into(), bad.to_string())],
            ..Default::default()
        },
    );
    assert!(state.deploy.set(shared_port()).is_ok());
    let body = admin_status(&state).await;
    for (card, detail) in [
        (
            "navidrome",
            "The Navidrome address isn't valid. Check it on Music server.",
        ),
        (
            "ytDlpShim",
            "The YouTube downloader address isn't valid. Check the YouTube helper address in Streams & hearts.",
        ),
        (
            "sonic",
            "The Sound analysis address isn't valid. Check it in the Sound analysis settings on the Radio page.",
        ),
    ] {
        assert_eq!(body["services"][card]["detail"], detail, "{card}");
        assert_eq!(body["services"][card]["state"], "bad", "{card}");
    }
}

/// No card, checklist row or summary says a status code, "reachable", "credentials" or
/// "Optional".
// Fails without the change because today's cards say "HTTP 200", "reachable" and "Optional".
#[tokio::test]
async fn no_card_or_row_says_http_reachable_credentials_or_optional() {
    let mut texts: Vec<String> = every_card().iter().map(|card| card.detail.clone()).collect();
    for state in [
        "idle",
        "unknown",
        "declined",
        "expired",
        "revoked",
        "notTaking",
        "otherApp",
        "pastedRefused",
        "appKeyRefused",
        "noAppKey",
        "connected",
        "pasted",
        "pending",
        "checking",
        "off",
    ] {
        for (deadline_passed, needs_key) in [(false, false), (true, false), (false, true)] {
            texts.push(song_check_row(&view(state, deadline_passed, needs_key), true).text);
        }
    }
    let closed = closed();
    let body = admin_status(&ready(settings(&closed, true), &closed)).await;
    for (name, card) in body["services"].as_object().expect("the cards") {
        texts.push(format!("{name}: {}", card["detail"].as_str().unwrap_or_default()));
    }
    for row in body["setup"]["rows"].as_array().expect("the rows") {
        texts.push(row["text"].as_str().unwrap_or_default().to_string());
    }
    texts.push(
        body["setup"]["summary"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    );
    assert!(
        says_a_banned_word("HTTP 200 from x"),
        "the check finds a status code"
    );
    for text in &texts {
        assert!(!says_a_banned_word(text), "{text}");
    }
}

/// Before the date, with no account, the song check row is an optional offer and does not count
/// toward setup.
#[test]
fn the_song_check_before_the_date_warns_and_counts_for_nothing() {
    let row = song_check_row(&view("idle", false, false), true);
    assert_eq!(row.state, SetupState::Off);
    assert!(!row.required);
    assert_eq!(row.text, ACOUST_ID_CONNECT_BEFORE);
    assert_eq!(row.action, Some("acoustidConnect"));
    let answer = setup_answer(vec![
        SetupRow::new(
            "musicServer",
            "Music server",
            true,
            SetupState::Ok,
            "Connected.",
            "subsonic",
        ),
        row,
    ]);
    assert_eq!(
        answer["summary"],
        json!({"required": 1, "done": 1, "missing": 0, "checking": 0,
            "text": "Setup complete. Point your music apps at the address below."})
    );
}

/// From the date, or once lookups need a key, an unconnected song check row stays an optional
/// offer (with the after-date words, read at the time of the status read with no restart), while a
/// broken connection becomes bad and counts toward setup.
#[tokio::test]
async fn from_the_date_the_song_check_is_required_with_no_restart() {
    let after = song_check_row(&view("idle", true, false), true);
    assert_eq!((after.state, after.required), (SetupState::Off, false));
    assert_eq!(after.text, ACOUST_ID_CONNECT_AFTER);
    let needing = song_check_row(&view("idle", false, true), true);
    assert_eq!(
        (needing.state, needing.required),
        (SetupState::Off, false),
        "idle without a key stays an optional offer"
    );
    let broken = song_check_row(&view("revoked", true, false), true);
    assert_eq!(
        (broken.state, broken.required),
        (SetupState::Bad, true),
        "a broken connection counts from the date"
    );

    let closed = closed();
    let now = Arc::new(Mutex::new(before_the_date()));
    let reading = now.clone();
    let state = state_at(
        settings(&closed, true),
        &closed,
        Arc::new(move || *reading.lock()),
        shared_port(),
    );
    let body = admin_status(&state).await;
    let row = setup_row(&body, "songCheck");
    assert_eq!(row["state"], "off");
    assert_eq!(row["required"], false);
    assert_eq!(row["text"], ACOUST_ID_CONNECT_BEFORE);
    assert_eq!(body["setup"]["summary"]["required"], 3);

    *now.lock() = the_date();
    let body = admin_status(&state).await;
    let row = setup_row(&body, "songCheck");
    assert_eq!(row["state"], "off");
    assert_eq!(row["required"], false);
    assert_eq!(row["text"], ACOUST_ID_CONNECT_AFTER);
    assert_eq!(
        body["setup"]["summary"],
        json!({"required": 3, "done": 1, "missing": 2, "checking": 0,
            "text": "2 steps left before hearts work."})
    );
}

/// The download source row names the sources in use and which answer, reading each card's `ok`.
// Fails without the change because the old answer has no setup rows.
#[test]
fn the_download_source_row_names_who_answers() {
    use HeartDownloadSource::{Lidarr, Mornye, Soulseek, YouTube};

    let cards = |answering: &[&str]| {
        let mut cards = serde_json::Map::new();
        for name in ["slskd", "mornye", "ytDlpShim", "lidarr"] {
            cards.insert(name.to_string(), json!({ "ok": answering.contains(&name) }));
        }
        Value::Object(cards)
    };
    let fix = ("downloads/download-sources", "Fix");
    let open = ("downloads/download-sources", "Open");
    let words = "No download source is switched on, so hearting a song downloads nothing.";
    assert_row(
        download_source_row(&[], &cards(&[])),
        "bad",
        true,
        words,
        fix,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek], &cards(&[])),
        "bad",
        true,
        "Soulseek is switched on but isn't answering.",
        fix,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, YouTube], &cards(&[])),
        "bad",
        true,
        "Soulseek and YouTube are switched on but aren't answering.",
        fix,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, Mornye, Lidarr], &cards(&[])),
        "bad",
        true,
        "Soulseek, Mornye and Lidarr are switched on but aren't answering.",
        fix,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, Mornye], &cards(&["mornye"])),
        "ok",
        true,
        "Hearting a song in your app downloads it. Mornye is answering.",
        open,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, YouTube], &cards(&["ytDlpShim"])),
        "ok",
        true,
        "Hearting a song in your app downloads it. YouTube is answering.",
        open,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, Mornye], &cards(&["slskd", "mornye"])),
        "ok",
        true,
        "Hearting a song in your app downloads it. Soulseek and Mornye are answering.",
        open,
        None,
    );
    // Up but not signed in to the Soulseek network: it answers, yet a heart cannot download.
    let signed_out = json!({"slskd": {"ok": true, "state": "warn", "blocksDownloads": true}});
    assert_row(
        download_source_row(&[Soulseek], &signed_out),
        "bad",
        true,
        "Soulseek is switched on but isn't signed in to the Soulseek network, so hearts can't download from it.",
        fix,
        None,
    );
    assert_row(
        download_source_row(&[Soulseek, Mornye], &signed_out),
        "bad",
        true,
        "Soulseek is switched on but isn't signed in to the Soulseek network, so hearts can't download from it. Mornye is switched on but isn't answering.",
        fix,
        None,
    );
    let with_mornye = json!({"slskd": {"ok": true, "blocksDownloads": true}, "mornye": {"ok": true}});
    assert_row(
        download_source_row(&[Soulseek, Mornye], &with_mornye),
        "ok",
        true,
        "Hearting a song in your app downloads it. Mornye is answering.",
        open,
        None,
    );
    // `ok`, never `state`: a Soulseek card that warns for a restart still answers.
    assert_row(
        download_source_row(&[Soulseek], &json!({"slskd": {"ok": true, "state": "warn"}})),
        "ok",
        true,
        "Hearting a song in your app downloads it. Soulseek is answering.",
        open,
        None,
    );
}

/// The music server row reads the Music server card.
// Fails without the change because the old answer has no setup rows.
#[test]
fn the_music_server_row_reads_its_card() {
    let services = |card: ServiceProbe| json!({ "navidrome": card });
    assert_row(
        music_server_row(&services(navidrome_row(
            NAVIDROME,
            Some(Ok(reqwest::StatusCode::OK)),
        ))),
        "ok",
        true,
        "Connected to http://navidrome:4533.",
        ("subsonic", "Open"),
        None,
    );
    assert_row(
        music_server_row(&services(other_server_row("http://plexsonic:3127"))),
        "warn",
        true,
        "Connected to http://plexsonic:3127. Music can still play, but it doesn't say it's Navidrome, so its accounts can't open this dashboard.",
        ("subsonic", "Fix"),
        None,
    );
    let down = navidrome_row(NAVIDROME, Some(Err(ProbeMiss::NoAnswer)));
    let words = down.detail.clone();
    assert_row(
        music_server_row(&services(down)),
        "bad",
        true,
        &words,
        ("subsonic", "Fix"),
        None,
    );
}

/// Octo's own library with its database open and its music folder proven, holding `songs` songs.
fn own_library(songs: u64) -> LibraryState {
    LibraryState {
        enabled: true,
        store: StoreState::Open,
        mounted: Mounted::Proven,
        counts: Counts {
            present: songs,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A pass of `kind` in `phase`, with these files listed, to read and read.
fn pass(kind: PassKind, phase: PassPhase, listed: u64, to_read: u64, read: u64) -> PassNow {
    PassNow {
        lib: 1,
        pass: 2,
        kind,
        phase,
        started_ms: 1_000,
        listed,
        to_read,
        read,
    }
}

/// The music server row for [`own_library`] with 4,200 songs, changed by `change`.
fn own_library_changed(change: impl FnOnce(&mut LibraryState)) -> SetupRow {
    let mut library = own_library(4_200);
    change(&mut library);
    own_library_row(&library, 0)
}

/// A whole pass that ended proven.
fn ended() -> PassEnd {
    PassEnd {
        lib: 1,
        pass: 1,
        kind: PassKind::Whole,
        ended_ms: 900,
        proven: true,
    }
}

/// In Octo mode the music server row reads Octo's own library: how many songs it serves, its first
/// index with its progress, a later scan, and each state that needs a hand, whose button opens
/// Octo's own library on the Status page. No word of it is about Navidrome.
// Fails without the change because Octo mode's row read the Navidrome card: "Music server" with
// the card's "Octo built-in library (3 songs, 0 albums)" and a button to the Music server page.
#[test]
fn the_octo_mode_music_server_row_reads_octos_own_library() {
    let scan = ("libscan", "Open");
    let card = |label| ("status/own-library", label);
    let mut texts = Vec::new();
    let mut check = |row: SetupRow, state: &str, text: &str, fix: (&str, &str)| {
        assert_eq!(row.id, "musicServer");
        assert_eq!(row.title, "Your music library");
        texts.push(row.text.clone());
        assert_row(row, state, true, text, fix, None);
    };

    check(
        own_library_row(&own_library(0), 0),
        "ok",
        "Octo serves your library to your apps itself, over OpenSubsonic. Your music folder has no songs yet.",
        scan,
    );
    check(
        own_library_row(&own_library(1), 0),
        "ok",
        "Octo serves your 1 song to your apps itself, over OpenSubsonic.",
        scan,
    );
    check(
        own_library_row(&own_library(4_200), 0),
        "ok",
        "Octo serves your 4,200 songs to your apps itself, over OpenSubsonic.",
        scan,
    );
    check(
        own_library_row(&own_library(4_200), 180),
        "ok",
        "Octo serves your 4,380 songs to your apps itself, over OpenSubsonic.",
        scan,
    );

    let first = |now: PassNow| {
        let mut library = own_library(0);
        library.mounted = Mounted::Unknown;
        library.pass = Some(now);
        own_library_row(&library, 0)
    };
    check(
        first(pass(PassKind::Whole, PassPhase::Listing, 512, 0, 0)),
        "ok",
        "Octo is indexing your music folder for the first time: 512 files found so far.",
        scan,
    );
    check(
        first(pass(PassKind::Whole, PassPhase::Listing, 1, 0, 0)),
        "ok",
        "Octo is indexing your music folder for the first time: 1 file found so far.",
        scan,
    );
    check(
        first(pass(PassKind::Whole, PassPhase::Reading, 4_000, 4_000, 1_200)),
        "ok",
        "Octo is indexing your music folder for the first time: 1,200 of 4,000 files read.",
        scan,
    );
    let changes = "Octo serves your 4,200 songs to your apps itself, over OpenSubsonic. It's checking your music folder for changes now.";
    check(
        own_library_changed(|library| {
            library.last_pass = Some(ended());
            library.pass = Some(pass(PassKind::Whole, PassPhase::Reading, 4_200, 4_200, 10));
        }),
        "ok",
        changes,
        scan,
    );
    check(
        own_library_changed(|library| {
            library.pass = Some(pass(PassKind::Watcher, PassPhase::Reading, 3, 3, 1));
        }),
        "ok",
        changes,
        scan,
    );

    check(
        own_library_changed(|library| library.store = StoreState::Corrupt),
        "bad",
        OWN_LIBRARY_DAMAGED,
        card("Fix"),
    );
    check(
        own_library_changed(|library| library.store = StoreState::Fenced),
        "bad",
        OWN_LIBRARY_TAKEN_OVER,
        card("Fix"),
    );
    check(
        own_library_changed(|library| library.store = StoreState::Held),
        "bad",
        OWN_LIBRARY_HELD,
        card("Fix"),
    );
    check(
        own_library_changed(|library| library.store = StoreState::Closed),
        "pending",
        OWN_LIBRARY_OPENING,
        card("Open"),
    );
    check(
        own_library_changed(|library| library.breaker = Breaker::Open { kind: CallKind::List }),
        "warn",
        OWN_LIBRARY_FOLDER_SILENT,
        card("Fix"),
    );
    check(
        own_library_changed(|library| library.mounted = Mounted::Unproven),
        "warn",
        OWN_LIBRARY_FOLDER_CHANGED,
        card("Fix"),
    );
    check(
        own_library_changed(|library| library.mounted = Mounted::Unknown),
        "pending",
        OWN_LIBRARY_FIRST_LOOK,
        scan,
    );

    for text in &texts {
        assert!(!text.contains("Navidrome"), "{text}");
        assert!(!says_a_banned_word(text), "{text}");
    }
}

/// An Octo mode status: the music server row is Octo's own library with its song count, and no
/// row tells the owner to fix a Navidrome connection, even with an old Navidrome address saved.
// Fails without the change because Octo mode's music server row was the Navidrome card's, titled
// "Music server" with a button to the Music server page.
#[tokio::test]
async fn an_octo_mode_status_lists_octos_own_library_and_no_navidrome_step() {
    let closed = closed();
    let mut typed = settings(&closed, true);
    typed.server.mode = ServerMode::Octo;
    typed.subsonic.auto_detect_download_path = true;
    let state = ready(typed, &closed);
    state
        .own_library
        .state()
        .update(|library| *library = own_library(3));
    let body = admin_status(&state).await;
    assert_eq!(body["startupMode"], "octo");
    let row = setup_row(&body, "musicServer");
    assert_eq!(row["title"], "Your music library");
    assert_eq!(row["state"], "ok");
    assert_eq!(
        row["text"],
        "Octo serves your 3 songs to your apps itself, over OpenSubsonic."
    );
    assert_eq!(row["fix"], json!({"tab": "libscan", "label": "Open"}));
    assert_ne!(
        setup_row(&body, "libraryFolder")["state"],
        "pending",
        "no Navidrome is asked for the folder"
    );
    for row in body["setup"]["rows"].as_array().expect("the rows") {
        let text = row["text"].as_str().unwrap_or_default();
        assert!(!text.contains("Navidrome"), "{row}");
        assert_ne!(row["fix"]["tab"], "subsonic", "{row}");
    }
}

/// A Navidrome mode status keeps the Navidrome card's music server row, whatever Octo's own
/// library holds.
// Fails without the change only if the mode switch reads the wrong mode: this pins release/next's
// Navidrome mode row.
#[tokio::test]
async fn a_navidrome_mode_status_keeps_the_navidrome_music_server_row() {
    let closed = closed();
    let state = ready(settings(&closed, true), &closed);
    state
        .own_library
        .state()
        .update(|library| *library = own_library(3));
    let body = admin_status(&state).await;
    assert_eq!(body["startupMode"], "navidrome");
    assert_eq!(
        setup_row(&body, "musicServer"),
        &json!({
            "id": "musicServer",
            "title": "Music server",
            "state": "bad",
            "required": true,
            "text": format!("Octo can't reach Navidrome at {closed}. Check the address on Music server."),
            "fix": {"tab": "subsonic", "label": "Fix"},
            "action": null,
        })
    );
    assert_eq!(
        setup_row(&body, "musicServer")["text"],
        body["services"]["navidrome"]["detail"]
    );
}

/// The song check row for every account state, before the date, after it, and once lookups need
/// a key.
// Fails without the change because the old answer has no setup rows (the downloads card's one
// account line was the only reading).
#[test]
fn the_song_check_row_reads_every_account_state() {
    let tab = "checks/acoustid-account";
    let connect = Some("acoustidConnect");
    for (deadline_passed, needs_key, miss, required) in [
        (false, false, "warn", false),
        (true, false, "bad", true),
        (false, true, "bad", true),
    ] {
        let row = |state: &'static str| song_check_row(&view(state, deadline_passed, needs_key), true);
        let asking = if required {
            ACOUST_ID_CONNECT_AFTER
        } else {
            ACOUST_ID_CONNECT_BEFORE
        };
        for state in ["idle", "unknown"] {
            assert_row(row(state), "off", false, asking, (tab, "Set up"), connect);
        }
        for (state, text, action) in [
            (
                "declined",
                "Connecting to AcoustID was cancelled. Connect again to keep the song check on.",
                connect,
            ),
            (
                "expired",
                "The AcoustID connection ran out. Connect again to keep the song check on.",
                connect,
            ),
            (
                "revoked",
                "AcoustID access was taken back. Connect again to keep the song check on.",
                connect,
            ),
            (
                "notTaking",
                "AcoustID access was taken back. Connect again to keep the song check on.",
                connect,
            ),
            ("otherApp", ACOUST_ID_OTHER_APP, connect),
            ("pastedRefused", SUBMISSION_KEY_REFUSED, None),
            ("appKeyRefused", BUILT_IN_KEY_REFUSED, None),
            ("noAppKey", NO_APP_KEY, None),
        ] {
            assert_row(row(state), miss, required, text, (tab, "Fix"), action);
        }
        for state in ["connected", "pasted"] {
            assert_row(row(state), "ok", required, "Connected.", (tab, "Open"), None);
        }
        for state in ["pending", "checking"] {
            assert_row(
                row(state),
                "pending",
                required,
                "Waiting for AcoustID to answer.",
                (tab, "Open"),
                None,
            );
        }
        let checks_off = song_check_row(&view("idle", deadline_passed, needs_key), false);
        assert_row(
            checks_off,
            "off",
            required,
            SONG_CHECKS_OFF,
            ("checks", "Turn on"),
            None,
        );
        assert_row(
            row("off"),
            "off",
            required,
            SONG_CHECKS_OFF,
            ("checks", "Turn on"),
            None,
        );
    }
}

/// Every summary case: complete, checking, one step left, and several, counting only required
/// rows.
// Fails without the change because the old answer has no setup summary.
#[test]
fn the_summary_counts_the_rows_that_count() {
    let row = |required, state| {
        SetupRow::new(
            "musicServer",
            "Music server",
            required,
            state,
            "Words.",
            "subsonic",
        )
    };
    let summary = |rows: Vec<SetupRow>| setup_answer(rows)["summary"].clone();
    assert_eq!(
        summary(vec![
            row(true, SetupState::Ok),
            row(true, SetupState::Ok),
            row(false, SetupState::Bad)
        ]),
        json!({"required": 2, "done": 2, "missing": 0, "checking": 0,
            "text": "Setup complete. Point your music apps at the address below."})
    );
    assert_eq!(
        summary(vec![row(true, SetupState::Ok), row(true, SetupState::Pending)]),
        json!({"required": 2, "done": 1, "missing": 0, "checking": 1, "text": "Checking setup…"})
    );
    assert_eq!(
        summary(vec![
            row(true, SetupState::Bad),
            row(true, SetupState::Pending),
            row(true, SetupState::Warn)
        ]),
        json!({"required": 3, "done": 1, "missing": 1, "checking": 1,
            "text": "1 step left before hearts work."})
    );
    assert_eq!(
        summary(vec![
            row(true, SetupState::Bad),
            row(true, SetupState::Bad),
            row(true, SetupState::Off),
            row(false, SetupState::Bad),
        ]),
        json!({"required": 3, "done": 1, "missing": 2, "checking": 0,
            "text": "2 steps left before hearts work."})
    );
    assert_eq!(
        summary(vec![
            row(true, SetupState::Warn),
            row(true, SetupState::Ok),
            row(true, SetupState::Ok),
        ]),
        json!({"required": 3, "done": 3, "missing": 0, "checking": 0,
            "text": "1 step needs attention."})
    );
    assert_eq!(
        summary(vec![
            row(true, SetupState::Warn),
            row(true, SetupState::Warn),
            row(false, SetupState::Ok),
        ]),
        json!({"required": 2, "done": 2, "missing": 0, "checking": 0,
            "text": "2 steps need attention."})
    );
}

/// The radio row reads the Last.fm radio switch first, then the Last.fm card.
// Fails without the change because the old answer has no setup rows.
#[test]
fn the_radio_row_reads_the_switch_then_the_key() {
    let card = |finding| json!(last_fm_row(finding));
    assert_row(
        radio_row(false, &card(LastFmFinding::Refused)),
        "off",
        false,
        "Radio is off.",
        ("radio", "Turn on"),
        None,
    );
    assert_row(
        radio_row(true, &card(LastFmFinding::NoKey)),
        "off",
        false,
        LASTFM_KEY_WORDS,
        ("lastfm", "Set up"),
        None,
    );
    assert_row(
        radio_row(true, &card(LastFmFinding::Refused)),
        "warn",
        false,
        LAST_FM_REFUSED,
        ("lastfm", "Fix"),
        None,
    );
    assert_row(
        radio_row(true, &card(LastFmFinding::Answers)),
        "ok",
        false,
        "Last.fm answers.",
        ("radio", "Open"),
        None,
    );
}

/// The notifications row is set up when ntfy or Discord has an address, either one.
// Fails without the change because the old answer has no setup rows.
#[test]
fn the_notifications_row_reads_whether_a_message_can_go() {
    let set_up = "Messages are set up. Send a test from Notifications.";
    let off = "A message on your phone when a heart fails.";
    let tab = "notifications";
    assert_row(
        notifications_row("https://ntfy.sh/octo", ""),
        "ok",
        false,
        set_up,
        (tab, "Open"),
        None,
    );
    assert_row(
        notifications_row("", "https://discord.com/api/webhooks/1/x"),
        "ok",
        false,
        set_up,
        (tab, "Open"),
        None,
    );
    assert_row(
        notifications_row("", ""),
        "off",
        false,
        off,
        (tab, "Set up"),
        None,
    );
    assert_row(
        notifications_row("  ", " "),
        "off",
        false,
        off,
        (tab, "Set up"),
        None,
    );
}

/// The library folder row: ok, bad (with and without a path) and checking.
// Fails without the change because the old answer has no setup rows.
#[test]
fn the_library_folder_row_reads_ok_bad_and_checking() {
    let title_tab = "library";
    assert_row(
        library_folder_setup_row(&FolderRow::Writable("/music".into())),
        "ok",
        true,
        "New songs are saved to /music.",
        (title_tab, "Open"),
        None,
    );
    assert_row(
        library_folder_setup_row(&FolderRow::NotWritable("/music".into())),
        "bad",
        true,
        "Octo can't write to /music. Check the folder's permissions, or pick another folder.",
        (title_tab, "Fix"),
        None,
    );
    assert_row(
        library_folder_setup_row(&FolderRow::NotWritable(String::new())),
        "bad",
        true,
        "Octo has no folder to save songs in. Pick one on the Library folder page.",
        (title_tab, "Fix"),
        None,
    );
    assert_row(
        library_folder_setup_row(&FolderRow::Checking),
        "pending",
        true,
        "Checking the folder…",
        (title_tab, "Open"),
        None,
    );
}

/// The admin answer on a shared port and the signed-out answer match their fixtures.
// Fails without the change because the fixtures and the comparison do not exist, and the admin
// answer has no `setup`, `heartSources`, `state` or `fix`.
#[tokio::test]
async fn the_admin_and_anonymous_answers_match_their_fixtures() {
    let closed = closed();
    let state = ready(settings(&closed, true), &closed);
    assert_matches_fixture("status-admin.json", &admin_status(&state).await);
    assert_matches_fixture("status-anonymous.json", &status_as(&state, None).await);
}

/// A split install whose app port is guessed matches its fixture.
// Fails without the change because the fixture and the comparison do not exist.
#[tokio::test]
async fn a_split_install_matches_its_fixture() {
    let closed = closed();
    let state = state_at(
        settings(&closed, true),
        &closed,
        at(before_the_date()),
        docker(None, 5275),
    );
    assert_matches_fixture("status-admin-split.json", &admin_status(&state).await);
}

/// A shared-port install with an outside address set matches its fixture.
// Fails without the change because the fixture and the comparison do not exist.
#[tokio::test]
async fn a_set_outside_address_matches_its_fixture() {
    let closed = closed();
    let mut typed = settings(&closed, true);
    typed.server.public_url = "https://music.example.com".into();
    let state = ready(typed, &closed);
    assert_matches_fixture("status-admin-public.json", &admin_status(&state).await);
}

/// Each switched-off cause says "Off." or "Off in .env." with "Turn on"; Use Soulseek changed
/// after startup waits for a restart, both ways, with no button of its own.
// Fails without the change because the cards say "Off. Optional." and "Sounds alike is off",
// carry no `fix` or `pendingRestart`, and a Soulseek turned on after startup reads from the saved
// switch.
#[tokio::test]
async fn a_switched_off_service_says_off_with_turn_on_and_use_soulseek_waits_for_a_restart() {
    let closed = closed();
    let state = ready(settings(&closed, false), &closed);
    let body = admin_status(&state).await;
    let slskd = &body["services"]["slskd"];
    assert_eq!(slskd["detail"], "Off.");
    assert_eq!(slskd["state"], "off");
    assert_eq!(
        slskd["fix"],
        json!({"tab": "soulseek/use-soulseek", "label": "Turn on"})
    );
    assert_eq!(slskd["pendingRestart"], false);

    for (built_on, saved_on, words, ok) in [
        (false, true, SOULSEEK_TURNED_ON, true),
        (true, false, SOULSEEK_TURNED_OFF, false),
    ] {
        let state = ready(settings(&closed, built_on), &closed);
        state.settings.set(settings(&closed, saved_on));
        let body = admin_status(&state).await;
        let slskd = &body["services"]["slskd"];
        assert_eq!(slskd["detail"], words, "built {built_on}");
        assert_eq!(slskd["state"], "warn", "built {built_on}");
        assert_eq!(slskd["fix"], Value::Null, "built {built_on}");
        assert_eq!(slskd["pendingRestart"], true, "built {built_on}");
        assert_eq!(
            slskd["ok"], ok,
            "the link built at startup still answers, built {built_on}"
        );
    }

    let turn_on = Some(("radio/sound-analysis", "Turn on"));
    let quiet = SonicFinding::Runs {
        sound: false,
        profiles: false,
        switched_on: false,
    };
    assert_card(&sonic_row(SONIC, quiet), "off", "Off.", turn_on);
    assert_card(
        &sonic_row(SONIC, SonicFinding::OffInEnv),
        "off",
        "Off in .env.",
        turn_on,
    );

    let mornye = probe_mornye(&state).await;
    assert_eq!(mornye["detail"], "Off.");
    assert_eq!(mornye["state"], "off");
    assert_eq!(mornye["fix"], json!({"tab": "spotiflac", "label": "Turn on"}));
}

/// No card or row whose cause is a switch reads "Not set up" or carries "Set up"; a blank Soulseek
/// address at startup still reads "Not set up." with "Set up".
// Fails without the change because the cards have no `fix` and Mornye's off says "Optional".
#[tokio::test]
async fn a_switch_never_reads_as_not_set_up() {
    for card in every_card() {
        let card = json!(card);
        if card["fix"]["label"] == "Turn on" {
            let detail = card["detail"].as_str().unwrap_or_default();
            assert!(!detail.contains("Not set up"), "{card}");
        }
        if card["detail"] == "Not set up." {
            assert_eq!(card["fix"]["label"], "Set up", "{card}");
        }
    }
    let blank = SoulseekBuilt {
        switched_on: true,
        address_set: false,
    };
    assert_card(
        &slskd_row(blank, None, None),
        "off",
        "Not set up.",
        Some(("soulseek", "Set up")),
    );

    let closed = closed();
    let mut off = settings(&closed, false);
    off.last_fm.enable_radio = false;
    off.soulseek.verify_downloads = false;
    let body = admin_status(&ready(off, &closed)).await;
    let cards = body["services"].as_object().expect("the cards").values();
    for item in cards.chain(body["setup"]["rows"].as_array().expect("the rows")) {
        if item["fix"]["label"] == "Turn on" {
            let words = item.get("detail").or_else(|| item.get("text")).expect("words");
            assert!(
                !words.as_str().unwrap_or_default().contains("Not set up"),
                "{item}"
            );
        }
    }
    assert_eq!(body["services"]["slskd"]["fix"]["label"], "Turn on");
    assert_eq!(setup_row(&body, "radio")["fix"]["label"], "Turn on");
    assert_eq!(setup_row(&body, "songCheck")["fix"]["label"], "Turn on");
}

/// The library folder is asked on the first status read, kept for ten minutes, and always asked
/// by the Library folder page.
// Fails without the change because there is no kept answer: the status has no library folder row
// and the Library folder page writes its probe file directly.
#[tokio::test]
async fn the_library_folder_is_probed_once_per_ten_minutes_and_always_by_its_page() {
    let closed = closed();
    let mut state = ready(settings(&closed, true), &closed);
    let probes = Arc::new(AtomicUsize::new(0));
    let now = Arc::new(Mutex::new(before_the_date()));
    let (counter, reading) = (probes.clone(), now.clone());
    state
        .services_mut()
        .expect("nothing else holds a fresh test state")
        .library_folder_check = Arc::new(
        LibraryFolderCheck::new()
            .with_clock(Clock::new(move || *reading.lock()))
            .with_probe(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                true
            }),
    );
    let probed = || probes.load(Ordering::SeqCst);

    let body = admin_status(&state).await;
    assert_eq!(probed(), 1, "the first read probes");
    assert_eq!(setup_row(&body, "libraryFolder")["state"], "ok");
    admin_status(&state).await;
    assert_eq!(probed(), 1, "a read right after keeps the answer");
    *now.lock() += TimeDelta::minutes(10);
    admin_status(&state).await;
    assert_eq!(probed(), 2, "ten minutes on, the next read probes");
    for asked in [3, 4] {
        let unlocked = TestGate::mint_unlocked_with(state.gate_locks.clone());
        let page = library_status(State((*state).clone()), unlocked).await;
        assert!(page.status().is_success());
        assert_eq!(probed(), asked, "the Library folder page always asks");
    }
}

/// Use Soulseek turned on, and turned off, after startup: the answers match their fixtures.
// Fails without the change because the fixtures do not exist and the answer reads the saved
// switch with no `pendingRestart`.
#[tokio::test]
async fn the_soulseek_restart_answers_match_their_fixtures() {
    let closed = closed();
    for (built_on, saved_on, name) in [
        (false, true, "status-admin-soulseek-turned-on.json"),
        (true, false, "status-admin-soulseek-turned-off.json"),
    ] {
        let state = ready(settings(&closed, built_on), &closed);
        state.settings.set(settings(&closed, saved_on));
        assert_matches_fixture(name, &admin_status(&state).await);
    }
}

/// The restart helper, the Soulseek card and the Soulseek heart source entry agree for every
/// built and saved pair.
// Fails without the change because there is no helper, no `pendingRestart` and no entry.
#[tokio::test]
async fn the_restart_helper_the_slskd_card_and_the_soulseek_entry_agree() {
    let closed = closed();
    for (built_on, saved_on) in [(false, false), (false, true), (true, false), (true, true)] {
        let state = ready(settings(&closed, built_on), &closed);
        state.settings.set(settings(&closed, saved_on));
        let pending = soulseek_restart_pending(&state.settings.current(), state.soulseek_link.as_ref());
        let pair = format!("built {built_on}, saved {saved_on}");
        assert_eq!(pending, built_on != saved_on, "{pair}");
        let body = admin_status(&state).await;
        assert_eq!(body["services"]["slskd"]["pendingRestart"], pending, "{pair}");
        assert_eq!(
            source_entry(&body, "Soulseek")["pendingRestart"],
            pending,
            "{pair}"
        );
        assert_eq!(body["services"]["slskd"]["state"] == "warn", pending, "{pair}");
    }
}

/// The heart sources follow the walk hearts take now and the Soulseek link built at startup, in
/// the rows' order, with why each skipped one is skipped.
// Fails without the change because the answer has no `heartSources`.
#[tokio::test]
async fn heart_sources_follow_the_walk_and_the_link_built_at_startup() {
    let closed = closed();
    let one = json!({"position": 1, "of": 1});
    let body = admin_status(&ready(settings(&closed, true), &closed)).await;
    let sources: Vec<&str> = body["heartSources"]
        .as_array()
        .expect("the entries")
        .iter()
        .map(|entry| entry["source"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(sources, ["Soulseek", "Mornye", "YouTube", "Lidarr"]);
    let soulseek = source_entry(&body, "Soulseek");
    assert_eq!(soulseek["inUse"], true);
    assert_eq!(soulseek["why"], Value::Null);
    assert_eq!(soulseek["song"], one);
    assert_eq!(soulseek["album"], one);
    assert_eq!(soulseek["pendingRestart"], false);
    let mornye = source_entry(&body, "Mornye");
    assert_eq!(mornye["why"], "mornyeOff");
    assert!(mornye.get("pendingRestart").is_none());
    assert_eq!(source_entry(&body, "YouTube")["why"], "switchedOff");

    let body = admin_status(&ready(settings(&closed, false), &closed)).await;
    assert_eq!(source_entry(&body, "Soulseek")["why"], "serviceOff");

    let mut blank = settings(&closed, true);
    blank.soulseek.base_url = None;
    let body = admin_status(&ready(blank, &closed)).await;
    assert_eq!(source_entry(&body, "Soulseek")["why"], "notSetUp");
    assert_eq!(body["services"]["slskd"]["detail"], "Not set up.");

    // Built off, saved on: hearts still skip Soulseek until the restart.
    let state = ready(settings(&closed, false), &closed);
    state.settings.set(settings(&closed, true));
    let body = admin_status(&state).await;
    let soulseek = source_entry(&body, "Soulseek");
    assert_eq!(soulseek["why"], "serviceOff");
    assert_eq!(soulseek["inUse"], false);
    assert_eq!(soulseek["pendingRestart"], true);

    // Built on, saved off: hearts still use Soulseek until the restart.
    let state = ready(settings(&closed, true), &closed);
    state.settings.set(settings(&closed, false));
    let body = admin_status(&state).await;
    let soulseek = source_entry(&body, "Soulseek");
    assert_eq!(soulseek["why"], Value::Null);
    assert_eq!(soulseek["song"], one);
    assert_eq!(soulseek["album"], one);
    assert_eq!(soulseek["pendingRestart"], true);

    // Lidarr switched on as the source with no address or key.
    let lidarr = AppSettings {
        subsonic: SubsonicSettings {
            download_on_star: true,
            download_album_on_star: true,
            download_source: DownloadSource::Lidarr,
            ..Default::default()
        },
        ..Default::default()
    };
    let built = SoulseekBuilt {
        switched_on: true,
        address_set: true,
    };
    let entries = heart_source_entries(&lidarr, built, false, &[], &[]);
    let entry = entries
        .iter()
        .find(|entry| entry["source"] == "Lidarr")
        .expect("Lidarr's entry");
    assert_eq!(entry["stepOn"], json!({"song": true, "album": true}));
    assert_eq!(entry["why"], "notSetUp");
}

/// The Soulseek link answers the switch and the address it was built with; a link that only says
/// whether it is off reads as switched on exactly when it is not off.
// Fails without the change because there is no `built()`.
#[tokio::test]
async fn the_soulseek_link_answers_what_it_was_built_with() {
    let store = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    for (enabled, base_url, switched_on, address_set) in [
        (true, Some("http://slskd:5030"), true, true),
        (true, None, true, false),
        (true, Some("  "), true, false),
        (false, Some("http://slskd:5030"), false, true),
        (false, None, false, false),
    ] {
        let client = SoulseekClient::new(&SoulseekSettings {
            enabled,
            base_url: base_url.map(str::to_string),
            ..Default::default()
        });
        let link = SoulseekLink::new(client, store.clone());
        let case = format!("{enabled} {base_url:?}");
        assert_eq!(
            link.built(),
            SoulseekBuilt {
                switched_on,
                address_set
            },
            "{case}"
        );
        assert_eq!(link.is_off(), !(switched_on && address_set), "{case}");
    }
    assert_eq!(
        OffLink.built(),
        SoulseekBuilt {
            switched_on: false,
            address_set: true
        }
    );
}

#[tokio::test]
async fn non_navidrome_with_ready_folder_and_source_still_warns() {
    let plexsonic = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::path("/rest/ping"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {
                "status": "failed",
                "version": "1.16.1",
                "type": "Plexsonic",
                "serverVersion": "0.1.20",
                "error": { "code": 10, "message": "missing" }
            }
        })))
        .mount(&plexsonic)
        .await;
    let mornye = wiremock::MockServer::start().await;
    for (verb, path, body) in [
        (
            "GET",
            "/api/v1/info",
            json!({"name": "Mornye", "version": "1.0.5", "api_version": "v1", "multiuser": false, "authenticated": true}),
        ),
        (
            "GET",
            "/api/v1/extensions",
            json!({"providers": [{"provider": "ext:example-ext", "installed": true}]}),
        ),
        (
            "POST",
            "/api/get_signed_sessions",
            json!({"result": {"sessions": [
                {"key": "gateway-v2-abc-6836abb49bb0e8c9", "kind": "gateway", "label": "Example",
                 "extensions": ["example-ext"], "state": "active", "auth_paused_s": 0.0}]}}),
        ),
        (
            "POST",
            "/api/get_download_services",
            json!({"result": {"services": [
                {"id": "ext:example-ext", "label": "Example", "extensions": ["example-ext"]}]}}),
        ),
    ] {
        wiremock::Mock::given(wiremock::matchers::method(verb))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(&mornye)
            .await;
    }

    let closed = closed();
    let mut typed = settings(&closed, false);
    typed.subsonic.url = Some(plexsonic.uri());
    typed.subsonic.heart_download_sources = vec![octo_core::settings::HeartDownloadStep {
        source: HeartDownloadSource::Mornye,
        enabled: Some(true),
        song_enabled: Some(true),
        album_enabled: Some(true),
    }];
    typed.spotiflac.url = mornye.uri();
    typed.spotiflac.enabled = true;
    typed.soulseek.enabled = false;
    typed.soulseek.base_url = None;
    let state = ready(typed, &closed);
    state.mornye_row.set_wait(std::time::Duration::from_secs(30));

    let body = admin_status(&state).await;
    assert_eq!(body["services"]["navidrome"]["ok"], true);
    assert_eq!(body["services"]["navidrome"]["warning"], true);
    assert_eq!(body["services"]["navidrome"]["state"], "warn");
    assert_eq!(
        body["services"]["navidrome"]["fix"],
        json!({ "tab": "subsonic", "label": "Fix" })
    );
    assert_eq!(body["musicBackend"]["kind"], "subsonic");
    assert_eq!(body["musicBackend"]["name"], "Music Server");
    assert_eq!(body["musicBackend"]["warning"], true);
    assert_eq!(body["musicBackend"]["connected"], true);
    assert_eq!(setup_row(&body, "musicServer")["state"], "warn");
    assert_eq!(setup_row(&body, "libraryFolder")["state"], "ok");
    assert_eq!(setup_row(&body, "downloadSource")["state"], "ok");
    assert_eq!(body["setup"]["summary"]["missing"], 0);
    assert_eq!(body["setup"]["summary"]["text"], "1 step needs attention.");
}
