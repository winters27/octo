//! Tests of an artist's whole album list, put together behind their page over mock catalogs.

use std::time::Duration;

use futures::FutureExt;
use octo_core::metadata::apple_as_deezer::is_apple_id;
use serde_json::{Value, json};
use wiremock::matchers::{path, path_regex, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::*;
use crate::services::metadata::race_rig::{QUOTA, Rig, ok};

const THEM: &str = "7046191";
const APPLE: u64 = 932_599_553;
const NAMESAKE: u64 = 5;
const NAME: &str = "Fame on Fire";
const NO_SUCH: &str = r#"{"error":{"type":"DataException","message":"no data","code":800}}"#;

fn artist_result(id: u64) -> Value {
    json!({ "wrapperType": "artist", "artistId": id, "artistName": NAME })
}

fn album_result(artist: u64, id: u64, name: &str, tracks: i64, day: &str, art: &str) -> Value {
    json!({
        "wrapperType": "collection",
        "collectionId": id,
        "collectionName": name,
        "artistId": artist,
        "artistName": NAME,
        "trackCount": tracks,
        "releaseDate": format!("{day}T07:00:00Z"),
        "artworkUrl100": format!("https://is1-ssl.mzstatic.com/image/thumb/{art}/100x100bb.jpg"),
    })
}

fn results(rows: Vec<Value>) -> String {
    json!({ "resultCount": rows.len(), "results": rows }).to_string()
}

async fn deezer_lists(rig: &Rig, rows: Value) {
    let total = rows.as_array().map_or(0, Vec::len);
    rig.deezer_answers(
        &format!("/artist/{THEM}/albums"),
        &json!({ "total": total, "data": rows }).to_string(),
        Duration::ZERO,
    )
    .await;
    Mock::given(path_regex(r"^/album/upc:"))
        .respond_with(ok(NO_SUCH))
        .with_priority(9)
        .mount(&rig.deezer)
        .await;
}

fn levels() -> Value {
    json!([
        {"id": 1, "title": "LEVELS", "record_type": "album", "release_date": "2020-09-25"},
        {"id": 2, "title": "Headspace", "record_type": "single", "release_date": "2019-04-05"}
    ])
}

fn covers() -> Vec<Value> {
    vec![
        artist_result(APPLE),
        album_result(APPLE, 11, "LEVELS", 11, "2020-09-25", "levels.png"),
        album_result(APPLE, 12, "2020 Covers - EP", 4, "2020-01-21", "covers.png"),
    ]
}

fn a_namesakes() -> Vec<Value> {
    vec![
        artist_result(NAMESAKE),
        album_result(NAMESAKE, 21, "Other Songs", 9, "2011-02-03", "other.png"),
    ]
}

async fn apple_finds(rig: &Rig, artists: &[u64], delay: Duration) {
    Mock::given(path("/search"))
        .and(query_param("entity", "musicArtist"))
        .respond_with(ok(results(artists.iter().map(|id| artist_result(*id)).collect())).set_delay(delay))
        .mount(&rig.apple)
        .await;
}

async fn apple_albums_of(rig: &Rig, artist: u64, rows: Vec<Value>) {
    Mock::given(path("/lookup"))
        .and(query_param("id", artist.to_string()))
        .respond_with(ok(results(rows)))
        .mount(&rig.apple)
        .await;
}

async fn whole(rig: &Rig) -> Vec<AlbumHit> {
    let listed = rig.service.get_artist_albums(THEM, NAME).await;
    match rig.service.whole_artist_list(THEM, NAME, listed) {
        WholeList::Known(list) => list,
        WholeList::Coming(list) => list.await,
    }
}

fn titles(hits: &[AlbumHit]) -> Vec<&str> {
    hits.iter().map(|hit| hit.title.as_str()).collect()
}

#[tokio::test]
async fn the_album_deezer_lacks_joins_the_list_in_its_place_and_is_asked_once() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[APPLE], Duration::ZERO).await;
    apple_albums_of(&rig, APPLE, covers()).await;

    let list = whole(&rig).await;

    assert_eq!(titles(&list), ["LEVELS", "2020 Covers", "Headspace"]);
    let added = &list[1];
    assert_eq!(added.artist, NAME);
    assert_eq!((added.year, added.track_count), (Some(2020), 4));
    assert!(is_apple_id(&added.deezer_id));

    let asked = (rig.apple_asked().await, rig.deezer_asked("/").await);
    assert_eq!(whole(&rig).await, list);
    assert_eq!((rig.apple_asked().await, rig.deezer_asked("/").await), asked);
    assert_eq!(
        rig.service.known_whole_list(THEM).as_deref(),
        Some(list.as_slice())
    );
}

#[tokio::test]
async fn a_namesakes_albums_are_never_listed() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[NAMESAKE], Duration::ZERO).await;
    apple_albums_of(&rig, NAMESAKE, a_namesakes()).await;
    assert_eq!(titles(&whole(&rig).await), ["LEVELS", "Headspace"]);

    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[NAMESAKE, APPLE], Duration::ZERO).await;
    apple_albums_of(&rig, NAMESAKE, a_namesakes()).await;
    apple_albums_of(&rig, APPLE, covers()).await;
    assert_eq!(titles(&whole(&rig).await), ["LEVELS", "2020 Covers", "Headspace"]);
}

