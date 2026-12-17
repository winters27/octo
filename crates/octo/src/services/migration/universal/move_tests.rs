//! Whole moves into a scanned library, from what real servers wrote for the same eight songs.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use octo_core::settings::{AppSettings, ServerMode};
use octo_gate_ticket::Guarded;
use octo_media::tags::TagFile;
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{inspect_universal, reconcile_unbound_tracks_with, run_universal_migration};
use crate::app::{AppState, TestServices};
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::migration::binder::reconcile_pending_source_aliases;
use crate::services::migration::model::{
    PersonMove, SourceFilePayload, SourceKind, UniversalInspectRequest, UniversalInspectResponse,
    UniversalRunReport, UniversalRunRequest,
};
use crate::services::user_data::{ItemType, PlaylistRecord, UserAnnotation};

const SONGS: [(&str, &str, &str, &str, u32, usize); 8] = [
    (
        "Alpha Artist/First Album/01 Opening.mp3",
        "Opening",
        "Alpha Artist",
        "First Album",
        1,
        41,
    ),
    (
        "Alpha Artist/First Album/02 Middle Song.mp3",
        "Middle Song",
        "Alpha Artist",
        "First Album",
        2,
        42,
    ),
    (
        "Alpha Artist/First Album/03 Closing.mp3",
        "Closing",
        "Alpha Artist",
        "First Album",
        3,
        43,
    ),
    (
        "Beta Band/Second Wind/01 Windy.mp3",
        "Windy",
        "Beta Band",
        "Second Wind",
        1,
        44,
    ),
    (
        "Beta Band/Second Wind/02 Calm.mp3",
        "Calm",
        "Beta Band",
        "Second Wind",
        2,
        45,
    ),
    ("Delta/Lonely/01 Solo.mp3", "Solo", "Delta", "Lonely", 1, 48),
    (
        "Gämma & Co/Über Alles Gut/01 Lied Eins.mp3",
        "Lied Eins",
        "Gämma & Co",
        "Über Alles Gut",
        1,
        46,
    ),
    (
        "Gämma & Co/Über Alles Gut/02 Lied Zwei.mp3",
        "Lied Zwei",
        "Gämma & Co",
        "Über Alles Gut",
        2,
        47,
    ),
];
const OPENING_ADDED_MS: i64 = 1_551_675_967_000;

