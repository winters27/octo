//! `LibraryApi` over Octo's own library and over Navidrome's: positions, proof of a file, and
//! playlists of every owner.

use std::path::PathBuf;
use std::sync::Arc;

use octo_core::common::Clock;
use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
use octo_library::LibPath;
use octo_store::Store;
use rusqlite::params;
use wiremock::matchers::{body_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::library_api::{LibraryApi, LibraryApiSlot, LibraryKind, NavidromeLibraryApi};
use super::navidrome_playlist_api::NavidromePlaylistApi;
use super::own_library_api::{OwnLibraryApi, OwnLibraryParts};
use crate::services::accounts::{AccountService, CreateUserInput, UserRoles};
use crate::services::common::MusicFolder;
use crate::services::own_library::{meta, schema};
use crate::services::subsonic::NavidromeIdentityService;
use crate::services::user_data::{ItemType, UserDataService};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    library: Store,
    user_data: Arc<UserDataService>,
    accounts: Arc<AccountService>,
    settings: Arc<SettingsStore>,
    api: Arc<dyn LibraryApi>,
}

async fn person(accounts: &AccountService, name: &str, admin: bool) {
    accounts
        .create_user(CreateUserInput {
            username: name.to_string(),
            password: "ApiPass123".to_string(),
            display_name: name.to_string(),
            email: format!("{name}@example.com"),
            is_admin: admin,
            roles: UserRoles::default(),
            library_ids: vec![1],
        })
        .await
        .expect("an account");
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("music");
    std::fs::create_dir_all(&root).expect("music folder");
    let library = Store::open(dir.path().join("library.db"), schema::schema()).expect("library.db");
    library.opened().await.expect("library.db opens");
    let row_root = root.clone();
    library
        .write(move |tx| {
            meta::create_library(tx, "Music", &row_root, 1, &LibPath::root(), 1_000)?;
            Ok(())
        })
        .await
        .expect("the library row");
    let user_data = UserDataService::new(dir.path(), Clock::system());
    user_data.open_store().await.expect("userdata.db");
    let accounts = AccountService::new(dir.path(), Clock::system());
    person(&accounts, "amy", true).await;
    person(&accounts, "lee", false).await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        server: octo_core::settings::ServerSettings {
            mode: octo_core::settings::ServerMode::Octo,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.fix_startup_mode();
    settings.set_keeper_name(Some("amy".to_string()));
    let music_folder = MusicFolder::new(&settings);
    music_folder.set_for_tests(&root);
    let source = library.clone();
    let api: Arc<dyn LibraryApi> = Arc::new(OwnLibraryApi::new(OwnLibraryParts {
        library: Arc::new(move || Box::pin(std::future::ready(Some(source.clone())))),
        user_data: Arc::clone(&user_data),
        accounts: Arc::clone(&accounts),
        settings: Arc::clone(&settings),
        music_folder,
    }));
    Fixture {
        _dir: dir,
        root,
        library,
        user_data,
        accounts,
        settings,
        api,
    }
}

/// The modification time `library.db` keeps for a file, read the way the scanner reads it.
fn mtime_ns(path: &std::path::Path) -> i64 {
    let metadata = std::fs::metadata(path).expect("the file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec()
    }
    #[cfg(not(unix))]
    {
        metadata
            .modified()
            .expect("mtime")
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos() as i64
    }
}

impl Fixture {
    /// A present song with a file on disk whose size and time the row holds.
    async fn song(&self, id: &str, rel: &str, bytes: &[u8]) -> PathBuf {
        let file = self.root.join(rel);
        std::fs::write(&file, bytes).expect("the song file");
        let (size, mtime) = (bytes.len() as i64, mtime_ns(&file));
        let (id, rel) = (id.to_string(), rel.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, size, mtime_ns, title,
                         artist, album, suffix, duration, birth_utc, created_utc, created_source, updated_utc)
                     VALUES (?1, 'minted', 1, ?2, ?2, ?3, ?4, ?1, 'Artist', 'Album', 'flac', 61.4,
                         1000, 1000, 'first-sight', 1000)",
                    params![id, rel.as_bytes(), size, mtime],
                )?;
                Ok(())
            })
            .await
            .expect("the song row");
        file
    }

    /// A song the library lost: no path.
    async fn missing(&self, id: &str, rel: &str) {
        let (id, rel) = (id.to_string(), rel.to_string());
        self.library
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO song (id, id_source, lib, last_rel_path, missing_since, title, birth_utc,
                         created_utc, created_source, updated_utc)
                     VALUES (?1, 'minted', 1, ?2, 2000, ?1, 1000, 1000, 'first-sight', 1000)",
                    params![id, rel.as_bytes()],
                )?;
                Ok(())
            })
            .await
            .expect("the missing row");
    }

    async fn order(&self, playlist: &str) -> Vec<String> {
        self.api
            .read_all_tracks(playlist)
            .await
            .expect("readable")
            .expect("the playlist")
            .into_iter()
            .map(|t| t.media_file_id)
            .collect()
    }
}

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[tokio::test]
async fn own_playlist_positions_count_from_one_and_swap_entry_keeps_the_place() {
    let f = fixture().await;
    for id in ["a", "b", "c", "d"] {
        f.song(id, &format!("{id}.flac"), b"song").await;
    }
    let list = f
        .api
        .create_playlist("Keep", Some(""))
        .await
        .expect("created")
        .expect("an id");
    assert!(f.api.give_to(&list, "lee").await);
    assert_eq!(f.api.add_tracks(&list, &ids(&["a", "b", "c"])).await, Ok(true));
    let tracks = f.api.read_all_tracks(&list).await.expect("read").expect("list");
    let positions: Vec<&str> = tracks.iter().map(|t| t.position.as_str()).collect();
    assert_eq!(positions, ["1", "2", "3"]);

    // What `swap_entry` sends: add at the end, move the last up to 2, remove what is now 3.
    assert_eq!(f.api.add_tracks(&list, &ids(&["d"])).await, Ok(true));
    assert_eq!(f.api.move_track(&list, 4, 2).await, Ok(true));
    assert_eq!(f.order(&list).await, ids(&["a", "d", "b", "c"]));
    assert_eq!(f.api.remove_positions(&list, &ids(&["3"])).await, Ok(true));
    assert_eq!(f.order(&list).await, ids(&["a", "d", "c"]), "d took b's place");

    // A move down ends at the position named, as Navidrome's reorder does.
    assert_eq!(f.api.move_track(&list, 1, 3).await, Ok(true));
    assert_eq!(f.order(&list).await, ids(&["d", "c", "a"]));

    for bad in [ids(&["0"]), ids(&["4"]), ids(&["x"])] {
        assert_eq!(f.api.remove_positions(&list, &bad).await, Ok(false), "{bad:?}");
    }
    assert_eq!(f.api.move_track(&list, 0, 1).await, Ok(false));
    assert_eq!(
        f.order(&list).await,
        ids(&["d", "c", "a"]),
        "refusals change nothing"
    );
}

