//! The MusicBrainz client: its cache, escaping and lanes, the heart lane's retries, the re-asker
//! and a heart's questions. Reading release details and candidate sources is tested with the
//! tagging code; the query builders and the pick are tested in `octo_core`.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::path::{Path, PathBuf};

use octo_core::fingerprint::heart_release::{RecordedAnswer, RecordedAnswers, VARIOUS_ARTISTS_ID};
use tokio::sync::mpsc;
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

use super::*;

const NIGHT_AT_THE_OPERA: &str = r#"
{
  "id": "r-nato", "title": "A Night at the Opera", "status": "Official", "date": "1975-11-21", "country": "GB",
  "barcode": "077778949224", "quality": "normal",
  "label-info": [{"catalog-number": "EMTC 103", "label": {"id": "l-emi", "name": "EMI"}}],
  "release-group": {"id": "g-nato", "title": "A Night at the Opera", "primary-type": "Album",
    "secondary-types": [], "first-release-date": "1975-11-21"},
  "artist-credit": [{"name": "Queen", "joinphrase": "", "artist": {"id": "a-queen", "name": "Queen"}}],
  "media": [{"position": 1, "format": "12\" Vinyl", "track-count": 12,
    "tracks": [
      {"id": "t-1", "position": 1, "number": "A1", "title": "Death on Two Legs", "length": 223000,
       "recording": {"id": "rec-dotl", "title": "Death on Two Legs (Dedicated to...)", "length": 223000, "isrcs": ["GBUM71029604"]}},
      {"id": "t-11", "position": 11, "number": "B5", "title": "Bohemian Rhapsody", "length": 355000,
       "recording": {"id": "rec-br", "title": "Bohemian Rhapsody", "length": 355000, "isrcs": ["GBUM71029604", "GBUM71029605"]}}
    ]}],
  "genres": [{"name": "rock", "count": 12}, {"name": "progressive rock", "count": 5}, {"name": "glam rock", "count": 1}]
}
"#;

async fn client(answer: ResponseTemplate) -> (MusicBrainzClient, MockServer) {
    let server = MockServer::builder().start().await;
    Mock::given(any()).respond_with(answer).mount(&server).await;
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    (MusicBrainzClient::with_base_url(base), server)
}

async fn calls(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| r.url.to_string())
        .collect()
}

#[tokio::test]
async fn lookup_release_asks_once_then_answers_from_memory() {
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(NIGHT_AT_THE_OPERA)).await;

    let first = client
        .lookup_release("r-nato")
        .await
        .expect("no timeout")
        .expect("found");
    let second = client
        .lookup_release("r-nato")
        .await
        .expect("no timeout")
        .expect("found");

    assert!(Arc::ptr_eq(&first, &second));
    let calls = calls(&server).await;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(
        "release/r-nato?inc=labels+release-groups+artist-credits+recordings+isrcs+genres&fmt=json"
    ));
    assert!(calls[0].contains("/ws/2/release/"));
    // MusicBrainz wants a User-Agent naming the application.
    let requests = server.received_requests().await.unwrap_or_default();
    assert_eq!(
        requests[0]
            .headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok()),
        Some(octo_user_agent::value())
    );
}

#[tokio::test]
async fn lookup_release_server_error_is_null_and_not_remembered() {
    let (client, server) = client(ResponseTemplate::new(503)).await;

    assert!(
        client
            .lookup_release("r-nato")
            .await
            .expect("no timeout")
            .is_none()
    );
    assert!(
        client
            .lookup_release("r-nato")
            .await
            .expect("no timeout")
            .is_none()
    );
    assert_eq!(calls(&server).await.len(), 2);
}

#[tokio::test]
async fn search_recordings_is_remembered_for_the_same_song() {
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(r#"{"recordings": []}"#)).await;

    let first = client
        .search_recordings("Portishead", "Glory Box (Live)", 300)
        .await
        .expect("no timeout");
    let second = client
        .search_recordings("Portishead", "Glory Box (Live)", 300)
        .await
        .expect("no timeout");

    assert!(first.is_some());
    assert!(second.is_some());
    assert_eq!(calls(&server).await.len(), 1);
}

/// The second request waits out the one-a-second gap.
#[tokio::test]
async fn requests_are_spaced_a_second_apart() {
    let (client, _server) =
        client(ResponseTemplate::new(200).set_body_string(r#"{"isrcs": ["GBUM71029604"]}"#)).await;

    let start = Instant::now();
    assert_eq!(
        client.fetch_isrcs("rec-1").await.expect("no timeout"),
        Some(vec!["GBUM71029604".to_string()])
    );
    client.fetch_isrcs("rec-2").await.expect("no timeout");
    assert!(Instant::now() - start >= Duration::from_millis(1100));
}

// ---- Where an artist is from, on the background lane ----------------------------------------

const ROSALIA: &str =
    r#"{"id":"a-rosalia","name":"Rosalía","country":"ES","area":{"name":"Spain","iso-3166-1-codes":["ES"]}}"#;

#[tokio::test]
async fn an_artist_lookup_reads_the_country_and_remembers_it() {
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(ROSALIA)).await;

    let first = client.artist_country("A-Rosalia").await.expect("no timeout");
    let second = client.artist_country("a-rosalia").await.expect("no timeout");

    assert_eq!(first.as_deref(), Some("ES"));
    assert_eq!(second.as_deref(), Some("ES"));
    let calls = calls(&server).await;
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].ends_with("/ws/2/artist/A-Rosalia?fmt=json"),
        "{}",
        calls[0]
    );
}

#[tokio::test]
async fn an_artist_search_that_could_not_be_asked_is_none_and_not_remembered() {
    let (client, server) = client(ResponseTemplate::new(503)).await;

    assert_eq!(
        client.search_artist_country("Rosalía").await.expect("no timeout"),
        None
    );
    assert_eq!(
        client.search_artist_country("Rosalía").await.expect("no timeout"),
        None
    );

    let calls = calls(&server).await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls[0].contains("/ws/2/artist/?query=artist%3A%22Rosal"),
        "{}",
        calls[0]
    );
}

#[tokio::test]
async fn background_lookups_step_aside_so_a_download_check_waits_one_gap_at_most() {
    let (client, _server) = client(ResponseTemplate::new(200).set_body_string(ROSALIA)).await;
    let client = Arc::new(client);
    let background = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            for i in 0..20 {
                let _ = client.artist_country(&format!("artist-{i}")).await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A download being verified asks three questions in a row.
    let started = std::time::Instant::now();
    client.fetch_isrcs("rec-1").await.expect("no timeout");
    let first = started.elapsed();
    client.fetch_isrcs("rec-2").await.expect("no timeout");
    client.fetch_isrcs("rec-3").await.expect("no timeout");
    let all = started.elapsed();
    background.abort();

    let gap = MusicBrainzClient::MINIMUM_GAP;
    assert!(first < gap + Duration::from_millis(400), "first {first:?}");
    // One gap behind the background's last call, then one gap each: never behind its queue.
    assert!(all < gap * 3 + Duration::from_millis(900), "all {all:?}");
}

// ---- artists by name, and recording credits ------------------------------------------------

#[tokio::test]
async fn find_artists_named_asks_once_and_remembers_the_answer() {
    let body = r#"{"artists":[{"id":"a1","name":"Earth, Wind & Fire"},{"id":"a2","name":"Earth, Wind & Fire Experience"}]}"#;
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(body)).await;

    assert!(client.known_artists_named("Earth, Wind & Fire").is_none());
    let first = client
        .find_artists_named("Earth, Wind & Fire")
        .await
        .expect("no timeout")
        .expect("asked");
    let second = client
        .find_artists_named("EARTH, WIND & FIRE")
        .await
        .expect("no timeout")
        .expect("asked");

    assert_eq!(first.len(), 1);
    assert_eq!(second, first);
    assert_eq!(calls(&server).await.len(), 1);
    assert!(client.known_artists_named("earth, wind & fire").is_some());
}

/// A failed request is "could not ask", never "no such artist", and is not remembered.
#[tokio::test]
async fn find_artists_named_failure_is_none_and_not_remembered() {
    let (client, _server) = client(ResponseTemplate::new(503)).await;

    assert!(
        client
            .find_artists_named("Bizarrap")
            .await
            .expect("no timeout")
            .is_none()
    );
    assert!(client.known_artists_named("Bizarrap").is_none());
}

#[tokio::test]
async fn recording_credits_answer_every_id_in_one_search() {
    let body = r#"{"recordings":[{"id":"11111111-2222-3333-4444-555555555555","artist-credit":[{"name":"Bizarrap","joinphrase":", "},{"name":"Rauw Alejandro"}]}]}"#;
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(body)).await;
    let ids = vec![
        "11111111-2222-3333-4444-555555555555".to_string(),
        "99999999-2222-3333-4444-555555555555".to_string(),
    ];

    let credits = client
        .recording_credits(&ids)
        .await
        .expect("no timeout")
        .expect("asked");
    let again = client
        .recording_credits(&ids)
        .await
        .expect("no timeout")
        .expect("asked");

    assert_eq!(credits[&ids[0]].len(), 2);
    assert_eq!(credits[&ids[0]][1].join_phrase, "");
    assert!(credits[&ids[1]].is_empty());
    assert_eq!(again, credits);
    assert_eq!(calls(&server).await.len(), 1);
}

#[test]
fn the_kept_answers_are_dropped_before_they_outgrow_their_bound() {
    let mut map: HashMap<String, u32> = (0..3).map(|i| (i.to_string(), i)).collect();
    make_room(&mut map, 1, 4);
    assert_eq!(map.len(), 3, "room for one more");
    make_room(&mut map, 2, 4);
    assert!(map.is_empty(), "no room for two: the old answers go");
    assert_eq!(KNOWN_MAX, 10_000);
}

// ---- codes ---------------------------------------------------------------------------------

fn recorded(name: &str) -> String {
    std::fs::read_to_string(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/musicbrainz/").to_owned() + name,
    )
    .expect("a recorded MusicBrainz answer")
}

fn json_answer(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "application/json")
}

/// A server answering the search by code and the code lookup for one code.
async fn code_server(
    code: &str,
    search: ResponseTemplate,
    lookup: ResponseTemplate,
) -> (MusicBrainzClient, MockServer) {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/recording"))
        .and(query_param("query", format!("isrc:{code}")))
        .respond_with(search)
        .mount(&server)
        .await;
    Mock::given(path(format!("/ws/2/isrc/{code}")))
        .respond_with(lookup)
        .mount(&server)
        .await;
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    (MusicBrainzClient::with_base_url(base), server)
}

fn ids(doc: &serde_json::Value) -> Vec<String> {
    doc["recordings"]
        .as_array()
        .expect("recordings")
        .iter()
        .map(|r| r["id"].as_str().expect("an id").to_string())
        .collect()
}

