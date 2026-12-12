//! Library health's split albums on the dashboard: an album whose songs are in different
//! libraries is never offered a join, and the Join sheet's line about a server that groups
//! albums by folder is worked out for the lead the join runs onto.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use futures::FutureExt;
use octo_core::settings::{AppSettings, LibraryActionSettings};
use serde_json::{Value, json};

use super::health::split_sheet_line;
use super::test_app::{Reply, app, send};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::services::health::health_words::{CROSS_LIBRARY_LINE, RuleClass, SPLIT_FOLDER_LINE, sheet_line};
use crate::services::library::LibrarySnapshot;
use crate::services::library::album_rule::{AlbumRuleReader, LibraryRule, RuleSource, classify};
use crate::services::library::library_snapshot::ReadPage;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;

/// The default `PID.Album` with the folder added: the server groups albums by folder.
const FOLDER_RULE: &str = "musicbrainz_albumid|albumartistid,album,albumversion,releasedate,folder";

fn song(id: &str, album: &str, album_id: &str, library: i64) -> LibrarySongRow {
    LibrarySongRow {
        id: id.into(),
        path: format!("{album_id}/{id}.flac"),
        size: 1,
        suffix: "flac".into(),
        bit_rate: 900,
        title: format!("Song {id}"),
        artist: "Artist".into(),
        duration: Some(200),
        album: Some(album.into()),
        album_id: Some(album_id.into()),
        album_artist: Some("Artist".into()),
        seconds: Some(200.0),
        year: Some(2020),
        genres: vec!["Rock".into()],
        track: Some(1),
        library_id: Some(library),
        ..Default::default()
    }
}

/// With `plain`, a split album in library 1 (two songs lead, one apart, the lead carrying
/// `lead_release`); with `cross`, an album split over libraries 1 and 2.
fn rows(plain: bool, cross: bool, lead_release: Option<&str>) -> Vec<LibrarySongRow> {
    let mut rows = Vec::new();
    if plain {
        let mut lead = song("p1", "Plain", "pa", 1);
        lead.release_id = lead_release.map(str::to_string);
        rows.extend([lead, song("p2", "Plain", "pa", 1), song("p3", "Plain", "pb", 1)]);
    }
    if cross {
        rows.extend([
            song("c1", "Cross", "ca", 1),
            song("c2", "Cross", "ca", 1),
            song("c3", "Cross", "cb", 2),
        ]);
    }
    rows
}

fn reader(rule: &str) -> Arc<AlbumRuleReader> {
    Arc::new(AlbumRuleReader::fixed(
        LibraryRule::Spec(classify(rule)),
        RuleSource::Setting,
    ))
}

struct Setup {
    _dir: tempfile::TempDir,
    _state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    token: String,
}

fn setup(rows: Vec<LibrarySongRow>) -> Setup {
    let dir = tempfile::tempdir().expect("a temp dir");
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
        AppSettings {
            library_actions: LibraryActionSettings {
                enabled: true,
                dry_run: false,
                allowed_users: vec!["admin".into()],
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            config_dir: Some(dir.path().join("config")),
            library_snapshot: Some(snapshot),
            album_rule: Some(reader(FOLDER_RULE)),
            ..Default::default()
        },
    );
    let token = state.browse_sessions.create("admin");
    Setup {
        app: app((*state).clone()),
        _state: state,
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

    async fn split_check(&self) -> Value {
        self.check_named("splitAlbums").await
    }

    async fn check_named(&self, name: &str) -> Value {
        let reply = self.get("/api/admin/health").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.json()["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .find(|check| check["check"] == name)
            .unwrap_or_else(|| panic!("no {name} check"))
            .clone()
    }

    async fn preview(&self, keys: Option<Vec<String>>) -> Value {
        let mut body = json!({ "check": "splitAlbums" });
        if let Some(keys) = keys {
            body["keys"] = json!(keys);
        }
        let reply = self.post("/api/admin/health/preview", body).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
        reply.json()
    }
}

fn album<'a>(check: &'a Value, title: &str) -> &'a Value {
    check["albums"]
        .as_array()
        .expect("albums")
        .iter()
        .find(|album| {
            album["heading"]
                .as_str()
                .is_some_and(|heading| heading.starts_with(title))
        })
        .expect("the album")
}

