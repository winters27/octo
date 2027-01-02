//! The discovery labels through the assembled pipeline: `rest/search3` and the native
//! `/api/song?title=...` search both answer with rows that say which service suggested them
//! (`octoSuggestedBy`), the video upload ahead of the song release of the same recording.

use axum::http::StatusCode;
use octo_core::settings::{AppSettings, SubsonicSettings};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::route_tests::{Reply, app, get};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;

/// Navidrome with an empty library: the local half of either search shape is empty, so the
/// page is discovery's alone. Deezer is pointed here too — it reads nothing it can parse,
/// so no test reaches the network.
#[derive(Clone, Default)]
struct EmptyLibrary;

impl Respond for EmptyLibrary {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        if path.starts_with("/rest/search") {
            return ResponseTemplate::new(200).set_body_string(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","searchResult3":{}}}"#,
            );
        }
        if path == "/api/song" {
            return ResponseTemplate::new(200)
                .set_body_string("[]")
                .insert_header("X-Total-Count", "0");
        }
        ResponseTemplate::new(404)
    }
}

/// The shim's YouTube Music answer for "K3KHA - Lost in Sound": the videos filter has the
/// upload the query means, the songs catalog the release of the same recording (the measured
/// live shape) and an unrelated row each.
async fn you_tube_music(shim: &MockServer) {
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "songs"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"rwqD5PrajEA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619,"album":"Weightless Orbit"},
                {"videoId":"jenks111111","title":"Lost In The Sound","artists":["Jenks (UK)"],"durationSeconds":360}
            ]}"#,
        ))
        .mount(shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "videos"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"videoId":"vBvDiLKTDWA","title":"Lost in Sound","artists":["K3KHA"],"durationSeconds":619},
                {"videoId":"R-JnkBpJuNs","title":"K3KHA – Deep Minimal Techno Set 2025","artists":["K3KHA"],"durationSeconds":3403}
            ]}"#,
        ))
        .mount(shim)
        .await;
}

/// The assembled app: Navidrome empty, the shim on a wiremock server, no Last.fm key (the
/// YouTube half answers on its own).
async fn labeled_discovery() -> (MockServer, octo_gate_ticket::Guarded<AppState>, App) {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(EmptyLibrary)
        .mount(&navidrome)
        .await;
    let shim = MockServer::start().await;
    you_tube_music(&shim).await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                wait_for_search_durations: false,
                enable_deep_search: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            deezer_base_url: Some(navidrome.uri()),
            raw_settings: vec![("YouTube:ShimUrl".into(), shim.uri())],
            ..Default::default()
        },
    );
    let app = app((*state).clone());
    (shim, state, app)
}

/// The rows of a `search3` answer, with each row's `octoSuggestedBy`.
fn songs_of(reply: &Reply) -> Vec<serde_json::Value> {
    reply.json()["subsonic-response"]["searchResult3"]["song"]
        .as_array()
        .unwrap_or_else(|| panic!("the song rows: {}", reply.body))
        .clone()
}

