//! A held download on the dashboard: the In progress rows say when someone may keep one anyway
//! (with an album's count of held tracks, for "Keep these anyway"), from the holds, never the
//! row's own flag; the holder menu reads who; and the admin keeps for the person they pick, the
//! same action as the apps' keepAcquisitionAnyway with `user`. Every one of these needs a
//! Navidrome admin's own sign-in.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use chrono::Utc;
use octo_core::fingerprint::heart_gate::{
    AcquisitionOrigin, HeardRecord, HeardRecording, HeardSource, HeartGate, WaitingFor,
};
use octo_core::settings::{AppSettings, SoulseekSettings, SubsonicSettings};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use super::downloads::NOTHING_TO_PUT_BACK;
use super::test_app::{Reply, app, send};
use crate::app::{AppState, TestServices};
use crate::controllers::subsonic::downloads::{NAME_THE_PERSON, NOTHING_WAITING};
use crate::http::pipeline::App;
use crate::services::common::album_gates::tracks_wait_line;
use crate::services::common::soulseek_hold_store::HeldAlbumTrack;
use crate::services::common::{HeldAcquisition, HeldKind, Holder};
use crate::services::lidarr::{CANNOT_SEE, ILidarrHeartAcquisitionService, UnsettledFollow};
use crate::services::test_support::refused_address;

/// Lidarr's hearts as far as Put Lidarr back goes: the follows Octo cannot settle wait for the
/// admin to put Lidarr back.
#[derive(Default)]
struct Waits {
    unsettled: Mutex<Vec<UnsettledFollow>>,
    put_back: Mutex<Vec<String>>,
}

