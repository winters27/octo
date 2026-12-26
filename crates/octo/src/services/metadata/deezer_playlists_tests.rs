use std::sync::Arc;

use chrono::{Datelike, Timelike};
use octo_core::settings::{AppSettings, SettingsStore};

use super::*;
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
use crate::services::test_support::{Matching, Routes};

const QUOTA_ENVELOPE: &str = r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#;
const NO_DATA_ENVELOPE: &str = r#"{"error":{"type":"DataException","message":"no data","code":800}}"#;

async fn deezer(routes: Vec<(&str, Vec<&str>)>) -> (DeezerMetadataService, Routes, wiremock::MockServer) {
    let routes = Routes::new(routes, Matching::IgnoreCase);
    let server = routes.serve().await;
    let settings = SettingsStore::for_tests(AppSettings::default());
    let http = Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new())));
    let service = DeezerMetadataService::with_base_url(http, Arc::new(settings), server.uri());
    (service, routes, server)
}

#[tokio::test]
async fn search_playlists_maps_fields_drops_empty_or_private_and_seeds_summary_cache() {
    let body = r#"{"data":[
        {"id":14443550623,"title":"Noël Classiques","public":true,"nb_tracks":42,
         "picture_xl":"https://cdn/xl.jpg","picture_big":"https://cdn/big.jpg",
         "creation_date":"2025-10-19 18:48:29","user":{"id":1,"name":"Chloe"}},
        {"id":222,"title":"Fallback Picture","public":true,"nb_tracks":10,
         "picture_big":"https://cdn/big2.jpg","user":{"name":"Alex"}},
        {"id":333,"title":"Empty List","public":true,"nb_tracks":0,"user":{"name":"Nobody"}},
        {"id":444,"title":"Private List","public":false,"nb_tracks":12,"user":{"name":"Secret"}},
        {"id":555,"title":"   ","public":true,"nb_tracks":5,"user":{"name":"Blank"}}
    ]}"#;
    let (service, routes, _server) = deezer(vec![
        ("/search/playlist", vec![body]),
        ("/playlist/14443550623", vec![NO_DATA_ENVELOPE]),
    ])
    .await;

    let hits = service.search_playlists("playlist de noel", 10).await;

    assert_eq!(hits.len(), 2);
    let first = &hits[0];
    assert_eq!(first.id, "pl-deezer-14443550623");
    assert_eq!(first.external_id, "14443550623");
    assert_eq!(first.provider, "deezer");
    assert_eq!(first.name, "Noël Classiques");
    assert_eq!(first.curator_name.as_deref(), Some("Chloe"));
    assert_eq!(first.track_count, 42);
    assert_eq!(first.cover_url.as_deref(), Some("https://cdn/xl.jpg"));
    let created = first.created_date.expect("creation_date parsed");
    assert_eq!((created.year(), created.month(), created.day()), (2025, 10, 19));
    assert_eq!((created.hour(), created.minute(), created.second()), (18, 48, 29));

    assert_eq!(hits[1].id, "pl-deezer-222");
    assert_eq!(hits[1].cover_url.as_deref(), Some("https://cdn/big2.jpg"));

    // Immediate get_playlist reuses the seeded summary cache without another HTTP call.
    let cached = service
        .get_playlist("14443550623")
        .await
        .expect("seeded from search");
    assert_eq!(cached.name, "Noël Classiques");
    assert_eq!(routes.calls("/playlist/14443550623"), 0);

    // Repeating the same search hits the search cache too.
    let again = service.search_playlists("playlist de noel", 10).await;
    assert_eq!(again.len(), 2);
    assert_eq!(routes.calls("/search/playlist"), 1);
}

#[tokio::test]
async fn get_playlist_reads_creator_description_duration_and_rejects_non_numeric_ids() {
    let body = r#"{"id":1111142221,"title":"Top France","description":"Les tubes du moment",
        "duration":19456,"nb_tracks":100,"picture_xl":"https://cdn/top.jpg",
        "creation_date":"2015-01-09 18:40:00","creator":{"id":2529,"name":"Deezer Charts"}}"#;
    let (service, routes, _server) = deezer(vec![("/playlist/1111142221", vec![body])]).await;

    let pl = service.get_playlist("1111142221").await.expect("found");
    assert_eq!(pl.id, "pl-deezer-1111142221");
    assert_eq!(pl.name, "Top France");
    assert_eq!(pl.description.as_deref(), Some("Les tubes du moment"));
    assert_eq!(pl.curator_name.as_deref(), Some("Deezer Charts"));
    assert_eq!(pl.track_count, 100);
    assert_eq!(pl.duration, 19456);
    assert_eq!(pl.cover_url.as_deref(), Some("https://cdn/top.jpg"));
    assert_eq!(routes.calls("/playlist/1111142221"), 1);

    // Malformed or path-traversal ids are refused locally with zero HTTP requests.
    for bad in ["", "abc", "../album/1", "1111142221/tracks", "-5"] {
        assert!(service.get_playlist(bad).await.is_none(), "bad id '{bad}'");
        assert!(
            service.get_playlist_tracks(bad).await.is_empty(),
            "bad id '{bad}'"
        );
    }
    assert_eq!(routes.calls("/playlist/1111142221"), 1);
}

