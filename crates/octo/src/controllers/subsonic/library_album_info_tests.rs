//! Octo-mode `getAlbumInfo` / `getAlbumInfo2` for library albums through the real pipeline: a
//! temporary music folder scanned into `library.db`, signed-in callers, and mock MusicBrainz,
//! Wikidata, Wikipedia and Last.fm servers.

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use bytes::Bytes;
use chrono::Utc;
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use octo_core::settings::{AppSettings, OutsideMusic, ServerMode, ServerSettings, SubsonicSettings};
use octo_media::cover::cover_image;
use octo_media::tags::{TagFile, embed_cover};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::app::{AppState, TestServices};
use crate::http::pipeline::{App, app_routes, build_with};
use crate::http::static_files::StaticAssets;
use crate::services::accounts::{CreateUserInput, UserRoles};
use crate::services::album_notes::{self, KIND};
use crate::services::wiki_summary::{self, Lookup, WikiSummary};

const LISTENER: &str = "u=listener&p=ListenerPass123!&v=1.16.1&c=test";
const OUTSIDER: &str = "u=outsider&p=OutsiderPass123!&v=1.16.1&c=test";
const NO_COVERS: &str = "u=nocovers&p=NoCoversPass123!&v=1.16.1&c=test";
const HOST: &str = "music.example";

const MIDNIGHT_RELEASE: &str = "11111111-1111-4111-8111-111111111111";
const MIDNIGHT_GROUP: &str = "22222222-2222-4222-8222-222222222222";
const GEOGADDI_RELEASE: &str = "33333333-3333-4333-8333-333333333333";
const GEOGADDI_GROUP: &str = "44444444-4444-4444-8444-444444444444";
const OTHER_GROUP: &str = "55555555-5555-4555-8555-555555555555";

struct Album {
    artist: &'static str,
    name: &'static str,
    release_id: Option<&'static str>,
    release_group_id: Option<&'static str>,
}

const MIDNIGHT: Album = Album {
    artist: "The Midnight",
    name: "Endless Summer",
    release_id: Some(MIDNIGHT_RELEASE),
    release_group_id: Some(MIDNIGHT_GROUP),
};

struct Reply {
    status: StatusCode,
    content_type: String,
    body: Bytes,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("expected JSON: {}", self.text()))
    }

    fn info(&self) -> Value {
        self.json()["subsonic-response"]["albumInfo"].clone()
    }
}

struct Library {
    _temp: TempDir,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    server: MockServer,
    stop: CancellationToken,
    runner: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

fn write_silent_mp3(file: &Path) {
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("audio folder");
    let mut bytes = vec![0u8; 417 * 20];
    for frame in 0..20 {
        bytes[frame * 417..frame * 417 + 4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    }
    std::fs::write(file, bytes).expect("write mp3");
}

fn jpeg(side: u32) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 88)
        .encode_image(&RgbImage::from_pixel(side, side, Rgb([200, 90, 40])))
        .expect("encode jpeg");
    out
}

fn write_album(music: &Path, album: &Album) {
    let file = music.join(album.artist).join(album.name).join("01 - Song.mp3");
    write_silent_mp3(&file);
    let mut tags = TagFile::open(&file).expect("open tags");
    tags.set_title(Some("Song"));
    tags.set_performers(&[album.artist.to_string()]);
    tags.set_album_artists(&[album.artist.to_string()]);
    tags.set_album(Some(album.name));
    tags.set_track(1);
    tags.set_music_brainz_release_id(album.release_id);
    tags.set_music_brainz_release_group_id(album.release_group_id);
    embed_cover(&mut tags, jpeg(400), "image/jpeg");
    tags.save_fixture().expect("save tags");
}

async fn add_user(state: &AppState, name: &str, password: &str, library_ids: Vec<i64>, roles: UserRoles) {
    state
        .accounts
        .create_user(CreateUserInput {
            username: name.to_string(),
            password: password.to_string(),
            display_name: name.to_string(),
            email: format!("{name}@octo.local"),
            is_admin: false,
            roles,
            library_ids,
        })
        .await
        .expect("a user");
}