#[tokio::test]
async fn lookup_isrc_asks_a_search_by_code_and_reads_releases_and_their_groups() {
    let (client, server) = code_server(
        "GBA077700130",
        json_answer(recorded("isrc-search-GBA077700130.json")),
        ResponseTemplate::new(500),
    )
    .await;

    let IsrcLookup::Found(doc) = client.lookup_isrc("gb-a07-77-00130").await.expect("no timeout") else {
        panic!("found");
    };
    assert_eq!(doc["isrc"], "GBA077700130");
    assert_eq!(doc["recordings"].as_array().map(Vec::len), Some(3));
    let candidates = octo_core::tagging::candidate_sources::CandidateSources::from_isrc_lookup(&doc);
    assert!(
        candidates
            .iter()
            .any(|c| c.release_group_id.is_some() && c.primary_type.is_some() && c.track_number.is_some()),
        "{candidates:?}"
    );
    // Remembered: a second ask goes nowhere.
    client.lookup_isrc("GBA077700130").await.expect("no timeout");
    let asked = calls(&server).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].ends_with("/ws/2/recording?query=isrc:GBA077700130&limit=100&fmt=json"),
        "{asked:?}"
    );
    assert!(!asked[0].contains("release-groups"));
}

#[tokio::test]
async fn lookup_isrc_leaves_out_recordings_the_search_lists_without_the_code() {
    let answer = serde_json::json!({"recordings": [
        {"id": "with", "title": "Song", "isrcs": ["GBA077700130"]},
        {"id": "without", "title": "Song", "isrcs": ["USXXX0000001"]},
        {"id": "none", "title": "Song"}
    ]});
    let (client, _server) = code_server(
        "GBA077700130",
        json_answer(answer.to_string()),
        ResponseTemplate::new(500),
    )
    .await;
    let IsrcLookup::Found(doc) = client.lookup_isrc("GBA077700130").await.expect("no timeout") else {
        panic!("found");
    };
    assert_eq!(ids(&doc), ["with"]);
}

#[tokio::test]
async fn the_tagger_asks_a_code_once_and_a_code_nobody_knows_is_not_known_and_not_remembered() {
    let (client, server) = code_server(
        "ZZZZZ0000001",
        json_answer(recorded("search-empty.json")),
        ResponseTemplate::new(404).set_body_raw(recorded("isrc-not-found.json"), "application/json"),
    )
    .await;
    assert_eq!(
        client.lookup_isrc("ZZZZZ0000001").await.expect("no timeout"),
        IsrcLookup::NotKnown
    );
    assert_eq!(calls(&server).await.len(), 1, "the tagger asks the search only");
    assert_eq!(
        client.lookup_isrc("ZZZZZ0000001").await.expect("no timeout"),
        IsrcLookup::NotKnown
    );
    assert_eq!(calls(&server).await.len(), 2, "not known is not remembered");
}

#[tokio::test]
async fn a_code_answer_keeps_at_most_25_releases_per_recording_and_the_same_candidates() {
    let raw: serde_json::Value =
        serde_json::from_str(&recorded("isrc-search-USSM16401419.json")).expect("JSON");
    assert!(
        raw["recordings"][0]["releases"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0)
            > 25
    );
    let (client, _server) = code_server(
        "USSM16401419",
        json_answer(recorded("isrc-search-USSM16401419.json")),
        ResponseTemplate::new(500),
    )
    .await;
    let IsrcLookup::Found(doc) = client.lookup_isrc("USSM16401419").await.expect("no timeout") else {
        panic!("found");
    };
    for recording in doc["recordings"].as_array().expect("recordings") {
        assert!(recording["releases"].as_array().map(Vec::len).unwrap_or(0) <= 25);
    }
    let mut whole = raw.clone();
    whole
        .as_object_mut()
        .expect("an object")
        .insert("isrc".into(), serde_json::Value::String("USSM16401419".into()));
    use octo_core::tagging::candidate_sources::CandidateSources;
    assert_eq!(
        CandidateSources::from_isrc_lookup(&doc),
        CandidateSources::from_isrc_lookup(&whole)
    );
}

#[tokio::test]
async fn a_dj_mix_segment_the_code_lists_is_left_out() {
    let (client, server) = code_server(
        "USSM19803320",
        json_answer(recorded("search-empty.json")),
        json_answer(recorded("isrc-lookup-USSM19803320.json")),
    )
    .await;
    let IsrcLookup::Found(doc) = client
        .isrc_recordings_in_background("USSM19803320")
        .await
        .expect("no timeout")
    else {
        panic!("found");
    };
    assert_eq!(ids(&doc), ["384f304d-5539-4cbf-920b-cfa8e69f795e"]);
    // The code lookup alone: the search is not asked for the matcher.
    let asked = calls(&server).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].ends_with("/ws/2/isrc/USSM19803320?inc=artist-credits&fmt=json"),
        "{asked:?}"
    );
}

#[test]
fn a_dj_mix_segment_is_read_however_its_hyphen_is_written() {
    let said = |text: &str| serde_json::json!({ "disambiguation": text });
    for segment in [
        "part of \u{201c}NOW 80s\u{201d} DJ\u{2010}mix",
        "part of X DJ-mix",
        "part of X DJ mix",
        "dj mix",
    ] {
        assert!(is_dj_mix_segment(&said(segment)), "{segment}");
    }
    for take in [
        "2015 stereo mix",
        "remix",
        "original acoustic version, stereo mix",
        "",
    ] {
        assert!(!is_dj_mix_segment(&said(take)), "{take}");
    }
}

#[tokio::test]
async fn the_matcher_gets_every_recording_the_code_lookup_lists() {
    let lookup = serde_json::json!({"isrc": "GBA077700130", "recordings": [
        {"id": "a", "title": "Song"},
        {"id": "b", "title": "Song"}
    ]});
    let (client, server) = code_server(
        "GBA077700130",
        ResponseTemplate::new(500),
        json_answer(lookup.to_string()),
    )
    .await;
    let IsrcLookup::Found(doc) = client
        .isrc_recordings_in_background("GBA077700130")
        .await
        .expect("no timeout")
    else {
        panic!("found");
    };
    assert_eq!(ids(&doc), ["a", "b"]);
    // Remembered: asked once.
    client
        .isrc_recordings_in_background("GBA077700130")
        .await
        .expect("no timeout");
    let asked = calls(&server).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].ends_with("/ws/2/isrc/GBA077700130?inc=artist-credits&fmt=json"),
        "{asked:?}"
    );
}

#[tokio::test]
async fn the_matchers_code_lookup_tells_each_kind_of_answer() {
    let (busy, _a) = code_server(
        "GBA077700130",
        ResponseTemplate::new(500),
        ResponseTemplate::new(503),
    )
    .await;
    assert_eq!(
        busy.isrc_recordings_in_background("GBA077700130")
            .await
            .expect("no timeout"),
        IsrcLookup::Unanswered
    );
    let (refused, _b) = code_server(
        "GBA077700130",
        ResponseTemplate::new(500),
        ResponseTemplate::new(400).set_body_raw(recorded("isrc-refused.json"), "application/json"),
    )
    .await;
    assert_eq!(
        refused
            .isrc_recordings_in_background("GBA077700130")
            .await
            .expect("no timeout"),
        IsrcLookup::Refused
    );
    let (unknown, _c) = code_server(
        "ZZZZZ0000001",
        ResponseTemplate::new(500),
        ResponseTemplate::new(404).set_body_raw(recorded("isrc-not-found.json"), "application/json"),
    )
    .await;
    assert_eq!(
        unknown
            .isrc_recordings_in_background("ZZZZZ0000001")
            .await
            .expect("no timeout"),
        IsrcLookup::NotKnown
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_question_musicbrainz_refuses_is_refused_and_logged_as_a_warning() {
    let (logs, _guard) = crate::services::test_support::LogCapture::start();
    let (client, server) = code_server(
        "GBA077700130",
        ResponseTemplate::new(400).set_body_raw(recorded("isrc-refused.json"), "application/json"),
        ResponseTemplate::new(500),
    )
    .await;
    assert_eq!(
        client.lookup_isrc("GBA077700130").await.expect("no timeout"),
        IsrcLookup::Refused
    );
    assert_eq!(calls(&server).await.len(), 1);
    let warnings = logs.at(tracing::Level::WARN);
    assert!(
        warnings
            .iter()
            .any(|line| line.contains("refused the code search question")
                && line.contains("not a valid inc parameter")),
        "{warnings:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn an_id_musicbrainz_calls_invalid_is_nothing_and_never_warned() {
    let (logs, _guard) = crate::services::test_support::LogCapture::start();
    let (client, _server) = client(
        ResponseTemplate::new(400).set_body_raw(recorded("release-invalid-mbid.json"), "application/json"),
    )
    .await;
    assert!(
        client
            .lookup_release("not-an-mbid")
            .await
            .expect("no timeout")
            .is_none()
    );
    assert!(
        logs.at(tracing::Level::WARN).is_empty(),
        "{:?}",
        logs.at(tracing::Level::WARN)
    );
}

#[tokio::test]
async fn a_busy_musicbrainz_is_unanswered_and_asked_again_next_time() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/recording"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/recording"))
        .respond_with(json_answer(recorded("isrc-search-GBA077700130.json")))
        .mount(&server)
        .await;
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    let client = MusicBrainzClient::with_base_url(base);
    assert_eq!(
        client.lookup_isrc("GBA077700130").await.expect("no timeout"),
        IsrcLookup::Unanswered
    );
    assert!(matches!(
        client.lookup_isrc("GBA077700130").await.expect("no timeout"),
        IsrcLookup::Found(_)
    ));
}