#[async_trait]
impl ILidarrHeartAcquisitionService for Waits {
    async fn try_acquire_track(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: Option<&str>,
        _: AcquisitionOrigin,
        _: &[HeartGate],
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn try_acquire_album(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: Option<&str>,
        _: AcquisitionOrigin,
        _: &[HeartGate],
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    fn unsettled_follows(&self) -> Vec<UnsettledFollow> {
        self.unsettled.lock().clone()
    }

    fn put_lidarr_back(&self, follow: &str) -> bool {
        let mut unsettled = self.unsettled.lock();
        let before = unsettled.len();
        unsettled.retain(|known| known.follow != follow);
        if unsettled.len() == before {
            return false;
        }
        self.put_back.lock().push(follow.to_string());
        true
    }
}

struct Dashboard {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    waits: Arc<Waits>,
    files: tempfile::TempDir,
}

impl Dashboard {
    fn new() -> Dashboard {
        let files = tempfile::tempdir().expect("a temp dir");
        let closed = format!("http://{}", refused_address());
        let mut settings = AppSettings {
            subsonic: SubsonicSettings {
                url: Some(closed.clone()),
                auto_detect_download_path: false,
                record_requested_by: false,
                ..Default::default()
            },
            soulseek: SoulseekSettings {
                base_url: Some(closed.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        // The status page's probes refuse at once.
        settings.radio_sources.sonic_url = closed.clone();
        let mut state = AppState::for_tests_with(
            settings,
            TestServices {
                sign_in: Some("required".into()),
                config_dir: Some(files.path().to_path_buf()),
                raw_settings: vec![
                    ("Soulseek:BaseUrl".into(), closed.clone()),
                    ("YouTube:ShimUrl".into(), closed),
                ],
                ..Default::default()
            },
        );
        let waits = Arc::new(Waits::default());
        state
            .services_mut()
            .expect("nothing else holds a fresh test state")
            .lidarr_hearts = waits.clone();
        Dashboard {
            app: app((*state).clone()),
            state,
            waits,
            files,
        }
    }

    fn token(&self, who: &str) -> String {
        match who {
            "recovery" => self.state.browse_sessions.create_recovery(),
            user => self.state.browse_sessions.create(user),
        }
    }

    async fn get(&self, who: &str, path: &str) -> Reply {
        let token = self.token(who);
        send(
            &self.app,
            Method::GET,
            path,
            &[("X-Octo-Browse-Token", &token)],
            None,
        )
        .await
    }

    async fn post(&self, who: Option<&str>, path: &str, body: &Value) -> Reply {
        let token = who.map(|who| self.token(who));
        let mut headers = vec![("X-Octo-Admin", "1")];
        if let Some(token) = token.as_deref() {
            headers.push(("X-Octo-Browse-Token", token));
        }
        send(&self.app, Method::POST, path, &headers, Some(&body.to_string())).await
    }

    /// The In progress rows the dashboard reads, by key.
    async fn rows(&self) -> Map<String, Value> {
        self.get("admin", "/api/admin/acquisitions").await.json()["acquisitions"]
            .as_array()
            .expect("the rows")
            .iter()
            .map(|row| (row["key"].as_str().expect("a key").to_string(), row.clone()))
            .collect()
    }

    async fn holders(&self, key: &str) -> Value {
        self.get("admin", &format!("/api/admin/acquisitions/holders?key={key}"))
            .await
            .json()
    }

    /// Show who asked, switched as the settings page saves it.
    fn show_who_asked(&self, on: bool) {
        let mut settings = (*self.state.settings.current()).clone();
        settings.subsonic.record_requested_by = on;
        self.state.settings.set(settings);
    }
}

/// The labels a holder menu shows, in order.
fn labels(menu: &Value) -> Vec<String> {
    menu.as_array()
        .expect("a menu")
        .iter()
        .map(|person| person["label"].as_str().expect("a label").to_string())
        .collect()
}

/// The token of the `index`th person of a holder menu.
fn token_of(menu: &Value, index: usize) -> String {
    menu[index]["token"].as_str().expect("a token").to_string()
}

impl Dashboard {
    /// The song "help" held while AcoustID is off for alice and bob, who each heard a video of it.
    fn hold_song(&self) -> HeldAcquisition {
        let heard = |video: &str| HeardRecord {
            heard_at: Utc::now(),
            source: HeardSource::Video {
                id: video.into(),
                size: Some(1000),
                content_type: "audio/mp4".into(),
                itag: Some(140),
            },
            sample_id: None,
            seconds: None,
            server_made: false,
        };
        let record = self.state.soulseek_holds.hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: "help".into(),
            requested_by: Some("alice".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(WaitingFor::AcoustIdOff),
            holders: ["alice", "bob"]
                .iter()
                .map(|user| Holder {
                    user: (*user).into(),
                    heard: Some(heard(&format!("{}VIDEO01", user.to_uppercase()))),
                    ..Default::default()
                })
                .collect(),
            line: Some("AcoustID is off, so Octo cannot check what played".into()),
            ..Default::default()
        });
        self.state.heart_acquisition_coordinator.hold_row_for(&record);
        record
    }

    /// The held track `id` of alice's hearted album "help-album", its row and its album's held.
    fn hold_track(&self, id: &str, held: usize) -> HeldAcquisition {
        let file: PathBuf = self.files.path().join(format!("{id}.flac"));
        std::fs::write(&file, b"a held track").expect("written");
        let record = self.state.soulseek_holds.hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: id.into(),
            requested_by: Some("alice".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::AlbumHeart),
            waiting_for: Some(WaitingFor::NotYetProven),
            holders: vec![Holder {
                user: "alice".into(),
                ..Default::default()
            }],
            held_files: vec![file.to_string_lossy().to_string()],
            album_track: Some(HeldAlbumTrack {
                album_key: "soulseek:help-album".into(),
                song_ids: vec![id.into()],
                artist: "The Beatles".into(),
                title: id.into(),
                duration_seconds: Some(139),
                r: HeardRecording::default(),
            }),
            line: Some(tracks_wait_line(held)),
            ..Default::default()
        });
        self.state.heart_acquisition_coordinator.hold_row_for(&record);
        record
    }
}

/// The holder menu and Keep anyway refuse no sign-in and the recovery code: they name people and
/// land files in the library.
#[tokio::test]
async fn the_holder_menu_and_keep_anyway_need_a_navidrome_admins_own_sign_in() {
    let dash = Dashboard::new();
    let holders = "/api/admin/acquisitions/holders?key=soulseek:help";
    assert_eq!(
        send(&dash.app, Method::GET, holders, &[], None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        dash.get("recovery", holders).await.status,
        StatusCode::UNAUTHORIZED
    );
    for who in [None, Some("recovery")] {
        let body = json!({ "key": "soulseek:help", "user": "alice" });
        assert_eq!(
            dash.post(who, "/api/admin/acquisitions/keep", &body).await.status,
            StatusCode::UNAUTHORIZED,
            "as {who:?}"
        );
    }
    // Nothing on the dashboard stops a wait for Lidarr: that call is gone.
    let body = json!({ "key": "soulseek:help", "user": "alice" });
    assert_eq!(
        dash.post(Some("admin"), "/api/admin/acquisitions/stop-waiting", &body)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

/// The rows say Keep anyway from the holds: a song held while AcoustID is off, and a hearted
/// album holding two tracks with its count, so its button reads "Keep these anyway"; a row with
/// nothing to keep says nothing. The menu lists who may keep each, and keeping for one person
/// saves their keep with the holds before a plain ok, the other holder still waiting.
#[tokio::test]
async fn the_rows_say_who_may_keep_and_the_dashboard_keeps_for_the_person_it_names() {
    let dash = Dashboard::new();
    let song = dash.hold_song();
    let night = dash.hold_track("night", 2);
    dash.hold_track("day", 2);
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "angel",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Angel"),
        None,
    );

    let rows = dash.rows().await;
    assert_eq!(rows["soulseek:help"]["keepAnyway"], true);
    assert!(rows["soulseek:help"].get("heldTracks").is_none(), "a song row");
    assert_eq!(rows["soulseek:help-album"]["keepAnyway"], true);
    assert_eq!(rows["soulseek:help-album"]["heldTracks"], 2);
    assert!(
        rows["soulseek:angel"].get("keepAnyway").is_none(),
        "nothing of it is held"
    );
    assert!(
        rows.values()
            .all(|row| row.get("keepers").is_none() && row.get("requestedBy").is_none()),
        "the list names nobody while Show who asked is off"
    );
    assert!(
        rows.values().all(|row| row.get("stopWaiting").is_none()),
        "no row offers to stop waiting for Lidarr"
    );

    // Show who asked is off: the menu names nobody, each person a numbered listener with a token.
    let menu = dash.holders("soulseek:help").await;
    assert_eq!(menu["key"], "soulseek:help");
    assert_eq!(labels(&menu["keepers"]), ["Listener 1", "Listener 2"]);
    assert!(menu.get("stopWaiters").is_none(), "keepers is the one menu");
    let text = menu.to_string();
    assert!(!text.contains("alice") && !text.contains("bob"), "{text}");
    assert_ne!(token_of(&menu["keepers"], 0), token_of(&menu["keepers"], 1));
    assert_eq!(
        labels(&dash.holders("soulseek:help-album").await["keepers"]),
        ["Listener 1"]
    );

    let board = &dash;
    let keep = |body: Value| async move {
        board
            .post(Some("admin"), "/api/admin/acquisitions/keep", &body)
            .await
    };
    let unnamed = keep(json!({ "key": "soulseek:help" })).await;
    assert_eq!(unnamed.status, StatusCode::BAD_REQUEST);
    assert_eq!(unnamed.json()["error"], NAME_THE_PERSON);
    let stranger = keep(json!({ "key": "soulseek:help", "user": "carol" })).await;
    assert_eq!(stranger.status, StatusCode::CONFLICT);
    assert_eq!(stranger.json()["error"], NOTHING_WAITING);
    // A token is good for its own row only.
    let elsewhere =
        keep(json!({ "key": "soulseek:help-album", "token": token_of(&menu["keepers"], 1) })).await;
    assert_eq!(elsewhere.status, StatusCode::CONFLICT);
    assert_eq!(elsewhere.json()["error"], NOTHING_WAITING);

    let kept = keep(json!({ "key": "soulseek:help", "token": token_of(&menu["keepers"], 1) })).await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.text());
    assert_eq!(kept.json(), json!({ "status": "ok" }));
    let saved = dash
        .state
        .soulseek_holds
        .get(&song.key())
        .expect("held while it is carried out");
    assert_eq!(saved.keep_requested, ["bob"], "saved before the answer");
    assert_eq!(
        labels(&dash.holders("soulseek:help").await["keepers"]),
        ["Listener 1"]
    );
    let again = keep(json!({ "key": "soulseek:help", "user": " bob " })).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "bob asked already");

    // With Show who asked on, the menu names each person.
    dash.show_who_asked(true);
    assert_eq!(labels(&dash.holders("soulseek:help").await["keepers"]), ["alice"]);

    // A held track's download log offers what its holds offer now.
    let log_row = || async {
        dash.get("admin", "/api/admin/downloads/log?key=soulseek:night")
            .await
            .json()["row"]
            .clone()
    };
    assert_eq!(log_row().await["keepAnyway"], true);

    let album = keep(json!({ "key": "soulseek:help-album", "user": "alice" })).await;
    assert_eq!(album.status, StatusCode::OK, "{}", album.text());
    assert!(
        log_row().await.get("keepAnyway").is_none(),
        "the keep is asked, so the log's row offers it no more"
    );
    assert_eq!(
        dash.state
            .soulseek_holds
            .get(&night.key())
            .expect("held")
            .keep_requested,
        ["alice"]
    );
    assert!(
        dash.rows().await["soulseek:help-album"]
            .get("keepAnyway")
            .is_none(),
        "the album's keep is asked, so its row offers it no more"
    );
}

/// A song whose kept copy plays from where it waits for Lidarr's download of its artist is done as
/// far as its own download goes, yet still waits: its row says `waitsAside` in the list and in its
/// log, so In progress keeps showing its line; once the copy no longer waits, the row says it no
/// more, and a row that never waited aside never says it.
#[tokio::test]
async fn a_row_whose_copy_waits_for_lidarr_says_it_waits_aside() {
    use crate::services::lidarr::HELD_FOR_LIDARR;

    let dash = Dashboard::new();
    let tracker = &dash.state.acquisition_tracker;
    tracker.begin(
        "soulseek",
        "angel",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Angel"),
        Some("Mezzanine"),
    );
    // Teardrop's own download is over; its kept copy waits for Lidarr.
    tracker.wait_aside("soulseek", "teardrop", &["alice".to_string()], HELD_FOR_LIDARR);

    let rows = dash.rows().await;
    assert_eq!(rows["soulseek:teardrop"]["state"], "done");
    assert_eq!(rows["soulseek:teardrop"]["waitsAside"], true);
    assert_eq!(rows["soulseek:teardrop"]["note"], HELD_FOR_LIDARR);
    assert!(
        rows["soulseek:angel"].get("waitsAside").is_none(),
        "written only when it waits"
    );
    let log_row = dash
        .get("admin", "/api/admin/downloads/log?key=soulseek:teardrop")
        .await
        .json()["row"]
        .clone();
    assert_eq!(log_row["waitsAside"], true);

    tracker.end_aside("soulseek", "teardrop", None);
    assert!(
        dash.rows().await["soulseek:teardrop"].get("waitsAside").is_none(),
        "the copy no longer waits"
    );
}

/// A follow Octo cannot settle is on Lidarr's card for the admin (never in the signed-out status),
/// with its line and the album "Put Lidarr back" names. Putting it back needs a Navidrome admin's
/// own sign-in and the follow named; a follow Octo can settle by itself is a conflict and nothing
/// changes; the one listed is put back, and the card lists it no more.
#[tokio::test]
async fn lidarrs_card_lists_a_follow_octo_cannot_settle_and_the_admin_puts_lidarr_back() {
    let dash = Dashboard::new();
    *dash.waits.unsettled.lock() = vec![UnsettledFollow {
        follow: "rg-mezzanine".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
    }];

    let status = dash.get("admin", "/api/admin/status").await.json();
    assert_eq!(
        status["services"]["lidarr"]["follows"],
        json!([{
            "follow": "rg-mezzanine",
            "artist": "Massive Attack",
            "album": "Mezzanine",
            "text": CANNOT_SEE,
        }])
    );
    let signed_out = send(&dash.app, Method::GET, "/api/admin/status", &[], None)
        .await
        .json();
    assert!(
        signed_out["services"]["lidarr"].get("follows").is_none(),
        "{signed_out}"
    );

    let path = "/api/admin/lidarr/put-back";
    let follow = json!({ "follow": "rg-mezzanine" });
    for who in [None, Some("recovery")] {
        assert_eq!(
            dash.post(who, path, &follow).await.status,
            StatusCode::UNAUTHORIZED,
            "as {who:?}"
        );
    }
    let unnamed = dash.post(Some("admin"), path, &json!({})).await;
    assert_eq!(unnamed.status, StatusCode::BAD_REQUEST);
    let settled = dash
        .post(Some("admin"), path, &json!({ "follow": "rg-protection" }))
        .await;
    assert_eq!(settled.status, StatusCode::CONFLICT);
    assert_eq!(settled.json()["error"], NOTHING_TO_PUT_BACK);
    assert!(dash.waits.put_back.lock().is_empty(), "nothing is put back");

    let done = dash
        .post(Some("admin"), path, &json!({ "follow": " rg-mezzanine " }))
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text());
    assert_eq!(done.json(), json!({ "status": "ok" }));
    assert_eq!(*dash.waits.put_back.lock(), ["rg-mezzanine"]);
    let status = dash.get("admin", "/api/admin/status").await.json();
    assert!(
        status["services"]["lidarr"].get("follows").is_none(),
        "the card lists it no more"
    );
    let again = dash.post(Some("admin"), path, &follow).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
}

/// A hold the clip check could not tell says a replay won't change that, on the In progress list and
/// in the row's log, only while every holder's note of the video they heard holds; else its own line.
#[tokio::test]
async fn the_dashboards_rows_say_a_replay_wont_change_a_final_check() {
    use crate::services::fingerprint::checked_videos::{CheckedAnswer, CheckedVideo, NoteKey};
    use crate::services::fingerprint::download_verification_service::{COULD_NOT_TELL, COULD_NOT_TELL_FINAL};
    use octo_core::fingerprint::heart_gate::ClipReading;

    let dash = Dashboard::new();
    let song = dash.hold_song();
    let record = dash
        .state
        .soulseek_holds
        .update(&song.key(), |record| record.line = Some(COULD_NOT_TELL.into()))
        .expect("held");
    dash.state.heart_acquisition_coordinator.hold_row_for(&record);
    let checked = dash
        .state
        .heart_acquisition_coordinator
        .checked_videos()
        .expect("the notes");
    let note = |user: &str| {
        checked.note(
            NoteKey::new("help", user, false),
            CheckedVideo {
                video: format!("{}VIDEO01", user.to_uppercase()),
                reading: ClipReading::Unclear,
                answer: CheckedAnswer::Answered,
                shim_channels: true,
                at: checked.now(),
            },
        );
    };
    let log_note = || async {
        dash.get("admin", "/api/admin/downloads/log?key=soulseek:help")
            .await
            .json()["row"]["note"]
            .clone()
    };

    note("alice");
    assert_eq!(
        dash.rows().await["soulseek:help"]["note"],
        COULD_NOT_TELL,
        "bob has no note"
    );
    assert_eq!(log_note().await, COULD_NOT_TELL);
    note("bob");
    assert_eq!(dash.rows().await["soulseek:help"]["note"], COULD_NOT_TELL_FINAL);
    assert_eq!(log_note().await, COULD_NOT_TELL_FINAL);
}

/// Fetched songs and In progress with Show who asked off: an entry saved while it was on serves no
/// names and says a name is hidden, one that finished while it was off says nothing is hidden, the
/// search Library health reads answers the same, and a row in progress names nobody. On, every
/// name is served.
#[tokio::test]
async fn fetched_songs_and_in_progress_hide_who_asked_while_show_who_asked_is_off() {
    use octo_core::models::download::DownloadHistoryEntry;

    let dash = Dashboard::new();
    let entry = |title: &str, at: &str, askers: Option<Vec<String>>| DownloadHistoryEntry {
        artist: "Massive Attack".into(),
        title: title.into(),
        path: format!("/music/{title}.flac"),
        format: "FLAC".into(),
        source: "Soulseek".into(),
        downloaded_at: at.into(),
        requested_by: askers,
        ..Default::default()
    };
    let history = &dash.state.download_history;
    history.record(entry(
        "Teardrop",
        "2026-11-01T10:00:00Z",
        Some(vec!["alice".into(), "bob".into()]),
    ));
    history.record(entry("Angel", "2026-11-01T11:00:00Z", None));
    // Blank names are nobody: never served and never "held back".
    history.record(entry("Blank", "2026-11-01T12:00:00Z", Some(vec!["  ".into()])));
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "angel",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Angel"),
        None,
    );
    let fetched = |body: Value| -> Map<String, Value> {
        body["downloads"]
            .as_array()
            .expect("the entries")
            .iter()
            .map(|e| (e["title"].as_str().expect("a title").to_string(), e.clone()))
            .collect()
    };

