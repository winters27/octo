//! Reading whole Spotify lists against a stand-in Spotify: order, lengths, limits, refusals, and
//! how little a list read again asks for.

use std::time::Duration;

use serde_json::json;
use wiremock::matchers::{header, method, path, path_regex, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::super::spotify_link_reader::tests::{VISITOR, embed_page, embed_page_with_token};
use super::super::spotify_link_reader::{LinkedList, Shortfall, SpotifyLinkReader};
use super::super::spotify_wire::tests::{StandInSong, album_answer, asked_songs, songs_answer};
use super::*;

const LIST: &str = "37i9dQZF1DXcBWIGoYBM5M";
const DETAILS: &str = "/extended-metadata/v0/extended-metadata";

fn id(number: usize) -> String {
    format!("{number:022}")
}

fn song_uri(number: usize) -> String {
    format!("spotify:track:{}", id(number))
}

fn link() -> String {
    format!("https://open.spotify.com/playlist/{LIST}")
}

fn items(uris: &[String]) -> serde_json::Value {
    json!({ "items": uris.iter().map(|uri| json!({ "uri": uri })).collect::<Vec<_>>() })
}

struct Details {
    /// Songs Spotify still answers for, with every name blank.
    withdrawn: Vec<String>,
}

impl Respond for Details {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let asked = asked_songs(&request.body);
        let titles: Vec<String> = asked
            .iter()
            .map(|id| format!("Song {}", id.trim_start_matches('0')))
            .collect();
        let songs: Vec<StandInSong<'_>> = asked
            .iter()
            .zip(&titles)
            .rev()
            .map(|(id, title)| {
                if self.withdrawn.contains(id) {
                    return StandInSong {
                        id,
                        title: "",
                        artists: &[""],
                        album: "",
                        milliseconds: 0,
                        isrc: None,
                    };
                }
                StandInSong {
                    id,
                    title,
                    artists: &["Lead", "Guest"],
                    album: "Daylight",
                    milliseconds: 181_000,
                    isrc: Some("GBAAA9400010"),
                }
            })
            .collect();
        ResponseTemplate::new(200).set_body_raw(songs_answer(&songs, &[]), "application/protobuf")
    }
}

async fn serve_page(server: &MockServer, shown: usize) {
    Mock::given(method("GET"))
        .and(path_regex("^/embed/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(embed_page_with_token(shown, "Road trip"), "text/html"),
        )
        .mount(server)
        .await;
}

async fn serve_list(server: &MockServer, uris: &[String]) {
    Mock::given(method("GET"))
        .and(path(format!("/playlist/v2/playlist/{LIST}")))
        .and(header("authorization", format!("Bearer {VISITOR}").as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "length": uris.len(), "contents": items(uris) })),
        )
        .mount(server)
        .await;
}

async fn serve_details(server: &MockServer, withdrawn: &[usize]) {
    Mock::given(method("POST"))
        .and(path(DETAILS))
        .and(header("authorization", format!("Bearer {VISITOR}").as_str()))
        .respond_with(Details {
            withdrawn: withdrawn.iter().map(|number| id(*number)).collect(),
        })
        .mount(server)
        .await;
}

fn quick() -> PaceConfig {
    PaceConfig {
        spacing: Duration::ZERO,
        slow_down: Duration::ZERO,
        ..Default::default()
    }
}

fn reader(server: &MockServer) -> SpotifyLinkReader {
    SpotifyLinkReader::with_pace(SpotifyLinkReader::client(), &server.uri(), quick())
}

fn keys(list: &LinkedList) -> Vec<&str> {
    list.tracks.iter().map(|song| song.key.as_str()).collect()
}

async fn asked_of(server: &MockServer, at: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("recording")
        .into_iter()
        .filter(|request| request.url.path().starts_with(at))
        .collect()
}

