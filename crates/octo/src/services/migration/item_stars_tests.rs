//! Album and artist stars carried over by a move from another server.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::tags::TagFile;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::{AppState, TestServices};
use crate::services::migration::model::{
    AnnotationKind, SourceAnnotation, SourceKind, UniversalInspectRequest, UniversalRunRequest,
};
use crate::services::migration::sources::extract_bundle;
use crate::services::migration::universal::{
    commit_item_stars, inspect_universal, item_stars_note, match_item_stars, run_universal_migration,
};
use crate::services::own_library::schema::test_db;
use crate::services::user_data::ItemType;

fn album(title: &str, album_artist: &str, year: Option<i32>) -> AnnotationKind {
    AnnotationKind::Album {
        title: title.to_string(),
        album_artist: album_artist.to_string(),
        year,
    }
}

fn artist(name: &str) -> AnnotationKind {
    AnnotationKind::Artist {
        name: name.to_string(),
    }
}

fn star(kind: AnnotationKind, rating: i32) -> SourceAnnotation {
    SourceAnnotation {
        username: Some("brandon".to_string()),
        track_idx: 0,
        starred: true,
        starred_utc: Some("2026-11-02T10:00:00Z".to_string()),
        rating,
        play_count: 0,
        last_played_utc: None,
        kind,
        ..Default::default()
    }
}

#[tokio::test]
async fn open_subsonic_source_reads_starred_albums_and_artists() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/getStarred2.view"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {
                "status": "ok",
                "starred2": {
                    "song": [{
                        "id": "s1", "title": "Idioteque", "artist": "Radiohead", "album": "Kid A",
                        "starred": "2026-11-01T10:00:00Z"
                    }],
                    "album": [
                        {"id": "al1", "name": "Kid A", "artist": "Radiohead", "year": 2000,
                         "starred": "2026-11-02T10:00:00Z", "userRating": 5},
                        {"id": "al2", "name": "Discovery", "artist": "Daft Punk",
                         "starred": "2026-11-03T10:00:00Z"}
                    ],
                    "artist": [{"id": "ar1", "name": "Björk", "starred": "2026-11-04T10:00:00Z", "userRating": 4}]
                }
            }
        })))
        .mount(&server)
        .await;
    let req = UniversalInspectRequest {
        source_kind: Some(SourceKind::OpenSubsonic),
        server_url: Some(server.uri()),
        username: Some("brandon".to_string()),
        password: Some("secret".to_string()),
        ..Default::default()
    };

    let bundle = extract_bundle(&req).await.expect("the source answers");
    let kinds: Vec<&AnnotationKind> = bundle.annotations.iter().map(|ann| &ann.kind).collect();
    assert_eq!(
        kinds,
        vec![
            &AnnotationKind::Song,
            &album("Kid A", "Radiohead", Some(2000)),
            &album("Discovery", "Daft Punk", None),
            &artist("Björk"),
        ]
    );
    assert_eq!(bundle.annotations[1].rating, 5);
    assert_eq!(bundle.annotations[3].rating, 4);
    assert!(bundle.annotations.iter().all(|ann| ann.starred));
}