    for path in ["/api/admin/downloads", "/api/admin/downloads?q=massive"] {
        let rows = fetched(dash.get("admin", path).await.json());
        assert_eq!(rows["Teardrop"]["requestedBy"], Value::Null, "{path}");
        assert_eq!(rows["Teardrop"]["nameHidden"], true, "{path}");
        assert_eq!(rows["Angel"]["requestedBy"], Value::Null, "{path}");
        assert_eq!(rows["Angel"]["nameHidden"], false, "{path}");
    }
    let rows = fetched(dash.get("admin", "/api/admin/downloads").await.json());
    assert_eq!(rows["Blank"]["requestedBy"], Value::Null);
    assert_eq!(rows["Blank"]["nameHidden"], false);
    assert!(dash.rows().await["soulseek:angel"].get("requestedBy").is_none());

    dash.show_who_asked(true);
    let rows = fetched(dash.get("admin", "/api/admin/downloads").await.json());
    assert_eq!(rows["Teardrop"]["requestedBy"], json!(["alice", "bob"]));
    assert_eq!(rows["Teardrop"]["nameHidden"], false);
    assert_eq!(rows["Blank"]["requestedBy"], Value::Null);
    assert_eq!(rows["Blank"]["nameHidden"], false);
    assert_eq!(
        dash.rows().await["soulseek:angel"]["requestedBy"],
        json!(["alice"])
    );
}

