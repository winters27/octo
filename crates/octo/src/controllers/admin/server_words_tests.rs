//! The server's words and answers that the dashboard reads: updates by hand (T-R10b to T-R10h),
//! the radio notes (T-R9), the 1.12 strings, and the history routes' errors (T-R8j).

use axum::http::{Method, StatusCode};
use octo_core::settings::AppSettings;
use serde_json::{Value, json};

use super::{UpdateFixture, app, request, send};
use crate::app::AppState;
use crate::controllers::admin::lastfm::{RADIO_ARTIST_GENRE_NOTE, RADIO_DISCOVERY_NOTE, RADIO_TAG_NOTE};
use crate::controllers::admin::system;
use crate::services::last_fm::last_fm_key::KeyVerdict;

/// A contract fixture from `octo/wwwroot/admin/tests/fixtures/contract/`.
fn fixture(name: &str) -> Value {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../octo/wwwroot/admin/tests/fixtures/contract")
        .join(name);
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
}

/// True when `actual` has exactly the fixture's fields and values, where the fixture's string
/// `"<any>"` matches any string.
fn fixture_matches(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::String(_), Value::String(wildcard)) if wildcard == "<any>" => true,
        (Value::Object(got), Value::Object(want)) => {
            got.len() == want.len()
                && want
                    .iter()
                    .all(|(key, value)| got.get(key).is_some_and(|found| fixture_matches(found, value)))
        }
        (Value::Array(got), Value::Array(want)) => {
            got.len() == want.len()
                && got
                    .iter()
                    .zip(want)
                    .all(|(found, value)| fixture_matches(found, value))
        }
        _ => actual == expected,
    }
}

fn assert_fixture(actual: &Value, name: &str) {
    let expected = fixture(name);
    assert!(
        fixture_matches(actual, &expected),
        "{name}\nactual:   {actual}\nexpected: {expected}"
    );
}

/// The source of a file under `crates/octo/src`, or under `crates/octo-core/src` with `core`.
fn source(core: bool, file: &str) -> String {
    let krate = if core { "../octo-core/src" } else { "src" };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(krate)
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// ---- Updates by hand -------------------------------------------------------------------------

/// T-R10c and T-R10g at the route: an answer saved while checks were on offers nothing once
/// they are off, and the update is refused with the 1.8.3 words. Fails without the change
/// because the card still offers the update and the 409 has the old words.
#[tokio::test]
async fn an_old_answer_with_checks_turned_off_offers_nothing() {
    let f = UpdateFixture::start("2026.10.01").await;
    assert_eq!(f.get().await["updateAvailable"], json!(true));
    let mut settings = f.state.settings.current().as_ref().clone();
    settings.updates.check = false;
    f.state.settings.set(settings);

    let view = f.get().await;
    assert_eq!(view["updateAvailable"], json!(false));
    assert_eq!(view["askedByHand"], json!(false));
    f.helper();
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.body,
        r#"{"error":"Press Check for updates first, so Octo knows which release is newest."}"#
    );
    assert!(!f.requested());
}

/// T-R10b and T-R10e: with checks off, Check for updates asks GitHub, the card offers the
/// release, and the update goes ahead. Fails without the change because the press asks nothing.
#[tokio::test]
async fn with_checks_off_check_for_updates_asks_by_hand_and_updates() {
    let f = UpdateFixture::start_off("2026.10.01").await;
    assert_eq!(f.asked().await, 0);
    let view = f.get().await;
    assert_eq!(view["updateAvailable"], json!(false));
    assert_eq!(view["askedByHand"], json!(false));

    let view = f.check_now().await;
    assert_eq!(f.asked().await, 1);
    assert_eq!(view["enabled"], json!(false));
    assert_eq!(view["askedByHand"], json!(true));
    assert_eq!(view["updateAvailable"], json!(true));
    assert_eq!(view["latest"]["tag"], json!("2026.10.02.1"));

    f.helper();
    let reply = f.post("2026.10.02.1").await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.body);
    assert!(f.requested());
}

/// T-R10h: the card `update.json` holds. Fails without the change because there is no
/// `askedByHand`.
#[tokio::test]
async fn the_update_card_matches_its_fixture() {
    let f = UpdateFixture::start("2026.10.01").await;
    assert_fixture(&f.get().await, "update.json");
}

