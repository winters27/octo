//! Library artist info through the real Subsonic routes, in Octo mode with every outside source
//! on one mock server: biography, MusicBrainz id, Last.fm link, similar artists the library has,
//! pictures in Navidrome's order, the config-folder cache, roles and library scope.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use bytes::Bytes;
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use octo_core::settings::{AppSettings, RadioSourceSettings, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::cover::cover_image;
use octo_media::tags::TagFile;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::pictures::{artist_folder, artist_image_in, common_dir};
use super::sources::{
    ArtistInfoHosts, SimilarName, apple_artwork_url, apple_header_artwork, deezer_picture_url,
    merge_in_order, pick_deezer_artist, plain_text, read_links,
};
use super::store::{self, ArtistRecord};
use super::{ArtistInfoParts, ArtistInfoService, MOST_WAITING, fit_picture, public_base, worth_looking_up};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};

const MIDNIGHT_MBID: &str = "a5ef9a49-1d8c-4bc4-8f37-5b0d4f3a7e61";
const APPLE_ID: &str = "123456";
const DEEZER_ID: &str = "777";
const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test";
const LISTENER: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=test";
const OUTSIDER: &str = "u=outsider&p=OutsiderPass123!&v=1.16.1&c=test";
const QUIET: Duration = Duration::from_secs(2);

struct Reply {
    status: StatusCode,
    body: Bytes,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|_| panic!("JSON expected: {}", String::from_utf8_lossy(&self.body)))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn get(app: &App, uri: &str) -> Reply {
    let request = Request::builder().uri(uri).body(Body::empty()).expect("request");
    let response = app.clone().oneshot(request).await.expect("an answer");
    let status = response.status();
    let body = response.into_body().collect().await.expect("body").to_bytes();
    Reply { status, body }
}

fn jpeg(side: u32, color: [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 90)
        .encode_image(&RgbImage::from_pixel(side, side, Rgb(color)))
        .expect("jpeg");
    out
}

