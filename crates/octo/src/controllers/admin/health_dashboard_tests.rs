//! Library health from the dashboard on default settings (Library actions off, rehearsing, nobody
//! listed): the report offers every fix, the previews offer theirs, a version replace queues with
//! the dashboard's policy, and a retag and a removal run for real end to end, with sign-in on and
//! with it off.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use futures::FutureExt;
use indexmap::IndexMap;
use octo_core::settings::{AppSettings, LibraryAction, SubsonicSettings};
use octo_media::tags::TagFile;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::{AppState, TestServices};
use crate::controllers::admin::test_app::{Reply, app, send};
use crate::http::pipeline::App;
use crate::middleware::admin_sign_in_gate::SIGN_IN_FIRST;
use crate::services::health::library_health_service::RunProgress;
use crate::services::library::LibrarySnapshot;
use crate::services::library::library_action_test_support::slash_root;
use crate::services::library::library_identity_sweep::{CheckedSong, stamp_of};
use crate::services::library::library_snapshot::ReadPage;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;
use crate::services::library::version_check::{KeptCover, KeptVersion};
use crate::services::test_support::flac;

/// The longest any wait here may take before the test fails.
const PATIENCE: Duration = Duration::from_secs(30);

// ---- the report, the previews and the version replace -----------------------------------------

struct Setup {
    _dir: tempfile::TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    token: String,
}

/// One copy of "Digital Love", for a duplicate pair.
fn copy_row(id: &str, path: &str, suffix: &str) -> LibrarySongRow {
    LibrarySongRow {
        id: id.into(),
        path: path.into(),
        size: 1,
        suffix: suffix.into(),
        bit_rate: 900,
        title: "Digital Love".into(),
        artist: "Daft Punk".into(),
        duration: Some(301),
        album: Some("Discovery".into()),
        album_id: Some("al-1".into()),
        album_artist: Some("Daft Punk".into()),
        seconds: Some(301.0),
        year: Some(2001),
        genres: vec!["Electronic".into()],
        track: Some(3),
        library_id: Some(1),
        ..Default::default()
    }
}

/// Default settings over a library of one duplicate pair, and the version check's answer for a
/// real file: another version than its tags say, with a retag and a wrong cover.
fn setup() -> Setup {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(&root).expect("a music folder");
    let version_file = root.join("v1.flac");
    std::fs::write(&version_file, flac()).expect("written");

    let rows = [
        copy_row("d1", "Daft Punk/Discovery/d1.flac", "flac"),
        copy_row("d2", "Daft Punk/Discovery/d2.mp3", "mp3"),
    ];
    let read_page: ReadPage = Arc::new(move |start, count| {
        let page: Vec<LibrarySongRow> = rows
            .iter()
            .skip(start as usize)
            .take(count as usize)
            .cloned()
            .collect();
        let held = page.len();
        async move { Some((page, held)) }.boxed()
    });
    let snapshot = Arc::new(LibrarySnapshot::with(
        read_page,
        octo_core::common::Clock::system(),
    ));
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.path().join("config")),
            library_snapshot: Some(snapshot),
            raw_settings: vec![("Library:DownloadPath".into(), slash_root(&root))],
            ..Default::default()
        },
    );
    let path = version_file.to_string_lossy().into_owned();
    state.identity_sweep_store.update(|s| {
        let mut retag = IndexMap::new();
        retag.insert("title".to_string(), Some("One More Time (Live)".to_string()));
        s.songs.insert(
            "v1".into(),
            CheckedSong {
                stamp: stamp_of(&path).expect("a stamp"),
                path: path.clone(),
                artist: "Daft Punk".into(),
                title: "One More Time".into(),
                album: "Discovery".into(),
                version: Some(KeptVersion {
                    problem: "otherVersion".into(),
                    words: "This file is the live recording.".into(),
                    expected_seconds: Some(320),
                    retag,
                    ..Default::default()
                }),
                cover: Some(KeptCover {
                    words: "This cover is another artist's release.".into(),
                    release_title: "Alive 1997".into(),
                    release_artist: "Someone Else".into(),
                    kept: false,
                }),
                ..CheckedSong::default()
            },
        );
        s.total = 1;
    });
    let token = state.browse_sessions.create("admin");
    Setup {
        app: app(state.clone()),
        state,
        token,
        _dir: dir,
    }
}

impl Setup {
    async fn get(&self, uri: &str) -> Reply {
        let cookie = format!("octo_browse={}", self.token);
        send(&self.app, Method::GET, uri, &[("Cookie", &cookie)], None).await
    }

    async fn post(&self, uri: &str, body: Value) -> Reply {
        let cookie = format!("octo_browse={}", self.token);
        send(
            &self.app,
            Method::POST,
            uri,
            &[("X-Octo-Admin", "1"), ("Cookie", &cookie)],
            Some(&body.to_string()),
        )
        .await
    }
}

