//! octoWanted's routes, their Family classes, the parameter rules, and the actions over the
//! assembled app in Navidrome mode: a signed-in person gets their Wanted, a bad sign-in gets 40,
//! and a member asking for everyone's items, another person's Retry or a move gets 50. "Here"
//! without a follower database: the scan account answers only over one music folder; a person's
//! own request asks with their sign-in at once, and what stays held settles after their next
//! signed-in call, in the background.

use std::time::Duration;

use axum::body::Body;
use axum::http::Method;
use octo_core::family::endpoints::{EndpointClass, rest_class};
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::test_app::*;
use super::wanted::*;
use crate::app::AppState;
use crate::http::pipeline::App;
use crate::services::manage::wanted::{HereAnswer, WantedWorld};
use crate::services::manage::wanted_live::{FOLDERS_KEPT, LiveWorld, wanted_for};
use crate::services::user_data::wanted_store::{
    self as rows, DatePrecision, Origin, ReleaseFact, SourceKind, WantedState,
};

const RG: &str = "33333333-3333-3333-3333-333333333333";

/// Navidrome as these calls need it: a ping and a person's search3 that accept the token "good",
/// getUser saying only "admin" is an admin, `folders` music folders, and "Renaissance" in a folder
/// only sam and the scan account can see.
struct WantedNavidrome {
    folders: usize,
}

impl Respond for WantedNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path();
        let query = query_of(request);
        let ok = |body: Value| {
            let mut doc = json!({"status": "ok", "version": "1.16.1", "type": "navidrome"});
            if let (Some(doc), Some(body)) = (doc.as_object_mut(), body.as_object()) {
                doc.extend(body.clone());
            }
            navidrome_json(&json!({ "subsonic-response": doc }).to_string())
        };
        if path.ends_with("/rest/ping") || path.ends_with("/rest/ping.view") {
            return if query.get("t").map(String::as_str) == Some("good") {
                navidrome_json(NAVIDROME_OK)
            } else {
                navidrome_json(NAVIDROME_WRONG_PASSWORD)
            };
        }
        if path.ends_with("/rest/getUser") {
            let username = query.get("username").cloned().unwrap_or_default();
            return ok(json!({"user": {"username": username, "adminRole": username == "admin"}}));
        }
        if path.ends_with("/rest/getMusicFolders") {
            let folders: Vec<Value> = (1..=self.folders)
                .map(|id| json!({"id": id, "name": format!("Folder {id}")}))
                .collect();
            return ok(json!({"musicFolders": {"musicFolder": folders}}));
        }
        if path.ends_with("/rest/search3") {
            let user = query.get("u").cloned().unwrap_or_default();
            if user != "scan" && query.get("t").map(String::as_str) != Some("good") {
                return navidrome_json(NAVIDROME_WRONG_PASSWORD);
            }
            let album: Vec<Value> = if user == "sam" || user == "scan" {
                vec![json!({"id": "al-1", "name": "Renaissance", "artist": "Beyonce", "year": 2020})]
            } else {
                Vec::new()
            };
            return ok(json!({"searchResult3": {"album": album}}));
        }
        ResponseTemplate::new(404)
    }
}

/// The app in Navidrome mode (the default `ServerMode`) over the fake Navidrome, one folder.
async fn navidrome_app() -> (octo_gate_ticket::Guarded<AppState>, App, MockServer) {
    navidrome_with(1).await
}

async fn navidrome_with(folders: usize) -> (octo_gate_ticket::Guarded<AppState>, App, MockServer) {
    let navidrome = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(WantedNavidrome { folders })
        .mount(&navidrome)
        .await;
    let state = state_with(settings(&navidrome.uri()), |_| {});
    let app = app(&state);
    (state, app, navidrome)
}

/// Octo's scan account, as an admin sign-in through Octo leaves it.
fn sign_in_scan_account(state: &AppState) {
    state.navidrome_identity.capture_login(
        br#"{"token":"jwt","isAdmin":true,"username":"scan","subsonicToken":"st","subsonicSalt":"ss"}"#,
    );
}

/// The `u` of every search3 Navidrome received.
async fn search_users(navidrome: &MockServer) -> Vec<String> {
    navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().ends_with("/rest/search3"))
        .map(|r| query_of(r).get("u").cloned().unwrap_or_default())
        .collect()
}

