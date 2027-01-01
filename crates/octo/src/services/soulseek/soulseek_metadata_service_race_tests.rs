//! The metadata service and the search service over it when Deezer goes quiet mid-search: what
//! the raced artist and album searches list, and what they leave unsettled and unkept.

use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::services::common::ExternalSearchService;
use crate::services::metadata::race_rig::{
    DEEZER_ALBUMS, EMPTY_LIST, HANS_ZIMMER, Rig, SOUNDTRACK, apple_coded, deezer_artists,
    followed_deezer_artist,
};

const HUNG: Duration = Duration::from_secs(5);
const PROVIDER: &str = SoulseekMetadataService::PROVIDER_NAME;

fn service_over(rig: &Rig) -> (SoulseekMetadataService, Arc<ExternalIdRegistry>) {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let service = SoulseekMetadataService::new(
        Arc::new(YouTubeResolver::with_base_url(Some("http://127.0.0.1:0"))),
        registry.clone(),
        Arc::new(rig.service.clone()),
        Arc::new(CoverArtAggregator::new(Vec::new())),
        None,
    );
    (service, registry)
}

fn settled_artist(registry: &ExternalIdRegistry, id: &str) -> Option<String> {
    registry
        .lookup(id)
        .expect("the artist is registered")
        .snapshot()
        .external_artist_id
}

/// A search Apple answered lists Apple's artist, and leaves the name unsettled: the next search,
/// with Deezer back, settles on Deezer's artist.
#[tokio::test]
async fn a_raced_apple_artist_is_listed_but_never_settled() {
    let rig = Rig::quick().await;
    rig.deezer_answers_once("/search/artist", EMPTY_LIST, HUNG).await;
    rig.deezer_answers("/search/artist", &deezer_artists(), Duration::ZERO)
        .await;
    rig.apple_artists().await;
    let (service, registry) = service_over(&rig);

    let artists = service.search_artists_raced("hans zimmer", 5).await;

    let hans = artists
        .iter()
        .find(|artist| artist.name == "Hans Zimmer")
        .expect("Apple's artist is listed");
    assert_eq!(settled_artist(&registry, &hans.id), None);

    rig.settled().await;
    let artists = service.search_artists_raced("hans zimmer", 5).await;
    let hans = artists
        .iter()
        .find(|artist| artist.name == "Hans Zimmer")
        .expect("Deezer's artist is listed");
    assert_eq!(
        settled_artist(&registry, &hans.id),
        Some(followed_deezer_artist())
    );
}

/// An artist page whose Deezer is quiet: its releases' search races, so the page lists Apple's
/// releases; the artist's choice is settled nowhere (the routing, the library page's pick) and
/// Apple is asked for no top songs, in either start order of the page's two searches.
#[tokio::test]
async fn an_artist_pages_release_search_races_and_settles_nothing() {
    for page_first in [true, false] {
        for library_page in [false, true] {
            let rig = Rig::new(Duration::from_millis(700), Duration::from_millis(150)).await;
            rig.deezer_answers("/search/artist", EMPTY_LIST, HUNG).await;
            rig.apple_artists().await;
            rig.apple_lookups().await;
            let (service, registry) = service_over(&rig);
            let id = registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some("Hans Zimmer".into()),
                ..Default::default()
            });
            let titles = vec!["Interstellar".to_string()];
            let owned: Option<&[String]> = library_page.then_some(titles.as_slice());

            let (albums, _) = if page_first {
                let svc = service.clone();
                let page_id = id.clone();
                let page = tokio::spawn(async move { svc.get_artist(PROVIDER, &page_id).await });
                rig.wait_for_deezer("/search/artist").await;
                let albums = service.get_artist_albums_for_library(PROVIDER, &id, owned).await;
                (albums, page.await.expect("the page's artist search ends"))
            } else {
                let svc = service.clone();
                let albums_id = id.clone();
                let titles = titles.clone();
                let albums = tokio::spawn(async move {
                    let owned: Option<&[String]> = library_page.then_some(titles.as_slice());
                    svc.get_artist_albums_for_library(PROVIDER, &albums_id, owned)
                        .await
                });
                rig.wait_for_a_watch().await;
                let page = service.get_artist(PROVIDER, &id).await;
                (albums.await.expect("the page's release search ends"), page)
            };

            let context = format!("page_first: {page_first}, library_page: {library_page}");
            assert!(!albums.is_empty(), "Apple's releases are listed: {context}");
            assert_eq!(settled_artist(&registry, &id), None, "{context}");
            assert!(service.inner.library_picks.lock().is_empty(), "{context}");
            assert_eq!(rig.apple_searches("musicArtist").await, 1, "{context}");
            let top = rig
                .apple_requests()
                .await
                .iter()
                .filter(|request| {
                    let query: Vec<(String, String)> = request.url.query_pairs().into_owned().collect();
                    query.contains(&("id".to_string(), HANS_ZIMMER.to_string()))
                        && query.contains(&("entity".to_string(), "song".to_string()))
                })
                .count();
            assert_eq!(top, 0, "no top songs were asked of Apple: {context}");
        }
    }
}

