//! Moves from the files streaming and listening services hand out, in the shapes their own
//! exporters write.

use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::listens::{extract_listenbrainz_live, extract_scrobble_export_files};
use super::streaming::{extract_spotify_or_csv_files, extract_youtube_files};
use super::{extract_apple_files, extract_playlist_files};
use crate::services::migration::model::{AnnotationKind, MigrationBundle, SourceKind};

fn file(name: &str, content: &str) -> (String, Vec<u8>) {
    (name.to_string(), content.as_bytes().to_vec())
}

fn title(bundle: &MigrationBundle, idx: usize) -> &str {
    &bundle.tracks[idx].title
}

fn plays(bundle: &MigrationBundle) -> Vec<(&str, &str)> {
    bundle
        .play_events
        .iter()
        .map(|event| (title(bundle, event.track_idx), event.played_utc.as_str()))
        .collect()
}

#[test]
fn spotifys_two_exports_hold_the_same_play_once_and_skips_are_named() {
    let account = json!([
        {"endTime": "2025-05-01 10:20", "artistName": "Radiohead", "trackName": "Idioteque", "msPlayed": 300_000},
        {"endTime": "2025-05-01 10:21", "artistName": "Radiohead", "trackName": "Kid A", "msPlayed": 4_000},
    ]);
    let extended = json!([
        {"ts": "2025-05-01T10:20:31Z", "ms_played": 300_000, "master_metadata_track_name": "Idioteque",
         "master_metadata_album_artist_name": "Radiohead", "master_metadata_album_album_name": "Kid A",
         "episode_name": null},
        {"ts": "2019-01-02T03:04:05Z", "ms_played": 200_000, "master_metadata_track_name": "Idioteque",
         "master_metadata_album_artist_name": "Radiohead", "master_metadata_album_album_name": "Kid A",
         "episode_name": null},
        {"ts": "2019-01-03T00:00:00Z", "ms_played": 900_000, "master_metadata_track_name": null,
         "master_metadata_album_artist_name": null, "master_metadata_album_album_name": null,
         "episode_name": "A podcast"},
    ]);
    let bundle = extract_spotify_or_csv_files(
        &[
            file("StreamingHistory_music_0.json", &account.to_string()),
            file("Streaming_History_Audio_2019-2025_0.json", &extended.to_string()),
        ],
        SourceKind::Spotify,
    )
    .expect("the exports are read");
    assert_eq!(
        plays(&bundle),
        [
            ("Idioteque", "2025-05-01T10:20:00.000Z"),
            ("Idioteque", "2019-01-02T03:04:05.000Z"),
        ]
    );
    assert_eq!(
        bundle.warnings,
        ["1 Spotify play of less than 30 seconds is left out as skipped."]
    );
}

#[test]
fn spotifys_library_brings_saved_albums_and_followed_artists() {
    let library = json!({
        "tracks": [{"artist": "Radiohead", "album": "Kid A", "track": "Idioteque", "uri": "spotify:track:1"}],
        "albums": [{"artist": "Daft Punk", "album": "Discovery", "uri": "spotify:album:2"}],
        "artists": [{"name": "Björk", "uri": "spotify:artist:3"}],
        "shows": [], "episodes": [], "bannedTracks": [], "bannedArtists": [], "other": []
    });
    let bundle = extract_spotify_or_csv_files(
        &[file("YourLibrary.json", &library.to_string())],
        SourceKind::Spotify,
    )
    .expect("the library is read");
    let starred: Vec<&AnnotationKind> = bundle
        .annotations
        .iter()
        .filter(|ann| ann.starred)
        .map(|ann| &ann.kind)
        .collect();
    assert_eq!(starred.len(), 3);
    assert!(starred.contains(&&AnnotationKind::Album {
        title: "Discovery".to_string(),
        album_artist: "Daft Punk".to_string(),
        year: None
    }));
    assert!(starred.contains(&&AnnotationKind::Artist {
        name: "Björk".to_string()
    }));
}

#[test]
fn exportifys_liked_songs_keep_the_day_each_was_liked() {
    let csv = "Track URI,Track Name,Album Name,Artist Name(s),Release Date,Duration (ms),Popularity,Explicit,Added By,Added At\n\
               spotify:track:1,Idioteque,Kid A,Radiohead,2000-10-02,309000,60,false,,2024-03-02T10:00:00Z\n\
               spotify:track:2,Voyager,Discovery,Daft Punk,2001-03-12,227000,60,false,,2020-01-01T00:00:00Z\n";
    let bundle = extract_spotify_or_csv_files(&[file("Liked_Songs.csv", csv)], SourceKind::Spotify)
        .expect("the list is read");
    let days: Vec<Option<&str>> = bundle
        .annotations
        .iter()
        .map(|ann| ann.starred_utc.as_deref())
        .collect();
    assert_eq!(
        days,
        [Some("2024-03-02T10:00:00.000Z"), Some("2020-01-01T00:00:00.000Z")]
    );
}

