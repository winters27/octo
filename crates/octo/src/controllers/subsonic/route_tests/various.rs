//! Generated playlists through getPlaylists, getPlaylist and updatePlaylist, repeated
//! parameters on updatePlaylist, the song lengths a client receives, and checks of ping,
//! getRandomSongs, the info endpoints, getSimilarSongs and the radio stream's route.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use octo_core::last_fm::last_fm_radio_state_store::station_id;
use octo_core::models::domain::Album;
use octo_core::models::radio::{LastFmRadioStation, LastFmRadioStationKind, LastFmRadioTrack};
use octo_core::settings::{AppSettings, GeneratedPlaylistSettings, LastFmSettings, SubsonicSettings};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

use super::{TestMetadata, app, get, get_string, query_value, send};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;

fn ok_json(inner: &str) -> String {
    format!(
        r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1"{}}}}}"#,
        if inner.is_empty() {
            String::new()
        } else {
            format!(",{inner}")
        }
    )
}

fn json_reply(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "application/json; charset=utf-8")
}

// ---------------------------------------------------------------------------------------
// Generated playlists
// ---------------------------------------------------------------------------------------

/// A library of Rock songs, and the listener's hearts as a test sets them.
#[derive(Clone, Default)]
struct LibraryNavidrome {
    calls: Arc<Mutex<Vec<String>>>,
    hearts: Arc<Mutex<Hearts>>,
}

/// What getStarred2 answers.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Hearts {
    /// Nothing hearted (the answer names no `starred2`).
    #[default]
    None,
    /// Three hearted library songs of 200 seconds.
    Three,
    /// Navidrome answers with a failure.
    Failing,
}

