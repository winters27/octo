//! The one row writer against Navidrome's own relayed rows: the OpenSubsonic fields an outside
//! song and album carry, what JSON and XML leave out, the learned fields of rows made now and of
//! rows stored earlier, and the legacy and minimal shapes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use octo_core::json::dom::Node;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::SubsonicSettings;
use octo_core::soulseek::row_facts::{FactsWanted, RowFacts, ServeShape};
use octo_core::soulseek::{DeclaredStream, SoulseekRouting};
use serde_json::{Value, json};

use super::*;
use crate::xml::XElement;

const NS: Option<&str> = Some(SUBSONIC_NAMESPACE);

/// The OpenSubsonic fields Navidrome sends on every song row, empty or not.
const OPEN_SUBSONIC_SONG: &[&str] = &[
    "bpm",
    "comment",
    "sortName",
    "mediaType",
    "musicBrainzId",
    "isrc",
    "genres",
    "replayGain",
    "channelCount",
    "samplingRate",
    "bitDepth",
    "moods",
    "artists",
    "displayArtist",
    "albumArtists",
    "displayAlbumArtist",
    "contributors",
    "displayComposer",
    "explicitStatus",
    "groupings",
    "works",
    "movements",
];

/// A registry answering what each test sets, with the shapes it sets, noting what was asked.
#[derive(Default)]
struct Facts {
    rows: HashMap<String, RowFacts>,
    song_shape: Option<ServeShape>,
    album_shape: Option<ServeShape>,
    wanted: Mutex<Vec<(String, FactsWanted)>>,
    listed: Mutex<Vec<String>>,
}

impl IdRegistry for Facts {
    fn register(&self, routing: SoulseekRouting) -> String {
        format!("{:?}:{}", routing.kind, routing.artist.unwrap_or_default())
    }

    fn row_facts(&self, song_id: &str) -> RowFacts {
        self.rows.get(song_id).cloned().unwrap_or_default()
    }

    fn facts_wanted(&self, song_id: &str, wanted: FactsWanted) {
        self.wanted
            .lock()
            .expect("not poisoned")
            .push((song_id.to_string(), wanted));
    }

    fn outside_listed(&self, song_id: &str) {
        self.listed
            .lock()
            .expect("not poisoned")
            .push(song_id.to_string());
    }

    fn serve_shape(&self) -> ServeShape {
        self.song_shape.unwrap_or(ServeShape::Full)
    }

    fn album_shape(&self) -> ServeShape {
        self.album_shape.unwrap_or(ServeShape::Full)
    }
}

fn builder_over(facts: Facts) -> (Arc<Facts>, SubsonicResponseBuilder) {
    let facts = Arc::new(facts);
    let builder = SubsonicResponseBuilder::new(facts.clone(), &SubsonicSettings::default());
    (facts, builder)
}

fn outside() -> Song {
    Song {
        id: "abc123".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        genre: Some("Trip-Hop".into()),
        catalog_seconds: Some(330),
        disc_number: Some(1),
        composer: Some("Robert Del Naja".into()),
        is_local: false,
        ..Default::default()
    }
}

fn video_row(seconds: i32) -> RowFacts {
    RowFacts {
        seconds: Some(seconds),
        declared: Some(DeclaredStream {
            suffix: "m4a".into(),
            content_type: "audio/mp4".into(),
            bit_rate: Some(128),
        }),
        size: Some(7_441_000),
        catalog: Some(526),
        ..Default::default()
    }
}

