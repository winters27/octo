//! `download` of an album, artist, playlist or folder id in Octo mode, driven through the real
//! Subsonic route over a scanned temporary music folder: the zip's names, bytes and layout, the
//! rights and scope checks, HEAD, conversion, chunked streaming, zip64 past 4 GiB, and the bounds
//! on growth (zips at once, songs per zip, an unread zip letting go).

use std::io::{Cursor, Read, Seek, SeekFrom, Write};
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
use octo_media::tags::{TagFile, embed_cover};
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::gate::file_lock::{FileKey, streams};

use super::idle_cutoff::{DOWNLOAD_IDLE, IdleLimits};
use super::query::{LibraryQuery, LibraryScope};
use super::response::WireFormat;
use super::transcode::TranscodeFormat;
use super::zip_download::{
    Ask, Entry, MAX_ZIPS, MAX_ZIPS_PER_PERSON, Names, Plan, SongFile, Source, ZipSlots, album_folders,
    attachment_header, clean_component, clean_file_name, conversion, find_in_library, too_many_songs,
    zip_body,
};

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test";
const LISTENER: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=test";
const VISITOR: &str = "u=visitor&p=VisitorPass123!&v=1.16.1&c=test";
const FAN: &str = "u=fan&p=FanPass123!&v=1.16.1&c=test";
const GUEST: &str = "u=guest&p=GuestPass123!&v=1.16.1&c=test";
const BIG_FRAMES: usize = 60_000;

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
    }

    fn envelope(&self) -> Value {
        let parsed: Value = serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("expected JSON: {}", String::from_utf8_lossy(&self.body)));
        parsed["subsonic-response"].clone()
    }

    fn error_code(&self) -> Option<i64> {
        self.envelope()["error"]["code"].as_i64()
    }

    fn zip(&self) -> zip::ZipArchive<Cursor<Vec<u8>>> {
        assert_eq!(self.status, StatusCode::OK);
        assert_eq!(
            self.header("content-type"),
            "application/zip",
            "{}",
            String::from_utf8_lossy(&self.body)
        );
        zip::ZipArchive::new(Cursor::new(self.body.to_vec())).expect("a whole zip")
    }
}

async fn send(app: &App, method: Method, uri: &str) -> Reply {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("infallible app");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.expect("body").to_bytes();
    Reply {
        status,
        headers,
        body,
    }
}

async fn get(app: &App, uri: &str) -> Reply {
    send(app, Method::GET, uri).await
}

/// Whether ffmpeg runs here; with `OCTO_TESTS_NEED_FFMPEG` set a missing one fails the test.
fn ffmpeg_ready() -> bool {
    let ffmpeg = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        ffmpeg || std::env::var("OCTO_TESTS_NEED_FFMPEG").is_err(),
        "OCTO_TESTS_NEED_FFMPEG is set but ffmpeg is missing"
    );
    ffmpeg
}

/// A response whose body is left unread.
async fn open(app: &App, uri: &str) -> axum::response::Response {
    let request = Request::builder().uri(uri).body(Body::empty()).expect("request");
    app.clone().oneshot(request).await.expect("response")
}

fn names(archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>) -> Vec<String> {
    (0..archive.len())
        .map(|i| {
            let entry = archive.by_index(i).expect("entry");
            entry.name().expect("a UTF-8 name").into_owned()
        })
        .collect()
}

fn entry_bytes(archive: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
    let mut file = archive
        .by_name(name)
        .unwrap_or_else(|_| panic!("no entry {name}"));
    assert_eq!(file.compression(), zip::CompressionMethod::Stored, "{name}");
    let mut out = Vec::new();
    file.read_to_end(&mut out)
        .expect("entry reads and its CRC matches");
    out
}

fn write_frames(path: &Path, frames: usize) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    let mut bytes = vec![0u8; 417 * frames];
    for frame in 0..frames {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("write mp3");
}

fn jpeg() -> Vec<u8> {
    let img = RgbImage::from_pixel(300, 300, Rgb([220, 80, 40]));
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 88)
        .encode_image(&img)
        .expect("jpeg");
    out
}

