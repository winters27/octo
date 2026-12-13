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