fn song(path: &Path, title: &str, artist: &str, album: &str, cover: Option<Vec<u8>>) {
    std::fs::create_dir_all(path.parent().expect("folder")).expect("folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(path, bytes).expect("mp3");
    let mut file = TagFile::open(path).expect("tags");
    file.set_title(Some(title));
    file.set_performers(&[artist.to_string()]);
    file.set_album_artists(&[artist.to_string()]);
    file.set_album(Some(album));
    file.set_track(1);
    file.set_disc(1);
    file.set_year(2020);
    if let Some(cover) = cover {
        octo_media::tags::embed_cover(&mut file, cover, "image/jpeg");
    }
    file.save_fixture().expect("save tags");
}

/// Every file under `dir`, for proving the music folder is never written.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for entry in std::fs::read_dir(&at).expect("listing").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

struct Harness {
    _temp: TempDir,
    config: PathBuf,
    music: PathBuf,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    mock: MockServer,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl Harness {
    /// Octo mode over a library of The Midnight (two albums), FM-84 (one, its song composed by
    /// Vangelis) and Boards of Canada (one, with `artist.jpg` in its artist folder), every outside
    /// source on `mock`; with `lookups` off, no lookup service is attached.
    async fn start(lookups: bool) -> Self {
        let mock = MockServer::start().await;
        let temp = tempfile::tempdir().expect("temp");
        let config = temp.path().join("config");
        let music = temp.path().join("music");
        std::fs::create_dir_all(&config).expect("config");
        let cover = Some(jpeg(300, [200, 40, 40]));
        song(
            &music.join("The Midnight/Endless Summer/01 Sunset.mp3"),
            "Sunset",
            "The Midnight",
            "Endless Summer",
            cover.clone(),
        );
        song(
            &music.join("The Midnight/Kids/01 Kids.mp3"),
            "Kids",
            "The Midnight",
            "Kids",
            cover.clone(),
        );
        let running = music.join("FM-84/Atlas/01 Running.mp3");
        song(&running, "Running", "FM-84", "Atlas", cover.clone());
        let mut tags = TagFile::open(&running).expect("tags");
        tags.set_composers(&["Vangelis".to_string()]);
        tags.save_fixture().expect("save tags");
        song(
            &music.join("Boards of Canada/Geogaddi/01 Music Is Math.mp3"),
            "Music Is Math",
            "Boards of Canada",
            "Geogaddi",
            cover,
        );
        std::fs::write(music.join("Boards of Canada/artist.jpg"), jpeg(90, [10, 10, 200]))
            .expect("artist.jpg");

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
            config_dir: Some(config.clone()),
            deezer_base_url: Some(mock.uri()),
            last_fm_base_url: Some(mock.uri()),
            music_brainz_base_url: Some(format!("{}/ws/2/", mock.uri())),
            apple_music_base_url: Some(mock.uri()),
            artist_info_hosts: lookups.then(|| ArtistInfoHosts::at(&mock.uri())),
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
        for (name, password, libraries) in [
            ("listener", "ListenerPass123!", vec![1]),
            ("outsider", "OutsiderPass123!", Vec::new()),
        ] {
            state
                .accounts
                .create_user(CreateUserInput {
                    username: name.to_string(),
                    password: password.to_string(),
                    display_name: name.to_string(),
                    email: format!("{name}@octo.local"),
                    is_admin: false,
                    roles: UserRoles {
                        stream_role: true,
                        cover_art_role: true,
                        ..UserRoles::default()
                    },
                    library_ids: libraries,
                })
                .await
                .expect("user");
        }
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        tokio::time::timeout(
            Duration::from_secs(20),
            state
                .own_library
                .state()
                .wait_for(|s| s.counts.present >= 4 && s.pass.is_none()),
        )
        .await
        .expect("the library is scanned");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Self {
            _temp: temp,
            config,
            music,
            state,
            app,
            mock,
            stop,
            runner: Some(runner),
        }
    }

    async fn artist_id(&self, name: &str) -> String {
        let artists = get(&self.app, &format!("/rest/getArtists?{OWNER}&f=json"))
            .await
            .json();
        artists["subsonic-response"]["artists"]["index"]
            .as_array()
            .expect("buckets")
            .iter()
            .flat_map(|bucket| bucket["artist"].as_array().into_iter().flatten())
            .find(|artist| artist["name"] == name)
            .and_then(|artist| artist["id"].as_str())
            .unwrap_or_else(|| panic!("{name} is listed"))
            .to_string()
    }

    fn info_dir(&self) -> PathBuf {
        store::info_dir(&self.config)
    }

    /// The id of library artist `name`, read from the library itself (composers included).
    async fn library_artist_id(&self, name: &str) -> String {
        let name = name.to_string();
        let store = self.state.own_library.live_store().expect("Octo's own library");
        store
            .read(move |conn| conn.query_row("SELECT id FROM artist WHERE name = ?1", [&name], |r| r.get(0)))
            .await
            .expect("the library has the artist")
    }

    /// A second service over this state's clients, as the warmer runs it.
    fn service(&self) -> std::sync::Arc<ArtistInfoService> {
        ArtistInfoService::with_gap(
            ArtistInfoParts {
                config_dir: self.config.clone(),
                settings: self.state.settings.clone(),
                own_library: self.state.own_library.clone(),
                last_fm: self.state.last_fm.clone(),
                deezer: self.state.deezer_metadata.clone(),
                music_brainz: self.state.music_brainz.clone(),
                apple: self.state.top_songs.apple().clone(),
                music_graph: self.state.music_graph.store().clone(),
                hosts: ArtistInfoHosts::at(&self.mock.uri()),
            },
            Duration::ZERO,
        )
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

async fn json_mock(server: &MockServer, at: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// The outside world for The Midnight: MusicBrainz, Wikidata, Wikipedia, Deezer, ListenBrainz
/// and Apple, each answering as the real service does.
async fn mount_the_midnight(server: &MockServer) {
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/ws/2/artist/"))
        .and(query_param_contains("query", "The Midnight"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"artists": [
            {"id": MIDNIGHT_MBID, "name": "The Midnight", "sort-name": "Midnight, The", "score": 100}
        ]})))
        .mount(server)
        .await;
    json_mock(
        server,
        &format!("/ws/2/artist/{MIDNIGHT_MBID}"),
        json!({
            "id": MIDNIGHT_MBID,
            "name": "The Midnight",
            "relations": [
                {"type": "streaming", "url": {"resource": format!("https://music.apple.com/us/artist/the-midnight/{APPLE_ID}")}},
                {"type": "free streaming", "url": {"resource": format!("https://www.deezer.com/artist/{DEEZER_ID}")}},
                {"type": "last.fm", "url": {"resource": "https://www.last.fm/music/The+Midnight"}},
                {"type": "official homepage", "ended": true, "url": {"resource": "https://old.example"}}
            ],
            "release-groups": [{"title": "Endless Summer"}, {"title": "Kids"}]
        }),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("action", "query"))
        .and(query_param(
            "srsearch",
            format!("haswbstatement:P434={MIDNIGHT_MBID}"),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"query": {"search": [{"title": "Q21000001"}]}})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("action", "wbgetentities"))
        .and(query_param("ids", "Q21000001"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"entities": {"Q21000001": {
                "sitelinks": {"enwiki": {"title": "The Midnight (band)"}}
            }}})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/en/api/rest_v1/page/summary/The_Midnight"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "standard",
            "extract": "The Midnight is an American synthwave band from Los Angeles.\nIt formed in 2012.",
            "content_urls": {"desktop": {"page": "https://en.wikipedia.org/wiki/The_Midnight_(band)"}}
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/artist"))
        .and(query_param("q", "The Midnight"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [
            {"id": 9, "name": "Midnight", "nb_fan": 90000, "nb_album": 3},
            {"id": 777, "name": "The Midnight", "nb_fan": 400000, "nb_album": 12,
             "picture_xl": format!("{base}/images/artist/abc123/1000x1000-000000-80-0-0.jpg")}
        ]})))
        .mount(server)
        .await;
    json_mock(
        server,
        &format!("/artist/{DEEZER_ID}/related"),
        json!({"data": [
            {"id": 1, "name": "FM-84", "nb_fan": 1000},
            {"id": 2, "name": "Timecop1983", "nb_fan": 900}
        ]}),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/similar-artists/json"))
        .and(query_param("artist_mbids", MIDNIGHT_MBID))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"artist_mbid": "0b1c3b1f-0000-4000-8000-000000000001", "name": "Boards of Canada", "score": 90},
            {"artist_mbid": "0b1c3b1f-0000-4000-8000-000000000002", "name": "Timecop1983", "score": 80},
            {"artist_mbid": MIDNIGHT_MBID, "name": "The Midnight", "score": 70}
        ])))
        .mount(server)
        .await;
    let template = format!("{base}/pictures/{{w}}x{{h}}{{c}}.{{f}}");
    let page = format!(
        "<html><body><script type=\"application/json\" id=\"serialized-server-data\">{}</script></body></html>",
        json!({"data": [{"data": {"sections": [
            {"itemKind": "similarArtists", "items": [{"artwork": {"dictionary": {"url": format!("{base}/other/{{w}}x{{h}}bb.{{f}}")}}}]},
            {"itemKind": "artistDetailHeader", "items": [{"artwork": {"dictionary": {"url": template, "width": 2400}}}]}
        ]}}]})
    );
    Mock::given(method("GET"))
        .and(path(format!("/us/artist/x/{APPLE_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(page.into_bytes(), "text/html"))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/pictures/1500x1500cc.jpg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(jpeg(64, [30, 160, 90]), "image/jpeg"))
        .mount(server)
        .await;
}

fn query_param_contains(name: &'static str, needle: &'static str) -> impl wiremock::Match {
    move |request: &wiremock::Request| {
        request
            .url
            .query_pairs()
            .any(|(key, value)| key == name && value.contains(needle))
    }
}

/// An Open Music Graph in which The Midnight is like Boards of Canada, then Gunship (an artist
/// the library does not have).
fn install_graph(harness: &Harness) {
    use crate::services::radio::open_music_graph_store::test_support::{
        TestArtistSpec, build_test_octograph_v1,
    };
    let artist = |name, similar| TestArtistSpec {
        name,
        mbid: None,
        era_year: 2015,
        users: 100,
        similar,
    };
    let graph = build_test_octograph_v1(
        1_765_000_000,
        &[
            artist(
                "The Midnight",
                &[("Gunship", 40_000), ("Boards of Canada", 60_000)],
            ),
            artist("Boards of Canada", &[]),
            artist("Gunship", &[]),
        ],
        &[],
        &[],
    );
    harness
        .state
        .music_graph
        .store()
        .install_snapshot_bytes(&graph)
        .expect("the graph installs");
}

/// The record of artist `id` once a lookup has written one that `done` accepts.
async fn kept_once(dir: &Path, id: &str, done: impl Fn(&ArtistRecord) -> bool) -> ArtistRecord {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(record) = store::read(dir, id).await
                && done(&record)
            {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("a lookup of {id} ends"))
}

fn names(similar: &Value) -> Vec<String> {
    similar
        .as_array()
        .map(|list| {
            list.iter()
                .map(|artist| artist["name"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_library_artist_gets_its_biography_links_similar_artists_and_a_fetched_picture() {
    let harness = Harness::start(true).await;
    mount_the_midnight(&harness.mock).await;
    install_graph(&harness);
    let app = &harness.app;
    let midnight = harness.artist_id("The Midnight").await;
    let fm84 = harness.artist_id("FM-84").await;
    let boards = harness.artist_id("Boards of Canada").await;
    let music_before = files_under(&harness.music);

    let reply = get(
        app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}"),
    )
    .await;
    let info = &reply.json()["subsonic-response"]["artistInfo2"];
    let biography = info["biography"]
        .as_str()
        .unwrap_or_else(|| panic!("{}", reply.text()));
    assert!(
        biography.starts_with("The Midnight is an American synthwave band from Los Angeles. It formed"),
        "Wikipedia's summary on one line: {biography}"
    );
    assert!(
        biography.contains("<a target='_blank' href=\"https://en.wikipedia.org/wiki/The_Midnight_(band)\">Read more on Wikipedia</a>"),
        "{biography}"
    );
    assert_eq!(info["musicBrainzId"], MIDNIGHT_MBID);
    assert_eq!(info["lastFmUrl"], "https://www.last.fm/music/The+Midnight");
    assert_eq!(
        names(&info["similarArtist"]),
        ["Boards of Canada", "FM-84"],
        "the Open Music Graph's first, then Deezer's; only artists the library has, never itself"
    );
    assert_eq!(info["similarArtist"][0]["id"], boards.as_str());
    assert_eq!(info["similarArtist"][1]["id"], fm84.as_str());
    assert_eq!(info["similarArtist"][1]["albumCount"], 1);
    let large = info["largeImageUrl"].as_str().expect("a picture link");
    assert!(
        large.starts_with(&format!("/rest/getArtistImage?id={midnight}&v=")) && large.contains("&size=1200&"),
        "{large}"
    );
    assert!(
        info["smallImageUrl"]
            .as_str()
            .is_some_and(|url| url.contains("&size=300&"))
    );

    let fetched = store::picture_path(&harness.info_dir(), &midnight);
    let fetched_bytes = std::fs::read(&fetched).expect("the picture is kept in <config>/artist-info");
    assert_eq!(
        cover_image::measure(&fetched_bytes),
        Some((64, 64)),
        "Apple's header photo"
    );
    assert_eq!(
        files_under(&harness.music),
        music_before,
        "nothing is written into the music folder"
    );

    let cover = get(app, &format!("/rest/getCoverArt?{LISTENER}&id=ar-{midnight}")).await;
    assert_eq!(cover.status, StatusCode::OK);
    assert_eq!(
        cover_image::measure(&cover.body),
        Some((64, 64)),
        "the fetched picture, not an album cover"
    );
    let linked = get(app, large).await;
    assert_eq!(linked.status, StatusCode::OK, "{}", linked.text());
    assert!(cover_image::measure(&linked.body).is_some());

    let with_absent = get(
        app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}&includeNotPresent=true"),
    )
    .await
    .json();
    let similar = &with_absent["subsonic-response"]["artistInfo2"]["similarArtist"];
    assert_eq!(
        names(similar),
        ["Boards of Canada", "FM-84", "Gunship", "Timecop1983"]
    );
    assert_eq!(similar[2]["id"], "-1", "an artist the library does not have");
    assert_eq!(similar[3]["id"], "-1");
    let one = get(
        app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}&count=1"),
    )
    .await;
    assert_eq!(
        names(&one.json()["subsonic-response"]["artistInfo2"]["similarArtist"]),
        ["Boards of Canada"]
    );

    let xml = get(app, &format!("/rest/getArtistInfo?{LISTENER}&id={midnight}"))
        .await
        .text();
    assert!(
        xml.contains("<musicBrainzId>a5ef9a49-1d8c-4bc4-8f37-5b0d4f3a7e61</musicBrainzId>"),
        "{xml}"
    );
    assert!(
        xml.contains(&format!(
            "<similarArtist id=\"{fm84}\" name=\"FM-84\" coverArt=\"ar-{fm84}\""
        )),
        "{xml}"
    );
    assert!(
        !xml.contains("albumCount"),
        "getArtistInfo's similar artists are the folder kind: {xml}"
    );

    let hidden = get(
        app,
        &format!("/rest/getArtistInfo2?{OUTSIDER}&f=json&id={midnight}"),
    )
    .await;
    assert_eq!(
        hidden.json()["subsonic-response"]["artistInfo2"],
        json!({}),
        "an artist the caller cannot see"
    );
    let hidden_cover = get(app, &format!("/rest/getCoverArt?{OUTSIDER}&id=ar-{midnight}")).await;
    assert_ne!(cover_image::measure(&hidden_cover.body), Some((64, 64)));

    let uploads = crate::services::manage::artist_images::images_dir(&harness.config);
    std::fs::create_dir_all(&uploads).expect("uploads");
    std::fs::write(uploads.join(format!("{midnight}.jpg")), jpeg(320, [250, 250, 0])).expect("upload");
    let uploaded = get(app, &format!("/rest/getCoverArt?{LISTENER}&id=ar-{midnight}")).await;
    assert_eq!(
        cover_image::measure(&uploaded.body),
        Some((320, 320)),
        "the upload wins"
    );
    let again = get(
        app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}"),
    )
    .await
    .json();
    let relinked = again["subsonic-response"]["artistInfo2"]["largeImageUrl"]
        .as_str()
        .expect("a link")
        .to_string();
    assert_ne!(relinked, large, "the link names the upload's version");
    let served = get(app, &relinked).await;
    assert_eq!(cover_image::measure(&served.body), Some((320, 320)));
    assert_eq!(
        std::fs::read(&fetched).expect("still kept"),
        fetched_bytes,
        "the upload never replaced it"
    );

    let asked: Vec<String> = harness
        .mock
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert_eq!(
        asked
            .iter()
            .filter(|at| at.as_str() == format!("/ws/2/artist/{MIDNIGHT_MBID}"))
            .count(),
        1,
        "later asks are answered from the kept record: {asked:?}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn with_the_graph_source_off_or_weighed_at_nothing_similar_artists_skip_the_graph() {
    let switches: [fn(&mut RadioSourceSettings); 2] = [
        |sources| sources.open_music_graph = false,
        |sources| sources.open_music_graph_weight = 0.0,
    ];
    for off in switches {
        let harness = Harness::start(true).await;
        mount_the_midnight(&harness.mock).await;
        install_graph(&harness);
        let mut changed = (*harness.state.settings.current()).clone();
        off(&mut changed.radio_sources);
        harness.state.settings.set(changed);
        let midnight = harness.artist_id("The Midnight").await;

        let info = get(
            &harness.app,
            &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}&includeNotPresent=true"),
        )
        .await
        .json();
        assert_eq!(
            names(&info["subsonic-response"]["artistInfo2"]["similarArtist"]),
            ["FM-84", "Boards of Canada", "Timecop1983"],
            "Deezer's, then ListenBrainz's; nothing from the graph the owner turned off"
        );
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn an_artist_jpg_beside_the_music_is_the_picture_and_nothing_is_fetched_for_it() {
    let harness = Harness::start(true).await;
    let app = &harness.app;
    let boards = harness.artist_id("Boards of Canada").await;

    let cover = get(app, &format!("/rest/getCoverArt?{LISTENER}&id=ar-{boards}")).await;
    assert_eq!(cover.status, StatusCode::OK);
    assert_eq!(
        cover_image::measure(&cover.body),
        Some((90, 90)),
        "artist.jpg from the artist folder"
    );

    let info = get(
        app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={boards}"),
    )
    .await
    .json();
    let info = &info["subsonic-response"]["artistInfo2"];
    let large = info["largeImageUrl"].as_str().expect("a link to artist.jpg");
    let served = get(app, large).await;
    assert_eq!(cover_image::measure(&served.body), Some((90, 90)));
    assert!(info.get("biography").is_none(), "no source knows them: {info}");
    assert!(
        info.get("lastFmUrl").is_none(),
        "no page is guessed for an unknown artist: {info}"
    );

    let asked = harness.mock.received_requests().await.unwrap_or_default();
    assert!(
        !asked
            .iter()
            .any(|request| request.url.path() == "/search" || request.url.path().starts_with("/us/artist/")),
        "an artist with its own picture is never looked up on Apple: {:?}",
        asked.iter().map(|r| r.url.to_string()).collect::<Vec<_>>()
    );
    assert!(!store::picture_path(&harness.info_dir(), &boards).exists());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_day_old_record_answers_at_once_and_is_looked_up_again_in_the_background() {
    let harness = Harness::start(true).await;
    let fm84 = harness.artist_id("FM-84").await;
    let kept = ArtistRecord {
        name: "FM-84".to_string(),
        looked_up_ms: 1,
        biography: "Kept words.".to_string(),
        similar: vec![SimilarName {
            name: "The Midnight".to_string(),
            mbid: String::new(),
        }],
        ..ArtistRecord::default()
    };
    store::write(&harness.info_dir(), &fm84, &kept)
        .await
        .expect("a kept record");

    let info = get(
        &harness.app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={fm84}"),
    )
    .await
    .json();
    let info = &info["subsonic-response"]["artistInfo2"];
    assert_eq!(
        info["biography"], "Kept words.",
        "the kept record answers without waiting"
    );
    assert_eq!(names(&info["similarArtist"]), ["The Midnight"]);

    let refreshed = kept_once(&harness.info_dir(), &fm84, |record| record.looked_up_ms > 1).await;
    assert_eq!(refreshed.name, "FM-84");
    harness.shutdown().await;
}

/// A MusicBrainz name search for `needle` that must be asked exactly `times` times.
async fn searched(server: &MockServer, needle: &'static str, answer: Value, times: u64) {
    Mock::given(method("GET"))
        .and(path("/ws/2/artist/"))
        .and(query_param_contains("query", needle))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .with_priority(1)
        .expect(times)
        .named(needle)
        .mount(server)
        .await;
}

#[tokio::test]
async fn the_warmer_looks_up_every_album_artist_once_and_never_a_composer() {
    let harness = Harness::start(false).await;
    let none = json!({"artists": []});
    searched(
        &harness.mock,
        "The Midnight",
        json!({"artists": [
            {"id": MIDNIGHT_MBID, "name": "The Midnight", "sort-name": "Midnight, The", "score": 100}
        ]}),
        1,
    )
    .await;
    searched(&harness.mock, "84", none.clone(), 1).await;
    searched(&harness.mock, "Boards of Canada", none.clone(), 1).await;
    searched(&harness.mock, "Vangelis", none, 0).await;
    mount_the_midnight(&harness.mock).await;
    let midnight = harness.artist_id("The Midnight").await;
    let boards = harness.artist_id("Boards of Canada").await;
    let fm84 = harness.artist_id("FM-84").await;
    let vangelis = harness.library_artist_id("Vangelis").await;

    let without = get(
        &harness.app,
        &format!("/rest/getArtistInfo2?{LISTENER}&f=json&id={midnight}"),
    )
    .await;
    let without = without.json();
    assert!(
        without["subsonic-response"]["artistInfo2"]
            .get("biography")
            .is_none(),
        "with no lookup service, nothing is fetched: {without}"
    );

    let service = harness.service();
    let stop = CancellationToken::new();
    let warmer = tokio::spawn(service.clone().run(stop.clone()));
    for id in [&midnight, &boards, &fm84] {
        kept_once(&harness.info_dir(), id, |_| true).await;
    }
    assert!(store::picture_path(&harness.info_dir(), &midnight).exists());
    assert!(
        !store::picture_path(&harness.info_dir(), &boards).exists(),
        "artist.jpg needs no fetch"
    );
    let record = service.record(&midnight).await.expect("a record");
    assert_eq!(record.mbid, MIDNIGHT_MBID);
    assert_eq!(record.picture_source, "apple");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !store::has_record(&harness.info_dir(), &vangelis).await,
        "a composer is looked up when someone opens them, not warmed"
    );
    stop.cancel();
    let _ = warmer.await;
    harness.mock.verify().await;
    harness.shutdown().await;
}

#[tokio::test]
async fn asks_past_2000_waiting_are_dropped() {
    let harness = Harness::start(false).await;
    let service = harness.service();
    let turn = service.one_at_a_time.acquire().await.expect("the turn");
    for n in 0..=MOST_WAITING {
        service.look_up_later(&format!("waiting{n}"));
    }
    service.look_up_later("waiting0");
    assert_eq!(service.waiting.lock().len(), MOST_WAITING);
    assert!(!service.waiting.lock().contains(&format!("waiting{MOST_WAITING}")));
    drop(turn);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !service.waiting.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("every waiting ask ends");
    harness.shutdown().await;
}

/// Waits until `mock` has seen no new request for [`QUIET`], longer than the one-a-second gates
/// of MusicBrainz and Apple, and returns how many it saw.
async fn requests_settle(mock: &MockServer) -> usize {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut last = requests_seen(mock).await;
        loop {
            tokio::time::sleep(QUIET).await;
            let now = requests_seen(mock).await;
            if now == last && now > 0 {
                return now;
            }
            last = now;
        }
    })
    .await
    .expect("the warmer stops asking")
}

async fn requests_seen(mock: &MockServer) -> usize {
    mock.received_requests().await.unwrap_or_default().len()
}

#[tokio::test]
async fn a_config_folder_that_takes_no_writes_rests_the_warmer() {
    let harness = Harness::start(false).await;
    mount_the_midnight(&harness.mock).await;
    let dir = harness.info_dir();
    std::fs::write(&dir, b"not a folder").expect("a file where the folder goes");
    let service = harness.service();
    let stop = CancellationToken::new();
    let warmer = tokio::spawn(service.clone().run(stop.clone()));

    let settled = requests_settle(&harness.mock).await;
    tokio::time::sleep(QUIET).await;
    let asked = harness.mock.received_requests().await.unwrap_or_default();
    assert_eq!(asked.len(), settled, "no second pass before the rest ends");
    assert_eq!(
        asked
            .iter()
            .filter(|request| request.url.path() == "/similar-artists/json")
            .count(),
        1,
        "The Midnight was looked up once"
    );
    assert!(dir.is_file(), "nothing was written");
    stop.cancel();
    let _ = warmer.await;
    harness.shutdown().await;
}

#[tokio::test]
async fn a_warm_pass_removes_what_was_kept_for_artists_the_library_no_longer_has() {
    let harness = Harness::start(false).await;
    let midnight = harness.artist_id("The Midnight").await;
    let dir = harness.info_dir();
    let record = ArtistRecord {
        name: "Someone".to_string(),
        looked_up_ms: 1,
        ..ArtistRecord::default()
    };
    for id in [midnight.as_str(), "gone0000"] {
        store::write(&dir, id, &record).await.expect("a record");
        store::write_picture(&dir, id, jpeg(32, [1, 2, 3]))
            .await
            .expect("a picture");
    }
    let left = dir.join("gone0001.jpg.tmp");
    std::fs::write(&left, b"half").expect("a left temporary file");
    let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    std::fs::File::options()
        .write(true)
        .open(&left)
        .expect("open")
        .set_modified(hours_ago)
        .expect("aged");

    harness.service().warm_pass(&CancellationToken::new()).await;

    assert!(!dir.join("gone0000.json").exists(), "the record is removed");
    assert!(
        !store::picture_path(&dir, "gone0000").exists(),
        "the picture is removed"
    );
    assert!(!left.exists(), "the left temporary file is removed");
    assert!(
        store::has_record(&dir, &midnight).await,
        "a present artist keeps its record"
    );
    assert!(store::picture_path(&dir, &midnight).exists());
    harness.shutdown().await;
}

#[tokio::test]
async fn serving_a_fetched_picture_marks_it_served_without_changing_its_version() {
    let harness = Harness::start(false).await;
    let fm84 = harness.artist_id("FM-84").await;
    let dir = harness.info_dir();
    store::write_picture(&dir, &fm84, jpeg(48, [9, 9, 9]))
        .await
        .expect("a picture");
    let picture = store::picture_path(&dir, &fm84);
    let hours_ago = |hours: u64| std::time::SystemTime::now() - Duration::from_secs(hours * 60 * 60);
    let last_served = hours_ago(12);
    std::fs::File::options()
        .write(true)
        .open(&picture)
        .expect("open")
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(last_served)
                .set_modified(hours_ago(13)),
        )
        .expect("aged");
    let modified = std::fs::metadata(&picture)
        .and_then(|m| m.modified())
        .expect("mtime");

    let cover = get(
        &harness.app,
        &format!("/rest/getCoverArt?{LISTENER}&id=ar-{fm84}"),
    )
    .await;
    assert_eq!(cover_image::measure(&cover.body), Some((48, 48)));

    let metadata = std::fs::metadata(&picture).expect("still kept");
    let served = metadata.accessed().expect("atime");
    assert!(
        served > last_served + Duration::from_secs(60 * 60),
        "the access time says it was just served"
    );
    assert_eq!(metadata.modified().expect("mtime"), modified, "its version stays");
    harness.shutdown().await;
}

#[tokio::test]
async fn fetched_pictures_stay_within_their_budget_and_the_last_served_stays() {
    let temp = tempfile::tempdir().expect("temp");
    let dir = temp.path().join("artist-info");
    let budget = 1_000_000;
    let start = std::time::SystemTime::now() + Duration::from_secs(60 * 60);
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    let ids = ["pic0", "pic1", "pic2", "pic3", "pic4"];
    for (n, id) in ids.iter().enumerate() {
        store::write_picture(&dir, id, vec![7u8; 300_000])
            .await
            .expect("a picture");
        store::mark_served_now(&store::picture_path(&dir, id), at(2 * n as u64)).expect("served");
        if n == 2 {
            store::mark_served_now(&store::picture_path(&dir, "pic0"), at(100)).expect("served again");
        }
        store::trim_pictures(&dir, budget, id).await;
        assert!(store::picture_bytes(&dir).await <= budget, "after {id}");
    }
    let left: Vec<bool> = ids
        .iter()
        .map(|id| store::picture_path(&dir, id).exists())
        .collect();
    assert_eq!(
        left,
        [true, false, false, true, true],
        "the one served last and the newest stay; those served longest ago go"
    );
    std::fs::write(dir.join("pic0.json"), b"{}").expect("a record");
    store::trim_pictures(&dir, 1, "pic4").await;
    assert!(dir.join("pic0.json").exists(), "records are never trimmed");
    assert!(
        store::picture_path(&dir, "pic4").exists(),
        "the picture just fetched stays"
    );
}

#[tokio::test]
async fn a_fetched_picture_is_kept_at_most_1200_px() {
    let fitted = fit_picture(jpeg(1500, [20, 40, 60])).await.expect("a picture");
    assert_eq!(cover_image::measure(&fitted), Some((1200, 1200)));
    let small = fit_picture(jpeg(64, [20, 40, 60])).await.expect("a picture");
    assert_eq!(cover_image::measure(&small), Some((64, 64)));
    assert!(
        fit_picture(b"<html>not a picture</html>".to_vec())
            .await
            .is_none()
    );
}

#[test]
fn temporary_files_are_removed_only_once_their_write_is_long_over() {
    let temp = tempfile::tempdir().expect("temp");
    let fresh = temp.path().join("a.json.tmp");
    std::fs::write(&fresh, b"x").expect("temp");
    assert_eq!(
        store::remove_left_temps(temp.path(), std::time::SystemTime::now()),
        0
    );
    assert!(fresh.exists(), "a write may still be running");
    let later = std::time::SystemTime::now() + Duration::from_secs(2 * 60 * 60);
    assert_eq!(store::remove_left_temps(temp.path(), later), 1);
    assert!(!fresh.exists());
}

/// Every name in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("listing")
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_hostile_artist_id_never_names_a_file_outside_the_folder() {
    let temp = tempfile::tempdir().expect("temp");
    let config = temp.path().join("config");
    let dir = store::info_dir(&config);
    std::fs::create_dir_all(&dir).expect("folder");
    let music = temp.path().join("music");
    std::fs::create_dir_all(&music).expect("music");
    let victims = [
        config.join("escape.json"),
        config.join("escape.jpg"),
        music.join("song.json"),
        music.join("song.jpg"),
    ];
    for victim in &victims {
        std::fs::write(victim, b"untouched").expect("a file outside");
    }
    let long = "a".repeat(65);
    let hostile = [
        "",
        ".",
        "..",
        "../escape",
        "..\\escape",
        "../../music/song",
        "..%2Fescape",
        "a/b",
        "a\\b",
        "a.b",
        "C:escape",
        "/etc/passwd",
        "x\0y",
        long.as_str(),
    ];
    let record = ArtistRecord {
        name: "Hostile".to_string(),
        ..ArtistRecord::default()
    };
    for id in hostile {
        assert!(store::kept_file(&dir, id, ".json").is_none(), "{id:?}");
        store::write(&dir, id, &record)
            .await
            .expect("refused without an error");
        store::write_picture(&dir, id, b"overwrite".to_vec())
            .await
            .expect("refused without an error");
        store::mark_served(&dir, id).await;
        assert!(store::read(&dir, id).await.is_none(), "{id:?}");
        assert!(!store::has_record(&dir, id).await, "{id:?}");
    }
    store::remove_kept(&dir, hostile.iter().map(|id| id.to_string()).collect()).await;
    store::trim_pictures(&dir, 0, "").await;

    for victim in &victims {
        assert_eq!(
            std::fs::read(victim).expect("still there"),
            b"untouched",
            "{}",
            victim.display()
        );
    }
    assert!(names_in(&dir).is_empty(), "{:?}", names_in(&dir));

    store::write(&dir, "ok-id_1", &record)
        .await
        .expect("a plain id is kept");
    assert_eq!(names_in(&dir), ["ok-id_1.json"]);
    assert_eq!(
        store::kept_file(&dir, "ok-id_1", ".json").as_deref(),
        Some(dir.join("ok-id_1.json").as_path())
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_planted_in_the_folder_is_replaced_never_written_through() {
    let temp = tempfile::tempdir().expect("temp");
    let dir = store::info_dir(&temp.path().join("config"));
    std::fs::create_dir_all(&dir).expect("folder");
    let music = temp.path().join("song.flac");
    std::fs::write(&music, b"music").expect("a music file");
    let long_ago = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&music)
        .expect("open")
        .set_times(std::fs::FileTimes::new().set_accessed(long_ago))
        .expect("aged");
    std::os::unix::fs::symlink(&music, dir.join("planted.jpg.tmp")).expect("a link");
    std::os::unix::fs::symlink(&music, dir.join("served.jpg")).expect("a link");

    store::write_picture(&dir, "planted", b"picture".to_vec())
        .await
        .expect("written");
    let later = std::time::SystemTime::now() + Duration::from_secs(60 * 60);
    store::mark_served_now(&store::picture_path(&dir, "served"), later).expect("checked");

    assert_eq!(
        std::fs::metadata(&music)
            .and_then(|m| m.accessed())
            .expect("atime"),
        long_ago,
        "the access time is never written through a link"
    );
    assert_eq!(std::fs::read(&music).expect("music"), b"music");
    let kept = store::picture_path(&dir, "planted");
    assert!(std::fs::symlink_metadata(&kept).expect("kept").is_file());
    assert_eq!(std::fs::read(&kept).expect("kept"), b"picture");
}

#[test]
fn the_apple_header_photo_is_read_and_never_another_picture_on_the_page() {
    let page = |sections: Value| {
        format!(
            "<script type=\"application/json\" id=\"serialized-server-data\">{}</script>",
            json!({"data": [{"data": {"sections": sections}}]})
        )
    };
    let with = page(json!([
        {"itemKind": "similarArtists", "items": [{"artwork": {"dictionary": {"url": "https://x/a/{w}x{h}bb.{f}"}}}]},
        {"itemKind": "artistDetailHeader", "items": [{"artwork": {"dictionary": {"url": "https://x/h/{w}x{h}{c}.{f}"}}}]}
    ]));
    assert_eq!(
        apple_header_artwork(&with).as_deref(),
        Some("https://x/h/{w}x{h}{c}.{f}")
    );
    let without = page(json!([
        {"itemKind": "similarArtists", "items": [{"artwork": {"dictionary": {"url": "https://x/a/{w}x{h}bb.{f}"}}}]},
        {"itemKind": "artistDetailHeader", "items": [{"artwork": null}]}
    ]));
    assert_eq!(apple_header_artwork(&without), None);
    assert_eq!(apple_header_artwork("<html></html>"), None);
    assert_eq!(
        apple_artwork_url("https://x/h/{w}x{h}{c}.{f}", 1500),
        "https://x/h/1500x1500cc.jpg"
    );
}

#[test]
fn music_brainz_links_name_apple_deezer_and_last_fm_but_not_ended_ones() {
    let links = read_links(&json!({
        "relations": [
            {"url": {"resource": "https://itunes.apple.com/us/artist/radiohead/id657515"}},
            {"url": {"resource": "https://www.deezer.com/en/artist/399"}},
            {"ended": true, "url": {"resource": "https://www.last.fm/music/Old"}},
            {"url": {"resource": "https://www.last.fm/music/Radiohead"}}
        ],
        "release-groups": [{"title": " OK Computer "}, {"title": ""}]
    }));
    assert_eq!(links.apple_id.as_deref(), Some("657515"));
    assert_eq!(links.deezer_id.as_deref(), Some("399"));
    assert_eq!(
        links.last_fm.as_deref(),
        Some("https://www.last.fm/music/Radiohead")
    );
    assert_eq!(links.release_titles, ["OK Computer"]);
}

#[test]
fn deezer_pictures_are_asked_sharper_and_the_namesake_with_most_fans_wins() {
    assert_eq!(
        deezer_picture_url("https://cdn-images.dzcdn.net/images/artist/abc/1000x1000-000000-80-0-0.jpg"),
        "https://cdn-images.dzcdn.net/images/artist/abc/1200x1200-000000-90-0-0.jpg"
    );
    assert_eq!(deezer_picture_url("https://x/other.png"), "https://x/other.png");
    let hit = |id: &str, name: &str, fans: i32| octo_core::metadata::deezer_metadata_service::ArtistHit {
        deezer_id: id.to_string(),
        name: name.to_string(),
        fans,
        ..Default::default()
    };
    let hits = [
        hit("1", "Nirvana", 10),
        hit("2", "Nirvana", 9000),
        hit("3", "Nirvana Tribute", 99999),
    ];
    assert_eq!(
        pick_deezer_artist("Nirvana", &hits, None).map(|h| h.deezer_id),
        Some("2".into())
    );
    assert_eq!(
        pick_deezer_artist("Nirvana", &hits, Some("1")).map(|h| h.deezer_id),
        Some("1".into())
    );
    assert_eq!(
        pick_deezer_artist("Nirvanna", &hits, None),
        None,
        "a near name is someone else"
    );
}

#[test]
fn similar_lists_keep_the_sources_order_once_each_without_the_artist() {
    let list = |names: &[&str]| {
        names
            .iter()
            .map(|name| SimilarName {
                name: (*name).to_string(),
                mbid: String::new(),
            })
            .collect::<Vec<_>>()
    };
    let merged = merge_in_order(
        "Self",
        vec![list(&[]), list(&["A", "B", "C"]), list(&["self", "a", "D"])],
    );
    let merged: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(merged, ["A", "B", "C", "D"]);
}

#[test]
fn without_a_graph_file_the_graph_names_no_similar_artist() {
    let dir = tempfile::tempdir().expect("temp");
    let store = crate::services::radio::open_music_graph_store::OpenMusicGraphStore::new(dir.path());
    assert!(store.similar_artists("The Midnight", None, 10).is_empty());
}

#[test]
fn the_artist_folder_is_found_navidromes_way_and_only_artist_images_count() {
    let p = |text: &str| text.as_bytes().to_vec();
    assert_eq!(common_dir(&[p("A/B/CD1"), p("A/B/CD2")]), p("A/B"));
    assert_eq!(artist_folder(&[p("Artist/One"), p("Artist/Two")]), p("Artist"));
    assert_eq!(
        artist_folder(&[p("Artist/One")]),
        p("Artist"),
        "one album: the folder above it"
    );
    assert_eq!(
        artist_folder(&[p("Album")]),
        Vec::<u8>::new(),
        "the library's top"
    );
    assert_eq!(artist_folder(&[p("A/Album"), p("B/Album")]), Vec::<u8>::new());
    let images = |names: &[&str]| names.iter().map(|n| (*n).to_string()).collect::<Vec<_>>();
    assert_eq!(
        artist_image_in(&images(&["cover.jpg", "Artist.PNG"])).as_deref(),
        Some("Artist.PNG")
    );
    assert_eq!(
        artist_image_in(&images(&["artist.1.jpg", "artists.jpg", "artist.txt"])),
        None
    );
}

#[test]
fn picture_links_use_the_public_address_else_the_forwarded_or_direct_host() {
    let settings = octo_core::settings::SettingsStore::for_tests(AppSettings::default());
    let mut headers = axum::http::HeaderMap::new();
    assert_eq!(public_base(&settings, &headers), "");
    headers.insert("host", "octo.lan:5274".parse().expect("header"));
    assert_eq!(public_base(&settings, &headers), "http://octo.lan:5274");
    headers.insert("x-forwarded-host", "music.example.com".parse().expect("header"));
    headers.insert("x-forwarded-proto", "https".parse().expect("header"));
    assert_eq!(public_base(&settings, &headers), "https://music.example.com");
    headers.insert("x-forwarded-host", "evil.example/\"><x".parse().expect("header"));
    assert_eq!(
        public_base(&settings, &headers),
        "",
        "a host that is not a host is never used"
    );
    let configured = octo_core::settings::SettingsStore::for_tests(AppSettings {
        server: ServerSettings {
            public_url: "https://octo.example.org/".to_string(),
            ..Default::default()
        },
        ..Default::default()
    });
    assert_eq!(public_base(&configured, &headers), "https://octo.example.org");
}

#[test]
fn biographies_read_as_text_and_stand_ins_are_never_looked_up() {
    assert_eq!(plain_text("<p>One &amp; two</p>\n<br/>three"), "One & two three");
    assert!(worth_looking_up("The Midnight"));
    assert!(!worth_looking_up("[Unknown Artist]"));
    assert!(!worth_looking_up("Various Artists"));
    assert!(!worth_looking_up("  "));
}