#[tokio::test]
async fn fix_all_joins_only_the_album_a_join_can_make_one() {
    let setup = setup(rows(true, true, None));
    let check = setup.split_check().await;
    assert_eq!(check["count"], 2);
    assert_eq!(check["fixAllLabel"], "Join 1 album");
    assert!(
        check["meaning"]
            .as_str()
            .expect("words")
            .contains("tags do not agree"),
        "a mixed check keeps the tags sentence: {check}"
    );
    let cross = album(&check, "Cross");
    assert_eq!(cross["crossLibrary"], true);
    assert_eq!(
        cross["summary"], CROSS_LIBRARY_LINE,
        "an album apart only by libraries says no more than that: {cross}"
    );
    assert_eq!(album(&check, "Plain")["crossLibrary"], false);
    assert!(
        !cross["summary"]
            .as_str()
            .expect("words")
            .contains(SPLIT_FOLDER_LINE),
        "an album in two libraries is not apart by folder: {cross}"
    );

    let preview = setup.preview(None).await;
    assert_eq!(preview["albums"].as_array().expect("albums").len(), 1);
    assert!(
        preview["albums"][0]["heading"]
            .as_str()
            .expect("a heading")
            .starts_with("Plain")
    );
    assert_eq!(preview["title"], "Join this album");
    assert_eq!(preview["go"], "Move 1 song");
    let steps = preview["steps"].as_array().expect("steps");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0]["id"], "p3");
}

#[tokio::test]
async fn with_every_album_in_two_libraries_there_is_no_fix_all() {
    let setup = setup(rows(false, true, None));
    let check = setup.split_check().await;
    assert_eq!(check["fixAllLabel"], Value::Null);
    assert_eq!(
        check["meaning"],
        "This album shows up as more than one album, because its songs are in different libraries on your server."
    );
    assert_eq!(
        check["handLine"], "By hand: Move the album's songs into one library, then let the server rescan.",
        "folders and release ids cannot help an album kept apart by libraries"
    );
    assert_eq!(check["whoCanFix"], Value::Null, "nobody can join it");
}

fn no_year_song(id: &str, album_id: &str) -> LibrarySongRow {
    LibrarySongRow {
        year: None,
        ..song(id, "Untitled", album_id, 1)
    }
}

#[tokio::test]
async fn a_fill_in_check_with_one_song_has_no_others_to_look_up() {
    let one = setup(vec![no_year_song("y1", "ya")]);
    let check = one.check_named("noYear").await;
    assert_eq!(check["count"], 1);
    let only = "Fills in the tag where the rest of the album agrees on it. If it does not, the song can be looked up the way a download is tagged, and every change is shown before it is written.";
    assert_eq!(check["fixMeaning"], only);
    let reply = one
        .post("/api/admin/health/preview", json!({ "check": "noYear" }))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["meaning"], only);

    let two = setup(vec![no_year_song("y1", "ya"), no_year_song("y2", "yb")]);
    let check = two.check_named("noYear").await;
    assert_eq!(check["count"], 2);
    assert!(
        check["fixMeaning"]
            .as_str()
            .expect("words")
            .contains("The others can be looked up"),
        "{check}"
    );
}

fn no_length_song(id: &str) -> LibrarySongRow {
    LibrarySongRow {
        seconds: Some(0.0),
        duration: Some(0),
        ..song(id, "Mixtape", "mx", 1)
    }
}