struct Song<'a> {
    file: &'a str,
    title: &'a str,
    artist: &'a str,
    album: &'a str,
    track: u32,
    disc: u32,
    frames: usize,
    cover: bool,
}

fn write_song(music: &Path, song: &Song<'_>) -> PathBuf {
    let path = music.join(song.file);
    write_frames(&path, song.frames);
    let mut tags = TagFile::open(&path).expect("open tags");
    tags.set_title(Some(song.title));
    tags.set_performers(&[song.artist.to_string()]);
    tags.set_album_artists(&[song.artist.to_string()]);
    tags.set_album(Some(song.album));
    tags.set_track(song.track);
    tags.set_disc(song.disc);
    tags.set_year(2016);
    if song.cover {
        embed_cover(&mut tags, jpeg(), "image/jpeg");
    }
    tags.save_fixture().expect("save tags");
    path
}

struct Harness {
    temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    music: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::create_dir_all(&music).expect("music");
        let songs = [
            Song {
                file: "The Midnight/Endless Summer/01 - Sunset.mp3",
                title: "Sunset",
                artist: "The Midnight",
                album: "Endless Summer",
                track: 1,
                disc: 1,
                frames: 20,
                cover: true,
            },
            Song {
                file: "The Midnight/Endless Summer/02 - Jason.mp3",
                title: "Jason",
                artist: "The Midnight",
                album: "Endless Summer",
                track: 2,
                disc: 1,
                frames: 21,
                cover: true,
            },
            Song {
                file: "The Midnight/Kids/CD1/01 - Track.mp3",
                title: "Lost Boy",
                artist: "The Midnight",
                album: "Kids",
                track: 1,
                disc: 1,
                frames: 22,
                cover: false,
            },
            Song {
                file: "The Midnight/Kids/CD2/01 - Track.mp3",
                title: "Youth",
                artist: "The Midnight",
                album: "Kids",
                track: 1,
                disc: 2,
                frames: 23,
                cover: false,
            },
            Song {
                file: "Boards of Canada/Geogaddi/01 - Music Is Math.mp3",
                title: "Music Is Math",
                artist: "Boards of Canada",
                album: "Geogaddi",
                track: 1,
                disc: 1,
                frames: 24,
                cover: false,
            },
            Song {
                file: "Café Tacvba/Avalancha de Éxitos/01 - Chilanga Banda.mp3",
                title: "Chilanga Banda",
                artist: "Café Tacvba",
                album: "Avalancha de Éxitos",
                track: 1,
                disc: 1,
                frames: 25,
                cover: false,
            },
            Song {
                file: "DJ Long/Long Mix/01 - Long.mp3",
                title: "Long",
                artist: "DJ Long",
                album: "Long Mix",
                track: 1,
                disc: 1,
                frames: BIG_FRAMES,
                cover: false,
            },
        ];
        for song in &songs {
            write_song(&music, song);
        }
        std::fs::write(music.join("Boards of Canada/Geogaddi/cover.jpg"), jpeg()).expect("cover.jpg");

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
            config_dir: Some(config),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some("http://127.0.0.1:1".to_string()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };
        let state = AppState::for_tests_with(settings, overrides);
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("owner");
        for (username, password, download_role, library_ids) in [
            ("listener", "ListenerPass123!", false, vec![1]),
            ("visitor", "VisitorPass123!", true, Vec::new()),
            ("fan", "FanPass123!", true, vec![1]),
            ("guest", "GuestPass123!", true, vec![1]),
        ] {
            state
                .accounts
                .create_user(CreateUserInput {
                    username: username.to_string(),
                    password: password.to_string(),
                    display_name: username.to_string(),
                    email: format!("{username}@octo.local"),
                    is_admin: false,
                    roles: UserRoles {
                        download_role,
                        ..UserRoles::default()
                    },
                    library_ids,
                })
                .await
                .expect("user");
        }
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        let present = songs.len() as u64;
        tokio::time::timeout(
            Duration::from_secs(30),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= present && s.pass.is_none()),
        )
        .await
        .expect("the first scan finished");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Self {
            temp,
            state,
            app,
            stop,
            runner: Some(runner),
            music,
        }
    }

    async fn album_id(&self, name: &str) -> String {
        let list = get(
            &self.app,
            &format!("/rest/getAlbumList2?{OWNER}&f=json&type=alphabeticalByName&size=50"),
        )
        .await
        .envelope();
        list["albumList2"]["album"]
            .as_array()
            .expect("albums")
            .iter()
            .find(|a| a["name"] == name)
            .and_then(|a| a["id"].as_str())
            .unwrap_or_else(|| panic!("no album {name}: {list}"))
            .to_string()
    }

    async fn artist_id(&self, name: &str) -> String {
        let artists = get(&self.app, &format!("/rest/getArtists?{OWNER}&f=json"))
            .await
            .envelope();
        artists["artists"]["index"]
            .as_array()
            .expect("index")
            .iter()
            .flat_map(|bucket| bucket["artist"].as_array().cloned().unwrap_or_default())
            .find(|a| a["name"] == name)
            .and_then(|a| a["id"].as_str().map(str::to_string))
            .unwrap_or_else(|| panic!("no artist {name}: {artists}"))
    }

    async fn song_ids(&self, album: &str) -> Vec<String> {
        let id = self.album_id(album).await;
        let detail = get(&self.app, &format!("/rest/getAlbum?{OWNER}&f=json&id={id}"))
            .await
            .envelope();
        detail["album"]["song"]
            .as_array()
            .expect("songs")
            .iter()
            .filter_map(|s| s["id"].as_str().map(str::to_string))
            .collect()
    }

    fn file(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.music.join(rel)).expect("file on disk")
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