#[tokio::test]
async fn the_matchers_code_questions_step_aside_so_a_download_check_waits_one_gap_at_most() {
    let (client, _server) = client(json_answer(recorded("search-empty.json"))).await;
    let client = Arc::new(client);
    // A download check has just asked: the gate's last call is a foreground one.
    client
        .fetch_isrcs("11111111-1111-4111-8111-111111111111")
        .await
        .expect("no timeout");
    let background = {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            for i in 0..20 {
                let _ = client
                    .isrc_recordings_in_background(&format!("ZZZZZ00000{i:02}"))
                    .await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = std::time::Instant::now();
    client
        .fetch_isrcs("22222222-2222-4222-8222-222222222222")
        .await
        .expect("no timeout");
    let waited = started.elapsed();
    background.abort();

    let gap = MusicBrainzClient::MINIMUM_GAP;
    assert!(waited < gap + Duration::from_millis(400), "waited {waited:?}");
}

#[tokio::test]
async fn the_tagger_hears_each_kind_of_code_answer() {
    use octo_core::tagging::ReleaseLookup;

    let (busy, _a) = code_server(
        "GBA077700130",
        ResponseTemplate::new(503),
        ResponseTemplate::new(500),
    )
    .await;
    assert!(ReleaseLookup::lookup_isrc(&busy, "GBA077700130").await.is_err());

    let (refused, _b) = code_server(
        "GBA077700130",
        ResponseTemplate::new(400).set_body_raw(recorded("isrc-refused.json"), "application/json"),
        ResponseTemplate::new(500),
    )
    .await;
    assert!(
        ReleaseLookup::lookup_isrc(&refused, "GBA077700130")
            .await
            .is_err()
    );

    let (unknown, server) = code_server(
        "ZZZZZ0000001",
        json_answer(recorded("search-empty.json")),
        ResponseTemplate::new(500),
    )
    .await;
    assert_eq!(
        ReleaseLookup::lookup_isrc(&unknown, "ZZZZZ0000001")
            .await
            .expect("an answer"),
        None
    );
    assert_eq!(calls(&server).await.len(), 1);

    let (known, _c) = code_server(
        "GBA077700130",
        json_answer(recorded("isrc-search-GBA077700130.json")),
        ResponseTemplate::new(500),
    )
    .await;
    assert!(
        ReleaseLookup::lookup_isrc(&known, "GBA077700130")
            .await
            .expect("an answer")
            .is_some()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn each_kind_of_answer_is_read_and_only_a_refused_question_is_warned() {
    let (logs, _guard) = crate::services::test_support::LogCapture::start();
    let cases: [(ResponseTemplate, &str); 7] = [
        (
            ResponseTemplate::new(404).set_body_raw(recorded("isrc-not-found.json"), "application/json"),
            "not known",
        ),
        (
            ResponseTemplate::new(400)
                .set_body_raw(recorded("release-invalid-mbid.json"), "application/json"),
            "not known",
        ),
        (ResponseTemplate::new(429), "busy"),
        (
            ResponseTemplate::new(400).set_body_raw(recorded("isrc-refused.json"), "application/json"),
            "refused",
        ),
        (ResponseTemplate::new(500), "busy"),
        (
            ResponseTemplate::new(200).set_body_raw("<html>not json</html>", "text/html"),
            "busy",
        ),
        (json_answer(recorded("search-empty.json")), "answer"),
    ];
    for (answer, expected) in cases {
        let (client, _server) = client(answer).await;
        let asked = client
            .ask(
                "recording?query=isrc:GBA077700130&limit=100&fmt=json",
                "code search",
            )
            .await
            .expect("no timeout");
        let kind = match asked {
            Asked::Answer(_) => "answer",
            Asked::NotKnown => "not known",
            Asked::Refused => "refused",
            Asked::Busy { .. } => "busy",
            Asked::GaveUp => "gave up",
        };
        assert_eq!(kind, expected);
    }
    assert_eq!(
        logs.at(tracing::Level::WARN).len(),
        1,
        "{:?}",
        logs.at(tracing::Level::WARN)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_lookup_by_an_id_that_is_not_a_musicbrainz_id_is_nothing_whatever_musicbrainz_says() {
    let (logs, _guard) = crate::services::test_support::LogCapture::start();
    let (client, _server) = client(
        ResponseTemplate::new(400)
            .set_body_raw(r#"{"error":"Something else entirely."}"#, "application/json"),
    )
    .await;
    assert!(
        client
            .lookup_release("not-an-mbid")
            .await
            .expect("no timeout")
            .is_none()
    );
    assert!(asks_by_a_non_mbid("release/not-an-mbid?inc=labels&fmt=json"));
    assert!(!asks_by_a_non_mbid(
        "release/5e5c5a1c-b4fc-4ba2-9d1e-5f0e1bd1b9a2?inc=labels&fmt=json"
    ));
    assert!(!asks_by_a_non_mbid(
        "recording?query=isrc:GBA077700130&limit=100&fmt=json"
    ));
    assert!(!asks_by_a_non_mbid(
        "isrc/GBA077700130?inc=artist-credits&fmt=json"
    ));
    assert!(
        logs.at(tracing::Level::WARN).is_empty(),
        "{:?}",
        logs.at(tracing::Level::WARN)
    );
}

#[tokio::test]
async fn a_big_code_answer_keeps_25_releases_a_recording_and_drops_its_dj_mix_segment() {
    let raw: serde_json::Value =
        serde_json::from_str(&recorded("isrc-search-USSM19803320.json")).expect("JSON");
    let (client, _server) = code_server(
        "USSM19803320",
        json_answer(recorded("isrc-search-USSM19803320.json")),
        ResponseTemplate::new(500),
    )
    .await;
    let IsrcLookup::Found(doc) = client.lookup_isrc("USSM19803320").await.expect("no timeout") else {
        panic!("found");
    };
    assert_eq!(ids(&doc), ["384f304d-5539-4cbf-920b-cfa8e69f795e"]);
    assert_eq!(
        doc["recordings"][0]["releases"].as_array().map(Vec::len),
        Some(25)
    );

    // The candidates are those of the whole answer without the segment: the reader takes 25.
    let mut whole = raw.clone();
    let recordings = whole["recordings"].as_array_mut().expect("recordings");
    recordings.retain(|r| r["id"] != "4f6bae05-b451-4117-8703-f4fffa07322c");
    whole
        .as_object_mut()
        .expect("an object")
        .insert("isrc".into(), serde_json::Value::String("USSM19803320".into()));
    use octo_core::tagging::candidate_sources::CandidateSources;
    assert_eq!(
        CandidateSources::from_isrc_lookup(&doc),
        CandidateSources::from_isrc_lookup(&whole)
    );
}

// ---- the heart lane, the re-asker and a heart's questions -----------------------------------

/// The gap the lane tests keep between calls, and their background step-back.
const QUICK: Duration = Duration::from_millis(50);

/// The request timeout of a test that waits for its answers: only a hang reaches it.
const PATIENT: Duration = Duration::from_secs(60);

const YESTERDAY_CODE: &str = "GBAYE0601477";
const YESTERDAY_CODE_LOOKUP: &str = "isrc/GBAYE0601477?inc=artist-credits&fmt=json";
const YESTERDAY_1987: &str = "c05194a3-f6f0-4f52-b78a-13fb5580bc0f";
const HELP_GROUP: &str = "0d44e1cb-c6e0-3453-8b68-4d2082f05421";
const A_DOWNLOAD_CHECK: &str = "recording/11111111-1111-4111-8111-111111111111?inc=isrcs&fmt=json";

/// A client on `server` with a short gap and step-back, so the lanes' turns take milliseconds.
pub(crate) fn quick(server: &MockServer, timeout: Duration) -> MusicBrainzClient {
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    MusicBrainzClient::with_base_url(base).with_pace(QUICK, timeout, QUICK)
}

pub(crate) fn heart_album(folder: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../octo-core/tests/fixtures/heart_album")
        .join(folder)
}

pub(crate) fn recorded_folder(folder: &str) -> Arc<RecordedAnswers> {
    Arc::new(RecordedAnswers::open(&heart_album(folder)).expect("the folder's urls.tsv reads"))
}

/// Yesterday's code lookup, as MusicBrainz answered it.
fn yesterday_code() -> String {
    std::fs::read_to_string(heart_album("rows/beatles-yesterday_a0/isrc-lookup.json"))
        .expect("the recorded code lookup")
}

/// The question a request asked: its address after the base, with its query.
fn question_of(request: &wiremock::Request) -> String {
    let path = request.url.path();
    let path = path.strip_prefix("/ws/2/").unwrap_or(path);
    match request.url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    }
}

async fn asked(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(question_of)
        .collect()
}

/// Waits until the server has received `count` requests.
async fn until_received(server: &MockServer, count: usize) {
    for _ in 0..12_000 {
        if calls(server).await.len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the server never received {count} requests");
}

/// Moves this test's clock past `timeout`, so every request now on its way times out at once, as
/// it would had the server stayed silent that long.
async fn run_out(timeout: Duration) {
    tokio::time::pause();
    tokio::time::advance(timeout + Duration::from_secs(1)).await;
    tokio::time::resume();
}

/// Serves recorded answers by their exact question: a 404 for one recorded as answered 404, a
/// 500 for any question the folder never recorded.
pub(crate) struct Recorded(pub(crate) Arc<RecordedAnswers>);

impl Respond for Recorded {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        match self.0.get(&question_of(request)) {
            Some(RecordedAnswer::Found(doc)) => ResponseTemplate::new(200).set_body_json(doc),
            Some(RecordedAnswer::NotFound) => ResponseTemplate::new(404),
            None => ResponseTemplate::new(500),
        }
    }
}

/// Deezer's side of a heart's questions, answered from the recorded Deezer answers: a question
/// they do not hold fails the test.
pub(crate) struct RecordedCatalog {
    answers: RecordedAnswers,
    asked: Mutex<usize>,
}

impl RecordedCatalog {
    pub(crate) fn open() -> Arc<RecordedCatalog> {
        Arc::new(RecordedCatalog {
            answers: RecordedAnswers::open(&heart_album("deezer")).expect("the Deezer urls.tsv reads"),
            asked: Mutex::new(0),
        })
    }

    fn answer(&self, question: &str) -> Option<Value> {
        match self.answers.answer(question) {
            RecordedAnswer::Found(doc) => Some(doc),
            RecordedAnswer::NotFound => None,
        }
    }

    /// How many questions a heart asked it.
    fn asked(&self) -> usize {
        *self.asked.lock()
    }
}

#[async_trait::async_trait]
impl CatalogQuestions for RecordedCatalog {
    async fn album_search(
        &self,
        artist: &str,
        album: &str,
        _lane: Lane,
    ) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        *self.asked.lock() += 1;
        match release::deezer_album_search_url(artist, album).and_then(|question| self.answer(&question)) {
            Some(doc) => DeezerAsked::Answer(release::read_album_search(&doc)),
            None => DeezerAsked::NoData,
        }
    }

    async fn album(&self, album_id: &str, _lane: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        *self.asked.lock() += 1;
        let album = self
            .answer(&release::deezer_album_url(album_id))
            .and_then(|doc| release::read_catalog_album(&doc));
        let tracks = self
            .answer(&release::deezer_album_tracks_url(album_id))
            .map(|doc| release::read_catalog_tracks(&doc))
            .unwrap_or_default();
        match album {
            Some(album) => DeezerAsked::Answer((album, tracks)),
            None => DeezerAsked::NoData,
        }
    }
}

/// A wake that sends how a held question ended.
fn wake_into(sender: &mpsc::UnboundedSender<ReAsked>) -> Box<dyn FnOnce(ReAsked) + Send> {
    let sender = sender.clone();
    Box::new(move |how: ReAsked| {
        let _ = sender.send(how);
    })
}

/// How a held question ended, within a few seconds.
async fn ending(ended: &mut mpsc::UnboundedReceiver<ReAsked>) -> ReAsked {
    tokio::time::timeout(Duration::from_secs(8), ended.recv())
        .await
        .expect("the held question ended in time")
        .expect("an ending")
}

#[tokio::test]
async fn yesterday_from_help_through_the_whole_sequence_gives_help() {
    let answers = recorded_folder("rows/beatles-yesterday_a0");
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(Recorded(Arc::clone(&answers)))
        .mount(&server)
        .await;
    let catalog = RecordedCatalog::open();
    let listing = catalog
        .answer(&release::deezer_album_tracks_url("12047944"))
        .map(|doc| release::read_catalog_tracks(&doc))
        .unwrap_or_default();
    let questions = HeartQuestions::new(Arc::new(quick(&server, PATIENT)), catalog.clone(), Lane::Heart);
    let song = HeartSong {
        artist: "The Beatles".into(),
        title: "Yesterday (Remastered 2009)".into(),
        album: "Help! (Remastered 2009)".into(),
        disc: Some(1),
        position: Some(13),
        total_tracks: Some(14),
        isrc: YESTERDAY_CODE.into(),
        seconds: 123,
        explicit: listing
            .iter()
            .find(|track| track.id == "116348366")
            .and_then(|track| track.explicit),
    };

    let identity = questions
        .identity(&song, Some("12047944"))
        .await
        .expect("answered");
    let walk = questions.walk(&song, &identity).await.expect("answered");

    assert_eq!(identity.listened_group.as_deref(), Some(HELP_GROUP));
    assert_eq!(walk.first().map(String::as_str), Some(HELP_GROUP));
    // Every recorded question was asked once, and nothing else.
    let unasked: Vec<&str> = answers
        .unasked()
        .iter()
        .map(|line| line.question.as_str())
        .collect();
    assert!(unasked.is_empty(), "{unasked:?}");
    let sent = asked(&server).await;
    assert_eq!(sent.len(), answers.questions().len(), "{sent:?}");

    // Asked again, every answer comes from a heart's rows and the code's own entry.
    let deezer_asked = catalog.asked();
    assert_eq!(
        questions.identity(&song, Some("12047944")).await,
        Ok(identity.clone())
    );
    assert_eq!(questions.walk(&song, &identity).await, Ok(walk));
    assert_eq!(asked(&server).await.len(), sent.len());
    assert_eq!(catalog.asked(), deezer_asked);
}

#[tokio::test]
async fn a_song_with_no_album_takes_the_walks_first_pick_once_its_carriers_are_kept() {
    for (folder, artist, title, code, seconds, group, album) in [
        (
            "rows/beatles-yesterday_1",
            "The Beatles",
            "Yesterday (Remastered 2009)",
            YESTERDAY_CODE,
            123,
            HELP_GROUP,
            "Help!",
        ),
        (
            "rows/celine-my-heart-will-go-on_0",
            "Céline Dion",
            "My Heart Will Go On (Love Theme from \"Titanic\")",
            "CAC229700120",
            280,
            "d90d5240-d510-3d82-95ba-13c6624ea28c",
            "Let’s Talk About Love",
        ),
    ] {
        let server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(Recorded(recorded_folder(folder)))
            .mount(&server)
            .await;
        let client = Arc::new(quick(&server, PATIENT));
        let background = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Background);
        let song = HeartSong {
            artist: artist.into(),
            title: title.into(),
            isrc: code.into(),
            seconds,
            ..Default::default()
        };

        // Nothing kept: no pick, and only the code lookup was asked.
        assert_eq!(background.no_album_pick(&song).await, None, "{folder}");
        let sent = asked(&server).await;
        assert!(
            sent.iter().all(|question| question.starts_with("isrc/")),
            "{sent:?}"
        );

        // A heart's walk keeps the carriers and the artist's country.
        let heart = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);
        let codes = heart.code_recordings(code).await.expect("answered");
        let identity = release::identify(&song, &codes, None, None);
        let walk = heart.walk(&song, &identity).await.expect("answered");
        let before = asked(&server).await.len();

        let pick = background.no_album_pick(&song).await;

        assert_eq!(pick, Some((group.to_string(), album.to_string())), "{folder}");
        assert_eq!(walk.first().map(String::as_str), Some(group), "{folder}");
        let after = asked(&server).await;
        assert!(
            after[before..]
                .iter()
                .all(|question| question.starts_with("isrc/")),
            "{after:?}"
        );
    }
}

#[tokio::test]
async fn a_heart_question_answered_503_is_asked_again_and_answered() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    let client = quick(&server, PATIENT);

    let IsrcLookup::Found(doc) = client
        .isrc_recordings_for_heart(YESTERDAY_CODE)
        .await
        .expect("no timeout")
    else {
        panic!("found");
    };
    assert_eq!(ids(&doc), [YESTERDAY_1987]);
    assert_eq!(calls(&server).await.len(), 2);
}

#[tokio::test]
async fn four_503s_are_busy_name_the_question_and_leave_nothing_kept() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(4)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    let questions = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);

    assert_eq!(
        questions.code_recordings(YESTERDAY_CODE).await,
        Err(HeartBusy::MusicBrainz(YESTERDAY_CODE_LOOKUP.to_string()))
    );
    assert_eq!(calls(&server).await.len(), 4, "the question and three retries");
    // Nothing was kept: the next ask goes to MusicBrainz, which answers now.
    let IsrcLookup::Found(doc) = client
        .isrc_recordings_for_heart(YESTERDAY_CODE)
        .await
        .expect("no timeout")
    else {
        panic!("found");
    };
    assert_eq!(ids(&doc), [YESTERDAY_1987]);
    assert_eq!(calls(&server).await.len(), 5);
}

