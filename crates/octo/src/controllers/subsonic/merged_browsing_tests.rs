//! getAlbum and getArtist merge the outside songs and albums into Navidrome's answer. The merge
//! reads JSON, and an XML client used to get Navidrome's own XML back, without the outside part:
//! half an album. Both formats must now carry the same songs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::StatusCode;
use octo_core::settings::AppSettings;
use octo_core::settings::SettingsStore;
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_subsonic::xml::XElement;
use parking_lot::Mutex;
use serde_json::Value;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::test_app::*;
use crate::app::AppState;
use crate::services::cover_art::CoverArtAggregator;
use crate::services::fingerprint::MusicBrainzClient;
use crate::services::metadata::{DeezerMetadataService, DeezerRateLimitHandler, DeezerRateLimiter};
use crate::services::soulseek::SoulseekMetadataService;
use crate::services::you_tube::YouTubeResolver;
use url::Url;

const AUTH: &str = "u=alice&t=good&s=salt&v=1.16.1&c=test";

fn json(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "application/json")
}

fn xml(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "application/xml")
}

/// Deezer knowing all four tracks of the album Navidrome holds two of.
#[derive(Clone, Default)]
struct FakeDeezer {
    /// Every path the catalog was asked for.
    calls: Arc<Mutex<Vec<String>>>,
    /// While set, the catalog answers nothing until it is cleared.
    held: Arc<AtomicBool>,
}