impl Library {
    async fn start(albums: &[Album], adjust: impl FnOnce(&mut AppSettings, &str)) -> Library {
        let server = MockServer::start().await;
        let temp = tempfile::tempdir().expect("temp dir");
        let config_dir = temp.path().join("config");
        let music_dir = temp.path().join("music");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        for album in albums {
            write_album(&music_dir, album);
        }
        let mut settings = AppSettings {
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
        adjust(&mut settings, &server.uri());
        let overrides = TestServices {
            config_dir: Some(config_dir),
            deezer_base_url: Some("http://127.0.0.1:1".to_string()),
            last_fm_base_url: Some(format!("{}/lastfm/", server.uri())),
            music_brainz_base_url: Some(format!("{}/ws/2/", server.uri())),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        };
        let state = AppState::for_tests_with(settings, overrides);
        state.album_notes.use_wiki(WikiSummary::with_bases(
            &format!("{}/w/api.php", server.uri()),
            Some(&format!("{}/wiki", server.uri())),
        ));
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", Some("Owner"), Some("owner@octo.local"))
            .await
            .expect("an owner");
        add_user(
            &state,
            "listener",
            "ListenerPass123!",
            vec![1],
            UserRoles::default(),
        )
        .await;
        add_user(
            &state,
            "outsider",
            "OutsiderPass123!",
            Vec::new(),
            UserRoles::default(),
        )
        .await;
        add_user(
            &state,
            "nocovers",
            "NoCoversPass123!",
            vec![1],
            UserRoles {
                cover_art_role: false,
                ..UserRoles::default()
            },
        )
        .await;
        let stop = CancellationToken::new();
        let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
        let songs = albums.len();
        tokio::time::timeout(
            Duration::from_secs(20),
            state.own_library.state().wait_for(|s| {
                s.counts.present >= songs.try_into().expect("a small count") && s.pass.is_none()
            }),
        )
        .await
        .expect("the first scan finishes");
        let app = build_with((*state).clone(), app_routes(&StaticAssets::default()));
        Library {
            _temp: temp,
            state,
            app,
            server,
            stop,
            runner: Some(runner),
        }
    }

    async fn get(&self, uri: &str) -> Reply {
        let request = Request::builder()
            .uri(uri)
            .header("Host", HOST)
            .body(Body::empty())
            .expect("a request");
        let response = self.app.clone().oneshot(request).await.expect("an answer");
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let body = response.into_body().collect().await.expect("a body").to_bytes();
        Reply {
            status,
            content_type,
            body,
        }
    }

    async fn album_id(&self, name: &str) -> String {
        let list = self
            .get(&format!(
                "/rest/getAlbumList2?type=alphabeticalByName&size=50&f=json&{LISTENER}"
            ))
            .await
            .json();
        list["subsonic-response"]["albumList2"]["album"]
            .as_array()
            .expect("albums")
            .iter()
            .find(|album| album["name"] == name)
            .and_then(|album| album["id"].as_str())
            .unwrap_or_else(|| panic!("no album {name}: {list}"))
            .to_string()
    }

    async fn info(&self, id: &str, auth: &str) -> Reply {
        self.get(&format!("/rest/getAlbumInfo2?id={id}&f=json&{auth}"))
            .await
    }

    async fn asked(&self, wanted: &str) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path().starts_with(wanted))
            .count()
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

async fn wikipedia_has(server: &MockServer, group: &str, item: &str, title: &str, extract: &str) {
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("action", "query"))
        .and(query_param("srsearch", format!("haswbstatement:P436={group}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "query": { "search": [{ "title": item }] }
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("action", "wbgetentities"))
        .and(query_param("ids", item))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "entities": { item: { "sitelinks": { "enwiki": { "title": title } } } }
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/wiki/en/api/rest_v1/page/summary/{}",
            title.replace(' ', "_")
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "standard",
            "extract": extract,
            "content_urls": { "desktop": { "page": format!("https://en.wikipedia.org/wiki/{}", title.replace(' ', "_")) } }
        })))
        .mount(server)
        .await;
}

