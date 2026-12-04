//! Navidrome v0.65.0's own derivation over go-taglib's test files (`testdata/derive`, made by
//! `tools/octo_derive_oracle_test.go`), against Octo's over the oracle's reads of the same files.
//! Lists whose order Navidrome takes from Go map iteration (lyrics entries, performer credits,
//! the values of `lyrics:*` keys) are compared in a fixed order on both sides.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};

use super::go_layer::GoLayer;
use super::{NavidromeDeriver, canonical_json};
use crate::extract::oracle::read_fixture;
use crate::facts::SongFacts;
use crate::path::LibPath;
use crate::read::{AlbumSong, DeriveInput, Deriver, RawRead};
use crate::rules::{LibraryRules, NavidromeSettings, newest_table};

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/derive/derive-v0.65.0.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("the golden file reads"))
        .expect("the golden file is JSON")
}

fn fixture_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/taglib")
        .join(name)
}

/// The oracle's read of a test file, as the store gives it back.
fn stored_read(name: &str) -> RawRead {
    let raw = read_fixture(name)
        .unwrap_or_else(|| panic!("the oracle opens {name}"))
        .into_raw_read();
    let stored = raw.stored();
    assert!(!stored.raw_cut, "{name} fits the cap");
    let back =
        RawRead::from_stored(&stored.raw, stored.raw_lyrics.as_deref()).expect("a stored read reads back");
    assert_eq!(back, raw, "{name} keeps its read through the store");
    back
}

fn derive_all(golden: &Value) -> BTreeMap<String, SongFacts> {
    let deriver = NavidromeDeriver::new();
    let settings = NavidromeSettings::default();
    let rules = LibraryRules::defaults(newest_table());
    golden["songs"]
        .as_object()
        .expect("songs")
        .keys()
        .map(|name| {
            let raw = stored_read(name);
            let path = LibPath::from_text(name);
            let input = DeriveInput {
                raw: &raw,
                navidrome_path: &path,
                navidrome_library_id: 1,
            };
            let facts = deriver.derive(&input, &settings, &rules).expect("derives");
            (name.clone(), facts)
        })
        .collect()
}

/// Durations as the `f32` Navidrome keeps, lyrics entries and performer credits in a fixed order,
/// every number as a float.
pub(super) fn normalized(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        if let Some(duration) = object.get_mut("duration") {
            let seconds = duration.as_f64().expect("a duration") as f32;
            *duration = Value::String(seconds.to_string());
        }
        if let Some(lyrics) = object.get_mut("lyrics")
            && let Some(text) = lyrics.as_str()
        {
            let mut entries: Vec<Value> = serde_json::from_str(text).expect("lyrics are JSON");
            entries.sort_by_key(canonical_json);
            *lyrics = Value::Array(entries);
        }
        if let Some(Value::Array(credits)) = object.get_mut("credits")
            && let Some(start) = credits.iter().position(|c| c["role"] == "performer")
        {
            let count = credits[start..]
                .iter()
                .take_while(|c| c["role"] == "performer")
                .count();
            credits[start..start + count].sort_by_key(canonical_json);
        }
    }
    floats(value)
}

fn floats(value: Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64().expect("a number")),
        Value::Array(items) => Value::Array(items.into_iter().map(floats).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, v)| (k, floats(v))).collect()),
        other => other,
    }
}

/// Field by field, so a failure names the field.
pub(super) fn assert_fields_eq(what: &str, ours: &Value, theirs: &Value) {
    let ours = ours.as_object().expect("an object");
    let theirs = theirs.as_object().expect("an object");
    for (key, expected) in theirs {
        assert_eq!(ours.get(key), Some(expected), "{what}: {key}");
    }
    let mut our_keys: Vec<&String> = ours.keys().collect();
    let mut their_keys: Vec<&String> = theirs.keys().collect();
    our_keys.sort();
    their_keys.sort();
    assert_eq!(our_keys, their_keys, "{what}: fields");
}