impl Respond for FakeDeezer {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        while self.held.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let path = request.url.path().to_string();
        let query = query_of(request);
        let q = query.get("q").cloned().unwrap_or_default();
        self.calls.lock().push(path.clone());
        // The catalog writes this title with a curly apostrophe; the library's tags do not.
        if path.starts_with("/search/album") && q.contains("Look Back") {
            return json(
                r#"{"data":[{"id":20,"title":"Don’t Look Back","record_type":"album","nb_tracks":10,"artist":{"name":"Test Artist"}},{"id":21,"title":"Look Back Again","record_type":"album","nb_tracks":10,"artist":{"name":"Test Artist"}}]}"#,
            );
        }
        // octo-player#1: a catalog album with the library album's very name, and none of its songs.
        if path.starts_with("/search/album") && q.contains("Nightcore") {
            return json(
                r#"{"data":[{"id":30,"title":"Nightcore","record_type":"album","nb_tracks":3,"artist":{"name":"Nightcore"}}]}"#,
            );
        }
        if path.starts_with("/search/album") && q.contains("Numbering Album") {
            return json(
                r#"{"data":[{"id":50,"title":"Numbering Album","record_type":"album","nb_tracks":8,"artist":{"name":"Test Artist"}}]}"#,
            );
        }
        if path.starts_with("/search/album") && q.contains("Multidisc Album") {
            return json(
                r#"{"data":[{"id":40,"title":"Multidisc Album","record_type":"album","nb_tracks":8,"artist":{"name":"Test Artist"}}]}"#,
            );
        }
        match path.as_str() {
            "/album/50" => json(
                r#"{"id":50,"title":"Numbering Album","release_date":"2001-01-01","artist":{"name":"Test Artist"}}"#,
            ),
            "/album/50/tracks" => json(
                r#"{"total":8,"data":[
                  {"title":"Alpha","duration":100,"track_position":1,"disk_number":1},
                  {"title":"Beta","duration":100,"track_position":2,"disk_number":1},
                  {"title":"Gamma","duration":100,"track_position":3,"disk_number":1},
                  {"title":"Delta","duration":100,"track_position":4,"disk_number":1},
                  {"title":"Theme","duration":100,"track_position":5,"disk_number":1},
                  {"title":"Theme","duration":100,"track_position":7,"disk_number":1},
                  {"title":"Echo","duration":100,"track_position":1,"disk_number":2},
                  {"title":"Mismatch","duration":100,"track_position":2,"disk_number":2}
                ]}"#,
            ),
            "/album/40" => json(
                r#"{"id":40,"title":"Multidisc Album","release_date":"2001-01-01","artist":{"name":"Test Artist"}}"#,
            ),
            "/album/40/tracks" => json(
                r#"{"total":8,"data":[
                  {"title":"First","duration":100,"track_position":1,"disk_number":1},
                  {"title":"Tie B","duration":100,"track_position":2,"disk_number":1},
                  {"title":"Tie A","duration":100,"track_position":2,"disk_number":1},
                  {"title":"Zero","duration":100,"track_position":3,"disk_number":1},
                  {"title":"Invalid","duration":100,"track_position":4,"disk_number":1},
                  {"title":"Disc Two Opener","duration":100,"track_position":1,"disk_number":2},
                  {"title":"Disc Two Closer","duration":100,"track_position":2,"disk_number":2},
                  {"title":"Disc Three Opener","duration":100,"track_position":1,"disk_number":3}
                ]}"#,
            ),
            "/album/30/tracks" => json(
                r#"{"total":3,"data":[
                  {"title":"Love Tonight (Nightcore Remix)","duration":142,"track_position":1,"disk_number":1,"artist":{"name":"Nightcore"}},
                  {"title":"Angel (Nightcore Remix)","duration":159,"track_position":2,"disk_number":1,"artist":{"name":"Nightcore"}},
                  {"title":"Sad Songs & Depression (Nightcore Remix)","duration":280,"track_position":3,"disk_number":1,"artist":{"name":"Nightcore"}}
                ]}"#,
            ),
            "/album/30" => json(
                r#"{"id":30,"title":"Nightcore","release_date":"2014-01-01","artist":{"name":"Nightcore"}}"#,
            ),
            _ if path.starts_with("/search/album") => json(
                r#"{"data":[{"id":1,"title":"Test Album","record_type":"album","nb_tracks":4,"artist":{"name":"Test Artist"}}]}"#,
            ),
            "/album/1/tracks" => json(
                r#"{"total":4,"data":[
                  {"title":"One","duration":100,"track_position":1,"disk_number":1,"isrc":"GBAAA0000001","artist":{"name":"Test Artist"}},
                  {"title":"Two","duration":200,"track_position":2,"disk_number":1,"isrc":"GBAAA0000002","artist":{"name":"Test Artist"}},
                  {"title":"Three","duration":300,"track_position":3,"disk_number":1,"isrc":"GBAAA0000003","artist":{"name":"Test Artist"}},
                  {"title":"Four","duration":400,"track_position":4,"disk_number":1,"isrc":"GBAAA0000004","artist":{"name":"Test Artist"}}
                ]}"#,
            ),
            "/album/2" => json(
                r#"{"id":2,"title":"Other Album","nb_tracks":9,"release_date":"2005-05-05","artist":{"name":"Test Artist"}}"#,
            ),
            "/album/1" => json(
                r#"{"id":1,"title":"Test Album","release_date":"2001-01-01","artist":{"name":"Test Artist"}}"#,
            ),
            // A bigger act whose name contains this one comes first, and a better known
            // artist of the very same name before the one the library holds.
            _ if path.starts_with("/search/artist") && q.contains("Mija") => json(
                r#"{"data":[{"id":500,"name":"Mija","nb_fan":90000,"picture_xl":"https://cdn/wrong-mija.jpg"}]}"#,
            ),
            _ if path.starts_with("/search/artist") && q.contains("Long Career") => {
                json(r#"{"data":[{"id":600,"name":"Long Career","nb_fan":9}]}"#)
            }
            _ if path.starts_with("/artist/600/albums") && query.contains_key("index") => json(
                r#"{"total":101,"data":[{"id":6100,"title":"Past The First Page","record_type":"album","release_date":"1990-02-03","nb_tracks":9}]}"#,
            )
            .set_delay(std::time::Duration::from_millis(300)),
            _ if path.starts_with("/artist/600/albums") => {
                let rows: Vec<Value> = (0..100)
                    .map(|at| {
                        serde_json::json!({"id": 6000 + at, "title": format!("Record {at}"), "record_type": "album",
                            "release_date": "2001-02-03", "nb_tracks": 9})
                    })
                    .collect();
                json(&serde_json::json!({ "total": 101, "data": rows }).to_string())
            }
            _ if path.starts_with("/artist/500/albums") => json(
                r#"{"data":[{"id":5001,"title":"Wrong Artist Album","record_type":"album","release_date":"2020-01-01"}]}"#,
            ),
            "/album/5001" => json(
                r#"{"id":5001,"title":"Wrong Artist Album","nb_tracks":8,"release_date":"2020-01-01","artist":{"name":"Mija"}}"#,
            ),
            _ if path.starts_with("/artist/501/albums") => json(
                r#"{"data":[{"id":5011,"title":"Desert Trash","record_type":"album","release_date":"2020-02-14"}]}"#,
            ),
            "/album/5011" => json(
                r#"{"id":5011,"title":"Desert Trash","nb_tracks":10,"release_date":"2020-02-14","artist":{"name":"Mija"}}"#,
            ),
            _ if path.starts_with("/search/artist") => json(
                r#"{"data":[{"id":8,"name":"Test Artist Orchestra","nb_fan":90000,"picture_xl":"https://cdn/orchestra.jpg"},{"id":9,"name":"Test Artist","nb_fan":5000,"picture_xl":"https://cdn/somebody-else.jpg"},{"id":7,"name":"Test Artist","nb_fan":10,"picture_xl":"https://cdn/test-artist.jpg"}]}"#,
            ),
            _ if path.starts_with("/artist/9/albums") => json(
                r#"{"data":[{"id":90,"title":"Somebody Else's Record","record_type":"album","release_date":"2010-01-01"}]}"#,
            ),
            // The catalog's own shape: no artist and no track counts on this listing. An EP
            // shares the album's title, and would open as the album (or the album as it).
            _ if path.starts_with("/artist/7/albums") => json(
                r#"{"data":[{"id":1,"title":"Test Album","record_type":"album","release_date":"2001-01-01"},{"id":2,"title":"Other Album","record_type":"album","release_date":"2005-05-05"},{"id":3,"title":"A Single","record_type":"single","release_date":"2006-01-01"},{"id":4,"title":"Other Album","record_type":"ep","release_date":"2004-04-04"}]}"#,
            ),
            _ => ResponseTemplate::new(404),
        }
    }
}

fn multidisc_library_album(id: &str) -> ResponseTemplate {
    let mut songs = vec![
        serde_json::json!({"id":"md-first","title":"First","track":1}),
        serde_json::json!({"id":"md-b","title":"Tie B","track":2,"discNumber":1}),
        serde_json::json!({"id":"md-a","title":"Tie A","track":2,"discNumber":1}),
        serde_json::json!({"id":"md-zero","title":"Zero","track":3,"discNumber":0}),
        serde_json::json!({"id":"md-invalid","title":"Invalid","track":4,"discNumber":"unknown"}),
        serde_json::json!({"id":"md-d2-1","title":"Disc Two Opener","track":1,"discNumber":2}),
        serde_json::json!({"id":"md-d2-2","title":"Disc Two Closer","track":2,"discNumber":2}),
        serde_json::json!({"id":"md-d3-1","title":"Disc Three Opener","track":1,"discNumber":"3"}),
    ];
    if id == "al-md-partial" {
        songs.retain(|song| song["id"] != "md-d2-1");
    }
    for song in &mut songs {
        song["albumId"] = id.into();
        song["parent"] = id.into();
        song["duration"] = 100.into();
    }
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "subsonic-response": {
            "status": "ok",
            "version": "1.16.1",
            "album": {
                "id": id, "name": "Multidisc Album", "artist": "Test Artist",
                "songCount": songs.len(), "song": songs
            }
        }
    }))
}