async fn wikidata_knows_nothing(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/w/api.php"))
        .and(query_param("action", "query"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "query": { "search": [] } })))
        .mount(server)
        .await;
}

fn link_path(link: &Value) -> String {
    link.as_str()
        .expect("a link")
        .strip_prefix(&format!("http://{HOST}"))
        .expect("an absolute link on the called address")
        .to_string()
}

#[tokio::test]
async fn a_tagged_album_gets_wikipedia_notes_its_release_id_and_signed_cover_links_with_no_key() {
    let library = Library::start(&[MIDNIGHT], |_, _| {}).await;
    wikipedia_has(
        &library.server,
        MIDNIGHT_GROUP,
        "Q101",
        "Endless Summer",
        "Endless Summer is the second studio album by The Midnight.",
    )
    .await;
    let id = library.album_id("Endless Summer").await;

    let reply = library.info(&id, LISTENER).await;
    let info = reply.info();
    assert_eq!(
        info["notes"],
        "Endless Summer is the second studio album by The Midnight.",
        "{}",
        reply.text()
    );
    assert_eq!(info["musicBrainzId"], MIDNIGHT_RELEASE);
    assert!(info.get("lastFmUrl").is_none(), "no key, no Last.fm: {info}");
    for (key, size) in [
        ("smallImageUrl", 300),
        ("mediumImageUrl", 600),
        ("largeImageUrl", 1200),
    ] {
        let link = link_path(&info[key]);
        assert!(link.starts_with("/rest/getAlbumImage?id=al-"), "{link}");
        assert!(link.contains(&format!("&size={size}&sig=")), "{link}");
    }

    let large = link_path(&info["largeImageUrl"]);
    let picture = library.get(&large).await;
    assert_eq!(picture.status, StatusCode::OK, "{}", picture.text());
    assert!(
        picture.content_type.starts_with("image/"),
        "{}",
        picture.content_type
    );
    assert_eq!(cover_image::measure(&picture.body), Some((400, 400)));
    let small = library.get(&link_path(&info["smallImageUrl"])).await;
    assert_eq!(cover_image::measure(&small.body), Some((300, 300)));
    let resized = large.replace("&size=1200&", "&size=1300&");
    assert_eq!(library.get(&resized).await.status, StatusCode::FORBIDDEN);
    let flipped = if large.ends_with('0') { '1' } else { '0' };
    let forged = format!("{}{flipped}", &large[..large.len() - 1]);
    assert_eq!(library.get(&forged).await.status, StatusCode::FORBIDDEN);

    let xml = library
        .get(&format!("/rest/getAlbumInfo.view?id={id}&{LISTENER}"))
        .await
        .text();
    assert!(xml.contains("<albumInfo>"), "{xml}");
    assert!(
        xml.contains("<notes>Endless Summer is the second studio album by The Midnight.</notes>"),
        "{xml}"
    );
    assert!(
        xml.contains(&format!("<musicBrainzId>{MIDNIGHT_RELEASE}</musicBrainzId>")),
        "{xml}"
    );
    assert!(!xml.contains("albumInfo2"), "{xml}");

    assert_eq!(library.asked("/w/api.php").await, 2, "kept, so asked once");
    assert_eq!(library.asked("/wiki/").await, 1);
    library.shutdown().await;
}