#[tokio::test]
async fn a_long_playlist_is_read_whole_in_its_own_order() {
    let server = MockServer::start().await;
    let mut order: Vec<usize> = (1..=950).collect();
    order.push(3);
    order.swap(400, 800);
    let uris: Vec<String> = order.iter().map(|number| song_uri(*number)).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    serve_details(&server, &[]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    let wanted: Vec<String> = order
        .iter()
        .map(|number| format!("spotify:{}", id(*number)))
        .collect();
    assert_eq!(keys(&list), wanted);
    assert_eq!(list.name, "Road trip");
    assert_eq!(list.shortfall, None);
    assert_eq!(list.missing_note("Again"), None);
    let last = &list.tracks[949];
    assert_eq!(
        (last.title.as_str(), last.artist.as_str()),
        ("Song 950", "Lead, Guest")
    );
    assert_eq!(
        (last.seconds, last.album.as_deref()),
        (Some(181), Some("Daylight"))
    );
    assert_eq!(last.isrc.as_deref(), Some("GBAAA9400010"));
    assert_eq!(asked_of(&server, DETAILS).await.len(), 3);
}

#[tokio::test]
async fn a_short_playlist_needs_no_song_looked_up() {
    let server = MockServer::start().await;
    serve_page(&server, 3).await;
    serve_list(&server, &[song_uri(2), song_uri(1), song_uri(3)]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(
        keys(&list),
        [2, 1, 3].map(|number| format!("spotify:{}", id(number)))
    );
    assert_eq!(list.shortfall, None);
    assert!(asked_of(&server, DETAILS).await.is_empty());
}

#[tokio::test]
async fn files_the_page_leaves_out_never_make_a_long_list_look_whole() {
    let server = MockServer::start().await;
    let mut uris: Vec<String> = (1..=120).map(song_uri).collect();
    uris.insert(1, "spotify:local:The+Band:At+Home:Caf%C3%A9+Song:213".into());
    uris.insert(2, "spotify:local:::Someone+-+A+Live+Set:785".into());
    uris.insert(3, "spotify:episode:0000000000000000000009".into());
    serve_page(&server, 97).await;
    serve_list(&server, &uris).await;
    serve_details(&server, &[]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(list.tracks.len(), 121);
    let own = &list.tracks[1];
    assert_eq!(
        (
            own.artist.as_str(),
            own.title.as_str(),
            own.album.as_deref(),
            own.seconds
        ),
        ("The Band", "Café Song", Some("At Home"), Some(213))
    );
    assert_eq!(list.shortfall, None);
    assert_eq!(
        list.missing_note("Again").as_deref(),
        Some("1 file from the list maker's own computer names no artist, so it was left out.")
    );
}

#[tokio::test]
async fn songs_spotify_no_longer_names_are_counted_not_hidden() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=130).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    serve_details(&server, &[5, 110, 111]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(list.tracks.len(), 128);
    assert_eq!(list.tracks[4].title, "Song 5", "the page still named this one");
    assert_eq!(list.gone, 2);
    assert_eq!(
        list.missing_note("Again").as_deref(),
        Some("2 songs have no details on Spotify any more, so they were left out.")
    );
}

#[tokio::test]
async fn a_list_read_again_with_only_withdrawn_songs_to_look_up_is_still_whole() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=130).map(song_uri).collect();
    let withdrawn: Vec<usize> = (105..=116).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    serve_details(&server, &withdrawn).await;
    let reader = reader(&server);

    let first = reader.read(&link()).await.expect("read");
    let again = reader.read_again(&link(), &first.tracks).await.expect("read");

    assert_eq!((first.tracks.len(), first.gone), (118, 12));
    assert_eq!(again, first);
    assert_eq!(again.shortfall, None);
}

#[tokio::test]
async fn a_list_given_in_parts_is_joined_and_a_part_that_fails_is_said() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=150).map(song_uri).collect();
    let at = format!("/playlist/v2/playlist/{LIST}");
    serve_page(&server, 100).await;
    serve_details(&server, &[]).await;
    Mock::given(method("GET"))
        .and(path(at.as_str()))
        .and(query_param_is_missing("from"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "length": 150, "contents": items(&uris[..110]) })),
        )
        .mount(&server)
        .await;
    let rest = Mock::given(method("GET"))
        .and(path(at.as_str()))
        .and(query_param("from", "110"))
        .and(query_param("length", "40"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "length": 150, "contents": items(&uris[110..]) })),
        )
        .mount_as_scoped(&server)
        .await;

    let whole = reader(&server).read(&link()).await.expect("read");
    assert_eq!(whole.tracks.len(), 150);
    assert_eq!(whole.shortfall, None);

    drop(rest);
    let part = reader(&server).read(&link()).await.expect("read");
    assert_eq!(part.tracks.len(), 110);
    assert_eq!(part.shortfall, Some(Shortfall::Stopped { total: Some(150) }));
}