/// Better quality with Show who asked off: a job's asker is served as an empty string, and an
/// allowlist skip that names them (a job they queued, skipped while it was on) is served in the
/// hidden asker's words. On, both name them.
#[tokio::test]
async fn better_quality_hides_who_asked_and_their_allowlist_skip_while_show_who_asked_is_off() {
    use crate::services::library::UpgradeAsk;

    let dash = Dashboard::new();
    dash.state.upgrade_queue.add(
        vec![UpgradeAsk {
            navidrome_id: "nd-1".into(),
            title: Some("Teardrop".into()),
            ..Default::default()
        }],
        "alice",
        "app",
        None,
    );
    dash.state.upgrade_queue.update("nd-1", |job| {
        job.detail = Some("alice is not on the allowlist.".to_string());
    });
    let job = || async { dash.get("admin", "/api/admin/upgrades").await.json()["jobs"][0].clone() };

    let off = job().await;
    assert_eq!(off["requestedBy"], "");
    assert_eq!(off["detail"], "The person who asked is not on the allowlist.");

    dash.show_who_asked(true);
    let on = job().await;
    assert_eq!(on["requestedBy"], "alice");
    assert_eq!(on["detail"], "alice is not on the allowlist.");
}

/// The Questions page's rows, by title.
fn questions_by_title(body: Value) -> Map<String, Value> {
    body["entries"]
        .as_array()
        .expect("the questions")
        .iter()
        .map(|e| (e["title"].as_str().expect("a title").to_string(), e.clone()))
        .collect()
}

