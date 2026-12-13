use std::io::Write;

use super::super::test_support::FakeLikeKeeper;
use super::*;

const LIBRARY: &str = r#"{"tracks":[{"artist":"Massive Attack","album":"Mezzanine","track":"Angel","uri":"spotify:track:1"}],
    "albums":[{"artist":"Massive Attack","album":"Mezzanine","uri":"x"},{"artist":"","album":"Nobody's"}],
    "artists":[{"name":"Portishead","uri":"y"},{"name":" "}]}"#;

fn noon() -> DateTime<Utc> {
    utc_moment("2026-12-13T12:00:00Z").expect("a date")
}

fn liked(songs: &[(&str, Option<&str>, &str)]) -> Vec<LikedSong> {
    songs
        .iter()
        .map(|(key, library_id, day)| LikedSong {
            key: (*key).into(),
            library_id: library_id.map(str::to_string),
            liked_utc: (*day).into(),
        })
        .collect()
}

fn with_keeper(path: Option<PathBuf>) -> (Arc<ImportLikes>, Arc<FakeLikeKeeper>) {
    let likes = ImportLikes::new(path);
    let keeper = Arc::new(FakeLikeKeeper::default());
    likes.use_keeper(keeper.clone());
    (likes, keeper)
}

fn beside() -> SavedBeside {
    SavedBeside::read("YourLibrary.json", LIBRARY.as_bytes())
}

#[test]
fn saved_albums_and_artists_are_read_from_spotifys_export_alone_or_zipped() {
    let expected = SavedBeside {
        albums: vec![SavedAlbum {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
        }],
        artists: vec!["Portishead".into()],
    };
    assert_eq!(beside(), expected);
    let mut bytes = Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(&mut bytes);
    zip.start_file(
        "Spotify Account Data/YourLibrary.json",
        zip::write::SimpleFileOptions::default(),
    )
    .expect("an entry");
    zip.write_all(LIBRARY.as_bytes()).expect("written");
    zip.finish().expect("finished");
    assert_eq!(
        SavedBeside::read("my_spotify_data.zip", bytes.get_ref()),
        expected
    );
    assert!(SavedBeside::read("Playlist1.json", LIBRARY.as_bytes()).is_empty());
    assert!(SavedBeside::read("YourLibrary.json", b"not json").is_empty());
}

#[test]
fn likes_keep_their_days_and_undated_ones_keep_their_order() {
    let track = |key: &str, added: Option<&str>| ImportTrack {
        key: key.into(),
        added_utc: added.map(str::to_string),
        ..Default::default()
    };
    let list = |likes: bool, tracks: Vec<ImportTrack>| ImportList {
        likes,
        tracks,
        read_utc: noon(),
        ..Default::default()
    };
    let songs = ImportLikes::songs_of(&[
        list(false, vec![track("a playlist's", None)]),
        list(true, vec![track("new", None), track("old", None)]),
        list(
            true,
            vec![
                track("dated", Some("2019-05-01T08:00:00.000Z")),
                track("undated", None),
            ],
        ),
    ]);
    let days: Vec<(&str, &str)> = songs
        .iter()
        .map(|song| (song.key.as_str(), song.liked_utc.as_str()))
        .collect();
    assert_eq!(
        days,
        [
            ("new", "2026-12-13T12:00:00.000Z"),
            ("old", "2026-12-13T11:59:59.000Z"),
            ("dated", "2019-05-01T08:00:00.000Z"),
            ("undated", "2019-05-01T07:59:58.000Z"),
        ]
    );
}

#[tokio::test]
async fn likes_are_given_oldest_first_and_never_twice() {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("imports-likes.json");
    let (likes, keeper) = with_keeper(Some(path.clone()));
    keeper.favorites.lock().insert((LikeKind::Song, "already".into()));
    let songs = liked(&[
        ("b", Some("nd-b"), "2024-01-01T00:00:00.000Z"),
        ("a", Some("nd-a"), "2020-01-01T00:00:00.000Z"),
        ("c", Some("already"), "2021-01-01T00:00:00.000Z"),
        ("d", None, "2022-01-01T00:00:00.000Z"),
    ]);
    likes.follow("Amy", || songs.clone(), noon()).await;
    assert_eq!(
        keeper.ids_given(),
        ["nd-a", "nd-b"],
        "what was a favorite keeps its day"
    );
    assert!(keeper.given.lock().iter().all(|(user, _)| user == "Amy"));

    keeper.favorites.lock().clear();
    let (again, keeper) = with_keeper(Some(path));
    let mut songs = songs;
    songs[3].library_id = Some("nd-d".into());
    songs.push(LikedSong {
        key: "b under another name".into(),
        library_id: Some("nd-b".into()),
        liked_utc: "2024-01-01T00:00:00.000Z".into(),
    });
    again.follow("amy", || songs, noon()).await;
    assert_eq!(
        keeper.ids_given(),
        ["nd-d"],
        "every heart taken back since stays taken back, after a restart too"
    );
}