#[tokio::test]
async fn a_list_read_again_looks_up_only_the_songs_added_since() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=900).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_details(&server, &[]).await;
    let first = Mock::given(method("GET"))
        .and(path(format!("/playlist/v2/playlist/{LIST}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "length": 900, "contents": items(&uris) })),
        )
        .mount_as_scoped(&server)
        .await;
    let reader = reader(&server);
    let before = reader.read(&link()).await.expect("read");
    drop(first);
    let mut now = uris.clone();
    now.insert(0, song_uri(2_000));
    now.remove(500);
    serve_list(&server, &now).await;
    let asked = asked_of(&server, DETAILS).await.len();

    let after = reader.read_again(&link(), &before.tracks).await.expect("read");

    assert_eq!(after.tracks.len(), 900);
    assert_eq!(after.tracks[0].key, format!("spotify:{}", id(2_000)));
    assert_eq!(after.tracks[1..500], before.tracks[..499]);
    let since = asked_of(&server, DETAILS).await;
    assert_eq!(since.len(), asked + 1);
    assert_eq!(asked_songs(&since[asked].body), [id(2_000)]);

    let unchanged = reader.read_again(&link(), &after.tracks).await.expect("read");
    assert_eq!(unchanged, after);
    assert_eq!(asked_of(&server, DETAILS).await.len(), asked + 1);
}

#[tokio::test]
async fn being_told_to_slow_down_keeps_what_was_read_and_rests_before_asking_more() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=900).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    Mock::given(method("POST"))
        .and(path(DETAILS))
        .respond_with(Details {
            withdrawn: Vec::new(),
        })
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(DETAILS))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
        .mount(&server)
        .await;
    let reader = reader(&server);

    let part = reader.read(&link()).await.expect("read");

    assert_eq!(part.tracks.len(), SONGS_A_REQUEST);
    assert_eq!(part.tracks[399].key, format!("spotify:{}", id(400)));
    let note = part.missing_note("Use Read again later").expect("a note");
    assert_eq!(
        note,
        "Octo read 400 of 900 songs before Spotify stopped answering. Use Read again later for the rest, or export the list with TuneMyMusic and import the file."
    );
    let lists = asked_of(&server, "/playlist/").await.len();
    let details = asked_of(&server, DETAILS).await.len();
    assert_eq!(details, 2, "an hour's wait is not tried again at once");

    let resting = reader.read(&link()).await.expect("read");
    assert_eq!(resting.tracks.len(), 100);
    assert_eq!(resting.shortfall, Some(Shortfall::Stopped { total: None }));
    assert_eq!(asked_of(&server, "/playlist/").await.len(), lists);
    assert_eq!(asked_of(&server, DETAILS).await.len(), details);
}

#[tokio::test]
async fn a_short_wait_is_sat_out_once() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=120).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    Mock::given(method("POST"))
        .and(path(DETAILS))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    serve_details(&server, &[]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(list.tracks.len(), 120);
    assert_eq!(list.shortfall, None);
    assert_eq!(asked_of(&server, DETAILS).await.len(), 2);
}

#[tokio::test]
async fn a_refusal_or_an_unknown_answer_leaves_the_pages_songs_with_a_note() {
    for answer in [
        ResponseTemplate::new(401),
        ResponseTemplate::new(404),
        ResponseTemplate::new(200).set_body_string("<html>changed</html>"),
        ResponseTemplate::new(200).set_body_json(json!({ "length": 900 })),
    ] {
        let server = MockServer::start().await;
        serve_page(&server, 98).await;
        Mock::given(method("GET"))
            .and(path_regex("^/playlist/"))
            .respond_with(answer)
            .mount(&server)
            .await;

        let list = reader(&server).read(&link()).await.expect("read");

        assert_eq!(list.tracks.len(), 98);
        assert_eq!(
            list.missing_note("Use Read again later").as_deref(),
            Some(
                "Spotify showed Octo only 98 songs this time, and the list may have more. Use Read again later for the rest, or export the list with TuneMyMusic and import the file."
            )
        );
    }
}