/// A raced album answer is for that search only: the search service keeps nothing of it, so the
/// next search asks Deezer and lists Deezer's albums.
#[tokio::test]
async fn quiet_deezer_a_raced_album_answer_is_not_kept_for_the_next_search() {
    let rig = Rig::quick().await;
    rig.deezer_answers_once("/search/album", EMPTY_LIST, HUNG).await;
    rig.deezer_answers("/search/album", DEEZER_ALBUMS, Duration::ZERO)
        .await;
    rig.apple_albums().await;
    let (service, _) = service_over(&rig);
    // The YouTube Music half, pointed at an address that refuses at once: albums never ask it,
    // and neither does this test.
    use crate::services::discovery_sources::DiscoverySourcesClient;
    use crate::services::you_tube::you_tube_music_client::YouTubeMusicClient;
    let refused = "http://127.0.0.1:0";
    let search = ExternalSearchService::new(
        Arc::new(service),
        None,
        None,
        Arc::new(YouTubeMusicClient::with_shim_url(Some(refused))),
        Arc::new(DiscoverySourcesClient::with_shim_url(Some(refused))),
        Arc::new(ExternalIdRegistry::in_memory()),
    );

    let first = search.get_albums("interstellar", 10).await;

    assert!(first.iter().any(|album| album.title == SOUNDTRACK), "{first:?}");
    rig.settled().await;
    let second = search.get_albums("interstellar", 10).await;
    assert_eq!(second.len(), 1, "{second:?}");
    assert_eq!(second[0].title, "Deezer Only");
    // And Deezer's answer is what is kept now.
    let third = search.get_albums("interstellar", 10).await;
    assert_eq!(third[0].title, "Deezer Only");
    assert_eq!(rig.deezer_asked("/search/album").await, 2);
}

/// A Closed catalog still sends artist searches to Deezer, so they can race: Apple's artist is
/// listed and settles nothing, although Apple answers the searches in that state.
#[tokio::test]
async fn a_closed_catalog_raced_artist_is_never_settled() {
    let rig = Rig::quick().await;
    rig.closed().await;
    rig.deezer_answers("/search/artist", EMPTY_LIST, HUNG).await;
    rig.apple_artists().await;
    let (service, registry) = service_over(&rig);

    let artists = service.search_artists_raced("hans zimmer", 5).await;

    let hans = artists
        .iter()
        .find(|artist| artist.name == "Hans Zimmer")
        .expect("Apple's artist is listed");
    assert_eq!(settled_artist(&registry, &hans.id), None);
}

/// A name already settled stays settled by the id it has: the settle guard only keeps an Apple id
/// out, it never unsettles. While Apple answers the searches (Unreachable) an Apple artist does
/// settle, as before.
#[tokio::test]
async fn an_apple_artist_settles_while_apple_answers_the_searches() {
    let rig = Rig::quick().await;
    rig.apple_artists().await;
    // Deezer stays unreachable through the search: the read of /infos that a page answered from
    // Apple starts gets no answer in time, so the reach never leaves Unreachable under the test
    // (the mock Deezer would answer it at once and end Unreachable).
    rig.deezer_answers("/infos", EMPTY_LIST, HUNG).await;
    rig.unreachable().await;
    let (service, registry) = service_over(&rig);

    let artists = service.search_artists_raced("hans zimmer", 5).await;

    let hans = artists
        .iter()
        .find(|artist| artist.name == "Hans Zimmer")
        .expect("Apple's artist is listed");
    assert_eq!(
        settled_artist(&registry, &hans.id),
        Some(apple_coded(HANS_ZIMMER))
    );
}