#[tokio::test]
async fn an_album_downloads_as_one_zip_of_its_own_files_with_its_cover_after_them() {
    let h = Harness::start().await;
    let album = h.album_id("Endless Summer").await;

    for path in ["download", "download.view"] {
        let reply = get(&h.app, &format!("/rest/{path}?{OWNER}&id={album}")).await;
        assert_eq!(
            reply.header("content-disposition"),
            "attachment; filename=\"Endless Summer.zip\""
        );
        let mut archive = reply.zip();
        assert_eq!(
            names(&mut archive),
            [
                "Endless Summer/01 - Sunset.mp3",
                "Endless Summer/02 - Jason.mp3",
                "Endless Summer/folder.jpg",
            ]
        );
        for (entry, file) in [
            (
                "Endless Summer/01 - Sunset.mp3",
                "The Midnight/Endless Summer/01 - Sunset.mp3",
            ),
            (
                "Endless Summer/02 - Jason.mp3",
                "The Midnight/Endless Summer/02 - Jason.mp3",
            ),
        ] {
            assert_eq!(entry_bytes(&mut archive, entry), h.file(file), "{entry}");
        }
        let cover = entry_bytes(&mut archive, "Endless Summer/folder.jpg");
        assert_eq!(&cover[..2], &[0xFF, 0xD8], "a JPEG cover");
    }

    let head = send(
        &h.app,
        Method::HEAD,
        &format!("/rest/download?{OWNER}&id={album}"),
    )
    .await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header("content-type"), "application/zip");
    assert_eq!(
        head.header("content-disposition"),
        "attachment; filename=\"Endless Summer.zip\""
    );
    assert!(head.body.is_empty());
    assert_ne!(
        head.header("content-length"),
        "0",
        "a HEAD names no made-up length"
    );

    let accented = h.album_id("Avalancha de Éxitos").await;
    let reply = get(&h.app, &format!("/rest/download?{OWNER}&id={accented}")).await;
    assert_eq!(
        reply.header("content-disposition"),
        "attachment; filename=\"Avalancha de Exitos.zip\"; filename*=utf-8''Avalancha%20de%20%C3%89xitos.zip"
    );
    assert_eq!(
        names(&mut reply.zip()),
        ["Avalancha de Éxitos/01 - Chilanga Banda.mp3"]
    );
    h.shutdown().await;
}