#[tokio::test]
async fn a_retry_after_of_30_seconds_is_busy_at_once_and_the_re_asker_waits_for_it() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "30"))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));

    let started = std::time::Instant::now();
    assert_eq!(
        client
            .isrc_recordings_for_heart(YESTERDAY_CODE)
            .await
            .expect("no timeout"),
        IsrcLookup::Unanswered
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(calls(&server).await.len(), 1, "never asked again");
    // While it runs, a heart's question is busy without being sent, and a held one waits.
    assert_eq!(
        client.current_recording(YESTERDAY_1987).await,
        MusicBrainzFact::Busy
    );
    let (woke, mut ended) = mpsc::unbounded_channel();
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&woke));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(calls(&server).await.len(), 1);
    assert!(ended.try_recv().is_err());
}

#[tokio::test]
async fn the_re_asker_waits_out_a_short_retry_after_and_hands_its_answer_on() {
    let probe = recorded_folder("c4-probe");
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(Recorded(Arc::clone(&probe)))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));

    let (woke, mut ended) = mpsc::unbounded_channel();
    let started = std::time::Instant::now();
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&woke));
    assert_eq!(ending(&mut ended).await, ReAsked::Answered);
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    // The held question's answer is the next ask's: nothing more is sent.
    let before = calls(&server).await.len();
    let IsrcLookup::Found(doc) = client
        .isrc_recordings_for_heart(YESTERDAY_CODE)
        .await
        .expect("no timeout")
    else {
        panic!("found");
    };
    assert_eq!(ids(&doc), [YESTERDAY_1987]);
    assert_eq!(calls(&server).await.len(), before);
}

#[tokio::test]
async fn a_code_musicbrainz_does_not_know_gives_no_identity_and_no_retry() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/ZZZZZ0000001"))
        .respond_with(
            ResponseTemplate::new(404).set_body_raw(recorded("isrc-not-found.json"), "application/json"),
        )
        .mount(&server)
        .await;
    let questions = HeartQuestions::new(
        Arc::new(quick(&server, PATIENT)),
        RecordedCatalog::open(),
        Lane::Heart,
    );
    let song = HeartSong {
        artist: "The Beatles".into(),
        title: "Yesterday".into(),
        isrc: "ZZZZZ0000001".into(),
        ..HeartSong::default()
    };

    let identity = questions
        .identity(&song, None)
        .await
        .expect("answered, never busy");
    assert!(identity.recordings.is_empty(), "{identity:?}");
    assert_eq!(identity.listened_group, None);
    assert!(
        identity.isrc_unlisted,
        "a 404 says MusicBrainz files no recording under the code"
    );
    // A 404 is an answer; with no recording kept, the search by the artist's name runs once.
    assert_eq!(
        asked(&server).await,
        [
            "isrc/ZZZZZ0000001?inc=artist-credits&fmt=json".to_string(),
            release::asked_artists_url("The Beatles").expect("a name"),
        ]
    );
}

#[tokio::test]
async fn a_refused_code_question_is_refused_once_and_never_held() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(400).set_body_raw(recorded("isrc-refused.json"), "application/json"),
        )
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));

    assert_eq!(
        client
            .isrc_recordings_for_heart("GBA077700130")
            .await
            .expect("no timeout"),
        IsrcLookup::Refused
    );
    assert_eq!(
        calls(&server).await.len(),
        1,
        "a refused question is not asked again"
    );
    let questions = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);
    assert_eq!(questions.code_recordings("GBA077700130").await, Ok(Vec::new()));
    assert_eq!(
        client.isrc_songs_for_heart("GBA077700130").await,
        MusicBrainzFact::NotKnown
    );
    assert_eq!(calls(&server).await.len(), 3);
}

#[tokio::test]
async fn a_heart_and_an_import_asking_one_code_share_one_question() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()).set_delay(Duration::from_millis(300)))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    let import = crate::services::imports::import_matcher::isrc_recordings_from(Arc::clone(&client));

    let heart = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.isrc_recordings_for_heart(YESTERDAY_CODE).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let imported = import(YESTERDAY_CODE.to_string()).await;
    let hearted = heart.await.expect("the heart's task ends").expect("no timeout");

    let IsrcLookup::Found(doc) = hearted else {
        panic!("found");
    };
    assert_eq!(ids(&doc), [YESTERDAY_1987]);
    let imported: Vec<String> = imported
        .expect("answered")
        .into_iter()
        .map(|recording| recording.id)
        .collect();
    assert_eq!(imported, [YESTERDAY_1987]);
    assert_eq!(calls(&server).await.len(), 1);
}

#[tokio::test]
async fn the_tagger_and_the_matcher_keep_their_lanes_and_only_a_heart_asks_again() {
    for (asker, sent) in [("tagger", 1), ("matcher", 1), ("heart", 4)] {
        let server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let client = quick(&server, PATIENT);
        let lookup = match asker {
            "tagger" => client.lookup_isrc("GBA077700130").await,
            "matcher" => client.isrc_recordings_in_background("GBA077700130").await,
            _ => client.isrc_recordings_for_heart("GBA077700130").await,
        };
        assert_eq!(lookup.expect("no timeout"), IsrcLookup::Unanswered, "{asker}");
        assert_eq!(calls(&server).await.len(), sent, "{asker}");
    }
}

