use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use octo_library::{LibPath, SongFacts};
use serde_json::{Value, json};

use super::*;
use crate::services::own_library::kinds::{PairingOutcome, ReportKind};
use crate::services::own_library::meta;
use crate::services::own_library::schema::test_db;

fn song_json(facts: &SongFacts, credits: &[Credit]) -> Map<String, Value> {
    octo_json(&OctoSong {
        facts,
        album_id: "al-1",
        folder_id: "fo-1",
        size: 100,
        credits,
        genres: &[("g-1".to_owned(), "Rock".to_owned())],
    })
}

fn credit(role: &str, sub_role: &str, id: &str, name: &str) -> Credit {
    Credit {
        rk: 1,
        role: role.to_owned(),
        sub_role: sub_role.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
    }
}

/// Navidrome's row for the same song, built from Octo's so a test changes only what it names.
fn navidrome_of(octo: &Map<String, Value>) -> Value {
    Value::Object(octo.clone())
}

#[test]
fn reports_are_listed_newest_first_and_fifty_of_a_kind_are_kept() {
    let conn = test_db::conn();
    for n in 0..52 {
        write(&conn, ReportKind::Parity, 1_000 + n, &json!({ "n": n })).expect("written");
    }
    write(&conn, ReportKind::Continuity, 5_000, &json!({ "c": 1 })).expect("written");
    let parity = list(&conn, ReportKind::Parity, 100).expect("listed");
    assert_eq!(parity.len(), 50);
    assert_eq!(parity[0].body, json!({ "n": 51 }));
    assert_eq!(parity[49].body, json!({ "n": 2 }));
    assert_eq!(list(&conn, ReportKind::Continuity, 100).expect("listed").len(), 1);
    let newest: Value = latest_body(&conn, ReportKind::Parity)
        .expect("read")
        .expect("there");
    assert_eq!(newest, json!({ "n": 51 }));
    assert!(latest(&conn, ReportKind::Adoption).expect("read").is_none());
}

#[test]
fn a_report_equal_to_the_newest_of_its_kind_is_not_written_again() {
    let conn = test_db::conn();
    assert!(
        write_if_changed(&conn, ReportKind::Settings, 1, &json!({ "a": 1 }))
            .expect("ok")
            .is_some()
    );
    assert!(
        write_if_changed(&conn, ReportKind::Settings, 2, &json!({ "a": 1 }))
            .expect("ok")
            .is_none()
    );
    assert!(
        write_if_changed(&conn, ReportKind::Settings, 3, &json!({ "a": 2 }))
            .expect("ok")
            .is_some()
    );
    assert!(
        write_if_changed(&conn, ReportKind::Settings, 4, &json!({ "a": 1 }))
            .expect("ok")
            .is_some()
    );
    assert_eq!(list(&conn, ReportKind::Settings, 10).expect("listed").len(), 3);
}

#[test]
fn performer_credits_lyrics_and_pair_tags_compare_as_sets() {
    let mut facts = SongFacts {
        title: "One".to_owned(),
        lyrics: r#"[{"lang":"eng","line":[{"value":"a"}],"synced":false},{"lang":"xxx","line":[{"value":"b"}],"synced":false}]"#
            .to_owned(),
        ..SongFacts::default()
    };
    facts.tags.insert(
        "performer".to_owned(),
        vec!["guitar\u{200b}Ann".to_owned(), "drums\u{200b}Bo".to_owned()],
    );
    facts
        .tags
        .insert("lyrics:eng".to_owned(), vec!["x".to_owned(), "y".to_owned()]);
    let credits = [
        credit("artist", "", "ar-1", "Cy"),
        credit("performer", "Guitar", "ar-2", "Ann"),
        credit("performer", "Drums", "ar-3", "Bo"),
    ];
    let octo = song_json(&facts, &credits);
    let mut navidrome = navidrome_of(&octo);
    navidrome["lyrics"] = json!(
        r#"[{"synced":false,"line":[{"value":"b"}],"lang":"xxx"},{"lang":"eng","synced":false,"line":[{"value":"a"}]}]"#
    );
    navidrome["tags"]["performer"] = json!(["drums\u{200b}Bo", "guitar\u{200b}Ann"]);
    navidrome["tags"]["lyrics:eng"] = json!(["y", "x"]);
    navidrome["participants"]["performer"] = json!([
        { "id": "ar-3", "name": "BO", "subRole": "Drums", "missing": false },
        { "id": "ar-2", "name": "Ann", "subRole": "Guitar", "missing": false },
    ]);
    let mut tally = ParityTally::default();
    assert!(!tally.compare(1, 0, "a.flac", &octo, &navidrome, None));

    // Every other list keeps its order.
    navidrome["participants"]["artist"] = json!([
        { "id": "ar-9", "name": "Dee" },
        { "id": "ar-1", "name": "Cy" },
    ]);
    let mut octo_two = octo.clone();
    octo_two["participants"]["artist"] = json!([
        { "id": "ar-1", "name": "Cy", "subRole": "" },
        { "id": "ar-9", "name": "Dee", "subRole": "" },
    ]);
    assert!(tally.compare(2, 0, "b.flac", &octo_two, &navidrome, None));
    let report = tally.finish(ParityReport::default(), &HashMap::from([(1, 0), (2, 0)]));
    assert_eq!(report.fields["participants"].count, 1);
    assert_eq!(report.fields["tags"].count, 0);
    assert_eq!(report.fields["lyrics"].count, 0);
}