#[tokio::test]
async fn get_playlist_tracks_maps_fields_and_skips_incomplete_rows() {
    let body = r#"{"total":2,"data":[
        {"id":62710442,"title":"All I Want for Christmas Is You","duration":241,"isrc":"USSM19400325",
         "explicit_lyrics":false,"explicit_content_lyrics":0,
         "artist":{"id":65,"name":"Mariah Carey"},
         "album":{"id":6155526,"title":"Merry Christmas","cover_xl":"https://cdn/mc.jpg"}},
        {"id":99,"title":"Explicit Song","duration":180,"explicit_lyrics":true,"explicit_content_lyrics":1,
         "artist":{"id":77,"name":"Some Artist"},
         "album":{"id":88,"title":"Some Album","cover_medium":"https://cdn/sa.jpg"}},
        {"id":100,"title":"Missing Artist","duration":120},
        {"id":101,"title":"   ","artist":{"id":1,"name":"Blank Title"}}
    ]}"#;
    let (service, routes, _server) = deezer(vec![("/playlist/900/tracks", vec![body])]).await;

    let tracks = service.get_playlist_tracks("900").await;

    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].title, "All I Want for Christmas Is You");
    assert_eq!(tracks[0].artist, "Mariah Carey");
    assert_eq!(tracks[0].artist_id.as_deref(), Some("65"));
    assert_eq!(tracks[0].album.as_deref(), Some("Merry Christmas"));
    assert_eq!(tracks[0].album_id.as_deref(), Some("6155526"));
    assert_eq!(tracks[0].album_cover_url.as_deref(), Some("https://cdn/mc.jpg"));
    assert_eq!(tracks[0].duration, Some(241));
    assert_eq!(tracks[0].isrc.as_deref(), Some("USSM19400325"));
    assert_eq!(tracks[0].explicit_content, Some(0));

    assert_eq!(tracks[1].explicit_content, Some(1));
    assert_eq!(tracks[1].album_cover_url.as_deref(), Some("https://cdn/sa.jpg"));

    // Cached on second read.
    let again = service.get_playlist_tracks("900").await;
    assert_eq!(again.len(), 2);
    assert_eq!(routes.calls("/playlist/900/tracks"), 1);
}

#[tokio::test]
async fn transient_errors_are_never_cached_for_playlists() {
    let search_ok =
        r#"{"data":[{"id":42,"title":"Winter Mix","public":true,"nb_tracks":5,"user":{"name":"DJ"}}]}"#;
    let detail_ok = r#"{"id":42,"title":"Winter Mix","nb_tracks":5,"duration":900,"creator":{"name":"DJ"}}"#;
    let tracks_ok =
        r#"{"total":1,"data":[{"id":1,"title":"Snowman","duration":165,"artist":{"id":2,"name":"Sia"}}]}"#;

    let (service, routes, _server) = deezer(vec![
        ("/search/playlist", vec![QUOTA_ENVELOPE, search_ok]),
        ("/playlist/42/tracks", vec![QUOTA_ENVELOPE, tracks_ok]),
        ("/playlist/42", vec![QUOTA_ENVELOPE, detail_ok]),
    ])
    .await;

    assert!(service.search_playlists("winter", 5).await.is_empty());
    assert!(service.get_playlist("42").await.is_none());
    assert!(service.get_playlist_tracks("42").await.is_empty());

    // After the transient quota clears, all three succeed on retry.
    assert_eq!(
        service.get_playlist("42").await.expect("recovered").name,
        "Winter Mix"
    );
    assert_eq!(service.get_playlist_tracks("42").await.len(), 1);
    assert_eq!(service.search_playlists("winter", 5).await.len(), 1);
    assert_eq!(routes.calls("/search/playlist"), 2);
    assert_eq!(routes.calls("/playlist/42/tracks"), 2);
    assert_eq!(routes.calls("/playlist/42"), 2);
}

#[tokio::test]
async fn no_data_error_is_cached_as_missing_playlist() {
    let (service, routes, _server) = deezer(vec![("/playlist/777", vec![NO_DATA_ENVELOPE])]).await;

    assert!(service.get_playlist("777").await.is_none());
    assert!(service.get_playlist("777").await.is_none());
    assert_eq!(routes.calls("/playlist/777"), 1);
}