#[tokio::test]
async fn an_album_tagged_with_only_its_release_asks_musicbrainz_for_its_release_group() {
    let geogaddi = Album {
        artist: "Boards of Canada",
        name: "Geogaddi",
        release_id: Some(GEOGADDI_RELEASE),
        release_group_id: None,
    };
    let library = Library::start(&[geogaddi], |_, _| {}).await;
    Mock::given(method("GET"))
        .and(path(format!("/ws/2/release/{GEOGADDI_RELEASE}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": GEOGADDI_RELEASE,
            "title": "Geogaddi",
            "release-group": { "id": GEOGADDI_GROUP, "title": "Geogaddi" }
        })))
        .mount(&library.server)
        .await;
    wikipedia_has(
        &library.server,
        GEOGADDI_GROUP,
        "Q102",
        "Geogaddi",
        "Geogaddi is the second studio album by Boards of Canada.",
    )
    .await;
    let id = library.album_id("Geogaddi").await;

    let info = library.info(&id, LISTENER).await.info();
    assert_eq!(
        info["notes"],
        "Geogaddi is the second studio album by Boards of Canada."
    );
    assert_eq!(info["musicBrainzId"], GEOGADDI_RELEASE);
    library.shutdown().await;
}

#[tokio::test]
async fn an_untagged_album_takes_the_one_group_musicbrainz_matches_and_two_groups_are_a_guess() {
    let clear = Album {
        artist: "Boards of Canada",
        name: "Geogaddi",
        release_id: None,
        release_group_id: None,
    };
    let unclear = Album {
        artist: "Boards of Canada",
        name: "Twoism",
        release_id: None,
        release_group_id: None,
    };
    let library = Library::start(&[clear, unclear], |_, _| {}).await;
    let release = |title: &str, group: &str| {
        json!({
            "id": "66666666-6666-4666-8666-666666666666",
            "score": 100,
            "title": title,
            "artist-credit": [{ "name": "Boards of Canada", "joinphrase": "" }],
            "release-group": { "id": group }
        })
    };
    Mock::given(method("GET"))
        .and(path("/ws/2/release/"))
        .and(query_param("query", "release:\"Geogaddi\" AND artist:\"Boards of Canada\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "releases": [release("Geogaddi", GEOGADDI_GROUP), release("Geogaddi", GEOGADDI_GROUP), release("Geogaddi Live", OTHER_GROUP)]
        })))
        .mount(&library.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/ws/2/release/"))
        .and(query_param(
            "query",
            "release:\"Twoism\" AND artist:\"Boards of Canada\"",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "releases": [release("Twoism", GEOGADDI_GROUP), release("Twoism", OTHER_GROUP)]
        })))
        .mount(&library.server)
        .await;
    wikipedia_has(
        &library.server,
        GEOGADDI_GROUP,
        "Q102",
        "Geogaddi",
        "Geogaddi is the second studio album by Boards of Canada.",
    )
    .await;

    let found = library
        .info(&library.album_id("Geogaddi").await, LISTENER)
        .await
        .info();
    assert_eq!(
        found["notes"],
        "Geogaddi is the second studio album by Boards of Canada."
    );
    assert!(
        found.get("musicBrainzId").is_none(),
        "only a tagged id is given: {found}"
    );
    let asked_before = library.asked("/w/api.php").await;

    let guessed = library
        .info(&library.album_id("Twoism").await, LISTENER)
        .await
        .info();
    assert!(guessed.get("notes").is_none(), "{guessed}");
    assert_eq!(
        library.asked("/w/api.php").await,
        asked_before,
        "a guess asks Wikidata nothing"
    );
    library.shutdown().await;
}

#[tokio::test]
async fn with_a_last_fm_key_the_album_gets_its_last_fm_page_and_last_fm_notes_where_wikipedia_has_none() {
    let library = Library::start(&[MIDNIGHT], |settings, _| {
        settings.last_fm.api_key = "test-key".to_string();
    })
    .await;
    wikidata_knows_nothing(&library.server).await;
    Mock::given(method("GET"))
        .and(path("/lastfm/"))
        .and(query_param("method", "album.getInfo"))
        .and(query_param("artist", "The Midnight"))
        .and(query_param("album", "Endless Summer"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "album": {
                "name": "Endless Summer",
                "artist": "The Midnight",
                "url": "https://www.last.fm/music/The+Midnight/Endless+Summer",
                "wiki": {
                    "summary": "A synthwave record. <a href=\"https://www.last.fm/music/The+Midnight/Endless+Summer\">Read more on Last.fm</a>."
                }
            }
        })))
        .mount(&library.server)
        .await;
    let id = library.album_id("Endless Summer").await;

    let info = library.info(&id, LISTENER).await.info();
    assert_eq!(info["notes"], "A synthwave record.");
    assert_eq!(
        info["lastFmUrl"],
        "https://www.last.fm/music/The+Midnight/Endless+Summer"
    );
    library.shutdown().await;
}