/// A question row's served name and whether it says the name is held back.
fn who_asked(rows: &Map<String, Value>, title: &str) -> (Value, Value) {
    (rows[title]["username"].clone(), rows[title]["nameHidden"].clone())
}

/// A song named `title`, and a verdict Review asks about.
fn asked_about(
    title: &str,
) -> (
    octo_core::models::domain::Song,
    octo_core::fingerprint::VerificationResult,
) {
    (
        octo_core::models::domain::Song {
            artist: "Massive Attack".into(),
            title: title.into(),
            ..Default::default()
        },
        octo_core::fingerprint::VerificationResult {
            reason: octo_core::fingerprint::InconclusiveReason::NoEntry,
            ..Default::default()
        },
    )
}

/// Questions with Show who asked off: a download's question saved with no mark (as every question
/// before marks were kept) serves no name and says it is hidden, while a library check's keeper
/// keeps their name. On, both are named.
#[tokio::test]
async fn questions_hide_who_asked_for_a_download_while_show_who_asked_is_off() {
    let dash = Dashboard::new();
    let notices = dash.state.notice_queue.as_ref();
    let (unmarked, unsure) = asked_about("Unmarked");
    assert!(notices.add_review("carol", "/music/unmarked.flac", &unmarked, &unsure));
    let (kept, _) = asked_about("Kept");
    assert!(notices.add_library_question("dave", "/music/kept.flac", &kept, "It sounds like another song"));

    let rows = questions_by_title(dash.get("admin", "/api/admin/notices").await.json());
    assert_eq!(who_asked(&rows, "Unmarked"), (json!(""), json!(true)));
    assert_eq!(who_asked(&rows, "Kept"), (json!("dave"), json!(false)));

    dash.show_who_asked(true);
    let rows = questions_by_title(dash.get("admin", "/api/admin/notices").await.json());
    assert_eq!(who_asked(&rows, "Unmarked"), (json!("carol"), json!(false)));
    assert_eq!(who_asked(&rows, "Kept"), (json!("dave"), json!(false)));
}

