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
use octo_core::family::abilities::Role;
use octo_core::settings::{AppSettings, FamilySettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UpdateUserInput, UserRoles};
use crate::services::family::SharedLibraries;
use crate::services::family::family_service::{Actor, AddMember, EditMember, MemberAccounts};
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
        Harness::start_with(false).await
    }

    /// The same server with Family on, the owner as its owner and no members yet.
    async fn start_with_family() -> Harness {
        let h = Harness::start_with(true).await;
        assert!(h.state.family_vault.create_key_if_missing().expect("a key"));
        h.state.family_store.set_owner("owner");
        h
    }

    async fn start_with(family_on: bool) -> Harness {
        let temp = tempfile::tempdir().expect("temp");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        let books = temp.path().join("books");
        let members = temp.path().join("members");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::create_dir_all(&members).expect("members");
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
            family: FamilySettings {
                enabled: family_on,
                members_path: members.to_string_lossy().into_owned(),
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

    /// Adds a Family member the way the Family page does and signs them up; answers the sign-in
    /// part of their app's calls.
    async fn add_member(&self, username: &str, shared: Option<SharedLibraries>) -> String {
        let owner = Actor {
            user: "owner".to_string(),
            role: Role::Owner,
        };
        let add = AddMember {
            username: username.to_string(),
            display_name: username.to_string(),
            shared_libraries: shared,
            ..Default::default()
        };
        let (_, link) = self
            .state
            .family
            .add_member(&self.state, &owner, add, "http://octo.test")
            .await
            .expect("a member");
        let invite = link.rsplit(['/', '=', '#']).next().expect("an invite");
        let password = format!("{username}-Pass-12345!");
        self.state
            .family
            .join(&self.state, "127.0.0.1", invite, &password, None)
            .await
            .expect("they join");
        format!("u={username}&p={password}&v=1.16.1&c=test&f=json")
    }

    /// What the Family page's Save does for which shared libraries a member sees.
    async fn set_shared(&self, username: &str, shared: SharedLibraries) {
        let owner = Actor {
            user: "owner".to_string(),
            role: Role::Owner,
        };
        let edit = EditMember {
            shared_libraries: Some(shared),
            ..Default::default()
        };
        self.state
            .family
            .edit_member(&self.state, &owner, username, edit)
            .await
            .expect("saved");
    }

    /// The shared libraries an account has now: every one but the member's own.
    async fn shared_of(&self, username: &str) -> Vec<i64> {
        let own = self
            .state
            .family_store
            .member(username)
            .and_then(|member| member.personal_library_id);
        let mut ids = self.user_libraries(username).await;
        ids.retain(|id| Some(*id) != own);
        ids.sort_unstable();
        ids
    }

    /// Who the dashboard says can play library `id`.
    async fn people_of(&self, id: i64) -> Vec<String> {
        let listed = call(&self.app, Method::GET, "/api/admin/libraries", None).await;
        let libraries = listed.body["libraries"].as_array().expect("libraries").clone();
        let library = libraries
            .iter()
            .find(|library| library["id"] == id)
            .expect("the library");
        let mut people: Vec<String> = serde_json::from_value(library["people"].clone()).expect("people");
        people.sort();
        people
    }

    async fn save_account(&self, username: &str, body: Value) -> Reply {
        let id = self
            .state
            .accounts
            .get_user_by_username(username)
            .await
            .expect("read")
            .expect("account")
            .id;
        call(
            &self.app,
            Method::PUT,
            &format!("/api/admin/accounts/{id}"),
            Some(body),
        )
        .await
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
    assert_eq!(
        refused.body["field"], "path",
        "the dialog goes back to the folder"
    );

    let id = h.add_books(false).await;
    assert_eq!(id, 2);
    assert_eq!(
        h.user_libraries("sam").await,
        vec![1],
        "Only admins for now leaves Sam as he was"
    );
    let counted = call(app, Method::GET, "/api/admin/library-scan", None).await;
    assert_eq!(
        (
            &counted.body["library"]["songs"],
            &counted.body["library"]["albums"]
        ),
        (&json!(2), &json!(2)),
        "songs and albums are both counted over every library"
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
        json!([1]),
        "a new person gets every library but one added for admins only"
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
    assert_eq!(removed.body["people"], json!(["sam"]));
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
    let newcomer = call(
        &h.app,
        Method::POST,
        "/api/admin/accounts",
        Some(json!({ "username": "kim", "password": "KimPass12345!" })),
    )
    .await;
    assert_eq!(
        newcomer.body["user"]["libraryIds"],
        json!([1, id]),
        "and to people added later"
    );
    h.shutdown().await;
}

/// The owner's "Only admins for now" holds for a member who sees every shared library: at the
/// add, at every later sync and check, and after Octo forgot what it last gave them (a restart).
#[tokio::test]
async fn a_library_for_admins_only_never_reaches_a_member_who_sees_every_shared_library() {
    let h = Harness::start_with_family().await;
    let mina = h.add_member("mina", None).await;
    assert_eq!(h.shared_of("mina").await, vec![1]);

    let id = h.add_books(false).await;
    assert_eq!(h.shared_of("mina").await, vec![1], "right after the add");
    assert_eq!(
        h.people_of(id).await,
        Vec::<String>::new(),
        "the dashboard says so"
    );

    h.state.family.sync_libraries(&h.state).await.expect("a sync");
    let checked = call(
        &h.app,
        Method::POST,
        &format!("/api/admin/libraries/{id}/scan"),
        Some(json!({ "full": true })),
    )
    .await;
    assert_eq!(checked.status, StatusCode::OK, "{}", checked.body);
    h.state.family.forget_applied_libraries();
    h.state.family.sync_libraries(&h.state).await.expect("a sync");
    assert_eq!(h.shared_of("mina").await, vec![1], "after a check and a restart");
    assert!(!folder_ids(&rest(&h.app, &mina, "getMusicFolders?x=1").await).contains(&id));
    assert_eq!(
        h.state
            .family_store
            .member("mina")
            .expect("mina")
            .shared_libraries,
        SharedLibraries::All,
        "she still follows every shared library"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn people_added_after_a_library_for_admins_only_do_not_get_it() {
    let h = Harness::start_with_family().await;
    let id = h.add_books(false).await;
    h.add_member("mina", None).await;
    assert_eq!(h.shared_of("mina").await, vec![1], "a new member");
    let kim = call(
        &h.app,
        Method::POST,
        "/api/admin/accounts",
        Some(json!({ "username": "kim", "password": "KimPass12345!" })),
    )
    .await;
    assert_eq!(kim.body["user"]["libraryIds"], json!([1]), "a new account");
    let listed = call(&h.app, Method::GET, "/api/admin/libraries", None).await;
    assert_eq!(
        listed.body["sharedIds"],
        json!([1]),
        "what the Users page ticks for a new person"
    );
    let books = listed.body["libraries"]
        .as_array()
        .and_then(|all| all.iter().find(|library| library["id"] == id))
        .expect("the books")
        .clone();
    assert_eq!(books["adminsOnly"], true);
    h.shutdown().await;
}

/// Ids are given again after a delete. A grant or a pick left behind, by a step that failed or
/// from another server, names an id, so the new library takes one nobody holds.
#[tokio::test]
async fn a_library_for_admins_only_is_nobodys_by_a_grant_or_pick_left_behind() {
    let h = Harness::start_with_family().await;
    h.add_member("mina", Some(SharedLibraries::Ids(vec![1, 3]))).await;
    let own = h
        .state
        .family_store
        .member("mina")
        .expect("mina")
        .personal_library_id;
    assert_eq!(own, Some(2));
    let sam = h
        .state
        .accounts
        .get_user_by_username("sam")
        .await
        .expect("read")
        .expect("sam");
    h.state
        .accounts
        .update_user_by_id(
            &sam.id,
            UpdateUserInput {
                library_ids: Some(vec![1, 4]),
                ..Default::default()
            },
        )
        .await
        .expect("a grant left behind");

    let id = h.add_books(false).await;
    assert_eq!(id, 5, "3 is mina's old pick and 4 sam's old grant");
    assert_eq!(h.people_of(id).await, Vec::<String>::new());
    assert!(!h.shared_of("mina").await.contains(&id));
    h.shutdown().await;
}

/// The mark is written with the library itself: when nothing after it runs, a sync and a new
/// person still leave the library alone.
#[tokio::test]
async fn a_library_for_admins_only_stays_closed_when_every_step_after_its_row_fails() {
    let h = Harness::start_with_family().await;
    h.add_member("mina", None).await;
    let door = OctoMemberAccounts::new(
        h.state.accounts.clone(),
        h.state.own_library.clone(),
        h.state.music_folder.clone(),
        Clock::system(),
    );
    let id = door
        .add_library("Audiobooks", &h.books.to_string_lossy(), true, &[])
        .await
        .expect("only the row");
    h.state.family.sync_libraries(&h.state).await.expect("a sync");
    assert_eq!(h.shared_of("mina").await, vec![1]);
    assert_eq!(super::libraries::default_library_ids(&h.state).await, vec![1]);
    assert_eq!(h.people_of(id).await, Vec::<String>::new());
    h.shutdown().await;
}

#[tokio::test]
async fn a_library_for_admins_only_given_to_one_person_is_theirs_and_stays_theirs() {
    let h = Harness::start_with_family().await;
    let mina = h.add_member("mina", None).await;
    h.add_member("alex", None).await;
    let id = h.add_books(false).await;

    let given = h.save_account("sam", json!({ "libraryIds": [1, id] })).await;
    assert_eq!(given.status, StatusCode::OK, "{}", given.body);
    h.set_shared("mina", SharedLibraries::Ids(vec![1, id])).await;
    for step in ["right away", "after a sync", "after a restart"] {
        assert_eq!(h.people_of(id).await, vec!["mina", "sam"], "{step}");
        assert_eq!(h.shared_of("alex").await, vec![1], "{step}");
        if step == "after a sync" {
            h.state.family.forget_applied_libraries();
        }
        h.state.family.sync_libraries(&h.state).await.expect("a sync");
    }
    for person in [SAM, &mina] {
        assert_eq!(
            song_titles(&rest(&h.app, person, "search3?query=Chapter").await),
            vec!["Chapter One"]
        );
    }

    h.set_shared("mina", SharedLibraries::All).await;
    assert_eq!(
        h.people_of(id).await,
        vec!["sam"],
        "every shared library is not this one"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn a_library_for_everyone_reaches_people_whose_libraries_were_picked_one_by_one() {
    let h = Harness::start_with_family().await;
    h.add_member("mina", None).await;
    h.add_member("alex", Some(SharedLibraries::Ids(vec![1]))).await;
    h.add_member("dee", Some(SharedLibraries::Ids(Vec::new()))).await;
    let id = h.add_books(true).await;
    assert_eq!(h.people_of(id).await, vec!["alex", "dee", "mina", "sam"]);
    h.state.family.forget_applied_libraries();
    h.state.family.sync_libraries(&h.state).await.expect("a sync");
    assert_eq!(h.people_of(id).await, vec!["alex", "dee", "mina", "sam"], "later");

    h.set_shared("alex", SharedLibraries::Ids(vec![1])).await;
    assert_eq!(
        h.people_of(id).await,
        vec!["dee", "mina", "sam"],
        "taken away again"
    );

    let gone = call(
        &h.app,
        Method::DELETE,
        &format!("/api/admin/libraries/{id}"),
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    assert_eq!(
        h.state.family_store.member("dee").expect("dee").shared_libraries,
        SharedLibraries::Ids(Vec::new()),
        "a removed library leaves the picks"
    );
    let again = h.add_books(false).await;
    assert_eq!(h.people_of(again).await, Vec::<String>::new());
    h.shutdown().await;
}

/// Every way an app reaches songs, as a plain account and as a member, before and after the
/// library is given to them. Each call by id is first proven to work for someone who may.
#[tokio::test]
async fn every_way_to_a_librarys_songs_keeps_to_the_people_who_have_it() {
    let h = Harness::start_with_family().await;
    let mina = h.add_member("mina", None).await;
    let id = h.add_books(false).await;
    h.state.library_index.refresh().await.expect("the index is read");
    let app = &h.app;

    let found = rest(app, OWNER, "search3?query=Chapter").await;
    let song = found.sub()["searchResult3"]["song"][0].clone();
    let [chapter, album, artist] =
        ["id", "albumId", "artistId"].map(|key| song[key].as_str().expect("an id").to_string());
    let made = rest(
        app,
        OWNER,
        &format!("createPlaylist?name=Bedtime&songId={chapter}"),
    )
    .await;
    let playlist = made.sub()["playlist"]["id"]
        .as_str()
        .expect("a playlist")
        .to_string();
    let public = rest(
        app,
        OWNER,
        &format!("updatePlaylist?playlistId={playlist}&public=true"),
    )
    .await;
    assert_eq!(public.sub()["status"], "ok");

    let lists = [
        "getIndexes?x=1".to_string(),
        "getArtists?x=1".to_string(),
        "getGenres?x=1".to_string(),
        "search2?query=Chapter".to_string(),
        "search3?query=".to_string(),
        "search3?query=Reader".to_string(),
        "getRandomSongs?size=50".to_string(),
        "getAlbumList?type=newest&size=50".to_string(),
        "getAlbumList2?type=random&size=50".to_string(),
        "getStarred2?x=1".to_string(),
        "getTopSongs?artist=Reader".to_string(),
        format!("getPlaylist?id={playlist}"),
    ];
    let by_id = [
        format!("getSong?id={chapter}"),
        format!("getAlbum?id={album}"),
        format!("getArtist?id={artist}"),
        format!("getMusicDirectory?id={album}"),
        format!("createShare?id={chapter}"),
        format!("getSimilarSongs2?id={chapter}&count=10"),
    ];
    let files = [
        format!("stream?id={chapter}"),
        format!("stream?id={chapter}&format=mp3&maxBitRate=64"),
        format!("download?id={chapter}"),
        format!("download?id={album}"),
    ];
    let shows = |reply: &Reply| {
        let text = reply.body.to_string();
        ["Chapter One", "Book One", chapter.as_str()]
            .iter()
            .any(|word| text.contains(word))
    };
    for ask in by_id.iter().take(5).chain(&files) {
        let reply = rest(app, OWNER, ask).await;
        assert_eq!(reply.status, StatusCode::OK, "{ask}");
        assert_ne!(
            reply.sub()["status"],
            "failed",
            "the owner may: {ask} {}",
            reply.body
        );
    }

    let people = [
        ("sam", SAM.to_string(), "SamPass12345!"),
        ("mina", mina, "mina-Pass-12345!"),
    ];
    for (who, auth, password) in &people {
        for ask in lists.iter().chain(&by_id) {
            let reply = rest(app, auth, ask).await;
            assert!(!shows(&reply), "{who} {ask}: {}", reply.body);
        }
        for ask in by_id.iter().take(5).chain(&files) {
            let reply = rest(app, auth, ask).await;
            let refused = reply.status != StatusCode::OK || reply.sub()["status"] == "failed";
            assert!(refused, "{who} {ask}: {} {}", reply.status, reply.body);
        }
        let native = native_songs(app, who, password).await;
        assert!(
            native.contains("Main Song"),
            "{who} reads the native list: {native}"
        );
        assert!(!native.contains("Chapter One"), "{who}: {native}");
    }

    h.save_account("sam", json!({ "libraryIds": [1, id] })).await;
    h.set_shared("mina", SharedLibraries::Ids(vec![1, id])).await;
    for (who, auth, password) in &people {
        for ask in [
            "search3?query=Chapter".to_string(),
            format!("getPlaylist?id={playlist}"),
            format!("getSong?id={chapter}"),
        ] {
            let reply = rest(app, auth, &ask).await;
            assert!(shows(&reply), "{who} may now: {ask} {}", reply.body);
        }
        let reply = rest(app, auth, &files[0]).await;
        assert_eq!(reply.status, StatusCode::OK, "{who} plays it now");
        assert!(reply.body.is_null(), "{who} gets audio: {}", reply.body);
        let native = native_songs(app, who, password).await;
        assert!(native.contains("Chapter One"), "{who} now: {native}");
    }
    h.shutdown().await;
}

/// The native song list as `who` reads it after signing in there.
async fn native_songs(app: &App, who: &str, password: &str) -> String {
    let signed = call(
        app,
        Method::POST,
        "/auth/login",
        Some(json!({ "username": who, "password": password })),
    )
    .await;
    let token = signed.body["token"].as_str().expect("a token").to_string();
    let request = Request::builder()
        .uri("/api/song?_start=0&_end=50")
        .header("x-nd-authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("answer");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.expect("body").to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn a_member_who_sees_every_shared_library_does_not_count_as_seeing_one_for_admins() {
    let h = Harness::start_with_family().await;
    h.add_member("mina", None).await;
    let id = h.add_books(false).await;
    h.state.library_index.refresh().await.expect("the index is read");
    let index = &h.state.library_index;
    let mut mina = h.state.family_store.member("mina").expect("mina");
    assert!(index.member_sees(&mina, Some(1)));
    assert!(!index.member_sees(&mina, Some(id)));
    mina.shared_libraries = SharedLibraries::Ids(vec![id]);
    assert!(index.member_sees(&mina, Some(id)));
    h.shutdown().await;
}

#[tokio::test]
async fn in_navidrome_mode_no_library_is_added_here() {
    let h = Harness::start().await;
    let mut settings = (*h.state.settings.current()).clone();
    settings.server.mode = ServerMode::Navidrome;
    let state = AppState::for_tests_with(settings, TestServices::default());
    let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
    let refused = call(
        &app,
        Method::POST,
        "/api/admin/libraries",
        Some(json!({ "name": "Audiobooks", "path": h.books, "everyone": false })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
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