/// An artist page lists what Deezer has without waiting for a slow Apple, and says more is
/// coming; asked again, it lists the album Deezer lacks, which opens with its songs.
#[tokio::test]
async fn an_artist_page_answers_at_once_and_gains_the_album_deezer_lacks() {
    use crate::services::metadata::race_rig::ok;
    use serde_json::json;
    use wiremock::Mock;
    use wiremock::matchers::{path, query_param};

    let rig = Rig::quick().await;
    rig.deezer_answers(
        "/search/artist",
        r#"{"data":[{"id":7046191,"name":"Fame on Fire","nb_fan":13274}]}"#,
        Duration::ZERO,
    )
    .await;
    rig.deezer_answers(
        "/artist/7046191/albums",
        r#"{"total":1,"data":[{"id":1,"title":"LEVELS","record_type":"album","release_date":"2020-09-25","nb_tracks":11}]}"#,
        Duration::ZERO,
    )
    .await;
    let artist = json!({"wrapperType": "artist", "artistId": 9, "artistName": "Fame on Fire"});
    let album = |id: u64, name: &str, tracks: i32, day: &str| {
        json!({"wrapperType": "collection", "collectionId": id, "collectionName": name, "artistId": 9,
            "artistName": "Fame on Fire", "trackCount": tracks, "releaseDate": format!("{day}T07:00:00Z"),
            "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/c.png/100x100bb.jpg"})
    };
    let covers = album(12, "2020 Covers - EP", 4, "2020-01-21");
    let song = |at: i32, title: &str| {
        json!({"wrapperType": "track", "kind": "song", "trackId": 500 + at, "collectionId": 12,
            "collectionName": "2020 Covers - EP", "trackName": title, "artistId": 9,
            "artistName": "Fame on Fire", "trackNumber": at, "discNumber": 1, "trackTimeMillis": 200_000})
    };
    Mock::given(path("/search"))
        .respond_with(
            ok(json!({"resultCount": 1, "results": [artist]}).to_string())
                .set_delay(Duration::from_millis(300)),
        )
        .mount(&rig.apple)
        .await;
    Mock::given(path("/lookup"))
        .and(query_param("entity", "album"))
        .respond_with(ok(json!({"resultCount": 3, "results": [
            artist, album(11, "LEVELS", 11, "2020-09-25"), covers,
        ]})
        .to_string()))
        .mount(&rig.apple)
        .await;
    Mock::given(path("/lookup"))
        .and(query_param("entity", "song"))
        .respond_with(ok(json!({"resultCount": 3, "results": [
            covers, song(1, "Circles"), song(2, "Roxanne"),
        ]})
        .to_string()))
        .mount(&rig.apple)
        .await;
    let (service, registry) = service_over(&rig);
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some("Fame on Fire".into()),
        ..Default::default()
    });
    let ask = ArtistPageOf::Named {
        provider: PROVIDER,
        id: &id,
        library_titles: None,
        strict: false,
    };
    let titles = |page: &ArtistPage| {
        page.albums
            .iter()
            .map(|album| album.title.clone())
            .collect::<Vec<_>>()
    };

    let first = service.get_artist_page(ask).await;
    assert_eq!(titles(&first), ["LEVELS"]);
    assert!(first.more_coming);

    let mut page = first;
    for _ in 0..500 {
        if !page.more_coming {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        page = service.get_artist_page(ask).await;
    }
    assert_eq!(titles(&page), ["LEVELS", "2020 Covers"]);
    let added = &page.albums[1];
    assert_eq!(added.release_types, ["ep"]);
    assert_eq!((added.year, added.song_count), (Some(2020), Some(4)));

    let opened = service
        .get_album(PROVIDER, &added.id)
        .await
        .expect("the album opens");
    let songs: Vec<&str> = opened.songs.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(songs, ["Circles", "Roxanne"]);
    let song = service
        .get_song(PROVIDER, &opened.songs[0].id)
        .await
        .expect("its song plays and downloads by its own id");
    assert_eq!(song.album, "2020 Covers");
}