/// Navidrome holding two of the album's four tracks.
#[derive(Clone, Default)]
struct FakeNavidrome {
    /// The `f` each getAlbum/getArtist was asked with.
    formats: Arc<Mutex<Vec<String>>>,
}

impl Respond for FakeNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path().to_string();
        let query = query_of(request);
        let is_json = query.get("f").map(String::as_str) == Some("json");
        if path.ends_with("/rest/getAlbum") || path.ends_with("/rest/getArtist") {
            self.formats
                .lock()
                .push(query.get("f").cloned().unwrap_or_else(|| "xml".into()));
        }
        if path.ends_with("/rest/getAlbum")
            && let Some(id @ ("al-md-full" | "al-md-partial")) = query.get("id").map(String::as_str)
        {
            return multidisc_library_album(id);
        }
        if path.ends_with("/rest/getAlbum") && query.get("id").map(String::as_str) == Some("al-num") {
            return json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","album":{
                  "id":"al-num","name":"Numbering Album","artist":"Test Artist","songCount":7,
                  "song":[
                    {"id":"n-alpha","title":"Alpha","track":1,"duration":100},
                    {"id":"n-beta","title":"Beta","track":9,"duration":100},
                    {"id":"n-gamma","title":"Gamma","duration":100},
                    {"id":"n-zeta","title":"Zeta","track":0,"duration":100},
                    {"id":"n-mis","title":"Mismatch","discNumber":1,"duration":100},
                    {"id":"n-theme","title":"Theme","track":null,"duration":100},
                    {"id":"n-echo","title":"Echo","duration":100}
                  ]}}}"#,
            );
        }
        if path.ends_with("/rest/getAlbum") && query.get("id").map(String::as_str) == Some("al-nc") {
            return json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","album":{
                  "id":"al-nc","name":"Nightcore","artist":"Nightcore","songCount":3,"duration":518,
                  "song":[
                    {"id":"nc-1","title":"Believer (Rock Version)","album":"Nightcore","artist":"Missigno","track":1,"discNumber":2,"duration":216},
                    {"id":"nc-2","title":"Mi Mi Mi (Rock Version)","album":"Nightcore","artist":"Missigno","track":2,"discNumber":1,"duration":168},
                    {"id":"nc-3","title":"MAGIC","album":"Nightcore","artist":"Missigno","track":1,"discNumber":1,"duration":134}
                  ]}}}"#,
            );
        }
        if path.ends_with("/rest/getAlbum") {
            return if is_json {
                json(
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","album":{
                      "id":"al-1","name":"Test Album","artist":"Test Artist","songCount":2,"duration":400,
                      "genres":[{"name":"Rock"}],
                      "song":[
                        {"id":"s-1","title":"One","album":"Test Album","artist":"Test Artist","track":1,"duration":100,"isrc":["GBAAA0000001"],"replayGain":{"trackGain":-6.5},"path":"Test Artist/Test Album/01 One.flac","size":34684600,"created":"2026-08-14T23:11:28Z","suffix":"flac","bitRate":867},
                        {"id":"s-3","title":"Three","album":"Test Album","artist":"Test Artist","track":3,"duration":300,"isrc":[]}
                      ]}}}"#,
                )
            } else {
                xml(
                    r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"><album id="al-1" name="Test Album" artist="Test Artist" songCount="2"><song id="s-1" title="One" track="1"/><song id="s-3" title="Three" track="3"/></album></subsonic-response>"#,
                )
            };
        }
        if path.ends_with("/rest/getArtist") && query.get("id").map(String::as_str) == Some("ar-mb-direct") {
            return json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{"id":"ar-mb-direct","name":"Mija","musicBrainzId":"11111111-2222-3333-4444-555555555555","albumCount":1,"album":[{"id":"al-mb-1","name":"Bootleg Tape","artist":"Mija","songCount":3}]}}}"#,
            );
        }
        if path.ends_with("/rest/getArtist") && query.get("id").map(String::as_str) == Some("ar-mb-nomatch") {
            return json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{"id":"ar-mb-nomatch","name":"Mija","musicBrainzId":"22222222-2222-3333-4444-555555555555","albumCount":1,"album":[{"id":"al-mb-2","name":"Bootleg Tape","artist":"Mija","songCount":3}]}}}"#,
            );
        }
        if path.ends_with("/rest/getArtist") && query.get("id").map(String::as_str) == Some("ar-long") {
            return json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{"id":"ar-long","name":"Long Career","albumCount":1,"album":[{"id":"al-long","name":"Record 1","artist":"Long Career","songCount":9}]}}}"#,
            );
        }
        if path.ends_with("/rest/getArtist") {
            return if is_json {
                json(
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{"id":"ar-1","name":"Test Artist","albumCount":1,"album":[{"id":"al-1","name":"Test Album","artist":"Test Artist","songCount":2,"releaseTypes":["album","compilation"]}]}}}"#,
                )
            } else {
                xml(
                    r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"><artist id="ar-1" name="Test Artist" albumCount="1"><album id="al-1" name="Test Album"><releaseTypes>album</releaseTypes><releaseTypes>compilation</releaseTypes></album></artist></subsonic-response>"#,
                )
            };
        }
        if path.ends_with("/rest/ping") {
            return json(r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#);
        }
        ResponseTemplate::new(404)
    }
}

