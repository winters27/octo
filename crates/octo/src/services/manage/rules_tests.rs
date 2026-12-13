//! Rule reading in both forms, the one checker, the use checks, the widened smart playlist
//! saves, the bound playlist read, the annotation walk reads and `octo_in_set`.

use std::collections::HashSet;
use std::sync::Arc;

use octo_core::common::Clock;
use octo_store::Store;
use serde_json::{Value, json};

use super::rules::{
    Field, Group, MatchMode, Node, RULES_MAX_BYTES, RuleUse, Rules, SortKey, check_use, parse_sort, validate,
    words,
};
use crate::services::own_library::schema;
use crate::services::user_data::rule_fns::{self, IdSets, SetScope};
use crate::services::user_data::store::{
    annotation_group_ids_sql, annotation_groups_sql, annotation_ids_sql,
};
use crate::services::user_data::{
    AnnColumn, AnnGroup, AnnValue, ItemType, SmartPlaylistRules, SmartRule, UserAnnotation, UserDataError,
    UserDataService,
};

fn rules(value: Value) -> Rules {
    Rules::from_value(&value).expect("the rules read")
}

/// The words a rule set is refused with, whether reading or the checker refuses it.
fn refused(value: Value) -> String {
    match Rules::from_value(&value) {
        Err(error) => error.message,
        Ok(read) => validate(&read).expect_err("the checker refuses").message,
    }
}

fn nested(levels: usize) -> Value {
    let mut group = json!({"matchMode": "all", "rules": [{"field": "year", "op": "gt", "value": 1}]});
    for _ in 0..levels {
        group = json!({"matchMode": "any", "rules": [group]});
    }
    group
}

async fn service() -> (Arc<UserDataService>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let service = UserDataService::new(dir.path(), Clock::system());
    service.open_store().await.expect("userdata opens");
    (service, dir)
}

fn ann(id: &str, rating: i32, plays: i64, played: Option<&str>) -> UserAnnotation {
    UserAnnotation {
        item_id: id.to_string(),
        starred: false,
        starred_utc: None,
        rating,
        play_count: plays,
        last_played_utc: played.map(str::to_string),
    }
}

#[test]
fn reads_the_widened_form() {
    let read = rules(json!({
        "matchMode": "any",
        "rules": [
            {"field": "loved", "op": "is", "value": true},
            {"matchMode": "all", "rules": [
                {"field": "rating", "op": "gt", "value": 3},
                {"field": "tag:Mood", "op": "IS", "value": "happy"}
            ]}
        ],
        "sort": [{"field": "year", "order": "desc"}, {"field": "title"}],
        "limit": 50,
        "limitPercent": 10
    }));
    assert_eq!(read.top.match_mode, MatchMode::Any);
    assert_eq!(read.top.rules.len(), 2);
    let Node::Group(inner) = &read.top.rules[1] else {
        panic!("the second node is a group");
    };
    assert_eq!(inner.match_mode, MatchMode::All);
    let Node::Rule(tag) = &inner.rules[1] else {
        panic!("a rule");
    };
    assert_eq!(tag.field, Field::Tag("mood".to_string()));
    assert_eq!(
        read.sort,
        vec![
            SortKey {
                field: Field::Year,
                desc: true
            },
            SortKey {
                field: Field::Title,
                desc: false
            },
        ]
    );
    assert_eq!(read.limit, Some(50));
    assert_eq!(read.limit_percent, Some(10));
    assert!(read.uses_annotations());
    validate(&read).expect("valid");
}