#[test]
fn absent_values_equal_empty_ones_and_durations_compare_as_f32() {
    let facts = SongFacts {
        title: "One".to_owned(),
        duration: 3.06,
        rg_track_gain: Some(-6.0),
        bit_depth: None,
        bpm: None,
        ..SongFacts::default()
    };
    let octo = song_json(&facts, &[]);
    let mut navidrome = navidrome_of(&octo);
    let object = navidrome.as_object_mut().expect("an object");
    for absent in [
        "discSubtitle",
        "bitDepth",
        "bpm",
        "comment",
        "mbzArtistId",
        "tags",
    ] {
        object.remove(absent);
    }
    object.insert("duration".to_owned(), json!(3.06));
    object.insert("rgTrackGain".to_owned(), json!(-6));
    object.insert("lyrics".to_owned(), json!("[]"));
    let mut tally = ParityTally::default();
    assert!(!tally.compare(1, 0, "a.flac", &octo, &navidrome, None));
    navidrome["duration"] = json!(3.07);
    assert!(tally.compare(2, 0, "a.flac", &octo, &navidrome, None));
}

#[test]
fn every_compared_field_is_named_once_and_octo_fills_each() {
    let names: BTreeSet<&str> = SONG_FIELDS.iter().map(|(name, _)| *name).collect();
    assert_eq!(names.len(), SONG_FIELDS.len());
    let octo = song_json(&SongFacts::default(), &[]);
    let keys: BTreeSet<&str> = octo.keys().map(String::as_str).collect();
    assert_eq!(keys, names);
    let report = ParityTally::default().finish(ParityReport::default(), &HashMap::new());
    assert_eq!(report.fields.len(), SONG_FIELDS.len() + 1);
    assert!(report.fields.contains_key(BIRTH_TIME));
    assert!(report.fields.values().all(|found| found.count == 0));
}

#[test]
fn finish_drops_rows_that_changed_during_the_walk() {
    let facts = SongFacts {
        title: "One".to_owned(),
        ..SongFacts::default()
    };
    let octo = song_json(&facts, &[]);
    let mut navidrome = navidrome_of(&octo);
    navidrome["title"] = json!("Two");
    let mut tally = ParityTally::default();
    assert!(tally.compare(
        1,
        5,
        "kept.flac",
        &octo,
        &navidrome,
        Some((1_000, Some("1970-01-01T00:00:01.000500Z")))
    ));
    assert!(tally.compare(2, 7, "moved.flac", &octo, &navidrome, None));
    assert_eq!(tally.differing(), vec![1, 2]);
    let report = tally.finish(ParityReport::default(), &HashMap::from([(1, 5), (2, 8)]));
    assert_eq!(report.matched, 2);
    assert_eq!(report.rows_differing, 1);
    assert_eq!(report.changed_during_walk, 1);
    assert_eq!(report.fields["title"].count, 1);
    assert_eq!(report.fields["title"].examples.len(), 1);
    assert_eq!(report.fields["title"].examples[0].path, "kept.flac");
    assert_eq!(report.birth_compared, 1);
    assert_eq!(report.fields[BIRTH_TIME].count, 0, "equal to the millisecond");
}

#[test]
fn found_counts_everything_and_keeps_twenty_examples() {
    let mut found = Found::default();
    for n in 0..30 {
        found.add(|| format!("e{n}"));
    }
    let mut other = Found::default();
    other.add(|| "x".to_owned());
    found.absorb(other);
    assert_eq!(found.count, 31);
    assert_eq!(found.examples.len(), EXAMPLES);
    assert_eq!(found.examples[0], "e0");
}

#[test]
fn continuity_counts_and_lists_one_librarys_divergences() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let other = meta::create_library(
        &conn,
        "Alex",
        Path::new("/members/alex"),
        2,
        &LibPath::root(),
        1_000,
    )
    .expect("the second library");
    let insert = |lib: i64, sk: i64, outcome: Option<PairingOutcome>, at: i64| {
        conn.execute(
            "INSERT INTO pairing (lib, sk, to_path, octo_id, navidrome_id, outcome, pass, at_utc,
                 checked_walk, checked_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, 1, ?7)",
            rusqlite::params![
                lib,
                sk,
                format!("p{sk}.flac").as_bytes(),
                format!("o{sk}"),
                format!("n{sk}"),
                outcome,
                at
            ],
        )
        .expect("a pairing row");
    };
    insert(lib, 1, Some(PairingOutcome::Same), 10);
    insert(lib, 2, Some(PairingOutcome::OctoKeptNavidromeLost), 20);
    insert(lib, 3, Some(PairingOutcome::OrderDiffers), 30);
    insert(lib, 4, Some(PairingOutcome::BothNew), 40);
    insert(other, 5, Some(PairingOutcome::OctoLostNavidromeKept), 50);
    let report = continuity(&conn, lib, 7, BTreeMap::new(), 2).expect("built");
    assert_eq!(report.walk, 7);
    assert_eq!(report.waiting, 2);
    assert_eq!(report.totals.values().sum::<u64>(), 4);
    assert_eq!(report.totals["same"], 1);
    let paths: Vec<&str> = report.divergences.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["p3.flac", "p2.flac"]);
}