#[test]
fn starred_albums_match_by_artist_title_and_year_and_artists_by_name() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let kid_a = test_db::add_album(&conn, lib, "al-kid-a");
    let kid_a_remaster = test_db::add_album(&conn, lib, "al-kid-a-2016");
    let discovery = test_db::add_album(&conn, lib, "al-discovery");
    for (ak, name, album_artist, year) in [
        (kid_a, "Kid A", "Radiohead", 2000),
        (kid_a_remaster, "Kid A", "Radiohead", 2016),
        (discovery, "Discovery", "Daft Punk", 2001),
    ] {
        conn.execute(
            "UPDATE album SET name = ?1, album_artist = ?2, min_year = ?3, max_year = ?3 WHERE ak = ?4",
            rusqlite::params![name, album_artist, year, ak],
        )
        .unwrap();
    }
    let bjork_id = octo_library::ids::artist_id("Björk");
    let bjork = test_db::add_artist(&conn, &bjork_id, "Björk");
    let song = test_db::add_song(&conn, lib, "song-1", "Björk/Homogenic/01.flac");
    conn.execute(
        "INSERT INTO song_artist (sk, rk, role, position) VALUES (?1, ?2, 'artist', 0)",
        rusqlite::params![song, bjork],
    )
    .unwrap();
    let nobody_id = octo_library::ids::artist_id("Nobody Here");
    test_db::add_artist(&conn, &nobody_id, "Nobody Here");
    // An artist whose only song sits outside the library root, which the song matcher never counts.
    let outside_id = octo_library::ids::artist_id("Outside Only");
    let outside = test_db::add_artist(&conn, &outside_id, "Outside Only");
    let stray = test_db::add_song(&conn, lib, "song-2", "Outside Only/Live/01.flac");
    conn.execute("UPDATE song SET outside_root = 1 WHERE sk = ?1", [stray])
        .unwrap();
    conn.execute(
        "INSERT INTO song_artist (sk, rk, role, position) VALUES (?1, ?2, 'artist', 0)",
        rusqlite::params![stray, outside],
    )
    .unwrap();

    let kinds = vec![
        album("Kid A", "Radiohead", Some(2000)),
        album("Discovery", "Daft Punk", None),
        album("Homework", "Daft Punk", Some(1997)),
        artist("Björk"),
        artist("Nobody Here"),
        artist("Outside Only"),
    ];
    let found = match_item_stars(&conn, &kinds, None).unwrap();
    assert_eq!(
        found,
        vec![
            vec!["al-kid-a".to_string()],
            vec!["al-discovery".to_string()],
            Vec::<String>::new(),
            vec![bjork_id],
            Vec::<String>::new(),
            Vec::<String>::new(),
        ]
    );

    let elsewhere = match_item_stars(&conn, &kinds, Some(&[lib + 1])).unwrap();
    assert!(
        elsewhere.iter().all(Vec::is_empty),
        "nothing outside the user's libraries"
    );
}

#[tokio::test]
async fn album_and_artist_stars_are_written_with_their_kinds_and_unmatched_ones_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    state.user_data.open_store().await.unwrap();

    let stars = [
        star(album("Kid A", "Radiohead", Some(2000)), 5),
        star(album("Discovery", "Daft Punk", None), 0),
        star(album("Homework", "Daft Punk", Some(1997)), 0),
        star(artist("Björk"), 4),
    ];
    let refs: Vec<&SourceAnnotation> = stars.iter().collect();
    let found = vec![
        vec!["al-kid-a".to_string()],
        vec!["al-discovery".to_string()],
        Vec::new(),
        vec!["ar-bjork".to_string()],
    ];
    let mut errors = Vec::new();
    let imported = commit_item_stars(
        &state.user_data,
        "brandon",
        &refs,
        &found,
        true,
        "2026-12-07T00:00:00Z",
        &mut errors,
    )
    .await;
    assert_eq!(imported, 3);
    assert!(errors.is_empty(), "{errors:?}");

    let kid_a = state
        .user_data
        .get_annotation("brandon", ItemType::Album, "al-kid-a")
        .await
        .unwrap()
        .expect("the album star");
    assert!(kid_a.starred);
    assert_eq!(kid_a.rating, 5);
    let discovery = state
        .user_data
        .get_annotation("brandon", ItemType::Album, "al-discovery")
        .await
        .unwrap()
        .expect("the second album star");
    assert!(discovery.starred);
    let bjork = state
        .user_data
        .get_annotation("brandon", ItemType::Artist, "ar-bjork")
        .await
        .unwrap()
        .expect("the artist star");
    assert!(bjork.starred);
    assert_eq!(bjork.rating, 4);
    assert!(
        state
            .user_data
            .get_annotation("brandon", ItemType::Song, "al-kid-a")
            .await
            .unwrap()
            .is_none(),
        "an album star is never written as a song"
    );

    assert_eq!(
        item_stars_note(&refs, &found).as_deref(),
        Some("Starred but not in your library yet: 1 album. The star shows as soon as Octo has the music.")
    );
    let all_found = vec![vec!["a".to_string()]; 4];
    assert_eq!(item_stars_note(&refs, &all_found), None);
}

