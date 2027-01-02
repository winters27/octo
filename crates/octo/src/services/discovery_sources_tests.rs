use std::time::Duration;

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn client(server: &MockServer, timeout: Duration) -> DiscoverySourcesClient {
    DiscoverySourcesClient::with_shim_url_and_timeout(Some(&server.uri()), timeout)
}

#[tokio::test]
async fn soundcloud_search_maps_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("q", "KMAC White Rhino"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:133642975","title":"White Rhino (Higher)","artists":["KMAC (G4B)"],
                 "album":null,"durationSeconds":151,"url":"https://soundcloud.com/x/y","artworkUrl":null},
                {"mediaRef":"sc:4","title":"No duration","artists":["X"],"durationSeconds":null}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_soundcloud("KMAC White Rhino", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows,
        vec![
            DiscoveryRow {
                source: SOUNDCLOUD_LABEL,
                media_ref: "sc:133642975".into(),
                album_ref: None,
                title: "White Rhino (Higher)".into(),
                artists: vec!["KMAC (G4B)".into()],
                album: None,
                duration_seconds: Some(151),
                track_number: None,
                artwork_url: None,
                artist_ref: None,
            },
            DiscoveryRow {
                source: SOUNDCLOUD_LABEL,
                media_ref: "sc:4".into(),
                album_ref: None,
                title: "No duration".into(),
                artists: vec!["X".into()],
                album: None,
                duration_seconds: None,
                track_number: None,
                artwork_url: None,
                artist_ref: None,
            },
        ]
    );
}

#[tokio::test]
async fn bandcamp_search_maps_rows_with_album_ref() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "Linguistics Free Speech"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Linguistics",
                 "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                 "durationSeconds":193,"url":"https://linguistics.bandcamp.com/track/linguistics-2"}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_bandcamp("Linguistics Free Speech", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows,
        vec![DiscoveryRow {
            source: BANDCAMP_LABEL,
            media_ref: "bc:t:abc".into(),
            album_ref: Some("bc:a:def".into()),
            title: "Linguistics".into(),
            artists: vec!["Linguistics & Charlie P".into()],
            album: Some("Free Speech EP".into()),
            duration_seconds: Some(193),
            track_number: None,
            artwork_url: None,
            artist_ref: None,
        }]
    );
}

#[tokio::test]
async fn bandcamp_album_maps_ordered_tracks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/album"))
        .and(query_param("ref", "bc:a:def"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"title":"Free Speech EP","artist":"Linguistics & Charlie P",
                "coverArtUrl":"https://f4.bcbits.com/img/3718120825_10.jpg",
                "tracks":[
                  {"mediaRef":"bc:t:abc","albumRef":"bc:a:def","title":"Linguistics",
                   "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                   "durationSeconds":193,"trackNumber":1},
                  {"mediaRef":"bc:t:second","albumRef":"bc:a:def","title":"In-sight",
                   "artists":["Linguistics & Charlie P"],"album":"Free Speech EP",
                   "durationSeconds":208,"trackNumber":2}
                ]}"#,
        ))
        .mount(&server)
        .await;

    let album = client(&server, Duration::from_secs(2))
        .bandcamp_album("bc:a:def")
        .await
        .expect("no transport error")
        .expect("an album");

    assert_eq!(album.title, "Free Speech EP");
    assert_eq!(album.artist(), "Linguistics & Charlie P");
    assert_eq!(album.source, BANDCAMP_LABEL);
    assert_eq!(album.album_ref, "bc:a:def");
    assert_eq!(
        album.cover_art_url.as_deref(),
        Some("https://f4.bcbits.com/img/3718120825_10.jpg")
    );
    assert_eq!(
        album
            .tracks
            .iter()
            .map(|t| {
                (
                    t.media_ref.as_deref(),
                    t.title.as_str(),
                    t.duration_seconds,
                    t.track_number,
                )
            })
            .collect::<Vec<_>>(),
        vec![
            (Some("bc:t:abc"), "Linguistics", Some(193), Some(1)),
            (Some("bc:t:second"), "In-sight", Some(208), Some(2)),
        ]
    );
}

#[tokio::test]
async fn rows_with_malformed_refs_are_dropped_and_bad_album_refs_are_ignored() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "bad"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"not-a-ref","title":"Bad ref","artists":["X"]},
                {"mediaRef":"sc:123","title":"Wrong source","artists":["X"]},
                {"mediaRef":"bc:t:abc","albumRef":"bc:a:def",
                 "title":"Good","artists":["X"],"album":"Album","durationSeconds":100},
                {"mediaRef":"bc:t:xyz","albumRef":"bad-album",
                 "title":"Bad album ref","artists":["X"]}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_bandcamp("bad", 5)
        .await
        .expect("no transport error")
        .expect("an answer");

    assert_eq!(
        rows.iter()
            .map(|row| (row.media_ref.as_str(), row.album_ref.as_deref()))
            .collect::<Vec<_>>(),
        vec![("bc:t:abc", Some("bc:a:def")), ("bc:t:xyz", None),]
    );
}

