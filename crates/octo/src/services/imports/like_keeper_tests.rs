use octo_core::settings::{AppSettings, SubsonicSettings};
use serde_json::json;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::app::AppState;

fn navidrome(request: &Request) -> ResponseTemplate {
    let path = request.url.path();
    let answer = |body: Value| {
        let mut envelope = json!({"status": "ok", "version": "1.16.1"});
        if let (Some(envelope), Value::Object(body)) = (envelope.as_object_mut(), body) {
            envelope.extend(body);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "subsonic-response": envelope }))
    };
    let query = request.url.query().unwrap_or_default();
    if !query.contains("t=good") {
        return answer(
            json!({"status": "failed", "error": {"code": 40, "message": "Wrong username or password"}}),
        );
    }
    if path.ends_with("getArtists") {
        return answer(json!({"artists": {"index": [
            {"name": "B", "artist": [{"id": "ar-1", "name": "Beyoncé"}]},
            {"name": "P", "artist": [{"id": "ar-2", "name": "Portishead"}]},
        ]}}));
    }
    if path.ends_with("getStarred2") {
        return answer(
            json!({"starred2": {"song": [{"id": "s1"}], "album": [{"id": "al-1"}], "artist": [{"id": "ar-1"}]}}),
        );
    }
    if query.contains("gone") {
        return answer(json!({"status": "failed", "error": {"code": 70, "message": "not found"}}));
    }
    answer(json!({}))
}

fn sign_in(token: &str) -> SubsonicCredential {
    let values = [("u", "amy"), ("t", token), ("s", "salt")].map(|(k, v)| (k.to_string(), v.to_string()));
    SubsonicCredential::from(values.iter().map(|(k, v)| (k, v))).expect("a sign-in")
}

#[tokio::test]
async fn navidrome_takes_likes_only_from_the_person_and_a_changed_password_is_forgotten() {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(navidrome).mount(&server).await;
    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    });
    let keeper = NavidromeLikeKeeper::new(
        state.subsonic_proxy.clone(),
        state.navidrome_identity.clone(),
        Arc::clone(&state.family_credentials),
        Arc::clone(&state.album_ownership),
        Arc::clone(&state.generated_playlists),
    );
    assert!(!keeper.can_sign_in("amy"));
    assert_eq!(keeper.favorites("amy").await, Err(CannotRead::NoSignIn));

    keeper.signed_in("Amy", &sign_in("good"));
    let favorites = keeper.favorites("amy").await.expect("read");
    let expected = [
        (LikeKind::Song, "s1".to_string()),
        (LikeKind::Album, "al-1".to_string()),
        (LikeKind::Artist, "ar-1".to_string()),
    ];
    assert_eq!(favorites, HashSet::from(expected));
    let beside = SavedBeside {
        albums: Vec::new(),
        artists: vec!["Beyonce".into(), "Nobody".into()],
    };
    let found = keeper.find("amy", &beside).await.expect("read");
    assert_eq!(found.artists, [Some("ar-1".to_string()), None]);
    let like = |kind, id: &str| NewLike {
        kind,
        id: id.into(),
        liked_utc: String::new(),
    };
    assert_eq!(
        keeper.give("amy", &like(LikeKind::Artist, "ar-2")).await,
        Gave::Done
    );
    assert_eq!(
        keeper.give("amy", &like(LikeKind::Song, "gone")).await,
        Gave::Refused
    );
    let asked = server.received_requests().await.expect("the calls");
    assert!(asked.iter().any(|call| {
        call.url.path().ends_with("star")
            && call
                .url
                .query()
                .is_some_and(|query| query.contains("artistId=ar-2"))
    }));

    keeper.signed_in("amy", &sign_in("old"));
    assert_eq!(keeper.favorites("amy").await, Err(CannotRead::NoSignIn));
    assert!(
        !keeper.can_sign_in("amy"),
        "a sign-in Navidrome refuses is not kept"
    );
}