/// Silent MPEG-1 Layer III frames of the given length, tagged.
fn write_song(
    root: &Path,
    (path, title, artist, album, number, seconds): (&str, &str, &str, &str, u32, usize),
) {
    const FRAME: usize = 417;
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("an album folder")).expect("create the album folder");
    let frames = seconds * 44_100 / 1_152;
    let mut bytes = vec![0u8; FRAME * frames];
    for frame in bytes.as_chunks_mut::<FRAME>().0 {
        frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(&path, bytes).expect("write the song");
    let mut file = TagFile::open(&path).expect("open the tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(number);
    file.save_fixture().expect("save the tags");
}

/// An Octo with the eight songs on disk, its library read or not yet.
struct Octo {
    state: Guarded<AppState>,
    dir: TempDir,
    stop: CancellationToken,
    library: Option<JoinHandle<()>>,
}

impl Octo {
    fn unread() -> Self {
        let dir = tempfile::tempdir().expect("a folder");
        let music = dir.path().join("music");
        for song in SONGS {
            write_song(&music, song);
        }
        let mut settings = AppSettings::default();
        settings.server.mode = ServerMode::Octo;
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("create the config folder");
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                config_dir: Some(config_dir),
                deezer_base_url: Some("http://127.0.0.1:1".to_string()),
                last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
                raw_settings: vec![(
                    "Library:DownloadPath".to_string(),
                    music.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        Self {
            state,
            dir,
            stop: CancellationToken::new(),
            library: None,
        }
    }

    async fn read() -> Self {
        let mut octo = Self::unread();
        octo.read_library().await;
        octo
    }

    async fn read_library(&mut self) {
        let run = Arc::clone(&self.state.own_library).run(self.stop.clone());
        self.library = Some(tokio::spawn(async move {
            let _ = run.await;
        }));
        tokio::time::timeout(
            Duration::from_secs(30),
            self.state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 8 && s.pass.is_none()),
        )
        .await
        .expect("the library is read");
    }

    async fn account(&self, username: &str, is_admin: bool) {
        self.state
            .accounts
            .create_user(CreateUserInput {
                username: username.to_string(),
                password: "TestPassword1".to_string(),
                display_name: username.to_string(),
                email: String::new(),
                is_admin,
                roles: UserRoles::default(),
                library_ids: vec![1],
            })
            .await
            .expect("create the account");
    }

    fn database(&self, name: &str, sql: &str) -> String {
        let path = self.dir.path().join(name);
        if !path.exists() {
            let conn = Connection::open(&path).expect("create the database");
            conn.pragma_update(None, "foreign_keys", false)
                .expect("take the tables in any order");
            conn.execute_batch(sql).expect("fill the database");
        }
        path.to_string_lossy().into_owned()
    }

    async fn inspect(&self, req: UniversalInspectRequest) -> UniversalInspectResponse {
        inspect_universal(&self.state, &req).await.expect("the scan")
    }

    async fn run(&self, preview: &UniversalInspectResponse, how: How<'_>) -> UniversalRunReport {
        let people = how.people.iter().map(|(source, target)| PersonMove {
            source_username: (*source).to_string(),
            target_username: (*target).to_string(),
        });
        let report = run_universal_migration(
            &self.state,
            &UniversalRunRequest {
                session_id: preview.session_id.clone(),
                target_username: how.target.map(str::to_string),
                source_username: None,
                people: people.collect(),
                selected_playlist_ids: None,
                merge_playlists: true,
                keep_highest_play_count: true,
                keep_existing_ratings: true,
                hybrid_stream_unmatched: how.keep_outside,
                acquire_missing: false,
                track_overrides: Default::default(),
                switch_to_octo_mode: false,
            },
        )
        .await
        .expect("the move");
        assert!(report.item_errors.is_empty(), "{:?}", report.item_errors);
        report
    }

    async fn ask<T: Send + 'static>(
        &self,
        sql: &'static str,
        name: &str,
        read: fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> T {
        let name = name.to_string();
        let store = self.state.own_library.live_store().expect("the library");
        store
            .read(move |conn| conn.query_row(sql, [name], read))
            .await
            .expect("one row of the library")
    }

    async fn song(&self, title: &str) -> String {
        self.ask("SELECT id FROM song WHERE title = ?1", title, |row| row.get(0))
            .await
    }

    async fn album(&self, name: &str) -> String {
        self.ask("SELECT id FROM album WHERE name = ?1", name, |row| row.get(0))
            .await
    }

    async fn artist(&self, name: &str) -> String {
        self.ask("SELECT id FROM artist WHERE name = ?1", name, |row| row.get(0))
            .await
    }

    async fn added_ms(&self, title: &str) -> i64 {
        self.ask("SELECT created_utc FROM song WHERE title = ?1", title, |row| {
            row.get(0)
        })
        .await
    }

    async fn mark(&self, user: &str, item_type: ItemType, id: &str) -> Option<UserAnnotation> {
        self.state
            .user_data
            .get_annotation(user, item_type, id)
            .await
            .expect("read the mark")
    }

    async fn song_mark(&self, user: &str, title: &str) -> UserAnnotation {
        let id = self.song(title).await;
        let mark = self.mark(user, ItemType::Song, &id).await;
        mark.unwrap_or_else(|| panic!("{user} has no mark on {title}"))
    }

    /// A person's own playlists by name, each with its songs' titles.
    async fn playlists(&self, user: &str) -> Vec<(String, bool, Vec<String>)> {
        let mut titles = std::collections::HashMap::new();
        for song in SONGS {
            titles.insert(self.song(song.1).await, song.1.to_string());
        }
        let lists: Vec<PlaylistRecord> = self
            .state
            .user_data
            .list_visible_playlists(user, Some(user))
            .await
            .expect("read the playlists");
        let mut lists: Vec<(String, bool, Vec<String>)> = lists
            .into_iter()
            .filter(|list| list.owner == user)
            .map(|list| {
                let songs = list.song_ids.iter().map(|id| titles[id].clone()).collect();
                (list.name, list.public, songs)
            })
            .collect();
        lists.sort();
        lists
    }

    /// When each of a person's own playlists was made and last changed.
    async fn playlist_days(&self, user: &str) -> Vec<String> {
        let lists = self
            .state
            .user_data
            .list_visible_playlists(user, Some(user))
            .await
            .expect("read the playlists");
        let mut days: Vec<String> = lists
            .into_iter()
            .filter(|list| list.owner == user)
            .map(|list| format!("{}: {}, {}", list.name, list.created_utc, list.updated_utc))
            .collect();
        days.sort();
        days
    }

    async fn history(&self, user: &'static str) -> Vec<(String, String)> {
        let store = self.state.user_data.live_store().expect("the user data");
        store
            .read(move |conn| {
                conn.prepare(
                    "SELECT song_id, played_utc FROM scrobble_history WHERE username = ?1 ORDER BY played_utc",
                )?
                .query_map([user], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
            })
            .await
            .expect("read the history")
    }

    async fn close(mut self) {
        self.stop.cancel();
        if let Some(library) = self.library.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), library).await;
        }
        self.state
            .own_library
            .close_after_drain(std::future::ready(()), Duration::from_secs(5))
            .await;
        self.state.accounts.close().await;
        self.state.user_data.close().await;
    }
}