#[test]
fn media_file_tokens_are_short_safe_and_reversible_for_youtube_ids() {
    assert_eq!(media_file_token("dQw4w9WgXcQ"), "dQw4w9WgXcQ");
    let long = format!("bc:t:{}", "A".repeat(1000));
    let token = media_file_token(&long);
    assert!(token.len() < 32, "{token}");
    assert!(token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    assert_eq!(token, media_file_token(&long));
    assert_ne!(token, media_file_token(&format!("bc:t:{}", "B".repeat(1000))));
    assert!(is_extra_album_ref("bc:a:def"));
    assert!(is_extra_album_ref("sc:p:560825"));
    assert!(is_extra_album_ref("sc:ua:640692"));
    assert!(is_extra_album_ref("ytm:album:MPREb_1"));
    assert!(is_extra_album_ref("ytm:top:UC_1"));
    assert!(!is_extra_album_ref("bc:t:def"));
    assert!(is_extra_artist_ref("bc:b:band"));
    assert!(is_extra_artist_ref("sc:u:640692"));
    assert!(is_extra_artist_ref("ytm:artist:UC_1"));
    assert!(!is_extra_artist_ref("sc:p:560825"));
    assert!(!is_extra_artist_ref("bc:a:def"));
    assert!(!is_extra_album_ref("ytm:artist:UC_1"));
    assert!(
        is_extra_media_ref(&long),
        "a long valid Bandcamp ref is still playable"
    );
}

#[tokio::test]
async fn busy_failed_malformed_and_missing_answers_return_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("q", "busy"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("q", "bad"))
        .respond_with(ResponseTemplate::new(502).set_body_string(r#"{"error":"bc_failed"}"#))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/album"))
        .and(query_param("ref", "bc:a:bad"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;

    let c = client(&server, Duration::from_secs(2));
    assert_eq!(c.search_soundcloud("busy", 5).await.expect("ok"), None);
    assert_eq!(c.search_bandcamp("bad", 5).await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:bad").await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:missing").await.expect("ok"), None);
}

#[tokio::test]
async fn a_slow_source_times_out_to_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(300))
                .set_body_string(r#"{"tracks":[]}"#),
        )
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_millis(40))
        .search_soundcloud("slow", 5)
        .await
        .expect("no propagated error");

    assert_eq!(rows, None);
}

#[tokio::test]
async fn no_shim_url_answers_none() {
    let c = DiscoverySourcesClient::with_shim_url(None);
    assert_eq!(c.search_soundcloud("x", 5).await.expect("ok"), None);
    assert_eq!(c.search_bandcamp("x", 5).await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:a:x").await.expect("ok"), None);
    assert_eq!(c.search_soundcloud_albums("x", 3).await.expect("ok"), None);
    assert_eq!(c.search_youtube_music_artists("x", 3).await.expect("ok"), None);
    assert_eq!(
        c.youtube_music_album("ytm:album:MPREb_1").await.expect("ok"),
        None
    );
}

#[tokio::test]
async fn track_rows_parse_artwork_and_artist_ref_and_ignore_bad_art() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("q", "KMAC"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"tracks":[
                {"mediaRef":"sc:1","title":"One","artists":["A"],
                 "artworkUrl":"https://i1.sndcdn.com/art.jpg","artistRef":"sc:u:5",
                 "durationSeconds":120,"trackNumber":2},
                {"mediaRef":"sc:2","title":"Two","artists":["B"],
                 "artworkUrl":"javascript:alert(1)","artistRef":"bc:b:wrong-kind"}
            ]}"#,
        ))
        .mount(&server)
        .await;

    let rows = client(&server, Duration::from_secs(2))
        .search_soundcloud("KMAC", 5)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(
        rows[0].artwork_url.as_deref(),
        Some("https://i1.sndcdn.com/art.jpg")
    );
    assert_eq!(rows[0].artist_ref.as_deref(), Some("sc:u:5"));
    assert_eq!(rows[0].track_number, Some(2));
    assert_eq!(rows[1].artwork_url, None);
    assert_eq!(rows[1].artist_ref, None);
}