/// `rest/search3` answers with the video upload and the song release of the query's own
/// recording as two rows, each labeled with its catalog, the video first, and the video row is
/// registered with the upload it names.
#[tokio::test]
async fn a_search3_answer_labels_its_discovery_rows_by_service() {
    let (_shim, state, app) = labeled_discovery().await;

    let reply = get(
        &app,
        "/rest/search3?query=K3KHA%20-%20Lost%20in%20Sound&songCount=20&songOffset=0\
         &albumCount=0&artistCount=0&u=tester&t=token&s=salt&v=1.16.1&c=test&f=json",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let rows = songs_of(&reply);
    let label_of = |row: &serde_json::Value| row["octoSuggestedBy"].as_str().unwrap_or_default().to_string();
    let video = rows.iter().position(|r| label_of(r) == "YouTube Music (video)");
    let song = rows.iter().position(|r| label_of(r) == "YouTube Music (song)");
    let (video, song) = (video.expect("a video row"), song.expect("a song row"));
    assert!(video < song, "the upload the query means leads: {rows:?}");
    // The video row is the upload itself, registered with its video and its length.
    let video_id = rows[video]["id"].as_str().expect("an id");
    let routing = state
        .external_id_registry
        .lookup(video_id)
        .expect("registered")
        .snapshot();
    assert_eq!(routing.you_tube_id.as_deref(), Some("vBvDiLKTDWA"));
    assert_eq!(routing.duration, Some(619));
    assert_eq!(rows[video]["duration"], 619);
    // The song row is its own row beside it, the release's album on it.
    assert_eq!(rows[song]["album"], "Weightless Orbit");
}

/// Search3 returns discovery album and artist cards from all three sources with artwork ids
/// and source links, beside an empty library.
#[tokio::test]
async fn search3_answers_with_discovery_album_and_artist_cards() {
    let (shim, _state, app) = labeled_discovery().await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"bc:a:social","title":"Social Introduction",
                "artists":["Def Letter"],"artistRef":"bc:b:def",
                "coverArtUrl":"https://f4.bcbits.com/img/a.jpg"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"ytm:album:M1","title":"Ytm Album","artists":["Def Letter"],
                "artistRef":"ytm:artist:U1","coverArtUrl":"https://i/ytm"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"sc:p:9","title":"SC Set","artists":["Def Letter"],
                "artistRef":"sc:u:9","coverArtUrl":"https://i/sc","trackCount":4}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"bc:b:def","name":"Def Letter",
                "imageUrl":"https://f4.bcbits.com/img/b.jpg"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"ytm:artist:U1","name":"Ytm Artist","imageUrl":"https://i/a"}]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"sc:u:9","name":"SC Artist","imageUrl":"https://i/sca"}]}"#,
        ))
        .mount(&shim)
        .await;

    let reply = get(
        &app,
        "/rest/search3?query=Def%20Letter&songCount=20&songOffset=0&albumCount=5&artistCount=5\
         &u=tester&t=token&s=salt&v=1.16.1&c=test&f=json",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let body = &reply.json()["subsonic-response"]["searchResult3"];
    let album_names: Vec<&str> = body["album"]
        .as_array()
        .unwrap_or_else(|| panic!("album rows: {}", reply.body))
        .iter()
        .filter_map(|album| album["name"].as_str())
        .collect();
    assert!(album_names.contains(&"Social Introduction"), "{album_names:?}");
    assert!(album_names.contains(&"Ytm Album"), "{album_names:?}");
    assert!(album_names.contains(&"SC Set"), "{album_names:?}");
    let bandcamp = body["album"]
        .as_array()
        .unwrap()
        .iter()
        .find(|album| album["name"] == "Social Introduction")
        .expect("bandcamp album card");
    assert_eq!(bandcamp["artist"], "Def Letter");
    assert!(bandcamp["coverArt"].as_str().is_some_and(|id| !id.is_empty()));

    let artist_names: Vec<&str> = body["artist"]
        .as_array()
        .unwrap_or_else(|| panic!("artist rows: {}", reply.body))
        .iter()
        .filter_map(|artist| artist["name"].as_str())
        .collect();
    assert!(artist_names.contains(&"Def Letter"), "{artist_names:?}");
    assert!(artist_names.contains(&"Ytm Artist"), "{artist_names:?}");
    assert!(artist_names.contains(&"SC Artist"), "{artist_names:?}");
    let artist = body["artist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|artist| artist["name"] == "Def Letter")
        .expect("bandcamp artist card");
    assert!(artist["coverArt"].as_str().is_some_and(|id| !id.is_empty()));

    let xml = get(
        &app,
        "/rest/search3?query=Def%20Letter&songCount=20&songOffset=0&albumCount=5&artistCount=5\
         &u=tester&t=token&s=salt&v=1.16.1&c=test&f=xml",
    )
    .await;
    assert_eq!(xml.status, StatusCode::OK, "{}", xml.body);
    let text = &xml.body;
    assert!(text.contains("Social Introduction"), "{text}");
    assert!(text.contains("Ytm Artist"), "{text}");
    assert!(text.contains("coverArt="), "{text}");
}

/// SoundCloud and Bandcamp rows carry their source badge, the shim's duration, and a Bandcamp
/// album id that opens the same album page the heart follow resolves.
#[tokio::test]
async fn a_search3_answer_carries_soundcloud_and_bandcamp_rows_with_durations_and_album_ref() {
    let (shim, state, app) = labeled_discovery().await;
    Mock::given(path("/sc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:151","title":"Linguistics","artists":["Linguistics & Charlie P"],
                 "album":null,"durationSeconds":151}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Free Speech",
                 "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                 "durationSeconds":193}
            ]}"#,
        ))
        .mount(&shim)
        .await;

    let reply = get(
        &app,
        "/rest/search3?query=Linguistics%20Free%20Speech&songCount=20&songOffset=0&albumCount=0&artistCount=0&u=tester&t=token&s=salt&v=1.16.1&c=test&f=json",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let rows = songs_of(&reply);
    let by_label = |label: &str| {
        rows.iter()
            .find(|row| row["octoSuggestedBy"].as_str() == Some(label))
            .unwrap_or_else(|| panic!("a {label} row: {rows:?}"))
    };
    let soundcloud = by_label("SoundCloud");
    assert_eq!(soundcloud["title"], "Linguistics");
    assert_eq!(soundcloud["duration"], 151);
    assert_eq!(soundcloud["genre"], "SoundCloud");
    assert_eq!(soundcloud["suffix"], "m4a");
    assert_eq!(soundcloud["bitRate"], 160);
    assert_eq!(soundcloud["album"], "Linguistics");
    assert_eq!(
        soundcloud["albumId"],
        format!("{}-al", soundcloud["id"].as_str().expect("an id")),
        "a SoundCloud row shows one placeholder album id"
    );
    let soundcloud_id = soundcloud["id"].as_str().expect("an id");
    let native_songs = get(
        &app,
        "/api/song?title=Linguistics%20Free%20Speech&_start=0&_end=50",
    )
    .await;
    let native_soundcloud = native_songs
        .json()
        .as_array()
        .expect("a native array")
        .iter()
        .find(|row| row["id"].as_str() == Some(soundcloud_id))
        .cloned()
        .expect("the SoundCloud row in native search");
    assert_eq!(native_soundcloud["albumId"], soundcloud["albumId"]);
    assert_eq!(native_soundcloud["album"], soundcloud["album"]);
    let get_song = get(
        &app,
        &format!("/rest/getSong.view?id={soundcloud_id}&u=tester&t=token&s=salt&v=1.16.1&c=test&f=json"),
    )
    .await;
    let get_song_row = &get_song.json()["subsonic-response"]["song"];
    assert_eq!(get_song_row["albumId"], soundcloud["albumId"]);
    assert_eq!(get_song_row["album"], soundcloud["album"]);
    let placeholder = get(
        &app,
        &format!(
            "/rest/getAlbum.view?id={}&u=tester&t=token&s=salt&v=1.16.1&c=test&f=json",
            soundcloud["albumId"].as_str().expect("album id")
        ),
    )
    .await;
    assert_eq!(placeholder.status, StatusCode::OK, "{}", placeholder.body);
    let album_songs = placeholder.json()["subsonic-response"]["album"]["song"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(album_songs.len(), 1);
    assert_eq!(album_songs[0]["id"], soundcloud_id);
    let bandcamp = by_label("Bandcamp");
    assert_eq!(bandcamp["title"], "Free Speech");
    assert_eq!(bandcamp["album"], "Free Speech EP");
    assert_eq!(bandcamp["duration"], 193);
    assert_eq!(bandcamp["genre"], "Bandcamp");
    assert_eq!(bandcamp["suffix"], "mp3");
    assert_eq!(bandcamp["bitRate"], 128);
    let expected_album = state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        artist: Some("Linguistics & Charlie P".into()),
        album: Some("Free Speech EP".into()),
        stream_ref: Some("bc:a:def".into()),
        discovery_source: Some("Bandcamp".into()),
        ..Default::default()
    });
    assert_eq!(bandcamp["albumId"], expected_album);
}