#[tokio::test]
async fn saved_albums_and_artists_wait_for_the_library_and_are_liked_once() {
    let (likes, keeper) = with_keeper(None);
    likes.keep("amy", &beside());
    keeper.music.lock().insert("Mezzanine".into(), "al-1".into());
    likes.follow("amy", Vec::new, noon()).await;
    assert_eq!(keeper.ids_given(), ["al-1"]);
    assert_eq!(likes.people_waiting_for_music(), ["amy"]);

    keeper.favorites.lock().clear();
    likes.keep("amy", &beside());
    keeper.music.lock().insert("Portishead".into(), "ar-1".into());
    likes.follow("amy", Vec::new, noon()).await;
    assert_eq!(
        keeper.ids_given(),
        ["al-1", "ar-1"],
        "the unliked album is not liked again"
    );
    assert!(likes.people_waiting_for_music().is_empty());
    assert_eq!(likes.turn("amy", noon() + TimeDelta::days(300)), Turn::Later);
}

#[tokio::test]
async fn removing_the_import_stops_the_wait_for_its_albums_and_artists() {
    let (likes, _keeper) = with_keeper(None);
    likes.keep("amy", &beside());
    likes.stop_waiting("AMY");
    assert!(likes.people_waiting_for_music().is_empty());
}

#[tokio::test]
async fn likes_wait_for_a_sign_in_and_for_a_library_that_answers() {
    let (likes, keeper) = with_keeper(None);
    let songs = liked(&[("a", Some("nd-a"), "2020-01-01T00:00:00.000Z")]);
    keeper.signed_out.lock().insert("amy".into());
    likes.follow("amy", || songs.clone(), noon()).await;
    assert!(likes.wants_sign_in("Amy") && !likes.wants_sign_in("lee"));
    assert_eq!(likes.turn("amy", noon() + TimeDelta::days(9)), Turn::Later);

    let parameters = [("u", "amy"), ("p", "x")].map(|(k, v)| (k.to_string(), v.to_string()));
    let credential = SubsonicCredential::from(parameters.iter().map(|(k, v)| (k, v))).expect("a sign-in");
    likes.signed_in("amy", &credential);
    assert!(!likes.want_sign_ins());
    assert_eq!(likes.turn("amy", noon()), Turn::Give);

    *keeper.unreachable.lock() = true;
    likes.follow("amy", || songs.clone(), noon()).await;
    assert!(keeper.ids_given().is_empty());
    assert_eq!(likes.turn("amy", noon()), Turn::Later);
    assert_eq!(likes.turn("amy", noon() + LOOK_AGAIN_SOON), Turn::LookInLibrary);

    *keeper.unreachable.lock() = false;
    likes.follow("amy", || songs, noon()).await;
    assert_eq!(keeper.ids_given(), ["nd-a"]);
}

#[tokio::test]
async fn lists_matched_while_likes_are_given_get_a_pass_of_their_own() {
    let (likes, _keeper) = with_keeper(None);
    let during = Arc::clone(&likes);
    let songs = move || {
        during.matched("amy");
        liked(&[("a", Some("nd-a"), "2020-01-01T00:00:00.000Z")])
    };
    likes.follow("amy", songs, noon()).await;
    assert_eq!(likes.turn("amy", noon()), Turn::Give);
}

#[tokio::test]
async fn the_next_person_of_a_name_starts_with_their_own_likes() {
    let (likes, _keeper) = with_keeper(None);
    likes.keep("amy", &beside());
    likes.forget_person("AMY");
    assert!(likes.people_waiting_for_music().is_empty());
    assert!(likes.file.lock().people.is_empty());
}