#[tokio::test]
async fn a_carriers_page_that_timed_out_is_asked_again_in_pages_of_25() {
    let pages = recorded_folder("c4-timeout-retry");
    let server = MockServer::builder().start().await;
    Mock::given(query_param("limit", "100"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("{}")
                .set_delay(PATIENT * 10),
        )
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(Recorded(Arc::clone(&pages)))
        .mount(&server)
        .await;
    let questions = HeartQuestions::new(
        Arc::new(quick(&server, PATIENT)),
        RecordedCatalog::open(),
        Lane::Heart,
    );

    let (carriers, ()) = tokio::join!(questions.carriers(YESTERDAY_1987), async {
        until_received(&server, 1).await;
        run_out(PATIENT).await;
    });
    let carriers = carriers.expect("answered");

    let whole_page = release::carriers_url(YESTERDAY_1987, 0, release::CARRIERS_PAGE).expect("an id");
    let mut expected = vec![whole_page.clone()];
    expected.extend(pages.questions().iter().map(|line| line.question.clone()));
    assert_eq!(asked(&server).await, expected);
    // The three pages of 25 hold the 66 releases the one page of 100 lists.
    let row = RecordedAnswers::open(&heart_album("rows/beatles-yesterday_a0")).expect("the row reads");
    let RecordedAnswer::Found(doc) = row.answer(&whole_page) else {
        panic!("the page of 100 is recorded");
    };
    let mut wanted: Vec<String> = release::read_carrier_page(&doc)
        .releases
        .into_iter()
        .map(|carrier| carrier.id)
        .collect();
    let mut got: Vec<String> = carriers
        .releases
        .iter()
        .map(|carrier| carrier.id.clone())
        .collect();
    wanted.sort();
    got.sort();
    assert_eq!(got.len(), 66);
    assert_eq!(got, wanted);
}

#[tokio::test]
async fn an_always_failing_page_and_code_lookup_on_an_idle_client_end_after_three_failures() {
    let probe = recorded_folder("c4-probe");
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/artist/89ad4ac3-39f7-470e-963a-56509c546377"))
        .respond_with(Recorded(Arc::clone(&probe)))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    let page = release::carriers_url(YESTERDAY_1987, 0, release::CARRIERS_PAGE).expect("an id");

    let (page_woke, mut page_ended) = mpsc::unbounded_channel();
    let (code_woke, mut code_ended) = mpsc::unbounded_channel();
    client.re_ask(&page, wake_into(&page_woke));
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&code_woke));
    assert_eq!(ending(&mut page_ended).await, ReAsked::GaveUp);
    assert_eq!(ending(&mut code_ended).await, ReAsked::GaveUp);

    let sent = asked(&server).await;
    assert_eq!(sent.iter().filter(|question| **question == page).count(), 3);
    assert_eq!(
        sent.iter()
            .filter(|question| *question == YESTERDAY_CODE_LOOKUP)
            .count(),
        3
    );
    assert!(sent.iter().any(|question| question == PROBE), "{sent:?}");
    // The walk then goes on without the page, and the identity without the code: asked once
    // more, neither is sent.
    let questions = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);
    let carriers = questions.carriers(YESTERDAY_1987).await.expect("not busy");
    assert!(carriers.releases.is_empty());
    assert_eq!(questions.code_recordings(YESTERDAY_CODE).await, Ok(Vec::new()));
    assert_eq!(asked(&server).await.len(), sent.len());
}

/// A file's label question MusicBrainz gave up on answers its next ask as given up, never as an id
/// or a code MusicBrainz knows nothing by, which would name another recording.
#[tokio::test]
async fn a_label_question_given_up_on_is_never_read_as_known_nothing_by() {
    let probe = recorded_folder("c4-probe");
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/artist/89ad4ac3-39f7-470e-963a-56509c546377"))
        .respond_with(Recorded(Arc::clone(&probe)))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    let recording = recording_question(YESTERDAY_1987).expect("an id");

    let (recording_woke, mut recording_ended) = mpsc::unbounded_channel();
    let (code_woke, mut code_ended) = mpsc::unbounded_channel();
    client.re_ask(&recording, wake_into(&recording_woke));
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&code_woke));
    assert_eq!(ending(&mut recording_ended).await, ReAsked::GaveUp);
    assert_eq!(ending(&mut code_ended).await, ReAsked::GaveUp);
    let sent = asked(&server).await.len();

    assert_eq!(
        client.current_recording(YESTERDAY_1987).await,
        MusicBrainzFact::GaveUp
    );
    assert_eq!(
        client.isrc_songs_for_heart(YESTERDAY_CODE).await,
        MusicBrainzFact::GaveUp
    );
    assert_eq!(asked(&server).await.len(), sent, "each answer is the re-asker's");
}

#[tokio::test]
async fn the_probe_asks_musicbrainz_past_its_kept_rows_and_a_failed_probe_keeps_the_hold() {
    let probe = recorded_folder("c4-probe");
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(Recorded(Arc::clone(&probe)))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    // The probe's artist is kept both ways: the day-long artist entry and a heart's rows.
    assert_eq!(
        client
            .artist_country(VARIOUS_ARTISTS_ID)
            .await
            .expect("no timeout"),
        Some(String::new())
    );
    let questions = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);
    assert_eq!(
        questions.home_country(VARIOUS_ARTISTS_ID).await,
        Ok(String::new())
    );
    assert_eq!(calls(&server).await.len(), 2);

    // MusicBrainz now fails every question.
    let (woke, mut ended) = mpsc::unbounded_channel();
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&woke));
    tokio::time::sleep(Duration::from_millis(600)).await;
    let sent = asked(&server).await;
    assert_eq!(
        sent[2..],
        [YESTERDAY_CODE_LOOKUP.to_string(), PROBE.to_string()],
        "the probe went to MusicBrainz"
    );
    assert!(
        ended.try_recv().is_err(),
        "a failed probe keeps the question held"
    );

    // Once MusicBrainz answers another question, the held one is asked again and answered.
    server.reset().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(json_answer(r#"{"isrcs": []}"#.to_string()))
        .mount(&server)
        .await;
    client
        .fetch_isrcs("11111111-1111-4111-8111-111111111111")
        .await
        .expect("no timeout");
    assert_eq!(ending(&mut ended).await, ReAsked::Answered);
}

#[test]
fn the_probe_is_the_recorded_various_artists_question() {
    assert_eq!(
        pure::artist_lookup_url(VARIOUS_ARTISTS_ID).as_deref(),
        Some(PROBE)
    );
    let recorded = recorded_folder("c4-probe");
    let questions: Vec<&str> = recorded
        .questions()
        .iter()
        .map(|line| line.question.as_str())
        .collect();
    assert_eq!(questions, [PROBE]);
}

#[tokio::test]
async fn the_gate_is_free_while_a_heart_question_is_out() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()).set_delay(Duration::from_millis(1500)))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(json_answer(r#"{"isrcs": []}"#.to_string()))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));

    let heart = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.isrc_recordings_for_heart(YESTERDAY_CODE).await })
    };
    until_received(&server, 1).await;
    let started = std::time::Instant::now();
    client
        .fetch_isrcs("11111111-1111-4111-8111-111111111111")
        .await
        .expect("no timeout");
    let waited = started.elapsed();

    assert!(waited < Duration::from_millis(1000), "waited {waited:?}");
    assert!(!heart.is_finished(), "the heart's question is still out");
    let hearted = heart.await.expect("the heart's task ends").expect("no timeout");
    assert!(matches!(hearted, IsrcLookup::Found(_)), "{hearted:?}");
}

#[tokio::test]
async fn a_download_check_queued_during_a_hearts_retries_goes_first() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(json_answer(r#"{"isrcs": []}"#.to_string()))
        .mount(&server)
        .await;
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    let gap = Duration::from_millis(400);
    let client = Arc::new(MusicBrainzClient::with_base_url(base).with_pace(gap, Duration::from_secs(5), gap));

    let heart = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.isrc_recordings_for_heart(YESTERDAY_CODE).await })
    };
    until_received(&server, 1).await;
    client
        .fetch_isrcs("11111111-1111-4111-8111-111111111111")
        .await
        .expect("no timeout");
    let hearted = heart.await.expect("the heart's task ends").expect("no timeout");

    assert!(matches!(hearted, IsrcLookup::Found(_)), "{hearted:?}");
    assert_eq!(
        asked(&server).await,
        [YESTERDAY_CODE_LOOKUP, A_DOWNLOAD_CHECK, YESTERDAY_CODE_LOOKUP]
    );
}

#[tokio::test]
async fn the_background_lane_steps_aside_while_a_heart_question_waits() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string(ROSALIA))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));

    let heart = {
        let client = Arc::clone(&client);
        tokio::spawn(async move { client.isrc_recordings_for_heart(YESTERDAY_CODE).await })
    };
    until_received(&server, 1).await;
    // The heart waits out MusicBrainz's second with the gate free; the background lane still
    // waits for it.
    let country = client.artist_country("a-rosalia").await.expect("no timeout");
    let hearted = heart.await.expect("the heart's task ends").expect("no timeout");

    assert_eq!(country.as_deref(), Some("ES"));
    assert!(matches!(hearted, IsrcLookup::Found(_)), "{hearted:?}");
    assert_eq!(
        asked(&server).await,
        [
            YESTERDAY_CODE_LOOKUP,
            YESTERDAY_CODE_LOOKUP,
            "artist/a-rosalia?fmt=json"
        ]
    );
}

#[tokio::test]
async fn a_merged_recording_answers_with_the_one_it_became_and_is_kept() {
    const MERGED: &str = "6a3e7d5c-0000-4000-8000-000000000001";
    const GONE: &str = "6a3e7d5c-0000-4000-8000-000000000002";
    const BUSY: &str = "6a3e7d5c-0000-4000-8000-000000000003";
    let server = MockServer::builder().start().await;
    Mock::given(path(format!("/ws/2/recording/{MERGED}")))
        .respond_with(json_answer(format!(
            r#"{{"id": "{YESTERDAY_1987}", "title": "Yesterday"}}"#
        )))
        .mount(&server)
        .await;
    Mock::given(path(format!("/ws/2/recording/{GONE}")))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = quick(&server, PATIENT);

    assert_eq!(
        client.current_recording(&MERGED.to_uppercase()).await,
        MusicBrainzFact::Known(YESTERDAY_1987.to_string())
    );
    assert_eq!(
        client.current_recording(MERGED).await,
        MusicBrainzFact::Known(YESTERDAY_1987.to_string())
    );
    assert_eq!(client.current_recording(GONE).await, MusicBrainzFact::NotKnown);
    assert_eq!(
        client.current_recording("not-an-id").await,
        MusicBrainzFact::NotKnown
    );
    assert_eq!(
        asked(&server).await,
        [
            format!("recording/{MERGED}?fmt=json"),
            format!("recording/{GONE}?fmt=json")
        ]
    );
    assert_eq!(client.current_recording(BUSY).await, MusicBrainzFact::Busy);
    assert_eq!(
        calls(&server).await.len(),
        6,
        "a busy one is asked again three times"
    );
}

#[tokio::test]
async fn a_codes_recordings_read_as_answer_recordings() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    let client = quick(&server, PATIENT);

    assert_eq!(
        client.isrc_songs_for_heart("gb-aye-06-01477").await,
        MusicBrainzFact::Known(vec![AnswerRecording {
            id: YESTERDAY_1987.into(),
            title: "Yesterday".into(),
            artists: vec![AnswerArtist {
                id: Some("b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d".into()),
                name: "The Beatles".into(),
            }],
            duration_seconds: Some(125.666),
            isrcs: vec![YESTERDAY_CODE.into()],
            sources: 0,
        }])
    );
}