#[test]
fn takeout_playlists_get_their_songs_from_the_library_and_the_history() {
    let library = "Video ID,Song Title,Album Title,Artist Name 1,Artist Name 2\n\
                   aaaaaaaaaaa,Idioteque,Kid A,Radiohead,\n\
                   bbbbbbbbbbb,Voyager,Discovery,Daft Punk,\n";
    let playlist = "Video ID,Playlist Video Creation Timestamp\n\
                    bbbbbbbbbbb,2024-01-01T00:00:00+00:00\n\
                    ccccccccccc,2024-01-02T00:00:00+00:00\n\
                    ddddddddddd,2024-01-03T00:00:00+00:00\n";
    let history = json!([
        {"header": "YouTube Music", "title": "Watched Jóga", "titleUrl": "https://music.youtube.com/watch?v=ccccccccccc",
         "subtitles": [{"name": "Björk - Topic", "url": "https://www.youtube.com/channel/1"}],
         "time": "2025-01-02T03:04:05.678Z", "products": ["YouTube"], "activityControls": ["YouTube watch history"]},
    ]);
    let bundle = extract_youtube_files(&[
        file(
            "Takeout/YouTube and YouTube Music/playlists/Road trip-videos.csv",
            playlist,
        ),
        file(
            "Takeout/YouTube and YouTube Music/music (library and uploads)/music library songs.csv",
            library,
        ),
        file(
            "Takeout/YouTube and YouTube Music/history/watch-history.json",
            &history.to_string(),
        ),
    ])
    .expect("the export is read");
    let trip = bundle
        .playlists
        .iter()
        .find(|list| list.name == "Road trip")
        .expect("the playlist");
    let songs: Vec<&str> = trip
        .track_indices
        .iter()
        .map(|&idx| title(&bundle, idx))
        .collect();
    assert_eq!(songs, ["Voyager", "Jóga"]);
    assert_eq!(bundle.annotations.iter().filter(|ann| ann.starred).count(), 2);
    assert_eq!(plays(&bundle), [("Jóga", "2025-01-02T03:04:05.678Z")]);
    assert_eq!(
        bundle.warnings,
        [
            "Google Takeout doesn't name the songs in a playlist, so 1 song in \"Road trip\" couldn't be recognized. Paste the playlist's link instead, or drop a TuneMyMusic CSV."
        ]
    );
}

#[test]
fn a_takeout_history_as_a_web_page_is_named() {
    let library = "Video ID,Song Title,Album Title,Artist Name 1\naaaaaaaaaaa,Idioteque,Kid A,Radiohead\n";
    let bundle = extract_youtube_files(&[
        file("music library songs.csv", library),
        file("watch-history.html", "<html></html>"),
    ])
    .expect("the library is read");
    assert_eq!(bundle.warnings.len(), 1);
    assert!(bundle.warnings[0].starts_with("watch-history.html is a web page Octo can't read"));
}

/// A listen as ListenBrainz's exporter writes it, the second as a number with a fraction.
fn exported_listen(second: f64, msid: &str, title: &str) -> String {
    json!({
        "inserted_at": second, "listened_at": second, "recording_msid": msid, "user_name": "anna",
        "track_metadata": {
            "artist_name": "Radiohead", "track_name": title, "release_name": "Kid A",
            "additional_info": {"recording_msid": msid},
            "mbid_mapping": {"recording_mbid": format!("mbid-{msid}"), "artists": []}
        }
    })
    .to_string()
}