/// Questions with Show who asked off, by mark: one sent to the person who asked for the download
/// is hidden, one sent to the allowlist because nobody on it asked keeps its person. On, both
/// are named.
#[tokio::test]
async fn a_question_sent_to_the_asker_hides_them_and_one_sent_to_the_allowlist_keeps_its_person() {
    use crate::services::common::ReviewQueue;

    let dash = Dashboard::new();
    let notices = dash.state.notice_queue.as_ref();
    let (asked, unsure) = asked_about("Asked");
    assert!(ReviewQueue::add_review(
        notices,
        "alice",
        "/music/asked.flac",
        &asked,
        &unsure,
        true
    ));
    let (allowlist, _) = asked_about("Allowlist");
    assert!(ReviewQueue::add_review(
        notices,
        "bob",
        "/music/allowlist.flac",
        &allowlist,
        &unsure,
        false
    ));

    let rows = questions_by_title(dash.get("admin", "/api/admin/notices").await.json());
    assert_eq!(who_asked(&rows, "Asked"), (json!(""), json!(true)));
    assert_eq!(who_asked(&rows, "Allowlist"), (json!("bob"), json!(false)));

    dash.show_who_asked(true);
    let rows = questions_by_title(dash.get("admin", "/api/admin/notices").await.json());
    assert_eq!(who_asked(&rows, "Asked"), (json!("alice"), json!(false)));
    assert_eq!(who_asked(&rows, "Allowlist"), (json!("bob"), json!(false)));
}