#[tokio::test]
async fn an_artist_zip_keeps_each_album_in_its_folder_and_each_disc_apart() {
    let h = Harness::start().await;
    let artist = h.artist_id("The Midnight").await;
    let reply = get(&h.app, &format!("/rest/download?{OWNER}&id={artist}")).await;
    assert_eq!(
        reply.header("content-disposition"),
        "attachment; filename=\"The Midnight.zip\""
    );
    let mut archive = reply.zip();
    let songs: Vec<String> = names(&mut archive)
        .into_iter()
        .filter(|n| n.ends_with(".mp3"))
        .collect();
    assert_eq!(
        songs,
        [
            "Endless Summer/01 - Sunset.mp3",
            "Endless Summer/02 - Jason.mp3",
            "Kids/Disc 01/01 - Track.mp3",
            "Kids/Disc 02/01 - Track.mp3",
        ]
    );
    assert_eq!(
        entry_bytes(&mut archive, "Kids/Disc 02/01 - Track.mp3"),
        h.file("The Midnight/Kids/CD2/01 - Track.mp3")
    );
    assert!(names(&mut archive).contains(&"Endless Summer/folder.jpg".to_string()));
    h.shutdown().await;
}

#[tokio::test]
async fn a_playlist_zip_numbers_its_songs_in_order_and_adds_an_m3u() {
    let h = Harness::start().await;
    let ids = h.song_ids("Endless Summer").await;
    let (sunset, jason) = (&ids[0], &ids[1]);
    let created = get(
        &h.app,
        &format!("/rest/createPlaylist?{OWNER}&f=json&name=Night%20Drive&songId={jason}&songId={sunset}&songId={jason}"),
    )
    .await
    .envelope();
    let playlist = created["playlist"]["id"]
        .as_str()
        .expect("playlist id")
        .to_string();

    let reply = get(&h.app, &format!("/rest/download?{OWNER}&id={playlist}")).await;
    assert_eq!(
        reply.header("content-disposition"),
        "attachment; filename=\"Night Drive.zip\""
    );
    let mut archive = reply.zip();
    assert_eq!(
        names(&mut archive),
        [
            "01 - The Midnight - Jason.mp3",
            "02 - The Midnight - Sunset.mp3",
            "03 - The Midnight - Jason.mp3",
            "Night Drive.m3u",
        ]
    );
    assert_eq!(
        entry_bytes(&mut archive, "03 - The Midnight - Jason.mp3"),
        h.file("The Midnight/Endless Summer/02 - Jason.mp3")
    );
    let m3u = String::from_utf8(entry_bytes(&mut archive, "Night Drive.m3u")).expect("text");
    let lines: Vec<&str> = m3u.lines().collect();
    assert_eq!(lines[0], "#EXTM3U");
    assert_eq!(lines[1], "#PLAYLIST:Night Drive");
    assert!(
        lines[2].starts_with("#EXTINF:") && lines[2].ends_with(",The Midnight - Jason"),
        "{m3u}"
    );
    assert_eq!(
        &lines[3..],
        [
            "01 - The Midnight - Jason.mp3",
            lines[4],
            "02 - The Midnight - Sunset.mp3",
            lines[6],
            "03 - The Midnight - Jason.mp3",
        ]
    );

    let empty = get(&h.app, &format!("/rest/createPlaylist?{OWNER}&f=json&name=Empty"))
        .await
        .envelope();
    let empty = empty["playlist"]["id"].as_str().expect("id").to_string();
    let reply = get(&h.app, &format!("/rest/download?{OWNER}&f=json&id={empty}")).await;
    assert_eq!(reply.error_code(), Some(70));

    let refused = get(&h.app, &format!("/rest/download?{VISITOR}&f=json&id={playlist}")).await;
    assert_eq!(
        refused.error_code(),
        Some(50),
        "another person's private playlist"
    );
    h.shutdown().await;
}

