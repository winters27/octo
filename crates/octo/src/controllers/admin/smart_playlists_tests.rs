use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};

use super::{create_smart_playlist, list_smart_playlists, update_smart_playlist};
use crate::services::manage::test_fixture::{Fixture, SongSpec};

async fn json_body(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body");
    (status, serde_json::from_slice(&bytes).expect("JSON"))
}

#[tokio::test]
async fn the_admin_editor_gets_widened_rules_back_as_it_sent_them() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture
        .add_song(SongSpec {
            year: 1995,
            ..SongSpec::new(lib, "s1", "Happy")
        })
        .await;
    let sent = json!({
        "matchMode": "any",
        "rules": [
            { "field": "loved", "op": "is", "value": true },
            { "field": "bpm", "op": "between", "value": [120, 130] },
            { "matchMode": "all", "rules": [
                { "field": "tag:mood", "op": "is", "value": "happy" },
                { "field": "year", "op": "gte", "value": 1990 }
            ] },
            { "field": "genre", "op": "endswith", "value": "wave" }
        ],
        "sort": [{ "field": "year", "order": "desc" }, { "field": "title", "order": "asc" }],
        "limitPercent": 10
    });
    let (status, created) = json_body(
        create_smart_playlist(
            State(fixture.app_state()),
            None,
            Bytes::from(json!({ "name": "Mixed", "rules": sent }).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let kept = &created["playlist"]["rules"];
    assert_eq!(
        kept["rules"][2]["rules"].as_array().map(Vec::len),
        Some(2),
        "the nested group"
    );
    assert_eq!(kept["sort"][1]["field"], "title", "the second sort key");
    assert_eq!(*kept, sent);
    assert!(created["playlist"].get("problem").is_none(), "{created}");

    let (_, listed) = json_body(list_smart_playlists(State(fixture.app_state()), None).await).await;
    assert_eq!(listed["playlists"][0]["rules"], sent);

    let id = created["playlist"]["id"].as_str().expect("an id").to_string();
    let (status, renamed) = json_body(
        update_smart_playlist(
            State(fixture.app_state()),
            axum::extract::Path(id),
            None,
            Bytes::from(json!({ "name": "Renamed" }).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(
        renamed["playlist"]["rules"], sent,
        "a rename leaves the rules alone"
    );

    let (status, refused) = json_body(
        create_smart_playlist(
            State(fixture.app_state()),
            None,
            Bytes::from(
                json!({ "name": "Gone", "rules": { "matchMode": "all", "rules": [
                    { "field": "missing", "op": "is", "value": true }
                ] } })
                .to_string(),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refused["error"],
        "Missing, trashed and unreadable songs can't be part of a saved playlist."
    );
}

fn in_playlist(id: &str) -> Value {
    json!({ "matchMode": "all", "rules": [{ "field": "playlist", "op": "inplaylist", "value": id }] })
}

#[tokio::test]
async fn the_admin_editor_refuses_a_missing_playlist_or_a_loop_before_saving() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    let create = |name: &str, rules: Value| {
        let state = fixture.app_state();
        let body = Bytes::from(json!({ "name": name, "rules": rules }).to_string());
        async move { json_body(create_smart_playlist(State(state), None, body).await).await }
    };

    let (status, refused) = create("Broken", in_playlist("pl-none")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"], "That playlist can't be used in these rules.");
    let (_, listed) = json_body(list_smart_playlists(State(fixture.app_state()), None).await).await;
    assert_eq!(
        listed["playlists"].as_array().map(Vec::len),
        Some(0),
        "nothing was saved"
    );

    let (status, first) = create("First", json!({ "matchMode": "all", "rules": [] })).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let first_id = first["playlist"]["id"].as_str().expect("an id").to_string();
    let (status, second) = create("Second", in_playlist(&first_id)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a smart playlist may use one that names none: {second}"
    );
    let second_id = second["playlist"]["id"].as_str().expect("an id").to_string();

    let (status, refused) = json_body(
        update_smart_playlist(
            State(fixture.app_state()),
            axum::extract::Path(first_id.clone()),
            None,
            Bytes::from(json!({ "rules": in_playlist(&second_id) }).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["error"],
        "A smart playlist can't use another smart playlist that uses one."
    );
    let (_, listed) = json_body(list_smart_playlists(State(fixture.app_state()), None).await).await;
    let kept = listed["playlists"]
        .as_array()
        .expect("playlists")
        .iter()
        .find(|pl| pl["id"] == first_id.as_str())
        .expect("the first playlist")
        .clone();
    assert_eq!(
        kept["rules"]["rules"].as_array().map(Vec::len),
        Some(0),
        "the loop was not saved"
    );
}
