//! Outside music Off through the app (T7): a list loses its outside rows with Family off and on
//! and with no caller, a lookup of an outside id is not found, radio, stations, artist and album
//! pages ask nothing found online, Made for you serves and counts its library songs, a member's
//! saved links stay hidden and kept, playlist edits count over the rows a caller saw, and the
//! answer rule runs last on every endpoint any rule names.

use std::time::Duration;

use axum::http::Method;
use bytes::Bytes;
use chrono::Utc;
use octo_core::family::abilities::{Abilities, Preset};
use octo_core::models::domain::Album;
use octo_core::models::radio::{LastFmRadioStation, LastFmRadioTrack};
use octo_core::settings::{
    AppSettings, FamilySettings, OutsideMusic, ServerMode, ServerSettings, SubsonicSettings,
};
use octo_subsonic::subsonic_request_parser::Parameters;
use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

use super::held::{ServedRow, visible_rows};
use super::test_app::{
    NAVIDROME_OK, app, auth, get, navidrome_json, query_of, received_paths, send, settings,
};
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::middleware::outside_off::{ALSO_FILTERED, OUTSIDE_OFF_RULE};
use crate::services::family::list_rules;
use crate::services::family::rules::{AnswerContext, AnswerRules};
use crate::services::family::{FamilyCaller, SavedSong};
use crate::services::library::for_you_lists::tests::ForYouUpstream;
use crate::services::library_server::routing_for_external_track;
use crate::services::metadata::{AlbumFillIns, FillIn};
use crate::services::outside_music::OUTSIDE_OFF;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::user_data::ExternalTrackRecord;

const FOUND: &str = "ext-deezer-song-77";

const RANDOM_JSON: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","randomSongs":{"song":[{"id":"nd-1","title":"Library"},{"id":"ext-deezer-song-77","title":"Found"}]}}}"#;

const RANDOM_XML: &str = r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"><randomSongs><song id="nd-1" title="Library"/><song id="ext-deezer-song-77" title="Found"/></randomSongs></subsonic-response>"#;

const ARTIST_JSON: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artist":{"id":"ar-1","name":"Massive Attack","albumCount":1,"album":[{"id":"al-1","name":"Mezzanine","artist":"Massive Attack","artistId":"ar-1","songCount":1}]}}}"#;

const ALBUM_JSON: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","album":{"id":"al-1","name":"Mezzanine","artist":"Massive Attack","artistId":"ar-1","songCount":1,"song":[{"id":"nd-1","title":"Teardrop","album":"Mezzanine","artist":"Massive Attack","track":1,"duration":330}]}}}"#;

/// Navidrome for these tests: a shuffle with one planted outside row in JSON or XML, one library
/// artist and album, and ok for anything else, whoever asks.
struct OffNavidrome;

impl Respond for OffNavidrome {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let path = request.url.path().trim_end_matches(".view").to_string();
        if path.ends_with("/rest/getRandomSongs") {
            return if query_of(request).get("f").map(String::as_str) == Some("json") {
                navidrome_json(RANDOM_JSON)
            } else {
                ResponseTemplate::new(200).set_body_raw(RANDOM_XML.as_bytes().to_vec(), "application/xml")
            };
        }
        if path.ends_with("/rest/getArtist") {
            return navidrome_json(ARTIST_JSON);
        }
        if path.ends_with("/rest/getAlbum") {
            return navidrome_json(ALBUM_JSON);
        }
        navidrome_json(NAVIDROME_OK)
    }
}

struct Off {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    navidrome: MockServer,
    deezer: MockServer,
    _dir: tempfile::TempDir,
}