#[tokio::test]
async fn only_an_album_the_caller_can_see_has_info_and_a_song_id_names_its_album() {
    let library = Library::start(&[MIDNIGHT], |_, _| {}).await;
    wikipedia_has(
        &library.server,
        MIDNIGHT_GROUP,
        "Q101",
        "Endless Summer",
        "Notes.",
    )
    .await;
    let id = library.album_id("Endless Summer").await;

    let hidden = library.info(&id, OUTSIDER).await.json();
    assert_eq!(hidden["subsonic-response"]["status"], "failed");
    assert_eq!(hidden["subsonic-response"]["error"]["code"], 70);
    assert_eq!(
        library.asked("/").await,
        0,
        "nothing is asked for an album the caller cannot see"
    );

    let missing = library
        .get(&format!("/rest/getAlbumInfo2?f=json&{LISTENER}"))
        .await
        .json();
    assert_eq!(missing["subsonic-response"]["error"]["code"], 10);
    let unknown = library.info("no-such-album", LISTENER).await.json();
    assert_eq!(unknown["subsonic-response"]["error"]["code"], 70);

    let album = library
        .get(&format!("/rest/getAlbum?id={id}&f=json&{LISTENER}"))
        .await
        .json();
    let song = album["subsonic-response"]["album"]["song"][0]["id"]
        .as_str()
        .expect("a song")
        .to_string();
    let by_song = library.info(&song, LISTENER).await.info();
    assert_eq!(by_song["notes"], "Notes.");
    assert_eq!(by_song["musicBrainzId"], MIDNIGHT_RELEASE);

    let no_covers = library.info(&id, NO_COVERS).await.info();
    assert_eq!(no_covers["notes"], "Notes.");
    assert!(no_covers.get("largeImageUrl").is_none(), "{no_covers}");
    library.shutdown().await;
}

#[tokio::test]
async fn a_slow_first_lookup_answers_without_notes_and_the_next_ask_has_them() {
    let library = Library::start(&[MIDNIGHT], |_, _| {}).await;
    wikipedia_has(
        &library.server,
        MIDNIGHT_GROUP,
        "Q101",
        "Endless Summer",
        "Late notes.",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/wiki/en/api/rest_v1/page/summary/Endless_Summer"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "type": "standard", "extract": "Late notes." }))
                .set_delay(Duration::from_millis(400)),
        )
        .with_priority(1)
        .mount(&library.server)
        .await;
    library
        .state
        .album_notes
        .set_first_wait(Duration::from_millis(20));
    let id = library.album_id("Endless Summer").await;

    let first = library.info(&id, LISTENER).await.info();
    assert!(first.get("notes").is_none(), "{first}");
    assert_eq!(first["musicBrainzId"], MIDNIGHT_RELEASE);
    assert!(first["largeImageUrl"].is_string(), "{first}");

    library.state.album_notes.settled(&id).await;
    let next = library.info(&id, LISTENER).await.info();
    assert_eq!(next["notes"], "Late notes.");
    library.shutdown().await;
}