#[derive(Default, Clone, Copy)]
struct How<'a> {
    people: &'a [(&'a str, &'a str)],
    target: Option<&'a str>,
    keep_outside: bool,
}

fn from_database(kind: SourceKind, db_path: String) -> UniversalInspectRequest {
    UniversalInspectRequest {
        source_kind: Some(kind),
        target_username: Some("brandon".to_string()),
        db_path: Some(db_path),
        treat_high_ratings_as_loved: true,
        ..Default::default()
    }
}

fn from_file(name: &str, content: &str) -> UniversalInspectRequest {
    UniversalInspectRequest {
        source_kind: Some(SourceKind::Spotify),
        target_username: Some("brandon".to_string()),
        files: vec![SourceFilePayload {
            name: name.to_string(),
            content_base64: base64::engine::general_purpose::STANDARD.encode(content),
        }],
        ..Default::default()
    }
}

fn list(name: &str, public: bool, songs: &[&str]) -> (String, bool, Vec<String>) {
    (
        name.to_string(),
        public,
        songs.iter().map(|song| (*song).to_string()).collect(),
    )
}

const JELLYFIN: &str = include_str!("../sources/testdata/jellyfin-10.11.sql");
const PLEX: &str = include_str!("../sources/testdata/plex-1.43.sql");