#[tokio::test]
async fn an_unreadable_album_star_leaves_the_album_stars_alone_and_the_job_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    state.user_data.open_store().await.unwrap();
    state
        .user_data
        .live_store()
        .expect("the user data store is open")
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO annotation (username, item_type, item_id, starred, rating)
                 VALUES ('brandon', 'album', 'al-kid-a', 0, 2),
                        ('brandon', 'album', 'al-broken', 'not a number', 0);",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let stars = [
        star(album("Kid A", "Radiohead", Some(2000)), 5),
        star(artist("Björk"), 4),
    ];
    let refs: Vec<&SourceAnnotation> = stars.iter().collect();
    let found = vec![vec!["al-kid-a".to_string()], vec!["ar-bjork".to_string()]];
    let mut errors = Vec::new();
    let imported = commit_item_stars(
        &state.user_data,
        "brandon",
        &refs,
        &found,
        false,
        "2026-12-09T00:00:00Z",
        &mut errors,
    )
    .await;
    assert_eq!(imported, 1, "the artist star is still written");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].phase, "item_stars");
    assert_eq!(errors[0].item_label, "album stars");
    assert!(
        errors[0]
            .error_message
            .starts_with("Octo couldn't read the album stars already here, so none were carried over: "),
        "{}",
        errors[0].error_message
    );

    let kid_a = state
        .user_data
        .get_annotation("brandon", ItemType::Album, "al-kid-a")
        .await
        .unwrap()
        .expect("the album row");
    assert!(!kid_a.starred, "nothing was written over it");
    assert_eq!(kid_a.rating, 2);
    let bjork = state
        .user_data
        .get_annotation("brandon", ItemType::Artist, "ar-bjork")
        .await
        .unwrap()
        .expect("the artist star");
    assert!(bjork.starred);
    assert_eq!(bjork.rating, 4);
}