/// The app over the fake Navidrome, its catalog over the fake Deezer.
struct Merged {
    state: octo_gate_ticket::Guarded<AppState>,
    deezer: FakeDeezer,
    navidrome: FakeNavidrome,
    _servers: (MockServer, MockServer, Option<MockServer>),
}

impl Merged {
    async fn new() -> Merged {
        Self::with_music_brainz(None).await
    }

    async fn with_music_brainz(mb_server: Option<MockServer>) -> Merged {
        let navidrome = FakeNavidrome::default();
        let navidrome_server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(navidrome.clone())
            .mount(&navidrome_server)
            .await;
        let deezer = FakeDeezer::default();
        let deezer_server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(deezer.clone())
            .mount(&deezer_server)
            .await;

        let deezer_base = deezer_server.uri();
        let mb_base = mb_server
            .as_ref()
            .map(|s| Url::parse(&format!("{}/ws/2/", s.uri())).expect("mb url"));
        let state = state_with(settings(&navidrome_server.uri()), move |inner| {
            let deezer_settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
            let http = Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new())));
            let catalog = Arc::new(DeezerMetadataService::with_base_url(
                http,
                deezer_settings,
                deezer_base,
            ));
            inner.music_metadata = Arc::new(SoulseekMetadataService::new(
                Arc::new(YouTubeResolver::with_base_url(Some("http://127.0.0.1:1"))),
                inner.external_id_registry.clone(),
                catalog,
                Arc::new(CoverArtAggregator::new(Vec::new())),
                None,
            ));
            inner.metadata_service = inner.music_metadata.clone();
            if let Some(base) = mb_base {
                inner.music_brainz = Arc::new(MusicBrainzClient::with_base_url(base));
            }
        });
        Merged {
            state,
            deezer,
            navidrome,
            _servers: (navidrome_server, deezer_server, mb_server),
        }
    }

    async fn get(&self, uri: &str) -> Reply {
        get(&app(&self.state), uri).await
    }

    async fn json(&self, uri: &str) -> Value {
        let reply = self.get(uri).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}: {}", reply.text());
        reply.json()
    }

    /// `getAlbum`'s answer once its fill-in has come, asking again while the page says it is
    /// still coming, as the web player does.
    async fn album_json(&self, uri: &str) -> Value {
        let mut answer = self.json(uri).await;
        for _ in 0..500 {
            if answer["subsonic-response"]["album"]["octoFillInPending"] != true {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            answer = self.json(uri).await;
        }
        answer
    }

    /// `getAlbum`'s reply in either format once its fill-in has come, asking again while the
    /// page says it is still coming.
    async fn album_reply(&self, uri: &str) -> Reply {
        let mut reply = self.get(uri).await;
        for _ in 0..500 {
            if !reply.text().contains("octoFillInPending") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            reply = self.get(uri).await;
        }
        reply
    }

    async fn album_xml(&self, uri: &str) -> XElement {
        let reply = self.album_reply(uri).await;
        XElement::parse(&reply.text())
            .unwrap_or_else(|e| panic!("{uri} is not XML ({e:?}): {}", reply.text()))
    }

    async fn xml(&self, uri: &str) -> XElement {
        let reply = self.get(uri).await;
        XElement::parse(&reply.text())
            .unwrap_or_else(|e| panic!("{uri} is not XML ({e:?}): {}", reply.text()))
    }
}

fn names(values: &Value, key: &str) -> Vec<String> {
    values
        .as_array()
        .expect("a list")
        .iter()
        .map(|v| v[key].as_str().unwrap_or_default().to_string())
        .collect()
}

fn children<'a>(element: &'a XElement, name: &str) -> Vec<&'a XElement> {
    element.elements().filter(|e| e.name == name).collect()
}

fn child<'a>(element: &'a XElement, name: &str) -> &'a XElement {
    element
        .elements()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("no <{name}> in <{}>", element.name))
}

#[tokio::test]
async fn get_album_xml_carries_the_same_merged_songs_as_json() {
    let fixture = Merged::new().await;

    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-1"))
        .await;
    let json_songs = names(&json["subsonic-response"]["album"]["song"], "title");

    let response = fixture
        .album_reply(&format!("/rest/getAlbum.view?{AUTH}&id=al-1"))
        .await;
    assert_eq!(response.media_type().as_deref(), Some("application/xml"));
    let xml = XElement::parse(&response.text()).expect("XML");
    let album = child(&xml, "album");
    let xml_songs: Vec<String> = children(album, "song")
        .iter()
        .map(|s| s.attribute("title").unwrap_or_default().to_string())
        .collect();

    assert_eq!(json_songs, ["One", "Two", "Three", "Four"]);
    assert_eq!(json_songs, xml_songs);
    assert_eq!(album.attribute("songCount"), Some("4"));
    assert_eq!(xml.attribute("status"), Some("ok"));
    // Navidrome was asked for JSON both times: the merge reads JSON.
    assert!(fixture.navidrome.formats.lock().iter().all(|f| f == "json"));
}