/// A phone-style search3 with songCount 20 keeps SoundCloud and Bandcamp rows on page one even
/// when the local library has rows and YouTube Music fills its own rows with exact matches.
#[tokio::test]
async fn a_search3_page_one_reserves_soundcloud_and_bandcamp_rows_under_youtube_exact_rows() {
    let navidrome = MockServer::start().await;
    Mock::given(path("/rest/search3"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","searchResult3":{"song":[
                {"id":"local-1","title":"Free Speech","album":"Local Album","artist":"Linguistics"},
                {"id":"local-2","title":"Free Speech EP","album":"Local Album","artist":"Linguistics"}
            ]}}}"#,
        ))
        .mount(&navidrome)
        .await;
    let shim = MockServer::start().await;
    let ytm_rows: Vec<serde_json::Value> = (0..10)
        .map(|i| {
            serde_json::json!({
                "videoId": format!("yt{video:04}", video = i),
                "title": "Free Speech",
                "artists": ["Linguistics"],
                "durationSeconds": 195,
            })
        })
        .collect();
    let body = serde_json::json!({ "tracks": ytm_rows }).to_string();
    for filter in ["songs", "videos"] {
        Mock::given(path("/ytm/search"))
            .and(query_param("filter", filter))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.clone()))
            .mount(&shim)
            .await;
    }
    Mock::given(path("/sc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:501","title":"Linguistics","artists":["Linguistics"],"durationSeconds":151}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    Mock::given(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:501","albumRef":"bc:a:501","title":"Free Speech",
                 "artists":["Linguistics & Charlie P"],"album":"Free Speech EP","durationSeconds":193}
            ]}"#,
        ))
        .mount(&shim)
        .await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                wait_for_search_durations: false,
                enable_deep_search: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            deezer_base_url: Some(navidrome.uri()),
            raw_settings: vec![("YouTube:ShimUrl".into(), shim.uri())],
            ..Default::default()
        },
    );
    let app = app((*state).clone());

    let reply = get(
        &app,
        "/rest/search3?query=Linguistics%20Free%20Speech&songCount=20&songOffset=0&albumCount=0&artistCount=0&u=tester&t=token&s=salt&v=1.16.1&c=phone&f=json",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let rows = songs_of(&reply);
    assert!(rows.len() <= 20, "{}", rows.len());
    let label = |row: &serde_json::Value| row["octoSuggestedBy"].as_str().unwrap_or_default().to_string();
    let labels: Vec<String> = rows.iter().map(label).collect();
    assert!(
        labels.iter().any(|label| label == "SoundCloud"),
        "a SoundCloud row is on page one: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "Bandcamp"),
        "a Bandcamp row is on page one: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "YouTube Music (video)"),
        "YouTube's own row still leads: {labels:?}"
    );
}