#[test]
fn reads_the_first_form() {
    let read = Rules::parse(
        r#"{"matchMode":"all","rules":[{"field":"genre","op":"contains","value":"jazz"}],"sort":"created","order":"desc","limit":25}"#,
    )
    .expect("parses");
    assert_eq!(
        read.sort,
        vec![SortKey {
            field: Field::Added,
            desc: true
        }]
    );
    assert_eq!(read.limit, Some(25));
    let bare = Rules::parse(r#"{"rules":[],"order":"desc"}"#).expect("parses");
    assert_eq!(
        bare.sort,
        vec![SortKey {
            field: Field::Title,
            desc: true
        }]
    );
    let plain = Rules::parse(r#"{"rules":[]}"#).expect("parses");
    assert!(plain.sort.is_empty());
    assert_eq!(plain.top.match_mode, MatchMode::All);
    assert_eq!(
        parse_sort("-year, +title,artist").expect("sort reads"),
        vec![
            SortKey {
                field: Field::Year,
                desc: true
            },
            SortKey {
                field: Field::Title,
                desc: false
            },
            SortKey {
                field: Field::Artist,
                desc: false
            },
        ]
    );
}

#[test]
fn the_converter_output_reads_and_writes_back_unchanged() {
    let converted = json!({
        "matchMode": "all",
        "rules": [
            {"field": "year", "op": "between", "value": [1990, 1999]},
            {"field": "albumadded", "op": "inthelast", "value": 14},
            {"field": "playlist", "op": "inplaylist", "value": "pl-manual"},
            {"field": "explicitstatus", "op": "is", "value": "e"},
            {"field": "tag:mood", "op": "is", "value": "happy"},
            {"field": "albumloved", "op": "is", "value": true}
        ],
        "sort": [
            {"field": "year", "order": "asc"},
            {"field": "rating", "order": "asc"},
            {"field": "title", "order": "desc"}
        ],
        "limitPercent": 10
    });
    let read = rules(converted.clone());
    validate(&read).expect("valid");
    assert_eq!(read.to_value(), converted);
    assert_eq!(
        Rules::from_value(&read.to_value()).expect("reads again").top,
        read.top
    );
    assert_eq!(read.uses_playlists(), vec!["pl-manual".to_string()]);
}

#[test]
fn items_count_like_the_converter_counts_them() {
    let rule = json!({"field": "year", "op": "is", "value": 2000});
    let between = json!({"field": "year", "op": "between", "value": [1990, 1999]});
    let hundred: Vec<Value> = std::iter::repeat_n(rule.clone(), 100).collect();
    validate(&rules(json!({ "rules": hundred.clone() }))).expect("200 items fit");
    let mut over = hundred;
    over.push(rule.clone());
    assert_eq!(refused(json!({ "rules": over })), words::TOO_MANY);
    let mut mixed: Vec<Value> = std::iter::repeat_n(rule, 98).collect();
    mixed.push(between.clone());
    validate(&rules(json!({ "rules": mixed.clone() }))).expect("199 items fit");
    mixed.push(between);
    assert_eq!(refused(json!({ "rules": mixed })), words::TOO_MANY);
}

#[test]
fn long_or_broken_rules_are_refused_before_they_are_read() {
    let text = format!(
        r#"{{"rules":[{{"field":"title","op":"is","value":"{}"}}]}}"#,
        "a".repeat(RULES_MAX_BYTES)
    );
    assert_eq!(
        Rules::parse(&text).expect_err("too long").message,
        words::TOO_LONG
    );
    let value: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        Rules::from_value(&value).expect_err("too long").message,
        words::TOO_LONG
    );
    assert_eq!(
        Rules::parse("{not json").expect_err("broken").message,
        words::NOT_VALID
    );
    assert_eq!(
        Rules::parse("[1, 2]").expect_err("not an object").message,
        words::NOT_VALID
    );
}

#[test]
fn groups_nest_four_levels_deep() {
    let four = rules(nested(4));
    validate(&four).expect("4 levels fit");
    assert_eq!(
        Rules::from_value(&nested(5)).expect_err("too deep").message,
        words::TOO_DEEP
    );
    let mut built = four;
    built.top = Group {
        match_mode: MatchMode::All,
        rules: vec![Node::Group(built.top.clone())],
    };
    built.json_len = 0;
    assert_eq!(validate(&built).expect_err("too deep").message, words::TOO_DEEP);
}

#[test]
fn each_comparison_and_value_is_checked() {
    let cases = [
        (
            json!({"field": "title", "op": "gt", "value": "a"}),
            words::COMPARE,
        ),
        (
            json!({"field": "title", "op": "near", "value": "a"}),
            words::COMPARE,
        ),
        (
            json!({"field": "title", "op": "is", "value": ["a"]}),
            words::NEEDS_VALUE,
        ),
        (
            json!({"field": "year", "op": "is", "value": "soon"}),
            words::NEEDS_NUMBER,
        ),
        (
            json!({"field": "year", "op": "between", "value": [1990]}),
            words::NEEDS_TWO,
        ),
        (
            json!({"field": "year", "op": "between", "value": [1990, "x"]}),
            words::NEEDS_NUMBER,
        ),
        (
            json!({"field": "loved", "op": "is", "value": "maybe"}),
            words::NEEDS_YES_NO,
        ),
        (
            json!({"field": "added", "op": "before", "value": "31/05/2024"}),
            words::NEEDS_DATE,
        ),
        (
            json!({"field": "added", "op": "between", "value": ["2024-01-01", "soon"]}),
            words::NEEDS_DATE,
        ),
        (
            json!({"field": "lastplayed", "op": "inthelast", "value": 0}),
            words::NEEDS_DAYS,
        ),
        (
            json!({"field": "lastplayed", "op": "inthelast", "value": 36501}),
            words::NEEDS_DAYS,
        ),
        (
            json!({"field": "explicitstatus", "op": "is", "value": "spicy"}),
            words::EXPLICIT_VALUES,
        ),
        (
            json!({"field": "explicitstatus", "op": "is", "value": null}),
            words::EXPLICIT_VALUES,
        ),
        (
            json!({"field": "explicitstatus", "op": "isnot", "value": ["clean"]}),
            words::EXPLICIT_VALUES,
        ),
        (
            json!({"field": "explicitstatus", "op": "is", "value": {}}),
            words::EXPLICIT_VALUES,
        ),
        (
            json!({"field": "playlist", "op": "inplaylist", "value": " "}),
            words::NEEDS_PLAYLIST,
        ),
        (json!({"field": "random", "op": "is", "value": 1}), words::COMPARE),
        (
            json!({"field": "genre", "op": "before", "value": "2024-01-01"}),
            words::COMPARE,
        ),
    ];
    for (rule, message) in cases {
        assert_eq!(refused(json!({ "rules": [rule.clone()] })), message, "{rule}");
    }
    assert_eq!(
        refused(json!({"matchMode": "some", "rules": []})),
        words::MATCH_MODE
    );
    let fine = [
        json!({"field": "title", "op": "endswith", "value": "x"}),
        json!({"field": "date", "op": "startswith", "value": "199"}),
        json!({"field": "date", "op": "before", "value": "2000-01-01"}),
        json!({"field": "bpm", "op": "between", "value": [120, 130]}),
        json!({"field": "duration", "op": "lt", "value": 90.5}),
        json!({"field": "explicitstatus", "op": "is", "value": "c"}),
        json!({"field": "explicitstatus", "op": "ismissing"}),
        json!({"field": "comment", "op": "ispresent"}),
        json!({"field": "lastplayed", "op": "notinthelast", "value": "90"}),
    ];
    for rule in fine {
        if let Err(error) = validate(&rules(json!({ "rules": [rule.clone()] }))) {
            panic!("{rule}: {error}");
        }
    }
}

#[test]
fn limits_percentages_and_sort_keys_are_checked() {
    assert_eq!(refused(json!({"rules": [], "limit": 0})), words::LIMIT);
    assert_eq!(refused(json!({"rules": [], "limit": 2001})), words::LIMIT);
    assert_eq!(refused(json!({"rules": [], "limit": -1})), words::LIMIT);
    validate(&rules(json!({"rules": [], "limit": 2000}))).expect("2,000 fits");
    assert_eq!(refused(json!({"rules": [], "limitPercent": 0})), words::PERCENT);
    assert_eq!(refused(json!({"rules": [], "limitPercent": 101})), words::PERCENT);
    assert_eq!(
        refused(json!({"rules": [], "sort": [{"field": "averagerating"}]})),
        words::SORT_SONGS
    );
    validate(&rules(
        json!({"rules": [], "sort": [{"field": "bitrate", "order": "desc"}]}),
    ))
    .expect("a smart playlist sorts by any song column, as Navidrome's");
    assert_eq!(
        refused(json!({"rules": [], "sort": [{"field": "title", "order": "sideways"}]})),
        words::NOT_VALID
    );
}

#[test]
fn the_smart_cap_follows_the_limit_or_the_percentage() {
    assert_eq!(rules(json!({"rules": []})).smart_cap(None), 2000);
    assert_eq!(rules(json!({"rules": []})).smart_cap(Some(2450)), 2000);
    assert_eq!(rules(json!({"rules": [], "limit": 5000})).smart_cap(None), 2000);
    assert_eq!(rules(json!({"rules": [], "limit": 50})).smart_cap(Some(2450)), 50);
    assert_eq!(rules(json!({"rules": [], "limit": 0})).smart_cap(None), 1);
    let percent = rules(json!({"rules": [], "limitPercent": 10}));
    assert_eq!(percent.smart_cap(Some(95)), 10);
    assert_eq!(percent.smart_cap(Some(100_000)), 2000);
    assert_eq!(percent.smart_cap(None), 2000);
}

#[test]
fn paths_and_hidden_songs_are_kept_to_where_they_belong() {
    let path = rules(json!({"rules": [{"field": "path", "op": "contains", "value": "live"}]}));
    assert_eq!(
        check_use(&path, RuleUse::Saved).expect_err("refused").message,
        words::PATH_ADMIN
    );
    assert_eq!(
        check_use(&path, RuleUse::Listener).expect_err("refused").message,
        words::PATH_ADMIN
    );
    assert_eq!(
        check_use(&path, RuleUse::ManageList { admin: false })
            .expect_err("refused")
            .message,
        words::PATH_ADMIN
    );
    check_use(&path, RuleUse::ManageList { admin: true }).expect("an admin's list");
    for field in ["missing", "trashed", "readerror"] {
        let hidden = rules(json!({"rules": [{"field": field, "op": "is", "value": true}]}));
        assert_eq!(
            check_use(&hidden, RuleUse::Saved).expect_err("refused").message,
            words::NEVER_SAVED
        );
        assert_eq!(
            check_use(&hidden, RuleUse::Listener)
                .expect_err("refused")
                .message,
            words::NEVER_SAVED
        );
        assert_eq!(
            check_use(&hidden, RuleUse::ManageList { admin: false })
                .expect_err("refused")
                .message,
            words::MISSING_ADMIN
        );
        check_use(&hidden, RuleUse::ManageList { admin: true }).expect("an admin's list");
    }
}

#[test]
fn unknown_fields_are_named_back() {
    assert_eq!(
        refused(json!({"rules": [{"field": "moood", "op": "is", "value": "x"}]})),
        "Octo doesn't know the field \"moood\"."
    );
    assert_eq!(
        refused(json!({"rules": [{"field": "x".repeat(300), "op": "is", "value": "x"}]})),
        format!("Octo doesn't know the field \"{}\".", "x".repeat(64))
    );
    assert_eq!(Field::parse("TAG:Mood_2"), Some(Field::Tag("mood_2".to_string())));
    assert_eq!(Field::parse("tag:"), None);
    assert_eq!(Field::parse("tag:a-b"), None);
    assert_eq!(Field::parse(&format!("tag:{}", "a".repeat(65))), None);
    assert!(Field::parse(&format!("tag:{}", "a".repeat(64))).is_some());
    assert_eq!(Field::parse(" Created "), Some(Field::Added));
    assert_eq!(Field::Tag("mood".to_string()).name(), "tag:mood");
}

#[test]
fn playlist_rules_name_each_playlist_once() {
    let read = rules(json!({
        "matchMode": "any",
        "rules": [
            {"field": "playlist", "op": "inplaylist", "value": "pl-a"},
            {"matchMode": "all", "rules": [
                {"field": "playlist", "op": "notinplaylist", "value": "pl-b"},
                {"field": "playlist", "op": "inplaylist", "value": " pl-a "}
            ]}
        ]
    }));
    assert_eq!(
        read.uses_playlists(),
        vec!["pl-a".to_string(), "pl-b".to_string()]
    );
    assert!(!read.uses_annotations());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn widened_rules_save_read_and_list() {
    let (svc, _dir) = service().await;
    let widened = rules(json!({
        "matchMode": "any",
        "rules": [
            {"field": "bpm", "op": "between", "value": [120, 130]},
            {"matchMode": "all", "rules": [{"field": "tag:mood", "op": "is", "value": "happy"}]}
        ],
        "sort": [{"field": "added", "order": "desc"}],
        "limitPercent": 10
    }));
    let saved = svc
        .create_smart_playlist_rules("ann", "Happy", "", false, &widened)
        .await
        .expect("saves");
    let read = svc.get_playlist(&saved.id).await.expect("reads").expect("exists");
    let back = read.rules().expect("smart").expect("parses");
    assert_eq!(back.top, widened.top);
    assert_eq!(back.sort, widened.sort);
    assert_eq!(back.limit_percent, Some(10));
    assert!(
        read.parsed_rules().is_none(),
        "the first-form reader cannot read a sort list"
    );
    let listed = svc.list_smart_playlists().await.expect("lists");
    assert!(listed.iter().any(|playlist| playlist.id == saved.id));

    let narrower = rules(json!({"rules": [{"field": "year", "op": "gte", "value": 2000}]}));
    let updated = svc
        .update_smart_playlist_rules(
            &saved.id,
            Some("Newer".to_string()),
            None,
            Some(true),
            Some(&narrower),
        )
        .await
        .expect("updates");
    assert_eq!(updated.name, "Newer");
    assert!(updated.public);
    let again = svc.get_playlist(&saved.id).await.expect("reads").expect("exists");
    assert_eq!(again.rules().expect("smart").expect("parses").top, narrower.top);

    let first = svc
        .create_smart_playlist(
            "ann",
            "Old",
            "",
            false,
            &SmartPlaylistRules {
                match_mode: "all".to_string(),
                rules: vec![SmartRule {
                    field: "year".to_string(),
                    op: "gt".to_string(),
                    value: json!(1990),
                }],
                sort: Some("created".to_string()),
                order: Some("desc".to_string()),
                limit: Some(30),
            },
        )
        .await
        .expect("saves");
    let old = first.rules().expect("smart").expect("parses");
    assert_eq!(
        old.sort,
        vec![SortKey {
            field: Field::Added,
            desc: true
        }]
    );
    assert_eq!(old.limit, Some(30));
    let manual = svc
        .create_manual_playlist("ann", "Mine", "", false, Vec::new())
        .await
        .expect("saves");
    assert!(manual.rules().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saving_runs_the_checker_and_the_saved_use_check() {
    let (svc, _dir) = service().await;
    let trashed = rules(json!({"rules": [{"field": "trashed", "op": "is", "value": true}]}));
    let error = svc
        .create_smart_playlist_rules("ann", "Gone", "", false, &trashed)
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, UserDataError::InvalidInput(message) if message == words::NEVER_SAVED),
        "{error}"
    );
    let saved = svc
        .create_smart_playlist_rules("ann", "Fine", "", false, &rules(json!({"rules": []})))
        .await
        .expect("saves");
    let no_limit = Rules {
        limit: Some(0),
        ..rules(json!({"rules": []}))
    };
    let error = svc
        .update_smart_playlist_rules(&saved.id, None, None, None, Some(&no_limit))
        .await
        .expect_err("refused");
    assert!(
        matches!(&error, UserDataError::InvalidInput(message) if message == words::LIMIT),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bound_outside_entry_reads_as_its_library_song() {
    let (svc, _dir) = service().await;
    let playlist = svc
        .create_manual_playlist(
            "ann",
            "Mix",
            "",
            false,
            vec!["so-1".to_string(), "ext-1".to_string(), "so-2".to_string()],
        )
        .await
        .expect("saves");
    let store = svc.store().live_store().expect("open");
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO external_track (ext_id, track_key, title, artist, source_kind, bound_song_id, created_utc)
                 VALUES ('ext-1', 'k', 'T', 'A', 'spotify', 'so-9', '2026-01-01T00:00:00Z')",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("binds");
    assert_eq!(
        svc.store()
            .playlist_song_ids_bound(&playlist.id)
            .await
            .expect("reads"),
        Some(vec!["so-1".to_string(), "so-9".to_string(), "so-2".to_string()])
    );
    let smart = svc
        .create_smart_playlist_rules("ann", "Smart", "", false, &rules(json!({"rules": []})))
        .await
        .expect("saves");
    assert_eq!(
        svc.store()
            .playlist_song_ids_bound(&smart.id)
            .await
            .expect("reads"),
        None
    );
    assert_eq!(
        svc.store()
            .playlist_song_ids_bound("pl-none")
            .await
            .expect("reads"),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_annotation_walk_reads_groups_and_ids_in_index_order() {
    let (svc, _dir) = service().await;
    svc.upsert_annotations_batch(
        "Ann",
        ItemType::Song,
        &[
            ann("a1", 5, 0, None),
            ann("a2", 5, 2, None),
            ann("a3", 3, 0, Some("2025-01-02T00:00:00Z")),
            ann("a4", 3, 0, None),
            ann("a5", 3, 0, None),
            ann("a6", 1, 0, None),
            ann("a7", 0, 7, Some("")),
        ],
    )
    .await
    .expect("writes");
    svc.upsert_annotations_batch("bob", ItemType::Song, &[ann("b1", 5, 0, None)])
        .await
        .expect("writes");
    svc.upsert_annotations_batch("ann", ItemType::Album, &[ann("al1", 4, 0, None)])
        .await
        .expect("writes");
    let store = svc.store();
    let group = |value: i64, count: u64| AnnGroup {
        value: AnnValue::Int(value),
        count,
    };
    let five = AnnValue::Int(5);
    let three = AnnValue::Int(3);
    assert_eq!(
        store
            .annotation_groups("ann", ItemType::Song, AnnColumn::Rating, true, None, false, 64)
            .await
            .expect("reads"),
        vec![group(5, 2), group(3, 3), group(1, 1)]
    );
    assert_eq!(
        store
            .annotation_groups(
                "ann",
                ItemType::Song,
                AnnColumn::Rating,
                true,
                Some(&five),
                false,
                64
            )
            .await
            .expect("reads"),
        vec![group(3, 3), group(1, 1)]
    );
    assert_eq!(
        store
            .annotation_groups(
                "ann",
                ItemType::Song,
                AnnColumn::Rating,
                true,
                Some(&five),
                true,
                64
            )
            .await
            .expect("reads"),
        vec![group(5, 2), group(3, 3), group(1, 1)]
    );
    assert_eq!(
        store
            .annotation_groups("ann", ItemType::Song, AnnColumn::Rating, false, None, false, 2)
            .await
            .expect("reads"),
        vec![group(1, 1), group(3, 3)]
    );
    assert_eq!(
        store
            .annotation_ids("ann", ItemType::Song, AnnColumn::Rating, &five, &three)
            .await
            .expect("reads"),
        vec![
            (AnnValue::Int(3), "a3".to_string()),
            (AnnValue::Int(3), "a4".to_string()),
            (AnnValue::Int(3), "a5".to_string()),
            (AnnValue::Int(5), "a1".to_string()),
            (AnnValue::Int(5), "a2".to_string()),
        ]
    );
    assert_eq!(
        store
            .annotation_group_ids("ann", ItemType::Song, AnnColumn::Rating, &three, None, false, 100)
            .await
            .expect("reads"),
        vec!["a3".to_string(), "a4".to_string(), "a5".to_string()]
    );
    assert_eq!(
        store
            .annotation_group_ids(
                "ann",
                ItemType::Song,
                AnnColumn::Rating,
                &three,
                Some("a3"),
                false,
                1
            )
            .await
            .expect("reads"),
        vec!["a4".to_string()]
    );
    assert_eq!(
        store
            .annotation_group_ids("ann", ItemType::Song, AnnColumn::Rating, &three, None, true, 100)
            .await
            .expect("reads"),
        vec!["a5".to_string(), "a4".to_string(), "a3".to_string()]
    );
    assert_eq!(
        store
            .annotation_groups("ann", ItemType::Song, AnnColumn::PlayCount, true, None, false, 64)
            .await
            .expect("reads"),
        vec![group(7, 1), group(2, 1)]
    );
    assert_eq!(
        store
            .annotation_groups(
                "ann",
                ItemType::Song,
                AnnColumn::LastPlayed,
                true,
                None,
                false,
                64
            )
            .await
            .expect("reads"),
        vec![AnnGroup {
            value: AnnValue::Text("2025-01-02T00:00:00.000Z".to_string()),
            count: 1,
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_annotation_walk_reads_through_its_index() {
    let (svc, _dir) = service().await;
    let store = svc.store().live_store().expect("open");
    let plans = store
        .read(|conn| {
            let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<String> {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let rows = stmt
                    .query_map(params, |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows.join("\n"))
            };
            Ok(vec![
                plan(
                    &annotation_groups_sql(AnnColumn::PlayCount, true, None),
                    rusqlite::params!["ann", "song", 64i64],
                )?,
                plan(
                    &annotation_groups_sql(AnnColumn::PlayCount, true, Some(false)),
                    rusqlite::params!["ann", "song", 5i64, 64i64],
                )?,
                plan(
                    &annotation_ids_sql(AnnColumn::PlayCount),
                    rusqlite::params!["ann", "song", 1i64, 5i64],
                )?,
                plan(
                    &annotation_group_ids_sql(AnnColumn::PlayCount, false, true),
                    rusqlite::params!["ann", "song", 3i64, "a1", 1000i64],
                )?,
            ])
        })
        .await
        .expect("plans");
    for plan in plans {
        assert!(plan.contains("idx_annotation_play_count"), "{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_by_id_walk_reads_through_its_columns_index() {
    let (svc, _dir) = service().await;
    let store = svc.store().live_store().expect("open");
    let plans = store
        .read(|conn| {
            let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<String> {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let rows = stmt
                    .query_map(params, |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows.join("\n"))
            };
            let mut plans = Vec::new();
            for column in [
                AnnColumn::Rating,
                AnnColumn::PlayCount,
                AnnColumn::LastPlayed,
                AnnColumn::Starred,
            ] {
                let value = match column {
                    AnnColumn::LastPlayed => AnnValue::Text("2025-01-02T00:00:00.000Z".to_string()),
                    _ => AnnValue::Int(1),
                };
                plans.push((
                    column,
                    plan(
                        &annotation_ids_sql(column),
                        rusqlite::params!["ann", "song", value, value],
                    )?,
                ));
                for desc in [false, true] {
                    plans.push((
                        column,
                        plan(
                            &annotation_group_ids_sql(column, desc, false),
                            rusqlite::params!["ann", "song", value, 1000i64],
                        )?,
                    ));
                    plans.push((
                        column,
                        plan(
                            &annotation_group_ids_sql(column, desc, true),
                            rusqlite::params!["ann", "song", value, "a1", 1000i64],
                        )?,
                    ));
                }
            }
            Ok(plans)
        })
        .await
        .expect("plans");
    assert_eq!(plans.len(), 20, "five plans for each of the four columns");
    for (column, plan) in plans {
        assert!(plan.contains(column.index()), "{column:?}: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{column:?}: {plan}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn octo_in_set_reads_the_sets_of_its_own_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let library = Store::open_with(
        dir.path().join("library.db"),
        schema::schema(),
        rule_fns::library_open_options(),
    )
    .expect("library opens");
    library.opened().await.expect("library is open");
    let sets = Arc::new(IdSets {
        sets: vec![["so-1".to_string()].into_iter().collect(), HashSet::new()],
    });
    let (first, second) = library
        .read(move |conn| {
            let _sets = SetScope::set(sets);
            let first: (i64, i64) = conn.query_row(
                "SELECT octo_in_set(0, 'so-1'), octo_in_set(0, 'so-2')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let second: i64 = conn.query_row("SELECT octo_in_set(1, 'so-1')", [], |row| row.get(0))?;
            Ok((first, second))
        })
        .await
        .expect("reads");
    assert_eq!(first, (1, 0));
    assert_eq!(second, 0);
    let outside = library
        .read(|conn| conn.query_row("SELECT octo_in_set(0, 'so-1')", [], |row| row.get::<_, i64>(0)))
        .await
        .expect_err("no sets on this read");
    assert!(
        outside.to_string().contains(rule_fns::OUTSIDE_A_SETS_READ),
        "{outside}"
    );
}