/// The In progress rows say `removable` from the take-back's own read; the holder menu lists who a
/// Remove can act for; the admin removes for the person it picks, the same take-back an un-heart
/// runs: that person leaves the hold and the row, the other holder stays.
#[tokio::test]
async fn the_dashboard_lists_who_may_remove_a_row_and_removes_for_the_person_it_names() {
    let dash = Dashboard::new();
    let song = dash.hold_song();
    dash.hold_track("night", 2);
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "angel",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Angel"),
        None,
    );

    let rows = dash.rows().await;
    assert_eq!(rows["soulseek:help"]["removable"], true);
    assert_eq!(rows["soulseek:help-album"]["removable"], true);
    assert!(
        rows["soulseek:angel"].get("removable").is_none(),
        "no heart is on it"
    );
    assert!(
        rows["soulseek:night"].get("removable").is_none(),
        "a track's own row"
    );

    let menu = dash.holders("soulseek:help").await;
    assert_eq!(labels(&menu["removers"]), ["Listener 1", "Listener 2"]);
    assert_eq!(
        labels(&menu["keepers"]),
        ["Listener 1", "Listener 2"],
        "Keep anyway's menu is unchanged"
    );
    let text = menu.to_string();
    assert!(!text.contains("alice") && !text.contains("bob"), "{text}");
    assert!(
        dash.holders("soulseek:angel").await["removers"]
            .as_array()
            .expect("a menu")
            .is_empty()
    );

    let board = &dash;
    let remove = |body: Value| async move {
        board
            .post(Some("admin"), "/api/admin/acquisitions/remove", &body)
            .await
    };
    let unnamed = remove(json!({ "key": "soulseek:help" })).await;
    assert_eq!(unnamed.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        unnamed.json()["error"],
        "Name the person whose download to remove"
    );
    let stranger = remove(json!({ "key": "soulseek:help", "user": "carol" })).await;
    assert_eq!(stranger.status, StatusCode::CONFLICT);
    assert_eq!(stranger.json()["error"], "Nothing to remove");
    // A token is good for its own row only.
    let elsewhere =
        remove(json!({ "key": "soulseek:help-album", "token": token_of(&menu["removers"], 0) })).await;
    assert_eq!(elsewhere.status, StatusCode::CONFLICT);

    let removed = remove(json!({ "key": "soulseek:help", "token": token_of(&menu["removers"], 0) })).await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.text());
    assert_eq!(removed.json(), json!({ "status": "ok" }));
    let kept = dash
        .state
        .soulseek_holds
        .get(&song.key())
        .expect("bob still holds it");
    assert_eq!(
        kept.holders
            .iter()
            .map(|holder| holder.user.as_str())
            .collect::<Vec<_>>(),
        ["bob"]
    );
    assert_eq!(
        labels(&dash.holders("soulseek:help").await["removers"]),
        ["Listener 1"]
    );
    assert_eq!(
        dash.state
            .acquisition_tracker
            .for_user("alice")
            .iter()
            .filter(|row| row.key == "soulseek:help")
            .count(),
        0
    );
    assert_eq!(
        dash.state
            .acquisition_tracker
            .for_user("bob")
            .iter()
            .filter(|row| row.key == "soulseek:help")
            .count(),
        1
    );

    // With Show who asked on, the menu names each person.
    dash.show_who_asked(true);
    assert_eq!(labels(&dash.holders("soulseek:help").await["removers"]), ["bob"]);
}

#[tokio::test]
async fn removing_from_the_dashboard_needs_a_navidrome_admins_own_sign_in() {
    let dash = Dashboard::new();
    dash.hold_song();
    for who in [None, Some("recovery")] {
        let body = json!({ "key": "soulseek:help", "user": "alice" });
        assert_eq!(
            dash.post(who, "/api/admin/acquisitions/remove", &body)
                .await
                .status,
            StatusCode::UNAUTHORIZED,
            "as {who:?}"
        );
    }
    assert_eq!(
        dash.state.soulseek_holds.snapshot().len(),
        1,
        "nothing was taken back"
    );
}