/// A real MP3 (20 silent MPEG-1 Layer III frames) tagged as the first song of an album.
fn write_song(song_path: &Path, title: &str, artist: &str, album: &str, year: u32) {
    std::fs::create_dir_all(song_path.parent().expect("an album folder")).expect("create the album folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(song_path, bytes).expect("write the mp3");
    let mut file = TagFile::open(song_path).expect("open the mp3's tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(1);
    file.set_disc(1);
    file.set_year(year);
    file.save_fixture().expect("save the tags");
}

/// The whole move: inspect a live OpenSubsonic source, then run it into a scanned library. The
/// album and artist stars land with their own kinds, an album star never lands on the bundle's
/// first song (its `track_idx` is 0), and the report counts them and names the one not found.
#[tokio::test]
async fn a_move_carries_album_and_artist_stars_through_inspect_and_run() {
    let temp = tempfile::tempdir().expect("temp dir");
    let config_dir = temp.path().join("config");
    let music_dir = temp.path().join("music");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    write_song(
        &music_dir
            .join("Radiohead")
            .join("Kid A")
            .join("01 - Idioteque.mp3"),
        "Idioteque",
        "Radiohead",
        "Kid A",
        2000,
    );
    write_song(
        &music_dir.join("Bjork").join("Homogenic").join("01 - Joga.mp3"),
        "Jóga",
        "Björk",
        "Homogenic",
        1997,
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
            config_dir: Some(config_dir),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        },
    );
    let stop = CancellationToken::new();
    let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
    tokio::time::timeout(
        Duration::from_secs(20),
        state
            .own_library
            .state()
            .wait_for(|s| s.counts.present >= 2 && s.pass.is_none()),
    )
    .await
    .expect("the first scan finishes");
    let store = state.own_library.live_store().expect("the live library store");
    let (song_id, kid_a_id, bjork_id) = store
        .read(|conn| {
            let one = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, String>(0));
            Ok((
                one("SELECT id FROM song WHERE title = 'Idioteque'")?,
                one("SELECT id FROM album WHERE name = 'Kid A'")?,
                one("SELECT id FROM artist WHERE name = 'Björk'")?,
            ))
        })
        .await
        .expect("the scanned ids");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/getStarred2.view"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subsonic-response": {
                "status": "ok",
                "starred2": {
                    "song": [{
                        "id": "s1", "title": "Idioteque", "artist": "Radiohead", "album": "Kid A",
                        "path": "Radiohead/Kid A/01 - Idioteque.mp3",
                        "starred": "2026-11-01T10:00:00Z"
                    }],
                    "album": [
                        {"id": "al1", "name": "Kid A", "artist": "Radiohead", "year": 2000,
                         "starred": "2026-11-02T10:00:00Z", "userRating": 5},
                        {"id": "al2", "name": "Homework", "artist": "Daft Punk", "year": 1997,
                         "starred": "2026-11-03T10:00:00Z"}
                    ],
                    "artist": [{"id": "ar1", "name": "Björk", "starred": "2026-11-04T10:00:00Z", "userRating": 4}]
                }
            }
        })))
        .mount(&server)
        .await;
    for (method_name, list) in [("search3", "searchResult3"), ("getAlbumList2", "albumList2")] {
        Mock::given(method("GET"))
            .and(path(format!("/rest/{method_name}.view")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "subsonic-response": {"status": "ok", list: {}}
            })))
            .mount(&server)
            .await;
    }

    let preview = inspect_universal(
        &state,
        &UniversalInspectRequest {
            source_kind: Some(SourceKind::OpenSubsonic),
            server_url: Some(server.uri()),
            username: Some("brandon".to_string()),
            password: Some("secret".to_string()),
            ..Default::default()
        },
    )
    .await
    .expect("inspect");
    assert_eq!(preview.annotations_count, 4);
    assert_eq!(
        preview.match_summary.matched_total, 1,
        "the song matches by its path"
    );

    let report = run_universal_migration(
        &state,
        &UniversalRunRequest {
            session_id: preview.session_id,
            target_username: Some("brandon".to_string()),
            source_username: None,
            people: Vec::new(),
            selected_playlist_ids: None,
            merge_playlists: true,
            keep_highest_play_count: true,
            keep_existing_ratings: true,
            hybrid_stream_unmatched: false,
            acquire_missing: false,
            track_overrides: HashMap::new(),
            switch_to_octo_mode: false,
        },
    )
    .await
    .expect("run");
    assert_eq!(report.status, "completed", "{:?}", report.item_errors);
    assert_eq!(report.owned_matched, 1);
    assert_eq!(
        report.annotations_imported, 3,
        "one song, one album and one artist"
    );
    assert_eq!(
        report.notes,
        vec![
            "Starred but not in your library yet: 1 album. The star shows as soon as Octo has the music."
                .to_string()
        ]
    );

    let song = state
        .user_data
        .get_annotation("brandon", ItemType::Song, &song_id)
        .await
        .unwrap()
        .expect("the song star");
    assert!(song.starred);
    assert_eq!(
        song.rating, 0,
        "the album's rating stays off the bundle's first song"
    );
    let kid_a = state
        .user_data
        .get_annotation("brandon", ItemType::Album, &kid_a_id)
        .await
        .unwrap()
        .expect("the album star");
    assert!(kid_a.starred);
    assert_eq!(kid_a.rating, 5);
    let bjork = state
        .user_data
        .get_annotation("brandon", ItemType::Artist, &bjork_id)
        .await
        .unwrap()
        .expect("the artist star");
    assert!(bjork.starred);
    assert_eq!(bjork.rating, 4);

    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    state
        .own_library
        .close_after_drain(std::future::ready(()), Duration::from_secs(5))
        .await;
    state.accounts.close().await;
    state.user_data.close().await;
}