#[tokio::test]
async fn navidrome_positions_go_out_as_they_came_in() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth/login"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "token": "jwt", "isAdmin": true, "username": "admin",
        })))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/api/playlist/p1/tracks/4"))
        .and(body_json(serde_json::json!({ "insert_before": "2" })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/playlist/p1/tracks"))
        .and(query_param("id", "3"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            admin_username: Some("admin".into()),
            admin_password: Some("pw".into()),
            ..Default::default()
        },
        ..Default::default()
    }));
    let http = crate::services::http_client_factory::default_client();
    let identity = NavidromeIdentityService::new(Arc::clone(&settings), http.clone());
    let api =
        NavidromeLibraryApi::playlists_only(Arc::new(NavidromePlaylistApi::new(http, identity, settings)));
    assert_eq!(api.kind(), LibraryKind::Navidrome);
    assert_eq!(api.move_track("p1", 4, 2).await, Ok(true));
    assert_eq!(api.remove_positions("p1", &ids(&["3"])).await, Ok(true));
}

#[tokio::test]
async fn shows_at_waits_for_the_row_to_hold_the_new_size_and_time() {
    let f = fixture().await;
    let file = f.song("s1", "one.flac", b"old bytes").await;
    let full = file.to_string_lossy().into_owned();
    assert!(f.api.shows_at("s1", &full).await);
    assert!(f.api.resolve("s1").await.is_some());

    // The same path, a new file, before the library reads it again.
    std::fs::write(&file, b"new bytes, longer").expect("replaced");
    assert!(
        !f.api.shows_at("s1", &full).await,
        "the row still holds the old file"
    );
    assert_eq!(f.api.answers_at("s1", &full).await, Some(false));
    assert!(f.api.find_id_by_path("Artist", "s1", &full).await.is_none());

    // The library reads it: size and time match again.
    let (size, mtime) = (17i64, mtime_ns(&file));
    f.library
        .write(move |tx| {
            tx.execute(
                "UPDATE song SET size = ?1, mtime_ns = ?2 WHERE id = 's1'",
                params![size, mtime],
            )?;
            Ok(())
        })
        .await
        .expect("rescanned");
    assert!(f.api.shows_at("s1", &full).await);
    assert_eq!(
        f.api.find_id_by_path("Artist", "s1", &full).await.as_deref(),
        Some("s1")
    );

    f.missing("gone", "gone.flac").await;
    let gone = f.root.join("gone.flac").to_string_lossy().into_owned();
    assert_eq!(
        f.api.answers_at("gone", &gone).await,
        Some(false),
        "a missing row is never shown"
    );
    assert_eq!(f.api.answers_at("nobody", &full).await, Some(false));
}