/// "Renaissance", out in 2020.
fn renaissance() -> ReleaseFact {
    ReleaseFact {
        rg_mbid: RG.into(),
        artist_mbid: "22222222-2222-2222-2222-222222222222".into(),
        artist: "Beyonce".into(),
        title: "Renaissance".into(),
        date: "2020-07-29".into(),
        precision: DatePrecision::Day,
        primary_type: "Album".into(),
        secondary_types: Vec::new(),
        first_credited: true,
        first_seen_utc: 1,
        checked_utc: 1,
        source: SourceKind::MusicBrainz,
    }
}

/// `user`'s request for "Renaissance", out and waiting to be fetched, with its release known.
async fn waiting_request(state: &AppState, user: &str) {
    let fact = renaissance();
    let request = rows::Request::for_fact(user, &fact, Origin::Manual, WantedState::Waiting, 1);
    let store = wanted_for(state).world().store().await.expect("userdata opens");
    store
        .write(move |tx| {
            rows::put_source(tx, &fact, true)?;
            Ok(rows::insert_request(tx, &request)?)
        })
        .await
        .expect("writes");
}

/// `user`'s request once the background settle has written `wanted` (waits on the work, at most
/// 5 s).
async fn row_once(state: &AppState, user: &str, wanted: WantedState) -> rows::Request {
    for _ in 0..500 {
        let row = row_of(state, user).await;
        if row.state == wanted {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{user}'s request never became {wanted:?}");
}

async fn row_of(state: &AppState, user: &str) -> rows::Request {
    let user = user.to_string();
    let store = wanted_for(state).world().store().await.expect("userdata opens");
    store
        .read(move |conn| rows::request(conn, &user, RG))
        .await
        .expect("reads")
        .expect("row")
}

/// One action as `user` signing in with `token`; `extra` is more of the query, starting with `&`.
async fn ask(app: &App, user: &str, token: &str, action: &str, extra: &str) -> Value {
    get(
        app,
        &format!("/rest/{action}?{}{extra}", auth(user, token, "octo-web")),
    )
    .await
    .envelope()
}

fn code_of(envelope: &Value) -> i64 {
    assert_eq!(envelope["status"], "failed", "{envelope}");
    envelope["error"]["code"].as_i64().expect("a code")
}

#[test]
fn every_wanted_action_is_routed_with_and_without_view() {
    let templates = routes().templates();
    for name in ACTIONS {
        assert!(templates.contains(&format!("/rest/{name}")), "{name}");
        assert!(templates.contains(&format!("/rest/{name}.view")), "{name}.view");
    }
    assert_eq!(templates.len(), 16);
}

#[test]
fn family_classes_match_what_each_action_does() {
    for name in [
        "getWanted",
        "findArtistForWatch",
        "watchArtist",
        "unwatchArtist",
        "cancelRequest",
    ] {
        assert_eq!(rest_class(name), Some(EndpointClass::Read), "{name}");
    }
    for name in ["requestRelease", "retryWanted"] {
        assert_eq!(rest_class(name), Some(EndpointClass::LibraryWrite), "{name}");
    }
    assert_eq!(rest_class("moveWanted"), Some(EndpointClass::Admin));
}

#[test]
fn only_an_admin_sees_everyone() {
    assert_eq!(scope(false, false), Ok(false));
    assert_eq!(scope(false, true), Ok(false));
    assert_eq!(scope(true, true), Ok(true));
    assert_eq!(scope(true, false), Err((50, EVERYONE_REFUSED)));
}

#[test]
fn retry_keys_are_read_as_sent_without_blanks_or_repeats() {
    let keys = keys_of(vec![
        " acq:soulseek:a ".into(),
        String::new(),
        "imp:k1".into(),
        "acq:soulseek:a".into(),
    ]);
    assert_eq!(keys, vec!["acq:soulseek:a".to_string(), "imp:k1".to_string()]);
    assert!(flag(Some("TRUE")));
    assert!(!flag(Some("1")));
    assert!(!flag(None));
}

#[tokio::test]
async fn wanted_answers_a_signed_in_person_in_navidrome_mode() {
    let (state, app, _navidrome) = navidrome_app().await;
    assert!(
        !crate::services::manage::wanted_live::octo_mode(&state),
        "the test runs in Navidrome mode"
    );
    let mine = ask(&app, "sam", "good", "getWanted", "").await;
    assert_eq!(mine["status"], "ok", "{mine}");
    assert_eq!(mine["wanted"]["everyone"], false);
    assert_eq!(mine["wanted"]["isAdmin"], false);
    let removed = ask(
        &app,
        "sam",
        "good",
        "cancelRequest",
        "&rgMbid=33333333-3333-3333-3333-333333333333",
    )
    .await;
    assert_eq!(
        removed["status"], "ok",
        "a change answers the fresh list: {removed}"
    );
    assert!(removed["wanted"]["releases"].is_array());
    let all = ask(&app, "admin", "good", "getWanted", "&everyone=true").await;
    assert_eq!(
        (
            all["wanted"]["everyone"].clone(),
            all["wanted"]["isAdmin"].clone()
        ),
        (json!(true), json!(true))
    );
}

#[tokio::test]
async fn a_bad_sign_in_gets_40_and_a_member_gets_50_for_everyone_or_someone_elses_retry() {
    let (_state, app, _navidrome) = navidrome_app().await;
    assert_eq!(code_of(&ask(&app, "sam", "bad", "getWanted", "").await), 40);
    assert_eq!(
        code_of(&ask(&app, "sam", "good", "getWanted", "&everyone=true").await),
        50
    );
    let rel = "&key=rel:33333333-3333-3333-3333-333333333333";
    let others = ask(&app, "sam", "good", "retryWanted", &format!("{rel}&user=alex")).await;
    assert_eq!(code_of(&others), 50);
    assert_eq!(others["error"]["message"], OTHERS_REFUSED);
    let gone = ask(&app, "sam", "good", "retryWanted", rel).await;
    assert_eq!(code_of(&gone), 70, "Retry on nothing says it changed");
}

#[tokio::test]
async fn move_wanted_refuses_a_non_admin_with_50() {
    let (_state, app, _navidrome) = navidrome_app().await;
    let uri = format!(
        "/rest/moveWanted?{}&from=oldsam&to=sam",
        auth("sam", "good", "octo-web")
    );
    let refused = send(&app, Method::POST, &uri, &[], Body::empty())
        .await
        .envelope();
    assert_eq!(code_of(&refused), 50);
    assert_eq!(refused["error"]["message"], MOVE_REFUSED);
}

#[tokio::test]
async fn with_two_folders_the_worker_never_marks_here() {
    let (state, _app, navidrome) = navidrome_with(2).await;
    sign_in_scan_account(&state);
    assert!(state.own_library.live_store().is_none(), "no follower database");
    let world = LiveWorld::new(&state);
    let answer = world.album_here("sam", RG, "Beyonce", "Renaissance", 2020).await;
    assert_eq!(
        answer,
        HereAnswer::AskAsPerson,
        "the scan account sees every folder, sam may not"
    );
    assert_eq!(
        world.album_here("alex", RG, "Beyonce", "Renaissance", 2020).await,
        HereAnswer::AskAsPerson
    );
    assert!(
        search_users(&navidrome).await.is_empty(),
        "the scan account's search is never asked"
    );
    let folder_asks = |paths: Vec<String>| {
        paths
            .iter()
            .filter(|p| p.ends_with("/rest/getMusicFolders"))
            .count()
    };
    assert_eq!(
        folder_asks(received_paths(&navidrome).await),
        1,
        "the folders are read once a minute"
    );
    LiveWorld::new(&state)
        .album_here("sam", RG, "Beyonce", "Renaissance", 2020)
        .await;
    assert_eq!(
        folder_asks(received_paths(&navidrome).await),
        1,
        "kept for every Wanted and album heart"
    );
    let a_minute_ago = std::time::Instant::now()
        .checked_sub(FOLDERS_KEPT)
        .expect("a minute ago");
    *state.wanted_wake.folders.lock() = Some((a_minute_ago, 2));
    world.album_here("sam", RG, "Beyonce", "Renaissance", 2020).await;
    assert_eq!(
        folder_asks(received_paths(&navidrome).await),
        2,
        "and read again once a minute is up"
    );
}

#[tokio::test]
async fn with_one_folder_the_worker_marks_here_as_before() {
    let (state, _app, navidrome) = navidrome_with(1).await;
    sign_in_scan_account(&state);
    let answer = LiveWorld::new(&state)
        .album_here("sam", RG, "Beyonce", "Renaissance", 2020)
        .await;
    assert_eq!(answer, HereAnswer::Here);
    assert_eq!(search_users(&navidrome).await, vec!["scan".to_string()]);
}

#[tokio::test]
async fn a_persons_own_request_with_two_folders_settles_here_at_once() {
    let (state, app, navidrome) = navidrome_with(2).await;
    sign_in_scan_account(&state);
    let store = wanted_for(&state).world().store().await.expect("userdata opens");
    store
        .write(|tx| Ok(rows::put_source(tx, &renaissance(), true)?))
        .await
        .expect("writes");
    let asked = ask(&app, "sam", "good", "requestRelease", &format!("&rgMbid={RG}")).await;
    assert_eq!(asked["status"], "ok", "{asked}");
    let row = row_of(&state, "sam").await;
    assert_eq!(
        row.state,
        WantedState::Here,
        "found with sam's own sign-in, nothing downloads"
    );
    assert!(row.ask_person_utc.is_none());
    assert_eq!(
        search_users(&navidrome).await,
        vec!["sam".to_string()],
        "one search, as sam"
    );
}

#[tokio::test]
async fn while_songs_found_online_are_not_saved_wanted_refuses_what_would_only_wait() {
    use crate::services::outside_music::{OUTSIDE_OFF, STREAM_ONLY_SAVES, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let (state, app, _navidrome) = navidrome_with(2).await;
    sign_in_scan_account(&state);
    let store = wanted_for(&state).world().store().await.expect("userdata opens");
    store
        .write(|tx| Ok(rows::put_source(tx, &renaissance(), true)?))
        .await
        .expect("writes");
    for (mode, words) in [
        (OutsideMusic::Off, OUTSIDE_OFF),
        (OutsideMusic::StreamOnly, STREAM_ONLY_SAVES),
    ] {
        set_outside_music(&state.settings, mode);
        for (action, extra) in [
            ("requestRelease", format!("&rgMbid={RG}")),
            (
                "watchArtist",
                "&mbid=22222222-2222-2222-2222-222222222222&autoGet=true".to_string(),
            ),
            ("retryWanted", format!("&key=rel:{RG}")),
        ] {
            let refused = ask(&app, "sam", "good", action, &extra).await;
            assert_eq!(code_of(&refused), 50, "{action} {mode:?}: {refused}");
            assert_eq!(refused["error"]["message"], words, "{action} {mode:?}");
        }
        assert!(
            sams_request(&state).await.is_none(),
            "nothing was asked for under {mode:?}"
        );
    }

    set_outside_music(&state.settings, OutsideMusic::StreamAndSave);
    let asked = ask(&app, "sam", "good", "requestRelease", &format!("&rgMbid={RG}")).await;
    assert_eq!(asked["status"], "ok", "{asked}");
    assert!(
        sams_request(&state).await.is_some(),
        "the same call asks while songs are saved"
    );
}

async fn sams_request(state: &AppState) -> Option<rows::Request> {
    wanted_for(state)
        .world()
        .store()
        .await
        .expect("userdata opens")
        .read(|conn| rows::request(conn, "sam", RG))
        .await
        .expect("reads")
}

/// The held request, flagged by the worker: no scan account, so only sam's sign-in can say.
async fn held_for_sam(state: &AppState) {
    assert!(
        state.navidrome_identity.get_scan_auth().is_none(),
        "no scan account"
    );
    waiting_request(state, "sam").await;
    wanted_for(state)
        .advance(&row_of(state, "sam").await)
        .await
        .expect("moves on");
    let held = row_of(state, "sam").await;
    assert_eq!(
        held.state,
        WantedState::Waiting,
        "nothing is left getting or marked here by the worker"
    );
    assert!(held.ask_person_utc.is_some(), "left to sam's next call");
}

#[tokio::test]
async fn any_signed_in_call_settles_the_persons_held_requests_in_the_background() {
    let (state, app, navidrome) = navidrome_with(2).await;
    held_for_sam(&state).await;
    let pinged = ask(&app, "sam", "good", "ping", "").await;
    assert_eq!(
        pinged["status"], "ok",
        "the call itself answers as usual: {pinged}"
    );
    let row = row_once(&state, "sam", WantedState::Here).await;
    assert!(row.ask_person_utc.is_none());
    let stored = format!("{row:?}");
    assert!(
        !stored.contains("good") && !stored.contains("salt"),
        "the sign-in is never written: {stored}"
    );
    assert_eq!(
        search_users(&navidrome).await,
        vec!["sam".to_string()],
        "asked once, as sam"
    );
    ask(&app, "sam", "good", "ping", "").await;
    assert_eq!(search_users(&navidrome).await.len(), 1, "nothing left to ask");
}

#[tokio::test]
async fn a_settle_passes_on_only_the_calls_sign_in() {
    let (state, app, navidrome) = navidrome_with(2).await;
    held_for_sam(&state).await;
    let pinged = ask(&app, "sam", "good", "ping", "&musicFolderId=2&id=al-9").await;
    assert_eq!(pinged["status"], "ok", "{pinged}");
    row_once(&state, "sam", WantedState::Here).await;
    let allowed = [
        "u",
        "t",
        "s",
        "v",
        "c",
        "f",
        "query",
        "songCount",
        "artistCount",
        "albumCount",
    ];
    let searches: Vec<Vec<String>> = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().ends_with("/rest/search3"))
        .map(|r| {
            let mut extra: Vec<String> = query_of(r)
                .into_keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .collect();
            extra.sort();
            extra
        })
        .collect();
    assert_eq!(
        searches,
        vec![Vec::<String>::new()],
        "one search as sam, carrying the sign-in and the search, nothing else of the call"
    );
}

#[tokio::test]
async fn another_persons_call_leaves_the_request_alone() {
    let (state, app, navidrome) = navidrome_with(2).await;
    held_for_sam(&state).await;
    let theirs = ask(&app, "alex", "good", "getWanted", "").await;
    assert_eq!(theirs["status"], "ok", "{theirs}");
    let all = ask(&app, "admin", "good", "getWanted", "&everyone=true").await;
    assert_eq!(all["status"], "ok", "{all}");
    // Neither caller has held questions, so no settle is started: the check is synchronous.
    assert!(
        search_users(&navidrome).await.is_empty(),
        "alex's and the admin's calls ask nothing"
    );
    let row = row_of(&state, "sam").await;
    assert_eq!(
        (row.state, row.ask_person_utc.is_some()),
        (WantedState::Waiting, true)
    );
    let pinged = ask(&app, "sam", "good", "ping", "").await;
    assert_eq!(pinged["status"], "ok", "{pinged}");
    let settled = row_once(&state, "sam", WantedState::Here).await;
    assert!(
        settled.ask_person_utc.is_none(),
        "sam's own call still has its turn"
    );
    assert_eq!(
        search_users(&navidrome).await,
        vec!["sam".to_string()],
        "asked once, as sam"
    );
}

#[tokio::test]
async fn a_call_without_a_secret_spends_no_turn() {
    let (state, app, navidrome) = navidrome_with(2).await;
    held_for_sam(&state).await;
    get(&app, "/rest/ping?u=sam&v=1.16.1&c=forged&f=json").await;
    let pinged = ask(&app, "sam", "good", "ping", "").await;
    assert_eq!(pinged["status"], "ok", "{pinged}");
    let row = row_once(&state, "sam", WantedState::Here).await;
    assert!(row.ask_person_utc.is_none(), "sam's next real call settles");
    let searches: Vec<(String, Option<String>)> = navidrome
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().ends_with("/rest/search3"))
        .map(|r| {
            let query = query_of(r);
            (
                query.get("u").cloned().unwrap_or_default(),
                query.get("t").cloned(),
            )
        })
        .collect();
    assert_eq!(
        searches,
        vec![("sam".to_string(), Some("good".to_string()))],
        "a bare user name asks nothing; sam's real call asks once, with sam's token"
    );
}

#[tokio::test]
async fn a_refused_sign_in_gives_the_settle_turn_back() {
    let (state, app, navidrome) = navidrome_with(2).await;
    held_for_sam(&state).await;
    ask(&app, "sam", "bad", "ping", "").await;
    // The background settle relays the refused sign-in once and gives the turn back: waits on that
    // work (a turn taken here is due only once it is back), at most 5 s.
    let mut due = false;
    for _ in 0..500 {
        let now = chrono::Utc::now().timestamp_millis();
        if !search_users(&navidrome).await.is_empty()
            && state.wanted_wake.person_asks.take_due("sam", now).is_some()
        {
            due = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(due, "sam's next real call still settles");
    assert_eq!(
        search_users(&navidrome).await,
        vec!["sam".to_string()],
        "asked once, as sam"
    );
    let row = row_of(&state, "sam").await;
    assert_eq!(
        (row.state, row.ask_person_utc),
        (WantedState::Waiting, Some(0)),
        "nothing noted"
    );
}
