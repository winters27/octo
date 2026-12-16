//! Real Subsonic routes over fake Navidrome and streaming services. No music services,
//! Soulseek peers, client-specific extensions or automatic downloads are needed.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Method;
use octo_core::settings::GeneratedPlaylistSettings;
use parking_lot::Mutex;
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::test_app::*;
use crate::app::{AppState, TestServices};
use crate::http::pipeline::App;
use crate::services::imports::import_models::import_sources;
use crate::services::imports::import_streaming::{self, preview_id};
use crate::services::imports::test_support::row;
use crate::services::imports::{ImportList, ImportTrack};
use crate::services::library::quality_upgrade_worker::LibrarySongRow;
use crate::services::soulseek::ExternalIdRegistry;

const AUTH: &str = "u=alice&t=good&s=salt&v=1.16.1&c=test";

struct Rig {
    server: MockServer,
    state: octo_gate_ticket::Guarded<AppState>,
    app: App,
    library: Arc<Mutex<Vec<LibrarySongRow>>>,
    preview: String,
    streams: Arc<FakeStreams>,
    import_id: String,
    playlist_id: String,
}

async fn rig() -> Rig {
    rig_with_duration(true).await
}

async fn rig_with_duration(known: bool) -> Rig {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(|request: &Request| {
        let query = query_of(request);
        let json = query.get("f").map(String::as_str) == Some("json");
            let api_key = query.get("apiKey").map(String::as_str);
            let key_auth = matches!(api_key, Some("alice-key" | "bob-key")) && !query.contains_key("u");
            if query.get("t").map(String::as_str) != Some("good") && !key_auth {
            return if json { navidrome_json(NAVIDROME_WRONG_PASSWORD) } else {
                ResponseTemplate::new(200).set_body_raw(
                    r#"<subsonic-response status="failed" version="1.16.1"><error code="40" message="Wrong password"/></subsonic-response>"#, "application/xml")
            };
        }
        match request.url.path().trim_end_matches(".view") {
                "/rest/tokenInfo" => navidrome_json(&json!({"subsonic-response": {
                    "status": "ok", "version": "1.16.1", "tokenInfo": {"username": if api_key == Some("alice-key") {"alice"} else {"bob"}}
                }}).to_string()),
            "/rest/getPlaylists" if json => navidrome_json(
                r#"{"subsonic-response":{"status":"ok","version":"1.16.1","playlists":{"playlist":[{"id":"nd-list","name":"Existing","songCount":0}]}}}"#),
            "/rest/getPlaylists" => ResponseTemplate::new(200).set_body_raw(
                r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"><playlists><playlist id="nd-list" name="Existing" songCount="0"/></playlists></subsonic-response>"#, "application/xml"),
            "/rest/getSong" => {
                let id = query.get("id").map(String::as_str).unwrap_or_default();
                navidrome_json(&json!({"subsonic-response": {"status": "ok", "version": "1.16.1", "song": {
                    "id": id, "title": if id == "nd-teardrop" {"Teardrop"} else {"Angel"},
                    "artist": "Massive Attack", "album": "Mezzanine", "duration": 330,
                    "suffix": "flac", "contentType": "audio/flac", "bitRate": 900,
                }}}).to_string())
            }
            _ if !json => ResponseTemplate::new(200).set_body_raw(
                r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"/>"#, "application/xml"),
            _ => navidrome_json(NAVIDROME_OK),
        }
    }).mount(&server).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let preview = preview_id(&ImportTrack {
        title: "Angel".into(),
        artist: "Massive Attack".into(),
        seconds: known.then_some(379),
        ..Default::default()
    });
    let streams = Arc::new(FakeStreams::streaming(
        "soulseek",
        &preview,
        b"preview audio",
        "audio/mp4",
    ));
    let mut config = settings(&server.uri());
    config.subsonic.auto_detect_download_path = false;
    config.subsonic.admin_username = Some("admin".into());
    config.subsonic.admin_password = Some("synthetic".into());
    config.soulseek.base_url = Some(server.uri());
    config.generated_playlists = GeneratedPlaylistSettings {
        enabled: false,
        new_releases: false,
        rediscover: false,
        deep_cuts: false,
        liked_songs: false,
        popular_now: false,
        charts: String::new(),
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        config,
        TestServices {
            external_id_registry: Some(registry),
            download_service: Some(streams.clone()),
            deezer_base_url: Some(server.uri()),
            raw_settings: vec![("YouTube:ShimUrl".into(), server.uri())],
            ..Default::default()
        },
    );
    let library = Arc::new(Mutex::new(vec![row(
        "nd-teardrop",
        "Massive Attack",
        "Teardrop",
        Some(330),
        Some("Mezzanine"),
        "flac",
        900,
    )]));
    let pages = library.clone();
    state
        .imports
        .matcher()
        .set_read_page(Arc::new(move |start, count| {
            let page: Vec<_> = pages
                .lock()
                .iter()
                .skip(start as usize)
                .take(count as usize)
                .cloned()
                .collect();
            let n = page.len();
            Box::pin(async move { Some((page, n)) })
        }));
    let csv = if known {
        "Track Name,Artist Name(s),Track Duration (ms)\nTeardrop,Massive Attack,330000\nAngel,Massive Attack,379000\nTeardrop,Massive Attack,330000\n"
    } else {
        "Track Name,Artist Name(s)\nTeardrop,Massive Attack\nAngel,Massive Attack\nTeardrop,Massive Attack\n"
    };
    let imported = state
        .imports
        .add_file(
            "alice",
            "Road trip.csv",
            csv.as_bytes(),
            octo_core::i18n::Lang::En,
        )
        .await;
    assert!(imported.ok, "{}", imported.message(octo_core::i18n::Lang::En));
    let import_id = imported.list_id.unwrap();
    assert!(state.imports.set_streaming("alice", &import_id, true).ok);
    let playlist_id = state.imports.overview("alice", octo_core::i18n::Lang::En).lists[0]
        .streaming_playlist_id
        .clone()
        .unwrap();
    Rig {
        app: app(&state),
        state,
        server,
        library,
        preview,
        streams,
        import_id,
        playlist_id,
    }
}

#[tokio::test]
async fn import_streaming_standard_clients_get_all_entries_in_order_as_json_and_xml() {
    let r = rig().await;
    for client in ["Arpeggi", "Feishin", "Psysonic"] {
        let auth = auth("alice", "good", client);
        let listing = get(&r.app, &format!("/rest/getPlaylists.view?{auth}&f=json"))
            .await
            .envelope();
        let rows = listing["playlists"]["playlist"].as_array().unwrap();
        assert!(rows.iter().any(|row| row["id"] == "nd-list"));
        let row = rows.iter().find(|row| row["id"] == r.playlist_id).unwrap();
        assert_eq!(row["songCount"], 3);
        assert_eq!(row["owner"], "alice");
        // Navidrome's Playlist row leaves a false `public` out of JSON.
        assert!(row.get("public").is_none(), "{row}");

        let playlist = get(
            &r.app,
            &format!("/rest/getPlaylist.view?{auth}&f=json&id={}", r.playlist_id),
        )
        .await
        .envelope()["playlist"]
            .clone();
        let entries = playlist["entry"].as_array().unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|song| song["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["nd-teardrop", &r.preview, "nd-teardrop"]
        );
        assert_eq!(entries[0]["suffix"], "flac");
        assert_eq!(entries[1]["isExternal"], true);
        assert_eq!(entries[1]["duration"], 379);
        assert_ne!(entries[1]["suffix"], "flac");
        assert_eq!(playlist["readonly"], true);

        let xml = get(
            &r.app,
            &format!("/rest/getPlaylist.view?{auth}&id={}", r.playlist_id),
        )
        .await
        .text();
        assert_eq!(xml.matches("<entry ").count(), 3, "{xml}");
        assert!(xml.contains(&format!(r#"id="{}""#, r.preview)), "{xml}");
        let listed_xml = get(&r.app, &format!("/rest/getPlaylists.view?{auth}"))
            .await
            .text();
        assert!(listed_xml.contains(&r.playlist_id), "{listed_xml}");
    }
    // POST is part of the standard API too.
    let posted = send(
        &r.app,
        Method::POST,
        "/rest/getPlaylist.view",
        &[("content-type", "application/x-www-form-urlencoded")],
        Body::from(format!("{AUTH}&f=json&id={}", r.playlist_id)),
    )
    .await;
    assert_eq!(posted.envelope()["playlist"]["songCount"], 3);
    assert!(r.state.acquisition_tracker.all().is_empty());
    assert_eq!(
        r.state
            .imports
            .overview("alice", octo_core::i18n::Lang::En)
            .trickle
            .queued,
        0
    );
    assert!(
        r.streams.stream_calls().is_empty(),
        "listing never resolves a stream"
    );
}

#[tokio::test]
async fn import_streaming_snapshot_rows_carry_octo_import_in_json_and_xml() {
    let r = rig().await;
    let listing = get(&r.app, &format!("/rest/getPlaylists.view?{AUTH}&f=json"))
        .await
        .envelope();
    let row = listing["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == r.playlist_id)
        .cloned()
        .unwrap();
    assert_eq!(row["octoImport"], true);
    let other = listing["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "nd-list")
        .cloned()
        .unwrap();
    assert!(other.get("octoImport").is_none());
    let playlist = get(
        &r.app,
        &format!("/rest/getPlaylist.view?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    assert_eq!(playlist["playlist"]["octoImport"], true);
    let xml = get(&r.app, &format!("/rest/getPlaylists.view?{AUTH}"))
        .await
        .text();
    assert!(xml.contains(r#"octoImport="true""#), "{xml}");
}

/// The XML element of the entry `id` in `xml`, up to the end of its start tag.
fn entry_tag<'a>(xml: &'a str, id: &str) -> &'a str {
    let at = xml.find(&format!(r#"id="{id}""#)).expect("the entry is listed");
    let start = xml[..at].rfind('<').unwrap();
    let end = at + xml[at..].find('>').unwrap();
    &xml[start..end]
}

/// Psysonic hands a song's `duration` to its player as a required number: an outside entry with
/// no known length carries 0 (unknown) for it, in JSON and XML, never a made-up length.
#[tokio::test]
async fn import_streaming_unknown_duration_is_numeric_for_psysonic_playback() {
    let r = rig_with_duration(false).await;
    let by_agent = auth("alice", "good", "desktop");
    let auth = auth("alice", "good", "Psysonic");
    let endpoint = format!("/rest/getPlaylist.view?{auth}&id={}", r.playlist_id);
    let playlist = get(&r.app, &format!("{endpoint}&f=json")).await.envelope()["playlist"].clone();
    let entries = playlist["entry"].as_array().unwrap();
    assert_eq!(entries[0]["duration"], 330, "keep native metadata");
    assert_eq!(entries[1]["id"], r.preview, "keep the original routing ID");
    assert_eq!(entries[1]["duration"].as_f64(), Some(0.0), "{}", entries[1]);
    assert_eq!(entries[2]["duration"], 330);
    let xml = get(&r.app, &endpoint).await.text();
    assert!(entry_tag(&xml, &r.preview).contains(r#"duration="0""#), "{xml}");
    // Known by its User-Agent alone too.
    let reply = send(
        &r.app,
        Method::GET,
        &format!("/rest/getPlaylist.view?{by_agent}&id={}&f=json", r.playlist_id),
        &[("User-Agent", "Psysonic/1.0 (Tauri)")],
        Body::empty(),
    )
    .await;
    let entries = reply.envelope()["playlist"]["entry"].clone();
    assert_eq!(entries[1]["duration"].as_f64(), Some(0.0), "{entries}");
}

/// play:Sub files every song it lists under its `path` and `created` and stops on a row without
/// them (issue #219): an outside entry carries both for it, in JSON and XML, known by its `c` or
/// its User-Agent, and no other app's rows change.
#[tokio::test]
async fn import_streaming_outside_entries_carry_path_and_created_for_play_sub() {
    let r = rig().await;
    let play_sub = auth("alice", "good", "playSub_iPhone12Pro");
    let endpoint = format!("/rest/getPlaylist.view?{play_sub}&id={}", r.playlist_id);
    let playlist = get(&r.app, &format!("{endpoint}&f=json")).await.envelope()["playlist"].clone();
    let entries = playlist["entry"].as_array().unwrap();
    let outside = &entries[1];
    assert_eq!(outside["id"], r.preview);
    assert_eq!(outside["isExternal"], true);
    let path = outside["path"].as_str().expect("a path");
    assert!(!path.is_empty() && !path.contains("//"), "{outside}");
    assert!(
        path.ends_with(&format!(".{}", outside["suffix"].as_str().unwrap())),
        "{outside}"
    );
    assert!(
        outside["created"]
            .as_str()
            .is_some_and(|created| created.ends_with('Z')),
        "{outside}"
    );
    assert!(outside["genre"].is_string(), "a stored row too: {outside}");
    let xml = get(&r.app, &endpoint).await.text();
    let tag = entry_tag(&xml, &r.preview);
    assert!(
        tag.contains(" path=") && tag.contains(" created=") && tag.contains(" genre="),
        "{xml}"
    );

    let by_agent = auth("alice", "good", "desktop");
    let reply = send(
        &r.app,
        Method::GET,
        &format!("/rest/getPlaylist.view?{by_agent}&id={}&f=json", r.playlist_id),
        &[("User-Agent", "playSub/4087 CFNetwork/3896.200.61 Darwin/27.2.0")],
        Body::empty(),
    )
    .await;
    let entries = reply.envelope()["playlist"]["entry"].clone();
    assert!(entries[1]["path"].is_string(), "{entries}");

    for client in ["Feishin", "Amperfy", "Psysonic", "Octo"] {
        let auth = auth("alice", "good", client);
        let playlist = get(
            &r.app,
            &format!("/rest/getPlaylist.view?{auth}&f=json&id={}", r.playlist_id),
        )
        .await
        .envelope()["playlist"]
            .clone();
        let outside = &playlist["entry"][1];
        assert!(outside.get("path").is_none(), "{client}: {outside}");
        assert!(outside.get("created").is_none(), "{client}: {outside}");
    }
}

/// Any other app gets no `duration` for an outside entry with no known length, as Navidrome
/// leaves a 0 out: never a made-up one.
#[tokio::test]
async fn import_streaming_unknown_duration_is_left_out_for_other_clients() {
    let r = rig_with_duration(false).await;
    let auth = auth("alice", "good", "Feishin");
    let endpoint = format!("/rest/getPlaylist.view?{auth}&id={}", r.playlist_id);
    let playlist = get(&r.app, &format!("{endpoint}&f=json")).await.envelope()["playlist"].clone();
    let entries = playlist["entry"].as_array().unwrap();
    assert_eq!(entries[0]["duration"], 330, "keep native metadata");
    assert_eq!(entries[1]["id"], r.preview, "keep the original routing ID");
    assert!(entries[1].get("duration").is_none(), "{}", entries[1]);
    assert_eq!(entries[2]["duration"], 330);
    assert_eq!(
        r.state
            .external_id_registry
            .lookup(&r.preview)
            .unwrap()
            .snapshot()
            .duration,
        None
    );
    let xml = get(&r.app, &endpoint).await.text();
    assert!(!entry_tag(&xml, &r.preview).contains("duration="), "{xml}");
    let stream = get(&r.app, &format!("/rest/stream.view?{auth}&id={}", r.preview)).await;
    assert_eq!(stream.body.as_ref(), b"preview audio");
    assert!(r.state.acquisition_tracker.all().is_empty());
    assert_eq!(
        r.state
            .imports
            .overview("alice", octo_core::i18n::Lang::En)
            .trickle
            .queued,
        0
    );
}

#[tokio::test]
async fn import_streaming_checks_auth_owner_and_read_only_ids() {
    let r = rig().await;
    for (auth, code) in [
        (auth("alice", "bad", "test"), 40),
        (auth("bob", "good", "test"), 70),
    ] {
        let reply = get(
            &r.app,
            &format!("/rest/getPlaylist?{auth}&f=json&id={}", r.playlist_id),
        )
        .await
        .envelope();
        assert_eq!(reply["error"]["code"], code);
        assert!(reply.get("playlist").is_none());
    }
    let bob = get(
        &r.app,
        &format!(
            "/rest/getPlaylists?{}&username=alice&f=json",
            auth("bob", "good", "test")
        ),
    )
    .await
    .text();
    assert!(!bob.contains(&r.playlist_id));
    for (endpoint, key) in [
        ("updatePlaylist", "playlistId"),
        ("deletePlaylist", "id"),
        ("createPlaylist", "playlistId"),
    ] {
        let reply = get(
            &r.app,
            &format!("/rest/{endpoint}?{AUTH}&f=json&{key}={}", r.playlist_id),
        )
        .await
        .envelope();
        assert_eq!(reply["error"]["code"], 70, "{endpoint}: {reply}");
    }
    assert!(r.state.imports.set_streaming("alice", &r.import_id, false).ok);
    let reply = get(
        &r.app,
        &format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    assert_eq!(reply["error"]["code"], 70);
}

#[tokio::test]
async fn import_streaming_api_key_resolves_the_authenticated_owner() {
    let r = rig().await;
    let alice = "apiKey=alice-key&v=1.16.1&c=Feishin&f=json";
    let listing = get(&r.app, &format!("/rest/getPlaylists?{alice}")).await.text();
    assert!(listing.contains(&r.playlist_id), "{listing}");
    let detail = get(&r.app, &format!("/rest/getPlaylist?{alice}&id={}", r.playlist_id))
        .await
        .envelope();
    assert_eq!(detail["playlist"]["songCount"], 3);
    let bob = get(
        &r.app,
        &format!("/rest/getPlaylist?apiKey=bob-key&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    assert_eq!(bob["error"]["code"], 70);
}

#[tokio::test]
async fn import_streaming_unavailable_local_song_falls_back_to_preview_without_dropping_its_position() {
    let r = rig().await;
    Mock::given(wiremock::matchers::path("/rest/getSong"))
        .and(wiremock::matchers::query_param("id", "nd-teardrop"))
        .respond_with(navidrome_json(
            r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"Gone"}}}"#,
        ))
        .with_priority(1)
        .mount(&r.server)
        .await;
    let detail = get(
        &r.app,
        &format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    let entries = detail["playlist"]["entry"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["isExternal"], true);
    assert_eq!(entries[0]["id"], entries[2]["id"]);
    assert_eq!(entries[1]["id"], r.preview);
    assert!(r.state.acquisition_tracker.all().is_empty());
}

#[tokio::test]
async fn import_streaming_recovers_an_evicted_preview_without_reopening_the_playlist() {
    let r = rig().await;
    for i in 0..ExternalIdRegistry::MAX_ENTRIES + 1 {
        r.state
            .external_id_registry
            .register(octo_core::soulseek::SoulseekRouting {
                title: Some(format!("Unrelated {i}")),
                ..Default::default()
            });
    }
    let routing = r
        .state
        .external_id_registry
        .lookup(&r.preview)
        .expect("restored from the durable import");
    assert_eq!(routing.snapshot().title.as_deref(), Some("Angel"));
    let stream = get(&r.app, &format!("/rest/stream?{AUTH}&id={}", r.preview)).await;
    assert_eq!(stream.body.as_ref(), b"preview audio");
    assert!(r.state.acquisition_tracker.all().is_empty());
}

#[tokio::test]
async fn import_streaming_preview_plays_without_downloading_and_heart_uses_existing_acquisition() {
    let r = rig().await;
    let reply = get(&r.app, &format!("/rest/stream?{AUTH}&id={}", r.preview)).await;
    assert!(reply.status.is_success(), "{}", reply.text());
    assert_eq!(reply.body.as_ref(), b"preview audio");
    assert_eq!(r.streams.stream_calls().len(), 1);
    assert_eq!(*r.streams.download_and_stream_calls.lock(), 0);
    assert!(r.state.acquisition_tracker.all().is_empty());
    let heart = get(&r.app, &format!("/rest/star?{AUTH}&f=json&id={}", r.preview))
        .await
        .envelope();
    assert_eq!(heart["status"], "ok");
    assert!(
        r.state
            .acquisition_tracker
            .for_user("alice")
            .iter()
            .any(|row| row.external_id == r.preview)
    );
}

#[tokio::test]
async fn import_streaming_replaces_preview_with_local_after_a_heart_download_without_changing_order_or_playlist_id()
 {
    let r = rig().await;
    let before = get(
        &r.app,
        &format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    assert_eq!(before["playlist"]["entry"][1]["id"], r.preview);
    // Model the existing downloader's completion after Navidrome has scanned the file.
    r.library.lock().push(row(
        "nd-angel",
        "Massive Attack",
        "Angel",
        Some(379),
        Some("Mezzanine"),
        "flac",
        900,
    ));
    let tracker = &r.state.acquisition_tracker;
    tracker.begin(
        "soulseek",
        &r.preview,
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Angel"),
        Some("Mezzanine"),
    );
    tracker.complete("soulseek", &r.preview, Some("nd-angel"));
    let after = get(
        &r.app,
        &format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    assert_eq!(after["playlist"]["id"], r.playlist_id);
    let entries = after["playlist"]["entry"].as_array().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|song| song["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["nd-teardrop", "nd-angel", "nd-teardrop"]
    );
    assert_eq!(entries[1]["suffix"], "flac");
    // A queue opened earlier still uses the preview's advertised audio format.
    let old_queue = get(&r.app, &format!("/rest/stream?{AUTH}&id={}", r.preview)).await;
    assert_eq!(old_queue.body.as_ref(), b"preview audio");
}

async fn get_song_calls(r: &Rig) -> usize {
    r.server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().trim_end_matches(".view") == "/rest/getSong")
        .count()
}

#[tokio::test]
async fn import_streaming_a_second_open_reuses_the_library_songs_it_read() {
    let r = rig().await;
    let open = format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id);
    let first = get(&r.app, &open).await.envelope();
    let after_first = get_song_calls(&r).await;
    assert!(after_first > 0);
    let second = get(&r.app, &open).await.envelope();
    assert_eq!(
        get_song_calls(&r).await,
        after_first,
        "the second open asks Navidrome nothing"
    );
    assert_eq!(first["playlist"]["entry"], second["playlist"]["entry"]);
}

#[tokio::test]
async fn import_streaming_a_heart_reads_that_song_again_on_the_next_open() {
    let r = rig().await;
    let open = format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id);
    get(&r.app, &open).await;
    get(&r.app, &format!("/rest/star?{AUTH}&f=json&id=nd-teardrop")).await;
    let before = get_song_calls(&r).await;
    get(&r.app, &open).await;
    // The list holds the hearted song twice; the two entries may each read it.
    let after = get_song_calls(&r).await;
    assert!(
        after > before && after <= before + 2,
        "only the hearted song is read again"
    );
}

#[tokio::test]
async fn import_streaming_another_songs_download_never_rereads_the_library_on_open() {
    let r = rig().await;
    let open = format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id);
    get(&r.app, &open).await;
    let reads = Arc::new(Mutex::new(0usize));
    let counted = reads.clone();
    let pages = r.library.clone();
    r.state
        .imports
        .matcher()
        .set_read_page(Arc::new(move |start, count| {
            *counted.lock() += 1;
            let page: Vec<_> = pages
                .lock()
                .iter()
                .skip(start as usize)
                .take(count as usize)
                .cloned()
                .collect();
            let n = page.len();
            Box::pin(async move { Some((page, n)) })
        }));
    let tracker = &r.state.acquisition_tracker;
    tracker.begin(
        "soulseek",
        "unrelated",
        None,
        Some("bob"),
        Some("Portishead"),
        Some("Roads"),
        Some("Dummy"),
    );
    tracker.complete("soulseek", "unrelated", Some("nd-roads"));
    let entries = get(&r.app, &open).await.envelope()["playlist"]["entry"].clone();
    assert_eq!(
        *reads.lock(),
        0,
        "a song no streaming list misses leaves the library index alone"
    );
    assert_eq!(entries[1]["id"], r.preview);
}

fn long_list(name: &str) -> ImportList {
    ImportList {
        id: format!("file-long-{name}"),
        owner: "alice".into(),
        name: format!("Long {name}"),
        source: import_sources::FILE.into(),
        stream_without_downloading: true,
        tracks: (0..6_000)
            .map(|i| ImportTrack {
                key: format!("{name}-{i}"),
                title: format!("Song {name} {i}"),
                artist: format!("Artist {i}"),
                seconds: Some(200),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn import_streaming_opening_two_long_lists_registers_no_previews_and_keeps_played_songs() {
    let r = rig().await;
    let registry = &r.state.external_id_registry;
    let search = registry.register(octo_core::soulseek::SoulseekRouting {
        kind: octo_core::soulseek::RoutingKind::Song,
        artist: Some("Portishead".into()),
        title: Some("Roads".into()),
        duration: Some(305),
        ..Default::default()
    });
    assert!(registry.pin_video(&search, "searchVid01", false));
    let (a, b) = (long_list("a"), long_list("b"));
    r.state.imports.store().save(a.clone());
    r.state.imports.store().save(b.clone());
    let played = preview_id(&a.tracks[1]);
    assert!(
        registry.lookup(&played).is_some(),
        "a play resolves the row through the import"
    );
    assert!(registry.pin_video(&played, "tmmPlayVid1", false));
    assert!(
        registry.peek(&r.preview).is_none(),
        "nothing registered the rig's row"
    );
    let before = registry.count();
    for list in [&a, &b] {
        let id = import_streaming::playlist_id(list);
        let reply = get(&r.app, &format!("/rest/getPlaylist?{AUTH}&f=json&id={id}"))
            .await
            .envelope();
        let entries = reply["playlist"]["entry"]
            .as_array()
            .expect("the list's rows")
            .clone();
        assert_eq!(entries.len(), 6_000);
        assert_eq!(entries[17]["id"], preview_id(&list.tracks[17]));
    }
    assert_eq!(
        registry.count(),
        before,
        "opening a list registers none of its rows"
    );
    let video = |id: &str| {
        registry
            .lookup(id)
            .and_then(|routing| routing.snapshot().you_tube_id)
    };
    assert_eq!(video(&search).as_deref(), Some("searchVid01"));
    assert_eq!(video(&played).as_deref(), Some("tmmPlayVid1"));
    let unplayed = preview_id(&b.tracks[4_321]);
    assert!(registry.peek(&unplayed).is_none());
    assert!(registry.knows(&unplayed));
    assert!(!registry.knows("nd-teardrop"));
    assert_eq!(
        registry.count(),
        before,
        "asking whether an id is known registers nothing"
    );
    let stream = get(&r.app, &format!("/rest/stream?{AUTH}&id={}", r.preview)).await;
    assert_eq!(stream.body.as_ref(), b"preview audio");
    let played_now = registry
        .peek(&r.preview)
        .expect("the play registered the row")
        .snapshot();
    assert_eq!(ExternalIdRegistry::catalog_of(&played_now), Some(379));
}

#[tokio::test]
async fn import_streaming_listing_every_playlist_registers_no_rows_of_long_lists() {
    let r = rig().await;
    let registry = &r.state.external_id_registry;
    let (a, b) = (long_list("a"), long_list("b"));
    r.state.imports.store().save(a.clone());
    r.state.imports.store().save(b.clone());
    let before = registry.count();
    let reply = get(&r.app, &format!("/rest/getPlaylists?{AUTH}&f=json"))
        .await
        .envelope();
    let ids: Vec<&str> = reply["playlists"]["playlist"]
        .as_array()
        .expect("the lists")
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(ids.contains(&import_streaming::playlist_id(&a).as_str()));
    assert!(ids.contains(&import_streaming::playlist_id(&b).as_str()));
    assert_eq!(
        registry.count(),
        before,
        "listing the playlists registers none of their rows"
    );
}

#[tokio::test]
async fn import_streaming_the_keep_ready_panel_and_its_queue_register_no_unplayed_rows() {
    let r = rig().await;
    let registry = &r.state.external_id_registry;
    let search = registry.register(octo_core::soulseek::SoulseekRouting {
        kind: octo_core::soulseek::RoutingKind::Song,
        artist: Some("Portishead".into()),
        title: Some("Roads".into()),
        duration: Some(305),
        ..Default::default()
    });
    assert!(registry.pin_video(&search, "searchVid01", false));
    let (a, b) = (long_list("a"), long_list("b"));
    r.state.imports.store().save(a.clone());
    r.state.imports.store().save(b.clone());
    let played = preview_id(&a.tracks[1]);
    assert!(registry.lookup(&played).is_some());
    assert!(registry.pin_video(&played, "tmmPlayVid1", false));
    let before = registry.count();
    let view = r.state.keep_ready.view("alice").await;
    assert_eq!(
        registry.count(),
        before,
        "opening the panel registers none of the rows"
    );
    let long: Vec<_> = view.lists.iter().filter(|list| list.outside == 6_000).collect();
    assert_eq!(long.len(), 2, "{view:?}");
    let queued: Vec<String> = b.tracks.iter().take(500).map(preview_id).collect();
    r.state
        .prefetch
        .keep_ready(vec![("alice".to_string(), queued)])
        .await;
    assert_eq!(
        registry.count(),
        before,
        "queueing songs to keep ready registers none of them"
    );
    let video = |id: &str| {
        registry
            .lookup(id)
            .and_then(|routing| routing.snapshot().you_tube_id)
    };
    assert_eq!(video(&search).as_deref(), Some("searchVid01"));
    assert_eq!(video(&played).as_deref(), Some("tmmPlayVid1"));
}

/// Fails without the change: a list's rows named no song, so an app could not start the list's
/// playlist at the row someone pressed.
#[tokio::test]
async fn import_streaming_each_row_names_the_entry_it_plays_as() {
    let r = rig().await;
    let detail = get(
        &r.app,
        &format!("/rest/getImport.view?{AUTH}&f=json&id={}", r.import_id),
    )
    .await
    .envelope();
    let rows: Vec<String> = detail["import"]["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["songId"].as_str().unwrap().to_string())
        .collect();
    let playlist = get(
        &r.app,
        &format!("/rest/getPlaylist.view?{AUTH}&f=json&id={}", r.playlist_id),
    )
    .await
    .envelope();
    let entries: Vec<String> = playlist["playlist"]["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|song| song["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(rows, entries);
    assert_eq!(rows, ["nd-teardrop", r.preview.as_str(), "nd-teardrop"]);
}

/// Fails without the change: a list that plays from the web and is also kept as a Navidrome
/// playlist was listed twice, once as its `oi` list and once as Navidrome's copy.
#[tokio::test]
async fn import_streaming_a_list_kept_in_navidrome_too_is_listed_once() {
    let r = rig().await;
    r.state.imports.store().update("alice", &r.import_id, |list| {
        list.keep_playlist = true;
        list.playlist_id = Some("nd-list".into());
    });
    let listing = get(&r.app, &format!("/rest/getPlaylists.view?{AUTH}&f=json"))
        .await
        .envelope();
    let ids: Vec<&str> = listing["playlists"]["playlist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&r.playlist_id.as_str()), "{ids:?}");
    assert!(!ids.contains(&"nd-list"), "{ids:?}");
    let xml = get(&r.app, &format!("/rest/getPlaylists.view?{AUTH}"))
        .await
        .text();
    assert!(xml.contains(&r.playlist_id), "{xml}");
    assert!(!xml.contains(r#"id="nd-list""#), "{xml}");
}

/// Fails without the change: the `oi` playlist's description was English in every language and
/// its answer named no language (PLAN §4.14b B4, §4.14f "Route test").
#[tokio::test]
async fn an_oi_playlist_says_its_description_in_the_language_asked_for() {
    let r = rig().await;
    let uri = format!("/rest/getPlaylist?{AUTH}&f=json&id={}", r.playlist_id);
    let english = send(
        &r.app,
        Method::GET,
        &uri,
        &[("x-octo-language", "en")],
        Body::empty(),
    )
    .await;
    let english_comment = english.envelope()["playlist"]["comment"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(english.header("content-language"), Some("en"));
    let russian = send(
        &r.app,
        Method::GET,
        &uri,
        &[("x-octo-language", "ru")],
        Body::empty(),
    )
    .await;
    assert_eq!(russian.header("content-language"), Some("ru"));
    assert!(
        russian
            .header("vary")
            .is_some_and(|vary| vary.to_ascii_lowercase().contains("x-octo-language"))
    );
    let comment = russian.envelope()["playlist"]["comment"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        comment.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
        "{comment}"
    );
    assert_eq!(
        octo_core::i18n::latin_left(&comment, &octo_core::i18n::brands()),
        None,
        "{comment}"
    );
    let pseudo = send(
        &r.app,
        Method::GET,
        &uri,
        &[("x-octo-language", "qps")],
        Body::empty(),
    )
    .await;
    assert_eq!(pseudo.header("content-language"), Some("qps"));
    assert_ne!(
        pseudo.envelope()["playlist"]["comment"].as_str().unwrap(),
        english_comment
    );
}
