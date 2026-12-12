use serde_json::{Value, json};

use super::{NspError, PlaylistRefs, parse, strip_comments};

struct Refs;

impl PlaylistRefs for Refs {
    fn by_id(&self, id: &str) -> Option<String> {
        (id == "pl-known").then(|| "pl-known".to_string())
    }

    fn by_path(&self, path: &str) -> Option<String> {
        (path == "/music/Playlists/Road.m3u").then(|| "pl-road".to_string())
    }
}

fn read(text: &str) -> Value {
    parse(text, &Refs, true).expect("the file reads").rules.to_value()
}

fn refused(text: &str) -> String {
    match parse(text, &Refs, true) {
        Ok(found) => panic!("expected a refusal, got {:?}", found.rules.to_value()),
        Err(NspError(message)) => message,
    }
}

#[test]
fn names_and_operators_map_to_octo_fields() {
    let rules = read(
        r#"{
            "all": [
                {"is": {"loved": true}},
                {"gt": {"playCount": 5}},
                {"inTheRange": {"year": [1990, 1999]}},
                {"inTheLast": {"lastPlayed": 30}},
                {"contains": {"title": "love"}},
                {"isNot": {"fileType": "mp3"}},
                {"after": {"dateAdded": "2024-01-01"}},
                {"is": {"composer": "Bach"}},
                {"startsWith": {"albumType": "album"}},
                {"isMissing": {"rgTrackGain": true}},
                {"isPresent": {"mbz_album_id": false}}
            ],
            "sort": "-rating,title",
            "limit": 25
        }"#,
    );
    assert_eq!(
        rules,
        json!({
            "matchMode": "all",
            "rules": [
                {"field": "loved", "op": "is", "value": true},
                {"field": "playcount", "op": "gt", "value": 5},
                {"field": "year", "op": "between", "value": [1990, 1999]},
                {"field": "lastplayed", "op": "inthelast", "value": 30},
                {"field": "title", "op": "contains", "value": "love"},
                {"field": "suffix", "op": "isnot", "value": "mp3"},
                {"field": "added", "op": "after", "value": "2024-01-01"},
                {"field": "role:composer", "op": "is", "value": "Bach"},
                {"field": "tag:releasetype", "op": "startswith", "value": "album"},
                {"field": "rgtrackgain", "op": "ismissing", "value": null},
                {"field": "mbz_album_id", "op": "ismissing", "value": null}
            ],
            "sort": [
                {"field": "rating", "order": "desc"},
                {"field": "title", "order": "asc"}
            ],
            "limit": 25
        })
    );
}

#[test]
fn comments_name_comment_and_sharing_are_read() {
    let found = parse(
        r#"// a comment
        {
            /* block */
            "name": "Recent // not a comment",
            "comment": "Fresh",
            "public": true,
            "any": [{"is": {"genre": "Jazz"}}]
        }"#,
        &Refs,
        true,
    )
    .expect("reads");
    assert_eq!(found.name.as_deref(), Some("Recent // not a comment"));
    assert_eq!(found.comment.as_deref(), Some("Fresh"));
    assert_eq!(found.public, Some(true));
    assert_eq!(found.rules.to_value()["matchMode"], "any");
    assert!(strip_comments("{\"a\":\"/* kept */\"}").contains("/* kept */"));
}