#[tokio::test]
async fn a_page_without_a_token_asks_for_nothing_more() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex("^/embed/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(embed_page(100, "Road trip"), "text/html"))
        .mount(&server)
        .await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(list.shortfall, Some(Shortfall::Stopped { total: None }));
    assert_eq!(server.received_requests().await.expect("recording").len(), 1);
}

#[tokio::test]
async fn a_list_past_the_limit_stops_there_and_says_how_long_it_is() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=MAX_SONGS + 1).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    serve_details(&server, &[]).await;

    let list = reader(&server).read(&link()).await.expect("read");

    assert_eq!(list.tracks.len(), MAX_SONGS);
    assert_eq!(
        list.shortfall,
        Some(Shortfall::OverLimit { total: MAX_SONGS + 1 })
    );
    assert_eq!(
        asked_of(&server, DETAILS).await.len(),
        MAX_SONGS.div_ceil(SONGS_A_REQUEST)
    );
    let note = list.missing_note("Again").expect("a note");
    assert!(
        note.contains("15001 songs") && note.contains("TuneMyMusic"),
        "{note}"
    );
}

#[tokio::test]
async fn a_read_that_runs_out_of_time_keeps_the_songs_it_has() {
    let server = MockServer::start().await;
    let uris: Vec<String> = (1..=120).map(song_uri).collect();
    serve_page(&server, 100).await;
    serve_list(&server, &uris).await;
    let pace = PaceConfig {
        one_read: Duration::ZERO,
        ..quick()
    };
    let reader = SpotifyLinkReader::with_pace(SpotifyLinkReader::client(), &server.uri(), pace);

    let list = reader.read(&link()).await.expect("read");

    assert_eq!(list.tracks.len(), 100);
    assert_eq!(list.shortfall, Some(Shortfall::Stopped { total: None }));
}

#[tokio::test]
async fn a_long_album_is_read_whole_disc_by_disc() {
    let server = MockServer::start().await;
    let raw = |number: usize| (number as u128).to_be_bytes();
    let discs = [(1..=70).map(raw).collect(), (71..=130).map(raw).collect()];
    serve_page(&server, 100).await;
    Mock::given(method("POST"))
        .and(path(DETAILS))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            album_answer("4LH4d3cOWNNsVw41Gqt2kv", &discs),
            "application/protobuf",
        ))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    serve_details(&server, &[]).await;

    let list = reader(&server)
        .read("https://open.spotify.com/album/4LH4d3cOWNNsVw41Gqt2kv")
        .await
        .expect("read");

    assert_eq!(list.tracks.len(), 130);
    assert_eq!(list.shortfall, None);
    assert_eq!(list.tracks[0].key, format!("spotify:{}", id(1)));
    assert_eq!(list.tracks[61].key, "spotify:0000000000000000000010");
}

/// Reads a real public list twice and prints what came: the only check that Spotify still answers
/// the way the stand-in does.
#[tokio::test]
#[ignore = "asks the real Spotify: run by name with OCTO_SPOTIFY_LIVE_LINK set to a public list"]
async fn live_list() {
    let link = std::env::var("OCTO_SPOTIFY_LIVE_LINK").expect("OCTO_SPOTIFY_LIVE_LINK is set");
    let reader = SpotifyLinkReader::new(SpotifyLinkReader::client());
    let mut known = Vec::new();
    for read in ["first", "again"] {
        let started = Instant::now();
        let list = reader.read_again(&link, &known).await.expect("read");
        println!(
            "{read}: {} songs of \"{}\" in {:.1} s, {} with a code, {:?}, note {:?}",
            list.tracks.len(),
            list.name,
            started.elapsed().as_secs_f64(),
            list.tracks.iter().filter(|song| song.isrc.is_some()).count(),
            list.shortfall,
            list.missing_note("Use Read again later")
        );
        known = list.tracks;
    }
}

#[tokio::test(start_paused = true)]
async fn requests_keep_their_distance() {
    let pace = SpotifyPace::new(PaceConfig::default());
    let started = Instant::now();
    for _ in 0..5 {
        pace.turn().await;
    }
    assert_eq!(started.elapsed(), PaceConfig::default().spacing * 4);
}
