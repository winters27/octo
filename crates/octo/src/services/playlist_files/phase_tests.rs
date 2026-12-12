//! Playlist files in a real music folder, indexed by Octo's own library, imported by the playlist
//! step and read through the Subsonic routes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use http_body_util::BodyExt;
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::{HELD_NO_ADMIN, HELD_OFF, PlaylistFiles, StepReport};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test&f=json";
const LISTENER: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=test&f=json";

fn write_mp3(path: &Path, title: &str, artist: &str, album: &str, genre: &str) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("the mp3");
    let mut file = TagFile::open(path).expect("its tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_genres(&[genre.to_string()]);
    file.save_fixture().expect("saved");
}

struct Harness {
    _temp: TempDir,
    music: PathBuf,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    files: PlaylistFiles,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Harness {
    async fn start(admin: bool) -> Harness {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        std::fs::create_dir_all(&config).expect("config");
        write_mp3(
            &music.join("Artist A/Album X/01 - One.mp3"),
            "One",
            "Artist A",
            "Album X",
            "Rock",
        );
        write_mp3(
            &music.join("Artist A/Album X/02 - Two.mp3"),
            "Two",
            "Artist A",
            "Album X",
            "Rock",
        );
        write_mp3(
            &music.join("Artist B/Album Y/01 - Three.mp3"),
            "Three",
            "Artist B",
            "Album Y",
            "Jazz",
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
        if admin {
            state
                .accounts
                .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
                .await
                .expect("the owner");
        }
        state
            .accounts
            .create_user(CreateUserInput {
                username: "listener".to_string(),
                password: "ListenerPass123!".to_string(),
                display_name: "Listener".to_string(),
                email: "listener@octo.local".to_string(),
                is_admin: false,
                roles: UserRoles {
                    playlist_role: true,
                    stream_role: true,
                    ..UserRoles::default()
                },
                library_ids: vec![1],
            })
            .await
            .expect("the listener");
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        let harness = Harness {
            files: PlaylistFiles::new(
                Arc::clone(&state.own_library),
                Arc::clone(&state.user_data),
                Arc::clone(&state.accounts),
                Arc::clone(&state.settings),
            ),
            app: build_with((*state).clone(), app_routes(&StaticAssets::default())),
            _temp: temp,
            music,
            state,
            stop,
            runner: Some(runner),
        };
        harness.scanned(3).await;
        harness
    }

    async fn scanned(&self, songs: u64) {
        tokio::time::timeout(
            Duration::from_secs(30),
            self.state
                .own_library
                .state()
                .wait_for(|now| now.counts.present >= songs && now.pass.is_none()),
        )
        .await
        .expect("the scan finishes");
    }

    /// Runs one more pass over the music folder after everything written so far, and waits for it.
    async fn rescan(&self) {
        let cell = self.state.own_library.state();
        let mark = |now: &crate::services::own_library::state::LibraryState| {
            now.last_pass.as_ref().map(|end| (end.lib, end.pass))
        };
        let before = tokio::time::timeout(Duration::from_secs(30), cell.wait_for(|now| now.pass.is_none()))
            .await
            .expect("no pass runs");
        let before = mark(&before);
        self.state.own_library.scan(false).expect("a pass starts");
        tokio::time::timeout(
            Duration::from_secs(30),
            cell.wait_for(|now| now.pass.is_none() && mark(now) != before),
        )
        .await
        .expect("the pass finishes");
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.music.join(rel);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder");
        std::fs::write(&path, text).expect("the playlist file");
        path
    }

    fn abs(&self, rel: &str) -> String {
        self.music.join(rel).to_string_lossy().replace('\\', "/")
    }

    async fn get(&self, uri: &str) -> Value {
        let request = Request::builder().uri(uri).body(Body::empty()).expect("request");
        let response = self.app.clone().oneshot(request).await.expect("answer");
        let body = response.into_body().collect().await.expect("body").to_bytes();
        let parsed: Value = serde_json::from_slice(&body).expect("json");
        parsed["subsonic-response"].clone()
    }

    async fn step(&self) -> StepReport {
        self.files.run_once().await
    }

    /// The playlist named `name` the owner sees, with its songs' titles in order.
    async fn playlist(&self, auth: &str, name: &str) -> Option<(Value, Vec<String>)> {
        let list = self.get(&format!("/rest/getPlaylists?{auth}")).await;
        let found = list["playlists"]["playlist"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .find(|playlist| playlist["name"] == name)?;
        let id = found["id"].as_str().expect("an id").to_string();
        let detail = self.get(&format!("/rest/getPlaylist?{auth}&id={id}")).await;
        let titles = detail["playlist"]["entry"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|song| song["title"].as_str().unwrap_or_default().to_string())
            .collect();
        Some((detail["playlist"].clone(), titles))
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

fn road_trip(music_abs: &str) -> String {
    format!(
        "#EXTM3U\n#PLAYLIST:Road Trip\n#EXTINF:30,Artist B - Three\n../Artist B/Album Y/01 - Three.mp3\n\
         {music_abs}/Artist A/Album X/01 - One.mp3\r\n../artist a/album x/02 - two.mp3\n\
         ../Missing/Gone.mp3\n/elsewhere/x.mp3\ncover.jpg\n../Artist B/Album Y/01 - Three.mp3\n"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_m3u_in_the_music_folder_becomes_a_read_only_playlist_of_the_first_admin() {
    let harness = Harness::start(true).await;
    let music_abs = harness.abs("");
    harness.write("Playlists/Road.m3u", &road_trip(music_abs.trim_end_matches('/')));
    harness.write("Playlists/.hidden.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.rescan().await;

    let report = harness.step().await;
    assert_eq!(report.held, None);
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(
        report
            .not_found
            .iter()
            .map(|(_, entry)| entry.as_str())
            .collect::<Vec<_>>(),
        ["../Missing/Gone.mp3", "/elsewhere/x.mp3"]
    );

    let (playlist, titles) = harness.playlist(OWNER, "Road Trip").await.expect("the playlist");
    assert_eq!(titles, ["Three", "One", "Two", "Three"]);
    assert_eq!(playlist["owner"], "owner");
    assert_eq!(playlist["comment"], "Auto-imported from 'Road.m3u'");
    assert_eq!(playlist["public"], false);
    assert!(harness.playlist(OWNER, "hidden").await.is_none());
    assert!(harness.playlist(LISTENER, "Road Trip").await.is_none());

    let id = playlist["id"].as_str().expect("an id").to_string();
    let song = harness.get(&format!("/rest/getPlaylist?{OWNER}&id={id}")).await["playlist"]["entry"][1]["id"]
        .as_str()
        .expect("a song")
        .to_string();
    let added = harness
        .get(&format!(
            "/rest/updatePlaylist?{OWNER}&playlistId={id}&songIdToAdd={song}"
        ))
        .await;
    assert_eq!(added["status"], "failed", "{added}");
    assert_eq!(added["error"]["message"], super::super::store::SYNCED_WORDS);
    let removed = harness
        .get(&format!(
            "/rest/updatePlaylist?{OWNER}&playlistId={id}&songIndexToRemove=0"
        ))
        .await;
    assert_eq!(removed["status"], "failed", "{removed}");
    let replaced = harness
        .get(&format!(
            "/rest/createPlaylist?{OWNER}&playlistId={id}&songId={song}"
        ))
        .await;
    assert_eq!(replaced["status"], "failed", "{replaced}");
    let renamed = harness
        .get(&format!(
            "/rest/updatePlaylist?{OWNER}&playlistId={id}&name=Long%20Drive&public=true"
        ))
        .await;
    assert_eq!(renamed["status"], "ok", "{renamed}");
    let (_, titles) = harness.playlist(OWNER, "Long Drive").await.expect("renamed");
    assert_eq!(titles, ["Three", "One", "Two", "Three"]);
    assert!(harness.playlist(LISTENER, "Long Drive").await.is_some());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_file_refills_its_playlist_and_new_songs_join_on_the_next_step() {
    let harness = Harness::start(true).await;
    harness.write(
        "Playlists/Mix.m3u8",
        "../Artist A/Album X/01 - One.mp3\n../New/Four.mp3\n",
    );
    harness.rescan().await;
    assert_eq!(harness.step().await.added.len(), 1);
    let renamed_id = harness.playlist(OWNER, "Mix").await.expect("made").0["id"]
        .as_str()
        .expect("an id")
        .to_string();
    harness
        .get(&format!(
            "/rest/updatePlaylist?{OWNER}&playlistId={renamed_id}&name=My%20Mix"
        ))
        .await;
    let quiet = harness.step().await;
    assert!(quiet.added.is_empty() && quiet.updated.is_empty(), "{quiet:?}");

    write_mp3(
        &harness.music.join("New/Four.mp3"),
        "Four",
        "Artist C",
        "Album Z",
        "Pop",
    );
    harness.rescan().await;
    harness.scanned(4).await;
    assert_eq!(harness.step().await.updated, std::slice::from_ref(&renamed_id));
    let (_, titles) = harness.playlist(OWNER, "My Mix").await.expect("kept its name");
    assert_eq!(titles, ["One", "Four"]);

    harness.write(
        "Playlists/Mix.m3u8",
        "#PLAYLIST:Ignored Later\n../Artist B/Album Y/01 - Three.mp3\n",
    );
    assert_eq!(harness.step().await.updated, std::slice::from_ref(&renamed_id));
    let (_, titles) = harness.playlist(OWNER, "My Mix").await.expect("kept its name");
    assert_eq!(titles, ["Three"]);

    std::fs::remove_file(harness.music.join("Playlists/Mix.m3u8")).expect("removed");
    harness.step().await;
    let (_, titles) = harness
        .playlist(OWNER, "My Mix")
        .await
        .expect("a removed file keeps its playlist");
    assert_eq!(titles, ["Three"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_playlist_comes_back_only_when_its_file_changes() {
    let harness = Harness::start(true).await;
    harness.write("Lists/Keep.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.rescan().await;
    harness.step().await;
    let id = harness.playlist(OWNER, "Keep").await.expect("made").0["id"]
        .as_str()
        .expect("an id")
        .to_string();
    let deleted = harness
        .get(&format!("/rest/deletePlaylist?{OWNER}&id={id}"))
        .await;
    assert_eq!(deleted["status"], "ok", "{deleted}");
    harness.step().await;
    assert!(harness.playlist(OWNER, "Keep").await.is_none());
    harness.write("Lists/Keep.m3u", "#EXTM3U\n../Artist A/Album X/02 - Two.mp3\n");
    assert_eq!(harness.step().await.added.len(), 1);
    let (_, titles) = harness.playlist(OWNER, "Keep").await.expect("back");
    assert_eq!(titles, ["Two"]);
    harness.shutdown().await;
}

async fn file_rows(harness: &Harness) -> std::collections::HashMap<String, super::super::store::FileRow> {
    super::super::store::load(harness.state.user_data.store())
        .await
        .expect("the rows")
        .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unchanged_file_with_a_miss_is_read_again_quietly_and_cheaply() {
    let harness = Harness::start(true).await;
    harness.write(
        "Playlists/A.m3u",
        "../Artist A/Album X/01 - One.mp3\n../Gone/A.mp3\n",
    );
    harness.write(
        "Playlists/B.m3u",
        "../Artist B/Album Y/01 - Three.mp3\n../Gone/B.mp3\n",
    );
    harness.write("Playlists/C.m3u", "../Artist A/Album X/02 - Two.mp3\n");
    harness.rescan().await;
    let first = harness.step().await;
    assert_eq!(first.added.len(), 3, "{first:?}");
    assert_eq!(first.not_found.len(), 2, "{first:?}");
    assert_eq!(first.folded_builds, 1, "one map for both files with a miss");

    let marked = "2000-01-01T00:00:00Z";
    harness
        .state
        .user_data
        .store()
        .ensure_open()
        .await
        .expect("open")
        .write(move |tx| {
            tx.execute("UPDATE playlist_file SET updated_utc = ?1", [marked])?;
            Ok(())
        })
        .await
        .expect("marked");
    let before = file_rows(&harness).await;
    for _ in 0..2 {
        harness.files.forget_commits().await;
        let again = harness.step().await;
        assert!(again.not_found.is_empty(), "each miss is named once: {again:?}");
        let mut still = again.still_missing.clone();
        still.sort();
        assert_eq!(
            still,
            [
                (harness.abs("Playlists/A.m3u"), 1),
                (harness.abs("Playlists/B.m3u"), 1)
            ],
            "only the files with a miss are read again"
        );
        assert_eq!(again.folded_builds, 1, "{again:?}");
        assert!(again.added.is_empty() && again.updated.is_empty(), "{again:?}");
    }
    let after = file_rows(&harness).await;
    assert_eq!(after, before, "an unchanged read writes nothing");
    assert!(after.values().all(|row| row.updated_utc == marked));
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_goes_once_its_file_and_playlist_are_both_gone() {
    let harness = Harness::start(true).await;
    harness.write("Lists/Gone.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.write("Lists/Kept.m3u", "../Artist A/Album X/02 - Two.mp3\n");
    harness.rescan().await;
    assert_eq!(harness.step().await.added.len(), 2);
    let id = harness.playlist(OWNER, "Gone").await.expect("made").0["id"]
        .as_str()
        .expect("an id")
        .to_string();
    let deleted = harness
        .get(&format!("/rest/deletePlaylist?{OWNER}&id={id}"))
        .await;
    assert_eq!(deleted["status"], "ok", "{deleted}");
    assert_eq!(harness.step().await.forgotten, 0, "the file is still there");
    std::fs::remove_file(harness.music.join("Lists/Gone.m3u")).expect("removed");
    std::fs::remove_file(harness.music.join("Lists/Kept.m3u")).expect("removed");
    assert_eq!(harness.step().await.forgotten, 1);
    let rows = file_rows(&harness).await;
    assert!(!rows.contains_key(&harness.abs("Lists/Gone.m3u")), "{rows:?}");
    assert!(
        rows.contains_key(&harness.abs("Lists/Kept.m3u")),
        "a playlist still there keeps its row"
    );
    assert!(harness.playlist(OWNER, "Kept").await.is_some());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_m3u_over_5_mb_is_refused_once_until_it_changes() {
    let harness = Harness::start(true).await;
    let padding = "#".repeat(usize::try_from(super::M3U_MAX_BYTES).expect("fits"));
    harness.write(
        "Playlists/Huge.m3u",
        &format!("{padding}\n../Artist A/Album X/01 - One.mp3\n"),
    );
    harness.rescan().await;
    let first = harness.step().await;
    assert_eq!(first.failed.len(), 1, "{first:?}");
    assert_eq!(first.failed[0].0, harness.abs("Playlists/Huge.m3u"));
    assert!(first.failed[0].1.contains("5 MB"), "{first:?}");
    assert!(harness.playlist(OWNER, "Huge").await.is_none());
    harness.files.forget_commits().await;
    assert!(harness.step().await.failed.is_empty(), "refused once");

    harness.write("Playlists/Huge.m3u", "../Artist A/Album X/01 - One.mp3\n");
    assert_eq!(harness.step().await.added.len(), 1);
    let (_, titles) = harness
        .playlist(OWNER, "Huge")
        .await
        .expect("read once it shrank");
    assert_eq!(titles, ["One"]);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_follow_navidromes_names() {
    let harness = Harness::start(true).await;
    harness.write("Playlists/A.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.write("Other/B.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.rescan().await;

    let mut off = (*harness.state.settings.current()).clone();
    off.own_library.auto_import_playlists = false;
    harness.state.settings.set(off.clone());
    assert_eq!(harness.step().await.held, Some(HELD_OFF));
    assert!(harness.playlist(OWNER, "A").await.is_none());

    let mut only = off;
    only.own_library.auto_import_playlists = true;
    only.own_library.playlists_path = "Playlists".to_string();
    only.own_library.default_playlist_public_visibility = true;
    harness.state.settings.set(only);
    harness.step().await;
    let (playlist, _) = harness.playlist(OWNER, "A").await.expect("from Playlists");
    assert_eq!(playlist["public"], true);
    assert!(harness.playlist(OWNER, "B").await.is_none());

    let bound: octo_core::settings::OwnLibrarySettings = serde_json::from_str(
        r#"{"AutoImportPlaylists":false,"PlaylistsPath":"Lists/**","DefaultPlaylistPublicVisibility":true}"#,
    )
    .expect("binds");
    assert!(!bound.auto_import_playlists);
    assert_eq!(bound.playlists_path, "Lists/**");
    assert!(bound.default_playlist_public_visibility);
    assert!(octo_core::settings::OwnLibrarySettings::default().auto_import_playlists);
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_no_admin_the_import_waits_for_one() {
    let harness = Harness::start(false).await;
    harness.write("Playlists/A.m3u", "../Artist A/Album X/01 - One.mp3\n");
    harness.rescan().await;
    assert_eq!(harness.step().await.held, Some(HELD_NO_ADMIN));
    harness
        .state
        .accounts
        .create_user(CreateUserInput {
            username: "owner".to_string(),
            password: "OwnerPass123!".to_string(),
            display_name: "Owner".to_string(),
            email: "owner@octo.local".to_string(),
            is_admin: true,
            roles: UserRoles {
                playlist_role: true,
                stream_role: true,
                ..UserRoles::default()
            },
            library_ids: vec![1],
        })
        .await
        .expect("an admin joins later");
    assert_eq!(harness.step().await.added.len(), 1);
    assert!(harness.playlist(OWNER, "A").await.is_some());
    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_nsp_becomes_a_smart_playlist_and_can_name_an_m3u_by_its_path() {
    let harness = Harness::start(true).await;
    harness.write(
        "Playlists/Road.m3u",
        "../Artist A/Album X/02 - Two.mp3\n../Artist B/Album Y/01 - Three.mp3\n",
    );
    harness.write(
        "Playlists/Jazz.nsp",
        r#"{"name": "Jazz Picks", "comment": "From a file", "all": [{"is": {"genre": "Jazz"}}], "sort": "title"}"#,
    );
    let road = harness.abs("Playlists/Road.m3u");
    harness.write(
        "Playlists/Rock On Road.nsp",
        &format!(
            r#"// songs from Road that rock
            {{"all": [{{"inPlaylist": {{"path": "{road}"}}}}, {{"is": {{"genre": "Rock"}}}}]}}"#
        ),
    );
    harness.write(
        "Playlists/Broken.nsp",
        r#"{"all": [{"contains": {"year": 1999}}]}"#,
    );
    harness.rescan().await;
    let report = harness.step().await;
    assert_eq!(report.added.len(), 3, "{report:?}");
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(report.failed[0].1.contains("'year'"), "{report:?}");

    let (jazz, titles) = harness
        .playlist(OWNER, "Jazz Picks")
        .await
        .expect("the smart playlist");
    assert_eq!(titles, ["Three"]);
    assert_eq!(jazz["comment"], "From a file");
    let (_, titles) = harness
        .playlist(OWNER, "Rock On Road")
        .await
        .expect("bound by path");
    assert_eq!(titles, ["Two"]);

    let id = jazz["id"].as_str().expect("an id").to_string();
    let edited = harness
        .get(&format!(
            "/rest/updatePlaylist?{OWNER}&playlistId={id}&songIdToAdd=x"
        ))
        .await;
    assert_eq!(edited["status"], "failed", "{edited}");

    harness.write(
        "Playlists/Jazz.nsp",
        r#"{"name": "Renamed In File", "all": [{"is": {"genre": "Rock"}}], "sort": "-title"}"#,
    );
    let changed = harness.step().await;
    assert_eq!(changed.updated, std::slice::from_ref(&id), "{changed:?}");
    let (_, titles) = harness
        .playlist(OWNER, "Jazz Picks")
        .await
        .expect("keeps its name");
    assert_eq!(titles, ["Two", "One"]);
    harness.shutdown().await;
}