#[tokio::test]
async fn get_album_waits_for_a_catalog_that_answers_late() {
    let fixture = Merged::new().await;
    let uri = format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-1");
    fixture.deezer.held.store(true, Ordering::SeqCst);

    let early = fixture.json(&uri).await;
    assert_eq!(early["subsonic-response"]["album"]["octoFillInPending"], true);
    assert_eq!(
        early["subsonic-response"]["album"]["song"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    fixture.deezer.held.store(false, Ordering::SeqCst);
    let full = fixture.album_json(&uri).await;
    assert_eq!(
        names(&full["subsonic-response"]["album"]["song"], "title"),
        ["One", "Two", "Three", "Four"]
    );
    let xml = fixture
        .album_xml(&format!("/rest/getAlbum.view?{AUTH}&id=al-1"))
        .await;
    assert_eq!(children(child(&xml, "album"), "song").len(), 4);
}

#[tokio::test]
async fn get_album_keeps_a_complete_multidisc_album_in_disc_and_track_order() {
    let fixture = Merged::new().await;
    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-md-full"))
        .await;
    let album = &json["subsonic-response"]["album"];
    assert_eq!(
        names(&album["song"], "id"),
        [
            "md-first",
            "md-b",
            "md-a",
            "md-zero",
            "md-invalid",
            "md-d2-1",
            "md-d2-2",
            "md-d3-1"
        ]
    );
    assert_eq!(album["songCount"], 8);
    assert_eq!(album["duration"], 800);
    assert!(
        album["song"]
            .as_array()
            .unwrap()
            .iter()
            .all(|song| song["isExternal"].as_bool() == Some(false))
    );
    assert!(
        fixture
            .deezer
            .calls
            .lock()
            .iter()
            .any(|c| c == "/album/40/tracks")
    );
}

#[tokio::test]
async fn get_album_places_an_external_song_on_its_disc_in_json_and_xml() {
    let fixture = Merged::new().await;
    let uri = format!("/rest/getAlbum.view?{AUTH}&id=al-md-partial");
    let json = fixture.album_json(&format!("{uri}&f=json")).await;
    let album = &json["subsonic-response"]["album"];
    let songs = album["song"].as_array().unwrap();
    let ids = names(&album["song"], "id");
    assert_eq!(ids.len(), 8);
    assert_eq!(ids[..5], ["md-first", "md-b", "md-a", "md-zero", "md-invalid"]);
    assert_eq!(ids[6..], ["md-d2-2", "md-d3-1"]);
    assert!(!ids[5].is_empty());
    assert_eq!(ids.iter().filter(|id| *id == &ids[5]).count(), 1);
    assert_eq!(album["songCount"], 8);
    assert_eq!(album["duration"], 800);
    for (index, song) in songs.iter().enumerate() {
        assert_eq!(song["albumId"], "al-md-partial");
        assert_eq!(song["parent"], "al-md-partial");
        assert_eq!(song["isExternal"], index == 5);
    }
    assert_eq!(songs[5]["title"], "Disc Two Opener");
    assert_eq!(songs[5]["discNumber"], 2);
    assert_eq!(songs[5]["track"], 1);

    let xml = fixture.album_xml(&uri).await;
    let album = child(&xml, "album");
    let songs = children(album, "song");
    let xml_ids: Vec<_> = songs.iter().map(|song| song.attribute("id").unwrap()).collect();
    assert_eq!(xml_ids, ids);
    assert_eq!(songs[5].attribute("discNumber"), Some("2"));
    assert_eq!(songs[5].attribute("track"), Some("1"));
    assert_eq!(album.attribute("songCount"), Some("8"));
    assert_eq!(album.attribute("duration"), Some("800"));
}

async fn numbering_songs(fixture: &Merged) -> HashMap<String, Value> {
    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-num"))
        .await;
    json["subsonic-response"]["album"]["song"]
        .as_array()
        .expect("songs")
        .iter()
        .map(|song| (song["id"].as_str().unwrap_or_default().to_string(), song.clone()))
        .collect()
}

#[tokio::test]
async fn get_album_numbers_an_owned_song_without_a_track_as_the_album_does_in_json_and_xml() {
    let fixture = Merged::new().await;
    let songs = numbering_songs(&fixture).await;
    assert_eq!(songs["n-gamma"]["track"], 3);
    assert_eq!(songs["n-gamma"]["isExternal"], false);
    assert_eq!(songs["n-theme"]["track"], 5);
    assert_eq!(songs["n-echo"]["track"], 1);
    assert_eq!(songs["n-echo"]["discNumber"], 2);

    let xml = fixture
        .album_xml(&format!("/rest/getAlbum.view?{AUTH}&id=al-num"))
        .await;
    let rows = children(child(&xml, "album"), "song");
    let row = |id: &str| {
        *rows
            .iter()
            .find(|song| song.attribute("id") == Some(id))
            .unwrap_or_else(|| panic!("no {id}"))
    };
    assert_eq!(row("n-gamma").attribute("track"), Some("3"));
    assert_eq!(row("n-echo").attribute("track"), Some("1"));
    assert_eq!(row("n-echo").attribute("discNumber"), Some("2"));
    let ids: Vec<_> = rows.iter().map(|song| song.attribute("id").unwrap()).collect();
    assert_eq!(ids[..2], ["n-alpha", "n-gamma"]);
    assert_eq!(ids[3..], ["n-theme", "n-beta", "n-zeta", "n-mis", "n-echo"]);
}

#[tokio::test]
async fn get_album_keeps_the_number_an_owned_song_has_when_the_catalog_disagrees() {
    let fixture = Merged::new().await;
    let songs = numbering_songs(&fixture).await;
    assert_eq!(songs["n-beta"]["track"], 9);
    assert_eq!(songs["n-alpha"]["track"], 1);
}

#[tokio::test]
async fn get_album_puts_an_unpaired_unnumbered_song_after_the_numbered_ones_of_its_disc() {
    let fixture = Merged::new().await;
    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-num"))
        .await;
    let ids = names(&json["subsonic-response"]["album"]["song"], "id");
    assert_eq!(ids[0], "n-alpha");
    assert_eq!(ids[1], "n-gamma");
    assert_eq!(ids[3], "n-theme");
    assert_eq!(ids[4], "n-beta");
    assert_eq!(ids[5..7], ["n-zeta", "n-mis"]);
    assert_eq!(ids[7], "n-echo");
    assert_eq!(ids.len(), 8);
}

#[tokio::test]
async fn get_album_gives_no_number_from_the_wrong_disc() {
    let fixture = Merged::new().await;
    let songs = numbering_songs(&fixture).await;
    assert!(songs["n-mis"].get("track").is_none());
    assert_eq!(songs["n-mis"]["discNumber"], 1);
}

#[tokio::test]
async fn get_album_numbers_a_recording_the_album_lists_twice_by_its_first_position() {
    let fixture = Merged::new().await;
    let songs = numbering_songs(&fixture).await;
    assert_eq!(songs["n-theme"]["track"], 5);
    assert_eq!(songs.values().filter(|song| song["title"] == "Theme").count(), 1);
}

#[tokio::test]
async fn get_album_leaves_an_album_alone_when_the_catalog_album_only_shares_its_name() {
    let fixture = Merged::new().await;

    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-nc"))
        .await;
    let album = &json["subsonic-response"]["album"];

    assert_eq!(
        names(&album["song"], "title"),
        ["Believer (Rock Version)", "Mi Mi Mi (Rock Version)", "MAGIC"]
    );
    assert_eq!(album["songCount"], 3);
    // The catalog was asked, and its album turned down for having none of these songs.
    assert!(
        fixture
            .deezer
            .calls
            .lock()
            .iter()
            .any(|c| c == "/album/30/tracks")
    );
}

#[tokio::test]
async fn get_album_marks_the_songs_the_library_does_not_hold() {
    let fixture = Merged::new().await;

    let json = fixture
        .album_json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id=al-1"))
        .await;
    let songs: HashMap<String, Value> = json["subsonic-response"]["album"]["song"]
        .as_array()
        .expect("songs")
        .iter()
        .map(|s| (s["title"].as_str().unwrap_or_default().to_string(), s.clone()))
        .collect();

    // The library's songs go out as Navidrome described them.
    let one = &songs["One"];
    assert_eq!(one["isExternal"], false);
    assert_eq!(one["id"], "s-1");
    assert_eq!(one["path"], "Test Artist/Test Album/01 One.flac");
    assert_eq!(one["size"], 34684600);
    assert_eq!(one["created"], "2026-08-14T23:11:28Z");
    assert_eq!(one["bitRate"], 867);
    assert_eq!(songs["Three"]["isExternal"], false);

    // The outside ones say so, and claim no file.
    for title in ["Two", "Four"] {
        let song = &songs[title];
        assert_eq!(song["isExternal"], true, "{title}");
        for key in ["path", "size", "created"] {
            assert!(song.get(key).is_none(), "{title} has {key}");
        }
        // Navidrome's JSON always writes these: 0 says nothing is known of the stream.
        for key in ["bitDepth", "samplingRate", "channelCount"] {
            assert_eq!(song[key], 0, "{title} {key}");
        }
        assert_eq!(song["suffix"], "m4a", "{title}");
        // Filed under the album the page was opened as, like the library's songs.
        assert_eq!(song["albumId"], "al-1", "{title}");
        assert_eq!(song["parent"], "al-1", "{title}");
    }

    // An app that hides songs without a size (Amperfy) is given one for each outside song,
    // and the library's sizes are left as they are.
    let amperfy = fixture
        .album_xml(&format!("/rest/getAlbum.view?{AUTH}&id=al-1&c=Amperfy"))
        .await;
    for song in children(child(&amperfy, "album"), "song") {
        match song.attribute("title") {
            Some("One") => assert_eq!(song.attribute("size"), Some("34684600")),
            Some("Two" | "Four") => {
                assert_eq!(song.attribute("size"), Some("1"), "{song:?}");
                assert_eq!(song.attribute("albumId"), Some("al-1"), "{song:?}");
            }
            _ => {}
        }
    }

    // XML says the same.
    let xml = fixture
        .album_xml(&format!("/rest/getAlbum.view?{AUTH}&id=al-1"))
        .await;
    let rows: HashMap<String, &XElement> = children(child(&xml, "album"), "song")
        .into_iter()
        .map(|s| (s.attribute("title").unwrap_or_default().to_string(), s))
        .collect();
    assert_eq!(rows["One"].attribute("isExternal"), Some("false"));
    assert_eq!(
        rows["One"].attribute("path"),
        Some("Test Artist/Test Album/01 One.flac")
    );
    assert_eq!(rows["Two"].attribute("isExternal"), Some("true"));
    assert_eq!(rows["Two"].attribute("path"), None);
    assert_eq!(rows["Two"].attribute("created"), None);
    // XML leaves the unknown stream facts out.
    for key in ["bitDepth", "samplingRate", "channelCount"] {
        assert_eq!(rows["Two"].attribute(key), None, "{key}");
    }

    // The outside song opens by its id, marked the same way, without asking Navidrome.
    let two_id = songs["Two"]["id"].as_str().expect("an id").to_string();
    let opened = fixture
        .json(&format!("/rest/getSong.view?{AUTH}&f=json&id={two_id}"))
        .await;
    let song = &opened["subsonic-response"]["song"];
    assert_eq!(song["title"], "Two");
    assert_eq!(song["isExternal"], true);
    assert!(song.get("path").is_none());

    // play:Sub files every song under its path and date added (issue #219): its outside rows
    // carry both, in getAlbum's XML and getSong's JSON, and its library rows stay Navidrome's.
    let play_sub = fixture
        .album_xml(&format!(
            "/rest/getAlbum.view?{AUTH}&id=al-1&c=playSub_iPhone12Pro"
        ))
        .await;
    let rows: HashMap<String, &XElement> = children(child(&play_sub, "album"), "song")
        .into_iter()
        .map(|s| (s.attribute("title").unwrap_or_default().to_string(), s))
        .collect();
    assert_eq!(
        rows["One"].attribute("path"),
        Some("Test Artist/Test Album/01 One.flac")
    );
    assert_eq!(rows["Two"].attribute("isExternal"), Some("true"));
    let path = rows["Two"].attribute("path").expect("a path");
    assert!(path.contains("/Two.") && !path.contains("//"), "{path}");
    assert!(rows["Two"].attribute("created").is_some_and(|c| c.ends_with('Z')));
    let opened = fixture
        .json(&format!(
            "/rest/getSong.view?{AUTH}&f=json&id={two_id}&c=playSub_iPhone12Pro"
        ))
        .await;
    let song = &opened["subsonic-response"]["song"];
    assert!(
        song["path"].as_str().is_some_and(|p| p.contains("/Two.")),
        "{song}"
    );
    assert!(song["created"].is_string(), "{song}");
}

#[tokio::test]
async fn get_album_xml_writes_lists_and_objects_the_open_subsonic_way() {
    let fixture = Merged::new().await;

    let xml = fixture
        .album_xml(&format!("/rest/getAlbum.view?{AUTH}&id=al-1"))
        .await;
    let album = child(&xml, "album");
    let songs = children(album, "song");
    let one = songs
        .iter()
        .find(|s| s.attribute("title") == Some("One"))
        .expect("One");
    let two = songs
        .iter()
        .find(|s| s.attribute("title") == Some("Two"))
        .expect("Two");

    // A list of plain values: one text element each. An object: one child element.
    let isrcs =
        |song: &XElement| -> Vec<String> { children(song, "isrc").iter().map(|e| e.value()).collect() };
    assert_eq!(isrcs(one), ["GBAAA0000001"]);
    assert_eq!(child(one, "replayGain").attribute("trackGain"), Some("-6.5"));
    // An outside song carries Deezer's code the same way.
    assert_eq!(isrcs(two), ["GBAAA0000002"]);
    // A list of objects: one element each, named for the list.
    assert_eq!(child(album, "genres").attribute("name"), Some("Rock"));
    // Plain values are attributes, never child elements.
    assert_eq!(one.attribute("track"), Some("1"));
    assert!(children(one, "track").is_empty());
}

#[tokio::test]
async fn get_artist_a_library_artist_gains_the_albums_the_library_lacks() {
    let fixture = Merged::new().await;

    let json = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id=ar-1"))
        .await;
    let artist = &json["subsonic-response"]["artist"];
    let albums = artist["album"].as_array().expect("albums").clone();

    // The owned album once, then the outside ones, the album before the single.
    assert_eq!(
        names(&artist["album"], "name"),
        ["Test Album", "Other Album", "A Single"]
    );
    assert_eq!(artist["albumCount"], 3);
    let outside = &albums[1];
    assert_eq!(outside["artist"], "Test Artist");
    // It links back to the library artist, not to an outside copy of them.
    assert_eq!(outside["artistId"], "ar-1");
    assert_eq!(outside["year"], 2005);
    // The listing has no track count; the album's own record fills it in.
    assert_eq!(outside["songCount"], 9);

    // And the outside album opens, as the album rather than the EP of its name.
    let outside_id = outside["id"].as_str().expect("an id").to_string();
    let opened = fixture
        .json(&format!("/rest/getAlbum.view?{AUTH}&f=json&id={outside_id}"))
        .await;
    assert_eq!(opened["subsonic-response"]["album"]["name"], "Other Album");
    let routing = fixture
        .state
        .external_id_registry
        .lookup(&outside_id)
        .expect("registered")
        .snapshot();
    assert_eq!(routing.external_album_id.as_deref(), Some("2"));
}

#[tokio::test]
async fn get_artist_an_outside_artists_page_lists_their_albums() {
    let fixture = Merged::new().await;
    let id = fixture.state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some("Test Artist".into()),
        // Tapped in search: this artist, not the better known one of the name.
        external_artist_id: Some("7".into()),
        ..Default::default()
    });

    let json = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id={id}"))
        .await;
    let artist = &json["subsonic-response"]["artist"];

    assert_eq!(
        names(&artist["album"], "name"),
        ["Other Album", "Test Album", "A Single"]
    );
    for album in artist["album"].as_array().expect("albums") {
        assert_eq!(album["artistId"], id.as_str());
    }
}