#[tokio::test]
async fn a_folder_zip_is_the_folder_as_it_is_on_disk_pictures_included() {
    let h = Harness::start().await;
    let indexes = get(&h.app, &format!("/rest/getIndexes?{OWNER}&f=json"))
        .await
        .envelope();
    let folder = indexes["indexes"]["index"]
        .as_array()
        .expect("index")
        .iter()
        .flat_map(|bucket| bucket["artist"].as_array().cloned().unwrap_or_default())
        .find(|f| f["name"] == "Boards of Canada")
        .and_then(|f| f["id"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("no folder: {indexes}"));
    let reply = get(&h.app, &format!("/rest/download?{OWNER}&id={folder}")).await;
    assert_eq!(
        reply.header("content-disposition"),
        "attachment; filename=\"Boards of Canada.zip\""
    );
    let mut archive = reply.zip();
    assert_eq!(
        names(&mut archive),
        [
            "Boards of Canada/Geogaddi/01 - Music Is Math.mp3",
            "Boards of Canada/Geogaddi/cover.jpg",
        ]
    );
    assert_eq!(
        entry_bytes(&mut archive, "Boards of Canada/Geogaddi/cover.jpg"),
        h.file("Boards of Canada/Geogaddi/cover.jpg")
    );
    h.shutdown().await;
}

#[tokio::test]
async fn a_zip_is_refused_without_download_rights_and_hidden_outside_the_callers_libraries() {
    let h = Harness::start().await;
    let album = h.album_id("Endless Summer").await;
    let artist = h.artist_id("The Midnight").await;

    let no_role = get(&h.app, &format!("/rest/download?{LISTENER}&f=json&id={album}")).await;
    assert_eq!(no_role.error_code(), Some(50));

    for id in [&album, &artist] {
        let unseen = get(&h.app, &format!("/rest/download?{VISITOR}&f=json&id={id}")).await;
        assert_eq!(
            unseen.error_code(),
            Some(70),
            "{id} is outside the visitor's libraries"
        );
    }

    let unknown = get(&h.app, &format!("/rest/download?{OWNER}&f=json&id=no-such-id")).await;
    assert_eq!(unknown.error_code(), Some(70));
    assert_eq!(
        unknown.envelope()["error"]["message"],
        "Nothing to download was found for this id"
    );
    let unknown_head = send(
        &h.app,
        Method::HEAD,
        &format!("/rest/download?{OWNER}&f=json&id=no-such-id"),
    )
    .await;
    assert_ne!(unknown_head.header("content-type"), "application/zip");
    h.shutdown().await;
}

#[tokio::test]
async fn a_zip_asked_in_another_format_converts_each_song_and_names_it_so() {
    if !ffmpeg_ready() {
        return;
    }
    let h = Harness::start().await;
    let album = h.album_id("Endless Summer").await;
    let reply = get(
        &h.app,
        &format!("/rest/download?{OWNER}&id={album}&format=opus&bitrate=96"),
    )
    .await;
    let mut archive = reply.zip();
    assert_eq!(
        names(&mut archive),
        [
            "Endless Summer/01 - Sunset.opus",
            "Endless Summer/02 - Jason.opus",
            "Endless Summer/folder.jpg",
        ]
    );
    let converted = entry_bytes(&mut archive, "Endless Summer/01 - Sunset.opus");
    assert_eq!(&converted[..4], b"OggS");

    let raw = get(&h.app, &format!("/rest/download?{OWNER}&id={album}&format=raw")).await;
    assert!(names(&mut raw.zip()).contains(&"Endless Summer/01 - Sunset.mp3".to_string()));
    h.shutdown().await;
}

/// The body arrives in pieces the size of a disk read: the archive is never built whole first.
#[tokio::test]
async fn a_zip_streams_in_small_chunks_while_it_is_built() {
    let h = Harness::start().await;
    let album = h.album_id("Long Mix").await;
    let request = Request::builder()
        .uri(format!("/rest/download?{OWNER}&id={album}"))
        .body(Body::empty())
        .expect("request");
    let response = h.app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.headers()["content-type"], "application/zip");
    let mut body = response.into_body();
    let (mut chunks, mut largest, mut whole) = (0usize, 0usize, Vec::new());
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame.expect("frame").into_data() else {
            continue;
        };
        chunks += 1;
        largest = largest.max(data.len());
        whole.extend_from_slice(&data);
    }
    let file = h.file("DJ Long/Long Mix/01 - Long.mp3");
    assert!(file.len() > 20 * 1024 * 1024);
    assert!(largest <= 256 * 1024, "largest chunk {largest}");
    assert!(chunks > 80, "{chunks} chunks");
    let mut archive = zip::ZipArchive::new(Cursor::new(whole)).expect("zip");
    assert_eq!(entry_bytes(&mut archive, "Long Mix/01 - Long.mp3"), file);
    h.shutdown().await;
}