#[tokio::test]
async fn a_household_moves_in_one_run_and_everyone_keeps_their_own() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    octo.account("anna", false).await;
    let db = octo.database("jellyfin.db", JELLYFIN);
    let preview = octo
        .inspect(from_database(SourceKind::Jellyfin, db.clone()))
        .await;
    let people: Vec<(&str, usize, usize, usize, Option<&str>)> = preview
        .people
        .iter()
        .map(|p| {
            let target = p.target_username.as_deref();
            (p.name.as_str(), p.playlists, p.favorites, p.played, target)
        })
        .collect();
    assert_eq!(
        people,
        [("owner", 3, 4, 2, None), ("anna", 2, 2, 1, Some("anna"))]
    );
    assert_eq!(
        preview.match_summary.matched_total, 8,
        "{:?}",
        preview.match_summary
    );

    let everyone = How {
        people: &[("owner", "brandon"), ("anna", "anna")],
        ..Default::default()
    };
    let report = octo.run(&preview, everyone).await;
    assert_eq!(report.target_username, "brandon, anna");
    assert_eq!((report.songs_dated, report.albums_dated), (8, 4));

    let opening = octo.song_mark("brandon", "Opening").await;
    assert_eq!((opening.starred, opening.play_count), (true, 2));
    assert_eq!(opening.starred_utc.as_deref(), Some("2025-02-03T04:05:06.000Z"));
    assert_eq!(octo.song_mark("brandon", "Middle Song").await.rating, 4);
    let undated = octo.song_mark("brandon", "Lied Eins").await;
    assert_eq!(undated.starred_utc.as_deref(), Some("2025-02-03T04:05:05.000Z"));
    let solo = octo.song("Solo").await;
    assert_eq!(octo.mark("brandon", ItemType::Song, &solo).await, None);
    assert_eq!(octo.song_mark("anna", "Solo").await.play_count, 1);

    let first_album = octo.album("First Album").await;
    let plays = octo.mark("brandon", ItemType::Album, &first_album).await;
    assert_eq!(plays.expect("the album's plays").play_count, 2);
    let second_wind = octo.album("Second Wind").await;
    let starred = octo
        .mark("brandon", ItemType::Album, &second_wind)
        .await
        .expect("the album");
    assert_eq!((starred.starred, starred.play_count), (true, 1));
    let alpha = octo.artist("Alpha Artist").await;
    let starred = octo
        .mark("brandon", ItemType::Artist, &alpha)
        .await
        .expect("the artist");
    assert_eq!((starred.starred, starred.play_count), (true, 2));
    let lonely = octo.album("Lonely").await;
    assert!(
        octo.mark("anna", ItemType::Album, &lonely)
            .await
            .expect("the album")
            .starred
    );
    assert_eq!(octo.mark("brandon", ItemType::Album, &lonely).await, None);

    let brandons = [
        list("Empty one", true, &[]),
        list("Mix", false, &["Closing", "Opening", "Windy", "Closing"]),
        list("Mix (Jellyfin)", true, &["Solo"]),
    ];
    let annas = [
        list("Anna list", true, &["Calm", "Lied Zwei"]),
        list("Anna private", false, &["Solo"]),
    ];
    assert_eq!(octo.playlists("brandon").await, brandons);
    assert_eq!(octo.playlists("anna").await, annas);
    assert_eq!(octo.added_ms("Opening").await, OPENING_ADDED_MS);
    let days = [
        "Empty one: 2026-12-13T11:10:53.000Z, 2026-12-13T11:10:53.000Z",
        "Mix (Jellyfin): 2026-12-13T11:10:53.000Z, 2026-12-13T11:10:53.775Z",
        "Mix: 2026-12-13T11:10:53.000Z, 2026-12-13T11:10:53.768Z",
    ];
    assert_eq!(octo.playlist_days("brandon").await, days);

    let again = octo.inspect(from_database(SourceKind::Jellyfin, db)).await;
    let report = octo.run(&again, everyone).await;
    assert_eq!((report.playlists_imported, report.playlists_merged), (0, 5));
    assert_eq!(octo.playlists("brandon").await, brandons);
    assert_eq!(octo.playlists("anna").await, annas);
    assert_eq!(octo.playlist_days("brandon").await, days);
    assert_eq!(octo.song_mark("brandon", "Opening").await, opening);
    assert_eq!(octo.song_mark("brandon", "Lied Eins").await, undated);
    octo.close().await;
}

#[tokio::test]
async fn one_persons_move_names_who_stayed_behind() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    octo.account("anna", false).await;
    let db = octo.database("jellyfin.db", JELLYFIN);
    let preview = octo.inspect(from_database(SourceKind::Jellyfin, db)).await;
    let alone = How {
        target: Some("anna"),
        ..Default::default()
    };
    let report = octo.run(&preview, alone).await;
    let stayed = "This move didn't bring over what belongs to \"owner\". Scan again to move that person too.";
    assert!(
        report.notes.iter().any(|note| note == stayed),
        "{:?}",
        report.notes
    );
    let opening = octo.song("Opening").await;
    assert_eq!(octo.mark("anna", ItemType::Song, &opening).await, None);
    assert_eq!(octo.song_mark("anna", "Solo").await.play_count, 1);
    octo.close().await;
}

#[tokio::test]
async fn a_move_before_the_library_is_read_loses_nothing_once_it_is() {
    let mut octo = Octo::unread();
    octo.account("brandon", true).await;
    let db = octo.database("plex.db", PLEX);
    let preview = octo.inspect(from_database(SourceKind::Plex, db)).await;
    assert_eq!(preview.library_song_count, 0);
    let report = octo.run(&preview, How::default()).await;
    assert_eq!(report.play_events_imported, 3);

    octo.read_library().await;
    let (own, accounts, user_data) = (
        &octo.state.own_library,
        &octo.state.accounts,
        &octo.state.user_data,
    );
    reconcile_pending_source_aliases(own, accounts, user_data)
        .await
        .expect("what waited is bound");
    reconcile_unbound_tracks_with(own, accounts, user_data)
        .await
        .expect("the songs are bound");

    assert_eq!(octo.added_ms("Opening").await, OPENING_ADDED_MS);
    let first_album = octo.album("First Album").await;
    let album = octo.mark("brandon", ItemType::Album, &first_album).await;
    let album = album.expect("the album's rating waited for it");
    assert_eq!((album.rating, album.play_count), (4, 2));
    let opening = octo.song("Opening").await;
    let windy = octo.song("Windy").await;
    let history = octo.history("brandon").await;
    assert_eq!(history.len(), 3);
    assert!(
        history.iter().all(|(id, _)| *id == opening || *id == windy),
        "{history:?}"
    );
    assert_eq!(
        octo.playlists("brandon").await,
        [
            list("Mix", false, &["Closing", "Opening", "Windy"]),
            list("Mix (Plex / Plexamp)", false, &["Solo"]),
        ]
    );
    octo.close().await;
}

