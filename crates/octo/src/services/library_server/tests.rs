//! Zero-Navidrome end-to-end integration test suite for Octo's own OpenSubsonic library server.
//!
//! Starts `AppState::for_tests_with` in `ServerMode::Octo` with an empty `Subsonic:Url` and a
//! real temporary music folder containing tagged MP3 files, embedded cover art, folder sidecar
//! `cover.jpg`, and synced `.lrc` lyrics, runs `OwnLibraryService` to index into `library.db`,
//! and drives real HTTP requests through the full Axum pipeline (`pipeline::build_with`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use octo_core::settings::{AppSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, embed_cover};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::manage::item_pictures::PictureOf;

mod parity_tests;

struct TestReply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    parsed: Option<Value>,
}

impl TestReply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> &Value {
        self.parsed
            .as_ref()
            .unwrap_or_else(|| panic!("expected JSON: {}", self.text()))
    }

    fn envelope(&self) -> &Value {
        &self.json()["subsonic-response"]
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(app: &App, method: Method, uri: &str, headers: &[(&str, &str)]) -> TestReply {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder.body(Body::empty()).expect("build request");
    let resp = app.clone().oneshot(req).await.expect("infallible app");
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.expect("read body").to_bytes();
    let parsed = serde_json::from_slice(&body).ok();
    TestReply {
        status,
        headers,
        body,
        parsed,
    }
}

async fn get(app: &App, uri: &str) -> TestReply {
    send(app, Method::GET, uri, &[]).await
}

async fn send_json(
    app: &App,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    payload: &Value,
) -> TestReply {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("Content-Type", "application/json");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let body = serde_json::to_vec(payload).expect("serialize json");
    let req = builder.body(Body::from(body)).expect("build request");
    let resp = app.clone().oneshot(req).await.expect("infallible app");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("read body").to_bytes();
    let parsed = serde_json::from_slice(&bytes).ok();
    TestReply {
        status,
        headers,
        body: bytes,
        parsed,
    }
}

fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Writes 20 silent MPEG-1 Layer III frames (a real MP3 that `lofty` and `TagFile` open cleanly
/// without ffmpeg).
fn write_silent_mp3(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create audio dir");
    }
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("write mp3");
}

/// Generates a solid-color 300x300 JPEG in memory.
fn make_jpeg(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let img = RgbImage::from_pixel(width, height, Rgb(color));
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 88)
        .encode_image(&img)
        .expect("encode jpeg");
    out
}

#[allow(clippy::too_many_arguments)]
fn write_tagged_mp3(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    track: u32,
    disc: u32,
    year: u32,
    genre: &str,
    embedded_jpeg: Option<Vec<u8>>,
) {
    write_silent_mp3(path);
    let mut file = TagFile::open(path).expect("open mp3 tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(track);
    file.set_disc(disc);
    file.set_year(year);
    file.set_genres(&[genre.to_string()]);
    if let Some(jpeg) = embedded_jpeg {
        embed_cover(&mut file, jpeg, "image/jpeg");
    }
    file.save_fixture().expect("save mp3 tags");
}

struct OctoHarness {
    _temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    embedded_song_path: PathBuf,
}

impl OctoHarness {
    async fn start() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let config_dir = temp.path().join("config");
        let music_dir = temp.path().join("music");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::create_dir_all(&music_dir).expect("music dir");

        // Album 1: "The Midnight" - "Endless Summer" (2016, Synthwave), embedded 300x300 JPEG art + .lrc lyrics.
        let album1_dir = music_dir.join("The Midnight").join("Endless Summer");
        let track1 = album1_dir.join("01 - Sunset.mp3");
        write_tagged_mp3(
            &track1,
            "Sunset",
            "The Midnight",
            "Endless Summer",
            1,
            1,
            2016,
            "Synthwave",
            Some(make_jpeg(300, 300, [220, 80, 40])),
        );
        std::fs::write(
            album1_dir.join("01 - Sunset.lrc"),
            "[00:01.00]Driving down the coast\n[00:04.50]Chasing the last sunset\n",
        )
        .expect("write lrc");

        let track2 = album1_dir.join("02 - Jason.mp3");
        write_tagged_mp3(
            &track2,
            "Jason",
            "The Midnight",
            "Endless Summer",
            2,
            1,
            2016,
            "Synthwave",
            Some(make_jpeg(300, 300, [220, 80, 40])),
        );

        // Album 2: "Boards of Canada" - "Geogaddi" (2002, Electronic), folder cover.jpg only (no embedded art).
        let album2_dir = music_dir.join("Boards of Canada").join("Geogaddi");
        let track3 = album2_dir.join("01 - Music Is Math.mp3");
        write_tagged_mp3(
            &track3,
            "Music Is Math",
            "Boards of Canada",
            "Geogaddi",
            1,
            1,
            2002,
            "Electronic",
            None,
        );
        std::fs::write(album2_dir.join("cover.jpg"), make_jpeg(300, 300, [40, 120, 210]))
            .expect("write folder cover");

        // Configure Octo in pure ServerMode::Octo with ZERO Navidrome URL.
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

        let overrides = TestServices {
            config_dir: Some(config_dir),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };

        let state = AppState::for_tests_with(settings, overrides);

        // Bootstrap admin owner + create non-admin listener with download_role = false.
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("bootstrap owner");
        state
            .accounts
            .create_user(CreateUserInput {
                username: "listener".to_string(),
                password: "ListenerPass123!".to_string(),
                display_name: "Listener".to_string(),
                email: "listener@octo.local".to_string(),
                is_admin: false,
                roles: UserRoles {
                    download_role: false,
                    stream_role: true,
                    ..UserRoles::default()
                },
                library_ids: vec![1],
            })
            .await
            .expect("create listener");

        // Start OwnLibraryService background worker and wait for the initial scan to index all 3 songs.
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 3 && s.pass.is_none()),
        )
        .await
        .expect("own library initial scan completed within timeout");

        let routes = app_routes(&StaticAssets::default());
        let app = build_with((*state).clone(), routes);

        Self {
            _temp: temp,
            state,
            app,
            stop,
            runner: Some(runner),
            embedded_song_path: track1,
        }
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

const OWNER_AUTH: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test";
const LISTENER_AUTH: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=test";