#[tokio::test]
async fn an_artist_musicbrainz_links_needs_no_shared_release() {
    let rig = Rig::quick().await;
    deezer_lists(
        &rig,
        json!([{"id": 2, "title": "Headspace", "record_type": "single", "release_date": "2019-04-05"}]),
    )
    .await;
    apple_finds(&rig, &[NAMESAKE], Duration::ZERO).await;
    apple_albums_of(&rig, NAMESAKE, a_namesakes()).await;
    apple_albums_of(&rig, APPLE, covers()).await;
    assert_eq!(titles(&whole(&rig).await), ["Headspace"]);

    rig.service.link_artists(THEM, APPLE);

    assert_eq!(titles(&whole(&rig).await), ["LEVELS", "2020 Covers", "Headspace"]);
}

#[tokio::test]
async fn a_barcode_says_an_album_is_listed_or_gives_deezers_own() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[APPLE], Duration::ZERO).await;
    let mut theirs = covers();
    theirs.push(album_result(
        APPLE,
        13,
        "Inside My Mind - Single",
        1,
        "2019-01-01",
        "859711111111.jpg",
    ));
    theirs.push(album_result(
        APPLE,
        14,
        "Left Off",
        10,
        "2015-03-03",
        "859722222222.jpg",
    ));
    apple_albums_of(&rig, APPLE, theirs).await;
    for (barcode, doc) in [
        (
            "859711111111",
            json!({"id": 2, "title": "Headspace", "nb_tracks": 1, "explicit_lyrics": false}),
        ),
        (
            "859722222222",
            json!({"id": 77, "title": "Left Off", "nb_tracks": 10, "explicit_lyrics": false, "available": true}),
        ),
    ] {
        Mock::given(path(format!("/album/upc:{barcode}")))
            .respond_with(ok(doc.to_string()))
            .with_priority(1)
            .mount(&rig.deezer)
            .await;
    }

    let list = whole(&rig).await;

    assert_eq!(titles(&list), ["LEVELS", "Left Off", "2020 Covers", "Headspace"]);
    assert_eq!(list[1].deezer_id, "77");
}

#[tokio::test]
async fn an_album_whose_barcode_goes_unanswered_waits_for_the_next_ask() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[APPLE], Duration::ZERO).await;
    let mut theirs = covers();
    theirs.push(album_result(
        APPLE,
        14,
        "Left Off",
        10,
        "2015-03-03",
        "859722222222.jpg",
    ));
    apple_albums_of(&rig, APPLE, theirs).await;
    Mock::given(path("/album/upc:859722222222"))
        .respond_with(ok(QUOTA))
        .with_priority(1)
        .mount(&rig.deezer)
        .await;

    assert_eq!(titles(&whole(&rig).await), ["LEVELS", "2020 Covers", "Headspace"]);
}

#[tokio::test]
async fn a_long_career_is_read_past_its_first_page() {
    let rig = Rig::quick().await;
    let page = |from: i64, count: i64| {
        let rows: Vec<Value> = (from..from + count)
            .map(|at| {
                json!({"id": at, "title": format!("Record {at}"), "record_type": "album",
                    "release_date": "2001-02-03"})
            })
            .collect();
        json!({ "total": 130, "data": rows }).to_string()
    };
    Mock::given(path(format!("/artist/{THEM}/albums")))
        .and(query_param("index", "100"))
        .respond_with(ok(page(101, 30)))
        .with_priority(1)
        .mount(&rig.deezer)
        .await;
    rig.deezer_answers(&format!("/artist/{THEM}/albums"), &page(1, 100), Duration::ZERO)
        .await;
    rig.apple_nothing().await;

    assert_eq!(rig.service.get_artist_albums(THEM, NAME).await.len(), 100);
    assert_eq!(whole(&rig).await.len(), 130);
}

#[tokio::test]
async fn a_silent_apple_changes_nothing() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&rig.apple)
        .await;

    assert_eq!(titles(&whole(&rig).await), ["LEVELS", "Headspace"]);
}

#[tokio::test]
async fn a_slow_apple_is_never_waited_for() {
    let rig = Rig::quick().await;
    deezer_lists(&rig, levels()).await;
    apple_finds(&rig, &[APPLE], Duration::from_millis(400)).await;
    apple_albums_of(&rig, APPLE, covers()).await;

    let listed = rig.service.get_artist_albums(THEM, NAME).await;
    let WholeList::Coming(coming) = rig.service.whole_artist_list(THEM, NAME, listed) else {
        panic!("the list is still being put together");
    };
    assert!(coming.clone().now_or_never().is_none());
    assert_eq!(coming.await.len(), 3);
}

#[tokio::test]
async fn a_search_deezer_has_no_album_for_lists_the_one_apple_has() {
    let rig = Rig::quick().await;
    rig.deezer_answers(
        "/search/album",
        r#"{"data":[{"id":1,"title":"LEVELS","record_type":"album","nb_tracks":11,"artist":{"name":"Fame on Fire"}}]}"#,
        Duration::ZERO,
    )
    .await;
    Mock::given(path("/search"))
        .and(query_param("entity", "album"))
        .respond_with(ok(results(covers().into_iter().skip(1).collect())))
        .mount(&rig.apple)
        .await;

    let by_artist = rig.service.search_albums_raced("fame on fire", 10).await;
    assert_eq!(titles(&by_artist.rows), ["LEVELS"]);
    assert_eq!(rig.apple_asked().await, 0);

    let by_name = rig
        .service
        .search_albums_raced("fame on fire 2020 covers", 10)
        .await;
    assert_eq!(titles(&by_name.rows), ["2020 Covers", "LEVELS"]);
    assert!(!by_name.from_apple);
}