#[test]
fn a_listenbrainz_export_brings_every_play_and_names_its_loved_songs() {
    let listens = [
        exported_listen(1_733_011_200.0, "m1", "Idioteque"),
        exported_listen(1_733_014_800.0, "m1", "Idioteque"),
        exported_listen(1_733_018_400.0, "m2", "Kid A"),
        "{\"broken".to_string(),
    ]
    .join("\n");
    let feedback = [
        json!({"recording_msid": "m1", "recording_mbid": null, "score": 1, "created": 1_700_000_000}),
        json!({"recording_msid": null, "recording_mbid": "mbid-m2", "score": 1, "created": 1_700_000_100}),
        json!({"recording_msid": "m2", "recording_mbid": null, "score": -1, "created": 1_700_000_200}),
        json!({"recording_msid": "unheard", "recording_mbid": null, "score": 1, "created": 1_700_000_300}),
    ]
    .map(|line| line.to_string())
    .join("\n");
    let bundle = extract_scrobble_export_files(
        &[
            file("feedback.jsonl", &feedback),
            file("listens/2024/12.jsonl", &listens),
            file("pinned_recording.jsonl", "{\"blurb_content\": \"hi\"}"),
        ],
        SourceKind::ListenBrainz,
    )
    .expect("the export is read");
    assert_eq!(
        plays(&bundle),
        [
            ("Idioteque", "2024-12-01T00:00:00.000Z"),
            ("Idioteque", "2024-12-01T01:00:00.000Z"),
            ("Kid A", "2024-12-01T02:00:00.000Z"),
        ]
    );
    let loved: Vec<(&str, Option<&str>)> = bundle
        .annotations
        .iter()
        .map(|ann| (title(&bundle, ann.track_idx), ann.starred_utc.as_deref()))
        .collect();
    assert_eq!(
        loved,
        [
            ("Idioteque", Some("2023-11-14T22:13:20.000Z")),
            ("Kid A", Some("2023-11-14T22:15:00.000Z")),
        ]
    );
    assert_eq!(
        bundle.warnings,
        [
            "ListenBrainz gives no title for 1 loved song, so it is left out.",
            "1 line in the export couldn't be read and is left out.",
        ]
    );
}

