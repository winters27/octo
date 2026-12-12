//! Libraries in Octo mode, end to end through the real routes: an admin adds a folder as a library
//! on `/api/admin/libraries`, Octo scans it, apps see it through `getMusicFolders` and
//! `musicFolderId` as Navidrome 0.65 answers them (admins have every library, people the ones the
//! Users page gives them), and removing it takes its songs out of Octo while its files stay. A move
//! from Navidrome lands each `user_library` grant on the Octo library with that folder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use http_body_util::BodyExt;
use octo_core::common::Clock;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::family::family_service::MemberAccounts;
use crate::services::family::octo_accounts::OctoMemberAccounts;
use crate::services::migration::{MigrationOptions, run_navidrome_migration};
use crate::services::own_library::libraries::{MAX_LIBRARIES, is_limit_refusal};

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test&f=json";
const SAM: &str = "u=sam&p=SamPass12345!&v=1.16.1&c=test&f=json";
const WAIT: Duration = Duration::from_secs(30);

struct Reply {
    status: StatusCode,
    body: Value,
}

impl Reply {
    fn sub(&self) -> &Value {
        &self.body["subsonic-response"]
    }
}

async fn call(app: &App, method: Method, uri: &str, body: Option<Value>) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    if uri.starts_with("/api/") {
        builder = builder.header("X-Octo-Admin", "1");
    }
    if body.is_some() {
        builder = builder.header("Content-Type", "application/json");
    }
    let request = builder
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("answer");
    let status = response.status();
    let bytes = response.into_body().collect().await.expect("body").to_bytes();
    Reply {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn rest(app: &App, auth: &str, rest: &str) -> Reply {
    call(app, Method::GET, &format!("/rest/{rest}&{auth}"), None).await
}

fn write_song(path: &Path, title: &str, artist: &str, album: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("mp3");
    let mut file = TagFile::open(path).expect("tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(1);
    file.save_fixture().expect("save tags");
}

struct Harness {
    temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    books: PathBuf,
}

impl Harness {
    async fn start() -> Harness {
        let temp = tempfile::tempdir().expect("temp");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        let books = temp.path().join("books");
        std::fs::create_dir_all(&config).expect("config");
        write_song(
            &music.join("Band").join("Record").join("01 Song.mp3"),
            "Main Song",
            "Band",
            "Record",
        );
        std::fs::create_dir_all(music.join("Inside")).expect("inside");
        write_song(
            &books.join("Reader").join("Book One").join("01 Chapter.mp3"),
            "Chapter One",
            "Reader",
            "Book One",
        );

        let settings = AppSettings {
            server: ServerSettings {
                mode: ServerMode::Octo,
                ..Default::default()
            },
            subsonic: SubsonicSettings {
                url: Some(String::new()),
                auto_detect_download_path: false,
                enable_search_discovery: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), None)
            .await
            .expect("owner");
        state
            .accounts
            .create_user(CreateUserInput {
                username: "sam".to_string(),
                password: "SamPass12345!".to_string(),
                display_name: "Sam".to_string(),
                email: String::new(),
                is_admin: false,
                roles: UserRoles::default(),
                library_ids: vec![1],
            })
            .await
            .expect("sam");

        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            WAIT,
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 1 && s.pass.is_none()),
        )
        .await
        .expect("the music folder is read");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Harness {
            temp,
            state,
            app,
            stop,
            runner: Some(runner),
            books,
        }
    }

    /// Adds the books folder as a library and waits until Octo has read it.
    async fn add_books(&self, everyone: bool) -> i64 {
        let added = call(
            &self.app,
            Method::POST,
            "/api/admin/libraries",
            Some(json!({ "name": "Audiobooks", "path": self.books, "everyone": everyone })),
        )
        .await;
        assert_eq!(added.status, StatusCode::OK, "{}", added.body);
        let id = added.body["library"]["id"].as_i64().expect("id");
        let books = self
            .state
            .own_library
            .member_state(id)
            .expect("the new library's scanner runs");
        tokio::time::timeout(
            WAIT,
            books.wait_for(|s| s.counts.present >= 1 && s.pass.is_none()),
        )
        .await
        .expect("the books folder is read");
        id
    }

    async fn user_libraries(&self, username: &str) -> Vec<i64> {
        self.state
            .accounts
            .get_user_by_username(username)
            .await
            .expect("read")
            .expect("account")
            .library_ids
    }

    async fn shutdown(mut self) {
        self.stop.cancel();
        if let Some(runner) = self.runner.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
        }
        self.state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

fn folder_ids(reply: &Reply) -> Vec<i64> {
    reply.sub()["musicFolders"]["musicFolder"]
        .as_array()
        .expect("folders")
        .iter()
        .filter_map(|f| f["id"].as_i64())
        .collect()
}

fn song_titles(reply: &Reply) -> Vec<String> {
    reply.sub()["searchResult3"]["song"]
        .as_array()
        .map(|songs| {
            songs
                .iter()
                .filter_map(|s| s["title"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn album_names(reply: &Reply) -> Vec<String> {
    let mut names: Vec<String> = reply.sub()["albumList2"]["album"]
        .as_array()
        .map(|albums| {
            albums
                .iter()
                .filter_map(|a| a["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[tokio::test]
async fn an_added_library_is_scanned_scoped_per_person_renamed_and_removed_without_touching_files() {
    let h = Harness::start().await;
    let app = &h.app;

    let listed = call(app, Method::GET, "/api/admin/libraries", None).await;
    assert_eq!(listed.body["octoMode"], true);
    assert_eq!(listed.body["libraries"][0]["kind"], "main");
    assert_eq!(listed.body["libraries"][0]["people"], json!(["sam"]));

    let inside = h.temp.path().join("music").join("Inside");
    let refused = call(
        app,
        Method::POST,
        "/api/admin/libraries",
        Some(json!({ "name": "Inside", "path": inside })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(
        refused.body["error"].as_str().unwrap().contains("inside"),
        "{}",
        refused.body
    );

    let id = h.add_books(false).await;
    assert_eq!(id, 2);
    assert_eq!(
        h.user_libraries("sam").await,
        vec![1],
        "Only admins for now leaves Sam as he was"
    );

    assert_eq!(
        folder_ids(&rest(app, OWNER, "getMusicFolders?x=1").await),
        vec![1, 2],
        "an admin has every library"
    );
    assert_eq!(folder_ids(&rest(app, SAM, "getMusicFolders?x=1").await), vec![1]);
    assert_eq!(
        folder_ids(&rest(app, SAM, "getMusicFolders?musicFolderId=2").await),
        vec![1],
        "getMusicFolders ignores musicFolderId"
    );

    let owner_finds = rest(app, OWNER, "search3?query=Chapter").await;
    assert_eq!(song_titles(&owner_finds), vec!["Chapter One"]);
    assert!(song_titles(&rest(app, SAM, "search3?query=Chapter").await).is_empty());
    let chapter = owner_finds.sub()["searchResult3"]["song"][0]["id"]
        .as_str()
        .expect("id")
        .to_string();
    let stream = call(
        app,
        Method::GET,
        &format!("/rest/stream?id={chapter}&{OWNER}"),
        None,
    )
    .await;
    assert_eq!(
        stream.status,
        StatusCode::OK,
        "an admin streams from every library"
    );

    let refused_folder = rest(app, SAM, "getAlbumList2?type=alphabeticalByName&musicFolderId=2").await;
    assert_eq!(refused_folder.sub()["status"], "failed");
    assert_eq!(refused_folder.sub()["error"]["code"], 70);
    let lenient = rest(app, SAM, "getArtists?musicFolderId=2").await;
    assert_eq!(
        lenient.sub()["status"],
        "ok",
        "getArtists reads Sam's libraries instead"
    );

    assert_eq!(
        album_names(
            &rest(
                app,
                OWNER,
                "getAlbumList2?type=alphabeticalByName&musicFolderId=2"
            )
            .await
        ),
        vec!["Book One"]
    );
    assert_eq!(
        album_names(
            &rest(
                app,
                OWNER,
                "getAlbumList2?type=alphabeticalByName&musicFolderId=1&musicFolderId=2"
            )
            .await
        ),
        vec!["Book One", "Record"],
        "musicFolderId may repeat"
    );

    let sam_id = h
        .state
        .accounts
        .get_user_by_username("sam")
        .await
        .unwrap()
        .expect("sam")
        .id;
    let none = call(
        app,
        Method::PUT,
        &format!("/api/admin/accounts/{sam_id}"),
        Some(json!({ "libraryIds": [] })),
    )
    .await;
    assert_eq!(none.status, StatusCode::BAD_REQUEST);
    let unknown = call(
        app,
        Method::PUT,
        &format!("/api/admin/accounts/{sam_id}"),
        Some(json!({ "libraryIds": [9] })),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    let given = call(
        app,
        Method::PUT,
        &format!("/api/admin/accounts/{sam_id}"),
        Some(json!({ "libraryIds": [1, 2] })),
    )
    .await;
    assert_eq!(given.status, StatusCode::OK, "{}", given.body);
    assert_eq!(
        folder_ids(&rest(app, SAM, "getMusicFolders?x=1").await),
        vec![1, 2]
    );
    assert_eq!(
        song_titles(&rest(app, SAM, "search3?query=Chapter").await),
        vec!["Chapter One"]
    );

    let newcomer = call(
        app,
        Method::POST,
        "/api/admin/accounts",
        Some(json!({ "username": "kim", "password": "KimPass12345!" })),
    )
    .await;
    assert_eq!(newcomer.status, StatusCode::OK, "{}", newcomer.body);
    assert_eq!(
        newcomer.body["user"]["libraryIds"],
        json!([1, 2]),
        "a new person gets every library"
    );

    let renamed = call(
        app,
        Method::PUT,
        "/api/admin/libraries/2",
        Some(json!({ "name": "Books" })),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK);
    let names = rest(app, SAM, "getMusicFolders?x=1").await;
    assert_eq!(names.sub()["musicFolders"]["musicFolder"][1]["name"], "Books");

    let checked = call(
        app,
        Method::POST,
        "/api/admin/libraries/2/scan",
        Some(json!({ "full": false })),
    )
    .await;
    assert_eq!(checked.status, StatusCode::OK);

    let keep_main = call(app, Method::DELETE, "/api/admin/libraries/1", None).await;
    assert_eq!(keep_main.status, StatusCode::CONFLICT);

    let removed = call(app, Method::DELETE, "/api/admin/libraries/2", None).await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_eq!(removed.body["removed"]["songs"], 1);
    let mut lost = removed.body["people"].as_array().unwrap().clone();
    lost.sort_by_key(|v| v.as_str().unwrap_or_default().to_string());
    assert_eq!(lost, vec![json!("kim"), json!("sam")]);
    assert_eq!(
        folder_ids(&rest(app, OWNER, "getMusicFolders?x=1").await),
        vec![1]
    );
    assert!(song_titles(&rest(app, OWNER, "search3?query=Chapter").await).is_empty());
    assert_eq!(h.user_libraries("sam").await, vec![1]);
    assert!(
        h.books
            .join("Reader")
            .join("Book One")
            .join("01 Chapter.mp3")
            .is_file(),
        "removing a library never touches its files"
    );
    assert!(
        h.state.own_library.library_state(2).is_none(),
        "the removed library's scanner and watcher are stopped and freed"
    );
    assert!(h.state.own_library.member_state(2).is_none());

    h.shutdown().await;
}

#[tokio::test]
async fn adding_for_everyone_gives_it_to_every_person_but_admins_see_it_anyway() {
    let h = Harness::start().await;
    let id = h.add_books(true).await;
    assert_eq!(h.user_libraries("sam").await, vec![1, id]);
    assert_eq!(
        folder_ids(&rest(&h.app, SAM, "getMusicFolders?x=1").await),
        vec![1, id]
    );
    h.shutdown().await;
}

#[tokio::test]
async fn the_library_past_the_limit_is_refused_in_plain_words() {
    let h = Harness::start().await;
    let store = h.state.own_library.live_store().expect("store");
    let filler = i64::try_from(MAX_LIBRARIES).expect("limit") - 1;
    store
        .write(move |tx| {
            for lib in 2..=filler + 1 {
                tx.execute(
                    "INSERT INTO library (lib, navidrome_library_id, navidrome_prefix, name, root, created_utc)
                     VALUES (?1, ?1, x'', ?2, ?3, 0)",
                    params![lib, format!("Shelf {lib}"), format!("/nowhere/shelf-{lib}").into_bytes()],
                )?;
            }
            Ok(())
        })
        .await
        .expect("fill to the limit");

    let refused = call(
        &h.app,
        Method::POST,
        "/api/admin/libraries",
        Some(json!({ "name": "Audiobooks", "path": h.books })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(
        refused.body["error"]
            .as_str()
            .unwrap()
            .contains(&format!("{MAX_LIBRARIES} libraries")),
        "{}",
        refused.body
    );
    let listed = call(&h.app, Method::GET, "/api/admin/libraries", None).await;
    assert_eq!(listed.body["libraries"].as_array().unwrap().len(), MAX_LIBRARIES);

    let door = OctoMemberAccounts::new(
        h.state.accounts.clone(),
        h.state.own_library.clone(),
        h.state.music_folder.clone(),
        Clock::system(),
    );
    let member_folder = h.temp.path().join("music").join(".octo-family").join("alex");
    std::fs::create_dir_all(&member_folder).expect("member folder");
    let refused_member = door
        .create_library("Alex's library", &member_folder.to_string_lossy())
        .await
        .expect_err("a Family member's library past the limit is refused at the door");
    assert!(is_limit_refusal(&refused_member), "{refused_member}");
    assert_eq!(
        door.create_library("Shelf 5", "/nowhere/shelf-5")
            .await
            .expect("same folder"),
        5,
        "a library that is already there is answered, not refused"
    );
    let still = call(&h.app, Method::GET, "/api/admin/libraries", None).await;
    assert_eq!(still.body["libraries"].as_array().unwrap().len(), MAX_LIBRARIES);

    let removed = call(&h.app, Method::DELETE, "/api/admin/libraries/64", None).await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    let added = call(
        &h.app,
        Method::POST,
        "/api/admin/libraries",
        Some(json!({ "name": "Audiobooks", "path": h.books })),
    )
    .await;
    assert_eq!(
        added.status,
        StatusCode::OK,
        "one removed makes room again: {}",
        added.body
    );
    h.shutdown().await;
}

fn navidrome_db(dir: &Path, books: &Path) -> PathBuf {
    let path = dir.join("navidrome.db");
    let conn = Connection::open(&path).expect("navidrome.db");
    conn.execute_batch(
        "CREATE TABLE goose_db_version (id INTEGER PRIMARY KEY, version_id INTEGER NOT NULL, is_applied INTEGER NOT NULL);
         CREATE TABLE library (id INTEGER PRIMARY KEY, name TEXT, path TEXT);
         CREATE TABLE user (id TEXT PRIMARY KEY, user_name TEXT, name TEXT, email TEXT, password TEXT, is_admin INTEGER);
         CREATE TABLE user_library (user_id TEXT, library_id INTEGER);
         INSERT INTO goose_db_version (version_id, is_applied) VALUES (20261127164354, 1);
         INSERT INTO library (id, name, path) VALUES (1, 'Music Library', '/music');
         INSERT INTO library (id, name, path) VALUES (2, 'Kids', '/kids');",
    )
    .expect("schema");
    conn.execute(
        "INSERT INTO library (id, name, path) VALUES (3, 'Books', ?1)",
        params![books.to_string_lossy()],
    )
    .expect("books");
    for (id, name, library) in [("nd-kid", "kid", 3), ("nd-teen", "teen", 2)] {
        conn.execute(
            "INSERT INTO user (id, user_name, name, email, password, is_admin) VALUES (?1, ?2, ?2, '', '', 0)",
            params![id, name],
        )
        .expect("user");
        conn.execute(
            "INSERT INTO user_library (user_id, library_id) VALUES (?1, 1), (?1, ?2)",
            params![id, library],
        )
        .expect("grant");
    }
    path
}

#[tokio::test]
async fn a_move_from_navidrome_lands_each_grant_on_the_library_with_its_folder() {
    let h = Harness::start().await;
    let books = h.add_books(false).await;
    assert_eq!(
        books, 2,
        "Octo's library 2 is the books folder, Navidrome's is Kids"
    );
    let db = navidrome_db(h.temp.path(), &h.books);

    run_navidrome_migration(
        &h.state,
        &MigrationOptions {
            db_path: db.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .await
    .expect("move");

    assert_eq!(
        h.user_libraries("kid").await,
        vec![1, 2],
        "Navidrome's Books (3) is Octo's library 2, the one with that folder"
    );
    assert_eq!(
        h.user_libraries("teen").await,
        vec![1, 3],
        "Navidrome's Kids (2) lands on a new library, as Octo's 2 is the books"
    );
    let listed = call(&h.app, Method::GET, "/api/admin/libraries", None).await;
    let paths: Vec<(i64, String)> = listed.body["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["id"].as_i64().unwrap(), l["path"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(paths.len(), 3, "no library was added twice: {paths:?}");
    assert!(paths.contains(&(3, "/kids".to_string())), "{paths:?}");
    h.shutdown().await;
}
