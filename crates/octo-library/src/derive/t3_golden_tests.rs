//! Navidrome v0.65.0's derivation over Octo's tag fixtures (`testdata/t3`, written by
//! `tools/gen_t3_fixtures.py`; Navidrome's output in `testdata/derive/derive-t3-v0.65.0.json`,
//! written by `tools/octo_derive_oracle_test.go`), against Octo's derivation over the Rust
//! extractor's reads of the same files.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::NavidromeDeriver;
use super::go_layer::GoLayer;
use super::golden_tests::{assert_fields_eq, lyrics_sorted, normalized};
use crate::extract::RustExtractor;
use crate::facts::SongFacts;
use crate::path::LibPath;
use crate::read::{AlbumSong, DeriveInput, Deriver, Extractor, ParseBudget, RawRead};
use crate::rules::{LibraryRules, NavidromeSettings, newest_table};

/// The tag fixtures, each read and derived by Navidrome.
const FIXTURES: usize = 10;

fn golden() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/derive/derive-t3-v0.65.0.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("the golden file reads"))
        .expect("the golden file is JSON")
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/t3")
        .join(name)
}

/// The Rust extractor's read of a fixture, as the store gives it back.
fn stored_read(name: &str) -> RawRead {
    let mut file = File::open(fixture_path(name)).expect("the fixture opens");
    let size = file.metadata().expect("the fixture stats").len();
    let mut raw = RustExtractor::new(None)
        .extract(&mut file, &LibPath::from_text(name), size, &ParseBudget::new())
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    let stored = raw.stored();
    assert!(!stored.raw_cut, "{name} fits the cap");
    let back =
        RawRead::from_stored(&stored.raw, stored.raw_lyrics.as_deref()).expect("a stored read reads back");
    // Picture marks are never stored (`read_tests` checks that); the rest comes back whole.
    raw.picture_marks = None;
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

#[test]
fn the_go_layer_matches_navidromes_info_for_the_tag_fixtures() {
    let golden = golden();
    let layers = golden["go_layer"].as_object().expect("go_layer");
    assert_eq!(layers.len(), FIXTURES);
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

#[test]
fn the_tag_fixtures_songs_match_navidromes_media_files() {
    let golden = golden();
    let songs = derive_all(&golden);
    assert_eq!(songs.len(), FIXTURES);
    for (name, facts) in &songs {
        let ours = normalized(serde_json::to_value(facts).expect("facts serialize"));
        let theirs = normalized(golden["songs"][name.as_str()].clone());
        assert_fields_eq(name, &ours, &theirs);
    }
}

#[test]
fn the_tag_fixtures_album_matches_navidromes_to_album() {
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