#[test]
fn the_go_layer_matches_navidromes_info() {
    let golden = golden();
    let layers = golden["go_layer"].as_object().expect("go_layer");
    assert_eq!(layers.len(), 14);
    for (name, expected) in layers {
        let layer = GoLayer::from_raw(&stored_read(name));
        let ours = json!({
            "tags": layer.tags,
            "duration_ns": layer.duration_ms * 1_000_000,
            "bit_rate": layer.bit_rate,
            "sample_rate": layer.sample_rate,
            "bit_depth": layer.bit_depth,
            "channels": layer.channels,
            "codec": layer.codec,
            "has_picture": layer.has_picture,
        });
        assert_fields_eq(name, &lyrics_sorted(ours), &lyrics_sorted(expected.clone()));
    }
}

pub(super) fn lyrics_sorted(mut layer: Value) -> Value {
    if let Some(tags) = layer["tags"].as_object_mut() {
        for (key, values) in tags.iter_mut() {
            if key.starts_with("lyrics:")
                && let Some(list) = values.as_array_mut()
            {
                list.sort_by_key(canonical_json);
            }
        }
    }
    layer
}

#[test]
fn songs_match_navidromes_media_files() {
    let golden = golden();
    let songs = derive_all(&golden);
    assert_eq!(songs.len(), 14);
    for (name, facts) in &songs {
        let ours = normalized(serde_json::to_value(facts).expect("facts serialize"));
        let theirs = normalized(golden["songs"][name.as_str()].clone());
        assert_fields_eq(name, &ours, &theirs);
    }
}

#[test]
fn the_album_matches_navidromes_to_album() {
    let golden = golden();
    let songs = derive_all(&golden);
    let paths: BTreeMap<&str, LibPath> = songs
        .keys()
        .map(|name| (name.as_str(), LibPath::from_text(name)))
        .collect();
    let folders: BTreeMap<&str, String> = songs
        .keys()
        .map(|name| (name.as_str(), format!("f-{name}")))
        .collect();
    let album_songs: Vec<AlbumSong<'_>> = songs
        .iter()
        .map(|(name, facts)| AlbumSong {
            facts,
            navidrome_path: &paths[name.as_str()],
            folder_id: &folders[name.as_str()],
            size: i64::try_from(
                std::fs::metadata(fixture_path(name))
                    .expect("the file stats")
                    .len(),
            )
            .expect("a small file"),
        })
        .collect();
    let album = NavidromeDeriver::new().album_of(&album_songs, &NavidromeSettings::default());
    let ours = normalized(serde_json::to_value(&album).expect("facts serialize"));
    assert_fields_eq("album", &ours, &normalized(golden["album"].clone()));
}

#[test]
fn album_ids_equal_the_derived_album_id_under_every_rule() {
    use crate::rules::{ALBUM_LEGACY, RULE_TABLES};

    let golden = golden();
    let deriver = NavidromeDeriver::new();
    let settings = NavidromeSettings::default();
    let track = newest_table().track;
    let mut candidates: Vec<LibraryRules> = Vec::new();
    for album in RULE_TABLES
        .iter()
        .map(|table| table.album)
        .chain(["folder", "musicbrainz_albumid|folder"])
    {
        candidates.push(LibraryRules {
            album: album.to_owned(),
            track: track.to_owned(),
            ..LibraryRules::defaults(newest_table())
        });
    }
    for group in [false, true] {
        candidates.push(LibraryRules {
            album: ALBUM_LEGACY.to_owned(),
            track: track.to_owned(),
            group_album_releases: group,
            ..LibraryRules::defaults(newest_table())
        });
    }
    let names: Vec<&String> = golden["songs"].as_object().expect("songs").keys().collect();
    assert_eq!(names.len(), 14);
    for name in names {
        let raw = stored_read(name);
        let path = LibPath::from_text(name);
        let input = DeriveInput {
            raw: &raw,
            navidrome_path: &path,
            navidrome_library_id: 1,
        };
        let ids = deriver
            .album_ids(&input, &settings, &candidates)
            .expect("derives");
        assert_eq!(ids.len(), candidates.len());
        for (rules, id) in candidates.iter().zip(&ids) {
            let whole = deriver.derive(&input, &settings, rules).expect("derives");
            assert_eq!(*id, whole.album_id, "{name} under {}", rules.album);
        }
        let distinct: std::collections::BTreeSet<&String> = ids.iter().collect();
        assert!(distinct.len() > 1, "{name}: the rules give different ids");
    }
}