// ---- Radio notes ---------------------------------------------------------------------------

async fn radio(state: &AppState) -> Value {
    send(
        &app(state),
        request(Method::GET, "/api/admin/lastfm/radio", None, None),
    )
    .await
    .json()
}

fn no_notes() -> Value {
    json!({ "tag": null, "artistGenre": null, "discovery": null })
}

/// T-R9a. Fails without the change because the answer has no `notes` or `keyUsable`.
#[tokio::test]
async fn the_radio_notes_say_what_works_without_a_key() {
    let answer = radio(&AppState::for_tests(AppSettings::default())).await;
    assert_eq!(answer["keyUsable"], json!(false));
    assert_eq!(
        answer["notes"],
        json!({
            "tag": RADIO_TAG_NOTE,
            "artistGenre": RADIO_ARTIST_GENRE_NOTE,
            "discovery": RADIO_DISCOVERY_NOTE,
        })
    );

    let mut keyed = AppSettings::default();
    keyed.last_fm.api_key = "the-key".into();
    let answer = radio(&AppState::for_tests(keyed)).await;
    assert_eq!(answer["keyUsable"], json!(true));
    assert_eq!(answer["notes"], no_notes());

    let mut token = AppSettings::default();
    token.listen_brainz.token = "lb-token".into();
    let answer = radio(&AppState::for_tests(token)).await;
    assert_eq!(answer["notes"], no_notes());

    let mut listener = AppSettings::default();
    listener
        .listen_brainz
        .user_tokens
        .insert("alice".into(), "lb-alice".into());
    let answer = radio(&AppState::for_tests(listener)).await;
    assert!(answer["notes"]["artistGenre"].is_null());
}

/// T-R9b. Fails without the change because there is no `keyUsable`.
#[tokio::test]
async fn the_radio_notes_a_key_last_fm_refused() {
    let mut settings = AppSettings::default();
    settings.last_fm.api_key = "the-key".into();
    let state = AppState::for_tests(settings);
    let key = state.last_fm.key();
    let seq = key.begin();
    key.note("the-key", "track.getsimilar", seq, KeyVerdict::Refused(26));

    let answer = radio(&state).await;

    assert_eq!(answer["hasApiKey"], json!(true));
    assert_eq!(answer["keyUsable"], json!(false));
    assert_eq!(answer["notes"]["discovery"], json!(RADIO_DISCOVERY_NOTE));
}

/// T-R9e: the answer `lastfm-radio.json` holds, with the recorded stack's radio switches off.
/// Fails without the change because the answer has no `keyUsable` or `notes`.
#[tokio::test]
async fn the_radio_answer_matches_its_fixture() {
    let mut settings = AppSettings::default();
    settings.last_fm.enable_radio = false;
    settings.last_fm.enable_personalized_stations = false;
    settings.last_fm.enable_discovery_stations = false;
    settings.last_fm.expose_radio_as_playlists = false;
    settings.last_fm.expose_radio_as_streams = false;
    assert_fixture(&radio(&AppState::for_tests(settings)).await, "lastfm-radio.json");
}

/// T-R9d (guard): every reader of `LastFm.EnableRadio` DESIGN-R 4.9 lists still reads it.
#[test]
fn every_radio_switch_reader_still_reads_it() {
    let readers = [
        (false, "services/radio/song_radio_service.rs", 1),
        (
            false,
            "services/last_fm/last_fm_radio_recommendation_service.rs",
            2,
        ),
        (false, "controllers/subsonic/action_helpers.rs", 2),
        (false, "services/last_fm/last_fm_radio_refresh_worker.rs", 2),
        (false, "services/last_fm/last_fm_radio_stream_service.rs", 1),
        (false, "controllers/subsonic/stations.rs", 1),
        (false, "controllers/subsonic/stars.rs", 1),
        (false, "controllers/admin/lastfm.rs", 2),
        (true, "last_fm/last_fm_radio_refresh_policy.rs", 1),
    ];
    for (core, file, at_least) in readers {
        let reads = source(core, file).matches("enable_radio").count();
        assert!(reads >= at_least, "{file} reads enable_radio {reads} times");
    }
}