#[tokio::test]
async fn octo_mode_serves_full_opensubsonic_library_without_navidrome() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;

    // 1. ping (JSON, XML, JSONP), getLicense, getOpenSubsonicExtensions
    let ping_json = get(app, &format!("/rest/ping?{OWNER_AUTH}&f=json")).await;
    assert_eq!(ping_json.status, StatusCode::OK);
    let env = ping_json.envelope();
    assert_eq!(env["status"], "ok");
    assert_eq!(env["openSubsonic"], true);

    let ping_xml = get(app, &format!("/rest/ping?{OWNER_AUTH}&f=xml")).await;
    assert_eq!(ping_xml.status, StatusCode::OK);
    assert!(ping_xml.text().contains("status=\"ok\""));
    assert!(ping_xml.text().contains("openSubsonic=\"true\""));

    let ping_jsonp = get(app, &format!("/rest/ping?{OWNER_AUTH}&f=jsonp&callback=myCb")).await;
    assert_eq!(ping_jsonp.status, StatusCode::OK);
    let jsonp_text = ping_jsonp.text();
    assert!(jsonp_text.starts_with("myCb("), "jsonp: {jsonp_text}");
    assert!(jsonp_text.ends_with(");"), "jsonp: {jsonp_text}");

    let license = get(app, &format!("/rest/getLicense?{OWNER_AUTH}&f=json")).await;
    assert_eq!(license.envelope()["license"]["valid"], true);

    let exts = get(app, "/rest/getOpenSubsonicExtensions?f=json").await;
    let ext_names: Vec<&str> = exts.envelope()["openSubsonicExtensions"]
        .as_array()
        .expect("extensions array")
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(
        ext_names.contains(&"apiKeyAuthentication"),
        "missing apiKeyAuthentication: {ext_names:?}"
    );
    assert!(
        ext_names.contains(&"songLyrics"),
        "missing songLyrics: {ext_names:?}"
    );

    // 2. getMusicFolders, getIndexes, getMusicDirectory, getGenres
    let folders = get(app, &format!("/rest/getMusicFolders?{OWNER_AUTH}&f=json")).await;
    let folder_list = folders.envelope()["musicFolders"]["musicFolder"]
        .as_array()
        .expect("musicFolder array");
    assert_eq!(folder_list.len(), 1);
    assert_eq!(folder_list[0]["id"], 1);

    let indexes = get(app, &format!("/rest/getIndexes?{OWNER_AUTH}&f=json")).await;
    let idx_buckets = indexes.envelope()["indexes"]["index"]
        .as_array()
        .expect("indexes array");
    assert!(
        idx_buckets.iter().any(|b| b["name"] == "M"),
        "expected 'The Midnight' bucketed under M (ignoring 'The'): {idx_buckets:?}"
    );
    let first_dir_id = idx_buckets[0]["artist"][0]["id"]
        .as_str()
        .expect("folder id")
        .to_string();
    let dir = get(
        app,
        &format!("/rest/getMusicDirectory?{OWNER_AUTH}&f=json&id={first_dir_id}"),
    )
    .await;
    assert_eq!(dir.envelope()["status"], "ok");
    assert!(dir.envelope()["directory"]["child"].is_array());

    let genres = get(app, &format!("/rest/getGenres?{OWNER_AUTH}&f=json")).await;
    let genre_list = genres.envelope()["genres"]["genre"]
        .as_array()
        .expect("genre array");
    assert!(
        genre_list
            .iter()
            .any(|g| g["value"] == "Synthwave" && g["songCount"] == 2)
    );
    assert!(
        genre_list
            .iter()
            .any(|g| g["value"] == "Electronic" && g["songCount"] == 1)
    );

    // 3. getArtists, getArtist, getAlbum, getSong (JSON + XML)
    let artists = get(app, &format!("/rest/getArtists?{OWNER_AUTH}&f=json")).await;
    let artist_buckets = artists.envelope()["artists"]["index"]
        .as_array()
        .expect("artists index");
    let mut midnight_artist_id = String::new();
    let mut boc_artist_id = String::new();
    for bucket in artist_buckets {
        for a in bucket["artist"].as_array().into_iter().flatten() {
            match a["name"].as_str() {
                Some("The Midnight") => midnight_artist_id = a["id"].as_str().unwrap().to_string(),
                Some("Boards of Canada") => boc_artist_id = a["id"].as_str().unwrap().to_string(),
                _ => {}
            }
        }
    }
    assert!(!midnight_artist_id.is_empty(), "missing The Midnight artist");
    assert!(!boc_artist_id.is_empty(), "missing Boards of Canada artist");

    let artist_detail = get(
        app,
        &format!("/rest/getArtist?{OWNER_AUTH}&f=json&id={midnight_artist_id}"),
    )
    .await;
    let midnight_albums = artist_detail.envelope()["artist"]["album"]
        .as_array()
        .expect("artist albums");
    assert_eq!(midnight_albums.len(), 1);
    let endless_album_id = midnight_albums[0]["id"].as_str().unwrap().to_string();

    let boc_detail = get(
        app,
        &format!("/rest/getArtist?{OWNER_AUTH}&f=json&id={boc_artist_id}"),
    )
    .await;
    let geogaddi_album_id = boc_detail.envelope()["artist"]["album"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let album_detail = get(
        app,
        &format!("/rest/getAlbum?{OWNER_AUTH}&f=json&id={endless_album_id}"),
    )
    .await;
    let album_songs = album_detail.envelope()["album"]["song"]
        .as_array()
        .expect("album songs");
    assert_eq!(album_songs.len(), 2);
    assert_eq!(album_songs[0]["title"], "Sunset");
    assert_eq!(album_songs[1]["title"], "Jason");
    let sunset_song_id = album_songs[0]["id"].as_str().unwrap().to_string();

    let song_json = get(
        app,
        &format!("/rest/getSong?{OWNER_AUTH}&f=json&id={sunset_song_id}"),
    )
    .await;
    let song_obj = &song_json.envelope()["song"];
    assert_eq!(song_obj["title"], "Sunset");
    assert_eq!(song_obj["album"], "Endless Summer");
    assert_eq!(song_obj["mediaType"], "song");
    assert_eq!(song_obj["isDir"], false);
    assert_eq!(song_obj["suffix"], "mp3");
    assert_eq!(song_obj["displayArtist"], "The Midnight");

    let song_xml = get(
        app,
        &format!("/rest/getSong?{OWNER_AUTH}&f=xml&id={sunset_song_id}"),
    )
    .await;
    assert!(song_xml.text().contains("title=\"Sunset\""));
    assert!(song_xml.text().contains("mediaType=\"song\""));

    // 4. getAlbumList2 (newest, alphabeticalByName, alphabeticalByArtist, byYear, byGenre, random),
    //    getRandomSongs, getSongsByGenre
    for sort_type in ["newest", "alphabeticalByName", "alphabeticalByArtist", "random"] {
        let resp = get(
            app,
            &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type={sort_type}&size=10"),
        )
        .await;
        let list = resp.envelope()["albumList2"]["album"]
            .as_array()
            .expect("albumList2 array");
        assert_eq!(list.len(), 2, "sort_type={sort_type}");
    }
    let by_year = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=byYear&fromYear=2010&toYear=2020"),
    )
    .await;
    assert_eq!(
        by_year.envelope()["albumList2"]["album"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        by_year.envelope()["albumList2"]["album"][0]["name"],
        "Endless Summer"
    );

    let by_genre = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=byGenre&genre=Electronic"),
    )
    .await;
    assert_eq!(
        by_genre.envelope()["albumList2"]["album"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(by_genre.envelope()["albumList2"]["album"][0]["name"], "Geogaddi");

    let random_songs = get(app, &format!("/rest/getRandomSongs?{OWNER_AUTH}&f=json&size=2")).await;
    assert_eq!(
        random_songs.envelope()["randomSongs"]["song"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let songs_by_genre = get(
        app,
        &format!("/rest/getSongsByGenre?{OWNER_AUTH}&f=json&genre=Synthwave&count=10&offset=0"),
    )
    .await;
    assert_eq!(
        songs_by_genre.envelope()["songsByGenre"]["song"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 5. search3 with real query AND Symfonium's query="" pagination
    let search_hit = get(app, &format!("/rest/search3?{OWNER_AUTH}&f=json&query=Sunset")).await;
    let found_songs = search_hit.envelope()["searchResult3"]["song"]
        .as_array()
        .expect("search3 song matches");
    assert_eq!(found_songs.len(), 1);
    assert_eq!(found_songs[0]["title"], "Sunset");

    let symfonium_sync = get(
        app,
        &format!(
            "/rest/search3?{OWNER_AUTH}&f=json&query=%22%22&artistCount=10&albumCount=10&songCount=2&songOffset=0"
        ),
    )
    .await;
    let sync_res = &symfonium_sync.envelope()["searchResult3"];
    assert_eq!(sync_res["artist"].as_array().unwrap().len(), 2);
    assert_eq!(sync_res["album"].as_array().unwrap().len(), 2);
    assert_eq!(sync_res["song"].as_array().unwrap().len(), 2);

    let symfonium_page2 = get(
        app,
        &format!(
            "/rest/search3?{OWNER_AUTH}&f=json&query=%22%22&artistCount=0&albumCount=0&songCount=2&songOffset=2"
        ),
    )
    .await;
    assert_eq!(
        symfonium_page2.envelope()["searchResult3"]["song"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 6. getCoverArt (embedded art + folder art + ?size=100 resize + Last-Modified and ETag)
    let embedded_art = get(
        app,
        &format!("/rest/getCoverArt?{OWNER_AUTH}&id=mf-{sunset_song_id}"),
    )
    .await;
    assert_eq!(embedded_art.status, StatusCode::OK);
    assert!(embedded_art.header("last-modified").is_some());
    assert!(embedded_art.header("etag").is_some());
    assert_eq!(cover_image::measure(&embedded_art.body), Some((300, 300)));

    let resized_art = get(
        app,
        &format!("/rest/getCoverArt?{OWNER_AUTH}&id=mf-{sunset_song_id}&size=100"),
    )
    .await;
    assert_eq!(resized_art.status, StatusCode::OK);
    assert!(resized_art.header("last-modified").is_some());
    assert!(resized_art.header("etag").is_some());
    assert_eq!(cover_image::measure(&resized_art.body), Some((100, 100)));

    let folder_art = get(
        app,
        &format!("/rest/getCoverArt?{OWNER_AUTH}&id=al-{geogaddi_album_id}"),
    )
    .await;
    assert_eq!(folder_art.status, StatusCode::OK);
    assert!(folder_art.header("last-modified").is_some());
    assert!(folder_art.header("etag").is_some());
    assert_eq!(cover_image::measure(&folder_art.body), Some((300, 300)));

    // 7. getLyricsBySongId (.lrc synced structuredLyrics) and legacy getLyrics
    let structured = get(
        app,
        &format!("/rest/getLyricsBySongId?{OWNER_AUTH}&f=json&id={sunset_song_id}"),
    )
    .await;
    let lyrics_entries = structured.envelope()["lyricsList"]["structuredLyrics"]
        .as_array()
        .expect("structuredLyrics array");
    assert_eq!(lyrics_entries.len(), 1);
    assert_eq!(lyrics_entries[0]["synced"], true);
    let lyric_lines = lyrics_entries[0]["line"].as_array().expect("lyric lines");
    assert_eq!(lyric_lines.len(), 2);
    assert_eq!(lyric_lines[0]["start"], 1000);
    assert_eq!(lyric_lines[0]["value"], "Driving down the coast");

    let legacy = get(
        app,
        &format!("/rest/getLyrics?{OWNER_AUTH}&f=json&artist=The%20Midnight&title=Sunset"),
    )
    .await;
    let legacy_val = legacy.envelope()["lyrics"]["value"].as_str().unwrap_or("");
    assert!(legacy_val.contains("Driving down the coast"));

    // 8. stream (200 full, Range 0-63 -> 206 + exact Content-Range, invalid Range -> 416, HEAD)
    let disk_bytes = std::fs::read(&harness.embedded_song_path).expect("read disk mp3");
    let full_len = disk_bytes.len();

    let stream_full = get(app, &format!("/rest/stream?{OWNER_AUTH}&id={sunset_song_id}")).await;
    assert_eq!(stream_full.status, StatusCode::OK);
    assert_eq!(stream_full.body.as_ref(), disk_bytes.as_slice());
    assert_eq!(stream_full.header("accept-ranges"), Some("bytes"));
    assert!(stream_full.header("etag").is_some());
    assert!(stream_full.header("last-modified").is_some());

    let stream_range = send(
        app,
        Method::GET,
        &format!("/rest/stream?{OWNER_AUTH}&id={sunset_song_id}"),
        &[("Range", "bytes=0-63")],
    )
    .await;
    assert_eq!(stream_range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        stream_range.header("content-range"),
        Some(format!("bytes 0-63/{full_len}").as_str())
    );
    assert_eq!(stream_range.body.len(), 64);
    assert_eq!(stream_range.body.as_ref(), &disk_bytes[..64]);

    let stream_416 = send(
        app,
        Method::GET,
        &format!("/rest/stream?{OWNER_AUTH}&id={sunset_song_id}"),
        &[("Range", "bytes=999999999-")],
    )
    .await;
    assert_eq!(stream_416.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        stream_416.header("content-range"),
        Some(format!("bytes */{full_len}").as_str())
    );

    let stream_head = send(
        app,
        Method::HEAD,
        &format!("/rest/stream?{OWNER_AUTH}&id={sunset_song_id}"),
        &[],
    )
    .await;
    assert_eq!(stream_head.status, StatusCode::OK);
    assert!(stream_head.body.is_empty());
    assert_eq!(
        stream_head.header("content-length"),
        Some(full_len.to_string().as_str())
    );

    // 9. download (streaming 200 + Content-Disposition + Range 206 for admin; error 50 for listener)
    let dl_ok = get(app, &format!("/rest/download?{OWNER_AUTH}&id={sunset_song_id}")).await;
    assert_eq!(dl_ok.status, StatusCode::OK);
    assert!(
        dl_ok
            .header("content-disposition")
            .is_some_and(|v| v.starts_with("attachment; filename=\"")),
        "missing attachment header: {:?}",
        dl_ok.header("content-disposition")
    );
    assert_eq!(dl_ok.body.as_ref(), disk_bytes.as_slice());

    let dl_range = send(
        app,
        Method::GET,
        &format!("/rest/download?{OWNER_AUTH}&id={sunset_song_id}"),
        &[("Range", "bytes=10-29")],
    )
    .await;
    assert_eq!(dl_range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(dl_range.body.as_ref(), &disk_bytes[10..30]);

    let dl_refused = get(
        app,
        &format!("/rest/download?{LISTENER_AUTH}&f=json&id={sunset_song_id}"),
    )
    .await;
    assert_eq!(dl_refused.status, StatusCode::OK);
    assert_eq!(dl_refused.envelope()["status"], "failed");
    assert_eq!(dl_refused.envelope()["error"]["code"], 50);

    // 10. getScanStatus and startScan (admin ok; listener refused with error 50)
    let scan_status = get(app, &format!("/rest/getScanStatus?{OWNER_AUTH}&f=json")).await;
    assert_eq!(scan_status.envelope()["status"], "ok");
    assert_eq!(scan_status.envelope()["scanStatus"]["count"], 3);

    let scan_admin = get(app, &format!("/rest/startScan?{OWNER_AUTH}&f=json")).await;
    assert_eq!(scan_admin.envelope()["status"], "ok");

    let scan_refused = get(app, &format!("/rest/startScan?{LISTENER_AUTH}&f=json")).await;
    assert_eq!(scan_refused.envelope()["status"], "failed");
    assert_eq!(scan_refused.envelope()["error"]["code"], 50);

    // 11. Alias resolution (song_alias, album_alias, artist_alias)
    let store = harness
        .state
        .own_library
        .live_store()
        .expect("live library.db store");
    let song_id_for_alias = sunset_song_id.clone();
    let album_id_for_alias = endless_album_id.clone();
    let artist_id_for_alias = midnight_artist_id.clone();
    store
        .write(move |tx| {
            let sk: i64 = tx.query_row("SELECT sk FROM song WHERE id = ?1", [&song_id_for_alias], |r| {
                r.get(0)
            })?;
            let ak: i64 = tx.query_row("SELECT ak FROM album WHERE id = ?1", [&album_id_for_alias], |r| {
                r.get(0)
            })?;
            let rk: i64 = tx.query_row(
                "SELECT rk FROM artist WHERE id = ?1",
                [&artist_id_for_alias],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO song_alias (id, sk) VALUES ('legacy-song-alias', ?1)",
                [sk],
            )?;
            tx.execute(
                "INSERT INTO album_alias (id, ak) VALUES ('legacy-album-alias', ?1)",
                [ak],
            )?;
            tx.execute(
                "INSERT INTO artist_alias (id, rk) VALUES ('legacy-artist-alias', ?1)",
                [rk],
            )?;
            Ok(())
        })
        .await
        .expect("insert aliases");

    let song_alias = get(
        app,
        &format!("/rest/getSong?{OWNER_AUTH}&f=json&id=legacy-song-alias"),
    )
    .await;
    assert_eq!(song_alias.envelope()["song"]["id"], sunset_song_id);
    assert_eq!(song_alias.envelope()["song"]["title"], "Sunset");

    let album_alias = get(
        app,
        &format!("/rest/getAlbum?{OWNER_AUTH}&f=json&id=legacy-album-alias"),
    )
    .await;
    assert_eq!(album_alias.envelope()["album"]["id"], endless_album_id);
    assert_eq!(album_alias.envelope()["album"]["name"], "Endless Summer");

    let artist_alias = get(
        app,
        &format!("/rest/getArtist?{OWNER_AUTH}&f=json&id=legacy-artist-alias"),
    )
    .await;
    assert_eq!(artist_alias.envelope()["artist"]["id"], midnight_artist_id);
    assert_eq!(artist_alias.envelope()["artist"]["name"], "The Midnight");

    // 12. Admin status (/api/admin/status + /api/admin/library-status) healthy with zero Navidrome URL
    let admin_status = get(app, "/api/admin/status").await;
    assert_eq!(admin_status.status, StatusCode::OK);
    let status_json = admin_status.json();
    assert_eq!(status_json["serverMode"], "octo");
    assert_eq!(status_json["services"]["navidrome"]["ok"], true);
    let detail = status_json["services"]["navidrome"]["detail"]
        .as_str()
        .unwrap_or("");
    assert!(
        !detail.contains("Not set up"),
        "Octo mode must not report Navidrome unconfigured: {detail}"
    );
    assert_eq!(status_json["library"]["songs"], 3);
    assert_eq!(status_json["library"]["albums"], 2);
    assert_eq!(status_json["rescanAuthenticated"], true);

    let lib_status = get(app, "/api/admin/library-status").await;
    assert_eq!(lib_status.status, StatusCode::OK);
    let lib_json = lib_status.json();
    assert_eq!(lib_json["serverMode"], "octo");
    assert_eq!(lib_json["rescanAuthenticated"], true);
    assert_eq!(lib_json["visibleToOcto"], true);

    // Bonus: verify NavidromeIdentityService::get_scan_auth resolves owner in Octo mode synchronously
    let scan_auth = harness.state.navidrome_identity.get_scan_auth();
    assert!(
        matches!(scan_auth, Some((ref u, ref t, ref s)) if u == "owner" && !t.is_empty() && !s.is_empty()),
        "expected owner scan auth, got {scan_auth:?}"
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn octo_mode_serves_user_data_shares_smart_playlists_and_transcoding() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;

    // Resolve live artist, album, and song IDs from the indexed library.
    let artists = get(app, &format!("/rest/getArtists?{OWNER_AUTH}&f=json")).await;
    let mut midnight_artist_id = String::new();
    let mut boc_artist_id = String::new();
    for bucket in artists.envelope()["artists"]["index"].as_array().unwrap() {
        for a in bucket["artist"].as_array().into_iter().flatten() {
            match a["name"].as_str() {
                Some("The Midnight") => midnight_artist_id = a["id"].as_str().unwrap().to_string(),
                Some("Boards of Canada") => boc_artist_id = a["id"].as_str().unwrap().to_string(),
                _ => {}
            }
        }
    }
    let midnight_detail = get(
        app,
        &format!("/rest/getArtist?{OWNER_AUTH}&f=json&id={midnight_artist_id}"),
    )
    .await;
    let endless_album_id = midnight_detail.envelope()["artist"]["album"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let boc_detail = get(
        app,
        &format!("/rest/getArtist?{OWNER_AUTH}&f=json&id={boc_artist_id}"),
    )
    .await;
    let geogaddi_album_id = boc_detail.envelope()["artist"]["album"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let endless_album = get(
        app,
        &format!("/rest/getAlbum?{OWNER_AUTH}&f=json&id={endless_album_id}"),
    )
    .await;
    let endless_songs = endless_album.envelope()["album"]["song"].as_array().unwrap();
    let sunset_id = endless_songs[0]["id"].as_str().unwrap().to_string();
    let jason_id = endless_songs[1]["id"].as_str().unwrap().to_string();

    let geogaddi_album = get(
        app,
        &format!("/rest/getAlbum?{OWNER_AUTH}&f=json&id={geogaddi_album_id}"),
    )
    .await;
    let math_id = geogaddi_album.envelope()["album"]["song"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Insert a song alias to prove star/setRating resolve aliases to canonical live IDs.
    let lib_store = harness.state.own_library.live_store().expect("library store");
    let sunset_for_alias = sunset_id.clone();
    lib_store
        .write(move |tx| {
            let sk: i64 = tx.query_row("SELECT sk FROM song WHERE id = ?1", [&sunset_for_alias], |r| {
                r.get(0)
            })?;
            tx.execute(
                "INSERT INTO song_alias (id, sk) VALUES ('sunset-song-alias', ?1)",
                [sk],
            )?;
            Ok(())
        })
        .await
        .expect("insert song alias");

    // 1. Stars, unstar, ratings, getStarred2, live enrichment, and getAlbumList2 user sort modes.
    let star_res = get(
        app,
        &format!(
            "/rest/star?{OWNER_AUTH}&f=json&id=sunset-song-alias&albumId={endless_album_id}&artistId={midnight_artist_id}"
        ),
    )
    .await;
    assert_eq!(star_res.envelope()["status"], "ok");

    let rate_song = get(
        app,
        &format!("/rest/setRating?{OWNER_AUTH}&f=json&id={sunset_id}&rating=5"),
    )
    .await;
    assert_eq!(rate_song.envelope()["status"], "ok");
    let rate_album = get(
        app,
        &format!("/rest/setRating?{OWNER_AUTH}&f=json&id={endless_album_id}&rating=4"),
    )
    .await;
    assert_eq!(rate_album.envelope()["status"], "ok");
    let rate_album2 = get(
        app,
        &format!("/rest/setRating?{OWNER_AUTH}&f=json&id={geogaddi_album_id}&rating=5"),
    )
    .await;
    assert_eq!(rate_album2.envelope()["status"], "ok");

    let starred2 = get(app, &format!("/rest/getStarred2?{OWNER_AUTH}&f=json")).await;
    let st = &starred2.envelope()["starred2"];
    assert_eq!(st["artist"][0]["id"], midnight_artist_id);
    assert_eq!(st["album"][0]["id"], endless_album_id);
    assert_eq!(st["song"][0]["id"], sunset_id);
    assert!(st["song"][0]["starred"].is_string());
    assert_eq!(st["song"][0]["userRating"], 5);

    // Clear rating with 0 and verify unstar + re-star.
    let clear_rate = get(
        app,
        &format!("/rest/setRating?{OWNER_AUTH}&f=json&id={sunset_id}&rating=0"),
    )
    .await;
    assert_eq!(clear_rate.envelope()["status"], "ok");
    let song_after_clear = get(app, &format!("/rest/getSong?{OWNER_AUTH}&f=json&id={sunset_id}")).await;
    assert!(song_after_clear.envelope()["song"].get("userRating").is_none());
    let unstar_res = get(
        app,
        &format!("/rest/unstar?{OWNER_AUTH}&f=json&id=sunset-song-alias"),
    )
    .await;
    assert_eq!(unstar_res.envelope()["status"], "ok");
    let song_unstarred = get(app, &format!("/rest/getSong?{OWNER_AUTH}&f=json&id={sunset_id}")).await;
    assert!(song_unstarred.envelope()["song"].get("starred").is_none());
    let _ = get(app, &format!("/rest/star?{OWNER_AUTH}&f=json&id={sunset_id}")).await;
    let _ = get(
        app,
        &format!("/rest/setRating?{OWNER_AUTH}&f=json&id={sunset_id}&rating=5"),
    )
    .await;

    // 2. Scrobble (submission=false -> Now Playing; submission=true -> playCount/played, and the song stays in Now Playing until it ends).
    let np_scrobble = get(
        app,
        &format!("/rest/scrobble?{OWNER_AUTH}&f=json&id={sunset_id}&submission=false"),
    )
    .await;
    assert_eq!(np_scrobble.envelope()["status"], "ok");

    let now_playing = get(app, &format!("/rest/getNowPlaying?{OWNER_AUTH}&f=json")).await;
    let np_entries = now_playing.envelope()["nowPlaying"]["entry"]
        .as_array()
        .expect("nowPlaying entry array");
    assert_eq!(np_entries.len(), 1);
    assert_eq!(np_entries[0]["id"], sunset_id);
    assert_eq!(np_entries[0]["username"], "owner");
    assert_eq!(np_entries[0]["playerName"], "test");

    let submit_scrobble = get(
        app,
        &format!("/rest/scrobble?{OWNER_AUTH}&f=json&id={sunset_id}&submission=true"),
    )
    .await;
    assert_eq!(submit_scrobble.envelope()["status"], "ok");

    let np_after = get(app, &format!("/rest/getNowPlaying?{OWNER_AUTH}&f=json")).await;
    assert_eq!(np_after.envelope()["nowPlaying"]["entry"][0]["id"], sunset_id);

    let song_enriched = get(app, &format!("/rest/getSong?{OWNER_AUTH}&f=json&id={sunset_id}")).await;
    assert_eq!(song_enriched.envelope()["song"]["playCount"], 1);
    assert!(song_enriched.envelope()["song"]["played"].is_string());
    assert!(song_enriched.envelope()["song"]["starred"].is_string());
    assert_eq!(song_enriched.envelope()["song"]["userRating"], 5);

    let album_enriched = get(
        app,
        &format!("/rest/getAlbum?{OWNER_AUTH}&f=json&id={endless_album_id}"),
    )
    .await;
    assert_eq!(album_enriched.envelope()["album"]["playCount"], 1);
    assert!(album_enriched.envelope()["album"]["starred"].is_string());
    assert_eq!(album_enriched.envelope()["album"]["userRating"], 4);

    // getAlbumList2 user sort modes: starred, highest, frequent, recent.
    let al_starred = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=starred"),
    )
    .await;
    assert_eq!(
        al_starred.envelope()["albumList2"]["album"][0]["id"],
        endless_album_id
    );

    let al_highest = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=highest"),
    )
    .await;
    let highest_list = al_highest.envelope()["albumList2"]["album"].as_array().unwrap();
    assert_eq!(highest_list.len(), 2);
    assert_eq!(highest_list[0]["id"], geogaddi_album_id); // rating 5 before rating 4

    let al_frequent = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=frequent"),
    )
    .await;
    assert_eq!(
        al_frequent.envelope()["albumList2"]["album"][0]["id"],
        endless_album_id
    );

    let al_recent = get(
        app,
        &format!("/rest/getAlbumList2?{OWNER_AUTH}&f=json&type=recent"),
    )
    .await;
    assert_eq!(
        al_recent.envelope()["albumList2"]["album"][0]["id"],
        endless_album_id
    );

    // 3. Manual playlists: create, list, detail, update (add/remove/rename/public), non-owner error 50, delete.
    let created_pl = get(
        app,
        &format!(
            "/rest/createPlaylist?{OWNER_AUTH}&f=json&name=Night%20Drive&songId={sunset_id}&songId={jason_id}"
        ),
    )
    .await;
    assert_eq!(created_pl.envelope()["status"], "ok");
    let pl_id = created_pl.envelope()["playlist"]["id"]
        .as_str()
        .expect("playlist id")
        .to_string();
    assert_eq!(created_pl.envelope()["playlist"]["songCount"], 2);

    let upd_pl = get(
        app,
        &format!(
            "/rest/updatePlaylist?{OWNER_AUTH}&f=json&playlistId={pl_id}&name=Night%20Drive%20v2&public=true&songIdToAdd={math_id}&songIndexToRemove=1"
        ),
    )
    .await;
    assert_eq!(upd_pl.envelope()["status"], "ok");

    let fetched_pl = get(app, &format!("/rest/getPlaylist?{OWNER_AUTH}&f=json&id={pl_id}")).await;
    assert_eq!(fetched_pl.envelope()["playlist"]["name"], "Night Drive v2");
    assert_eq!(fetched_pl.envelope()["playlist"]["public"], true);
    let pl_entries = fetched_pl.envelope()["playlist"]["entry"].as_array().unwrap();
    assert_eq!(pl_entries.len(), 2);
    assert_eq!(pl_entries[0]["id"], sunset_id);
    assert_eq!(pl_entries[1]["id"], math_id);

    // Non-owner cannot delete owner's playlist (error 50).
    let del_forbidden = get(
        app,
        &format!("/rest/deletePlaylist?{LISTENER_AUTH}&f=json&id={pl_id}"),
    )
    .await;
    assert_eq!(del_forbidden.envelope()["status"], "failed");
    assert_eq!(del_forbidden.envelope()["error"]["code"], 50);

    // 4. Smart playlists via Admin API + live evaluation over OpenSubsonic getPlaylists/getPlaylist.
    let admin_hdr = &[("X-Octo-Admin", "1")];
    let preview = send_json(
        app,
        Method::POST,
        "/api/admin/smart-playlists/preview",
        admin_hdr,
        &json!({
            "rules": {
                "matchMode": "all",
                "rules": [
                    { "field": "genre", "op": "contains", "value": "Synthwave" },
                    { "field": "year", "op": "gte", "value": 2010 }
                ],
                "sort": "title",
                "order": "asc",
                "limit": 50
            }
        }),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(preview.json()["total"], 2);

    let create_sp = send_json(
        app,
        Method::POST,
        "/api/admin/smart-playlists",
        admin_hdr,
        &json!({
            "name": "Modern Synthwave",
            "comment": "Auto-populated",
            "public": true,
            "rules": {
                "matchMode": "all",
                "rules": [
                    { "field": "genre", "op": "contains", "value": "Synthwave" },
                    { "field": "year", "op": "gte", "value": 2010 }
                ],
                "sort": "title",
                "order": "asc",
                "limit": 50
            }
        }),
    )
    .await;
    assert_eq!(create_sp.status, StatusCode::OK);
    let sp_id = create_sp.json()["playlist"]["id"]
        .as_str()
        .expect("smart playlist id")
        .to_string();
    assert_eq!(create_sp.json()["playlist"]["songCount"], 2);

    let all_pls = get(app, &format!("/rest/getPlaylists?{OWNER_AUTH}&f=json")).await;
    let pl_list = all_pls.envelope()["playlists"]["playlist"].as_array().unwrap();
    assert!(pl_list.iter().any(|p| p["id"] == pl_id));
    assert!(pl_list.iter().any(|p| p["id"] == sp_id && p["songCount"] == 2));
    let sp_row = pl_list.iter().find(|p| p["id"] == sp_id).expect("the smart row");
    assert_eq!(sp_row["octoSmart"], true);
    assert_eq!(sp_row["octoRules"]["matchMode"], "all");
    let manual_row = pl_list.iter().find(|p| p["id"] == pl_id).expect("the manual row");
    assert!(
        manual_row.get("octoSmart").is_none(),
        "a manual playlist carries no smart flag"
    );
    let xml_pls = get(app, &format!("/rest/getPlaylists?{OWNER_AUTH}")).await;
    assert!(
        xml_pls.text().contains(r#"octoSmart="true""#),
        "{}",
        xml_pls.text()
    );

    let sp_detail = get(app, &format!("/rest/getPlaylist?{OWNER_AUTH}&f=json&id={sp_id}")).await;
    assert_eq!(sp_detail.envelope()["playlist"]["octoSmart"], true);
    let sp_entries = sp_detail.envelope()["playlist"]["entry"].as_array().unwrap();
    assert_eq!(sp_entries.len(), 2);
    assert_eq!(sp_entries[0]["title"], "Jason");
    assert_eq!(sp_entries[1]["title"], "Sunset");

    // Manual track mutation on a smart playlist is refused.
    let sp_mutate_refused = get(
        app,
        &format!("/rest/updatePlaylist?{OWNER_AUTH}&f=json&playlistId={sp_id}&songIdToAdd={math_id}"),
    )
    .await;
    assert_eq!(sp_mutate_refused.envelope()["status"], "failed");

    // 5. Play queues (savePlayQueue / getPlayQueue and savePlayQueueByIndex / getPlayQueueByIndex).
    let save_pq = get(
        app,
        &format!(
            "/rest/savePlayQueue?{OWNER_AUTH}&f=json&id={sunset_id}&id={jason_id}&current={jason_id}&position=42000"
        ),
    )
    .await;
    assert_eq!(save_pq.envelope()["status"], "ok");
    let get_pq = get(app, &format!("/rest/getPlayQueue?{OWNER_AUTH}&f=json")).await;
    assert_eq!(get_pq.envelope()["playQueue"]["current"], jason_id);
    assert_eq!(get_pq.envelope()["playQueue"]["position"], 42000);
    assert_eq!(
        get_pq.envelope()["playQueue"]["entry"].as_array().unwrap().len(),
        2
    );

    let save_pq_idx = get(
        app,
        &format!(
            "/rest/savePlayQueueByIndex?{OWNER_AUTH}&f=json&id={sunset_id}&id={math_id}&currentIndex=1&position=15000"
        ),
    )
    .await;
    assert_eq!(save_pq_idx.envelope()["status"], "ok");
    let get_pq_idx = get(app, &format!("/rest/getPlayQueueByIndex?{OWNER_AUTH}&f=json")).await;
    assert_eq!(get_pq_idx.envelope()["playQueueByIndex"]["currentIndex"], 1);
    assert_eq!(get_pq_idx.envelope()["playQueueByIndex"]["position"], 15000);

    let save_gone = get(
        app,
        &format!(
            "/rest/savePlayQueue?{OWNER_AUTH}&f=json&id={sunset_id}&id=gone&id={jason_id}&current=gone&position=9000"
        ),
    )
    .await;
    assert_eq!(save_gone.envelope()["status"], "ok");
    let without = get(app, &format!("/rest/getPlayQueueByIndex?{OWNER_AUTH}&f=json")).await;
    let queue = &without.envelope()["playQueueByIndex"];
    assert_eq!(queue["entry"].as_array().unwrap().len(), 2);
    assert_eq!(queue["currentIndex"], 1, "the song after the one that is gone");
    assert!(
        queue["position"].as_i64().unwrap_or(0) == 0,
        "the saved place was inside a song that is gone"
    );

    // 6. Bookmarks (createBookmark, getBookmarks, deleteBookmark).
    let create_bm = get(
        app,
        &format!("/rest/createBookmark?{OWNER_AUTH}&f=json&id={sunset_id}&position=90000&comment=Solo"),
    )
    .await;
    assert_eq!(create_bm.envelope()["status"], "ok");
    let get_bms = get(app, &format!("/rest/getBookmarks?{OWNER_AUTH}&f=json")).await;
    let bms = get_bms.envelope()["bookmarks"]["bookmark"].as_array().unwrap();
    assert_eq!(bms.len(), 1);
    assert_eq!(bms[0]["position"], 90000);
    assert_eq!(bms[0]["comment"], "Solo");
    assert_eq!(bms[0]["entry"]["id"], sunset_id);

    let del_bm = get(
        app,
        &format!("/rest/deleteBookmark?{OWNER_AUTH}&f=json&id={sunset_id}"),
    )
    .await;
    assert_eq!(del_bm.envelope()["status"], "ok");
    let bms_after = get(app, &format!("/rest/getBookmarks?{OWNER_AUTH}&f=json")).await;
    assert!(bms_after.envelope()["bookmarks"].get("bookmark").is_none());

    // 7. Shares + public player page + scoped Range stream + out-of-share 404 + expired 410.
    let create_share = get(
        app,
        &format!("/rest/createShare?{OWNER_AUTH}&f=json&id={sunset_id}&description=Road%20Trip"),
    )
    .await;
    assert_eq!(create_share.envelope()["status"], "ok");
    let share_obj = &create_share.envelope()["shares"]["share"][0];
    let share_id = share_obj["id"].as_str().expect("share id").to_string();
    assert!(
        share_obj["url"]
            .as_str()
            .unwrap()
            .contains(&format!("/share/{share_id}"))
    );

    // Public share HTML page (no credentials required!).
    let share_html = get(app, &format!("/share/{share_id}")).await;
    assert_eq!(share_html.status, StatusCode::OK);
    assert!(share_html.text().contains("Road Trip"));
    assert!(share_html.text().contains("Sunset"));

    // Public share stream 200 & 206 Range.
    let disk_bytes = std::fs::read(&harness.embedded_song_path).expect("read mp3");
    let share_stream_full = get(app, &format!("/share/{share_id}/stream/{sunset_id}")).await;
    assert_eq!(share_stream_full.status, StatusCode::OK);
    assert_eq!(share_stream_full.body.as_ref(), disk_bytes.as_slice());

    let share_stream_range = send(
        app,
        Method::GET,
        &format!("/share/{share_id}/stream/{sunset_id}"),
        &[("Range", "bytes=0-31")],
    )
    .await;
    assert_eq!(share_stream_range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(share_stream_range.body.len(), 32);

    // Out-of-share song ID strictly refused with 404!
    let share_outside = get(app, &format!("/share/{share_id}/stream/{math_id}")).await;
    assert_eq!(share_outside.status, StatusCode::NOT_FOUND);

    // Expired share returns 410 Gone.
    let past_ms = (chrono::Utc::now() - chrono::TimeDelta::hours(2)).timestamp_millis();
    let exp_share_resp = get(
        app,
        &format!("/rest/createShare?{OWNER_AUTH}&f=json&id={sunset_id}&expires={past_ms}"),
    )
    .await;
    let exp_share_id = exp_share_resp.envelope()["shares"]["share"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let exp_page = get(app, &format!("/share/{exp_share_id}")).await;
    assert_eq!(exp_page.status, StatusCode::GONE);

    let upd_share = get(
        app,
        &format!("/rest/updateShare?{OWNER_AUTH}&f=json&id={share_id}&description=Updated%20Trip"),
    )
    .await;
    assert_eq!(upd_share.envelope()["status"], "ok");
    let del_share = get(
        app,
        &format!("/rest/deleteShare?{OWNER_AUTH}&f=json&id={share_id}"),
    )
    .await;
    assert_eq!(del_share.envelope()["status"], "ok");
    assert_eq!(
        get(app, &format!("/share/{share_id}")).await.status,
        StatusCode::NOT_FOUND
    );

    // 8. Internet radio stations (admin ok, listener error 50).
    let radio_refused = get(
        app,
        &format!(
            "/rest/createInternetRadioStation?{LISTENER_AUTH}&f=json&name=SomaFM&streamUrl=https://ice1.somafm.com/groovesalad-128-mp3"
        ),
    )
    .await;
    assert_eq!(radio_refused.envelope()["status"], "failed");
    assert_eq!(radio_refused.envelope()["error"]["code"], 50);

    let radio_create = get(
        app,
        &format!(
            "/rest/createInternetRadioStation?{OWNER_AUTH}&f=json&name=SomaFM&streamUrl=https://ice1.somafm.com/groovesalad-128-mp3&homepageUrl=https://somafm.com"
        ),
    )
    .await;
    assert_eq!(radio_create.envelope()["status"], "ok");
    let radios = get(
        app,
        &format!("/rest/getInternetRadioStations?{LISTENER_AUTH}&f=json"),
    )
    .await;
    let station_list = radios.envelope()["internetRadioStations"]["internetRadioStation"]
        .as_array()
        .expect("radio stations array");
    assert_eq!(station_list.len(), 1);
    let station_id = station_list[0]["id"].as_str().unwrap().to_string();
    assert_eq!(station_list[0]["name"], "SomaFM");

    let radio_upd = get(
        app,
        &format!(
            "/rest/updateInternetRadioStation?{OWNER_AUTH}&f=json&id={station_id}&name=SomaFM%20HD&streamUrl=https://ice1.somafm.com/groovesalad-256-mp3"
        ),
    )
    .await;
    assert_eq!(radio_upd.envelope()["status"], "ok");
    let radio_del = get(
        app,
        &format!("/rest/deleteInternetRadioStation?{OWNER_AUTH}&f=json&id={station_id}"),
    )
    .await;
    assert_eq!(radio_del.envelope()["status"], "ok");

    // 9. Transcoding extension, getTranscodeDecision, player caps, and live ffmpeg transcoding.
    let exts = get(app, "/rest/getOpenSubsonicExtensions?f=json").await;
    let ext_names: Vec<&str> = exts.envelope()["openSubsonicExtensions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(
        ext_names.contains(&"transcoding"),
        "Octo mode must advertise transcoding extension: {ext_names:?}"
    );
    let exts_xml = get(app, "/rest/getOpenSubsonicExtensions?f=xml").await;
    assert!(
        ext_names.contains(&"transcodeOffset") && exts_xml.text().contains("name=\"transcodeOffset\""),
        "stream takes timeOffset here, so Octo mode lists transcodeOffset: {ext_names:?}"
    );

    // Configure per-player bitrate cap via Admin API for client "mobile".
    let cap_put = send_json(
        app,
        Method::PUT,
        "/api/admin/player-caps",
        admin_hdr,
        &json!({
            "username": "owner",
            "clientName": "mobile",
            "maxBitRate": 96,
            "format": "mp3"
        }),
    )
    .await;
    assert_eq!(cap_put.status, StatusCode::OK);
    let cap_list = get(app, "/api/admin/player-caps").await;
    assert_eq!(cap_list.json()["caps"].as_array().unwrap().len(), 1);

    // getTranscodeDecision with POST JSON clientInfo forcing transcode (opus profile + mobile 96k cap).
    let td_resp = send_json(
        app,
        Method::POST,
        &format!("/rest/getTranscodeDecision?u=owner&p=OwnerPass123!&v=1.16.1&c=mobile&f=json&mediaId={sunset_id}"),
        &[],
        &json!({
            "name": "mobile",
            "maxAudioBitrate": 128000,
            "directPlayProfiles": [{ "containers": ["flac"], "audioCodecs": ["flac"], "protocols": ["http"] }],
            "transcodingProfiles": [{ "container": "mp3", "audioCodec": "mp3", "protocol": "http" }]
        }),
    )
    .await;
    assert_eq!(td_resp.status, StatusCode::OK);
    let td = &td_resp.envelope()["transcodeDecision"];
    assert_eq!(td["canDirectPlay"], false);
    assert_eq!(td["canTranscode"], true);
    let transcode_params = td["transcodeParams"]
        .as_str()
        .expect("transcodeParams")
        .to_string();
    assert!(
        transcode_params.contains("maxBitRate=96"),
        "expected per-player 96k cap in transcodeParams, got {transcode_params}"
    );

    let require_ffmpeg = std::env::var("OCTO_TESTS_NEED_FFMPEG").is_ok();
    if require_ffmpeg || ffmpeg_available() {
        let tc_stream = get(
            app,
            &format!(
                "/rest/getTranscodeStream?{OWNER_AUTH}&mediaId={sunset_id}&transcodeParams={}",
                url::form_urlencoded::byte_serialize(transcode_params.as_bytes()).collect::<String>()
            ),
        )
        .await;
        assert_eq!(tc_stream.status, StatusCode::OK);
        assert_eq!(tc_stream.header("content-type"), Some("audio/mpeg"));
        assert_eq!(tc_stream.header("accept-ranges"), Some("none"));
        assert!(
            !tc_stream.body.is_empty(),
            "transcoded stream must return audio bytes"
        );

        let direct_tc = get(
            app,
            &format!("/rest/stream?{OWNER_AUTH}&id={sunset_id}&format=mp3&maxBitRate=64"),
        )
        .await;
        assert_eq!(direct_tc.status, StatusCode::OK);
        assert_eq!(direct_tc.header("content-type"), Some("audio/mpeg"));
        assert_eq!(direct_tc.header("accept-ranges"), Some("none"));
        assert!(!direct_tc.body.is_empty());
        let song_ms = direct_tc
            .header("x-octo-duration-ms")
            .expect("the song's length")
            .to_string();
        assert!(
            (500..=530).contains(&song_ms.parse::<u64>().expect("ms")),
            "{song_ms}"
        );

        let from_start = get(
            app,
            &format!("/rest/stream?{OWNER_AUTH}&id={sunset_id}&format=mp3&maxBitRate=64&timeOffset=0.4"),
        )
        .await;
        assert_eq!(from_start.status, StatusCode::OK);
        assert_eq!(from_start.body, direct_tc.body);
        assert_eq!(from_start.header("x-octo-duration-ms"), Some(song_ms.as_str()));
    }

    // Clean up player cap & playlists.
    let cap_del = send(
        app,
        Method::DELETE,
        "/api/admin/player-caps/owner/mobile",
        admin_hdr,
    )
    .await;
    assert_eq!(cap_del.status, StatusCode::OK);
    let _ = send(
        app,
        Method::DELETE,
        &format!("/api/admin/smart-playlists/{sp_id}"),
        admin_hdr,
    )
    .await;
    let del_pl = get(
        app,
        &format!("/rest/deletePlaylist?{OWNER_AUTH}&f=json&id={pl_id}"),
    )
    .await;
    assert_eq!(del_pl.envelope()["status"], "ok");

    harness.shutdown().await;
}

#[test]
fn jpeg_helper_produces_valid_dimensions() {
    let bytes = make_jpeg(120, 80, [10, 20, 30]);
    assert_eq!(cover_image::measure(&bytes), Some((120, 80)));
}

#[tokio::test]
async fn a_playlists_picture_is_only_for_whoever_may_open_the_playlist_and_goes_with_it() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let state = &harness.state;
    let config = harness._temp.path().join("config");
    let playlist = state
        .user_data
        .create_manual_playlist("owner", "Morning Coffee", "", false, Vec::new())
        .await
        .expect("playlist");
    let station = state
        .user_data
        .create_internet_radio("Radio Fenwick", "http://radio.example.test/live", "")
        .await
        .expect("station");
    let bare = get(
        app,
        &format!("/rest/getInternetRadioStations?{OWNER_AUTH}&f=json"),
    )
    .await;
    assert!(
        bare.envelope()["internetRadioStations"]["internetRadioStation"][0]["coverArt"].is_null(),
        "{}",
        bare.text()
    );
    for (kind, id, width) in [
        (PictureOf::Playlist, &playlist.id, 320),
        (PictureOf::Station, &station.id, 240),
    ] {
        kind.store(&config, id, &make_jpeg(width, width, [10, 200, 90]))
            .expect("picture");
    }

    let lists = get(app, &format!("/rest/getPlaylists?{OWNER_AUTH}&f=json")).await;
    let cover = lists.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("playlists")
        .iter()
        .find(|list| list["name"] == "Morning Coffee")
        .and_then(|list| list["coverArt"].as_str())
        .expect("cover")
        .to_string();
    assert!(cover.starts_with(&format!("pl-{}_", playlist.id)), "{cover}");
    let opened = get(
        app,
        &format!("/rest/getPlaylist?{OWNER_AUTH}&f=json&id={}", playlist.id),
    )
    .await;
    assert_eq!(opened.envelope()["playlist"]["coverArt"], cover.as_str());
    let stations = get(
        app,
        &format!("/rest/getInternetRadioStations?{LISTENER_AUTH}&f=json"),
    )
    .await;
    let station_cover = stations.envelope()["internetRadioStations"]["internetRadioStation"][0]["coverArt"]
        .as_str()
        .expect("station cover")
        .to_string();
    assert!(
        station_cover.starts_with(&format!("ra-{}_", station.id)),
        "{station_cover}"
    );

    let ids = [cover, format!("pl-{}", playlist.id), playlist.id.clone()];
    for size in ["", "&size=200"] {
        let side = if size.is_empty() { 320 } else { 200 };
        for id in &ids {
            let seen = get(app, &format!("/rest/getCoverArt?{OWNER_AUTH}&id={id}{size}")).await;
            assert_eq!(cover_image::measure(&seen.body), Some((side, side)), "{id}{size}");
            let hidden = get(app, &format!("/rest/getCoverArt?{LISTENER_AUTH}&id={id}{size}")).await;
            assert_ne!(hidden.body, seen.body, "{id}{size}: a private playlist's picture");
            assert_ne!(
                cover_image::measure(&hidden.body),
                Some((side, side)),
                "{id}{size}"
            );
        }
    }
    let heard = get(
        app,
        &format!("/rest/getCoverArt?{LISTENER_AUTH}&id={station_cover}"),
    )
    .await;
    assert_eq!(cover_image::measure(&heard.body), Some((240, 240)));

    let opens = format!(
        "/rest/updatePlaylist?{OWNER_AUTH}&f=json&playlistId={}&public=true",
        playlist.id
    );
    assert_eq!(get(app, &opens).await.envelope()["status"], "ok");
    let shared = get(app, &format!("/rest/getCoverArt?{LISTENER_AUTH}&id={}", ids[0])).await;
    assert_eq!(
        cover_image::measure(&shared.body),
        Some((320, 320)),
        "once it is public"
    );

    for path in [
        format!("deletePlaylist?{OWNER_AUTH}&id={}", playlist.id),
        format!("deleteInternetRadioStation?{OWNER_AUTH}&id={}", station.id),
    ] {
        assert_eq!(
            get(app, &format!("/rest/{path}&f=json")).await.envelope()["status"],
            "ok"
        );
    }
    assert!(!PictureOf::Playlist.path(&config, &playlist.id).exists());
    assert!(!PictureOf::Station.path(&config, &station.id).exists());
}

#[tokio::test]
async fn an_uploaded_artist_picture_is_served_from_the_config_folder_only_to_callers_who_see_the_artist() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    harness
        .state
        .accounts
        .create_user(CreateUserInput {
            username: "outsider".to_string(),
            password: "OutsiderPass123!".to_string(),
            display_name: "Outsider".to_string(),
            email: "outsider@octo.local".to_string(),
            is_admin: false,
            roles: UserRoles {
                stream_role: true,
                cover_art_role: true,
                ..UserRoles::default()
            },
            library_ids: Vec::new(),
        })
        .await
        .expect("create outsider");
    let outsider = "u=outsider&p=OutsiderPass123!&v=1.16.1&c=test";

    let artists = get(app, &format!("/rest/getArtists?{OWNER_AUTH}&f=json")).await;
    let midnight = artists.envelope()["artists"]["index"]
        .as_array()
        .expect("buckets")
        .iter()
        .flat_map(|bucket| bucket["artist"].as_array().into_iter().flatten())
        .find(|artist| artist["name"] == "The Midnight")
        .and_then(|artist| artist["id"].as_str())
        .expect("The Midnight is listed")
        .to_string();
    let pictures = crate::services::manage::artist_images::images_dir(&harness._temp.path().join("config"));
    std::fs::create_dir_all(&pictures).expect("pictures folder");
    std::fs::write(
        pictures.join(format!("{midnight}.jpg")),
        make_jpeg(320, 320, [10, 200, 90]),
    )
    .expect("picture");

    let seen = get(
        app,
        &format!("/rest/getCoverArt?{LISTENER_AUTH}&id=ar-{midnight}"),
    )
    .await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.text());
    assert_eq!(
        cover_image::measure(&seen.body),
        Some((320, 320)),
        "the uploaded picture, from <config>/artist-images"
    );

    let hidden = get(app, &format!("/rest/getCoverArt?{outsider}&id=ar-{midnight}")).await;
    assert_ne!(
        cover_image::measure(&hidden.body),
        Some((320, 320)),
        "no picture for an artist the caller cannot see"
    );

    // An id a merge left behind finds the picture kept under the live id.
    let store = harness
        .state
        .own_library
        .live_store()
        .expect("live library.db store");
    let live = midnight.clone();
    store
        .write(move |tx| {
            let rk: i64 = tx.query_row("SELECT rk FROM artist WHERE id = ?1", [&live], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO artist_alias (id, rk) VALUES ('merged-away-artist', ?1)",
                [rk],
            )?;
            Ok(())
        })
        .await
        .expect("an alias");
    let by_alias = get(
        app,
        &format!("/rest/getCoverArt?{LISTENER_AUTH}&id=ar-merged-away-artist"),
    )
    .await;
    assert_eq!(by_alias.status, StatusCode::OK, "{}", by_alias.text());
    assert_eq!(
        cover_image::measure(&by_alias.body),
        Some((320, 320)),
        "the live artist's picture, by its alias"
    );
    let hidden_alias = get(
        app,
        &format!("/rest/getCoverArt?{outsider}&id=ar-merged-away-artist"),
    )
    .await;
    assert_ne!(
        cover_image::measure(&hidden_alias.body),
        Some((320, 320)),
        "an alias keeps the caller's libraries"
    );

    let info = |auth: &str| format!("/rest/getArtistInfo2?{auth}&f=json&id={midnight}");
    let hidden_info = get(app, &info(outsider)).await;
    assert_eq!(
        hidden_info.envelope()["artistInfo2"],
        json!({}),
        "{}",
        hidden_info.text()
    );
    if harness.state.accounts.image_url_key().is_some() {
        let seen_info = get(app, &info(LISTENER_AUTH)).await;
        assert!(
            seen_info.envelope()["artistInfo2"]["largeImageUrl"].is_string(),
            "{}",
            seen_info.text()
        );
    }
    harness.shutdown().await;
}

#[tokio::test]
async fn smart_playlist_summary_matches_detail_for_non_empty_empty_and_unparseable_rules() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let admin_hdr = &[("X-Octo-Admin", "1")];

    let create_non_empty = send_json(
        app,
        Method::POST,
        "/api/admin/smart-playlists",
        admin_hdr,
        &json!({
            "name": "Synthwave Hits",
            "comment": "Matches two songs",
            "public": true,
            "rules": {
                "matchMode": "all",
                "rules": [
                    { "field": "genre", "op": "contains", "value": "Synthwave" }
                ],
                "sort": "title",
                "order": "asc",
                "limit": 50
            }
        }),
    )
    .await;
    assert_eq!(
        create_non_empty.status,
        StatusCode::OK,
        "{}",
        create_non_empty.text()
    );
    let non_empty_id = create_non_empty.json()["playlist"]["id"]
        .as_str()
        .expect("non-empty smart playlist id")
        .to_string();

    let create_empty = send_json(
        app,
        Method::POST,
        "/api/admin/smart-playlists",
        admin_hdr,
        &json!({
            "name": "Empty Smart",
            "comment": "Matches nothing",
            "public": true,
            "rules": {
                "matchMode": "all",
                "rules": [
                    { "field": "genre", "op": "is", "value": "NoSuchGenre" }
                ],
                "sort": "title",
                "order": "asc",
                "limit": 50
            }
        }),
    )
    .await;
    assert_eq!(create_empty.status, StatusCode::OK, "{}", create_empty.text());
    let empty_id = create_empty.json()["playlist"]["id"]
        .as_str()
        .expect("empty smart playlist id")
        .to_string();

    let bad_id = "broken-smart-playlist".to_string();
    harness.state.user_data.open_store().await.expect("userdata.db");
    let ud_conn = rusqlite::Connection::open(harness.state.user_data.db_path()).expect("open userdata.db");
    ud_conn
        .execute(
            "INSERT INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
             VALUES (?1, 'owner', 'Broken Smart', '', 1, '{\"matchMode\":\"bogus\",\"rules\":[{\"field\":\"unknown\",\"op\":\"is\",\"value\":1}]}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [&bad_id],
        )
        .expect("insert unparseable smart playlist");
    drop(ud_conn);

    let list_resp = get(app, &format!("/rest/getPlaylists?{OWNER_AUTH}&f=json")).await;
    assert_eq!(list_resp.status, StatusCode::OK, "{}", list_resp.text());
    let rows = list_resp.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("playlists array");

    for id in [&non_empty_id, &empty_id, &bad_id] {
        let summary = rows
            .iter()
            .find(|p| p["id"] == id.as_str())
            .unwrap_or_else(|| panic!("missing playlist {id} in getPlaylists"));
        let detail_resp = get(app, &format!("/rest/getPlaylist?{OWNER_AUTH}&f=json&id={id}")).await;
        assert_eq!(detail_resp.status, StatusCode::OK, "{}", detail_resp.text());
        let detail = &detail_resp.envelope()["playlist"];
        assert_eq!(summary["songCount"], detail["songCount"], "songCount for {id}");
        assert_eq!(summary["duration"], detail["duration"], "duration for {id}");
        assert_eq!(summary["coverArt"], detail["coverArt"], "coverArt for {id}");
        assert_eq!(summary["octoSmart"], detail["octoSmart"], "octoSmart for {id}");
        assert_eq!(summary["octoRules"], detail["octoRules"], "octoRules for {id}");
    }

    let non_empty_row = rows.iter().find(|p| p["id"] == non_empty_id.as_str()).unwrap();
    assert_eq!(non_empty_row["songCount"], 2);
    assert_eq!(non_empty_row["octoSmart"], true);
    assert_ne!(non_empty_row["coverArt"], format!("pl-{non_empty_id}"));

    let empty_row = rows.iter().find(|p| p["id"] == empty_id.as_str()).unwrap();
    assert_eq!(empty_row["songCount"], 0);
    assert_eq!(empty_row["duration"], 0);
    assert_eq!(empty_row["coverArt"], format!("pl-{empty_id}"));
    assert_eq!(empty_row["octoSmart"], true);

    let bad_row = rows.iter().find(|p| p["id"] == bad_id.as_str()).unwrap();
    assert_eq!(bad_row["songCount"], 0);
    assert_eq!(bad_row["duration"], 0);
    assert_eq!(bad_row["coverArt"], format!("pl-{bad_id}"));
    assert_eq!(bad_row["octoSmart"], true);

    harness.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "scale run: cargo test --release -p octo --lib s1_get_playlists_200k_scale -- --ignored --nocapture"]
async fn s1_get_playlists_200k_scale() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let admin_hdr = &[("X-Octo-Admin", "1")];
    let store = harness
        .state
        .own_library
        .live_store()
        .expect("live library.db store");

    store
        .write(|tx| {
            let mut rare_gks = Vec::with_capacity(5);
            for idx in 0..5usize {
                tx.execute(
                    "INSERT INTO genre (id, name) VALUES (?1, ?2)",
                    rusqlite::params![format!("scale-rare-genre-{idx}"), format!("RareJazz{idx}")],
                )?;
                rare_gks.push(tx.last_insert_rowid());
            }
            let mut common_gks = Vec::with_capacity(20);
            for idx in 0..20usize {
                tx.execute(
                    "INSERT INTO genre (id, name) VALUES (?1, ?2)",
                    rusqlite::params![format!("scale-common-genre-{idx}"), format!("Genre{idx}")],
                )?;
                common_gks.push(tx.last_insert_rowid());
            }
            let mut song_stmt = tx.prepare(
                "INSERT INTO song (
                    id, id_source, lib, rel_path, last_rel_path,
                    birth_utc, created_utc, created_source, updated_utc,
                    title, album, artist, album_artist, year, duration, genre, order_title
                 ) VALUES (
                    ?1, 'minted', 1, ?2, ?2,
                    1700000000000, 1700000000000, 'first-sight', 1700000000000,
                    ?3, 'Scale Album', 'Scale Artist', 'Scale Artist', ?4, 180.0, ?5, ?6
                 )",
            )?;
            let mut sg_stmt = tx.prepare("INSERT INTO song_genre (sk, gk, position) VALUES (?1, ?2, 0)")?;
            for i in 0usize..200_000 {
                let (genre_name, gk) = if i % 400 == 0 {
                    let idx = (i / 400) % 5;
                    (format!("RareJazz{idx}"), rare_gks[idx])
                } else {
                    let idx = i % 20;
                    (format!("Genre{idx}"), common_gks[idx])
                };
                let year: i64 = if i % 4 == 0 { 2022 } else { 2010 };
                let shuffled = (i * 7919) % 200_000;
                let title = format!("Track {shuffled:06}");
                let order_title = format!("track {shuffled:06}");
                let id = format!("scale-song-{i:06}");
                let rel_path = format!("scale/s-{i:06}.mp3");
                song_stmt.execute(rusqlite::params![
                    id,
                    rel_path.as_bytes(),
                    title,
                    year,
                    genre_name,
                    order_title
                ])?;
                let sk = tx.last_insert_rowid();
                sg_stmt.execute(rusqlite::params![sk, gk])?;
            }
            Ok(())
        })
        .await
        .expect("seed 200k scale songs");

    let mut run_a_ids = Vec::with_capacity(5);
    for idx in 0..5usize {
        let resp = send_json(
            app,
            Method::POST,
            "/api/admin/smart-playlists",
            admin_hdr,
            &json!({
                "name": format!("Rare Jazz {idx}"),
                "comment": "",
                "public": true,
                "rules": {
                    "matchMode": "all",
                    "rules": [
                        { "field": "genre", "op": "is", "value": format!("RareJazz{idx}") }
                    ],
                    "sort": "title",
                    "order": "asc",
                    "limit": 200
                }
            }),
        )
        .await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
        run_a_ids.push(
            resp.json()["playlist"]["id"]
                .as_str()
                .expect("run A playlist id")
                .to_string(),
        );
    }

    let uri = format!("/rest/getPlaylists?{OWNER_AUTH}&f=json");
    let t0 = std::time::Instant::now();
    let cold_a = get(app, &uri).await;
    let cold_a_ms = t0.elapsed().as_millis();
    assert_eq!(cold_a.status, StatusCode::OK, "{}", cold_a.text());

    let t1 = std::time::Instant::now();
    let second_a = get(app, &uri).await;
    let second_a_ms = t1.elapsed().as_millis();
    assert_eq!(second_a.status, StatusCode::OK, "{}", second_a.text());

    let t2 = std::time::Instant::now();
    let warm_a = get(app, &uri).await;
    let warm_a_ms = t2.elapsed().as_millis();
    assert_eq!(warm_a.status, StatusCode::OK, "{}", warm_a.text());

    let list_a = warm_a.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("run A playlists");
    assert!(list_a.len() >= 5);
    for id in &run_a_ids {
        let row = list_a.iter().find(|p| p["id"] == id.as_str()).expect("run A row");
        assert_eq!(row["songCount"], 100);
        assert_eq!(row["duration"], 18000);
    }
    println!("SPIKE RUN_A cold_ms={cold_a_ms} second_ms={second_a_ms} warm_ms={warm_a_ms}");
    assert!(warm_a_ms < 1000, "Run A warm_ms={warm_a_ms} exceeded 1000ms gate");

    for id in &run_a_ids {
        let del = send(
            app,
            Method::DELETE,
            &format!("/api/admin/smart-playlists/{id}"),
            admin_hdr,
        )
        .await;
        assert_eq!(del.status, StatusCode::OK, "{}", del.text());
    }

    let mut run_b_ids = Vec::with_capacity(5);
    for idx in 0..5usize {
        let resp = send_json(
            app,
            Method::POST,
            "/api/admin/smart-playlists",
            admin_hdr,
            &json!({
                "name": format!("Recent Years {idx}"),
                "comment": "",
                "public": true,
                "rules": {
                    "matchMode": "all",
                    "rules": [
                        { "field": "year", "op": "gte", "value": 2020 }
                    ],
                    "sort": "title",
                    "order": "asc"
                }
            }),
        )
        .await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
        run_b_ids.push(
            resp.json()["playlist"]["id"]
                .as_str()
                .expect("run B playlist id")
                .to_string(),
        );
    }

    let t3 = std::time::Instant::now();
    let cold_b = get(app, &uri).await;
    let cold_b_ms = t3.elapsed().as_millis();
    assert_eq!(cold_b.status, StatusCode::OK, "{}", cold_b.text());

    let t4 = std::time::Instant::now();
    let warm_b = get(app, &uri).await;
    let warm_b_ms = t4.elapsed().as_millis();
    assert_eq!(warm_b.status, StatusCode::OK, "{}", warm_b.text());

    let list_b = warm_b.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("run B playlists");
    assert!(list_b.len() >= 5);
    for id in &run_b_ids {
        let row = list_b.iter().find(|p| p["id"] == id.as_str()).expect("run B row");
        assert_eq!(row["songCount"], 2000);
        assert_eq!(row["duration"], 360000);
    }
    println!("SPIKE RUN_B cold_ms={cold_b_ms} warm_ms={warm_b_ms}");
    assert!(warm_b_ms < 1000, "Run B warm_ms={warm_b_ms} exceeded 1000ms gate");

    harness.shutdown().await;
}

#[tokio::test]
async fn get_playlists_summarizes_manual_local_and_external_playlists_matching_detail() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;

    let random = get(app, &format!("/rest/getRandomSongs?{OWNER_AUTH}&f=json&size=10")).await;
    assert_eq!(random.status, StatusCode::OK, "{}", random.text());
    let local_songs = random.envelope()["randomSongs"]["song"]
        .as_array()
        .expect("local songs");
    assert!(local_songs.len() >= 2);
    let song_a = local_songs[0]["id"].as_str().expect("song a").to_string();
    let song_b = local_songs[1]["id"].as_str().expect("song b").to_string();

    let ext_unbound = "ext-unbound-summary-1".to_string();
    let ext_bound = "ext-bound-summary-2".to_string();
    harness
        .state
        .user_data
        .upsert_external_tracks(&[
            crate::services::user_data::ExternalTrackRecord {
                ext_id: ext_unbound.clone(),
                track_key: "yt:unbound1".to_string(),
                title: "Cloud Track".to_string(),
                artist: "Cloud Artist".to_string(),
                album: "Cloud Album".to_string(),
                duration_secs: Some(215),
                isrc: None,
                spotify_uri: None,
                youtube_video_id: Some("dQw4w9WgXcQ".to_string()),
                source_kind: "youtube".to_string(),
                bound_song_id: None,
                bound_utc: None,
                created_utc: "2026-01-01T00:00:00Z".to_string(),
                source_path: None,
                source_roots_json: None,
                path_prefix_from: None,
                path_prefix_to: None,
            },
            crate::services::user_data::ExternalTrackRecord {
                ext_id: ext_bound.clone(),
                track_key: "yt:bound2".to_string(),
                title: "Upgraded Track".to_string(),
                artist: "Local Artist".to_string(),
                album: "Local Album".to_string(),
                duration_secs: Some(999),
                isrc: None,
                spotify_uri: None,
                youtube_video_id: Some("abcdefghijk".to_string()),
                source_kind: "youtube".to_string(),
                bound_song_id: Some(song_b.clone()),
                bound_utc: Some("2026-01-02T00:00:00Z".to_string()),
                created_utc: "2026-01-01T00:00:00Z".to_string(),
                source_path: None,
                source_roots_json: None,
                path_prefix_from: None,
                path_prefix_to: None,
            },
        ])
        .await
        .expect("seed external tracks");

    let local_pl = harness
        .state
        .user_data
        .create_manual_playlist(
            "owner",
            "Local With Dup",
            "",
            true,
            vec![song_a.clone(), song_b.clone(), song_a.clone()],
        )
        .await
        .expect("create local playlist");
    let hybrid_pl = harness
        .state
        .user_data
        .create_manual_playlist(
            "owner",
            "Hybrid Mix",
            "",
            true,
            vec![ext_unbound.clone(), ext_bound.clone(), song_a.clone()],
        )
        .await
        .expect("create hybrid playlist");
    let empty_pl = harness
        .state
        .user_data
        .create_manual_playlist("owner", "Empty Manual", "", true, Vec::new())
        .await
        .expect("create empty playlist");

    let list_resp = get(app, &format!("/rest/getPlaylists?{OWNER_AUTH}&f=json")).await;
    assert_eq!(list_resp.status, StatusCode::OK, "{}", list_resp.text());
    let rows = list_resp.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("playlists array");

    for pl_id in [&local_pl.id, &hybrid_pl.id, &empty_pl.id] {
        let summary = rows
            .iter()
            .find(|p| p["id"] == pl_id.as_str())
            .unwrap_or_else(|| panic!("missing playlist {pl_id}"));
        let detail_resp = get(app, &format!("/rest/getPlaylist?{OWNER_AUTH}&f=json&id={pl_id}")).await;
        assert_eq!(detail_resp.status, StatusCode::OK, "{}", detail_resp.text());
        let detail = &detail_resp.envelope()["playlist"];
        assert_eq!(summary["songCount"], detail["songCount"], "songCount for {pl_id}");
        assert_eq!(summary["duration"], detail["duration"], "duration for {pl_id}");
        assert_eq!(summary["coverArt"], detail["coverArt"], "coverArt for {pl_id}");
    }

    let local_row = rows.iter().find(|p| p["id"] == local_pl.id.as_str()).unwrap();
    assert_eq!(local_row["songCount"], 3);

    let hybrid_row = rows.iter().find(|p| p["id"] == hybrid_pl.id.as_str()).unwrap();
    assert_eq!(hybrid_row["songCount"], 3);

    let empty_row = rows.iter().find(|p| p["id"] == empty_pl.id.as_str()).unwrap();
    assert_eq!(empty_row["songCount"], 0);
    assert_eq!(empty_row["duration"], 0);
    assert_eq!(empty_row["coverArt"], format!("pl-{}", empty_pl.id));

    harness.shutdown().await;
}

#[tokio::test]
async fn get_scan_status_counts_the_songs_of_every_library() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;
    let uri = format!("/rest/getScanStatus?{OWNER_AUTH}&f=json");
    let alone = get(app, &uri).await.envelope()["scanStatus"]["count"]
        .as_u64()
        .expect("a count");

    let store = harness
        .state
        .own_library
        .live_store()
        .expect("live library.db store");
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO library (lib, name, root, created_utc) VALUES (2, 'Second', x'2f', 0)",
                [],
            )?;
            for i in 0..2 {
                tx.execute(
                    "INSERT INTO song (
                        id, id_source, lib, rel_path, last_rel_path,
                        birth_utc, created_utc, created_source, updated_utc,
                        title, album, artist, album_artist, year, duration, genre, order_title
                     ) VALUES (
                        ?1, 'minted', 2, ?2, ?2,
                        1700000000000, 1700000000000, 'first-sight', 1700000000000,
                        'Elsewhere', 'Second Album', 'Second Artist', 'Second Artist', 2020, 180.0, 'Rock', 'elsewhere'
                     )",
                    rusqlite::params![format!("second-song-{i}"), format!("second/s-{i}.mp3").as_bytes()],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed a second library");

    let both = get(app, &uri).await.envelope()["scanStatus"]["count"]
        .as_u64()
        .expect("a count");
    assert_eq!(both, alone + 2);

    harness.shutdown().await;
}

#[test]
fn a_search_reads_songs_past_the_first_hundred_thousand() {
    let ask = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let deep = super::search_query(&ask(&[("query", "\"\""), ("songOffset", "199500")]), 3);
    assert_eq!(deep.song_offset, 199_500);
    let v1 = super::search_query(&ask(&[("query", "x"), ("offset", "150000")]), 1);
    assert_eq!(v1.song_offset, 150_000);
    let past = super::search_query(&ask(&[("songOffset", "5000000")]), 3);
    assert_eq!(past.song_offset, super::MAX_SONG_OFFSET);
}

#[tokio::test]
async fn public_playlist_cross_library_access_and_security_invariants() {
    let harness = OctoHarness::start().await;
    let app = &harness.app;

    // Create two non-admin family users: Alice sees libraries [1, 2]; Bob sees only library [1].
    let member_roles = UserRoles {
        share_role: true,
        download_role: true,
        stream_role: true,
        cover_art_role: true,
        playlist_role: true,
        scrobbling_enabled: true,
        ..UserRoles::default()
    };

    harness
        .state
        .accounts
        .create_user(CreateUserInput {
            username: "alice".to_string(),
            password: "alice-password".to_string(),
            display_name: "Alice".to_string(),
            email: String::new(),
            is_admin: false,
            roles: member_roles.clone(),
            library_ids: vec![1, 2],
        })
        .await
        .expect("create alice");
    harness
        .state
        .accounts
        .create_user(CreateUserInput {
            username: "bob".to_string(),
            password: "bob-password".to_string(),
            display_name: "Bob".to_string(),
            email: String::new(),
            is_admin: false,
            roles: member_roles,
            library_ids: vec![1],
        })
        .await
        .expect("create bob");
    harness
        .state
        .family_store
        .upsert_member(crate::services::family::family_store::Member {
            username: "alice".to_string(),
            display_name: "Alice".to_string(),
            preset: octo_core::family::abilities::Preset::Member,
            edits: serde_json::Map::new(),
            navidrome_user_id: String::new(),
            navidrome_password: String::new(),
            personal_library_id: Some(2),
            shared_libraries: crate::services::family::family_store::SharedLibraries::All,
            account_password: String::new(),
            created: chrono::Utc::now(),
            suspended: false,
            ntfy_topic: String::new(),
        });

    // Seed library 2 (Alice's personal library) with real MP3 files + embedded art + .lrc lyrics.
    let alice_root = harness._temp.path().join("alice-music");
    let pub_dir = alice_root.join("Alice Public Artist").join("Public Album");
    let priv_dir = alice_root.join("Alice Private Artist").join("Private Album");
    let pub_mp3 = pub_dir.join("01 - Shared Gem.mp3");
    let priv_mp3 = priv_dir.join("01 - Secret Diary.mp3");
    write_tagged_mp3(
        &pub_mp3,
        "Shared Gem",
        "Alice Public Artist",
        "Public Album",
        1,
        1,
        2024,
        "Indie",
        Some(make_jpeg(200, 200, [90, 200, 140])),
    );
    std::fs::write(
        pub_dir.join("01 - Shared Gem.lrc"),
        "[00:01.00]Public playlist lyrics line\n",
    )
    .expect("write alice public lrc");
    write_tagged_mp3(
        &priv_mp3,
        "Secret Diary",
        "Alice Private Artist",
        "Private Album",
        1,
        1,
        2024,
        "Indie",
        Some(make_jpeg(200, 200, [200, 40, 40])),
    );

    let root_bytes = octo_library::LibPath::from_os(alice_root.as_os_str()).into_bytes();
    let store = harness.state.own_library.live_store().expect("live library.db");
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO library (lib, name, root, created_utc) VALUES (2, 'Alice Personal', ?1, 0)",
                [&root_bytes],
            )?;
            tx.execute(
                "INSERT INTO album (ak, lib, id, name, album_artist, rule, created_utc, updated_utc, discs)
                 VALUES (201, 2, 'alb-alice-pub', 'Public Album', 'Alice Public Artist', 'musicbrainz_albumid|albumartistid,album,albumversion', 1700000000000, 1700000000000, '{}'),
                        (202, 2, 'alb-alice-priv', 'Private Album', 'Alice Private Artist', 'musicbrainz_albumid|albumartistid,album,albumversion', 1700000000000, 1700000000000, '{}')",
                [],
            )?;
            tx.execute(
                "INSERT INTO song (
                    sk, id, id_source, lib, rel_path, last_rel_path, album_fk,
                    birth_utc, created_utc, created_source, updated_utc,
                    title, album, artist, album_artist, year, duration, genre, order_title,
                    suffix, has_cover_art
                 ) VALUES (
                    2001, 'song-alice-pub', 'minted', 2, ?1, ?1, 201,
                    1700000000000, 1700000000000, 'first-sight', 1700000000000,
                    'Shared Gem', 'Public Album', 'Alice Public Artist', 'Alice Public Artist',
                    2024, 180.0, 'Indie', 'shared gem', 'mp3', 1
                 ), (
                    2002, 'song-alice-priv', 'minted', 2, ?2, ?2, 202,
                    1700000000000, 1700000000000, 'first-sight', 1700000000000,
                    'Secret Diary', 'Private Album', 'Alice Private Artist', 'Alice Private Artist',
                    2024, 210.0, 'Indie', 'secret diary', 'mp3', 1
                 )",
                rusqlite::params![
                    b"Alice Public Artist/Public Album/01 - Shared Gem.mp3".as_slice(),
                    b"Alice Private Artist/Private Album/01 - Secret Diary.mp3".as_slice()
                ],
            )?;
            Ok(())
        })
        .await
        .expect("seed alice personal library");

    // Pick one song from the shared library (lib 1).
    let bob_auth = "u=bob&p=bob-password&v=1.16.1&c=octo-test";
    let search = get(app, &format!("/rest/search3?{bob_auth}&f=json&query=Sunset")).await;
    let shared_song_id = search.envelope()["searchResult3"]["song"][0]["id"]
        .as_str()
        .expect("shared song id")
        .to_string();

    // Create Alice's manual public playlist, private playlist, and public smart playlist.
    let pub_pl = harness
        .state
        .user_data
        .create_manual_playlist(
            "alice",
            "Alice Public Mix",
            "",
            true,
            vec!["song-alice-pub".to_string(), shared_song_id.clone()],
        )
        .await
        .expect("create public playlist");
    let _priv_pl = harness
        .state
        .user_data
        .create_manual_playlist(
            "alice",
            "Alice Private Mix",
            "",
            false,
            vec!["song-alice-priv".to_string()],
        )
        .await
        .expect("create private playlist");
    let smart_rules = crate::services::user_data::SmartPlaylistRules::default();
    let smart_pl = harness
        .state
        .user_data
        .store()
        .create_smart_playlist(
            "alice",
            "Alice Smart Public",
            "",
            true,
            &smart_rules,
            &harness.state.user_data.now_utc_str(),
        )
        .await
        .expect("create smart public playlist");

    // 1. getPlaylists + getPlaylist: Bob sees BOTH tracks on manual public playlist, and ONLY
    //    his own scoped tracks on the smart public playlist (never Alice's library 2 tracks).
    let list_resp = get(app, &format!("/rest/getPlaylists?{bob_auth}&f=json")).await;
    let rows = list_resp.envelope()["playlists"]["playlist"]
        .as_array()
        .expect("playlists");
    let pub_row = rows
        .iter()
        .find(|r| r["id"] == pub_pl.id.as_str())
        .expect("pub row");
    assert_eq!(pub_row["songCount"], 2, "{pub_row}");

    let detail = get(
        app,
        &format!("/rest/getPlaylist?{bob_auth}&f=json&id={}", pub_pl.id),
    )
    .await;
    let entry_ids: Vec<&str> = detail.envelope()["playlist"]["entry"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(entry_ids, vec!["song-alice-pub", shared_song_id.as_str()]);

    let smart_detail = get(
        app,
        &format!("/rest/getPlaylist?{bob_auth}&f=json&id={}", smart_pl.id),
    )
    .await;
    let smart_ids: Vec<&str> = smart_detail.envelope()["playlist"]["entry"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert!(
        !smart_ids.contains(&"song-alice-pub") && !smart_ids.contains(&"song-alice-priv"),
        "smart public playlist must stay caller-scoped: {smart_ids:?}"
    );

    // 2. stream / getSong / getTranscodeDecision / getLyricsBySongId / scrobble:
    //    allowed for song-alice-pub, denied for song-alice-priv.
    let stream_ok = get(app, &format!("/rest/stream?{bob_auth}&id=song-alice-pub")).await;
    assert_eq!(stream_ok.status, StatusCode::OK);
    assert!(!stream_ok.body.is_empty());

    let stream_denied = get(app, &format!("/rest/stream?{bob_auth}&f=json&id=song-alice-priv")).await;
    assert_eq!(stream_denied.envelope()["error"]["code"], 70);

    let song_ok = get(app, &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-pub")).await;
    assert_eq!(song_ok.envelope()["status"], "ok");
    assert_eq!(song_ok.envelope()["song"]["id"], "song-alice-pub");

    let song_denied = get(
        app,
        &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-priv"),
    )
    .await;
    assert_eq!(song_denied.envelope()["error"]["code"], 70);

    let td_ok = get(
        app,
        &format!("/rest/getTranscodeDecision?{bob_auth}&f=json&mediaId=song-alice-pub"),
    )
    .await;
    assert_eq!(td_ok.envelope()["status"], "ok");

    let td_denied = get(
        app,
        &format!("/rest/getTranscodeDecision?{bob_auth}&f=json&mediaId=song-alice-priv"),
    )
    .await;
    assert_eq!(td_denied.envelope()["error"]["code"], 70);

    let lyrics_ok = get(
        app,
        &format!("/rest/getLyricsBySongId?{bob_auth}&f=json&id=song-alice-pub"),
    )
    .await;
    assert!(
        lyrics_ok.text().contains("Public playlist lyrics line"),
        "{}",
        lyrics_ok.text()
    );

    let scrobble_ok = get(
        app,
        &format!("/rest/scrobble?{bob_auth}&f=json&id=song-alice-pub&submission=true"),
    )
    .await;
    assert_eq!(scrobble_ok.envelope()["status"], "ok");

    // 3. getCoverArt for mf-, al-, and pl- serves real cover art (with ETag) for public playlist
    //    tracks, and denies private tracks (returning only the undated placeholder without ETag).
    let placeholder = get(app, &format!("/rest/getCoverArt?{bob_auth}&id=mf-no-such-song")).await;
    assert!(placeholder.header("etag").is_none());
    for cover_id in [
        "mf-song-alice-pub_v1".to_string(),
        "al-alb-alice-pub_v1".to_string(),
        format!("pl-{}", pub_pl.id),
    ] {
        let art = get(app, &format!("/rest/getCoverArt?{bob_auth}&id={cover_id}")).await;
        assert_eq!(art.status, StatusCode::OK, "cover {cover_id} should resolve");
        assert!(
            art.header("etag").is_some(),
            "cover {cover_id} should serve real library art with ETag"
        );
        assert_ne!(
            art.body, placeholder.body,
            "cover {cover_id} must not fall back to placeholder"
        );
    }
    let priv_art = get(
        app,
        &format!("/rest/getCoverArt?{bob_auth}&id=mf-song-alice-priv"),
    )
    .await;
    assert!(
        priv_art.header("etag").is_none(),
        "private song art must be denied"
    );
    assert_eq!(priv_art.body, placeholder.body);
    let priv_alb_art = get(app, &format!("/rest/getCoverArt?{bob_auth}&id=al-alb-alice-priv")).await;
    assert!(
        priv_alb_art.header("etag").is_none(),
        "private album art must be denied"
    );
    assert_eq!(priv_alb_art.body, placeholder.body);

    // 4. PlayQueue preserves public playlist cross-library track for Bob.
    let save_q = get(
        app,
        &format!(
            "/rest/savePlayQueue?{bob_auth}&f=json&id={shared_song_id}&id=song-alice-pub&current=song-alice-pub"
        ),
    )
    .await;
    assert_eq!(save_q.envelope()["status"], "ok");
    let get_q = get(app, &format!("/rest/getPlayQueue?{bob_auth}&f=json")).await;
    let q_ids: Vec<&str> = get_q.envelope()["playQueue"]["entry"]
        .as_array()
        .expect("queue entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(q_ids, vec![shared_song_id.as_str(), "song-alice-pub"]);
    assert_eq!(get_q.envelope()["playQueue"]["current"], "song-alice-pub");

    // 5. Zip download of Alice's public playlist succeeds for Bob and includes Alice's track.
    let zip_resp = get(app, &format!("/rest/download?{bob_auth}&id={}", pub_pl.id)).await;
    assert_eq!(zip_resp.status, StatusCode::OK);
    assert_eq!(zip_resp.header("content-type"), Some("application/zip"));
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&zip_resp.body)).expect("valid zip");
    let zip_names: Vec<String> = (0..archive.len())
        .map(|i| {
            archive
                .by_index(i)
                .expect("entry")
                .name()
                .expect("utf8 name")
                .into_owned()
        })
        .collect();
    assert!(
        zip_names.iter().any(|n| n.contains("Shared Gem")),
        "zip must include Alice's public playlist track: {zip_names:?}"
    );

    // 6. Security invariant on createShare: Bob (non-owner) MUST NOT snapshot Alice's personal
    //    track into an unauthenticated /share/ link!
    let share_resp = get(
        app,
        &format!("/rest/createShare?{bob_auth}&f=json&id={}", pub_pl.id),
    )
    .await;
    assert_eq!(share_resp.envelope()["status"], "ok", "{}", share_resp.text());
    let share_entries: Vec<&str> = share_resp.envelope()["shares"]["share"][0]["entry"]
        .as_array()
        .expect("share entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(
        share_entries,
        vec![shared_song_id.as_str()],
        "non-owner createShare must filter by caller.scope and never leak Alice's personal track"
    );

    // 7. Native API `/api/playlist/{id}/tracks` returns BOTH tracks for Bob.
    let login = send_json(
        app,
        Method::POST,
        "/auth/login",
        &[],
        &json!({"username": "bob", "password": "bob-password"}),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let token = login.json()["token"].as_str().expect("jwt token");
    let native_tracks = send(
        app,
        Method::GET,
        &format!("/api/playlist/{}/tracks", pub_pl.id),
        &[("X-ND-Authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(native_tracks.status, StatusCode::OK, "{}", native_tracks.text());
    let native_ids: Vec<&str> = native_tracks
        .json()
        .as_array()
        .expect("native tracks array")
        .iter()
        .filter_map(|t| t["mediaFileId"].as_str())
        .collect();
    assert_eq!(native_ids, vec!["song-alice-pub", shared_song_id.as_str()]);

    // 8. Paired read endpoints: GET /api/queue, GET /api/song/{id}, getNowPlaying, getBookmarks.
    let save_q_with_priv = get(
        app,
        &format!(
            "/rest/savePlayQueue?{bob_auth}&f=json&id={shared_song_id}&id=song-alice-pub&id=song-alice-priv&current=song-alice-pub"
        ),
    )
    .await;
    assert_eq!(save_q_with_priv.envelope()["status"], "ok");

    let native_q = send(
        app,
        Method::GET,
        "/api/queue",
        &[("X-ND-Authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(native_q.status, StatusCode::OK, "{}", native_q.text());
    let native_q_ids: Vec<&str> = native_q.json()["items"]
        .as_array()
        .expect("queue items")
        .iter()
        .filter_map(|t| t["id"].as_str())
        .collect();
    assert_eq!(native_q_ids, vec![shared_song_id.as_str(), "song-alice-pub"]);
    assert_eq!(native_q.json()["current"], 1);

    let native_song_ok = send(
        app,
        Method::GET,
        "/api/song/song-alice-pub",
        &[("X-ND-Authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(native_song_ok.status, StatusCode::OK, "{}", native_song_ok.text());
    assert_eq!(native_song_ok.json()["id"], "song-alice-pub");

    let native_song_denied = send(
        app,
        Method::GET,
        "/api/song/song-alice-priv",
        &[("X-ND-Authorization", &format!("Bearer {token}"))],
    )
    .await;
    assert_eq!(native_song_denied.status, StatusCode::NOT_FOUND);

    let np_set = get(
        app,
        &format!("/rest/scrobble?{bob_auth}&f=json&id=song-alice-pub&submission=false"),
    )
    .await;
    assert_eq!(np_set.envelope()["status"], "ok");
    let np_resp = get(app, &format!("/rest/getNowPlaying?{bob_auth}&f=json")).await;
    let np_ids: Vec<&str> = np_resp.envelope()["nowPlaying"]["entry"]
        .as_array()
        .expect("nowPlaying entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert!(
        np_ids.contains(&"song-alice-pub"),
        "getNowPlaying must include public-playlist track: {np_ids:?}"
    );

    let bm_set = get(
        app,
        &format!("/rest/createBookmark?{bob_auth}&f=json&id=song-alice-pub&position=5000"),
    )
    .await;
    assert_eq!(bm_set.envelope()["status"], "ok");
    let bm_resp = get(app, &format!("/rest/getBookmarks?{bob_auth}&f=json")).await;
    let bm_ids: Vec<&str> = bm_resp.envelope()["bookmarks"]["bookmark"]
        .as_array()
        .expect("bookmarks")
        .iter()
        .filter_map(|b| b["entry"]["id"].as_str())
        .collect();
    assert!(
        bm_ids.contains(&"song-alice-pub"),
        "getBookmarks must include public-playlist track: {bm_ids:?}"
    );

    // 9. Anti-laundering privilege escalation: Bob creating a public playlist with Alice's
    //    private or public song IDs (via HTTP create/update/native add, OR even raw DB rows)
    //    grants ZERO access to Alice's personal library via getPlaylist, stream, getSong,
    //    getCoverArt, or createShare.
    let bob_launder = get(
        app,
        &format!(
            "/rest/createPlaylist?{bob_auth}&f=json&name=BobLaunder&public=true&songId=song-alice-priv&songId=song-alice-pub&songId={shared_song_id}"
        ),
    )
    .await;
    assert_eq!(bob_launder.envelope()["status"], "ok", "{}", bob_launder.text());
    let bob_pl_id = bob_launder.envelope()["playlist"]["id"]
        .as_str()
        .expect("bob playlist id")
        .to_string();
    let bob_pl_entries: Vec<&str> = bob_launder.envelope()["playlist"]["entry"]
        .as_array()
        .expect("bob entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(
        bob_pl_entries,
        vec![shared_song_id.as_str()],
        "out-of-scope local song IDs must be rejected on createPlaylist"
    );

    let bob_upd = get(
        app,
        &format!("/rest/updatePlaylist?{bob_auth}&f=json&playlistId={bob_pl_id}&songIdToAdd=song-alice-priv"),
    )
    .await;
    assert_eq!(bob_upd.envelope()["status"], "ok");
    let bob_native_add = send_json(
        app,
        Method::POST,
        &format!("/api/playlist/{bob_pl_id}/tracks"),
        &[("X-ND-Authorization", &format!("Bearer {token}"))],
        &json!({"ids": ["song-alice-priv", "song-alice-pub"]}),
    )
    .await;
    assert_eq!(bob_native_add.status, StatusCode::OK);
    assert_eq!(bob_native_add.json()["added"], 0);

    // Even if raw rows were somehow present in playlist_track under Bob's public playlist,
    // owner_library_scope("bob") = Only([1]) never grants access to Alice's library 2.
    harness
        .state
        .user_data
        .store()
        .append_playlist_tracks(
            &bob_pl_id,
            vec!["song-alice-priv".to_string(), "song-alice-pub".to_string()],
            &harness.state.user_data.now_utc_str(),
        )
        .await
        .expect("seed raw launder rows");

    let bob_pl_read = get(
        app,
        &format!("/rest/getPlaylist?{bob_auth}&f=json&id={bob_pl_id}"),
    )
    .await;
    let bob_pl_read_ids: Vec<&str> = bob_pl_read.envelope()["playlist"]["entry"]
        .as_array()
        .expect("bob playlist read")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(bob_pl_read_ids, vec![shared_song_id.as_str()]);

    assert_eq!(
        get(app, &format!("/rest/stream?{bob_auth}&f=json&id=song-alice-priv"))
            .await
            .envelope()["error"]["code"],
        70
    );
    assert_eq!(
        get(
            app,
            &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-priv")
        )
        .await
        .envelope()["error"]["code"],
        70
    );
    let priv_art_after_launder = get(
        app,
        &format!("/rest/getCoverArt?{bob_auth}&id=mf-song-alice-priv"),
    )
    .await;
    assert!(priv_art_after_launder.header("etag").is_none());
    let bob_own_share = get(
        app,
        &format!("/rest/createShare?{bob_auth}&f=json&id={bob_pl_id}"),
    )
    .await;
    let bob_own_share_ids: Vec<&str> = bob_own_share.envelope()["shares"]["share"][0]["entry"]
        .as_array()
        .expect("bob share entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(
        bob_own_share_ids,
        vec![shared_song_id.as_str()],
        "createShare on Bob's own playlist must never leak Alice's tracks"
    );

    // 10. Immediate revocation: flipping public = false, removing the track, or deleting Alice's
    //     public playlist immediately revokes Bob's access everywhere (even while Bob's raw row
    //     still exists in Bob's own public playlist!).
    let alice_auth = "u=alice&p=alice-password&v=1.16.1&c=octo-test";
    let assert_bob_revoked = |label: &'static str| async move {
        assert_eq!(
            get(app, &format!("/rest/stream?{bob_auth}&f=json&id=song-alice-pub"))
                .await
                .envelope()["error"]["code"],
            70,
            "{label}: stream must be revoked"
        );
        assert_eq!(
            get(
                app,
                &format!("/rest/getTranscodeDecision?{bob_auth}&f=json&mediaId=song-alice-pub")
            )
            .await
            .envelope()["error"]["code"],
            70,
            "{label}: getTranscodeDecision must be revoked"
        );
        assert_eq!(
            get(app, &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-pub"))
                .await
                .envelope()["error"]["code"],
            70,
            "{label}: getSong must be revoked"
        );
        let lyr = get(
            app,
            &format!("/rest/getLyricsBySongId?{bob_auth}&f=json&id=song-alice-pub"),
        )
        .await;
        assert!(
            !lyr.text().contains("Public playlist lyrics line"),
            "{label}: getLyricsBySongId must be revoked"
        );
        let art = get(
            app,
            &format!("/rest/getCoverArt?{bob_auth}&id=mf-song-alice-pub_v1"),
        )
        .await;
        assert!(
            art.header("etag").is_none(),
            "{label}: getCoverArt must be revoked"
        );
        let pq = get(app, &format!("/rest/getPlayQueue?{bob_auth}&f=json")).await;
        let pq_ids: Vec<&str> = pq.envelope()["playQueue"]["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["id"].as_str())
            .collect();
        assert!(
            !pq_ids.contains(&"song-alice-pub"),
            "{label}: getPlayQueue must drop revoked track: {pq_ids:?}"
        );
        let nq = send(
            app,
            Method::GET,
            "/api/queue",
            &[("X-ND-Authorization", &format!("Bearer {token}"))],
        )
        .await;
        let nq_ids: Vec<&str> = nq.json()["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert!(
            !nq_ids.contains(&"song-alice-pub"),
            "{label}: GET /api/queue must drop revoked track: {nq_ids:?}"
        );
        let ns = send(
            app,
            Method::GET,
            "/api/song/song-alice-pub",
            &[("X-ND-Authorization", &format!("Bearer {token}"))],
        )
        .await;
        assert_eq!(
            ns.status,
            StatusCode::NOT_FOUND,
            "{label}: GET /api/song/{{id}} must be revoked"
        );
    };

    // 10a. Alice makes playlist private.
    let make_priv = get(
        app,
        &format!(
            "/rest/updatePlaylist?{alice_auth}&f=json&playlistId={}&public=false",
            pub_pl.id
        ),
    )
    .await;
    assert_eq!(make_priv.envelope()["status"], "ok");
    assert_bob_revoked("public=false").await;

    // Restore public=true, then 10b: Alice removes song-alice-pub (index 0).
    let make_pub = get(
        app,
        &format!(
            "/rest/updatePlaylist?{alice_auth}&f=json&playlistId={}&public=true",
            pub_pl.id
        ),
    )
    .await;
    assert_eq!(make_pub.envelope()["status"], "ok");
    assert_eq!(
        get(app, &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-pub"))
            .await
            .envelope()["status"],
        "ok"
    );
    let remove_track = get(
        app,
        &format!(
            "/rest/updatePlaylist?{alice_auth}&f=json&playlistId={}&songIndexToRemove=0",
            pub_pl.id
        ),
    )
    .await;
    assert_eq!(remove_track.envelope()["status"], "ok");
    assert_bob_revoked("track removed").await;

    // Re-add song-alice-pub, then 10c: suspending Alice in Family immediately revokes access.
    let re_add = get(
        app,
        &format!(
            "/rest/updatePlaylist?{alice_auth}&f=json&playlistId={}&songIdToAdd=song-alice-pub",
            pub_pl.id
        ),
    )
    .await;
    assert_eq!(re_add.envelope()["status"], "ok");
    assert_eq!(
        get(app, &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-pub"))
            .await
            .envelope()["status"],
        "ok"
    );
    if let Some(mut member) = harness.state.family_store.member("alice") {
        member.suspended = true;
        harness.state.family_store.upsert_member(member);
    }
    assert_bob_revoked("member suspended").await;
    if let Some(mut member) = harness.state.family_store.member("alice") {
        member.suspended = false;
        harness.state.family_store.upsert_member(member);
    }
    assert_eq!(
        get(app, &format!("/rest/getSong?{bob_auth}&f=json&id=song-alice-pub"))
            .await
            .envelope()["status"],
        "ok"
    );

    // 10d. An admins_only = 1 library granted to Alice MUST NEVER leak to Bob via Alice's public
    //      playlist (only Alice's own Family personal library is shareable).
    let restricted_root = harness._temp.path().join("restricted-books");
    let restricted_mp3 = restricted_root
        .join("Author")
        .join("Secret Book")
        .join("01 - Locked.mp3");
    write_tagged_mp3(
        &restricted_mp3,
        "Locked Chapter",
        "Author",
        "Secret Book",
        1,
        1,
        2024,
        "Spoken",
        None,
    );
    let restricted_root_bytes = octo_library::LibPath::from_os(restricted_root.as_os_str()).into_bytes();
    let store = harness.state.own_library.live_store().expect("live library.db");
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO library (lib, name, root, created_utc, admins_only)
                 VALUES (3, 'Restricted Books', ?1, 0, 1)",
                [&restricted_root_bytes],
            )?;
            tx.execute(
                "INSERT INTO album (ak, lib, id, name, album_artist, rule, created_utc, updated_utc, discs)
                 VALUES (301, 3, 'alb-restricted', 'Secret Book', 'Author', 'musicbrainz_albumid|albumartistid,album,albumversion', 1700000000000, 1700000000000, '{}')",
                [],
            )?;
            tx.execute(
                "INSERT INTO song (
                    sk, id, id_source, lib, rel_path, last_rel_path, album_fk,
                    birth_utc, created_utc, created_source, updated_utc,
                    title, album, artist, album_artist, year, duration, genre, order_title,
                    suffix, has_cover_art
                 ) VALUES (
                    3001, 'song-restricted', 'minted', 3, ?1, ?1, 301,
                    1700000000000, 1700000000000, 'first-sight', 1700000000000,
                    'Locked Chapter', 'Secret Book', 'Author', 'Author',
                    2024, 10.0, 'Spoken', 'locked chapter', 'mp3', 0
                 )",
                rusqlite::params![b"Author/Secret Book/01 - Locked.mp3".as_slice()],
            )?;
            Ok(())
        })
        .await
        .expect("seed restricted library 3");
    let alice_user = harness
        .state
        .accounts
        .get_user_by_username("alice")
        .await
        .expect("read alice")
        .expect("alice exists");
    harness
        .state
        .accounts
        .update_user_by_id(
            &alice_user.id,
            crate::services::accounts::UpdateUserInput {
                library_ids: Some(vec![1, 2, 3]),
                ..Default::default()
            },
        )
        .await
        .expect("grant alice restricted lib 3");
    let add_restricted = get(
        app,
        &format!(
            "/rest/updatePlaylist?{alice_auth}&f=json&playlistId={}&songIdToAdd=song-restricted",
            pub_pl.id
        ),
    )
    .await;
    assert_eq!(add_restricted.envelope()["status"], "ok");
    let bob_view_with_restricted = get(
        app,
        &format!("/rest/getPlaylist?{bob_auth}&f=json&id={}", pub_pl.id),
    )
    .await;
    let bob_view_ids: Vec<&str> = bob_view_with_restricted.envelope()["playlist"]["entry"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert!(
        !bob_view_ids.contains(&"song-restricted"),
        "admins_only library must never leak through public playlist: {bob_view_ids:?}"
    );
    assert_eq!(
        get(app, &format!("/rest/stream?{bob_auth}&f=json&id=song-restricted"))
            .await
            .envelope()["error"]["code"],
        70
    );

    // 10e. Alice deletes the playlist.
    let del_pl = get(
        app,
        &format!("/rest/deletePlaylist?{alice_auth}&f=json&id={}", pub_pl.id),
    )
    .await;
    assert_eq!(del_pl.envelope()["status"], "ok");
    assert_bob_revoked("playlist deleted").await;

    harness.shutdown().await;
}