/// Navidrome holding one library artist without a picture, and answering its artist info with
/// no image links.
#[derive(Clone, Default)]
struct ArtistArtLibrary;

impl Respond for ArtistArtLibrary {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        let json = request
            .url
            .query_pairs()
            .any(|(name, value)| name == "f" && value == "json");
        if path == "/search/artist" {
            return ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json");
        }
        if path.ends_with("/rest/search3") || path.ends_with("/rest/search2") {
            return ResponseTemplate::new(200).set_body_raw(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","searchResult3":{
                    "song":[],"album":[],
                    "artist":[{"id":"ar-local","name":"KMAC (G4B)","albumCount":1}]
                }}}"#,
                "application/json",
            );
        }
        if path.ends_with("/rest/getArtist") {
            return ResponseTemplate::new(200).set_body_raw(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{
                    "id":"ar-local","name":"KMAC (G4B)","albumCount":0,"album":[]
                }}}"#,
                "application/json",
            );
        }
        if path.ends_with("/rest/getArtistInfo2") || path.ends_with("/rest/getArtistInfo") {
            let key = if path.ends_with("getArtistInfo2") {
                "artistInfo2"
            } else {
                "artistInfo"
            };
            if json {
                return ResponseTemplate::new(200).set_body_raw(
                    format!(r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","{key}":{{}}}}}}"#),
                    "application/json",
                );
            }
            return ResponseTemplate::new(200).set_body_raw(
                format!(
                    "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\"><{key}></{key}></subsonic-response>"
                ),
                "application/xml",
            );
        }
        ResponseTemplate::new(404)
    }
}