#[tokio::test]
async fn the_report_words_a_check_by_its_real_finding_count() {
    let one = setup(vec![no_length_song("n1")]).check_named("noLength").await;
    assert_eq!(one["count"], 1);
    assert_eq!(
        one["whoCanFix"],
        "Finding a higher quality copy needs Soulseek or Lidarr set up on this server."
    );
    assert!(
        !one["whoCanFix"]
            .as_str()
            .unwrap_or("")
            .contains("Library actions")
    );
    assert!(
        one["meaning"]
            .as_str()
            .expect("words")
            .starts_with("The server could not tell how long this song is"),
        "{one}"
    );
    assert_eq!(
        one["handLine"],
        "By hand: Play it to check. If it will not play, replace the file."
    );

    let two = setup(vec![no_length_song("n1"), no_length_song("n2")])
        .check_named("noLength")
        .await;
    assert_eq!(two["count"], 2);
    assert_eq!(
        two["whoCanFix"],
        "Finding a higher quality copy needs Soulseek or Lidarr set up on this server."
    );
    assert!(
        !two["whoCanFix"]
            .as_str()
            .unwrap_or("")
            .contains("Library actions")
    );
    assert!(
        two["meaning"]
            .as_str()
            .expect("words")
            .starts_with("The server could not tell how long these songs are"),
        "{two}"
    );
}

#[tokio::test]
async fn a_page_with_a_joinable_album_keeps_the_folder_hand_line() {
    let setup = setup(rows(true, true, None));
    let check = setup.split_check().await;
    assert_ne!(
        check["handLine"],
        crate::services::health::health_words::cross_library_hand_line(2)
    );
}

#[tokio::test]
async fn a_stale_page_asking_to_join_an_album_in_two_libraries_is_told_why_and_given_nothing_to_run() {
    let setup = setup(rows(true, true, None));
    let check = setup.split_check().await;
    let key = album(&check, "Cross")["key"].as_str().expect("a key").to_string();

    let preview = setup.preview(Some(vec![key])).await;

    assert_eq!(preview["canFix"], false);
    assert_eq!(preview["why"], CROSS_LIBRARY_LINE);
    assert_eq!(
        preview["meaning"],
        Value::Null,
        "a join that will not happen is not explained"
    );
    assert_eq!(preview["go"], Value::Null);
    assert_eq!(preview["steps"], json!([]));
}

#[tokio::test]
async fn the_join_preview_carries_the_folder_line_for_a_plain_lead_and_none_for_a_lead_with_a_release_id() {
    let folder = sheet_line(RuleClass::Folder).expect("the folder line");
    let plain = setup(rows(true, false, None));
    let preview = plain.preview(None).await;
    assert_eq!(preview["albums"][0]["sheetLine"], folder);

    let tagged = setup(rows(true, false, Some("11111111-1111-4111-8111-111111111111")));
    let preview = tagged.preview(None).await;
    assert_eq!(preview["albums"][0]["sheetLine"], Value::Null);
}

#[test]
fn the_sheet_line_is_for_a_lead_with_no_album_version_and_no_release_id_under_a_folder_rule() {
    let lead = song("p1", "Plain", "pa", 1);
    assert_eq!(
        split_sheet_line(&reader(FOLDER_RULE), &lead),
        sheet_line(RuleClass::Folder)
    );
    assert!(sheet_line(RuleClass::Folder).is_some());
    assert_eq!(
        split_sheet_line(&reader("folder"), &lead),
        sheet_line(RuleClass::FolderOnly)
    );
    assert!(sheet_line(RuleClass::FolderOnly).is_some());

    let released = LibrarySongRow {
        release_id: Some("11111111-1111-4111-8111-111111111111".into()),
        ..lead.clone()
    };
    assert_eq!(split_sheet_line(&reader(FOLDER_RULE), &released), None);
    let versioned = LibrarySongRow {
        album_version: Some("Deluxe".into()),
        ..lead.clone()
    };
    assert_eq!(split_sheet_line(&reader(FOLDER_RULE), &versioned), None);
    assert_eq!(
        split_sheet_line(
            &reader("musicbrainz_albumid|albumartistid,album,albumversion,releasedate"),
            &lead
        ),
        None,
        "the tags rule"
    );
    let unknown = AlbumRuleReader::fixed(LibraryRule::Unknown, RuleSource::None);
    assert_eq!(split_sheet_line(&unknown, &lead), None, "no rule known");
    assert_eq!(
        split_sheet_line(&reader("folder,catalognumber"), &lead),
        None,
        "a rule Octo cannot word"
    );
}
