use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::{Value, json};

use super::{create_smart_playlist, list_smart_playlists, preview_smart_playlist, update_smart_playlist};
use crate::services::manage::rules::Rules;
use crate::services::manage::selection::Viewer;
use crate::services::manage::smart::SmartSave;
use crate::services::manage::test_fixture::{Fixture, START_MS, SongSpec};
use crate::services::migration::reader::{NdRulesContext, convert_navidrome_smart_rules};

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

async fn add_songs(fixture: &Fixture, lib: i64, from: usize, to: usize) {
    fixture
        .exec(&format!(
            "WITH RECURSIVE n(i) AS (SELECT {from} UNION ALL SELECT i + 1 FROM n WHERE i < {to})
             INSERT INTO song (id, id_source, lib, rel_path, last_rel_path, birth_utc, created_utc,
                 created_source, updated_utc, title, artist, album, album_artist, year, genre, duration,
                 size, mtime_ns, suffix)
             SELECT printf('s%05d', i), 'minted', {lib}, CAST(printf('Album/s%05d.flac', i) AS BLOB),
                 CAST(printf('Album/s%05d.flac', i) AS BLOB), {START_MS}, {START_MS}, 'first-sight',
                 {START_MS}, printf('Song %05d', i), 'Artist', 'Album', 'Artist', 2020, 'Pop', 180.0,
                 1000, 7, 'flac'
             FROM n"
        ))
        .await;
}

async fn counts_on_every_surface(
    fixture: &Fixture,
    builder: &Value,
    editor: &Value,
    round: &str,
) -> Vec<(&'static str, Value, Value, Value)> {
    let viewer = Viewer::new("owner", true, None, false, false);
    let rules = Rules::from_value(builder).expect("the builder's rules");
    let preview = fixture
        .service
        .preview_smart(&viewer, &rules, 100)
        .await
        .expect("the builder's preview");
    let saved = fixture
        .service
        .save_smart(
            &viewer,
            SmartSave {
                id: None,
                name: Some(format!("Builder {round}")),
                comment: None,
                public: Some(false),
                rules,
            },
        )
        .await
        .expect("the builder's save");
    let mut out = vec![(
        "builder",
        preview["total"].clone(),
        preview["plays"].clone(),
        saved["songCount"].clone(),
    )];

    let (status, preview) = json_body(
        preview_smart_playlist(
            State(fixture.app_state()),
            None,
            Bytes::from(json!({ "rules": editor }).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let (status, created) = json_body(
        create_smart_playlist(
            State(fixture.app_state()),
            None,
            Bytes::from(json!({ "name": format!("Editor {round}"), "rules": editor }).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    out.push((
        "editor",
        preview["total"].clone(),
        preview["plays"].clone(),
        created["playlist"]["songCount"].clone(),
    ));

    let stored = fixture
        .service
        .get_smart(&viewer, "nd-1")
        .await
        .expect("the migrated playlist");
    let rules = Rules::from_value(&stored["rules"]).expect("the migrated rules");
    let preview = fixture
        .service
        .preview_smart(&viewer, &rules, 100)
        .await
        .expect("the migrated preview");
    out.push((
        "migration",
        preview["total"].clone(),
        preview["plays"].clone(),
        stored["songCount"].clone(),
    ));
    out
}

#[tokio::test]
async fn rules_without_a_limit_show_and_play_the_same_count_from_every_surface() {
    let fixture = Fixture::start().await;
    let lib = fixture.add_library("main").await;
    let rule = json!([{ "field": "year", "op": "gt", "value": 2014 }]);
    let builder =
        json!({ "matchMode": "all", "rules": rule, "sort": [{ "field": "title", "order": "asc" }] });
    let editor = json!({ "matchMode": "all", "rules": rule, "sort": "title", "order": "asc" });
    let none = HashMap::new();
    let migrated = convert_navidrome_smart_rules(
        r#"{"all":[{"gt":{"year":2014}}]}"#,
        &NdRulesContext {
            playlist_id: "nd-1",
            owner_username: "owner",
            playlists: &none,
        },
    )
    .expect("the Navidrome rules convert");
    assert_eq!(migrated, json!({ "matchMode": "all", "rules": rule }));

    fixture
        .state
        .user_data
        .open_store()
        .await
        .expect("the user data store");
    let text = migrated.to_string();
    fixture
        .state
        .user_data
        .live_store()
        .expect("the user data store is open")
        .write(move |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO playlist (id, owner, name, comment, public, rules_json, created_utc, updated_utc)
                 VALUES ('nd-1', 'owner', 'Migrated', '', 0, ?1, '2026-12-09T00:00:00Z', '2026-12-09T00:00:00Z')",
                [&text],
            )?;
            Ok(())
        })
        .await
        .expect("the migrated playlist row");
    fixture.state.user_data.playlists_changed();

    add_songs(&fixture, lib, 1, 250).await;
    for (surface, shown, plays, played) in counts_on_every_surface(&fixture, &builder, &editor, "first").await
    {
        assert_eq!(
            (shown, plays, played),
            (json!(250), json!(250), json!(250)),
            "{surface}: past the old 200, every song plays"
        );
    }

    add_songs(&fixture, lib, 251, 2_050).await;
    for (surface, shown, plays, played) in
        counts_on_every_surface(&fixture, &builder, &editor, "second").await
    {
        assert_eq!(
            (shown, plays, played),
            (json!(2_050), json!(2_000), json!(2_000)),
            "{surface}: the preview says how many match and how many play"
        );
    }
}
