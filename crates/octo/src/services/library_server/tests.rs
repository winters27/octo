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
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};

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
    file.save().expect("save mp3 tags");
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

#[test]
fn jpeg_helper_produces_valid_dimensions() {
    let bytes = make_jpeg(120, 80, [10, 20, 30]);
    assert_eq!(cover_image::measure(&bytes), Some((120, 80)));
}