/// T-R2a: on default settings the dashboard's report offers every fix the server can do, does
/// not rehearse, and never sends the admin to Library actions.
#[tokio::test]
async fn on_default_settings_the_dashboard_report_offers_every_fix() {
    let setup = setup();
    let reply = setup.get("/api/admin/health").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let report = reply.json();
    let can = &report["can"];
    for fix in ["remove", "edit", "joinAlbums", "lookUp", "restore"] {
        assert_eq!(can[fix], true, "{fix}: {can}");
    }
    assert_eq!(
        can["addCover"],
        setup.state.library_edits.has_cover_finder(),
        "{can}"
    );
    assert_eq!(can["dryRun"], false, "{can}");
    assert!(can["why"].is_null(), "{can}");
    for check in report["checks"].as_array().expect("checks") {
        for key in ["whoCanFix", "why"] {
            let words = check[key].as_str().unwrap_or("");
            assert!(!words.contains("Library actions"), "{}: {words}", check["check"]);
        }
    }
}

/// T-R2t: on default settings the duplicates preview (keeping rated copies) and the versions
/// retag preview offer their fix, and the versions cover answers.
#[tokio::test]
async fn on_default_settings_the_dashboard_previews_offer_their_fixes() {
    let setup = setup();
    let duplicates = setup
        .post(
            "/api/admin/health/preview",
            json!({ "check": "duplicates", "keepRated": true }),
        )
        .await;
    assert_eq!(duplicates.status, StatusCode::OK, "{}", duplicates.text());
    let duplicates = duplicates.json();
    assert_eq!(duplicates["canFix"], true, "{duplicates}");
    assert_eq!(duplicates["keepRated"], true, "{duplicates}");
    assert!(duplicates["why"].is_null(), "{duplicates}");

    let versions = setup
        .post(
            "/api/admin/health/preview",
            json!({ "check": "versions", "keys": ["v1"] }),
        )
        .await;
    assert_eq!(versions.status, StatusCode::OK, "{}", versions.text());
    assert_eq!(versions.json()["canFix"], true, "{}", versions.text());

    let cover = setup
        .post("/api/admin/health/versions/cover", json!({ "ids": ["v1"] }))
        .await;
    assert_eq!(cover.status, StatusCode::OK, "{}", cover.text());
}

/// T-R2k: on default settings a version replace from the dashboard is queued, and the request it
/// runs carries the dashboard's policy: its journal entry is real and marked as the dashboard's.
#[tokio::test]
async fn on_default_settings_a_version_replace_runs_with_the_dashboard_policy() {
    let setup = setup();
    let reply = setup
        .post("/api/admin/health/versions/replace", json!({ "ids": ["v1"] }))
        .await;
    assert_eq!(reply.status, StatusCode::ACCEPTED, "{}", reply.text());
    assert_eq!(reply.json()["queued"], 1);

    let deadline = Instant::now() + PATIENCE;
    let entry = loop {
        if let Some(entry) = setup
            .state
            .library_action_journal
            .recent(50)
            .into_iter()
            .find(|e| e.navidrome_id == "v1" && e.action == LibraryAction::WrongVersion)
        {
            break entry;
        }
        assert!(Instant::now() < deadline, "the replace wrote no journal entry");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(!entry.dry_run, "{entry:?}");
    assert!(entry.via.is_some_and(|via| via.is_dashboard()), "{entry:?}");
}

// ---- a retag and a removal end to end ---------------------------------------------------------

struct Live {
    _dir: tempfile::TempDir,
    _navidrome: MockServer,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    keep: PathBuf,
    gone: PathBuf,
}

/// Default Library actions settings, two real FLACs in the music folder, and a fake Navidrome
/// that signs the admin in and answers where each song's file is. `/api/user` is not answered
/// (404), so the admin's role reads as unknown and the sign-in stands.
async fn live(sign_in: Option<&str>) -> Live {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("music");
    let album = root.join("Daft Punk").join("Discovery");
    std::fs::create_dir_all(&album).expect("the album folder");
    let keep = album.join("keep.flac");
    let gone = album.join("gone.flac");
    for file in [&keep, &gone] {
        std::fs::write(file, flac()).expect("written");
    }
    let size = flac().len();
    let navidrome = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "admin-jwt",
            "isAdmin": true,
            "username": "admin",
            "subsonicToken": "st",
            "subsonicSalt": "ss",
        })))
        .mount(&navidrome)
        .await;
    for (id, file) in [("nd-keep", "keep.flac"), ("nd-gone", "gone.flac")] {
        Mock::given(method("GET"))
            .and(path(format!("/api/song/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "path": format!("Daft Punk/Discovery/{file}"),
                "libraryPath": slash_root(&root),
                "libraryId": 1,
                "size": size,
                "suffix": "flac",
                "title": "Digital Love",
                "artist": "Daft Punk",
                "album": "Discovery",
                "duration": 2.0,
            })))
            .mount(&navidrome)
            .await;
    }
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                admin_username: Some("admin".into()),
                admin_password: Some("pw".into()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            sign_in: sign_in.map(str::to_string),
            config_dir: Some(dir.path().join("config")),
            raw_settings: vec![("Library:DownloadPath".into(), slash_root(&root))],
            ..Default::default()
        },
    );
    Live {
        app: app(state.clone()),
        state,
        keep,
        gone,
        _navidrome: navidrome,
        _dir: dir,
    }
}