#[tokio::test]
async fn get_artist_says_more_albums_are_coming_until_the_page_has_them_all() {
    for library_artist in [true, false] {
        let fixture = Merged::new().await;
        let id = if library_artist {
            "ar-long".to_string()
        } else {
            fixture.state.external_id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some("Long Career".into()),
                ..Default::default()
            })
        };
        let uri = format!("/rest/getArtist.view?{AUTH}&f=json&id={id}");

        let first = fixture.json(&uri).await["subsonic-response"]["artist"].clone();
        assert_eq!(first["albumCount"], 100);
        assert_eq!(first["octoAlbumsPending"], true);

        let mut page = first;
        for _ in 0..500 {
            if page["octoAlbumsPending"] != true {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            page = fixture.json(&uri).await["subsonic-response"]["artist"].clone();
        }
        assert!(page.get("octoAlbumsPending").is_none());
        assert_eq!(page["albumCount"], 101);
        assert!(names(&page["album"], "name").contains(&"Past The First Page".to_string()));
    }
}

#[tokio::test]
async fn get_artist_xml_carries_the_same_albums_as_json() {
    let fixture = Merged::new().await;

    let json = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id=ar-1"))
        .await;
    let json_albums = names(&json["subsonic-response"]["artist"]["album"], "name");

    let response = fixture.get(&format!("/rest/getArtist.view?{AUTH}&id=ar-1")).await;
    assert_eq!(response.media_type().as_deref(), Some("application/xml"));
    let xml = XElement::parse(&response.text()).expect("XML");
    let artist = child(&xml, "artist");
    let xml_albums: Vec<String> = children(artist, "album")
        .iter()
        .map(|a| a.attribute("name").unwrap_or_default().to_string())
        .collect();

    assert!(!json_albums.is_empty());
    assert_eq!(json_albums, xml_albums);
    assert_eq!(artist.attribute("name"), Some("Test Artist"));
}