#[test]
fn a_hearts_rows_keep_at_most_20000_rows_and_drop_the_least_recently_used() {
    let mut rows = HeartRows::default();
    rows.put("carriers|a".into(), HeartRow::Country("A".into()), 10_000);
    rows.put("carriers|b".into(), HeartRow::Country("B".into()), 10_000);
    assert!(rows.get("carriers|a").is_some());

    rows.put("carriers|c".into(), HeartRow::Country("C".into()), 1);

    assert!(
        rows.get("carriers|b").is_none(),
        "the least recently used goes first"
    );
    assert!(rows.get("carriers|a").is_some());
    assert!(rows.get("carriers|c").is_some());
    rows.put("carriers|d".into(), HeartRow::Country("D".into()), 20_001);
    assert!(
        rows.get("carriers|d").is_none(),
        "an answer bigger than the cache is not kept"
    );
    assert_eq!(rows.rows, 10_001);
    assert_eq!(HEART_ROWS_MAX, 20_000);
}

// ---- the warm-up ------------------------------------------------------------------------------

/// Deezer's side of a warm-up: it knows no album, and keeps which album each question named and
/// on which lane. A question for the album `held` waits until the test lets `hold` go.
struct WatchedCatalog {
    asked: Mutex<Vec<(String, Lane)>>,
    held: String,
    hold: tokio::sync::Mutex<()>,
}

impl WatchedCatalog {
    fn holding(album_id: &str) -> Arc<WatchedCatalog> {
        Arc::new(WatchedCatalog {
            asked: Mutex::new(Vec::new()),
            held: album_id.to_string(),
            hold: tokio::sync::Mutex::new(()),
        })
    }

    fn albums(&self) -> Vec<String> {
        self.asked.lock().iter().map(|(album, _)| album.clone()).collect()
    }

    fn lanes(&self) -> Vec<Lane> {
        self.asked.lock().iter().map(|(_, lane)| *lane).collect()
    }
}

#[async_trait::async_trait]
impl CatalogQuestions for WatchedCatalog {
    async fn album_search(
        &self,
        _artist: &str,
        _album: &str,
        lane: Lane,
    ) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        self.asked.lock().push(("search".to_string(), lane));
        DeezerAsked::NoData
    }

    async fn album(&self, album_id: &str, lane: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        self.asked.lock().push((album_id.to_string(), lane));
        if album_id == self.held {
            let _released = self.hold.lock().await;
        }
        DeezerAsked::NoData
    }
}

/// A song with nothing MusicBrainz is asked about: no ISRC, so no recordings and no artist.
fn plain_song(title: &str) -> HeartSong {
    HeartSong {
        artist: "Artist".into(),
        title: title.into(),
        ..HeartSong::default()
    }
}

/// Waits until `done` says so.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{what} never happened");
}

#[tokio::test]
async fn the_warm_up_keeps_the_newest_8_songs_and_asks_the_newest_first() {
    let server = MockServer::builder().start().await;
    let client = Arc::new(quick(&server, PATIENT));
    let catalog = WatchedCatalog::holding("a0");
    let held = catalog.hold.lock().await;

    client.warm_up("song-0", plain_song("0"), Some("a0".into()), catalog.clone());
    until("the first song's question", || catalog.albums().len() == 1).await;
    for n in 1..=10 {
        client.warm_up(
            &format!("song-{n}"),
            plain_song(&n.to_string()),
            Some(format!("a{n}")),
            catalog.clone(),
        );
    }
    drop(held);
    client.warmed_up().await;

    // The ninth and tenth songs put out the two that had waited longest.
    assert_eq!(
        catalog.albums(),
        ["a0", "a10", "a9", "a8", "a7", "a6", "a5", "a4", "a3"]
    );
    assert!(
        catalog.lanes().iter().all(|lane| *lane == Lane::Background),
        "{:?}",
        catalog.lanes()
    );
    assert!(calls(&server).await.is_empty());
}

#[tokio::test]
async fn a_song_waiting_or_being_warmed_is_queued_once() {
    let server = MockServer::builder().start().await;
    let client = Arc::new(quick(&server, PATIENT));
    let catalog = WatchedCatalog::holding("x");
    let held = catalog.hold.lock().await;

    client.warm_up("x", plain_song("x"), Some("x".into()), catalog.clone());
    until("the first song's question", || catalog.albums().len() == 1).await;
    // Played again while its questions are out: it is not queued.
    client.warm_up("x", plain_song("x"), Some("x".into()), catalog.clone());
    client.warm_up("y", plain_song("y"), Some("y".into()), catalog.clone());
    client.warm_up("z", plain_song("z"), Some("z".into()), catalog.clone());
    // Played again while it waits: it moves to the front.
    client.warm_up("y", plain_song("y"), Some("y".into()), catalog.clone());
    drop(held);
    client.warmed_up().await;
    assert_eq!(catalog.albums(), ["x", "y", "z"]);

    // Once its warm-up is over, a song played again is queued again.
    client.warm_up("x", plain_song("x"), Some("x".into()), catalog.clone());
    client.warmed_up().await;
    assert_eq!(catalog.albums(), ["x", "y", "z", "x"]);
}

#[tokio::test]
async fn a_warmed_up_song_leaves_a_heart_only_its_carriers_to_ask() {
    let answers = recorded_folder("rows/beatles-yesterday_a0");
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(Recorded(Arc::clone(&answers)))
        .mount(&server)
        .await;
    let catalog = RecordedCatalog::open();
    let client = Arc::new(quick(&server, PATIENT));
    let song = HeartSong {
        artist: "The Beatles".into(),
        title: "Yesterday (Remastered 2009)".into(),
        album: "Help! (Remastered 2009)".into(),
        disc: Some(1),
        position: Some(13),
        total_tracks: Some(14),
        isrc: YESTERDAY_CODE.into(),
        seconds: 123,
        explicit: catalog
            .answer(&release::deezer_album_tracks_url("12047944"))
            .map(|doc| release::read_catalog_tracks(&doc))
            .unwrap_or_default()
            .iter()
            .find(|track| track.id == "116348366")
            .and_then(|track| track.explicit),
    };

    client.warm_up(
        "yesterday",
        song.clone(),
        Some("12047944".into()),
        catalog.clone(),
    );
    client.warmed_up().await;

    // Every recorded question but the carriers page, each once.
    let is_carriers = |question: &str| question.starts_with("release?recording=");
    let carriers: Vec<String> = answers
        .questions()
        .iter()
        .map(|line| line.question.clone())
        .filter(|question| is_carriers(question))
        .collect();
    assert_eq!(carriers.len(), 1);
    let warmed = asked(&server).await;
    assert!(!warmed.iter().any(|question| is_carriers(question)), "{warmed:?}");
    let mut once = warmed.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), warmed.len(), "{warmed:?}");
    assert_eq!(warmed.len(), answers.questions().len() - 1, "{warmed:?}");

    // Hearted now, its identity and its artist come from what the warm-up kept.
    let deezer_asked = catalog.asked();
    let questions = HeartQuestions::new(Arc::clone(&client), catalog.clone(), Lane::Heart);
    let identity = questions
        .identity(&song, Some("12047944"))
        .await
        .expect("answered");
    assert_eq!(identity.listened_group.as_deref(), Some(HELP_GROUP));
    assert_eq!(asked(&server).await, warmed);
    assert_eq!(catalog.asked(), deezer_asked);
    let walk = questions.walk(&song, &identity).await.expect("answered");
    assert_eq!(walk.first().map(String::as_str), Some(HELP_GROUP));
    assert_eq!(asked(&server).await[warmed.len()..], carriers);
}

#[tokio::test]
async fn a_warm_up_asks_on_the_background_lane_and_a_busy_answer_ends_its_turn() {
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    let catalog = WatchedCatalog::holding("");
    let song = HeartSong {
        isrc: YESTERDAY_CODE.into(),
        ..plain_song("Yesterday")
    };

    client.warm_up("yesterday", song, None, catalog.clone());
    client.warmed_up().await;

    // Asked once: the background lane never asks again, where a heart's question would.
    assert_eq!(asked(&server).await, [YESTERDAY_CODE_LOOKUP]);
    let last = *client.gate.try_lock().expect("the gate is free");
    assert_eq!(last.map(|call| call.lane), Some(Lane::Background));
    // With no album id and no album title, Deezer has nothing to be asked.
    assert!(catalog.albums().is_empty());
}

#[test]
fn a_routing_reads_as_the_song_a_heart_knows() {
    let routing = SoulseekRouting {
        artist: Some(" The Beatles ".into()),
        title: Some("Yesterday (Remastered 2009)".into()),
        album: Some("Help! (Remastered 2009)".into()),
        duration: Some(123),
        track: Some(13),
        disc_number: Some(1),
        total_tracks: Some(14),
        isrc: Some("GBAYE0601477".into()),
        explicit_content: Some(4),
        ..SoulseekRouting::default()
    };
    assert_eq!(
        heart_song(&routing, Some(123)),
        HeartSong {
            artist: "The Beatles".into(),
            title: "Yesterday (Remastered 2009)".into(),
            album: "Help! (Remastered 2009)".into(),
            disc: Some(1),
            position: Some(13),
            total_tracks: Some(14),
            isrc: "GBAYE0601477".into(),
            seconds: 123,
            explicit: Some(1),
        }
    );
    assert_eq!(heart_song(&routing, None).seconds, 0, "no expectation: no length");
    // A count or a length that is not above zero is unknown.
    let bare = SoulseekRouting {
        track: Some(0),
        disc_number: Some(-1),
        duration: Some(0),
        ..SoulseekRouting::default()
    };
    assert_eq!(heart_song(&bare, None), HeartSong::default());
}

// ---- the search by the artist's name, aliases and the recording a submission names ------------

const CHIBA: &str = "780269c0-a66f-4970-9c75-27f7f948fbff";
const JUNG_KOOK: &str = "11111111-2222-4333-8444-555555555555";
const ODORI_CODE: &str = "JPXX02400001";

/// The search by "Yuki Chiba" as MusicBrainz answered it on 2026-11-15, trimmed to what is read.
const CHIBA_SEARCH: &str = r#"{"artists":[{"id":"780269c0-a66f-4970-9c75-27f7f948fbff","score":100,"name":"千葉雄喜","sort-name":"Chiba, Yuki","aliases":[{"sort-name":"Chiba, Yuki","name":"Yuki Chiba","locale":"en","type":"Artist name","primary":true}]}]}"#;

/// 踊りたくなる by 千葉雄喜, the one recording under its code.
const ODORI_LOOKUP: &str = r#"{"isrc":"JPXX02400001","recordings":[{"id":"rec-odori","title":"踊りたくなる","length":165000,"disambiguation":"","isrcs":["JPXX02400001"],"first-release-date":"2024","artist-credit":[{"name":"千葉雄喜","artist":{"id":"780269c0-a66f-4970-9c75-27f7f948fbff","name":"千葉雄喜"}}]}]}"#;

/// A client on `server` that keeps 5 ms between calls, so a busy question's retries take
/// milliseconds.
fn brisk(server: &MockServer) -> MusicBrainzClient {
    let base = Url::parse(&format!("{}/ws/2/", server.uri())).expect("parses");
    let step = Duration::from_millis(5);
    MusicBrainzClient::with_base_url(base).with_pace(step, Duration::from_secs(5), step)
}