fn library_songs(count: usize, first: usize, play_count: i32) -> String {
    (first..first + count)
        .map(|i| {
            format!(
                r#"{{"id":"lib{i}","title":"Track {i}","artist":"Artist {}","artistId":"ar{}","duration":200,"playCount":{play_count},"suffix":"flac","bitRate":900}}"#,
                i % 20,
                i % 20
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

impl Respond for LibraryNavidrome {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let path = request.url.path().trim_matches('/').to_string();
        self.calls
            .lock()
            .push(format!("{path}?{}", request.url.query().unwrap_or_default()));
        let body = match path.as_str() {
            "rest/getGenres" => ok_json(
                r#""genres":{"genre":[{"value":"Rock","songCount":40},{"value":"Polka","songCount":3}]}"#,
            ),
            "rest/getSongsByGenre" => {
                let first = if query_value(request, "offset").as_deref() == Some("0") {
                    0
                } else {
                    1000
                };
                ok_json(&format!(
                    r#""songsByGenre":{{"song":[{}]}}"#,
                    library_songs(40, first, 5)
                ))
            }
            "rest/getStarred2" if *self.hearts.lock() == Hearts::Three => ok_json(&format!(
                r#""starred2":{{"song":[{}]}}"#,
                library_songs(3, 7000, 1).replace(r#""playCount":1"#, r#""playCount":1,"starred":"2026-11-01T00:00:00Z""#)
            )),
            "rest/getStarred2" if *self.hearts.lock() == Hearts::Failing => {
                r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":0,"message":"down"}}}"#
                    .to_string()
            }
            "rest/getRandomSongs" => match query_value(request, "fromYear").as_deref() {
                Some("1990") => ok_json(&format!(
                    r#""randomSongs":{{"song":[{}]}}"#,
                    library_songs(25, 2000, 5)
                )),
                None => ok_json(&format!(
                    r#""randomSongs":{{"song":[{}]}}"#,
                    library_songs(30, 3000, 0)
                )),
                Some(_) => ok_json(r#""randomSongs":{"song":[]}"#),
            },
            _ => ok_json(""),
        };
        json_reply(body)
    }
}

struct MixFixture {
    _dir: TempDir,
    _server: MockServer,
    navidrome: LibraryNavidrome,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
}

async fn mix_fixture() -> MixFixture {
    let dir = TempDir::new().unwrap();
    let navidrome = LibraryNavidrome::default();
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(navidrome.clone())
        .mount(&server)
        .await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(server.uri()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            generated_playlists: GeneratedPlaylistSettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    MixFixture {
        _dir: dir,
        _server: server,
        navidrome,
        app: app((*state).clone()),
        state,
    }
}

const MIX_AUTH: &str = "u=alice&t=token&s=salt&v=1.16.1&c=test&f=json";

async fn rock_mix(app: &App) -> Value {
    let list: Value =
        serde_json::from_str(&get_string(app, &format!("/rest/getPlaylists.view?{MIX_AUTH}")).await).unwrap();
    list["subsonic-response"]["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "Rock Mix")
        .cloned()
        .expect("the Rock Mix is listed")
}

#[tokio::test]
async fn get_playlists_lists_the_listeners_mixes_read_only() {
    let fixture = mix_fixture().await;
    let mix = rock_mix(&fixture.app).await;
    assert!(mix["id"].as_str().unwrap().starts_with("og"));
    assert_eq!(mix["owner"], "alice");
    assert_eq!(mix["readonly"], true);
}

#[tokio::test]
async fn get_playlist_a_mix_is_its_draw() {
    let fixture = mix_fixture().await;
    let id = rock_mix(&fixture.app).await["id"].as_str().unwrap().to_string();

    let detail: Value = serde_json::from_str(
        &get_string(
            &fixture.app,
            &format!("/rest/getPlaylist.view?{MIX_AUTH}&id={id}"),
        )
        .await,
    )
    .unwrap();
    let playlist = &detail["subsonic-response"]["playlist"];
    assert_eq!(playlist["name"], "Rock Mix");
    let entries = playlist["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 40);
    assert!(
        entries
            .iter()
            .all(|e| e["id"].as_str().unwrap().starts_with("lib"))
    );
}

#[tokio::test]
async fn update_playlist_on_a_mix_is_refused() {
    let fixture = mix_fixture().await;
    let id = rock_mix(&fixture.app).await["id"].as_str().unwrap().to_string();

    let answer = get(
        &fixture.app,
        &format!("/rest/updatePlaylist.view?{MIX_AUTH}&playlistId={id}&name=Mine"),
    )
    .await
    .json();
    assert_eq!(answer["subsonic-response"]["error"]["code"], 70);
    assert!(
        !fixture
            .navidrome
            .calls
            .lock()
            .iter()
            .any(|call| call.starts_with("rest/updatePlaylist"))
    );
}

// ---------------------------------------------------------------------------------------
// Repeated parameters on updatePlaylist
// ---------------------------------------------------------------------------------------

/// One request as Navidrome saw it: its path, its query, and its form body if any.
#[derive(Clone, Default)]
struct SeenRequests(Arc<Mutex<Vec<(String, Vec<(String, String)>)>>>);

impl SeenRequests {
    fn only(&self, path: &str) -> Vec<(String, String)> {
        let seen = self.0.lock();
        let matching: Vec<_> = seen.iter().filter(|(p, _)| p == path).collect();
        assert_eq!(matching.len(), 1, "{path}: {:?}", *seen);
        matching[0].1.clone()
    }
}

impl Respond for SeenRequests {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let mut pairs: Vec<(String, String)> = request.url.query_pairs().into_owned().collect();
        let is_form = request
            .headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/x-www-form-urlencoded"));
        if is_form {
            pairs.extend(url::form_urlencoded::parse(&request.body).into_owned());
        }
        self.0.lock().push((request.url.path().to_string(), pairs));
        json_reply(ok_json(""))
    }
}

fn all(pairs: &[(String, String)], key: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .collect()
}

async fn repeats_fixture() -> (MockServer, SeenRequests, App) {
    let seen = SeenRequests::default();
    let server = MockServer::builder().start().await;
    Mock::given(any()).respond_with(seen.clone()).mount(&server).await;
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    });
    (server, seen, app((*state).clone()))
}

const A: &str = "3vXkQ9mTz2LbW8rYcN1pDf";
const B: &str = "7HqRs4uVw0XyZaBcDeFgHi";
const C: &str = "1JkLmNoPqRsTuVwXyZ0a2b";
const REPEATS_AUTH: &str = "u=alice&t=good&s=salt&v=1.16.1&c=test&f=json";

#[tokio::test]
async fn update_playlist_get_adds_every_song() {
    let (_server, seen, app) = repeats_fixture().await;
    let response = get(
        &app,
        &format!(
            "/rest/updatePlaylist?{REPEATS_AUTH}&playlistId=pl1&songIdToAdd={A}&songIdToAdd={B}&songIdToAdd={C}\
             &songIndexToRemove=0&songIndexToRemove=4"
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let pairs = seen.only("/rest/updatePlaylist");
    assert_eq!(all(&pairs, "songIdToAdd"), [A, B, C]);
    assert_eq!(all(&pairs, "songIndexToRemove"), ["0", "4"]);
    assert_eq!(all(&pairs, "playlistId"), ["pl1"]);
}

#[tokio::test]
async fn update_playlist_form_post_adds_every_song() {
    let (_server, seen, app) = repeats_fixture().await;
    let form = format!("playlistId=pl1&songIdToAdd={A}&songIdToAdd={B}&songIdToAdd={C}");
    let response = send(
        &app,
        Method::POST,
        &format!("/rest/updatePlaylist.view?{REPEATS_AUTH}"),
        &[("Content-Type", "application/x-www-form-urlencoded")],
        Body::from(form),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let pairs = seen.only("/rest/updatePlaylist");
    assert_eq!(all(&pairs, "songIdToAdd"), [A, B, C]);
    assert_eq!(all(&pairs, "playlistId"), ["pl1"]);
}

/// The relay target keeps the client's own spelling of the endpoint, less `.view`.
#[tokio::test]
async fn a_playlist_mutation_is_relayed_under_the_clients_spelling() {
    let (_server, seen, app) = repeats_fixture().await;
    get(&app, &format!("/REST/CreatePlaylist.view?{REPEATS_AUTH}&name=x")).await;
    seen.only("/rest/CreatePlaylist");
}

// ---------------------------------------------------------------------------------------
// Song lengths: what a client actually receives, search3 and a station's getPlaylist, through the
// real metadata service, with Navidrome owning none of the songs.
// ---------------------------------------------------------------------------------------

/// Navidrome with an empty library, Last.fm's track.search and track.getInfo (under `/2.0/`),
/// Deezer (under `/deezer`) and the shim (under `/shim`), from the fixture's tables.
#[derive(Clone, Default)]
struct LengthUpstream {
    deezer: Arc<Mutex<HashMap<String, i32>>>,
    last_fm: Arc<Mutex<HashMap<String, i32>>>,
    video: Arc<Mutex<HashMap<String, i32>>>,
    /// Videos the shim's full search (the one a play makes) finds; its quick lookup does not.
    played_video: Arc<Mutex<HashMap<String, i32>>>,
    /// Last.fm's artist.getInfo by the name asked: (the name Last.fm answers for, the summary).
    artist_bio: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Deezer's artists by name (their catalog id), and the artists related to each id.
    deezer_artists: Arc<Mutex<HashMap<String, i64>>>,
    deezer_related: Arc<Mutex<HashMap<i64, Vec<(i64, String)>>>>,
    search_tracks: Arc<Mutex<Vec<(String, String)>>>,
    /// What `/shim/facts` answers, by video id (a JSON object's text).
    facts: Arc<Mutex<HashMap<String, String>>>,
    /// Videos whose `/shim/facts` is held unanswered (ten minutes).
    held_facts: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Every shim path asked, with its query.
    shim_asked: Arc<Mutex<Vec<String>>>,
    /// Navidrome's native `api/song` rows, by id.
    native_songs: Arc<Mutex<HashMap<String, Value>>>,
    /// Navidrome's library songs search3 finds: each one whose title the query names.
    library_songs: Arc<Mutex<Vec<Value>>>,
    /// YouTube Music's song rows (the shim's songs search, a pick's first lookup), by
    /// "artist title": the artists, the title and the row's length.
    music_songs: Arc<Mutex<HashMap<String, (Vec<String>, String, i32)>>>,
}

/// The features header every shim answer carries.
const SHIM_FEATURES: &str = "features=seconds,loudness,urgent; shim=test; ytdlp=test; boot=b1";

fn find_ignore_case(map: &HashMap<String, i32>, key: &str) -> Option<(String, i32)> {
    map.iter()
        .find(|(k, _)| k.to_lowercase() == key.to_lowercase())
        .map(|(k, v)| (k.clone(), *v))
}

impl Respond for LengthUpstream {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let path = request.url.path().to_string();
        if path.starts_with("/rest/") {
            let fields = if path.contains("search3") {
                let query = query_value(request, "query").unwrap_or_default().to_lowercase();
                let found: Vec<Value> = self
                    .library_songs
                    .lock()
                    .iter()
                    .filter(|song| {
                        song["title"]
                            .as_str()
                            .is_some_and(|title| query.contains(&title.to_lowercase()))
                    })
                    .cloned()
                    .collect();
                format!(
                    r#""searchResult3":{{"song":{},"album":[],"artist":[]}}"#,
                    Value::Array(found)
                )
            } else {
                String::new()
            };
            return json_reply(ok_json(&fields));
        }
        // Navidrome's native playlists: none of its own.
        if path == "/api/playlist" {
            return json_reply("[]".into());
        }
        if path.starts_with("/2.0") {
            match query_value(request, "method").as_deref() {
                Some("track.search") => {
                    let tracks: Vec<Value> = self
                        .search_tracks
                        .lock()
                        .iter()
                        .map(|(artist, title)| json!({"name": title, "artist": artist}))
                        .collect();
                    return json_reply(json!({"results": {"trackmatches": {"track": tracks}}}).to_string());
                }
                Some("artist.gettoptracks") => return json_reply(r#"{"toptracks":{"track":[]}}"#.into()),
                Some("artist.getInfo") => {
                    let artist = query_value(request, "artist").unwrap_or_default();
                    if let Some((name, summary)) = self.artist_bio.lock().get(&artist) {
                        return json_reply(
                            json!({"artist": {"name": name, "bio": {"summary": summary, "content": summary}}})
                                .to_string(),
                        );
                    }
                    return json_reply(
                        r#"{"error":6,"message":"The artist you supplied could not be found"}"#.into(),
                    );
                }
                Some("track.getInfo") => {
                    let artist = query_value(request, "artist").unwrap_or_default();
                    let track = query_value(request, "track").unwrap_or_default();
                    if let Some(seconds) = self.last_fm.lock().get(&format!("{artist}|{track}")) {
                        return json_reply(format!(
                            r#"{{"track":{{"name":"{track}","duration":"{}","artist":{{"name":"{artist}"}}}}}}"#,
                            seconds * 1000
                        ));
                    }
                    return json_reply(r#"{"error":6,"message":"Track not found"}"#.into());
                }
                _ => return json_reply(r#"{"error":6,"message":"Track not found"}"#.into()),
            }
        }
        let q = query_value(request, "q").unwrap_or_default();
        if path == "/deezer/search/artist" {
            let found: Vec<Value> = self
                .deezer_artists
                .lock()
                .iter()
                .filter(|(name, _)| name.to_lowercase() == q.to_lowercase())
                .map(|(name, id)| json!({"id": id, "name": name, "nb_fan": 1000, "nb_album": 4}))
                .collect();
            return json_reply(json!({ "data": found }).to_string());
        }
        if let Some(id) = path
            .strip_prefix("/deezer/artist/")
            .and_then(|rest| rest.strip_suffix("/related"))
            .and_then(|id| id.parse::<i64>().ok())
        {
            let related: Vec<Value> = self
                .deezer_related
                .lock()
                .get(&id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|(id, name)| json!({"id": id, "name": name, "nb_fan": 10, "nb_album": 2}))
                .collect();
            return json_reply(json!({ "data": related }).to_string());
        }
        if let Some(path) = path.strip_prefix("/deezer") {
            return match find_ignore_case(&self.deezer.lock(), &q) {
                Some((key, duration)) if path == "/search" => {
                    let split = key.rfind(' ').unwrap();
                    json_reply(
                        json!({"data": [{"title": &key[split + 1..], "duration": duration, "artist": {"name": &key[..split]}}]})
                            .to_string(),
                    )
                }
                _ => json_reply(r#"{"data":[]}"#.into()),
            };
        }
        if path == "/api/song" {
            let rows: Vec<Value> = request
                .url
                .query_pairs()
                .filter(|(key, _)| key == "id")
                .filter_map(|(_, id)| self.native_songs.lock().get(id.as_ref()).cloned())
                .collect();
            return json_reply(Value::Array(rows).to_string());
        }
        if let Some(endpoint) = path.strip_prefix("/shim/") {
            self.shim_asked.lock().push(format!(
                "{}?{}",
                endpoint,
                request.url.query().unwrap_or_default()
            ));
            return self
                .shim(request, &path, &q)
                .insert_header("X-Octo-Shim-Features", SHIM_FEATURES);
        }
        ResponseTemplate::new(404)
    }
}

impl LengthUpstream {
    fn shim(&self, request: &wiremock::Request, path: &str, q: &str) -> ResponseTemplate {
        if path == "/shim/health" {
            return json_reply(
                r#"{"ok":true,"features":["seconds","loudness","urgent"],"shim_version":"test","ytdlp_version":"test","boot":"b1"}"#
                    .into(),
            );
        }
        if path == "/shim/ytm/search"
            && let Some((artists, title, seconds)) = self.music_songs.lock().get(q).cloned()
        {
            let row = json!({
                "videoId": format!("ytm-{}", q.replace(' ', "-")),
                "title": title,
                "artists": artists,
                "durationSeconds": seconds,
                "videoType": "MUSIC_VIDEO_TYPE_ATV",
            });
            return json_reply(json!({ "tracks": [row] }).to_string());
        }
        if path == "/shim/ytm/search" {
            // YouTube Music answered, with no row of the song: the pick goes on to the search.
            return json_reply(json!({ "tracks": [] }).to_string());
        }
        if path == "/shim/meta"
            && let Some(length) = self.video.lock().get(q)
        {
            return json_reply(format!(
                r#"{{"video_id":"vid-{q}","duration":{length},"seconds":{length},"seconds_from":"listed","seconds_itag":null,"loudness":"none"}}"#
            ));
        }
        if path == "/shim/search"
            && let Some(length) = self.played_video.lock().get(q)
        {
            return json_reply(format!(
                r#"{{"video_id":"vid-{q}","duration":{length},"itag":"140","ext":"m4a","size":7441000,"seconds":{length},"seconds_from":"stream","seconds_itag":"140","loudness":"none"}}"#
            ));
        }
        if path == "/shim/facts"
            && let Some(id) = query_value(request, "id")
            && self.held_facts.lock().contains(&id)
        {
            return json_reply("{}".into()).set_delay(std::time::Duration::from_secs(600));
        }
        if path == "/shim/facts"
            && let Some(id) = query_value(request, "id")
            && let Some(facts) = self.facts.lock().get(&id)
        {
            return json_reply(facts.clone());
        }
        if path == "/shim/stream" {
            return ResponseTemplate::new(200).set_body_raw(vec![0u8; 64], "audio/mp4");
        }
        ResponseTemplate::new(404)
    }
}

struct LengthFixture {
    server: MockServer,
    upstream: LengthUpstream,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
}

async fn length_fixture() -> LengthFixture {
    length_fixture_with(|_| {}).await
}

/// [`length_fixture`] with `change` applied to its settings, the shim's features already known.
async fn length_fixture_with(change: impl FnOnce(&mut AppSettings)) -> LengthFixture {
    let upstream = LengthUpstream::default();
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(upstream.clone())
        .mount(&server)
        .await;
    let mut settings = AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            auto_detect_download_path: false,
            ..Default::default()
        },
        last_fm: LastFmSettings {
            api_key: "key".into(),
            enable_radio: true,
            enable_personalized_stations: true,
            expose_radio_as_playlists: true,
            ..Default::default()
        },
        ..Default::default()
    };
    change(&mut settings);
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            last_fm_base_url: Some(format!("{}/2.0/", server.uri())),
            deezer_base_url: Some(format!("{}/deezer", server.uri())),
            raw_settings: vec![("YouTube:ShimUrl".into(), format!("{}/shim", server.uri()))],
            ..Default::default()
        },
    );
    // One `/health` read: the shim's features are known before any length is asked.
    let _ = state.you_tube_resolver.busy().await;
    LengthFixture {
        server,
        upstream,
        app: app((*state).clone()),
        state,
    }
}

/// Each row's length by "artist|title"; None where the row carries no `duration` at all.
fn lengths(songs: &Value) -> HashMap<String, Option<i64>> {
    songs
        .as_array()
        .unwrap()
        .iter()
        .map(|song| {
            (
                format!(
                    "{}|{}",
                    song["artist"].as_str().unwrap(),
                    song["title"].as_str().unwrap()
                ),
                song.get("duration").map(|d| d.as_i64().unwrap()),
            )
        })
        .collect()
}

async fn search3_lengths(fixture: &LengthFixture) -> HashMap<String, Option<i64>> {
    let body = get(
        &fixture.app,
        "/rest/search3?query=genesis&songCount=50&albumCount=0&artistCount=0&u=alice&t=token&s=salt&f=json",
    )
    .await
    .json();
    lengths(&body["subsonic-response"]["searchResult3"]["song"])
}

async fn station_entries(fixture: &LengthFixture) -> Value {
    let body = get(
        &fixture.app,
        &format!(
            "/rest/getPlaylist?id={}&u=alice&t=token&s=salt&f=json",
            station_id("alice", "your-mix")
        ),
    )
    .await
    .json();
    body["subsonic-response"]["playlist"]["entry"].clone()
}

async fn playlist_lengths(fixture: &LengthFixture) -> HashMap<String, Option<i64>> {
    lengths(&station_entries(fixture).await)
}

#[tokio::test]
async fn search3_rows_without_a_metadata_length_carry_one_in_the_next_response() {
    let fixture = length_fixture().await;
    // Nine ordinary rows with Deezer lengths, so the ones under test sit past the rows
    // whose YouTube length the search resolves itself.
    for i in 1..=9 {
        fixture
            .upstream
            .deezer
            .lock()
            .insert(format!("Filler Song{i}"), 200 + i);
        fixture
            .upstream
            .search_tracks
            .lock()
            .push(("Filler".into(), format!("Song{i}")));
    }
    for (artist, title) in [
        ("Daft Punk", "Emotion"),
        ("Kavinsky", "Prelude"),
        ("Nobody", "Nothing"),
        ("Justice", "Genesis"),
    ] {
        fixture
            .upstream
            .search_tracks
            .lock()
            .push((artist.into(), title.into()));
    }
    fixture
        .upstream
        .video
        .lock()
        .insert("Daft Punk Emotion".into(), 417);
    fixture
        .upstream
        .last_fm
        .lock()
        .insert("Kavinsky|Prelude".into(), 95);
    fixture
        .upstream
        .video
        .lock()
        .insert("Nobody Nothing".into(), 3600);
    fixture
        .upstream
        .deezer
        .lock()
        .insert("Justice Genesis".into(), 234);

    let first = search3_lengths(&fixture).await;
    assert_eq!(first["Filler|Song1"], Some(201));
    assert_eq!(first["Daft Punk|Emotion"], None);
    // A first-page row the search's one track search missed is finished after the answer,
    // and only then handed to the length lookup.
    fixture.state.music_metadata.last_rows_finish().await;
    fixture.state.music_metadata.last_length_warm().await;

    let next = search3_lengths(&fixture).await;
    assert_eq!(next["Filler|Song1"], Some(201));
    // A quick lookup's video length is no catalog length and the song has no pin: it shows the
    // length of what plays once a pick is made.
    assert_eq!(next["Daft Punk|Emotion"], None);
    assert_eq!(next["Kavinsky|Prelude"], Some(95));
    assert_eq!(next["Justice|Genesis"], Some(234));
    assert_eq!(next["Nobody|Nothing"], None); // still unknown: nothing plausible
}

#[tokio::test]
async fn get_playlist_station_rows_without_a_length_carry_one_in_the_next_response() {
    let fixture = length_fixture().await;
    fixture
        .upstream
        .deezer
        .lock()
        .insert("Justice Genesis".into(), 234);
    fixture
        .upstream
        .last_fm
        .lock()
        .insert("Kavinsky|Prelude".into(), 95);
    fixture
        .upstream
        .video
        .lock()
        .insert("Daft Punk Emotion".into(), 417);
    // A length the station's source gave is Last.fm's catalog length of the track; the track's
    // own `duration` is only its id's input and is never shown.
    let track = |artist: &str, title: &str, catalog: Option<i32>| LastFmRadioTrack {
        artist: artist.into(),
        title: title.into(),
        duration: catalog,
        catalog_seconds: catalog,
        catalog_from: catalog.map(|_| octo_core::soulseek::catalog_length::CatalogSource::LastFm),
        ..Default::default()
    };
    fixture.state.last_fm_radio_state.replace_stations(
        "alice",
        &[LastFmRadioStation {
            id: station_id("alice", "your-mix"),
            key: "your-mix".into(),
            name: "Your Radio".into(),
            owner: "alice".into(),
            kind: LastFmRadioStationKind::YourMix,
            personalized: true,
            created_utc: Utc::now() - TimeDelta::hours(1),
            changed_utc: Utc::now() - TimeDelta::hours(1),
            valid_until_utc: Utc::now() + TimeDelta::days(1),
            tracks: vec![
                track("Justice", "Genesis", None),
                track("Kavinsky", "Prelude", None),
                track("Daft Punk", "Emotion", None),
                track("Mr. Oizo", "Positif", Some(207)),
                track("Nobody", "Nothing", None),
            ],
            ..Default::default()
        }],
    );

    let first = playlist_lengths(&fixture).await;
    assert_eq!(first["Mr. Oizo|Positif"], Some(207));
    assert_eq!(first["Justice|Genesis"], None);
    fixture.state.music_metadata.last_length_warm().await;

    let next = playlist_lengths(&fixture).await;
    assert_eq!(next["Justice|Genesis"], Some(234));
    assert_eq!(next["Kavinsky|Prelude"], Some(95));
    assert_eq!(next["Daft Punk|Emotion"], None);
    assert_eq!(next["Mr. Oizo|Positif"], Some(207));
    assert_eq!(next["Nobody|Nothing"], None);
}

#[tokio::test]
async fn get_song_an_outside_song_carries_its_remembered_length_or_none() {
    let fixture = length_fixture().await;
    fixture
        .upstream
        .deezer
        .lock()
        .insert("Justice Genesis".into(), 234);
    let track = |artist: &str, title: &str| LastFmRadioTrack {
        artist: artist.into(),
        title: title.into(),
        ..Default::default()
    };
    fixture.state.last_fm_radio_state.replace_stations(
        "alice",
        &[LastFmRadioStation {
            id: station_id("alice", "your-mix"),
            key: "your-mix".into(),
            name: "Your Radio".into(),
            owner: "alice".into(),
            kind: LastFmRadioStationKind::YourMix,
            personalized: true,
            created_utc: Utc::now() - TimeDelta::hours(1),
            changed_utc: Utc::now() - TimeDelta::hours(1),
            valid_until_utc: Utc::now() + TimeDelta::days(1),
            tracks: vec![track("Justice", "Genesis"), track("Nobody", "Nothing")],
            ..Default::default()
        }],
    );
    let body = get(
        &fixture.app,
        &format!(
            "/rest/getPlaylist?id={}&u=alice&t=token&s=salt&f=json",
            station_id("alice", "your-mix")
        ),
    )
    .await
    .json();
    fixture.state.music_metadata.last_length_warm().await;
    let ids: HashMap<String, String> = body["subsonic-response"]["playlist"]["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|song| {
            (
                song["title"].as_str().unwrap().to_string(),
                song["id"].as_str().unwrap().to_string(),
            )
        })
        .collect();

    let song = |id: &str| {
        let url = format!("/rest/getSong?id={id}&u=alice&t=token&s=salt&f=json");
        let app = &fixture.app;
        async move { get(app, &url).await.json()["subsonic-response"]["song"].clone() }
    };
    let known = song(&ids["Genesis"]).await;
    assert_eq!(known["duration"], 234);
    let unknown = song(&ids["Nothing"]).await;
    assert_eq!(unknown["title"], "Nothing");
    assert!(unknown.get("duration").is_none(), "{unknown}");
}

// ---------------------------------------------------------------------------------------
// ping, getRandomSongs, the info endpoints, getSimilarSongs and the radio stream
// ---------------------------------------------------------------------------------------

fn unconfigured() -> octo_gate_ticket::Guarded<App> {
    AppState::for_tests(AppSettings::default()).map(app)
}

#[tokio::test]
async fn ping_without_a_navidrome_url_explains_how_to_set_one_up() {
    let app = unconfigured();
    let xml = send(
        &app,
        Method::GET,
        "/rest/ping.view?u=a&p=b",
        &[("Host", "octo.lan:4040"), ("X-Forwarded-Proto", "https")],
        Body::empty(),
    )
    .await;
    assert_eq!(xml.status, StatusCode::OK);
    assert_eq!(xml.header("content-type"), Some("application/xml"));
    assert!(
        xml.body.contains(
            "message=\"Octo isn't configured yet. Open https://octo.lan:4040/admin and set your Navidrome URL \
             (SUBSONIC_URL), then point this client at Octo instead of Navidrome.\""
        ),
        "{}",
        xml.body
    );
    let json = send(
        &app,
        Method::GET,
        "/rest/ping?f=json",
        &[("Host", "h")],
        Body::empty(),
    )
    .await;
    assert_eq!(
        json.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    assert!(
        json.body
            .contains(r#"Octo isn\u0027t configured yet. Open http://h/admin"#),
        "{}",
        json.body
    );
}

#[tokio::test]
async fn ping_that_cannot_reach_navidrome_says_where_it_looked() {
    let app = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some("http://127.0.0.1:1".into()),
            ..Default::default()
        },
        ..Default::default()
    })
    .map(app);
    let body = get(&app, "/rest/ping?f=json").await.json();
    assert_eq!(body["subsonic-response"]["error"]["code"], 0);
    assert_eq!(
        body["subsonic-response"]["error"]["message"],
        "Octo can't reach Navidrome at http://127.0.0.1:1. Check the URL is correct and reachable from the Octo \
         container (use a LAN IP or service name, not localhost)."
    );
}

/// getRandomSongs lets a relay failure escape: the global handler's JSON, whatever `f` says.
#[tokio::test]
async fn random_songs_relay_failures_reach_the_global_handler() {
    let reply = get(&unconfigured(), "/rest/getRandomSongs?f=xml").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        reply
            .body
            .starts_with(r#"{"subsonic-response":{"status":"failed""#),
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn random_songs_are_navidromes_body_as_text() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<subsonic-response status=\"ok\"/>", "text/xml; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let app = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    })
    .map(app);
    let reply = get(&app, "/rest/getRandomSongs.view?size=2").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("text/xml; charset=utf-8"));
    assert_eq!(reply.body, "<subsonic-response status=\"ok\"/>");
}

#[tokio::test]
async fn info_for_outside_ids_carries_the_catalog_picture_in_both_formats() {
    let metadata = TestMetadata::default();
    let state = AppState::for_tests_with(
        AppSettings::default(),
        TestServices {
            metadata: Some(Arc::new(metadata)),
            ..Default::default()
        },
    );
    let app = app((*state).clone());
    // The fake knows no album: the URLs are empty, and the elements are still written.
    let xml = get(&app, "/rest/getAlbumInfo.view?id=ext-deezer-album-1")
        .await
        .body;
    assert_eq!(
        xml,
        "<subsonic-response status=\"ok\" version=\"1.16.1\" xmlns=\"http://subsonic.org/restapi\">\n  \
         <albumInfo>\n    <notes></notes>\n    <smallImageUrl></smallImageUrl>\n    <mediumImageUrl></mediumImageUrl>\n    \
         <largeImageUrl></largeImageUrl>\n  </albumInfo>\n</subsonic-response>"
    );
    let json = get(&app, "/rest/getArtistInfo?id=ext-deezer-artist-1&f=json")
        .await
        .body;
    assert_eq!(
        json,
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artistInfo":{"biography":"","smallImageUrl":"","mediumImageUrl":"","largeImageUrl":""}}}"#
    );
    // A local id with Navidrome out of reach: the empty ok.
    let local = get(&app, "/rest/getArtistInfo2?id=ar-1&f=json").await.body;
    assert_eq!(
        local,
        r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#
    );
    let _ = Album::default();
}

/// Navidrome as the radio-off relay meets it: its own envelope in the asked format on one
/// slash, its web app on a doubled one.
fn navidrome_similar(request: &wiremock::Request) -> ResponseTemplate {
    let path = request.url.path();
    if path.starts_with("//") {
        return ResponseTemplate::new(200).set_body_raw("<!DOCTYPE html>", "text/html");
    }
    let key = if path.to_ascii_lowercase().contains("getsimilarsongs2") {
        "similarSongs2"
    } else {
        "similarSongs"
    };
    let json = request
        .url
        .query_pairs()
        .any(|(name, value)| name == "f" && value == "json");
    if json {
        json_reply(ok_json(&format!(r#""{key}":{{"song":[{{"id":"nd-1"}}]}}"#)))
    } else {
        ResponseTemplate::new(200).set_body_raw(
            format!(
                "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\"><{key}><song id=\"nd-1\"></song></{key}></subsonic-response>"
            ),
            "application/xml",
        )
    }
}

#[tokio::test]
async fn similar_songs_need_an_id_and_relay_their_own_endpoint_with_radio_off() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(navidrome_similar)
        .mount(&server)
        .await;
    // Radio is on by default, and since 2026.10.05 it answers without a Last.fm key (ListenBrainz
    // and Sounds alike need none), so this test turns it off.
    let app = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        last_fm: octo_core::settings::LastFmSettings {
            enable_radio: false,
            ..Default::default()
        },
        ..Default::default()
    })
    .map(app);
    let missing = get(&app, "/rest/getSimilarSongs2?f=json").await.json();
    assert_eq!(missing["subsonic-response"]["error"]["code"], 10);
    assert_eq!(
        missing["subsonic-response"]["error"]["message"],
        "Missing id parameter"
    );

    // v1 in JSON: Navidrome's own similarSongs, not its web app.
    let v1_json = get(&app, "/rest/getSimilarSongs?id=x&f=json").await;
    assert_eq!(v1_json.status, StatusCode::OK);
    assert!(
        v1_json
            .header("content-type")
            .unwrap_or("")
            .starts_with("application/json"),
        "{:?}",
        v1_json.header("content-type")
    );
    assert_eq!(
        v1_json.json()["subsonic-response"]["similarSongs"]["song"][0]["id"],
        "nd-1"
    );
    // v1 in XML.
    let v1_xml = get(&app, "/rest/getSimilarSongs.view?id=x").await.body;
    assert!(v1_xml.contains("<similarSongs>"), "{v1_xml}");
    assert!(!v1_xml.contains("<!DOCTYPE"), "{v1_xml}");
    // v2, spelled as a client may spell it.
    let v2 = get(&app, "/rest/GetSimilarSongs2.view?id=x&f=json").await.json();
    assert_eq!(v2["subsonic-response"]["similarSongs2"]["song"][0]["id"], "nd-1");

    let asked: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    // One slash after the server's address, the endpoint as the client spelled it.
    assert_eq!(
        asked,
        [
            "/rest/getSimilarSongs",
            "/rest/getSimilarSongs.view",
            "/rest/GetSimilarSongs2.view"
        ]
    );

    // An outside song: Navidrome never saw it, so Octo answers the empty radio itself, with an
    // additive notice explaining that radio is turned off on this server.
    let outside = get(&app, "/rest/getSimilarSongs2?id=ext-deezer-song-1&f=json")
        .await
        .json();
    assert_eq!(outside["subsonic-response"]["status"], "ok");
    assert_eq!(
        outside["subsonic-response"]["octoRadioNotice"],
        "Radio is turned off on this server."
    );
    let outside_xml = get(&app, "/rest/getSimilarSongs?id=ext-deezer-song-1").await.body;
    assert!(outside_xml.contains("<similarSongs"), "{outside_xml}");
    assert!(
        outside_xml.contains("octoRadioNotice=\"Radio is turned off on this server.\""),
        "{outside_xml}"
    );
    assert!(!outside_xml.contains("similarSongs2"), "{outside_xml}");
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn radio_stream_tokens_of_another_length_are_relayed_and_unknown_ones_are_404() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("relayed"))
        .mount(&server)
        .await;
    let app = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    })
    .map(app);
    let token = "0".repeat(48);
    for method in [Method::GET, Method::HEAD] {
        let reply = send(
            &app,
            method.clone(),
            &format!("/radio/stream/{token}"),
            &[],
            Body::empty(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(reply.body, "", "{method}");
        assert_eq!(reply.header("content-length"), Some("0"), "{method}");
    }
    let short = get(&app, "/Radio/Stream/tooshort").await;
    assert_eq!(short.body, "relayed");
    let asked = server.received_requests().await.unwrap();
    assert_eq!(asked[0].url.path(), "/Radio/Stream/tooshort");
}

/// One outside song from a station, by title: its id.
async fn station_song_ids(fixture: &LengthFixture, songs: &[(&str, &str)]) -> HashMap<String, String> {
    let track = |artist: &str, title: &str| LastFmRadioTrack {
        artist: artist.into(),
        title: title.into(),
        ..Default::default()
    };
    fixture.state.last_fm_radio_state.replace_stations(
        "alice",
        &[LastFmRadioStation {
            id: station_id("alice", "your-mix"),
            key: "your-mix".into(),
            name: "Your Radio".into(),
            owner: "alice".into(),
            kind: LastFmRadioStationKind::YourMix,
            personalized: true,
            created_utc: Utc::now() - TimeDelta::hours(1),
            changed_utc: Utc::now() - TimeDelta::hours(1),
            valid_until_utc: Utc::now() + TimeDelta::days(1),
            tracks: songs.iter().map(|(artist, title)| track(artist, title)).collect(),
            ..Default::default()
        }],
    );
    let entries = station_entries(fixture).await;
    fixture.state.music_metadata.last_length_warm().await;
    entries
        .as_array()
        .unwrap()
        .iter()
        .map(|song| {
            (
                song["title"].as_str().unwrap().to_string(),
                song["id"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

async fn song_by_id(fixture: &LengthFixture, id: &str) -> Value {
    let url = format!("/rest/getSong?id={id}&u=alice&t=token&s=salt&f=json");
    get(&fixture.app, &url).await.json()["subsonic-response"]["song"].clone()
}

#[tokio::test]
async fn get_song_an_outside_song_with_no_known_length_takes_its_videos_length() {
    let fixture = length_fixture().await;
    let ids = station_song_ids(&fixture, &[("Nobody", "Nothing")]).await;
    // Only YouTube Music's song row knows it: getSong settles the next play's pick, and the
    // length it answers with is that video's.
    fixture.upstream.music_songs.lock().insert(
        "Nobody Nothing".into(),
        (vec!["Nobody".into()], "Nothing".into(), 211),
    );

    let song = song_by_id(&fixture, &ids["Nothing"]).await;

    assert_eq!(song["duration"], 211, "{song}");
    assert_eq!(song["artists"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn get_song_learns_one_recordings_guests_and_the_station_serves_them_on_return() {
    let fixture = length_fixture_with(|s| s.subsonic.wait_for_search_durations = false).await;
    let ids = station_song_ids(&fixture, &[("JID", "Just In Time"), ("Justice", "Genesis")]).await;
    let id = &ids["Just In Time"];
    let registry = &fixture.state.external_id_registry;
    registry.lookup(id).unwrap().lock().isrc = Some("USUM72214830".into());
    let other = registry.lookup(&ids["Genesis"]).unwrap();
    other.lock().isrc = Some("FR0000000001".into());
    let detail = json!({
        "id": 1993227437, "isrc": "USUM72214830",
        "contributors": [
            {"name": "JID", "role": "Main"},
            {"name": "Kenny Mason", "role": "Main"},
            {"name": "Lil Wayne", "role": "Featured"}
        ]
    });
    Mock::given(wiremock::matchers::path("/deezer/track/isrc:USUM72214830"))
        .respond_with(json_reply(detail.to_string()))
        .with_priority(1)
        .mount(&fixture.server)
        .await;

    let first = station_entries(&fixture).await;
    for song_id in ids.values() {
        fixture.state.music_metadata.wait_for_credits(song_id).await;
    }
    assert_eq!(first.as_array().unwrap().len(), 2);
    let requests = fixture.server.received_requests().await.unwrap();
    let track = |r: &wiremock::Request| r.url.path().starts_with("/deezer/track/");
    assert!(!requests.iter().any(track));

    let _ = song_by_id(&fixture, id).await;
    fixture.state.music_metadata.wait_for_credits(id).await;
    let song = song_by_id(&fixture, id).await;
    assert_eq!(song["id"], id.as_str());
    assert_eq!(song["artist"], "JID");
    let artists = song["artists"].as_array().unwrap();
    let names = artists.iter().map(|a| a["name"].as_str().unwrap());
    assert_eq!(names.collect::<Vec<_>>(), ["JID", "Kenny Mason", "Lil Wayne"]);
    for artist in artists {
        let artist_id = artist["id"].as_str().unwrap();
        let route = registry.lookup(artist_id).unwrap().snapshot();
        assert_eq!(route.kind, RoutingKind::Artist);
        assert_eq!(route.artist.as_deref(), artist["name"].as_str());
    }

    let again = station_entries(&fixture).await;
    let rows = again.as_array().unwrap();
    let entry = rows.iter().find(|row| row["id"] == id.as_str()).unwrap();
    assert_eq!(entry["artists"], song["artists"]);
    for song_id in ids.values() {
        fixture.state.music_metadata.wait_for_credits(song_id).await;
    }
    let requests = fixture.server.received_requests().await.unwrap();
    assert_eq!(requests.iter().filter(|r| track(r)).count(), 1);
}

async fn song_with_delayed_credits(fixture: &LengthFixture) -> String {
    use octo_core::metadata::deezer_metadata_service::DeezerRecording;

    let id = pinned_station_song(fixture, "Teardrop").await;
    let routing = fixture.state.external_id_registry.lookup(&id).unwrap();
    routing.lock().deezer_recording = DeezerRecording::new(Some(19), None);
    let detail = json!({
        "id": 19,
        "contributors": [{"name": "Massive Attack"}, {"name": "Elizabeth Fraser"}]
    });
    let delay = std::time::Duration::from_millis(50);
    Mock::given(wiremock::matchers::path("/deezer/track/19"))
        .respond_with(json_reply(detail.to_string()).set_delay(delay))
        .with_priority(1)
        .expect(1)
        .mount(&fixture.server)
        .await;
    id
}

#[tokio::test]
async fn get_song_joins_the_plays_credit_lookup_even_when_the_length_is_known() {
    let fixture = length_fixture().await;
    let id = song_with_delayed_credits(&fixture).await;
    fixture.state.music_metadata.warm_artist_credits(&id);
    let song = song_by_id(&fixture, &id).await;
    assert_eq!(song["duration"], 465);
    assert_eq!(song["artists"][1]["name"], "Elizabeth Fraser");
}

#[tokio::test]
async fn get_song_leaves_the_credit_lookup_running_when_its_wait_is_off_or_runs_out() {
    for wait in [false, true] {
        let fixture = length_fixture_with(|s| {
            s.subsonic.wait_for_search_durations = wait;
            s.subsonic.search_duration_wait_ms = 25;
        })
        .await;
        let id = song_with_delayed_credits(&fixture).await;
        let metadata = &fixture.state.music_metadata;
        let slots = metadata.hold_credit_slots();
        let first = song_by_id(&fixture, &id).await;
        assert_eq!(first["artists"].as_array().unwrap().len(), 1);
        drop(slots);
        metadata.wait_for_credits(&id).await;
        let facts = fixture.state.external_id_registry.row_facts_raw(&id).unwrap();
        assert_eq!(facts.credited_artists, ["Massive Attack", "Elizabeth Fraser"]);
        let again = song_by_id(&fixture, &id).await;
        assert_eq!(again["artists"][1]["name"], "Elizabeth Fraser");
    }
}

#[tokio::test]
async fn a_play_without_get_song_learns_the_recordings_guests() {
    let fixture = length_fixture().await;
    let id = song_with_delayed_credits(&fixture).await;
    let registry = &fixture.state.external_id_registry;
    let url = format!("/rest/stream?id={id}&u=alice&t=token&s=salt");
    let stream = get(&fixture.app, &url).await;
    assert_eq!(stream.status, StatusCode::OK);
    fixture.state.music_metadata.wait_for_credits(&id).await;
    let facts = registry.row_facts_raw(&id).unwrap();
    assert_eq!(facts.credited_artists, ["Massive Attack", "Elizabeth Fraser"]);
}

#[tokio::test]
async fn get_song_serves_the_matched_rows_artists_from_the_one_pick() {
    let fixture = length_fixture().await;
    let artist = "Phonk Lord, Missigno";
    let ids = station_song_ids(&fixture, &[(artist, "Genesis")]).await;
    fixture.upstream.music_songs.lock().insert(
        format!("{artist} Genesis"),
        (
            vec!["Phonk Lord".into(), "Missigno".into()],
            "Genesis".into(),
            211,
        ),
    );
    let before = fixture.upstream.shim_asked.lock().len();
    let song = song_by_id(&fixture, &ids["Genesis"]).await;
    assert_eq!(song["id"], ids["Genesis"]);
    assert_eq!(song["artist"], artist);
    assert_eq!(song["displayArtist"], artist);
    assert_eq!(song["displayAlbumArtist"], artist);
    assert_eq!(song["albumArtists"][0]["id"], song["artistId"]);
    let artists = song["artists"].as_array().expect("artists");
    assert_eq!(artists.len(), 2);
    assert_eq!(artists[0]["name"], "Phonk Lord");
    assert_eq!(artists[1]["name"], "Missigno");
    assert_ne!(artists[0]["id"], artists[1]["id"]);
    for entry in artists {
        let id = entry["id"].as_str().unwrap();
        let route = fixture
            .state
            .external_id_registry
            .lookup(id)
            .expect("artist")
            .snapshot();
        assert_eq!(route.kind, RoutingKind::Artist);
        assert_eq!(route.artist.as_deref(), entry["name"].as_str());
    }
    let asked = fixture.upstream.shim_asked.lock();
    let lookups = asked[before..].iter().filter(|q| q.starts_with("ytm/search?"));
    assert_eq!(lookups.count(), 1, "{asked:?}");
}

#[tokio::test]
async fn a_repeat_search_reads_the_credits_learned_after_the_first_answer() {
    let fixture = length_fixture().await;
    fixture
        .upstream
        .search_tracks
        .lock()
        .push(("Justice".into(), "Genesis".into()));
    let url =
        "/rest/search3?query=genesis&songCount=50&albumCount=0&artistCount=0&u=alice&t=token&s=salt&f=json";
    let first = get(&fixture.app, url).await.json();
    let row = &first["subsonic-response"]["searchResult3"]["song"][0];
    let id = row["id"].as_str().expect("outside song");
    assert_eq!(row["artists"].as_array().unwrap().len(), 1);
    let hit = crate::services::you_tube::YouTubeHit {
        video_id: "release".into(),
        song_row: true,
        artists: vec!["Justice".into(), "Guest".into()],
        ..Default::default()
    };
    assert!(fixture.state.external_id_registry.remember_hit_from(id, &hit));

    let again = get(&fixture.app, url).await.json();
    let repeated = &again["subsonic-response"]["searchResult3"]["song"][0];
    assert_eq!(repeated["id"], id);
    assert_eq!(repeated["artists"][1]["name"], "Guest");
    for field in [
        "artist",
        "artistId",
        "displayArtist",
        "albumArtists",
        "displayAlbumArtist",
    ] {
        assert_eq!(repeated[field], row[field]);
    }
}

#[tokio::test]
async fn get_song_learns_the_length_through_the_plays_pick_and_the_play_streams_that_video() {
    let fixture = length_fixture().await;
    let ids = station_song_ids(&fixture, &[("Nobody", "Nothing")]).await;
    fixture
        .upstream
        .played_video
        .lock()
        .insert("Nobody Nothing".into(), 199);

    let before = song_by_id(&fixture, &ids["Nothing"]).await;
    assert_eq!(before["duration"], 199, "{before}");
    assert_eq!(before["artists"].as_array().unwrap().len(), 1);

    let stream = get(
        &fixture.app,
        &format!("/rest/stream?id={}&u=alice&t=token&s=salt", ids["Nothing"]),
    )
    .await;
    assert_eq!(stream.status, StatusCode::OK);
    let asked = fixture.upstream.shim_asked.lock().clone();
    assert!(
        asked
            .iter()
            .any(|ask| ask.starts_with("stream?") && ask.contains("vid-Nobody")),
        "the play streams the video getSong named: {asked:?}"
    );
    assert!(
        asked.iter().filter(|ask| ask.starts_with("search?")).count() <= 2,
        "{asked:?}"
    );

    let after = song_by_id(&fixture, &ids["Nothing"]).await;
    assert_eq!(after["duration"], 199, "{after}");
}

/// The station song `title`'s id, with what its next play serves set: the catalog's 526 and the
/// pinned video's own 465.
async fn pinned_station_song(fixture: &LengthFixture, title: &str) -> String {
    let ids = station_song_ids(fixture, &[("Massive Attack", title)]).await;
    let id = ids[title].clone();
    let registry = &fixture.state.external_id_registry;
    {
        let routing = registry.lookup(&id).expect("registered");
        let mut r = routing.lock();
        r.catalog_seconds = Some(526);
        r.catalog_seconds_from = Some(octo_core::soulseek::catalog_length::CatalogSource::Deezer);
    }
    assert!(registry.remember_hit(
        &id,
        "WM8bTdBs-cw",
        &octo_core::soulseek::StreamFacts {
            seconds: Some(465),
            seconds_from: Some(octo_core::soulseek::stream_facts::SecondsFrom::Stream),
            seconds_itag: Some("140".into()),
            itag: Some("140".into()),
            ext: Some("m4a".into()),
            size: Some(7_441_000),
            ..Default::default()
        },
    ));
    id
}

#[tokio::test]
async fn every_row_of_an_outside_song_carries_the_length_of_what_plays() {
    let fixture = length_fixture().await;
    let id = pinned_station_song(&fixture, "Teardrop").await;

    let song = song_by_id(&fixture, &id).await;
    assert_eq!(song["duration"], 465, "{song}");
    assert_eq!(song["size"], 7_441_000);
    let xml = get(
        &fixture.app,
        &format!("/rest/getSong?id={id}&u=alice&t=token&s=salt"),
    )
    .await;
    assert!(xml.body.contains("duration=\"465\""), "{}", xml.body);

    let lists = get(
        &fixture.app,
        &format!(
            "/rest/getPlaylist?id={}&u=alice&t=token&s=salt&f=json",
            station_id("alice", "your-mix")
        ),
    )
    .await
    .json();
    let playlist = &lists["subsonic-response"]["playlist"];
    assert_eq!(playlist["entry"][0]["duration"], 465);
    assert_eq!(playlist["duration"], 465);

    // The library's own row is Navidrome's, untouched.
    let library = get(
        &fixture.app,
        "/rest/getSong?id=lib1&u=alice&t=token&s=salt&f=json",
    )
    .await;
    assert_eq!(library.body, ok_json(""));
}

#[tokio::test]
async fn a_refusal_after_the_length_was_learned_shows_the_catalogs() {
    let fixture = length_fixture().await;
    let id = pinned_station_song(&fixture, "Teardrop").await;
    assert_eq!(song_by_id(&fixture, &id).await["duration"], 465);
    assert!(
        fixture
            .state
            .external_id_registry
            .refuse_video(&id, "WM8bTdBs-cw")
    );
    // Nothing is waited for: the shim knows nothing more.
    let song = song_by_id(&fixture, &id).await;
    assert_eq!(song["duration"], 526, "{song}");
    assert!(song.get("size").is_none(), "{song}");
    assert_eq!(song["suffix"], "m4a");
    assert_eq!(song["replayGain"], serde_json::json!({}));
}

#[tokio::test]
async fn get_song_with_a_pin_and_no_length_asks_the_shim_within_the_wait() {
    let fixture = length_fixture().await;
    let ids = station_song_ids(&fixture, &[("Massive Attack", "Angel")]).await;
    let id = ids["Angel"].clone();
    fixture
        .state
        .external_id_registry
        .set_you_tube_id(&id, "angel-video");
    fixture.upstream.facts.lock().insert(
        "angel-video".into(),
        r#"{"itag":"140","ext":"m4a","size":6000000,"seconds":379,"seconds_from":"stream","seconds_itag":"140","loudness":"none"}"#.into(),
    );

    let song = song_by_id(&fixture, &id).await;

    assert_eq!(song["duration"], 379, "{song}");
    let facts_asked = fixture
        .upstream
        .shim_asked
        .lock()
        .iter()
        .filter(|ask| ask.starts_with("facts?") && ask.contains("angel-video"))
        .count();
    assert_eq!(facts_asked, 1);
}

#[tokio::test]
async fn with_wait_for_exact_lengths_off_get_song_asks_nothing_and_waits_for_nothing() {
    let fixture = length_fixture_with(|s| s.subsonic.wait_for_search_durations = false).await;
    let ids = station_song_ids(&fixture, &[("Massive Attack", "Angel")]).await;
    let id = ids["Angel"].clone();
    fixture
        .state
        .external_id_registry
        .set_you_tube_id(&id, "angel-video");
    fixture.upstream.facts.lock().insert(
        "angel-video".into(),
        r#"{"itag":"140","ext":"m4a","size":6000000,"seconds":379,"seconds_from":"stream","seconds_itag":"140","loudness":"none"}"#.into(),
    );
    let asked_before = fixture.upstream.shim_asked.lock().len();

    let song = song_by_id(&fixture, &id).await;

    assert!(
        song.get("duration").is_none() || song["duration"] != 379,
        "{song}"
    );
    let asked: Vec<String> = fixture.upstream.shim_asked.lock()[asked_before..].to_vec();
    assert!(
        !asked
            .iter()
            .any(|ask| ask.starts_with("facts?") && !ask.contains("bg=")),
        "getSong itself asked nothing: {asked:?}"
    );
}

/// The settle on a paused clock, with the shim's facts held unanswered: a wait of 0 neither asks
/// at once nor lets the clock move; the setting's wait lets it move by exactly that wait, and no
/// more. The fixture is built on the real clock (its `/health` read), then the clock is paused.
#[tokio::test]
async fn settle_waits_the_setting_and_no_more_on_a_paused_clock() {
    let fixture = length_fixture().await;
    let registry = &fixture.state.external_id_registry;
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Massive Attack".into()),
        title: Some("Angel".into()),
        ..Default::default()
    });
    registry.set_you_tube_id(&id, "held-video");
    fixture.upstream.held_facts.lock().insert("held-video".into());
    tokio::time::pause();

    let before = tokio::time::Instant::now();
    fixture
        .state
        .stream_size_warmer
        .settle_now(&id, std::time::Duration::ZERO)
        .await;
    assert_eq!(
        tokio::time::Instant::now(),
        before,
        "a wait of 0 waits for nothing"
    );
    assert!(
        !fixture
            .upstream
            .shim_asked
            .lock()
            .iter()
            .any(|ask| ask.starts_with("facts?")),
        "and asks nothing at once"
    );

    let wait = std::time::Duration::from_secs(1);
    let before = tokio::time::Instant::now();
    fixture.state.stream_size_warmer.settle_now(&id, wait).await;
    // Tokio's timers tick in whole milliseconds and round a deadline up to the next tick, so the
    // paused clock stops at the wait or within that one tick after it.
    let waited = tokio::time::Instant::now() - before;
    assert!(
        waited >= wait && waited <= wait + std::time::Duration::from_millis(1),
        "the setting's wait, and no more: {waited:?}"
    );
}

#[tokio::test]
async fn the_native_song_detail_carries_what_plays() {
    let fixture = length_fixture().await;
    let id = pinned_station_song(&fixture, "Teardrop").await;

    let body = get(&fixture.app, &format!("/api/song/{id}")).await.json();

    assert_eq!(body["duration"], 465, "{body}");
    assert_eq!(body["size"], 7_441_000);
    assert_eq!(body["suffix"], "m4a");
    assert_eq!(body["bitRate"], 128);
}

#[tokio::test]
async fn a_mixes_listing_counts_its_drawn_songs_and_their_length() {
    let fixture = mix_fixture().await;
    let mix = rock_mix(&fixture.app).await;
    // Forty library songs of 200 seconds, drawn when the mixes were listed: never 210 a song.
    assert_eq!(mix["songCount"], 40, "{mix}");
    assert_eq!(mix["duration"], 40 * 200, "{mix}");
    let id = mix["id"].as_str().unwrap().to_string();
    let detail: Value = serde_json::from_str(
        &get_string(
            &fixture.app,
            &format!("/rest/getPlaylist.view?{MIX_AUTH}&id={id}"),
        )
        .await,
    )
    .unwrap();
    let playlist = &detail["subsonic-response"]["playlist"];
    assert_eq!(playlist["duration"], mix["duration"]);
    assert_eq!(
        playlist["changed"], mix["changed"],
        "the same list says the same time"
    );
    assert!(
        playlist.get("public").is_none(),
        "Navidrome leaves a false public out of JSON"
    );
}

/// The listener's Liked Songs row from getPlaylists.
async fn liked_row(fixture: &MixFixture) -> Value {
    let id = fixture.state.generated_playlists.liked_id("alice");
    let list: Value =
        serde_json::from_str(&get_string(&fixture.app, &format!("/rest/getPlaylists.view?{MIX_AUTH}")).await)
            .unwrap();
    list["subsonic-response"]["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id.as_str())
        .cloned()
        .expect("Liked Songs is listed")
}

/// Liked Songs' count and length come from one read of the hearted songs; when Navidrome stops
/// answering, the last read that worked stands, never a count beside a 0.
#[tokio::test]
async fn liked_songs_counts_and_lengths_come_from_one_read_and_the_last_good_one_stands() {
    let fixture = mix_fixture().await;
    *fixture.navidrome.hearts.lock() = Hearts::Three;
    let row = liked_row(&fixture).await;
    assert_eq!(
        (row["songCount"].clone(), row["duration"].clone()),
        (json!(3), json!(3 * 200)),
        "{row}"
    );

    *fixture.navidrome.hearts.lock() = Hearts::Failing;
    fixture.state.generated_playlists.forget_marks("alice");
    let row = liked_row(&fixture).await;
    assert_eq!(
        (row["songCount"].clone(), row["duration"].clone()),
        (json!(3), json!(3 * 200)),
        "{row}"
    );
}

/// The mix names getPlaylists lists for alice.
async fn listed_names(app: &App) -> Vec<String> {
    let list: Value =
        serde_json::from_str(&get_string(app, &format!("/rest/getPlaylists.view?{MIX_AUTH}")).await).unwrap();
    list["subsonic-response"]["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["name"].as_str().map(str::to_string))
        .collect()
}

/// A listing reads the kept draws and never waits for a draw: with the Rock Mix's draw forgotten
/// and every draw held at the service's gate, the next listing answers at once without the Rock
/// Mix (its draw is started behind the answer) and with the 1990s Mix's sums as before.
#[tokio::test]
async fn a_listing_reads_the_kept_draws_and_never_waits_for_one() {
    let fixture = mix_fixture().await;
    let rock = rock_mix(&fixture.app).await;
    assert!(
        listed_names(&fixture.app)
            .await
            .contains(&"1990s Mix".to_string())
    );
    let mixes = fixture.state.generated_playlists.clone();
    mixes.forget_draw("alice", rock["id"].as_str().expect("an id"));
    let gate = mixes.hold_draws();
    let names = tokio::time::timeout(std::time::Duration::from_secs(5), listed_names(&fixture.app))
        .await
        .expect("the listing never waits for a draw");
    assert!(!names.contains(&"Rock Mix".to_string()), "{names:?}");
    assert!(names.contains(&"1990s Mix".to_string()), "{names:?}");
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.until_running(1))
        .await
        .expect("the Rock Mix's draw was started behind the answer");
    gate.open();
}

/// No row getPlaylists lists shows a count beside a length of 0: every Octo list's count and
/// length come from the same rows (mixes, Made for you, Liked Songs, charts, stations).
#[tokio::test]
async fn no_listed_row_has_a_count_beside_no_length() {
    let fixture = mix_fixture().await;
    *fixture.navidrome.hearts.lock() = Hearts::Three;
    let list: Value =
        serde_json::from_str(&get_string(&fixture.app, &format!("/rest/getPlaylists.view?{MIX_AUTH}")).await)
            .unwrap();
    let rows = list["subsonic-response"]["playlists"]["playlist"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(rows.len() >= 3, "the mixes and Liked Songs are listed: {rows:?}");
    for row in &rows {
        let count = row["songCount"].as_i64().unwrap_or(0);
        let length = row["duration"].as_i64().unwrap_or(0);
        assert!(
            count == 0 || length > 0,
            "{} has {count} songs and a length of {length}",
            row["name"]
        );
    }
}

#[tokio::test]
async fn a_lists_changed_moves_when_a_song_learns_a_gain_and_never_on_a_repeat() {
    let fixture = length_fixture().await;
    let id = pinned_station_song(&fixture, "Teardrop").await;
    let station = |fixture: &LengthFixture| {
        let url = format!(
            "/rest/getPlaylist?id={}&u=alice&t=token&s=salt&f=json",
            station_id("alice", "your-mix")
        );
        let app = fixture.app.clone();
        async move { get(&app, &url).await.json()["subsonic-response"]["playlist"]["changed"].clone() }
    };
    // The station's own `changed_utc` is an hour back (`station_song_ids` pins it there) and the
    // seeding's stamp two hours back, so the gain's stamp, now, is later than both by an hour.
    fixture
        .state
        .external_id_registry
        .lookup(&id)
        .expect("registered")
        .lock()
        .facts_changed_at = Some(Utc::now() - TimeDelta::hours(2));
    let first = station(&fixture).await;
    assert_eq!(station(&fixture).await, first, "a repeat moves nothing");
    // A gain measured ahead lands on the pin.
    assert!(fixture.state.external_id_registry.remember_stream(
        &id,
        "WM8bTdBs-cw",
        &octo_core::soulseek::StreamFacts {
            track_gain: Some(-6.5),
            track_peak: Some(0.98),
            ..Default::default()
        },
    ));
    let moved = station(&fixture).await;
    assert!(moved.as_str() > first.as_str(), "{first} then {moved}");
}

#[tokio::test]
async fn a_station_of_library_songs_lists_them_as_navidromes_native_rows() {
    let fixture = length_fixture().await;
    fixture.upstream.native_songs.lock().insert(
        "lib1".into(),
        serde_json::json!({ "id": "lib1", "title": "Mine", "duration": 200.5, "libraryId": 1, "bpm": 120 }),
    );
    // The station's track is found in the library, as the station resolves it.
    fixture.upstream.library_songs.lock().push(serde_json::json!({
        "id": "lib1", "title": "Mine", "artist": "Me", "album": "Mine", "duration": 200
    }));
    let track = LastFmRadioTrack {
        artist: "Me".into(),
        title: "Mine".into(),
        is_local: true,
        resolved_id: Some("lib1".into()),
        duration: Some(200),
        ..Default::default()
    };
    fixture.state.last_fm_radio_state.replace_stations(
        "alice",
        &[LastFmRadioStation {
            id: station_id("alice", "your-mix"),
            key: "your-mix".into(),
            name: "Your Radio".into(),
            owner: "alice".into(),
            kind: LastFmRadioStationKind::YourMix,
            personalized: true,
            created_utc: Utc::now() - TimeDelta::hours(1),
            changed_utc: Utc::now() - TimeDelta::hours(1),
            valid_until_utc: Utc::now() + TimeDelta::days(1),
            tracks: vec![track],
            ..Default::default()
        }],
    );
    let rows = get(
        &fixture.app,
        &format!("/api/playlist/{}/tracks?u=alice", station_id("alice", "your-mix")),
    )
    .await
    .json();
    let row = rows
        .as_array()
        .and_then(|rows| rows.first())
        .cloned()
        .unwrap_or_default();
    assert_eq!(row["bpm"], 120, "Navidrome's own row: {rows}");
}

/// An outside artist, as search registers one: its id.
fn outside_artist(fixture: &LengthFixture, name: &str) -> String {
    fixture.state.external_id_registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some(name.into()),
        ..Default::default()
    })
}

fn justice_upstream(fixture: &LengthFixture, answered_as: &str) {
    fixture.upstream.artist_bio.lock().insert(
        "Justice".into(),
        (answered_as.into(), "French electronic duo.".into()),
    );
    fixture
        .upstream
        .deezer_artists
        .lock()
        .insert("Justice".into(), 27);
    fixture
        .upstream
        .deezer_related
        .lock()
        .insert(27, vec![(1, "Daft Punk".into()), (2, "Kavinsky".into())]);
}

#[tokio::test]
async fn get_artist_info2_an_outside_artist_has_last_fms_biography_and_related_artists() {
    let fixture = length_fixture().await;
    justice_upstream(&fixture, "Justice");
    let id = outside_artist(&fixture, "Justice");

    let body = get(
        &fixture.app,
        &format!("/rest/getArtistInfo2?id={id}&u=alice&t=token&s=salt&f=json"),
    )
    .await
    .json();

    let info = &body["subsonic-response"]["artistInfo2"];
    assert_eq!(info["biography"], "French electronic duo.", "{body}");
    let similar = info["similarArtist"].as_array().expect("related artists");
    let names: Vec<&str> = similar.iter().map(|a| a["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Daft Punk", "Kavinsky"]);
    assert_eq!(similar[0]["isExternal"], true);
    // Each opens that artist's own outside page.
    let daft_punk = similar[0]["id"].as_str().unwrap();
    let routing = fixture
        .state
        .external_id_registry
        .lookup(daft_punk)
        .expect("registered")
        .snapshot();
    assert_eq!(routing.artist.as_deref(), Some("Daft Punk"));
    assert_eq!(routing.external_artist_id.as_deref(), Some("1"));

    let xml = get(
        &fixture.app,
        &format!("/rest/getArtistInfo2?id={id}&count=1&u=alice&t=token&s=salt"),
    )
    .await
    .body;
    assert_eq!(xml.matches("<similarArtist ").count(), 1, "{xml}");
    assert!(xml.contains("name=\"Daft Punk\""), "{xml}");
}

#[tokio::test]
async fn get_artist_info2_a_biography_last_fm_gives_for_another_name_is_left_out() {
    let fixture = length_fixture().await;
    justice_upstream(&fixture, "Justice Crew");
    let id = outside_artist(&fixture, "Justice");

    let body = get(
        &fixture.app,
        &format!("/rest/getArtistInfo2?id={id}&u=alice&t=token&s=salt&f=json"),
    )
    .await
    .json();

    let info = &body["subsonic-response"]["artistInfo2"];
    assert_eq!(info["biography"], "", "{body}");
    assert_eq!(info["similarArtist"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn get_artist_info_v1_answers_artist_info_for_an_outside_artist_in_both_formats() {
    let fixture = length_fixture().await;
    justice_upstream(&fixture, "Justice");
    let id = outside_artist(&fixture, "Justice");

    let body = get(
        &fixture.app,
        &format!("/rest/getArtistInfo?id={id}&u=alice&t=token&s=salt&f=json"),
    )
    .await
    .json();
    let response = &body["subsonic-response"];
    assert!(response.get("artistInfo2").is_none(), "{body}");
    let info = &response["artistInfo"];
    assert_eq!(info["biography"], "French electronic duo.", "{body}");
    let names: Vec<&str> = info["similarArtist"]
        .as_array()
        .expect("related artists")
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Daft Punk", "Kavinsky"]);

    let xml = get(
        &fixture.app,
        &format!("/rest/getArtistInfo.view?id={id}&u=alice&t=token&s=salt"),
    )
    .await
    .body;
    assert!(xml.contains("<artistInfo>"), "{xml}");
    assert!(!xml.contains("artistInfo2"), "{xml}");
    assert!(
        xml.contains("<biography>French electronic duo.</biography>"),
        "{xml}"
    );
    assert_eq!(xml.matches("<similarArtist ").count(), 2, "{xml}");
}

/// Navidrome's artist info, each version under its own element, in the asked format.
fn navidrome_artist_info(request: &wiremock::Request) -> ResponseTemplate {
    let key = if request.url.path().ends_with("getArtistInfo2") {
        "artistInfo2"
    } else {
        "artistInfo"
    };
    let json = request
        .url
        .query_pairs()
        .any(|(name, value)| name == "f" && value == "json");
    if json {
        json_reply(ok_json(&format!(r#""{key}":{{"biography":"From Navidrome"}}"#)))
    } else {
        ResponseTemplate::new(200).set_body_raw(
            format!(
                "<subsonic-response xmlns=\"http://subsonic.org/restapi\" status=\"ok\" version=\"1.16.1\"><{key}><biography>From Navidrome</biography></{key}></subsonic-response>"
            ),
            "application/xml",
        )
    }
}

#[tokio::test]
async fn get_artist_info_asks_navidrome_for_the_version_the_client_called() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(navidrome_artist_info)
        .mount(&server)
        .await;
    let app = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    })
    .map(app);

    let v1_json = get(&app, "/rest/getArtistInfo?id=ar-1&f=json").await.json();
    assert_eq!(
        v1_json["subsonic-response"]["artistInfo"]["biography"],
        "From Navidrome"
    );
    assert!(v1_json["subsonic-response"].get("artistInfo2").is_none());
    let v1_xml = get(&app, "/rest/getArtistInfo.view?id=ar-1").await.body;
    assert!(
        v1_xml.contains("<artistInfo><biography>From Navidrome"),
        "{v1_xml}"
    );
    let v2_json = get(&app, "/rest/getArtistInfo2?id=ar-1&f=json").await.json();
    assert_eq!(
        v2_json["subsonic-response"]["artistInfo2"]["biography"],
        "From Navidrome"
    );

    let asked: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.url.path().to_string())
        .collect();
    assert_eq!(
        asked,
        [
            "/rest/getArtistInfo",
            "/rest/getArtistInfo",
            "/rest/getArtistInfo2"
        ]
    );
}

#[tokio::test]
async fn get_artist_info_v1_with_navidrome_out_of_reach_is_the_empty_artist_info() {
    // No Navidrome address at all: the relay fails at once.
    let _guarded_state = AppState::for_tests(AppSettings::default());
    let app = app((*_guarded_state).clone());
    let xml = get(&app, "/rest/getArtistInfo.view?id=ar-1").await.body;
    assert!(xml.contains("artistInfo"), "{xml}");
    assert!(!xml.contains("artistInfo2"), "{xml}");
}