#[tokio::test]
async fn plays_from_a_streaming_history_count_and_the_missing_ones_are_named() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    let play = |song: &str, artist: &str, day: u32| json!({"endTime": format!("2025-05-{day:02} 10:20"), "artistName": artist, "trackName": song, "msPlayed": 60_000});
    let history = json!([
        play("Opening", "Alpha Artist", 1),
        play("Opening", "Alpha Artist", 2),
        play("Closing", "Alpha Artist", 3),
        play("Elsewhere", "Nobody Here", 4),
        play("Elsewhere", "Nobody Here", 5),
    ]);
    let file = || from_file("StreamingHistory_music_0.json", &history.to_string());

    let preview = octo.inspect(file()).await;
    let report = octo.run(&preview, How::default()).await;
    let opening = octo.song_mark("brandon", "Opening").await;
    assert_eq!(opening.play_count, 2);
    assert_eq!(
        opening.last_played_utc.as_deref(),
        Some("2025-05-02T10:20:00.000Z")
    );
    let first_album = octo.album("First Album").await;
    let album = octo
        .mark("brandon", ItemType::Album, &first_album)
        .await
        .expect("its plays");
    assert_eq!(album.play_count, 3);
    assert_eq!(
        report.notes,
        [
            "1 song isn't in your library, so it was left out, with 0 favorites and 2 plays. Turn on \"Keep missing tracks streamable\" to bring those too."
        ]
    );

    let preview = octo.inspect(file()).await;
    let keeping = How {
        keep_outside: true,
        ..Default::default()
    };
    let report = octo.run(&preview, keeping).await;
    assert_eq!(report.notes, Vec::<String>::new());
    assert_eq!(report.play_events_imported, 2, "only what the first run left out");
    assert_eq!(octo.song_mark("brandon", "Opening").await.play_count, 2);
    octo.close().await;
}

#[tokio::test]
async fn liked_songs_keep_the_order_the_source_lists_them_in() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    let liked = ["Solo", "Calm", "Windy", "Closing", "Opening"];
    let rows: Vec<_> = liked
        .iter()
        .map(|title| {
            let song = SONGS.iter().find(|song| song.1 == *title).expect("a song");
            json!({"artist": song.2, "album": song.3, "track": title, "uri": ""})
        })
        .collect();
    let preview = octo
        .inspect(from_file(
            "YourLibrary.json",
            &json!({"tracks": rows}).to_string(),
        ))
        .await;
    octo.run(&preview, How::default()).await;
    let mut days = Vec::new();
    for title in liked {
        days.push(octo.song_mark("brandon", title).await.starred_utc.expect("a day"));
    }
    assert!(days.windows(2).all(|pair| pair[0] > pair[1]), "{days:?}");
    octo.close().await;
}

#[tokio::test]
async fn an_unknown_account_stops_the_move_before_it_starts() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    let db = octo.database("jellyfin.db", JELLYFIN);
    let preview = octo.inspect(from_database(SourceKind::Jellyfin, db)).await;
    let request = |target: &str| UniversalRunRequest {
        session_id: preview.session_id.clone(),
        target_username: None,
        source_username: None,
        people: vec![PersonMove {
            source_username: "anna".to_string(),
            target_username: target.to_string(),
        }],
        selected_playlist_ids: None,
        merge_playlists: true,
        keep_highest_play_count: true,
        keep_existing_ratings: true,
        hybrid_stream_unmatched: false,
        acquire_missing: false,
        track_overrides: Default::default(),
        switch_to_octo_mode: false,
    };
    let refused = run_universal_migration(&octo.state, &request("anna"))
        .await
        .expect_err("there is no such account")
        .to_string();
    assert_eq!(
        refused,
        "Octo has no account called 'anna' for anna. Create it first, then move again."
    );
    run_universal_migration(&octo.state, &request("brandon"))
        .await
        .expect("the scan is still there for another try");
    octo.close().await;
}