#[tokio::test]
async fn cancelling_an_in_progress_download_clears_row_queue_holds_and_stars() {
    use octo_subsonic::SubsonicCredential;

    let dash = Dashboard::new();
    let _song = dash.hold_song();
    let pairs: [(String, String); 4] = [
        ("u".into(), "alice".into()),
        ("t".into(), "tok".into()),
        ("s".into(), "salt".into()),
        ("c".into(), "Symfonium".into()),
    ];
    let cred = SubsonicCredential::from(pairs.iter().map(|(k, v)| (k, v))).expect("a sign-in");
    dash.state
        .star_on_arrival
        .hold_starred_song("soulseek", "help", "ext-help", &cred, Some("alice"));
    let completion = dash.state.track_acquisition_queue.enqueue(
        "soulseek",
        "help",
        true,
        false,
        true,
        None,
        true,
        Some("alice"),
        false,
        None,
    );
    // Also seed a non-removable in-progress row (no hold / no heart run).
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "stuck-song",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Stuck"),
        None,
    );
    // And a failed row (already finished, must answer 409).
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "failed-song",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Failed"),
        None,
    );
    dash.state
        .acquisition_tracker
        .fail("soulseek", "failed-song", Some("No copy"));

    // Missing key -> 400.
    let missing = dash
        .post(Some("admin"), "/api/admin/acquisitions/cancel", &json!({}))
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);

    // Finished/failed row -> 409.
    let finished = dash
        .post(
            Some("admin"),
            "/api/admin/acquisitions/cancel",
            &json!({ "key": "soulseek:failed-song" }),
        )
        .await;
    assert_eq!(finished.status, StatusCode::CONFLICT);
    assert_eq!(
        finished.json()["error"],
        "This download is no longer in progress."
    );

    // Cancel held + queued + starred row -> 200 OK and everything cleaned up.
    let cancelled = dash
        .post(
            Some("admin"),
            "/api/admin/acquisitions/cancel",
            &json!({ "key": "soulseek:help" }),
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::OK, "{}", cancelled.text());
    assert_eq!(cancelled.json(), json!({ "status": "ok" }));
    assert!(dash.rows().await.get("soulseek:help").is_none());
    assert!(!dash.state.track_acquisition_queue.has_active("soulseek", "help"));
    assert_eq!(dash.state.star_on_arrival.held(), 0);
    assert!(dash.state.soulseek_holds.snapshot().is_empty());
    let err = completion
        .wait_unlocked(crate::services::gate::test_kit::leaked_unlocked())
        .await
        .expect_err("queued completion fails with QueueCancelled");
    assert!(
        err.downcast_ref::<crate::services::common::QueueCancelled>()
            .is_some(),
        "got {err:?}"
    );

    // Cancel a plain stuck row that had no removable hearts -> 200 OK and removed.
    let stuck = dash
        .post(
            Some("admin"),
            "/api/admin/acquisitions/cancel",
            &json!({ "key": "soulseek:stuck-song" }),
        )
        .await;
    assert_eq!(stuck.status, StatusCode::OK, "{}", stuck.text());
    assert!(dash.rows().await.get("soulseek:stuck-song").is_none());

    // Cancelling the same row a second time -> 409.
    let again = dash
        .post(
            Some("admin"),
            "/api/admin/acquisitions/cancel",
            &json!({ "key": "soulseek:stuck-song" }),
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cancelling_from_the_dashboard_needs_a_navidrome_admins_own_sign_in() {
    let dash = Dashboard::new();
    dash.state.acquisition_tracker.begin(
        "soulseek",
        "stuck-auth",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Auth"),
        None,
    );
    for who in [None, Some("recovery")] {
        let body = json!({ "key": "soulseek:stuck-auth" });
        assert_eq!(
            dash.post(who, "/api/admin/acquisitions/cancel", &body)
                .await
                .status,
            StatusCode::UNAUTHORIZED,
            "as {who:?}"
        );
    }
    assert!(
        dash.rows().await.get("soulseek:stuck-auth").is_some(),
        "unauthenticated or recovery calls never cancel downloads"
    );
}

#[tokio::test]
async fn cancelling_an_album_routed_held_song_releases_the_hold_and_staged_file() {
    let dash = Dashboard::new();
    let held_track = dash.hold_track("album-track-1", 1);
    let staged_file = PathBuf::from(&held_track.held_files[0]);
    assert!(staged_file.exists(), "staged file starts on disk");
    assert_eq!(dash.state.soulseek_holds.snapshot().len(), 1);

    let reply = dash
        .post(
            Some("admin"),
            "/api/admin/acquisitions/cancel",
            &json!({ "key": "soulseek:album-track-1" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(
        dash.state.soulseek_holds.snapshot().is_empty(),
        "cancelling a song row must release album-routed holds too"
    );
    assert!(
        !staged_file.exists(),
        "cancelling a song row must delete staged files for album-routed holds"
    );
    assert!(dash.rows().await.get("soulseek:album-track-1").is_none());
}