#[tokio::test]
async fn soundcloud_album_and_artist_endpoints_map_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"sc:p:560825","title":"Free Speech EP",
                "artists":["Linguistics"],"artistRef":"sc:u:640692",
                "coverArtUrl":"https://i1.sndcdn.com/set.jpg","trackCount":8,
                "url":"https://soundcloud.com/linguistics/sets/free-speech-ep"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/sc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"sc:u:640692","name":"Linguistics",
                "imageUrl":"https://i1.sndcdn.com/av.jpg","trackCount":21,
                "url":"https://soundcloud.com/linguistics"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/sc/album"))
        .and(query_param("ref", "sc:p:560825"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"title":"Free Speech EP","artist":"Linguistics","artistRef":"sc:u:640692",
                "coverArtUrl":"https://i1.sndcdn.com/set.jpg","tracks":[
                  {"mediaRef":"sc:101","albumRef":"sc:p:560825","title":"First",
                   "artists":["Linguistics"],"artistRef":"sc:u:640692","album":"Free Speech EP",
                   "durationSeconds":120,"artworkUrl":"https://i1.sndcdn.com/t.jpg","trackNumber":1},
                  {"mediaRef":"sc:102","albumRef":"sc:p:560825","title":"Second",
                   "artists":["Linguistics"],"album":"Free Speech EP","durationSeconds":180}
                ]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/sc/artist"))
        .and(query_param("ref", "sc:u:640692"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"name":"Linguistics","imageUrl":"https://i1.sndcdn.com/av.jpg",
                "albums":[{"albumRef":"sc:p:560825","title":"Free Speech EP",
                  "artists":["Linguistics"],"coverArtUrl":"https://i1.sndcdn.com/set.jpg",
                  "trackCount":8,"url":"https://soundcloud.com/linguistics/sets/free-speech-ep"}]}"#,
        ))
        .mount(&server)
        .await;
    let c = client(&server, Duration::from_secs(2));
    let albums = c
        .search_soundcloud_albums("Linguistics", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(
        albums,
        vec![DiscoveryAlbumRow {
            source: SOUNDCLOUD_LABEL,
            album_ref: "sc:p:560825".into(),
            title: "Free Speech EP".into(),
            artists: vec!["Linguistics".into()],
            artist_ref: Some("sc:u:640692".into()),
            cover_art_url: Some("https://i1.sndcdn.com/set.jpg".into()),
            year: None,
            release_type: None,
            track_count: Some(8),
        }]
    );
    let artists = c
        .search_soundcloud_artists("Linguistics", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(artists[0].artist_ref, "sc:u:640692");
    assert_eq!(artists[0].track_count, Some(21));

    let album = c
        .soundcloud_album("sc:p:560825")
        .await
        .expect("ok")
        .expect("album");
    assert_eq!(album.source, SOUNDCLOUD_LABEL);
    assert_eq!(album.album_ref, "sc:p:560825");
    assert_eq!(album.artist(), "Linguistics");
    assert_eq!(album.artist_ref.as_deref(), Some("sc:u:640692"));
    assert_eq!(album.tracks.len(), 2);
    assert_eq!(album.tracks[0].media_ref.as_deref(), Some("sc:101"));
    assert_eq!(
        album.tracks[0].artwork_url.as_deref(),
        Some("https://i1.sndcdn.com/t.jpg")
    );
    assert_eq!(album.tracks[1].track_number, None);

    let artist = c
        .soundcloud_artist("sc:u:640692")
        .await
        .expect("ok")
        .expect("artist");
    assert_eq!(artist.name, "Linguistics");
    assert_eq!(artist.image_url.as_deref(), Some("https://i1.sndcdn.com/av.jpg"));
    assert_eq!(artist.albums[0].album_ref, "sc:p:560825");
}

#[tokio::test]
async fn bandcamp_album_and_artist_endpoints_map_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("kind", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"bc:a:def","title":"Social Introduction",
                "artists":["Def Letter"],"artistRef":"bc:b:band",
                "coverArtUrl":"https://f4.bcbits.com/img/a.jpg","url":"https://defletter.bandcamp.com/album/s"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/search"))
        .and(query_param("kind", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"bc:b:band","name":"Def Letter",
                "imageUrl":"https://f4.bcbits.com/img/b.jpg","url":"https://defletter.bandcamp.com"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/bc/artist"))
        .and(query_param("ref", "bc:b:band"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"name":"Def Letter","imageUrl":"https://f4.bcbits.com/img/b.jpg",
                "albums":[{"albumRef":"bc:a:def","title":"Social Introduction",
                  "artists":["Def Letter"],"artistRef":"bc:b:band",
                  "coverArtUrl":"https://f4.bcbits.com/img/a.jpg",
                  "url":"https://defletter.bandcamp.com/album/s"}]}"#,
        ))
        .mount(&server)
        .await;
    let c = client(&server, Duration::from_secs(2));
    let albums = c
        .search_bandcamp_albums("Def Letter", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].album_ref, "bc:a:def");
    assert_eq!(albums[0].artist_ref.as_deref(), Some("bc:b:band"));
    let artists = c
        .search_bandcamp_artists("Def Letter", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(artists[0].name, "Def Letter");
    let artist = c.bandcamp_artist("bc:b:band").await.expect("ok").expect("artist");
    assert_eq!(artist.albums[0].title, "Social Introduction");
}

#[tokio::test]
async fn youtube_music_album_and_artist_endpoints_map_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ytm/search"))
        .and(query_param("filter", "albums"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"albums":[{"albumRef":"ytm:album:MPREb_1","title":"Syro",
                "artists":["Aphex Twin"],"artistRef":"ytm:artist:UC_1",
                "coverArtUrl":"https://i/544","year":2014,"releaseType":"album",
                "url":"https://music.youtube.com/playlist?list=OLAK5uy_1"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ytm/search"))
        .and(query_param("filter", "artists"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"artists":[{"artistRef":"ytm:artist:UC_1","name":"Aphex Twin",
                "imageUrl":"https://i/artist"}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ytm/album"))
        .and(query_param("ref", "ytm:album:MPREb_1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"title":"Syro","artists":["Aphex Twin"],"artistRef":"ytm:artist:UC_1",
                "coverArtUrl":"https://i/544","year":2014,"releaseType":"album",
                "tracks":[{"youTubeId":"v1","title":"minipops","artists":["Aphex Twin"],
                  "artistRef":"ytm:artist:UC_1","album":"Syro","durationSeconds":288,
                  "trackNumber":1,"artworkUrl":"https://i/544","videoType":"MUSIC_VIDEO_TYPE_ATV"},
                  {"mediaRef":"sc:99","title":"Wrong source","artists":["Aphex Twin"],
                  "durationSeconds":100}]}"#,
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ytm/artist"))
        .and(query_param("ref", "ytm:artist:UC_1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"{"name":"Aphex Twin","imageUrl":"https://i/artist",
                "albums":[{"albumRef":"ytm:album:MPREb_1","title":"Syro",
                  "artists":["Aphex Twin"],"artistRef":"ytm:artist:UC_1",
                  "coverArtUrl":"https://i/544","year":2014,"releaseType":"album",
                  "url":null}]}"#,
        ))
        .mount(&server)
        .await;
    let c = client(&server, Duration::from_secs(2));
    let albums = c
        .search_youtube_music_albums("Syro", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(albums[0].source, YOUTUBE_MUSIC_LABEL);
    assert_eq!(albums[0].album_ref, "ytm:album:MPREb_1");
    assert_eq!(albums[0].year, Some(2014));
    assert_eq!(albums[0].release_type.as_deref(), Some("album"));
    let artists = c
        .search_youtube_music_artists("Aphex Twin", 3)
        .await
        .expect("ok")
        .expect("rows");
    assert_eq!(artists[0].image_url.as_deref(), Some("https://i/artist"));
    let album = c
        .youtube_music_album("ytm:album:MPREb_1")
        .await
        .expect("ok")
        .expect("album");
    assert_eq!(album.tracks.len(), 1);
    assert_eq!(album.tracks[0].you_tube_id.as_deref(), Some("v1"));
    assert_eq!(album.tracks[0].media_ref, None);
    assert_eq!(
        album.tracks[0].video_type.as_deref(),
        Some("MUSIC_VIDEO_TYPE_ATV")
    );
    let artist = c
        .youtube_music_artist("ytm:artist:UC_1")
        .await
        .expect("ok")
        .expect("artist");
    assert_eq!(artist.albums[0].album_ref, "ytm:album:MPREb_1");
}

#[tokio::test]
async fn wrong_ref_kinds_return_none_before_any_request() {
    let c = DiscoverySourcesClient::with_shim_url_and_timeout(
        Some("http://127.0.0.1:1"),
        Duration::from_millis(50),
    );
    assert_eq!(c.soundcloud_album("bc:a:x").await.expect("ok"), None);
    assert_eq!(c.soundcloud_artist("sc:p:1").await.expect("ok"), None);
    assert_eq!(c.bandcamp_album("bc:b:x").await.expect("ok"), None);
    assert_eq!(c.bandcamp_artist("bc:a:x").await.expect("ok"), None);
    assert_eq!(c.youtube_music_album("ytm:artist:UC_1").await.expect("ok"), None);
    assert_eq!(
        c.youtube_music_artist("ytm:album:MPREb_1").await.expect("ok"),
        None
    );
}