impl Off {
    async fn new(family_on: bool) -> Off {
        let navidrome = MockServer::start().await;
        Mock::given(any())
            .respond_with(OffNavidrome)
            .mount(&navidrome)
            .await;
        let deezer = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(br#"{"data":[],"total":0}"#.to_vec(), "application/json"),
            )
            .mount(&deezer)
            .await;
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut settings = settings(&navidrome.uri());
        settings.family.enabled = family_on;
        settings.family.members_path = dir.path().join("members").to_string_lossy().into_owned();
        settings.subsonic.outside_music = OutsideMusic::Off;
        let state = AppState::for_tests_with(
            settings,
            TestServices {
                deezer_base_url: Some(deezer.uri()),
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.family_store.set_owner("winters");
        Off {
            app: app(&state),
            state,
            navidrome,
            deezer,
            _dir: dir,
        }
    }

    fn mode(&self, mode: OutsideMusic) {
        set_mode(&self.state, mode);
    }

    async fn deezer_asked(&self) -> usize {
        self.deezer.received_requests().await.unwrap_or_default().len()
    }
}

fn set_mode(state: &AppState, mode: OutsideMusic) {
    let mut settings = (*state.settings.current()).clone();
    settings.subsonic.outside_music = mode;
    state.settings.set(settings);
}

fn alice() -> String {
    auth("alice", "good", "test")
}

fn song_ids(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Every answer rule for `endpoint`, in order, over a JSON `body`, for `caller`.
fn run_rules(state: &AppState, caller: &FamilyCaller, endpoint: &str, body: &str) -> Value {
    let mut parameters = Parameters::new();
    parameters.insert("f".into(), "json".into());
    let context = AnswerContext {
        state,
        caller,
        endpoint,
        path: "/rest/x",
        parameters: &parameters,
        content_type: Some("application/json"),
    };
    let mut body = Bytes::from(body.to_string());
    for rule in state.family_answer_rules.for_endpoint(endpoint) {
        body = rule(&context, body);
    }
    serde_json::from_slice(&body).expect("JSON")
}

#[tokio::test]
async fn a_planted_outside_row_leaves_a_list_with_family_off_and_on() {
    for family_on in [false, true] {
        let off = Off::new(family_on).await;
        let json = get(&off.app, &format!("/rest/getRandomSongs.view?{}&f=json", alice())).await;
        assert_eq!(
            song_ids(&json.envelope()["randomSongs"]["song"]),
            ["nd-1"],
            "family on: {family_on}: {}",
            json.text()
        );
        let xml = get(&off.app, &format!("/rest/getRandomSongs.view?{}", alice()))
            .await
            .text();
        assert!(
            xml.contains(r#"id="nd-1""#) && !xml.contains(FOUND),
            "family on: {family_on}: {xml}"
        );
        off.mode(OutsideMusic::StreamOnly);
        let shown = get(&off.app, &format!("/rest/getRandomSongs.view?{}&f=json", alice())).await;
        assert_eq!(
            song_ids(&shown.envelope()["randomSongs"]["song"]),
            ["nd-1", FOUND],
            "family on: {family_on}: the row is Navidrome's, only Off takes it out"
        );
    }
}

#[tokio::test]
async fn an_answer_with_no_caller_loses_its_outside_rows_too() {
    let off = Off::new(true).await;
    let reply = get(&off.app, "/rest/getRandomSongs.view?v=1.16.1&c=test&f=json").await;
    assert_eq!(
        song_ids(&reply.envelope()["randomSongs"]["song"]),
        ["nd-1"],
        "{}",
        reply.text()
    );
}

#[tokio::test]
async fn a_lookup_of_an_outside_id_is_not_found_with_family_off_and_on() {
    let calls = [
        ("stream", FOUND),
        ("download", FOUND),
        ("getCoverArt", "al-ext-deezer-album-5"),
        ("getLyricsBySongId", FOUND),
        ("getSong", FOUND),
        ("getAlbum", "ext-deezer-album-5"),
        ("getAlbum", "pl-deezer-1234"),
        ("getArtist", "ext-deezer-artist-9"),
        ("getArtistInfo", "ext-deezer-artist-9"),
        ("getArtistInfo2", "ext-deezer-artist-9"),
        ("getAlbumInfo", "ext-deezer-album-5"),
        ("getAlbumInfo2", "ext-deezer-album-5"),
        ("getStationSongs", FOUND),
        ("getSimilarSongs", FOUND),
        ("getSimilarSongs2", FOUND),
    ];
    for family_on in [false, true] {
        let off = Off::new(family_on).await;
        for (endpoint, id) in calls {
            let reply = get(
                &off.app,
                &format!("/rest/{endpoint}.view?{}&f=json&id={id}", alice()),
            )
            .await;
            let envelope = reply.envelope();
            assert_eq!(
                envelope["error"]["code"],
                70,
                "{endpoint} {id}, family on: {family_on}: {}",
                reply.text()
            );
            assert_eq!(envelope["error"]["message"], OUTSIDE_OFF, "{endpoint} {id}");
        }
        for path in received_paths(&off.navidrome).await {
            let path = path.trim_end_matches(".view");
            assert!(
                calls
                    .iter()
                    .all(|(endpoint, _)| !path.ends_with(&format!("/rest/{endpoint}"))),
                "Navidrome was asked {path}"
            );
        }
        assert_eq!(off.deezer_asked().await, 0, "family on: {family_on}");
        off.mode(OutsideMusic::StreamOnly);
        let shown = get(
            &off.app,
            &format!("/rest/getSong.view?{}&f=json&id={FOUND}", alice()),
        )
        .await;
        assert_ne!(
            shown.envelope()["error"]["message"],
            OUTSIDE_OFF,
            "{}",
            shown.text()
        );
    }
}

#[tokio::test]
async fn a_transcode_call_for_an_outside_media_id_is_not_found_with_family_off_and_on() {
    let calls = [
        ("getTranscodeStream", "&transcodeParams=octo1-mp3-128"),
        ("getTranscodeDecision", ""),
    ];
    for family_on in [false, true] {
        let off = Off::new(family_on).await;
        for (endpoint, extra) in calls {
            let reply = get(
                &off.app,
                &format!("/rest/{endpoint}.view?{}&f=json&mediaId={FOUND}{extra}", alice()),
            )
            .await;
            let envelope = reply.envelope();
            assert_eq!(
                envelope["error"]["code"],
                70,
                "{endpoint}, family on: {family_on}: {}",
                reply.text()
            );
            assert_eq!(envelope["error"]["message"], OUTSIDE_OFF, "{endpoint}");
        }
        for (endpoint, _) in calls {
            let mut parameters = Parameters::new();
            parameters.insert("mediaId".into(), FOUND.into());
            parameters.insert("f".into(), "json".into());
            assert!(
                crate::middleware::outside_off::refusal(&off.state, endpoint, &parameters).is_some(),
                "{endpoint} is refused at the gate under Off"
            );
            set_mode(&off.state, OutsideMusic::StreamOnly);
            assert!(
                crate::middleware::outside_off::refusal(&off.state, endpoint, &parameters).is_none(),
                "{endpoint} passes the gate under Stream only"
            );
            set_mode(&off.state, OutsideMusic::Off);
        }
        assert_eq!(off.deezer_asked().await, 0, "family on: {family_on}");
    }
}

#[tokio::test]
async fn an_unreadable_body_under_off_with_family_off_is_refused_not_relayed() {
    let off = Off::new(false).await;
    let calls = [("stream", "id"), ("getTranscodeDecision", "mediaId")];
    for (endpoint, name) in calls {
        let reply = send(
            &off.app,
            Method::POST,
            &format!("/rest/{endpoint}.view?{}&f=json&{name}={FOUND}", alice()),
            &[("content-type", "application/json")],
            "{",
        )
        .await;
        let envelope = reply.envelope();
        assert_eq!(envelope["error"]["code"], 70, "{endpoint}: {}", reply.text());
        assert_eq!(envelope["error"]["message"], OUTSIDE_OFF, "{endpoint}");
    }
    for path in received_paths(&off.navidrome).await {
        let path = path.trim_end_matches(".view");
        assert!(
            calls
                .iter()
                .all(|(endpoint, _)| !path.ends_with(&format!("/rest/{endpoint}"))),
            "Navidrome was asked {path}"
        );
    }
}

#[tokio::test]
async fn outside_only_radio_is_empty_with_the_off_words_and_any_radio_is_library_only() {
    let off = Off::new(false).await;
    let reply = get(
        &off.app,
        &format!(
            "/rest/getSimilarSongs2.view?{}&f=json&id=nd-1&octoOutsideOnly=true",
            alice()
        ),
    )
    .await;
    let envelope = reply.envelope();
    assert_eq!(envelope["status"], "ok", "{}", reply.text());
    assert_eq!(envelope["octoRadioNotice"], OUTSIDE_OFF, "{}", reply.text());
    assert_eq!(super::similar_songs::radio_discovery(false, Some(100)), Some(0));
    assert_eq!(super::similar_songs::radio_discovery(false, Some(40)), Some(0));
    assert_eq!(super::similar_songs::radio_discovery(false, None), Some(0));
    assert_eq!(super::similar_songs::radio_discovery(true, Some(40)), Some(40));
    assert_eq!(super::similar_songs::radio_discovery(true, None), None);
}

#[tokio::test]
async fn stations_are_gone_and_a_station_stream_resolves_nothing() {
    let off = Off::new(false).await;
    let mut settings = (*off.state.settings.current()).clone();
    settings.last_fm.enable_radio = true;
    settings.last_fm.enable_discovery_stations = true;
    settings.last_fm.expose_radio_as_playlists = true;
    settings.last_fm.expose_radio_as_streams = true;
    off.state.settings.set(settings);
    let station = LastFmRadioStation {
        id: "or-off-test".into(),
        key: "discovery".into(),
        name: "Discovery".into(),
        owner: "alice".into(),
        personalized: false,
        tracks: vec![LastFmRadioTrack {
            artist: "Massive Attack".into(),
            title: "Teardrop".into(),
            duration: Some(330),
            ..Default::default()
        }],
        valid_until_utc: Utc::now() + chrono::TimeDelta::days(1),
        ..Default::default()
    };
    off.state
        .last_fm_radio_state
        .replace_stations("alice", std::slice::from_ref(&station));
    let sessions = &off.state.last_fm_radio_stream_sessions;
    let token = sessions.issue("alice", &station.id, std::iter::empty::<(&str, &str)>(), None);
    let session = sessions.get(&token, None).expect("a session");

    assert!(super::action_helpers::visible_stations(&off.state, "alice").is_empty());
    assert!(off.state.last_fm_radio_streams.resolve(&session).is_none());

    off.mode(OutsideMusic::StreamOnly);
    assert_eq!(
        super::action_helpers::visible_stations(&off.state, "alice").len(),
        1
    );
    assert!(off.state.last_fm_radio_streams.resolve(&session).is_some());
}

#[tokio::test]
async fn a_library_artist_and_album_ask_the_catalog_nothing() {
    let off = Off::new(false).await;
    let artist = get(
        &off.app,
        &format!("/rest/getArtist.view?{}&f=json&id=ar-1", alice()),
    )
    .await;
    assert_eq!(artist.envelope()["artist"]["albumCount"], 1, "{}", artist.text());
    let album = get(
        &off.app,
        &format!("/rest/getAlbum.view?{}&f=json&id=al-1", alice()),
    )
    .await;
    assert_eq!(
        song_ids(&album.envelope()["album"]["song"]),
        ["nd-1"],
        "{}",
        album.text()
    );
    assert_eq!(off.deezer_asked().await, 0);

    off.mode(OutsideMusic::StreamOnly);
    get(
        &off.app,
        &format!("/rest/getArtist.view?{}&f=json&id=ar-1", alice()),
    )
    .await;
    get(
        &off.app,
        &format!("/rest/getAlbum.view?{}&f=json&id=al-1", alice()),
    )
    .await;
    assert!(
        off.deezer_asked().await > 0,
        "the catalog is asked while outside music shows"
    );
}

#[tokio::test]
async fn made_for_you_serves_and_counts_only_library_songs_under_off() {
    const AUTH: &str = "u=alice&t=token&s=salt&v=1.16.1&c=test";
    let upstream = ForYouUpstream::start().await;
    let state = AppState::for_tests_with(
        AppSettings {
            subsonic: SubsonicSettings {
                url: Some(upstream.navidrome_url()),
                auto_detect_download_path: false,
                ..Default::default()
            },
            ..Default::default()
        },
        TestServices {
            deezer_base_url: Some(upstream.deezer_url()),
            ..Default::default()
        },
    );
    let app = app(&state);
    let listed = |body: Value| -> Option<Value> {
        body["subsonic-response"]["playlists"]["playlist"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["octoList"] == "newReleases").cloned())
    };
    let mut row: Option<Value> = None;
    for _ in 0..100 {
        row = listed(
            get(&app, &format!("/rest/getPlaylists.view?{AUTH}&f=json"))
                .await
                .json(),
        );
        if row.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let id = row.expect("New Releases is listed")["id"]
        .as_str()
        .expect("an id")
        .to_string();
    let entries = |body: Value| -> Vec<Value> {
        body["subsonic-response"]["playlist"]["entry"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let before = entries(
        get(&app, &format!("/rest/getPlaylist.view?{AUTH}&f=json&id={id}"))
            .await
            .json(),
    );
    assert!(
        before.iter().any(|entry| entry["isExternal"] == true),
        "the stand-in New Releases holds a song found online"
    );
    let library = before.iter().filter(|entry| entry["isExternal"] != true).count();

    set_mode(&state, OutsideMusic::Off);
    let after = entries(
        get(&app, &format!("/rest/getPlaylist.view?{AUTH}&f=json&id={id}"))
            .await
            .json(),
    );
    assert!(after.iter().all(|entry| entry["isExternal"] != true));
    assert_eq!(after.len(), library);
    let counted = listed(
        get(&app, &format!("/rest/getPlaylists.view?{AUTH}&f=json"))
            .await
            .json(),
    )
    .expect("still listed");
    assert_eq!(counted["songCount"], library as u64);
}

#[test]
fn a_members_saved_link_never_shows_under_off_and_is_kept() {
    let state = AppState::for_tests(AppSettings {
        family: FamilySettings {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    state.family_saved.add(
        "alex",
        SavedSong {
            id: FOUND.into(),
            title: "Saved Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            cover_art: String::new(),
            duration: 200,
            explicit: 0,
            saved: Utc::now(),
        },
    );
    let alex = FamilyCaller::member("alex", Preset::Listener, Abilities::preset(Preset::Listener));
    let answer = |container: &str| {
        format!(
            r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1","{container}":{{"song":[{{"id":"nd-1"}}]}}}}}}"#
        )
    };
    set_mode(&state, OutsideMusic::Off);
    for (endpoint, container) in [("getStarred", "starred"), ("getStarred2", "starred2")] {
        let out = run_rules(&state, &alex, endpoint, &answer(container));
        assert_eq!(
            song_ids(&out["subsonic-response"][container]["song"]),
            ["nd-1"],
            "{endpoint}"
        );
    }
    assert!(state.family_saved.is_saved("alex", FOUND));
    set_mode(&state, OutsideMusic::StreamOnly);
    for (endpoint, container) in [("getStarred", "starred"), ("getStarred2", "starred2")] {
        let out = run_rules(&state, &alex, endpoint, &answer(container));
        assert_eq!(
            song_ids(&out["subsonic-response"][container]["song"]),
            ["nd-1", FOUND],
            "{endpoint}"
        );
    }
}

#[test]
fn every_list_octo_answers_itself_loses_its_outside_rows_under_off() {
    let state = AppState::for_tests(AppSettings::default());
    set_mode(&state, OutsideMusic::Off);
    let owner = FamilyCaller::unmanaged("winters", true);
    let body = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","list":{"song":[{"id":"nd-1"},{"id":"ext-deezer-song-77"}]}}}"#;
    for endpoint in ALSO_FILTERED.iter().chain(list_rules::ENDPOINTS.iter()) {
        let out = run_rules(&state, &owner, endpoint, body);
        assert_eq!(
            song_ids(&out["subsonic-response"]["list"]["song"]),
            ["nd-1"],
            "{endpoint}"
        );
    }
    let playlist = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","playlist":{"id":"p","songCount":3,"duration":600,"entry":[{"id":"nd-1","duration":200},{"id":"ext-deezer-song-77","duration":200},{"id":"nd-2","duration":200}]}}}"#;
    let out = run_rules(&state, &owner, "getPlaylist", playlist);
    let playlist = &out["subsonic-response"]["playlist"];
    assert_eq!(song_ids(&playlist["entry"]), ["nd-1", "nd-2"]);
    assert_eq!(playlist["songCount"], 2);
    assert_eq!(playlist["duration"], 400);
}

#[test]
fn outside_off_is_the_last_rule_on_every_endpoint_any_rule_names() {
    let rules = AnswerRules::standard();
    let endpoints = rules.endpoints();
    for required in list_rules::ENDPOINTS.iter().chain(ALSO_FILTERED.iter()) {
        assert!(
            endpoints.iter().any(|known| known.eq_ignore_ascii_case(required)),
            "{required} has no rule"
        );
    }
    for endpoint in &endpoints {
        let last = rules.for_endpoint(endpoint).last().cloned().expect("a rule");
        assert!(
            std::sync::Arc::ptr_eq(&last, &*OUTSIDE_OFF_RULE),
            "outside_off is not the last rule on {endpoint}"
        );
    }
}

#[test]
fn playlist_edits_count_over_the_rows_a_caller_saw_with_family_off_and_on() {
    for family_on in [false, true] {
        let state = AppState::for_tests(AppSettings {
            family: FamilySettings {
                enabled: family_on,
                ..Default::default()
            },
            ..Default::default()
        });
        set_mode(&state, OutsideMusic::Off);
        let row = |entry: usize, id: &str| ServedRow {
            entry,
            id: id.into(),
            song: json!({"id": id}),
        };
        let rows = vec![row(0, "nd-1"), row(1, FOUND), row(2, "nd-2")];
        let owner = FamilyCaller::unmanaged("winters", true);
        let kept: Vec<usize> = visible_rows(&state, family_on.then_some(&owner), "p", rows)
            .into_iter()
            .map(|row| row.entry)
            .collect();
        assert_eq!(
            kept,
            [0, 2],
            "family on: {family_on}: index 1 is nd-2, never the hidden find"
        );
    }
}

#[tokio::test]
async fn artist_top_songs_list_nothing_under_off() {
    let off = Off::new(false).await;
    let reply = get(
        &off.app,
        &format!("/rest/getArtistTopSongs.view?{}&artist=Massive%20Attack", alice()),
    )
    .await;
    assert_eq!(reply.envelope()["status"], "ok", "{}", reply.text());
    assert!(!reply.text().contains("ext-"), "{}", reply.text());
    assert_eq!(off.deezer_asked().await, 0);
}

async fn save_outside_track(state: &AppState, video: &str) -> ExternalTrackRecord {
    let mut record = ExternalTrackRecord {
        ext_id: String::new(),
        track_key: format!("yt:{video}"),
        title: format!("Found {video}"),
        artist: "Someone".into(),
        album: String::new(),
        duration_secs: Some(200),
        isrc: None,
        spotify_uri: None,
        youtube_video_id: Some(video.into()),
        source_kind: "youtube".into(),
        bound_song_id: None,
        bound_utc: None,
        created_utc: "2026-01-01T00:00:00Z".into(),
        source_path: None,
        source_roots_json: None,
        path_prefix_from: None,
        path_prefix_to: None,
    };
    record.ext_id = ExternalIdRegistry::in_memory().register(routing_for_external_track(&record));
    state
        .user_data
        .upsert_external_tracks(std::slice::from_ref(&record))
        .await
        .expect("the outside track is saved");
    record
}

async fn save_a_track_the_registry_forgot(state: &AppState) -> String {
    save_a_track_the_registry_forgot_as(state, "vid-forgot").await
}

async fn save_a_track_the_registry_forgot_as(state: &AppState, video: &str) -> String {
    let record = save_outside_track(state, video).await;
    assert!(
        state.external_id_registry.lookup(&record.ext_id).is_none(),
        "the registry forgot the saved track"
    );
    assert!(
        !state.local_library.parse_song_id(&record.ext_id).0,
        "a forgotten id reads as a library id"
    );
    record.ext_id
}

async fn fill_in_probe(state: &AppState, album_id: &str) -> FillIn {
    state
        .album_fill_ins
        .get(
            AlbumFillIns::key(Some(album_id), "", ""),
            Duration::from_secs(5),
            || async { Some(Album::default()) },
        )
        .await
}

#[tokio::test]
async fn an_album_page_under_off_starts_no_fill_in_and_is_never_pending() {
    let off = Off::new(false).await;
    let album = get(
        &off.app,
        &format!("/rest/getAlbum.view?{}&f=json&id=al-1", alice()),
    )
    .await;
    let envelope = album.envelope();
    let page = &envelope["album"];
    assert!(page.get("octoFillInPending").is_none(), "{}", album.text());
    let id = page["id"].as_str().expect("the album's id").to_string();
    let probe = fill_in_probe(&off.state, &id).await;
    assert!(
        matches!(probe, FillIn::Ready(Some(_))),
        "no fill-in was started or remembered for {id}: {probe:?}"
    );
    assert_eq!(off.deezer_asked().await, 0, "no fill-in asked the catalog");

    let shown = Off::new(false).await;
    shown.mode(OutsideMusic::StreamOnly);
    get(
        &shown.app,
        &format!("/rest/getAlbum.view?{}&f=json&id=al-1", alice()),
    )
    .await;
    let probe = fill_in_probe(&shown.state, &id).await;
    assert!(
        !matches!(probe, FillIn::Ready(Some(_))),
        "while outside music shows the same page starts a fill-in under {id}: {probe:?}"
    );
}

#[tokio::test]
async fn a_saved_outside_track_the_registry_forgot_is_not_found_under_off() {
    for endpoint in ["stream", "getCoverArt"] {
        let off = Off::new(false).await;
        let id = save_a_track_the_registry_forgot(&off.state).await;
        let answer = get(
            &off.app,
            &format!("/rest/{endpoint}.view?{}&f=json&id={id}", alice()),
        )
        .await;
        let envelope = answer.envelope();
        assert_eq!(envelope["error"]["code"], 70, "{endpoint}: {}", answer.text());
        assert_eq!(envelope["error"]["message"], OUTSIDE_OFF, "{endpoint}");
    }
}

const OWNER: &str = "u=owner&p=OwnerPass123!&v=1.16.1&c=test";

struct OctoOff {
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    _dir: tempfile::TempDir,
}

impl OctoOff {
    async fn new() -> OctoOff {
        let dir = tempfile::tempdir().expect("a temp dir");
        let config = dir.path().join("config");
        let music = dir.path().join("music");
        std::fs::create_dir_all(&config).expect("a config folder");
        std::fs::create_dir_all(&music).expect("a music folder");
        let state = AppState::for_tests_with(
            AppSettings {
                server: ServerSettings {
                    mode: ServerMode::Octo,
                    ..Default::default()
                },
                subsonic: SubsonicSettings {
                    url: Some(String::new()),
                    auto_detect_download_path: false,
                    enable_search_discovery: false,
                    outside_music: OutsideMusic::Off,
                    ..Default::default()
                },
                ..Default::default()
            },
            TestServices {
                config_dir: Some(config),
                deezer_base_url: Some("http://127.0.0.1:1".into()),
                last_fm_base_url: Some("http://127.0.0.1:1".into()),
                raw_settings: vec![(
                    "Library:DownloadPath".into(),
                    music.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        state
            .accounts
            .bootstrap_owner("owner", "OwnerPass123!", None, None)
            .await
            .expect("an owner");
        OctoOff {
            app: app(&state),
            state,
            _dir: dir,
        }
    }
}

async fn listed_playlist(app: &App, id: &str) -> Value {
    let listed = get(app, &format!("/rest/getPlaylists.view?{OWNER}&f=json")).await;
    listed.envelope()["playlists"]["playlist"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())
        .unwrap_or_else(|| panic!("{id} is listed: {}", listed.text()))
}

#[test]
fn a_create_playlist_answer_loses_its_outside_rows_under_off() {
    let state = AppState::for_tests(AppSettings::default());
    set_mode(&state, OutsideMusic::Off);
    let owner = FamilyCaller::unmanaged("winters", true);
    let made = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","playlist":{"id":"p","songCount":2,"duration":400,"entry":[{"id":"nd-1","duration":200},{"id":"ext-deezer-song-77","duration":200}]}}}"#;
    let out = run_rules(&state, &owner, "createPlaylist", made);
    let playlist = &out["subsonic-response"]["playlist"];
    assert_eq!(song_ids(&playlist["entry"]), ["nd-1"]);
    assert_eq!(playlist["songCount"], 1);
    assert_eq!(playlist["duration"], 200);
}

#[tokio::test]
async fn octo_mode_create_playlist_answers_no_saved_outside_track_under_off() {
    let octo = OctoOff::new().await;
    let id = save_a_track_the_registry_forgot(&octo.state).await;
    let made = get(
        &octo.app,
        &format!("/rest/createPlaylist.view?{OWNER}&f=json&name=Off%20mix&songId={id}"),
    )
    .await;
    let envelope = made.envelope();
    assert_eq!(envelope["status"], "ok", "{}", made.text());
    let playlist = &envelope["playlist"];
    assert!(song_ids(&playlist["entry"]).is_empty(), "{}", made.text());
    assert_eq!(playlist["songCount"], 0, "{}", made.text());
    assert_eq!(playlist["duration"], 0, "{}", made.text());

    set_mode(&octo.state, OutsideMusic::StreamAndSave);
    let other = save_a_track_the_registry_forgot_as(&octo.state, "vid-shown").await;
    let shown = get(
        &octo.app,
        &format!("/rest/createPlaylist.view?{OWNER}&f=json&name=Shown%20mix&songId={other}"),
    )
    .await;
    let envelope = shown.envelope();
    assert_eq!(
        song_ids(&envelope["playlist"]["entry"]).len(),
        1,
        "the same call lists the saved track while outside music shows: {}",
        shown.text()
    );
    assert_eq!(envelope["playlist"]["songCount"], 1, "{}", shown.text());
}

#[tokio::test]
async fn octo_mode_playlist_summaries_leave_out_saved_outside_tracks_under_off() {
    let octo = OctoOff::new().await;
    let id = save_a_track_the_registry_forgot(&octo.state).await;
    let made = octo
        .state
        .user_data
        .create_manual_playlist("owner", "Summary", "", false, vec![id])
        .await
        .expect("a playlist");
    let fallback = format!("pl-{}", made.id);

    let row = listed_playlist(&octo.app, &made.id).await;
    assert_eq!(row["songCount"], 0, "{row}");
    assert_eq!(row["duration"], 0, "{row}");
    assert_eq!(row["coverArt"], fallback.as_str(), "{row}");

    set_mode(&octo.state, OutsideMusic::StreamAndSave);
    let row = listed_playlist(&octo.app, &made.id).await;
    assert_eq!(row["songCount"], 1, "{row}");
    assert_eq!(row["duration"], 200, "{row}");
    assert_ne!(row["coverArt"], fallback.as_str(), "{row}");
}

#[tokio::test]
async fn octo_mode_saves_no_favorite_or_rating_for_a_saved_outside_track_the_registry_forgot_under_off() {
    let OctoOff { state, app, _dir } = OctoOff::new().await;
    let id = save_a_track_the_registry_forgot(&state).await;
    let known = save_outside_track(&state, "vid-known").await;
    let _ = state
        .external_id_registry
        .register(routing_for_external_track(&known));
    let known = known.ext_id;
    assert!(
        state.local_library.parse_song_id(&known).0,
        "a registered saved track reads as an outside id"
    );

    for call in [
        format!("star.view?{OWNER}&f=json&id={id}"),
        format!("setRating.view?{OWNER}&f=json&id={id}&rating=4"),
        format!("setRating.view?{OWNER}&f=json&id={known}&rating=5"),
    ] {
        let reply = get(&app, &format!("/rest/{call}")).await;
        let envelope = reply.envelope();
        assert_eq!(envelope["error"]["code"], 70, "{call}: {}", reply.text());
        assert_eq!(envelope["error"]["message"], OUTSIDE_OFF, "{call}");
    }
    assert!(
        state
            .user_data
            .list_pending_favorite_states("owner")
            .await
            .expect("pending favorites read")
            .is_empty(),
        "nothing found online was saved under Off"
    );
    let unstarred = get(&app, &format!("/rest/unstar.view?{OWNER}&f=json&id={id}")).await;
    assert_eq!(unstarred.envelope()["status"], "ok", "{}", unstarred.text());

    set_mode(&state, OutsideMusic::StreamAndSave);
    for call in [
        format!("star.view?{OWNER}&f=json&id={id}"),
        format!("setRating.view?{OWNER}&f=json&id={id}&rating=4"),
        format!("setRating.view?{OWNER}&f=json&id={known}&rating=5"),
    ] {
        let reply = get(&app, &format!("/rest/{call}")).await;
        assert_eq!(reply.envelope()["status"], "ok", "{call}: {}", reply.text());
    }
    let saved = state
        .user_data
        .list_pending_favorite_states("owner")
        .await
        .expect("pending favorites read");
    assert_eq!(
        saved.get(&id).map(|(_, rating)| *rating),
        Some(4),
        "a star and a rating of a saved outside track are kept while outside music saves"
    );
    assert_eq!(
        saved.get(&known).map(|(_, rating)| *rating),
        Some(5),
        "a rating of a known saved outside track reaches Octo's own server and is kept"
    );

    set_mode(&state, OutsideMusic::Off);
    let refused = get(
        &app,
        &format!("/rest/setRating.view?{OWNER}&f=json&id={known}&rating=2"),
    )
    .await;
    assert_eq!(refused.envelope()["error"]["code"], 70, "{}", refused.text());
    assert_eq!(refused.envelope()["error"]["message"], OUTSIDE_OFF);
    let kept = state
        .user_data
        .list_pending_favorite_states("owner")
        .await
        .expect("pending favorites read");
    assert_eq!(
        kept.get(&known).map(|(_, rating)| *rating),
        Some(5),
        "a rating refused under Off changes nothing"
    );
}