/// A ListenBrainz that holds `seconds`, newest first, and answers as the real one: a page takes
/// the newest listens before `max_ts`, which itself is left out.
async fn listenbrainz(seconds: &'static [i64], loved: usize) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/user/anna/listen-count"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"payload": {"count": seconds.len()}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/1/user/anna/listens"))
        .respond_with(move |request: &Request| {
            let asked = |wanted: &str| {
                let mut pairs = request.url.query_pairs();
                let value = pairs.find(|(name, _)| name == wanted)?.1.into_owned();
                value.parse::<i64>().ok()
            };
            let before = asked("max_ts").unwrap_or(i64::MAX);
            let count = usize::try_from(asked("count").unwrap_or(25)).expect("a count");
            let listens: Vec<Value> = seconds
                .iter()
                .enumerate()
                .filter(|(_, second)| **second < before)
                .take(count)
                .map(|(at, second)| {
                    json!({"listened_at": second, "recording_msid": format!("m{at}"), "track_metadata":
                        {"artist_name": "Radiohead", "track_name": format!("Song {at}"), "additional_info": {}}})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({"payload": {"listens": listens}}))
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/1/feedback/user/anna/get-feedback"))
        .and(query_param("metadata", "true"))
        .respond_with(move |request: &Request| {
            let mut pairs = request.url.query_pairs();
            let offset = pairs
                .find(|(name, _)| name == "offset")
                .map_or(0, |(_, value)| value.parse::<usize>().expect("an offset"));
            let feedback: Vec<Value> = (offset..loved.min(offset + 3))
                .map(|at| {
                    json!({"created": 1_700_000_000 - at, "recording_mbid": null, "recording_msid": "x", "score": 1,
                        "track_metadata": {"artist_name": "Radiohead", "track_name": format!("Song {at}")}})
                })
                .collect();
            ResponseTemplate::new(200).set_body_json(
                json!({"count": feedback.len(), "feedback": feedback, "offset": offset, "total_count": loved}),
            )
        })
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn listenbrainz_is_read_to_its_first_listen() {
    let server = listenbrainz(&[900, 800, 700, 700, 600, 500, 400, 300], 7).await;
    let bundle = extract_listenbrainz_live("anna", &server.uri())
        .await
        .expect("the profile is read");
    assert_eq!(bundle.play_events.len(), 8);
    assert_eq!(bundle.annotations.len(), 7);
    assert!(bundle.annotations.iter().all(|ann| ann.starred_utc.is_some()));
    assert_eq!(bundle.warnings, Vec::<String>::new());
}

#[tokio::test]
async fn a_listenbrainz_that_stops_answering_says_how_much_is_missing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/1/user/anna/listen-count"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"payload": {"count": 5000}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let bundle = extract_listenbrainz_live("anna", &server.uri())
        .await
        .expect("the profile is read");
    assert_eq!(
        bundle.warnings,
        [
            "Only 0 of 5000 ListenBrainz listens could be read (it answered with an error (503)). Scan again, or drop your ListenBrainz export ZIP.",
            "Your loved songs in ListenBrainz are incomplete: none could be read (it answered with an error (503)).",
        ]
    );
}

#[test]
fn loved_songs_of_lastfm_are_hearts_and_no_plays() {
    let csv = "artist,album,track,uts\nRadiohead,Kid A,Idioteque,1733011200\n";
    let bundle = extract_scrobble_export_files(&[file("lovedtracks.csv", csv)], SourceKind::LastFm)
        .expect("the list is read");
    assert!(bundle.play_events.is_empty());
    assert_eq!(bundle.annotations[0].play_count, 0);
    assert_eq!(
        bundle.annotations[0].starred_utc.as_deref(),
        Some("2024-12-01T00:00:00.000Z")
    );
}

#[test]
fn an_apple_library_brings_added_dates_and_counts_what_a_playlist_lost() {
    let xml = "<plist><dict><key>Tracks</key><dict>\
        <key>101</key><dict><key>Track ID</key><integer>101</integer><key>Name</key><string>Idioteque</string>\
        <key>Artist</key><string>Radiohead</string><key>Date Added</key><date>2019-03-04T05:06:07Z</date></dict>\
        </dict><key>Playlists</key><array><dict><key>Name</key><string>Mix</string><key>Playlist Items</key><array>\
        <dict><key>Track ID</key><integer>101</integer></dict><dict><key>Track ID</key><integer>999</integer></dict>\
        </array></dict></array></dict></plist>";
    let bundle = extract_apple_files(&[file("Library.xml", xml)]).expect("the library is read");
    assert_eq!(bundle.tracks[0].added_ms, Some(1_551_675_967_000));
    assert_eq!(
        bundle.warnings,
        ["The playlist \"Mix\" arrives without 1 song that the library file doesn't describe."]
    );
}

#[test]
fn a_playlist_file_that_holds_nothing_is_named() {
    let bundle = extract_playlist_files(&[
        file(
            "Good.m3u8",
            "#EXTM3U\n#EXTINF:251,Radiohead - Idioteque\n/music/01.flac\n",
        ),
        file("Empty.m3u8", "#EXTM3U\n"),
    ])
    .expect("the good one is read");
    assert_eq!(
        bundle.warnings,
        ["Octo found no songs it could read in this file: \"Empty.m3u8\"."]
    );
}

fn likes(bundle: &MigrationBundle) -> Vec<(&str, Option<&str>)> {
    bundle
        .annotations
        .iter()
        .filter(|ann| ann.starred && matches!(ann.kind, AnnotationKind::Song))
        .map(|ann| (title(bundle, ann.track_idx), ann.starred_utc.as_deref()))
        .collect()
}

#[test]
fn only_a_list_of_likes_gives_likes_whatever_the_file_came_from() {
    let csv = "Title,Artist,Added At\nIdioteque,Radiohead,2020-01-01T00:00:00Z\n";
    let liked = [("Idioteque", Some("2020-01-01T00:00:00.000Z"))];
    let spotify = |name: &str| {
        extract_spotify_or_csv_files(&[file(name, csv)], SourceKind::Spotify).expect("the list is read")
    };
    let apple = |name: &str| extract_apple_files(&[file(name, csv)]).expect("the list is read");
    let plain = |name: &str| extract_playlist_files(&[file(name, csv)]).expect("the list is read");
    assert_eq!(likes(&spotify("Liked_Songs.csv")), liked);
    assert_eq!(likes(&apple("Favorite Songs.csv")), liked);
    assert_eq!(likes(&plain("Liked Songs (1).csv")), liked);
    for name in ["Songs Mum liked.csv", "Most liked 2024.csv"] {
        assert_eq!(likes(&spotify(name)), [], "{name}");
        assert_eq!(likes(&apple(name)), [], "{name}");
        assert_eq!(likes(&plain(name)), [], "{name}");
    }
}

#[test]
fn an_album_loved_in_itunes_is_liked_once() {
    let song = |id: u32, name: &str| {
        format!(
            "<key>{id}</key><dict><key>Track ID</key><integer>{id}</integer><key>Name</key><string>{name}</string>\
             <key>Artist</key><string>Radiohead</string><key>Album</key><string>Kid A</string>\
             <key>Album Loved</key><true/></dict>"
        )
    };
    let xml = format!(
        "<plist><dict><key>Tracks</key><dict>{}{}</dict></dict></plist>",
        song(101, "Idioteque"),
        song(102, "Kid A")
    );
    let bundle = extract_apple_files(&[file("Library.xml", &xml)]).expect("the library is read");
    let kid_a = AnnotationKind::Album {
        title: "Kid A".to_string(),
        album_artist: "Radiohead".to_string(),
        year: None,
    };
    let loved: Vec<&AnnotationKind> = bundle
        .annotations
        .iter()
        .filter(|ann| ann.starred)
        .map(|ann| &ann.kind)
        .collect();
    assert_eq!(loved, [&kid_a], "and none of its songs on their own");
}