/// A local artist card with no picture takes the SoundCloud artist card's artwork, and its
/// artist page and artist info answer with the source picture too.
async fn local_artist_art_fixture() -> (MockServer, MockServer, octo_gate_ticket::Guarded<AppState>, App) {
    let navidrome = MockServer::start().await;
    Mock::given(any())
        .respond_with(ArtistArtLibrary)
        .mount(&navidrome)
        .await;
    let shim = MockServer::start().await;
    Mock::given(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"artists":[]}"#))
        .mount(&shim)
        .await;
    Mock::given(path("/ytm/search"))
        .and(query_param("filter", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"artists":[]}"#))
        .mount(&shim)
        .await;
    let art = MockServer::start().await;
    Mock::given(path("/avatar.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![7, 8, 9], "image/jpeg"))
        .mount(&art)
        .await;
    let art_url = format!("{}/avatar.jpg", art.uri());
    Mock::given(path("/sc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            r#"{{"artists":[{{"artistRef":"sc:u:9","name":"KMAC (G4B)","imageUrl":"{art_url}"}}]}}"#
        )))
        .mount(&shim)
        .await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(navidrome.uri()),
                auto_detect_download_path: false,
                wait_for_search_durations: false,
                enable_deep_search: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            deezer_base_url: Some(navidrome.uri()),
            apple_catalog_base_url: Some(navidrome.uri()),
            raw_settings: vec![("YouTube:ShimUrl".into(), shim.uri())],
            ..Default::default()
        },
    );
    let app = app((*state).clone());
    (art, shim, state, app)
}

#[tokio::test]
async fn a_library_artist_without_a_picture_shows_the_discovery_artist_art() {
    let (art, _shim, _state, app) = local_artist_art_fixture().await;
    let art_url = format!("{}/avatar.jpg", art.uri());
    let auth = "u=tester&t=token&s=salt&v=1.16.1&c=test";
    let reply = get(
        &app,
        &format!(
            "/rest/search3?query=KMAC%20(G4B)&songCount=0&songOffset=0&albumCount=0&artistCount=5&{auth}&f=json"
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let artists = reply.json()["subsonic-response"]["searchResult3"]["artist"]
        .as_array()
        .expect("artist rows")
        .clone();
    assert_eq!(artists.len(), 1, "{artists:?}");
    assert_eq!(artists[0]["id"], "ar-local");
    let cover = artists[0]["coverArt"]
        .as_str()
        .expect("the local card takes the source artwork id");
    assert_ne!(cover, "ar-local");
    let image = get(
        &app,
        &format!("/rest/getCoverArt?id={cover}&size=300&c=Octo&{auth}"),
    )
    .await;
    assert_eq!(image.status, StatusCode::OK);
    assert_eq!(image.body.as_ref(), [7, 8, 9]);

    let artist = get(&app, &format!("/rest/getArtist?id=ar-local&{auth}&f=json"))
        .await
        .json();
    let artist = &artist["subsonic-response"]["artist"];
    assert_eq!(artist["name"], "KMAC (G4B)");
    let cover = artist["coverArt"].as_str().expect("artist page cover");
    assert_ne!(cover, "ar-local");
    assert_eq!(artist["artistImageUrl"], art_url);

    let info = get(&app, &format!("/rest/getArtistInfo2?id=ar-local&{auth}&f=json"))
        .await
        .json();
    let info = &info["subsonic-response"]["artistInfo2"];
    assert_eq!(info["smallImageUrl"], art_url);
    assert_eq!(info["mediumImageUrl"], art_url);
    assert_eq!(info["largeImageUrl"], art_url);

    let xml = get(&app, &format!("/rest/getArtistInfo2?id=ar-local&{auth}")).await;
    assert!(
        xml.body
            .contains(&format!("<smallImageUrl>{art_url}</smallImageUrl>")),
        "{}",
        xml.body
    );
}

/// The native `/api/song?title=...` search answers with the same labeled rows under the same
/// field name, the same order, from the same core (one build shared by both protocols).
#[tokio::test]
async fn a_native_song_search_labels_its_discovery_rows_by_service() {
    let (_shim, _state, app) = labeled_discovery().await;

    let reply = get(
        &app,
        "/api/song?title=K3KHA%20-%20Lost%20in%20Sound&_start=0&_end=50",
    )
    .await;

    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let rows = reply.json().as_array().expect("a native array").clone();
    let label_of = |row: &serde_json::Value| row["octoSuggestedBy"].as_str().unwrap_or_default().to_string();
    let video = rows.iter().position(|r| label_of(r) == "YouTube Music (video)");
    let song = rows.iter().position(|r| label_of(r) == "YouTube Music (song)");
    let (video, song) = (video.expect("a video row"), song.expect("a song row"));
    assert!(video < song, "the upload the query means leads: {rows:?}");
    assert_eq!(rows[video]["duration"], 619);
    assert_eq!(rows[video]["suffix"], "m4a");
}