/// Writes zero runs as holes so a multi-gigabyte zip of empty files costs no disk.
struct SparseSink(std::fs::File);

impl SparseSink {
    fn put(&mut self, data: &[u8]) {
        if data.len() >= 4096 {
            let skip = i64::try_from(data.len()).expect("length");
            self.0.seek(SeekFrom::Current(skip)).expect("seek");
        } else {
            self.0.write_all(data).expect("write");
        }
    }
}

/// Past 4 GiB the zip needs zip64 sizes for the big entry and zip64 offsets after it; a stream
/// cannot go back to fix a header, so this checks the archive reads back whole.
#[tokio::test]
async fn a_zip_past_four_gib_reads_back_with_zip64_sizes_and_offsets() {
    let h = Harness::start().await;
    let dir = h.temp.path().join("huge");
    std::fs::create_dir_all(&dir).expect("dir");
    let big = dir.join("big.bin");
    let big_len: u64 = 4_400_000_000;
    std::fs::File::create(&big)
        .and_then(|f| f.set_len(big_len))
        .expect("sparse file");
    let small = dir.join("small.bin");
    let pattern: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8 + 1).collect();
    std::fs::write(&small, &pattern).expect("small");
    let mut names = Names::default();
    let entries = vec![
        Entry {
            name: names.claim("Huge/big.bin".to_string()),
            modified_ms: 0,
            source: Source::File {
                path: big,
                convert: None,
            },
        },
        Entry {
            name: names.claim("Huge/small.bin".to_string()),
            modified_ms: 0,
            source: Source::File {
                path: small,
                convert: None,
            },
        },
    ];
    let plan = Plan {
        title: "Huge".to_string(),
        entries,
        names,
    };
    let store = h.state.own_library.live_store().expect("store");
    let slot = ZipSlots::default().take("test").expect("a free place");
    let mut body = zip_body(
        plan,
        LibraryQuery::new(store),
        LibraryScope::All,
        slot,
        DOWNLOAD_IDLE,
    );
    let out = dir.join("huge.zip");
    let mut sink = SparseSink(std::fs::File::create(&out).expect("zip file"));
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame.expect("frame").into_data() {
            sink.put(&data);
        }
    }
    let written = sink.0.stream_position().expect("position");
    sink.0.set_len(written).expect("length");
    assert!(written > big_len);

    let mut archive = zip::ZipArchive::new(std::fs::File::open(&out).expect("open")).expect("zip64 archive");
    assert_eq!(archive.len(), 2);
    assert_eq!(archive.by_name("Huge/big.bin").expect("big").size(), big_len);
    let mut small_entry = archive.by_name("Huge/small.bin").expect("small");
    let mut read = Vec::new();
    small_entry
        .read_to_end(&mut read)
        .expect("small reads with its CRC");
    assert_eq!(read, pattern);
    drop(small_entry);
    h.shutdown().await;
}