#[tokio::test]
async fn get_artist_every_album_says_what_kind_of_release_it_is() {
    let fixture = Merged::new().await;

    let json = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id=ar-1"))
        .await;
    let types: HashMap<String, Vec<String>> = json["subsonic-response"]["artist"]["album"]
        .as_array()
        .expect("albums")
        .iter()
        .map(|a| {
            (
                a["name"].as_str().unwrap_or_default().to_string(),
                a["releaseTypes"]
                    .as_array()
                    .expect("release types")
                    .iter()
                    .map(|t| t.as_str().unwrap_or_default().to_string())
                    .collect(),
            )
        })
        .collect();

    // The library's album keeps what Navidrome said, word for word.
    assert_eq!(types["Test Album"], ["album", "compilation"]);
    // The outside ones say what the catalog calls them, in the same lowercase words, so
    // one artist's list never mixes "album" and "Album".
    assert_eq!(types["Other Album"], ["album"]);
    assert_eq!(types["A Single"], ["single"]);
    assert!(types.values().flatten().all(|t| *t == t.to_lowercase()));

    let xml = fixture.xml(&format!("/rest/getArtist.view?{AUTH}&id=ar-1")).await;
    let xml_types: HashMap<String, Vec<String>> = children(child(&xml, "artist"), "album")
        .iter()
        .map(|a| {
            (
                a.attribute("name").unwrap_or_default().to_string(),
                children(a, "releaseTypes").iter().map(|e| e.value()).collect(),
            )
        })
        .collect();
    assert_eq!(types, xml_types);
}