fn recorded(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/rust-migration/fixtures/wire/csharp/03-search.json");
    let text = std::fs::read_to_string(&path).expect("the recording");
    let recording: Value = serde_json::from_str(&text).expect("JSON");
    recording["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .find(|entry| entry["name"] == name)
        .expect("the entry")["body"]["text"]
        .as_str()
        .expect("a text body")
        .to_string()
}

/// Navidrome's own song row from the recorded library-only search.
fn navidrome_song() -> Fields {
    let body: Value = serde_json::from_str(&recorded("s3-local-only-json")).expect("JSON");
    body["subsonic-response"]["searchResult3"]["song"][0]
        .as_object()
        .expect("a song")
        .clone()
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[test]
fn an_outside_row_carries_every_open_subsonic_field_navidrome_sends_in_json() {
    let theirs = navidrome_song();
    let (_, builder) = builder_over(Facts::default());
    let ours = builder.convert_song_to_json(&outside());
    for key in OPEN_SUBSONIC_SONG {
        let navidrome = theirs
            .get(*key)
            .unwrap_or_else(|| panic!("Navidrome's row has {key}"));
        let octo = ours
            .get(*key)
            .unwrap_or_else(|| panic!("the outside row has {key}: {ours:?}"));
        assert_eq!(kind(octo), kind(navidrome), "{key}");
    }
    assert_eq!(ours["bpm"], 0);
    assert_eq!(ours["comment"], "");
    assert_eq!(ours["musicBrainzId"], "");
    assert_eq!(ours["displayComposer"], "Robert Del Naja");
    assert_eq!(ours["genres"], json!([{ "name": "Trip-Hop" }]));
    assert_eq!(ours["replayGain"], json!({}));
    assert_eq!(ours["channelCount"], 0);
    assert_eq!(ours["discNumber"], 1);
    // What Navidrome's JSON leaves out when empty, and what no outside row has.
    for key in ["played", "path", "created", "isVideo", "size"] {
        assert!(!ours.contains_key(key), "{key}: {ours:?}");
    }
}

#[test]
fn an_outside_row_in_xml_leaves_out_what_navidromes_xml_leaves_out() {
    // The positive control: Navidrome's own XML writes no empty OpenSubsonic attribute.
    let navidrome = XElement::parse(&recorded("s3-local-only-xml")).expect("XML");
    let song = navidrome
        .first_descendant(navidrome.namespace.as_deref(), "song")
        .expect("a song");
    for key in [
        "bpm",
        "comment",
        "musicBrainzId",
        "explicitStatus",
        "displayComposer",
    ] {
        assert_eq!(song.attribute(key), None, "Navidrome's {key}");
    }
    assert_eq!(song.attribute("isDir"), Some("false"));

    let (_, builder) = builder_over(Facts::default());
    let ours = builder.convert_song_to_xml(
        &Song {
            genre: None,
            ..outside()
        },
        NS,
    );
    for key in [
        "bpm",
        "comment",
        "musicBrainzId",
        "explicitStatus",
        "channelCount",
        "isVideo",
        "genre",
    ] {
        assert_eq!(ours.attribute(key), None, "{key}: {}", ours.to_xml_string());
    }
    assert_eq!(ours.attribute("isDir"), Some("false"));
    assert_eq!(ours.attribute("displayComposer"), Some("Robert Del Naja"));
    let children: Vec<&str> = ours.elements().map(|element| element.name.as_str()).collect();
    assert_eq!(children, ["artists", "albumArtists"], "{}", ours.to_xml_string());
    assert!(ours.elements().all(|element| element.name != "replayGain"));

    let with_genre = builder.convert_song_to_xml(&outside(), NS);
    let genres: Vec<&XElement> = with_genre.elements_named(NS, "genres").collect();
    assert_eq!(genres.len(), 1);
    assert_eq!(genres[0].attribute("name"), Some("Trip-Hop"));
}

#[test]
fn a_measured_zero_gain_is_written_in_both_formats() {
    let mut facts = Facts::default();
    facts.rows.insert(
        "abc123".into(),
        RowFacts {
            gain: Some((0.0, None)),
            ..video_row(465)
        },
    );
    let (_, builder) = builder_over(facts);
    let row = builder.convert_song_to_json(&outside());
    assert_eq!(row["replayGain"], json!({ "trackGain": 0.0 }));
    let xml = builder.convert_song_to_xml(&outside(), NS);
    let gain = xml.elements_named(NS, "replayGain").next().expect("replayGain");
    assert_eq!(gain.attribute("trackGain"), Some("0"));
}

#[test]
fn album_rows_keep_what_navidrome_always_writes() {
    let (_, builder) = builder_over(Facts::default());
    let album = Album {
        id: "al1".into(),
        title: "Mezzanine".into(),
        artist: "Massive Attack".into(),
        year: Some(1998),
        ..Default::default()
    };
    let id3 = builder.convert_album_to_xml(&album, NS);
    assert_eq!(id3.attribute("duration"), Some("0"));
    assert_eq!(id3.attribute("songCount"), Some("0"));
    assert_eq!(id3.attribute("name"), Some("Mezzanine"));
    assert_eq!(id3.attribute("isDir"), None);
    assert_eq!(id3.attribute("userRating"), None);
    let release = id3.elements_named(NS, "releaseDate").next().expect("releaseDate");
    assert_eq!(release.attribute("year"), Some("1998"));
    assert!(id3.elements_named(NS, "originalReleaseDate").next().is_none());

    let json = builder.convert_album_to_json(&album);
    assert_eq!(json["userRating"], 0);
    assert_eq!(json["originalReleaseDate"], json!({}));
    assert_eq!(json["releaseDate"], json!({ "year": 1998 }));
    assert_eq!(json["isCompilation"], false);
    assert!(
        !json.contains_key("genre"),
        "an empty genre is left out: {json:?}"
    );

    let child = builder.convert_album_to_xml_as(&album, NS, AlbumShape::Child);
    assert_eq!(child.attribute("isDir"), Some("true"));
    assert_eq!(child.attribute("title"), Some("Mezzanine"));
    let child_json = builder.convert_album_to_json_as(&album, AlbumShape::Child);
    assert_eq!(child_json["mediaType"], "album");
    assert_eq!(child_json["bpm"], 0);
    assert_eq!(child_json["replayGain"], json!({}));
}

#[test]
fn an_outside_rows_length_is_what_its_next_play_serves_else_the_catalogs() {
    let mut facts = Facts::default();
    facts.rows.insert("a".into(), video_row(465));
    facts.rows.insert(
        "b".into(),
        RowFacts {
            catalog: Some(526),
            ..Default::default()
        },
    );
    let (_, builder) = builder_over(facts);
    let row = |id: &str, catalog: Option<i32>| {
        builder.convert_song_to_json(&Song {
            id: id.into(),
            catalog_seconds: catalog,
            // A mint input never reaches a row.
            duration: Some(999),
            ..outside()
        })
    };
    assert_eq!(row("a", Some(330))["duration"], 465);
    assert_eq!(row("a", Some(330))["size"], 7_441_000);
    assert_eq!(row("b", Some(330))["duration"], 526);
    assert_eq!(row("c", Some(330))["duration"], 330);
    assert!(!row("c", None).contains_key("duration"));
    let reply = builder.create_song_response_with(
        "json",
        &Song {
            id: "b".into(),
            ..outside()
        },
        Some(465),
    );
    assert_eq!(json_of(&reply)["subsonic-response"]["song"]["duration"], 465);
}

#[test]
fn the_next_videos_credits_reach_fresh_and_stored_rows_in_the_callers_shape() {
    let song = outside();
    let (_, plain) = builder_over(Facts::default());
    let stored = plain.convert_song_to_json_stored(&song);
    assert_eq!(stored["artists"].as_array().unwrap().len(), 1);
    let expected = json!([
        {"id": "Artist:Massive Attack", "name": "Massive Attack"},
        {"id": "Artist:Elizabeth Fraser", "name": "Elizabeth Fraser"}
    ]);
    for shape in [
        ServeShape::Full,
        ServeShape::NumericLength,
        ServeShape::Legacy,
        ServeShape::Minimal,
    ] {
        let mut facts = Facts {
            song_shape: Some(shape),
            ..Default::default()
        };
        facts.rows.insert(
            song.id.clone(),
            RowFacts {
                credited_artists: vec!["Massive Attack".into(), "Elizabeth Fraser".into()],
                ..video_row(331)
            },
        );
        let (_, builder) = builder_over(facts);
        let fresh = builder.convert_song_to_json(&song);
        let xml = builder.convert_song_to_xml(&song, NS);
        let reply = builder.create_stored_chart_playlist_response(
            "json",
            Fields::new(),
            &[Value::Object(stored.clone())],
        );
        let playlist = json_of(&reply);
        let entry = &playlist["subsonic-response"]["playlist"]["entry"][0];
        if shape.is_full() {
            assert_eq!(fresh["artists"], expected);
            assert_eq!(entry["artists"], expected);
            assert_eq!(xml.elements_named(NS, "artists").count(), 2);
            assert_eq!(entry["albumArtists"], stored["albumArtists"]);
        } else {
            assert!(!fresh.contains_key("artists"));
            assert!(entry.get("artists").is_none());
            assert_eq!(xml.elements_named(NS, "artists").count(), 0);
        }
    }
}

#[test]
fn a_stored_row_loses_what_is_no_longer_known() {
    let mut facts = Facts::default();
    facts.rows.insert(
        "old".into(),
        RowFacts {
            catalog: Some(526),
            ..Default::default()
        },
    );
    let (_, builder) = builder_over(facts);
    // A row an older build stored with what it knew then: a refused video's length, size,
    // format, gain and recording.
    let stored = json!({
        "id": "old", "title": "Teardrop", "artist": "Massive Attack", "album": "Mezzanine",
        "coverArt": "old", "size": 999, "contentType": "audio/webm", "suffix": "webm",
        "duration": 465, "bitRate": 160, "replayGain": { "trackGain": -7.0 },
        "musicBrainzId": "x", "artists": [{ "id": "ar", "name": "Massive Attack", "musicBrainzId": "y" }],
        "isExternal": true,
    });
    let gone = json!({ "id": "gone", "title": "Nothing", "duration": 465, "isExternal": true });
    let library = json!({ "id": "lib1", "title": "Mine", "duration": 200, "isExternal": false });
    let reply = builder.create_stored_chart_playlist_response(
        "json",
        Fields::new(),
        &[stored, gone, library.clone()],
    );
    let playlist = json_of(&reply)["subsonic-response"]["playlist"].clone();
    let rows = playlist["entry"].as_array().expect("entries");
    assert_eq!(rows[0]["duration"], 526);
    assert_eq!(rows[0]["suffix"], "m4a");
    assert_eq!(rows[0]["contentType"], "audio/mp4");
    assert_eq!(rows[0]["bitRate"], 128);
    assert!(rows[0].get("size").is_none(), "{}", rows[0]);
    assert_eq!(rows[0]["replayGain"], json!({}));
    assert_eq!(rows[0]["musicBrainzId"], "");
    assert!(rows[0]["artists"][0].get("musicBrainzId").is_none());
    assert!(rows[1].get("duration").is_none(), "{}", rows[1]);
    assert_eq!(rows[2], library);
    assert_eq!(playlist["songCount"], 3);
    assert_eq!(playlist["duration"], 526 + 200);
}

#[test]
fn a_row_made_for_this_answer_is_taken_as_it_is_and_never_carries_its_mark_out() {
    let mut facts = Facts::default();
    facts.rows.insert("abc123".into(), video_row(465));
    let (facts, builder) = builder_over(facts);
    let fresh = Value::Object(builder.convert_song_to_json_fresh(&outside()));
    let listed_once = facts.listed.lock().expect("not poisoned").len();
    let reply = builder.create_stored_chart_playlist_response("json", Fields::new(), &[fresh]);
    assert_eq!(facts.listed.lock().expect("not poisoned").len(), listed_once);
    assert!(!reply.text().contains("octoFresh"), "{}", reply.text());
    let xml = builder.create_stored_chart_playlist_response(
        "xml",
        Fields::new(),
        &[Value::Object(builder.convert_song_to_json_fresh(&outside()))],
    );
    assert!(!xml.text().contains("octoFresh"));
}

#[test]
fn legacy_and_minimal_clients_get_navidromes_shapes() {
    let library = Node::from_value(&Value::Object(navidrome_song()));
    let stored = Node::from_value(&Value::Object(
        builder_over(Facts::default())
            .1
            .convert_song_to_json_stored(&outside()),
    ));
    for (shape, kept) in [
        (ServeShape::Legacy, None),
        (ServeShape::Minimal, Some(["id", "title", "isDir"])),
    ] {
        let (_, builder) = builder_over(Facts {
            song_shape: Some(shape),
            album_shape: Some(ServeShape::Legacy),
            ..Default::default()
        });
        let reply = builder.create_stored_entries_playlist_response(
            "json",
            Fields::new(),
            &[library.clone(), stored.clone()],
        );
        let body = json_of(&reply);
        for row in body["subsonic-response"]["playlist"]["entry"]
            .as_array()
            .expect("entries")
        {
            let row = row.as_object().expect("a row");
            match kept {
                Some(keys) => {
                    let mut names: Vec<&str> = row.keys().map(String::as_str).collect();
                    names.sort_unstable();
                    let mut want = keys.to_vec();
                    want.sort_unstable();
                    assert_eq!(names, want, "{shape:?}");
                }
                None => {
                    for key in OPEN_SUBSONIC_SONG {
                        assert!(!row.contains_key(*key), "{shape:?} {key}");
                    }
                    assert!(row.contains_key("isExternal"), "Octo's own keys stay");
                }
            }
        }
        let album = builder.convert_album_to_json(&Album {
            id: "al".into(),
            title: "T".into(),
            artist: "A".into(),
            ..Default::default()
        });
        assert!(
            !album.contains_key("genres") && !album.contains_key("releaseDate"),
            "{album:?}"
        );
        assert!(album.contains_key("songCount"));
    }
}

#[test]
fn what_is_still_to_learn_is_asked_and_nothing_more() {
    let mut facts = Facts::default();
    facts.rows.insert(
        "abc123".into(),
        RowFacts {
            wanted: FactsWanted {
                size: false,
                seconds: true,
                loudness: false,
            },
            ..Default::default()
        },
    );
    facts.rows.insert("known".into(), video_row(465));
    let (facts, builder) = builder_over(facts);
    builder.convert_song_to_json(&outside());
    builder.convert_song_to_json(&Song {
        id: "known".into(),
        ..outside()
    });
    let wanted = facts.wanted.lock().expect("not poisoned").clone();
    assert_eq!(wanted.len(), 1);
    assert_eq!(wanted[0].0, "abc123");
    assert!(wanted[0].1.seconds && !wanted[0].1.size);
    assert_eq!(*facts.listed.lock().expect("not poisoned"), ["abc123", "known"]);
}

#[test]
fn library_songs_octo_re_renders_keep_every_field_navidrome_gave() {
    let row = Value::Object(navidrome_song());
    let (_, builder) = builder_over(Facts::default());
    let song = Song {
        id: "6TOMTUtoEzhnB8tjXmNY5V".into(),
        title: "Polar Night".into(),
        is_local: true,
        suggested_by: Some("Last.fm".into()),
        library_row: Some(Arc::new(row.clone())),
        ..Default::default()
    };
    let ours = builder.convert_song_to_json(&song);
    for (key, value) in navidrome_song() {
        assert_eq!(ours.get(&key), Some(&value), "{key}");
    }
    assert_eq!(ours["octoSuggestedBy"], "Last.fm");
    let xml = builder.convert_song_to_xml(&song, NS);
    assert_eq!(xml.attribute("channelCount"), Some("1"));
    assert_eq!(xml.elements_named(NS, "genres").count(), 1);
    assert_eq!(xml.attribute("isExternal"), Some("false"));
}

fn json_of(reply: &SubsonicReply) -> Value {
    serde_json::from_str(&reply.text()).expect("JSON")
}

/// An outside row whose video is proven carries the recording, its one artist and its codes in
/// OpenSubsonic's own fields, each code once; with two artist ids no artist id is claimed; with
/// no proof the recording is "" and no artist carries one.
#[test]
fn proven_ids_on_outside_rows() {
    let proven = octo_core::soulseek::ProvenIds {
        video: "AAAAAAAAAA1".into(),
        recording: Some("rec".into()),
        artist_ids: vec!["ar".into()],
        isrcs: vec!["GBAAA0000001".into()],
    };
    let row_with = |proof: Option<octo_core::soulseek::ProvenIds>| {
        let mut facts = Facts::default();
        facts.rows.insert(
            "abc123".into(),
            RowFacts {
                proven: proof,
                ..video_row(465)
            },
        );
        let (_, builder) = builder_over(facts);
        builder.convert_song_to_json(&Song {
            isrc: Some("GBAAA0000001".into()),
            ..outside()
        })
    };

    let row = row_with(Some(proven.clone()));
    assert_eq!(row["musicBrainzId"], "rec");
    assert_eq!(row["artists"][0]["musicBrainzId"], "ar");
    assert!(row["albumArtists"][0].get("musicBrainzId").is_none());
    assert_eq!(
        row["isrc"],
        json!(["GBAAA0000001"]),
        "the song's own code and the proof's are one"
    );

    let two = row_with(Some(octo_core::soulseek::ProvenIds {
        artist_ids: vec!["ar".into(), "ar-2".into()],
        recording: None,
        ..proven
    }));
    assert_eq!(two["musicBrainzId"], "");
    assert!(two["artists"][0].get("musicBrainzId").is_none());

    let none = row_with(None);
    assert_eq!(none["musicBrainzId"], "");
    assert!(none["artists"][0].get("musicBrainzId").is_none());
    assert_eq!(none["isrc"], json!(["GBAAA0000001"]));
}

#[test]
fn an_album_the_catalog_calls_a_compilation_is_one_in_both_formats() {
    let (_, builder) = builder_over(Facts::default());
    let compilation = Album {
        id: "al2".into(),
        title: "Now 100".into(),
        artist: "Various Artists".into(),
        release_types: vec!["album".into()],
        ..Default::default()
    };
    let json = builder.convert_album_to_json(&compilation);
    assert_eq!(json["isCompilation"], true);
    let id3 = builder.convert_album_to_xml(&compilation, NS);
    assert_eq!(id3.attribute("isCompilation"), Some("true"));

    let ordinary = Album {
        id: "al3".into(),
        title: "Mezzanine".into(),
        artist: "Massive Attack".into(),
        release_types: vec!["album".into()],
        ..Default::default()
    };
    assert_eq!(builder.convert_album_to_json(&ordinary)["isCompilation"], false);
}