#[tokio::test]
async fn private_playlists_of_every_listener_are_listed_and_editable() {
    let f = fixture().await;
    f.song("a", "a.flac", b"song").await;
    let remove = f
        .user_data
        .store()
        .create_playlist_for("lee", "Remove", "", "2026-12-07T00:00:00Z")
        .await
        .expect("lee's playlist");
    f.user_data
        .store()
        .create_playlist_for("amy", "Duplicates", "", "2026-12-07T00:00:00Z")
        .await
        .expect("amy's playlist");
    let kinds = f.api.list_playlist_kinds().await.expect("readable");
    let lee: Vec<_> = kinds.iter().filter(|k| k.owner == "lee").collect();
    assert_eq!(lee.len(), 1, "a listener's private playlist is listed");
    assert!(lee[0].editable());
    assert_eq!(f.api.list_playlists().await.len(), 2);
    assert_eq!(f.api.add_tracks(&remove.id, &ids(&["a"])).await, Ok(true));
    assert_eq!(f.order(&remove.id).await, ids(&["a"]));
    assert!(
        !f.api.give_to(&remove.id, "nobody").await,
        "only an account can own it"
    );
}

#[tokio::test]
async fn track_facts_list_missing_songs_and_marks_are_the_keepers() {
    let f = fixture().await;
    f.song("a", "a.flac", b"song").await;
    f.missing("m", "m.flac").await;
    let list = f
        .api
        .create_playlist("Mixed", None)
        .await
        .expect("made")
        .expect("id");
    f.api
        .add_tracks(&list, &ids(&["a", "m", "unknown"]))
        .await
        .expect("added");
    let facts = f.api.read_track_facts(&list).await.expect("read").expect("list");
    let missing: Vec<bool> = facts.iter().map(|t| t.missing).collect();
    assert_eq!(missing, [false, true, true]);
    assert_eq!(facts[0].seconds, Some(61));

    assert!(f.api.set_admin_rating("a", 4).await);
    assert!(f.api.set_admin_starred("a", true).await);
    let marks = f.api.song_marks("a").await.expect("marks");
    assert!(marks.starred);
    assert_eq!(marks.rating, 4);
    let amy = f
        .user_data
        .get_annotation("amy", ItemType::Song, "a")
        .await
        .expect("read")
        .expect("amy's row");
    assert_eq!(amy.rating, 4, "the admin's marks are the keeper's");
    assert!(f.settings.marks_admin().is_some());
    let _ = &f.accounts;
}

#[tokio::test]
async fn an_old_id_resolves_through_its_alias() {
    let f = fixture().await;
    f.song("live", "live.flac", b"song").await;
    f.library
        .write(|tx| {
            tx.execute(
                "INSERT INTO song_alias (id, sk) SELECT 'navidrome-old', sk FROM song WHERE id = 'live'",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("an alias");
    let found = f.api.resolve("navidrome-old").await.expect("resolves");
    assert_eq!(found.navidrome_id, "live");
    assert_eq!(
        f.api.song_tags("navidrome-old").await.map(|t| t.0).as_deref(),
        Some("live")
    );
}

#[tokio::test]
async fn an_empty_slot_answers_not_open_and_never_waits() {
    let slot = LibraryApiSlot::new(LibraryKind::Octo);
    assert!(!slot.is_filled());
    assert!(slot.list_playlists().await.is_empty());
    assert_eq!(
        slot.read_all_tracks("p").await,
        Err(super::library_api::NOT_OPEN.to_string())
    );
    let (failure, deep) = slot.list_all_songs().await.expect_err("not open");
    assert!(!deep);
    assert!(matches!(
        failure.kind,
        super::navidrome_song_walk::FailureKind::Unreadable(_)
    ));
    let f = fixture().await;
    f.song("a", "a.flac", b"song").await;
    assert!(slot.fill(Arc::clone(&f.api)));
    assert!(!slot.fill(Arc::clone(&f.api)), "the first fill stays");
    assert_eq!(slot.list_all_songs().await.expect("walked").len(), 1);
}