/// Answers each question it holds by its exact text, and 404 to any other.
struct ByQuestion(HashMap<String, ResponseTemplate>);

impl Respond for ByQuestion {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        self.0
            .get(&question_of(request))
            .cloned()
            .unwrap_or_else(|| ResponseTemplate::new(404))
    }
}

/// The heart's search by an artist's name is its own question with its own kept answer: Tidy's
/// exact-name search asks as it always has, and neither answer stands in for the other.
#[tokio::test]
async fn tidy_is_unchanged() {
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/artist/"))
        .respond_with(json_answer(CHIBA_SEARCH.to_string()))
        .mount(&server)
        .await;
    let client = brisk(&server);

    let heart = client
        .asked_artists_of("Yuki Chiba", Lane::Heart)
        .await
        .expect("answered");
    assert_eq!(heart.ids(), [CHIBA]);
    assert!(
        client.known_artists_named("Yuki Chiba").is_none(),
        "Tidy keeps its own answers"
    );
    let tidy = client
        .find_artists_named("Yuki Chiba")
        .await
        .expect("no timeout")
        .expect("answered");
    assert_eq!(
        tidy,
        [pure::MusicBrainzArtist {
            id: CHIBA.to_string(),
            name: "千葉雄喜".to_string(),
        }]
    );
    assert_eq!(
        asked(&server).await,
        [
            release::asked_artists_url("Yuki Chiba").expect("a name"),
            pure::artists_named_url("Yuki Chiba"),
        ]
    );
    assert_eq!(client.known_asked_artists_of("Yuki Chiba"), Some(heart));
    assert_eq!(
        client
            .asked_artists_of("Yuki Chiba", Lane::Heart)
            .await
            .map(|asked| asked.ids()),
        Ok(vec![CHIBA.to_string()])
    );
    assert_eq!(asked(&server).await.len(), 2, "each answer is kept");
}