/// Four unread zips fill the server: a person's third is refused, a fifth person's is refused, and
/// a zip let go frees its place at once.
#[tokio::test]
async fn a_fifth_zip_is_refused_until_one_of_the_four_building_is_let_go() {
    let h = Harness::start().await;
    let album = h.album_id("Endless Summer").await;
    let zip_of = |auth: &str| format!("/rest/download?{auth}&f=json&id={album}");
    assert_eq!((MAX_ZIPS, MAX_ZIPS_PER_PERSON), (4, 2));

    let mut building = Vec::new();
    for _ in 0..2 {
        let unread = open(&h.app, &zip_of(OWNER)).await;
        assert_eq!(unread.headers()["content-type"], "application/zip");
        building.push(unread);
    }
    let third = get(&h.app, &zip_of(OWNER)).await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        third.envelope()["error"]["message"],
        "You already have 2 downloads being built, try again when one of them finishes."
    );

    for _ in 0..2 {
        let unread = open(&h.app, &zip_of(FAN)).await;
        assert_eq!(unread.headers()["content-type"], "application/zip");
        building.push(unread);
    }
    let fifth = get(&h.app, &zip_of(GUEST)).await;
    assert_eq!(fifth.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fifth.header("retry-after"), "60");
    assert_eq!(
        fifth.envelope()["error"]["message"],
        "Octo is already building 4 downloads, try again in a minute."
    );
    let head = send(
        &h.app,
        Method::HEAD,
        &format!("/rest/download?{GUEST}&id={album}"),
    )
    .await;
    assert_eq!(head.status, StatusCode::OK, "a HEAD builds nothing");

    drop(building.remove(0));
    let mut archive = get(&h.app, &zip_of(GUEST)).await.zip();
    assert_eq!(names(&mut archive).len(), 3);

    drop(building);
    let again = get(&h.app, &zip_of(OWNER)).await;
    assert_eq!(again.header("content-type"), "application/zip");
    h.shutdown().await;
}

/// A reader that stops reading a converted zip: after the idle limit the zip lets go of ffmpeg,
/// its transcode slot and the source file (all held together by the converted stream), and of
/// its place among the zips being built; the next read ends the body with an error.
#[tokio::test]
async fn an_unread_converted_zip_lets_go_of_ffmpeg_and_its_file_after_the_idle_limit() {
    if !ffmpeg_ready() {
        return;
    }
    let h = Harness::start().await;
    let path = h.music.join("The Midnight/Endless Summer/01 - Sunset.mp3");
    let key = FileKey::of_path(&path, &std::fs::metadata(&path).expect("metadata"));
    let mut names = Names::default();
    let plan = Plan {
        title: "Idle".to_string(),
        entries: vec![Entry {
            name: names.claim("Idle/01 - Sunset.opus".to_string()),
            modified_ms: 0,
            source: Source::File {
                path: path.clone(),
                convert: Some((TranscodeFormat::Opus, 96)),
            },
        }],
        names,
    };
    let slots = ZipSlots::default();
    let slot = slots.take("owner").expect("a free place");
    let store = h.state.own_library.live_store().expect("store");
    let quick = IdleLimits {
        idle: Duration::from_secs(1),
        check_every: Duration::from_millis(100),
    };
    let mut body = zip_body(plan, LibraryQuery::new(store), LibraryScope::All, slot, quick);

    let header = body
        .frame()
        .await
        .expect("a first frame")
        .expect("no error")
        .into_data()
        .expect("data");
    assert!(header.starts_with(b"PK\x03\x04"), "the entry's local header");
    assert_eq!(streams().active(key), 1, "ffmpeg is reading the song");
    assert_eq!(slots.building(), 1);

    let freed = streams()
        .wait_idle_async(key, Duration::from_secs(30), &CancellationToken::new())
        .await;
    assert_eq!(freed, Ok(()), "the unread zip let go of the song");
    assert_eq!(slots.building(), 0, "and of its place");
    let next = body.frame().await.expect("one more frame");
    assert!(next.is_err(), "the body ends with an error");
    h.shutdown().await;
}

/// More than the song limit is refused before anything is planned or sent; the limit is lowered
/// here to fit the test library.
#[tokio::test]
async fn a_zip_over_the_song_limit_is_refused_in_plain_words() {
    let h = Harness::start().await;
    let artist = h.artist_id("The Midnight").await;
    let store = h.state.own_library.live_store().expect("store");
    let over = find_in_library(&store, artist.clone(), &LibraryScope::All, 1)
        .await
        .expect("lookup")
        .expect("the artist");
    assert_eq!(over.song_count(), 2, "one past the limit is read, no more");
    let within = find_in_library(&store, artist, &LibraryScope::All, 4)
        .await
        .expect("lookup")
        .expect("the artist");
    assert_eq!(within.song_count(), 4);

    let words = too_many_songs(&WireFormat::Json, 20_000).into_response();
    let body = words.into_body().collect().await.expect("body").to_bytes();
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(
        parsed["subsonic-response"]["error"]["message"],
        "This has more than 20,000 songs, too many for one download. Download it in parts, such as \
         one album or folder at a time."
    );
    h.shutdown().await;
}