#[tokio::test]
async fn navidrome_keeper_resolves_albums_and_artists_filed_in_their_own_language() {
    use octo_core::common::CatalogNames;
    use octo_core::common::clock::Clock;

    use super::super::import_likes::SavedAlbum;
    use crate::services::library::{AlbumOwnership, LibrarySnapshot, quality_upgrade_worker::LibrarySongRow};
    use crate::services::local::{LocalSongMapping, test_support::FakeLocalLibrary};

    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(|request: &Request| {
            let path = request.url.path();
            if path.ends_with("getArtists") {
                return ResponseTemplate::new(200).set_body_json(json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "artists": { "index": [{ "name": "Z", "artist": [{"id": "ar-jay-own", "name": "周杰倫"}] }] }
                    }
                }));
            }
            ResponseTemplate::new(200)
                .set_body_json(json!({"subsonic-response": {"status": "ok", "version": "1.16.1"}}))
        })
        .mount(&server)
        .await;

    let state = AppState::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            url: Some(server.uri()),
            ..Default::default()
        },
        ..Default::default()
    });
    let local = Arc::new(FakeLocalLibrary::default());
    local.own_named.lock().push(LocalSongMapping {
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        catalog_names: Some(CatalogNames {
            title: "Rice Field".into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            ..Default::default()
        }),
        ..Default::default()
    });

    let rows = vec![LibrarySongRow {
        id: "rice-1".into(),
        path: "周杰倫/魔杰座/01 - 稻香.flac".into(),
        title: "稻香".into(),
        artist: "周杰倫".into(),
        album: Some("魔杰座".into()),
        album_id: Some("al-capricorn-own".into()),
        album_artist: Some("周杰倫".into()),
        duration: Some(223),
        ..Default::default()
    }];
    let snapshot = Arc::new(
        LibrarySnapshot::with(
            Arc::new(move |start, _| {
                let page = if start == 0 { rows.clone() } else { Vec::new() };
                let count = page.len();
                Box::pin(async move { Some((page, count)) })
            }),
            Clock::system(),
        )
        .with_own_named({
            let local = Arc::clone(&local);
            Arc::new(move || local.mappings_in_their_own_language())
        }),
    );
    let album_ownership = Arc::new(AlbumOwnership::new(
        Arc::new(move |_| {
            let snapshot = Arc::clone(&snapshot);
            Box::pin(async move { snapshot.current().await })
        }),
        Arc::new(|_, _| Box::pin(async { None })),
        Arc::new(|_| None),
    ));
    let keeper = NavidromeLikeKeeper::new(
        state.subsonic_proxy.clone(),
        state.navidrome_identity.clone(),
        Arc::clone(&state.family_credentials),
        album_ownership,
        Arc::clone(&state.generated_playlists),
    )
    .with_filed_names(local);
    keeper.signed_in("Amy", &sign_in("good"));

    let beside = SavedBeside {
        albums: vec![SavedAlbum {
            title: "Capricorn".into(),
            artist: "Jay Chou".into(),
        }],
        artists: vec!["Jay Chou".into()],
    };
    let found = keeper.find("amy", &beside).await.expect("found");
    assert_eq!(found.albums, [Some("al-capricorn-own".to_string())]);
    assert_eq!(found.artists, [Some("ar-jay-own".to_string())]);
}

#[test]
fn own_language_annotation_kinds_deduplicates_multi_track_album_and_artist_queries() {
    use octo_core::common::CatalogNames;

    use super::super::import_likes::SavedAlbum;
    use crate::services::local::LocalSongMapping;

    let mapping = |title: &str, cat_title: &str| LocalSongMapping {
        title: title.into(),
        artist: "周杰倫".into(),
        album: "魔杰座".into(),
        catalog_names: Some(CatalogNames {
            title: cat_title.into(),
            artist: "Jay Chou".into(),
            album: "Capricorn".into(),
            album_artist: "Jay Chou".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mappings = vec![
        mapping("稻香", "Rice Field"),
        mapping("給我一首歌的時間", "Give Me the Time of a Song"),
        mapping("蘭亭序", "Orchid Pavilion"),
    ];
    let beside = SavedBeside {
        albums: vec![SavedAlbum {
            title: "Capricorn".into(),
            artist: "Jay Chou".into(),
        }],
        artists: vec!["Jay Chou".into()],
    };
    let (kinds, album_slots, artist_offset, artist_slots) =
        own_language_annotation_kinds(&beside, &mappings, &[true], &[true]);
    assert_eq!(kinds.len(), 2, "expected 1 album + 1 artist query: {kinds:?}");
    assert_eq!(album_slots, [0]);
    assert_eq!(artist_offset, 1);
    assert_eq!(artist_slots, [0]);
}