/// The search by the artist's name runs whenever the first pass keeps no recording, also when the
/// code names none, and never when it keeps one; its answer is kept. Busy, a heart holds naming
/// the search, and a family request goes on with the first pass marked as checked by names only.
/// Imports and replacements ask on the background lane, every other gate on the heart lane.
#[tokio::test]
async fn asked_artists_when_and_busy() {
    let song = HeartSong {
        artist: "Yuki Chiba".into(),
        title: "Odoritakunaru".into(),
        isrc: ODORI_CODE.into(),
        seconds: 165,
        ..HeartSong::default()
    };
    let search = release::asked_artists_url("Yuki Chiba").expect("a name");
    let lookup = code_question(ODORI_CODE).expect("a code");
    let code_path = format!("/ws/2/isrc/{ODORI_CODE}");

    // The code names 踊りたくなる by 千葉雄喜 only: the search finds him by his alias.
    let server = MockServer::builder().start().await;
    Mock::given(path(code_path.clone()))
        .respond_with(json_answer(ODORI_LOOKUP.to_string()))
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/artist/"))
        .respond_with(json_answer(CHIBA_SEARCH.to_string()))
        .mount(&server)
        .await;
    let questions = HeartQuestions::new(Arc::new(brisk(&server)), RecordedCatalog::open(), Lane::Heart);
    let identity = questions.identity(&song, None).await.expect("answered");
    assert_eq!(identity.recordings, ["rec-odori"]);
    assert_eq!(identity.artist_id, CHIBA);
    assert_eq!(identity.mb_titles, ["踊りたくなる"]);
    assert!(!identity.names_only);
    assert_eq!(asked(&server).await, [lookup.clone(), search.clone()]);
    assert_eq!(questions.identity(&song, None).await, Ok(identity));
    assert_eq!(asked(&server).await.len(), 2, "both answers are kept");

    // The code names no recording: the search runs all the same.
    let server = MockServer::builder().start().await;
    let questions = HeartQuestions::new(Arc::new(brisk(&server)), RecordedCatalog::open(), Lane::Heart);
    let identity = questions.identity(&song, None).await.expect("answered");
    assert!(identity.recordings.is_empty());
    assert_eq!(asked(&server).await, [lookup.clone(), search.clone()]);

    // The first pass keeps a recording by the artist's own name: no search.
    let native = HeartSong {
        artist: "千葉雄喜".into(),
        ..song.clone()
    };
    let server = MockServer::builder().start().await;
    Mock::given(path(code_path.clone()))
        .respond_with(json_answer(ODORI_LOOKUP.to_string()))
        .mount(&server)
        .await;
    let questions = HeartQuestions::new(Arc::new(brisk(&server)), RecordedCatalog::open(), Lane::Heart);
    let identity = questions.identity(&native, None).await.expect("answered");
    assert_eq!(identity.recordings, ["rec-odori"]);
    assert_eq!(asked(&server).await, std::slice::from_ref(&lookup));

    // The search busy: a heart holds naming it; a family request goes on, checked by names only.
    let server = MockServer::builder().start().await;
    Mock::given(path(code_path))
        .respond_with(json_answer(ODORI_LOOKUP.to_string()))
        .mount(&server)
        .await;
    Mock::given(path("/ws/2/artist/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let client = Arc::new(brisk(&server));
    let heart = HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart);
    assert_eq!(
        heart.identity(&song, None).await,
        Err(HeartBusy::MusicBrainz(search.clone()))
    );
    let request =
        HeartQuestions::new(Arc::clone(&client), RecordedCatalog::open(), Lane::Heart).names_when_busy();
    let named = request
        .identity(&song, None)
        .await
        .expect("a request never holds");
    assert!(named.recordings.is_empty());
    assert!(named.names_only);

    for origin in AcquisitionOrigin::ALL {
        let wanted = match origin {
            AcquisitionOrigin::Import | AcquisitionOrigin::Replacement => Lane::Background,
            _ => Lane::Heart,
        };
        assert_eq!(Lane::for_gate(origin), wanted, "{origin:?}");
    }
}

/// The recording a submission names: the one under the song's ISRC within 3 s of its length,
/// else the one a search by its names picks, else, for the one artist the search by the artist's
/// name found, the one of that artist's recordings whose title agrees and whose length fits; a
/// recording whose title is in another script is never picked. Names are read folded.
#[tokio::test]
async fn find_recording_isrc_then_arid() {
    let names_teardrop = pure::find_recording_url("Massive Attack", "Teardrop", 330).expect("names");
    let names_seven = pure::find_recording_url("Jung Kook", "Seven", 184).expect("names");
    let names_odori = pure::find_recording_url("Yuki Chiba", "Odoritakunaru", 165).expect("names");
    let search_jung_kook = release::asked_artists_url("Jung Kook").expect("a name");
    let search_chiba = release::asked_artists_url("Yuki Chiba").expect("a name");
    let by_id_seven = pure::artist_recordings_url(JUNG_KOOK, "Seven").expect("an id");
    let by_id_odori = pure::artist_recordings_url(CHIBA, "Odoritakunaru").expect("an id");
    let lookup = code_question(ODORI_CODE).expect("a code");
    let none = serde_json::json!({"recordings": []}).to_string();
    let teardrop = serde_json::json!({"recordings": [
        {"id": "rec-teardrop", "score": 100, "title": "Teardrop", "length": 330_200,
         "artist-credit": [{"name": "Massive Attack", "artist": {"id": "10adbe5e-a2c0-4bf3-8249-2b4cbf6e6ca8"}}]}
    ]})
    .to_string();
    let jung_kook = serde_json::json!({"artists": [
        {"id": JUNG_KOOK, "score": 100, "name": "정국", "sort-name": "Jung Kook",
         "aliases": [{"name": "Jung Kook", "type": "Artist name"}]}
    ]})
    .to_string();
    let sevens = serde_json::json!({"recordings": [
        {"id": "rec-seven", "score": 100, "title": "Seven", "length": 184_300,
         "artist-credit": [{"name": "정국", "artist": {"id": JUNG_KOOK, "name": "정국"}}]},
        {"id": "rec-seven-live", "score": 100, "title": "Seven", "disambiguation": "live", "length": 184_000,
         "artist-credit": [{"name": "정국", "artist": {"id": JUNG_KOOK, "name": "정국"}}]},
        {"id": "rec-seven-other", "score": 100, "title": "Seven", "length": 184_000,
         "artist-credit": [{"name": "Somebody", "artist": {"id": "99999999-9999-4999-8999-999999999999"}}]}
    ]})
    .to_string();
    let odori_by_id = serde_json::json!({"recordings": [
        {"id": "rec-odori", "score": 100, "title": "踊りたくなる", "length": 165_000,
         "artist-credit": [{"name": "千葉雄喜", "artist": {"id": CHIBA, "name": "千葉雄喜"}}]}
    ]})
    .to_string();
    let answers: HashMap<String, ResponseTemplate> = [
        (lookup.clone(), ODORI_LOOKUP.to_string()),
        (names_teardrop, teardrop),
        (names_seven.clone(), none.clone()),
        (search_jung_kook.clone(), jung_kook),
        (by_id_seven.clone(), sevens),
        (names_odori, none),
        (search_chiba, CHIBA_SEARCH.to_string()),
        (by_id_odori, odori_by_id),
    ]
    .into_iter()
    .map(|(question, body)| (question, json_answer(body)))
    .collect();
    let server = MockServer::builder().start().await;
    Mock::given(any())
        .respond_with(ByQuestion(answers))
        .mount(&server)
        .await;
    let client = brisk(&server);

    assert_eq!(
        client
            .find_recording("Yuki Chiba", "Odoritakunaru", 165, Some(ODORI_CODE))
            .await
            .expect("no timeout"),
        Some("rec-odori".to_string())
    );
    assert_eq!(
        asked(&server).await,
        [lookup],
        "the code's one recording, nothing else asked"
    );

    assert_eq!(
        client
            .find_recording("Massive Attack", "Teardrop", 330, None)
            .await
            .expect("no timeout"),
        Some("rec-teardrop".to_string())
    );
    assert_eq!(asked(&server).await.len(), 2);

    assert_eq!(
        client
            .find_recording("Jung Kook", "Seven", 184, None)
            .await
            .expect("no timeout"),
        Some("rec-seven".to_string())
    );
    let sent = asked(&server).await;
    assert_eq!(sent[2..], [names_seven, search_jung_kook, by_id_seven]);

    assert_eq!(
        client
            .find_recording("Yuki Chiba", "Odoritakunaru", 165, None)
            .await
            .expect("no timeout"),
        None,
        "a title in another script never picks"
    );

    let folded = serde_json::json!({"recordings": [
        {"id": "rec-dance", "score": 100, "title": "踊", "length": 200_000, "artist-credit": [{"name": "Band"}]}
    ]});
    assert_eq!(
        pure::pick(&folded, "Band", "踴", 200).expect("reads"),
        Some("rec-dance".to_string())
    );
}

/// An artist's MusicBrainz names: its name and aliases, a search hint left out, kept once
/// MusicBrainz answered and read from what is kept without asking; a lookup MusicBrainz does not
/// answer gives none, holds nothing and keeps nothing, so the next one asks again. Only decisive
/// artists are asked about.
#[tokio::test]
async fn aliases_never_hold_and_skip_search_hints() {
    const BUSY: &str = "00000000-0000-4000-8000-000000000503";
    let names = r#"{"id":"780269c0-a66f-4970-9c75-27f7f948fbff","name":"千葉雄喜","sort-name":"Chiba, Yuki","aliases":[{"name":"Yuki Chiba","sort-name":"Chiba, Yuki","type":"Artist name"},{"name":"Yuuki Chiba","type":"Search hint"},{"name":"千葉 雄喜","type":null}]}"#;
    let server = MockServer::builder().start().await;
    Mock::given(path(format!("/ws/2/artist/{CHIBA}")))
        .respond_with(json_answer(names.to_string()))
        .mount(&server)
        .await;
    Mock::given(path(format!("/ws/2/artist/{BUSY}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let questions = HeartQuestions::new(Arc::new(brisk(&server)), RecordedCatalog::open(), Lane::Heart);
    let wanted = ["千葉雄喜", "Yuki Chiba", "千葉 雄喜"];

    assert_eq!(questions.known_artist_aliases(CHIBA), None);
    assert_eq!(questions.artist_aliases(CHIBA).await, wanted);
    assert_eq!(questions.artist_aliases(CHIBA).await, wanted);
    assert_eq!(calls(&server).await.len(), 1, "kept once answered");
    assert_eq!(
        questions.known_artist_aliases(CHIBA),
        Some(wanted.map(String::from).to_vec())
    );

    assert!(questions.artist_aliases(BUSY).await.is_empty());
    assert_eq!(questions.known_artist_aliases(BUSY), None);
    let asked_busy = calls(&server).await.len();
    assert!(questions.artist_aliases(BUSY).await.is_empty());
    assert!(calls(&server).await.len() > asked_busy, "asked again");

    let before = calls(&server).await.len();
    assert_eq!(
        questions
            .artist_names(&[VARIOUS_ARTISTS_ID.to_string(), CHIBA.to_string()])
            .await,
        wanted
    );
    assert_eq!(
        calls(&server).await.len(),
        before,
        "Various Artists is never asked"
    );
    assert_eq!(
        questions.known_artist_names(&[CHIBA.to_string(), BUSY.to_string()]),
        wanted
    );
}

// ---- flights and drains a panic or a dropped caller must not stop ---------------------------

#[tokio::test]
async fn dropped_code_lookups_leave_no_key_past_the_prune() {
    // A loopback socket that takes connections and never answers, so every lookup is still
    // waiting after its first poll; with no server behind it, nothing waits on the dropped
    // requests when the test ends.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let address = silent.local_addr().expect("its address");
    let base = Url::parse(&format!("http://{address}/ws/2/")).expect("parses");
    let client = MusicBrainzClient::with_base_url(base).with_pace(QUICK, Duration::from_secs(5), QUICK);
    for i in 0..300 {
        let code = format!("ZZZZZ{i:07}");
        let mut lookup = Box::pin(client.isrc_recordings_in_background(&code));
        assert!(futures::poll!(lookup.as_mut()).is_pending());
        drop(lookup);
    }
    let mut last = Box::pin(client.isrc_recordings_in_background("ZZZZZ9999999"));
    assert!(futures::poll!(last.as_mut()).is_pending());
    drop(last);

    let left = client.code_flights_len();
    drop(client);
    drop(silent);
    assert!(left <= 257, "{left} code lookups kept");
}

#[tokio::test]
async fn a_dropped_code_lookup_does_not_hold_up_the_next_caller() {
    let lookup = serde_json::json!({"isrc": "GBA077700130", "recordings": [{"id": "a", "title": "Song"}]});
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBA077700130"))
        .respond_with(json_answer(lookup.to_string()))
        .mount(&server)
        .await;
    let client = quick(&server, PATIENT);

    let mut owner = Box::pin(client.isrc_recordings_in_background("GBA077700130"));
    assert!(futures::poll!(owner.as_mut()).is_pending());
    drop(owner);

    let next = client.isrc_recordings_in_background("GBA077700130");
    let answer = tokio::time::timeout(Duration::from_secs(5), next)
        .await
        .expect("the next caller is answered in time")
        .expect("no timeout");
    let IsrcLookup::Found(doc) = answer else {
        panic!("found");
    };
    assert_eq!(ids(&doc), ["a"]);
}

#[tokio::test]
async fn a_held_question_that_panics_ends_for_its_waiters_and_the_re_asker_goes_on() {
    const PANICS: &str = "isrc/GBA077700130?inc=artist-credits&fmt=json";
    let server = MockServer::builder().start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601477"))
        .respond_with(json_answer(yesterday_code()))
        .mount(&server)
        .await;
    let client = Arc::new(quick(&server, PATIENT));
    client.panic_on_question(PANICS);

    let (a_woke, mut a_ended) = mpsc::unbounded_channel();
    let (b_woke, mut b_ended) = mpsc::unbounded_channel();
    client.re_ask(PANICS, wake_into(&a_woke));
    client.re_ask(YESTERDAY_CODE_LOOKUP, wake_into(&b_woke));

    assert_eq!(ending(&mut a_ended).await, ReAsked::GaveUp);
    assert_eq!(ending(&mut b_ended).await, ReAsked::Answered);
    assert_eq!(asked(&server).await, [YESTERDAY_CODE_LOOKUP]);
}

/// Deezer's side of a warm-up whose album answer for "bug" panics, as a bug in a warm-up would.
#[derive(Default)]
struct PanickingCatalog {
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CatalogQuestions for PanickingCatalog {
    async fn album_search(
        &self,
        _artist: &str,
        _album: &str,
        _lane: Lane,
    ) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        DeezerAsked::NoData
    }

    async fn album(&self, album_id: &str, _lane: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        self.asked.lock().push(album_id.to_string());
        assert_ne!(album_id, "bug", "a warm-up that hits a bug");
        DeezerAsked::NoData
    }
}

#[tokio::test]
async fn a_warm_up_that_panics_does_not_stop_the_warm_ups() {
    let server = MockServer::builder().start().await;
    let client = Arc::new(quick(&server, PATIENT));
    let catalog = Arc::new(PanickingCatalog::default());

    client.warm_up("bug", plain_song("bug"), Some("bug".into()), catalog.clone());
    until("the bug song's question", || catalog.asked.lock().len() == 1).await;
    client.warm_up("ok", plain_song("ok"), Some("ok".into()), catalog.clone());
    until("the next song's question", || catalog.asked.lock().len() == 2).await;
    client.warmed_up().await;

    assert_eq!(*catalog.asked.lock(), ["bug", "ok"]);
    assert!(calls(&server).await.is_empty());
}

/// `isrc_songs_on` asks on the lane it is given: a 503 is asked once on the background lane and four times
/// on the heart lane with its retries, and `isrc_songs_for_heart` is the heart lane's.
#[tokio::test]
async fn isrc_songs_are_asked_on_the_lane_they_are_given() {
    for (lane, sent) in [(Some(Lane::Background), 1), (Some(Lane::Heart), 4), (None, 4)] {
        let server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let client = quick(&server, PATIENT);
        let songs = match lane {
            Some(lane) => client.isrc_songs_on("GBA077700130", lane).await,
            None => client.isrc_songs_for_heart("GBA077700130").await,
        };
        assert_eq!(songs, MusicBrainzFact::Busy, "{lane:?}");
        assert_eq!(calls(&server).await.len(), sent, "{lane:?}");
    }
}

#[test]
fn deezer_artist_id_from_url_extracts_standard_and_localized_links() {
    assert_eq!(
        deezer_artist_id_from_url("https://www.deezer.com/artist/42"),
        Some("42".into())
    );
    assert_eq!(
        deezer_artist_id_from_url("https://www.deezer.com/en/artist/42/"),
        Some("42".into())
    );
    assert_eq!(
        deezer_artist_id_from_url("https://deezer.com/fr/artist/9001?utm=1"),
        Some("9001".into())
    );
    assert_eq!(deezer_artist_id_from_url("https://example.com/artist/42"), None);
    assert_eq!(deezer_artist_id_from_url("https://www.deezer.com/album/42"), None);
    assert_eq!(
        deezer_artist_id_from_url("https://www.deezer.com/artist/abc"),
        None
    );
}

#[test]
fn an_artist_with_several_apple_or_deezer_pages_links_no_pair() {
    let links = |urls: &[&str]| {
        let relations: Vec<Value> = urls
            .iter()
            .map(|url| serde_json::json!({ "url": { "resource": url } }))
            .collect();
        parse_artist_catalog_links(&serde_json::json!({ "relations": relations }))
    };
    let ye = links(&[
        "https://www.deezer.com/artist/230",
        "https://www.deezer.com/artist/4099199",
        "https://itunes.apple.com/us/artist/id2715720",
        "https://music.apple.com/us/artist/1714710847",
    ]);
    assert_eq!(ye.deezer_artist_id.as_deref(), Some("230"));
    assert!(!ye.one_deezer_artist);
    assert_eq!(ye.apple_artist_id, None);

    let one = links(&[
        "https://www.deezer.com/artist/7046191",
        "https://music.apple.com/us/album/932599553",
        "https://itunes.apple.com/us/artist/id932599553",
    ]);
    assert!(one.one_deezer_artist);
    assert_eq!(one.apple_artist_id, Some(932_599_553));
}

#[tokio::test]
async fn artist_catalog_links_reads_deezer_relation_and_release_groups_and_caches() {
    let body = r#"{
        "id": "11111111-2222-3333-4444-555555555555",
        "relations": [
            {"ended": true, "url": {"resource": "https://www.deezer.com/artist/999"}},
            {"ended": false, "url": {"resource": "https://mija.bandcamp.com"}},
            {"ended": false, "url": {"resource": "https://www.deezer.com/en/artist/777"}},
            {"ended": false, "url": {"resource": "https://itunes.apple.com/us/artist/id555"}},
            {"ended": false, "url": {"resource": "https://music.apple.com/gb/artist/mija/555"}}
        ],
        "release-groups": [
            {"title": "Desert Trash"},
            {"title": "Just Enough"}
        ]
    }"#;
    let (client, server) = client(ResponseTemplate::new(200).set_body_string(body)).await;

    assert_eq!(client.artist_catalog_links("not-an-mbid").await, None);
    assert!(calls(&server).await.is_empty());

    let first = client
        .artist_catalog_links("11111111-2222-3333-4444-555555555555")
        .await
        .expect("links");
    let second = client
        .artist_catalog_links("11111111-2222-3333-4444-555555555555")
        .await
        .expect("cached links");

    assert_eq!(
        first,
        ArtistCatalogLinks {
            deezer_artist_id: Some("777".into()),
            apple_artist_id: Some(555),
            one_deezer_artist: true,
            release_titles: vec!["Desert Trash".into(), "Just Enough".into()],
        }
    );
    assert_eq!(first, second);
    let sent = calls(&server).await;
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("artist/11111111-2222-3333-4444-555555555555?inc=url-rels+release-groups&fmt=json")
    );
}