impl Octo {
    async fn heart(&self, user: &str, item_type: ItemType, id: &str, liked: bool) {
        self.state
            .user_data
            .set_starred(user, &[(item_type, id.to_string())], liked)
            .await
            .expect("the heart");
    }

    async fn likes(&self, user: &str, item_type: ItemType, id: &str) -> bool {
        self.mark(user, item_type, id)
            .await
            .is_some_and(|mark| mark.starred)
    }

    /// As an Octo that did not yet note which likes it brought would have left it.
    async fn forget_which_likes_came(&self) {
        let store = self.state.user_data.live_store().expect("the user data");
        store
            .write(|tx| {
                tx.execute("DELETE FROM moved_state WHERE kind LIKE 'liked-%'", [])?;
                Ok(())
            })
            .await
            .expect("forgotten");
    }
}

#[tokio::test]
async fn moving_again_brings_back_no_heart_taken_back_since_and_takes_none_given_since() {
    for older_octo in [false, true] {
        let octo = Octo::read().await;
        octo.account("brandon", true).await;
        octo.account("anna", false).await;
        let db = octo.database("jellyfin.db", JELLYFIN);
        let everyone = How {
            people: &[("owner", "brandon"), ("anna", "anna")],
            ..Default::default()
        };
        let preview = octo
            .inspect(from_database(SourceKind::Jellyfin, db.clone()))
            .await;
        octo.run(&preview, everyone).await;

        let opening = octo.song("Opening").await;
        let calm = octo.song("Calm").await;
        let annas_calm = octo.mark("anna", ItemType::Song, &calm).await;
        let second_wind = octo.album("Second Wind").await;
        let lonely = octo.album("Lonely").await;
        let alpha = octo.artist("Alpha Artist").await;
        let taken_back = [
            (ItemType::Song, &opening),
            (ItemType::Album, &second_wind),
            (ItemType::Artist, &alpha),
        ];
        for (item_type, id) in taken_back {
            assert!(octo.likes("brandon", item_type, id).await, "{id} came over");
            octo.heart("brandon", item_type, id, false).await;
        }
        octo.heart("brandon", ItemType::Song, &calm, true).await;
        let annas = octo.mark("anna", ItemType::Album, &lonely).await;
        assert!(annas.as_ref().is_some_and(|mark| mark.starred));
        if older_octo {
            octo.forget_which_likes_came().await;
        }

        for run in ["second", "third"] {
            let again = octo
                .inspect(from_database(SourceKind::Jellyfin, db.clone()))
                .await;
            octo.run(&again, everyone).await;
            for (item_type, id) in taken_back {
                assert!(
                    !octo.likes("brandon", item_type, id).await,
                    "{id} after the {run} run, older Octo: {older_octo}"
                );
            }
            assert!(octo.likes("brandon", ItemType::Song, &calm).await);
            assert_eq!(
                octo.mark("anna", ItemType::Album, &lonely).await,
                annas,
                "anna's own like keeps its day"
            );
            assert_eq!(octo.mark("anna", ItemType::Song, &calm).await, annas_calm);
        }
        octo.heart("brandon", ItemType::Song, &opening, true).await;
        let again = octo.inspect(from_database(SourceKind::Jellyfin, db)).await;
        octo.run(&again, everyone).await;
        assert!(
            octo.likes("brandon", ItemType::Song, &opening).await,
            "liked again by hand"
        );
        octo.close().await;
    }
}