/// The run's last state once it has ended, waited on, not timed.
async fn finished(state: &AppState) -> RunProgress {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(run) = state.library_health.run()
            && !run.is_running()
        {
            return run.progress();
        }
        assert!(Instant::now() < deadline, "the run did not end");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A retag of one copy and the removal of the other, as the duplicates sheet sends them.
fn retag_and_remove() -> String {
    json!({
        "label": "Fixing copies",
        "check": "duplicates",
        "steps": [
            {
                "action": "retag",
                "id": "nd-keep",
                "title": "Digital Love",
                "with": { "title": "Digital Love (Fixed)" },
            },
            { "action": "remove", "id": "nd-gone", "title": "Digital Love" },
        ],
    })
    .to_string()
}

/// The steps both sign-in modes share: the fix runs for real, the removal is journaled as real and
/// as the dashboard's, Recently removed lists it, and Put back restores it.
async fn retag_remove_and_put_back(live: &Live, headers: &[(&str, &str)]) {
    let apply = send(
        &live.app,
        Method::POST,
        "/api/admin/health/apply",
        headers,
        Some(&retag_and_remove()),
    )
    .await;
    assert_eq!(apply.status, StatusCode::ACCEPTED, "{}", apply.text());
    let progress = finished(&live.state).await;
    assert_eq!(progress.state, "done", "{:?}", progress.error);

    let title = TagFile::open(&live.keep).ok().and_then(|file| file.title());
    assert_eq!(title.as_deref(), Some("Digital Love (Fixed)"));
    assert!(!live.gone.exists(), "the removed copy is still in place");

    let removal = live
        .state
        .library_action_journal
        .recent(50)
        .into_iter()
        .find(|e| e.navidrome_id == "nd-gone" && e.action == LibraryAction::Delete)
        .expect("the removal's journal entry");
    assert!(!removal.dry_run, "{removal:?}");
    assert!(removal.via.is_some_and(|via| via.is_dashboard()), "{removal:?}");

    let trash = send(&live.app, Method::GET, "/api/admin/trash", headers, None).await;
    assert_eq!(trash.status, StatusCode::OK, "{}", trash.text());
    let listed = trash.json();
    let songs = listed["songs"].as_array().expect("songs");
    assert!(songs.iter().any(|song| song["id"] == "nd-gone"), "{listed}");

    let restore = send(
        &live.app,
        Method::POST,
        "/api/admin/trash/restore",
        headers,
        Some(r#"{"id":"nd-gone"}"#),
    )
    .await;
    assert_eq!(restore.status, StatusCode::OK, "{}", restore.text());
    assert_eq!(restore.json()["state"], "applied", "{}", restore.text());
    assert!(live.gone.exists(), "Put back left the file in the trash");
}

/// T-R2b: with the dashboard sign-in on, default settings (rehearsal on), a retag and a removal
/// from Library health change the files for real.
#[tokio::test]
async fn on_default_settings_a_dashboard_fix_retags_and_removes_for_real() {
    let live = live(Some("required")).await;
    let token = live.state.browse_sessions.create("admin");
    retag_remove_and_put_back(&live, &[("X-Octo-Admin", "1"), ("X-Octo-Browse-Token", &token)]).await;
}

/// T-R2b2: the same with the dashboard sign-in off and a Navidrome browse session cookie; with
/// no browse session the same request is refused and nothing changes.
#[tokio::test]
async fn with_sign_in_off_a_browse_session_fix_is_real_and_none_is_refused() {
    let live = live(None).await;
    let refused = send(
        &live.app,
        Method::POST,
        "/api/admin/health/apply",
        &[("X-Octo-Admin", "1")],
        Some(&retag_and_remove()),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.text());
    assert_eq!(refused.json()["error"], SIGN_IN_FIRST);
    assert!(live.state.library_health.run().is_none());
    assert!(live.gone.exists());

    let token = live.state.browse_sessions.create("admin");
    let cookie = format!("octo_browse={token}");
    retag_remove_and_put_back(&live, &[("X-Octo-Admin", "1"), ("Cookie", &cookie)]).await;
}