// ---- The 1.12 words ------------------------------------------------------------------------

/// Each 1.12 constant in `system.rs` says its new words. Fails without the change because the
/// constants hold the old words.
#[test]
fn the_status_constants_say_the_new_words() {
    assert_eq!(
        system::ACOUST_ID_OFF,
        "The song check is off. Octo compares each download with the catalog's own clip of the song, and keeps it only when it is the very recording you played."
    );
    assert_eq!(
        system::ACOUST_ID_HOLDS,
        "AcoustID isn't answering, so hearts wait for it."
    );
    assert_eq!(
        system::SUBMISSION_KEY_REFUSED,
        "AcoustID doesn't accept the user key you pasted. Fix or clear it on the Download checks page, under Paste a user key instead."
    );
    assert_eq!(
        system::BUILT_IN_KEY_REFUSED,
        "AcoustID refused Octo's own key, so the song check is off. Update Octo. Until then, your own AcoustID application works: set it on the Download checks page, under Use your own AcoustID application."
    );
    assert_eq!(
        system::ACOUST_ID_OTHER_APP,
        "Your AcoustID account was connected for an older version of Octo. Connect again to keep the song check on."
    );
    assert_eq!(
        system::ACOUST_ID_CONNECT_BEFORE,
        "Octo listens to each download to make sure it's the right song. Connect a free AcoustID account before January 1, 2027 to keep that check on."
    );
    assert_eq!(
        system::ACOUST_ID_CONNECT_AFTER,
        "Octo can't check downloads by their sound until you connect a free AcoustID account."
    );
    assert_eq!(
        system::LAST_FM_REFUSED,
        "Last.fm refused this key. Since December 1, 2026 a key needs Last.fm Pro."
    );
    assert_eq!(
        system::LASTFM_KEY_WORDS,
        "A working key adds Last.fm to radio, artist mixes and search, and lets Octo scrobble. Since December 1, 2026 a key needs Last.fm Pro."
    );
}

/// The Duplicates Scan now refusal names saving. Fails without the change because it has the
/// old words.
#[tokio::test]
async fn the_duplicates_scan_refusal_says_to_save_first() {
    let state = AppState::for_tests(AppSettings::default());
    let reply = send(
        &app(&state),
        request(Method::POST, "/api/admin/duplicates/scan", None, None),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"error":"Turn on library actions and the Duplicates playlist, and save, first."}"#
    );
}

/// The skipped-peers log line names the page the lever is on now. Fails without the change
/// because the line names the Soulseek admin page.
#[test]
fn the_rejected_peers_log_line_names_the_download_checks_page() {
    let text = source(false, "services/soulseek/soulseek_download_service.rs");
    assert!(
        text.contains("Use Forget rejected peers on \\\n"),
        "the line's wrap moved"
    );
    assert!(text.contains("the Download checks page.\","));
    assert!(!text.contains("Soulseek admin page"));
}

// ---- History routes (T-R8j) ------------------------------------------------------------------

/// T-R8j (pins today): each failure of the Library actions history routes answers a non-2xx
/// with an `error`, which the page shows.
#[tokio::test]
async fn the_history_routes_answer_every_failure_with_an_error() {
    let state = AppState::for_tests(AppSettings::default());
    let app = app(&state);
    let allow = json!({ "key": "no-such-song" });
    let token = state.browse_sessions.create("admin");
    let cases = [
        (Method::GET, "/api/admin/library-actions", None, None),
        (
            Method::GET,
            "/api/admin/library-actions/ignored-ratings",
            None,
            None,
        ),
        (
            Method::POST,
            "/api/admin/library-actions/allow-download",
            None,
            Some(allow.clone()),
        ),
        (
            Method::POST,
            "/api/admin/library-actions/allow-download",
            Some(token.as_str()),
            Some(allow),
        ),
    ];
    for (method, uri, token, body) in cases {
        let reply = send(&app, request(method.clone(), uri, token, body)).await;
        assert!(!reply.status.is_success(), "{method} {uri}: {}", reply.status);
        let error = reply.json()["error"].as_str().map(str::to_string);
        assert!(
            error.is_some_and(|e| !e.is_empty()),
            "{method} {uri}: {}",
            reply.body
        );
    }
}