#[tokio::test]
async fn a_liked_song_octo_only_knows_of_stays_unliked_once_taken_back() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    let liked = json!({"tracks": [{"artist": "Nobody Here", "album": "", "track": "Elsewhere", "uri": ""}]});
    let file = || from_file("YourLibrary.json", &liked.to_string());
    let keeping = How {
        keep_outside: true,
        ..Default::default()
    };
    let outside = async || -> Vec<String> {
        let states = octo
            .state
            .user_data
            .list_pending_favorite_states("brandon")
            .await
            .expect("the likes");
        let liked = states.into_iter().filter(|(_, (starred, _))| starred.is_some());
        liked.map(|(id, _)| id).collect()
    };
    let preview = octo.inspect(file()).await;
    octo.run(&preview, keeping).await;
    let ids = outside().await;
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert!(
        octo.state.acquisition_tracker.all().is_empty(),
        "nothing is fetched"
    );

    octo.state
        .user_data
        .unstar_pending_favorite("brandon", &ids[0])
        .await
        .expect("taken back");
    let preview = octo.inspect(file()).await;
    octo.run(&preview, keeping).await;
    assert_eq!(outside().await, Vec::<String>::new());
    octo.close().await;
}

#[tokio::test]
async fn an_imported_liked_songs_file_gives_its_likes_once_and_a_playlist_gives_none() {
    let octo = Octo::read().await;
    octo.account("brandon", true).await;
    octo.account("anna", false).await;
    let imports = Arc::clone(&octo.state.imports);
    let liked = "Track Name,Artist Name(s),Album Name,Track Duration (ms),Added At\n\
                 Opening,Alpha Artist,First Album,41000,2021-02-03T04:05:06Z\n\
                 Windy,Beta Band,Second Wind,44000,2019-01-01T00:00:00Z\n\
                 Elsewhere,Nobody Here,,200000,2018-01-01T00:00:00Z\n";
    let playlist =
        "Track Name,Artist Name(s),Album Name,Track Duration (ms)\nCalm,Beta Band,Second Wind,45000\n";
    let added = imports
        .add_file(
            "anna",
            "Liked_Songs.csv",
            liked.as_bytes(),
            octo_core::i18n::Lang::En,
        )
        .await;
    assert_eq!(
        added.message(octo_core::i18n::Lang::En),
        "Added Liked_Songs, 3 songs. 2 on this server · 1 plays from the web. The 2 in your library go into your favorites now, and the rest join them once they arrive."
    );
    let added = imports
        .add_file(
            "anna",
            "Songs Mum liked.csv",
            playlist.as_bytes(),
            octo_core::i18n::Lang::En,
        )
        .await;
    assert_eq!(
        added.message(octo_core::i18n::Lang::En),
        "Added Songs Mum liked, 1 song."
    );
    let pass = async || {
        imports.loop_once().await.expect("a pass");
        imports.drain_liker().await;
    };
    pass().await;

    let opening = octo.song("Opening").await;
    let windy = octo.song("Windy").await;
    let calm = octo.song("Calm").await;
    let mark = octo.song_mark("anna", "Opening").await;
    assert_eq!(mark.starred_utc.as_deref(), Some("2021-02-03T04:05:06.000Z"));
    assert!(octo.likes("anna", ItemType::Song, &windy).await);
    assert_eq!(octo.mark("anna", ItemType::Song, &calm).await, None);
    assert_eq!(octo.mark("brandon", ItemType::Song, &opening).await, None);
    assert!(
        octo.state.acquisition_tracker.all().is_empty(),
        "nothing is fetched"
    );

    octo.heart("anna", ItemType::Song, &opening, false).await;
    imports
        .add_file(
            "anna",
            "Liked_Songs.csv",
            liked.as_bytes(),
            octo_core::i18n::Lang::En,
        )
        .await;
    pass().await;
    assert!(!octo.likes("anna", ItemType::Song, &opening).await);

    let library = json!({
        "tracks": [],
        "albums": [{"artist": "Delta", "album": "Lonely"}, {"artist": "Nobody", "album": "Nowhere"}],
        "artists": [{"name": "Gämma & Co"}],
    });
    octo.state.imports.likes().keep(
        "anna",
        &crate::services::imports::import_likes::SavedBeside::read(
            "YourLibrary.json",
            library.to_string().as_bytes(),
        ),
    );
    imports.rematch("anna").await;
    pass().await;
    let lonely = octo.album("Lonely").await;
    let gamma = octo.artist("Gämma & Co").await;
    assert!(octo.likes("anna", ItemType::Album, &lonely).await);
    assert!(octo.likes("anna", ItemType::Artist, &gamma).await);
    octo.close().await;
}