#[test]
fn groups_nest_and_several_fields_all_hold() {
    let rules =
        read(r#"{"any": [{"all": [{"is": {"year": 2001, "loved": "true"}}]}, {"is": {"genre": "Pop"}}]}"#);
    assert_eq!(
        rules["rules"][0],
        json!({
            "matchMode": "all",
            "rules": [{
                "matchMode": "all",
                "rules": [
                    {"field": "year", "op": "is", "value": 2001},
                    {"field": "loved", "op": "is", "value": true}
                ]
            }]
        })
    );
}

#[test]
fn order_desc_flips_every_key_and_unknown_keys_are_skipped() {
    let rules =
        read(r#"{"all": [{"is": {"loved": true}}], "sort": "year,-title,nosuchfield", "order": "desc"}"#);
    assert_eq!(
        rules["sort"],
        json!([
            {"field": "year", "order": "desc"},
            {"field": "title", "order": "asc"},
            {"field": "tag:nosuchfield", "order": "desc"}
        ])
    );
    let fallback = read(r#"{"all": [{"is": {"loved": true}}], "sort": "nosuchfield"}"#);
    assert_eq!(
        fallback["sort"],
        json!([{"field": "tag:nosuchfield", "order": "asc"}, {"field": "title", "order": "asc"}])
    );
    let skipped = read(r#"{"all": [{"is": {"loved": true}}], "sort": "averageRating", "order": "desc"}"#);
    assert_eq!(skipped["sort"], json!([{"field": "title", "order": "asc"}]));
    let empty = read(r#"{"all": [{"is": {"loved": true}}], "order": "desc"}"#);
    assert_eq!(empty["sort"], json!([{"field": "title", "order": "desc"}]));
}

#[test]
fn a_limit_wins_over_a_percentage_and_the_offset_is_kept() {
    let both = read(r#"{"all": [{"is": {"loved": true}}], "limit": 5000, "limitPercent": 10, "offset": 3}"#);
    assert_eq!(both["limit"], 2000);
    assert!(both.get("limitPercent").is_none());
    assert_eq!(both["offset"], 3);
    let percent = read(r#"{"all": [{"is": {"loved": true}}], "limitPercent": 150}"#);
    assert_eq!(percent["limitPercent"], 100);
}

#[test]
fn missing_songs_never_show_and_known_missing_playlists_match_nothing() {
    let none = read(r#"{"all": [{"is": {"missing": true}}]}"#);
    assert_eq!(
        none,
        json!({"matchMode": "all", "rules": [{"field": "duration", "op": "lt", "value": 0}], "sort": [{"field": "title", "order": "asc"}]})
    );
    let every = read(r#"{"all": [{"is": {"missing": false}}, {"is": {"loved": true}}]}"#);
    assert_eq!(
        every["rules"],
        json!([{"field": "loved", "op": "is", "value": true}])
    );
    let gone = read(r#"{"any": [{"inPlaylist": {"id": "pl-gone"}}, {"is": {"loved": true}}]}"#);
    assert_eq!(
        gone["rules"],
        json!([{"field": "loved", "op": "is", "value": true}])
    );
    let not_in_gone = read(r#"{"all": [{"notInPlaylist": {"id": "pl-gone"}}, {"is": {"loved": true}}]}"#);
    assert_eq!(
        not_in_gone["rules"],
        json!([{"field": "loved", "op": "is", "value": true}])
    );
}

#[test]
fn playlist_rules_bind_by_id_and_by_path() {
    let rules = read(
        r#"{"all": [{"inPlaylist": {"id": "pl-known"}}, {"notInPlaylist": {"path": "/music/Playlists/Road.m3u"}}]}"#,
    );
    assert_eq!(
        rules["rules"],
        json!([
            {"field": "playlist", "op": "inplaylist", "value": "pl-known"},
            {"field": "playlist", "op": "notinplaylist", "value": "pl-road"}
        ])
    );
}

#[test]
fn what_octo_cannot_read_is_refused_with_its_name() {
    assert!(refused(r#"{"all": [], "any": []}"#).contains("cannot both be used"));
    assert!(refused(r#"{"all": []}"#).contains("no rules"));
    assert!(refused(r#"{"all": [{"is": {"dateRated": "2024-01-01"}}]}"#).contains("daterated"));
    assert!(refused(r#"{"all": [{"is": {"random": 1}}]}"#).contains("random"));
    assert!(refused(r#"{"all": [{"matches": {"title": "x"}}]}"#).contains("matches"));
    assert!(refused(r#"{"all": [{"contains": {"year": 1999}}]}"#).contains("year"));
    assert!(refused(r#"{"all": [{"is": {"title": "x"}}"#).contains("JSON error"));
}

#[test]
fn rating_times_and_the_average_rating_read() {
    assert_eq!(
        read(
            r#"{"all": [{"inTheLast": {"dateRated": 30}}, {"gt": {"averageRating": 3.5}}, {"before": {"albumDateRated": "2025-01-01T10:00:00Z"}}]}"#
        )["rules"],
        json!([
            {"field": "daterated", "op": "inthelast", "value": 30},
            {"field": "averagerating", "op": "gt", "value": 3.5},
            {"field": "albumdaterated", "op": "before", "value": "2025-01-01"}
        ])
    );
}

#[test]
fn a_file_path_rule_stands_only_for_an_admin_owner() {
    assert_eq!(
        read(r#"{"all": [{"startsWith": {"filepath": "Rock/"}}]}"#)["rules"],
        json!([{"field": "path", "op": "startswith", "value": "Rock/"}])
    );
    assert!(
        parse(
            r#"{"all": [{"startsWith": {"filepath": "Rock/"}}]}"#,
            &Refs,
            false
        )
        .is_err()
    );
}