#[test]
fn folded_outcomes_keep_their_totals_and_examples_and_leave_no_checked_rows() {
    let conn = test_db::conn();
    let lib = test_db::add_library(&conn);
    let insert = |sk: i64, outcome: Option<PairingOutcome>, at: i64| {
        conn.execute(
            "INSERT INTO pairing (lib, sk, to_path, octo_id, navidrome_id, outcome, pass, at_utc,
                 checked_walk, checked_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, 1, ?7)",
            rusqlite::params![
                lib,
                sk,
                format!("p{sk}.flac").as_bytes(),
                format!("o{sk}"),
                format!("n{sk}"),
                outcome,
                at
            ],
        )
        .expect("a pairing row");
    };
    let rows = || test_db::count(&conn, "SELECT COUNT(*) FROM pairing");
    // Ten adoptions, each checking three changes; one change waits for Navidrome throughout.
    insert(1_000, None, 1);
    for walk in 0..10i64 {
        let base = walk * 3;
        insert(base, Some(PairingOutcome::Same), base);
        insert(base + 1, Some(PairingOutcome::Same), base + 1);
        insert(base + 2, Some(PairingOutcome::OrderDiffers), base + 2);
        let report = continuity(&conn, lib, walk, BTreeMap::new(), 1).expect("built");
        assert_eq!(report.totals["same"], u64::try_from(2 * (walk + 1)).unwrap());
        assert_eq!(report.totals["order-differs"], u64::try_from(walk + 1).unwrap());
        assert_eq!(
            report.divergences[0].path,
            format!("p{}.flac", base + 2),
            "the newest first"
        );
        fold_checked(&conn, lib, &report).expect("folded");
        assert_eq!(rows(), 1, "only the waiting change stays");
    }
    let report = continuity(&conn, lib, 10, BTreeMap::new(), 1).expect("built");
    assert_eq!(report.totals.values().sum::<u64>(), 30);
    assert_eq!(report.divergences.len(), 10);
    assert_eq!(report.divergences[9].path, "p2.flac", "the oldest kept example");
    assert_eq!(
        test_db::count(&conn, "SELECT COUNT(*) FROM pairing WHERE outcome IS NULL"),
        1
    );
}

#[test]
fn card_lines_say_what_the_newest_reports_say() {
    use crate::services::own_library::navidrome_walk::{SettingsRead, SettingsReport, VersionReport};
    let conn = test_db::conn();
    assert!(card_lines(&conn).expect("read").is_empty());

    let (version, _) = VersionReport::for_version(Some("0.40.0"));
    write(&conn, ReportKind::Version, 1, &version).expect("stored");
    let mut settings = octo_library::rules::NavidromeSettings {
        assumed_default: BTreeSet::from(["scanner.genreSeparators".to_owned()]),
        ..Default::default()
    };
    write(
        &conn,
        ReportKind::Settings,
        2,
        &SettingsReport {
            read: SettingsRead::Read,
            settings: settings.clone(),
        },
    )
    .expect("stored");
    let lines = card_lines(&conn).expect("read");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(Some(&lines[0]), version.line.as_ref());
    assert!(lines[1].contains("did not say 1 of its settings"), "{lines:?}");

    // A newer, quiet report clears its line.
    let (ported, _) = VersionReport::for_version(Some("0.64.2"));
    write(&conn, ReportKind::Version, 3, &ported).expect("stored");
    settings.assumed_default.clear();
    write(
        &conn,
        ReportKind::Settings,
        4,
        &SettingsReport {
            read: SettingsRead::Read,
            settings,
        },
    )
    .expect("stored");
    assert!(card_lines(&conn).expect("read").is_empty());
}

#[test]
fn a_stored_report_serializes_with_camel_case_names_and_its_body_as_stored() {
    let conn = test_db::conn();
    write(&conn, ReportKind::Version, 5, &json!({ "line": "x" })).expect("stored");
    let stored = latest(&conn, ReportKind::Version)
        .expect("read")
        .expect("a report");
    let value = serde_json::to_value(&stored).expect("serializes");
    assert_eq!(value["createdUtc"], json!(5));
    assert_eq!(value["kind"], json!("version"));
    assert_eq!(value["body"], json!({ "line": "x" }));
    assert!(value.get("created_utc").is_none());
}