fn song(album_key: i64, album: &str, year: i64, album_id: &str) -> SongFile {
    SongFile {
        album_key,
        album_id: album_id.to_string(),
        album: album.to_string(),
        disc: 1,
        title: "T".to_string(),
        artist: "A".to_string(),
        suffix: "flac".to_string(),
        bit_rate: 900,
        duration: 1.0,
        rel: octo_library::LibPath::from_text("a/b.flac"),
        path: PathBuf::from("/x/a/b.flac"),
        updated_ms: 0,
        year,
        album_type: String::new(),
        catalog: String::new(),
    }
}

#[test]
fn clashing_album_folders_take_the_first_value_that_tells_them_apart() {
    let a = song(1, "Greatest Hits", 1990, "aaaaaa111");
    let b = song(2, "Greatest Hits", 2005, "bbbbbb222");
    let c = song(3, "Live", 2001, "cccccc333");
    let folders = album_folders(&[&a, &b, &c]);
    assert_eq!(folders[&1], "Greatest Hits [1990]");
    assert_eq!(folders[&2], "Greatest Hits [2005]");
    assert_eq!(folders[&3], "Live");

    let same_year = song(4, "Greatest Hits", 1990, "dddddd444");
    let folders = album_folders(&[&a, &same_year]);
    assert_eq!(folders[&1], "Greatest Hits [aaaaaa]");
    assert_eq!(folders[&4], "Greatest Hits [dddddd]");
}

#[test]
fn no_entry_name_can_climb_out_of_the_folder_it_unpacks_into() {
    for raw in ["..", ".", "...", "", "  ", "../.."] {
        let cleaned = clean_component(raw, "Unknown");
        assert!(
            cleaned != ".." && cleaned != "." && !cleaned.contains('/'),
            "{raw:?} -> {cleaned:?}"
        );
    }
    assert_eq!(clean_component("AC/DC: Live?", "x"), "AC_DC_ Live_");
    assert_eq!(clean_component("a\\b\u{0}c", "x"), "a_b_c");
    let long = format!("{}.flac", "é".repeat(400));
    let cleaned = clean_file_name(&long, "track");
    assert!(cleaned.len() <= 210 && cleaned.ends_with(".flac"), "{cleaned}");

    let mut names = Names::default();
    assert_eq!(names.claim("A/01 - x.mp3".to_string()), "A/01 - x.mp3");
    assert_eq!(names.claim("A/01 - X.mp3".to_string()), "A/01 - X (2).mp3");
    assert_eq!(names.claim("A/01 - x.mp3".to_string()), "A/01 - x (3).mp3");
}

#[test]
fn a_file_already_in_the_asked_format_and_rate_is_kept_as_it_is() {
    let opus = Some(super::transcode::TranscodeFormat::Opus);
    assert_eq!(
        conversion(
            Ask {
                format: None,
                bit_rate: 128
            },
            "flac",
            900
        ),
        None
    );
    assert_eq!(
        conversion(
            Ask {
                format: opus,
                bit_rate: 0
            },
            "opus",
            128
        ),
        None,
        "same format, no rate asked"
    );
    assert_eq!(
        conversion(
            Ask {
                format: opus,
                bit_rate: 96
            },
            "opus",
            128
        ),
        Some((super::transcode::TranscodeFormat::Opus, 96))
    );
    assert_eq!(
        conversion(
            Ask {
                format: opus,
                bit_rate: 0
            },
            "flac",
            900
        ),
        Some((super::transcode::TranscodeFormat::Opus, 128))
    );
    assert_eq!(
        attachment_header("a,b \"c\".zip"),
        "attachment; filename=\"a_b _c_.zip\""
    );
    assert_eq!(
        attachment_header("  .zip"),
        "attachment; filename=\"download.zip\""
    );
}