/// The answers getSong, getArtist and getAlbum give without the catalog.
#[tokio::test]
async fn missing_and_unknown_ids_answer_without_the_catalog() {
    let fixture = Merged::new().await;

    for endpoint in ["getSong", "getArtist", "getAlbum"] {
        let missing = fixture.json(&format!("/rest/{endpoint}?{AUTH}&f=json")).await;
        assert_eq!(missing["subsonic-response"]["error"]["code"], 10, "{endpoint}");
        assert_eq!(
            missing["subsonic-response"]["error"]["message"], "Missing id parameter",
            "{endpoint}"
        );
    }
    let song = fixture
        .json(&format!("/rest/getSong?{AUTH}&f=json&id=ext-deezer-song-1"))
        .await;
    assert_eq!(song["subsonic-response"]["error"]["message"], "Song not found");
    let playlist = fixture
        .json(&format!("/rest/getAlbum?{AUTH}&f=json&id=pl-deezer-777"))
        .await;
    assert_eq!(
        playlist["subsonic-response"]["error"]["message"],
        "Playlist not found"
    );
    // A local getSong goes to Navidrome, and Navidrome's failure escapes to the global handler.
    let relayed = fixture.get(&format!("/rest/getSong?{AUTH}&f=json&id=nope")).await;
    assert_eq!(relayed.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        relayed.envelope()["error"]["message"],
        "External service unavailable"
    );
}

#[tokio::test]
async fn get_artist_uses_musicbrainz_deezer_relation_over_namesake() {
    let mb_server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(json(
            r#"{
                "id": "11111111-2222-3333-4444-555555555555",
                "relations": [{"ended": false, "url": {"resource": "https://www.deezer.com/artist/501"}}],
                "release-groups": [{"title": "Desert Trash"}]
            }"#,
        ))
        .mount(&mb_server)
        .await;
    let fixture = Merged::with_music_brainz(Some(mb_server)).await;

    let reply = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id=ar-mb-direct"))
        .await;
    let albums = names(&reply["subsonic-response"]["artist"]["album"], "name");
    assert_eq!(albums, ["Bootleg Tape", "Desert Trash"]);
    assert!(
        !fixture
            .deezer
            .calls
            .lock()
            .iter()
            .any(|p| p.starts_with("/search/artist")),
        "direct Deezer relation should skip name search"
    );
}

#[tokio::test]
async fn get_artist_refuses_unmatched_namesake_when_musicbrainz_releases_exist() {
    let mb_server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(json(
            r#"{
                "id": "22222222-2222-3333-4444-555555555555",
                "relations": [],
                "release-groups": [{"title": "Desert Trash"}]
            }"#,
        ))
        .mount(&mb_server)
        .await;
    let fixture = Merged::with_music_brainz(Some(mb_server)).await;

    let reply = fixture
        .json(&format!("/rest/getArtist.view?{AUTH}&f=json&id=ar-mb-nomatch"))
        .await;
    let albums = names(&reply["subsonic-response"]["artist"]["album"], "name");
    assert_eq!(albums, ["Bootleg Tape"]);
}