#[tokio::test]
async fn old_notes_are_served_while_they_are_asked_for_again_in_the_background() {
    let library = Library::start(&[MIDNIGHT], |_, _| {}).await;
    wikipedia_has(
        &library.server,
        MIDNIGHT_GROUP,
        "Q101",
        "Endless Summer",
        "New notes.",
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/wiki/en/api/rest_v1/page/summary/Endless_Summer"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "type": "standard", "extract": "Old notes." })),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&library.server)
        .await;
    let id = library.album_id("Endless Summer").await;
    assert_eq!(library.info(&id, LISTENER).await.info()["notes"], "Old notes.");

    let cache = library.state.album_notes.cache();
    let kept = cache.get(KIND, &id).await.expect("kept");
    let fresh_enough = album_notes::FOUND_AGE.as_millis() as i64 - 60_000;
    cache
        .put(
            KIND,
            &id,
            &kept.body,
            Utc::now().timestamp_millis() - fresh_enough,
        )
        .await;
    assert_eq!(library.info(&id, LISTENER).await.info()["notes"], "Old notes.");
    assert_eq!(library.asked("/wiki/").await, 1, "not old yet, not asked again");

    let stale = album_notes::FOUND_AGE.as_millis() as i64 + 60_000;
    cache
        .put(KIND, &id, &kept.body, Utc::now().timestamp_millis() - stale)
        .await;
    assert_eq!(
        library.info(&id, LISTENER).await.info()["notes"],
        "Old notes.",
        "an old answer is served at once"
    );
    library.state.album_notes.settled(&id).await;
    assert_eq!(library.info(&id, LISTENER).await.info()["notes"], "New notes.");
    library.shutdown().await;
}

#[tokio::test]
async fn outside_music_off_still_gives_a_library_album_its_notes() {
    let library = Library::start(&[MIDNIGHT], |settings, _| {
        settings.subsonic.outside_music = OutsideMusic::Off;
    })
    .await;
    wikipedia_has(
        &library.server,
        MIDNIGHT_GROUP,
        "Q101",
        "Endless Summer",
        "Notes under Off.",
    )
    .await;
    let id = library.album_id("Endless Summer").await;

    let info = library.info(&id, LISTENER).await.info();
    assert_eq!(info["notes"], "Notes under Off.");
    library.shutdown().await;
}

#[test]
fn a_statement_search_takes_only_one_item() {
    let one = json!({ "query": { "search": [{ "title": "Q42" }] } });
    assert_eq!(
        wiki_summary::item_from_search(&one),
        Lookup::Found("Q42".to_string())
    );
    let two = json!({ "query": { "search": [{ "title": "Q1" }, { "title": "Q2" }] } });
    assert_eq!(wiki_summary::item_from_search(&two), Lookup::NotFound);
    assert_eq!(
        wiki_summary::item_from_search(&json!({ "error": {} })),
        Lookup::Unanswered
    );
}

#[test]
fn a_disambiguation_page_is_no_summary() {
    let page = json!({ "type": "disambiguation", "extract": "Geogaddi may refer to:" });
    assert_eq!(wiki_summary::summary_from(&page, "en"), Lookup::NotFound);
}

#[test]
fn articles_are_looked_for_in_the_metadata_language_then_english() {
    let settings = octo_core::settings::MetadataSettings {
        language: "de-DE, fr;q=0.8".to_string(),
        ..Default::default()
    };
    assert_eq!(wiki_summary::languages(&settings), ["de", "fr", "en"]);
    assert_eq!(
        wiki_summary::languages(&octo_core::settings::MetadataSettings::default()),
        ["en"]
    );
}

#[test]
fn a_last_fm_answer_about_another_album_is_left_out() {
    let doc = json!({ "album": { "name": "Endless Summer", "artist": "The Midnight Band", "url": "u" } });
    assert_eq!(
        album_notes::last_fm_album_from(&doc, "The Midnight", "Endless Summer"),
        Lookup::NotFound
    );
    let bare = json!({ "album": {
        "name": "Endless Summer",
        "artist": "The Midnight",
        "url": "u",
        "wiki": { "summary": "<a href=\"https://www.last.fm/music/The+Midnight\">Read more on Last.fm</a>" }
    } });
    let found = album_notes::last_fm_album_from(&bare, "The Midnight", "Endless Summer")
        .found()
        .expect("found");
    assert_eq!(found.summary, "");
    assert_eq!(found.url, "u");
}
