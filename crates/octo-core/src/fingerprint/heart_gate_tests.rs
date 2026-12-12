use super::*;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::json;

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 28, 12, minute, 0).unwrap()
}

/// A video source is written by its field names, and reads back the same.
#[test]
fn a_video_source_is_written_by_its_field_names() {
    let video = HeardSource::Video {
        id: "abc".into(),
        size: Some(4_000_000),
        content_type: "audio/mp4".into(),
        itag: Some(140),
    };
    let text = serde_json::to_string(&video).unwrap();
    assert_eq!(
        text,
        r#"{"Video":{"Id":"abc","Size":4000000,"ContentType":"audio/mp4","Itag":140}}"#
    );
    assert_eq!(serde_json::from_str::<HeardSource>(&text).unwrap(), video);
    assert_eq!(video.video_id(), Some("abc"));
}

/// A copy source writes only what it knows, and its ready time in Octo's date form.
#[test]
fn a_copy_source_writes_only_what_it_knows() {
    let copy = HeardSource::Copy {
        key: "soulseek_a".into(),
        ready_at: None,
        source_file: None,
    };
    let text = serde_json::to_string(&copy).unwrap();
    assert_eq!(text, r#"{"Copy":{"Key":"soulseek_a"}}"#);
    assert_eq!(serde_json::from_str::<HeardSource>(&text).unwrap(), copy);
    let dated = HeardSource::Copy {
        key: "soulseek_a".into(),
        ready_at: Some(at(5)),
        source_file: Some("Help!.flac".into()),
    };
    let text = serde_json::to_string(&dated).unwrap();
    assert!(text.contains(r#""ReadyAt":"2026-10-28T12:05:00Z""#), "{text}");
    assert_eq!(serde_json::from_str::<HeardSource>(&text).unwrap(), dated);
    assert_eq!(dated.video_id(), None);
}

/// Waits and origins are written by their names, which `name()` gives too.
#[test]
fn waits_and_origins_are_written_by_their_names() {
    for waiting in WaitingFor::ALL {
        let text = serde_json::to_string(&waiting).unwrap();
        assert_eq!(text, format!("\"{}\"", waiting.name()));
        let back: WaitingFor = serde_json::from_str(&text).unwrap();
        assert_eq!(back, waiting);
    }
    for origin in AcquisitionOrigin::ALL {
        let text = serde_json::to_string(&origin).unwrap();
        assert_eq!(text, format!("\"{}\"", origin.name()));
        let back: AcquisitionOrigin = serde_json::from_str(&text).unwrap();
        assert_eq!(back, origin);
    }
}

/// A gate round-trips through its saved form.
#[test]
fn a_heart_gate_round_trips() {
    let gate = HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(HeardRecording {
            ids: vec!["a1".into()],
            isrcs: vec!["GBAYE0601465".into()],
            title: "Help!".into(),
            artist: "The Beatles".into(),
            ..Default::default()
        }),
        heard: Some(HeardRecord {
            heard_at: at(1),
            source: HeardSource::Library {
                path: "/music/help.flac".into(),
            },
            sample_id: Some("s1".into()),
            seconds: Some(139),
            server_made: false,
        }),
        heard_seconds: Some(139),
        expected_seconds: ExpectedSeconds::Some(141),
        legacy_heard_seconds: None,
        reading: HeardReading::RStays {
            tag: Some("a1".into()),
        },
        keyless_clip: KeylessClip::NotAsked,
    };
    let text = serde_json::to_string(&gate).unwrap();
    let back: HeartGate = serde_json::from_str(&text).unwrap();
    assert_eq!(back, gate);
    assert!(text.contains(r#""Reading":{"RStays":{"Tag":"a1"}}"#), "{text}");
    assert!(text.contains(r#""SampleId":"s1","Seconds":139"#), "{text}");
    assert!(
        text.contains(r#""HeardAudioSeconds":139"#)
            && text.contains(r#""ExpectedSeconds":141"#)
            && text.contains(r#""HeardSeconds":141"#),
        "{text}"
    );
}

/// An album context round-trips with its times, and an unplayed one writes no played time.
#[test]
fn an_album_context_round_trips_with_its_times() {
    let context = AlbumContext {
        user: "brandon".into(),
        client: Some(NATIVE_CLIENT.into()),
        catalog_album_id: "302127".into(),
        album: Some("Help!".into()),
        disc: Some(1),
        track: Some(13),
        total: Some(14),
        isrc: Some("GBAYE0601477".into()),
        explicit: Some(0),
        listed_at: at(2),
        played_at: Some(at(3)),
    };
    let text = serde_json::to_string(&context).unwrap();
    let back: AlbumContext = serde_json::from_str(&text).unwrap();
    assert_eq!(back, context);
    let unplayed = AlbumContext {
        played_at: None,
        ..context
    };
    let text = serde_json::to_string(&unplayed).unwrap();
    assert!(!text.contains("PlayedAt"), "{text}");
}

/// R holds its ids whatever their case.
#[test]
fn r_holds_its_ids_ignoring_case() {
    let r = HeardRecording {
        ids: vec!["ab12".into()],
        ..Default::default()
    };
    assert!(r.holds("AB12"));
    assert!(!r.holds("cd34"));
}

/// A busy clip reading says what it waits for.
#[test]
fn a_busy_clip_reading_names_what_it_waits_for() {
    let reading = HeardReading::Clip(ClipReading::Busy(WaitingFor::Deezer));
    let text = serde_json::to_string(&reading).unwrap();
    assert_eq!(text, r#"{"Clip":{"Busy":"Deezer"}}"#);
    let back: HeardReading = serde_json::from_str(&text).unwrap();
    assert_eq!(back, reading);
}

/// A file's facts start with only its answer and its labels.
#[test]
fn a_file_starts_with_only_its_answer_and_labels() {
    let facts = FileFacts::new(AcoustIdOutcome::Busy, FileLabels::default());
    assert_eq!(facts.answer, AcoustIdOutcome::Busy);
    assert_eq!(facts.heard_master, None);
    assert!(!facts.identical);
    assert!(facts.current_recordings.is_empty());
    assert!(facts.isrc_recordings.is_empty());
}

fn plain_gate(origin: AcquisitionOrigin) -> HeartGate {
    HeartGate {
        user: "brandon".into(),
        origin,
        r: None,
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        reading: HeardReading::NotHeard,
        keyless_clip: KeylessClip::NotAsked,
    }
}

/// The expectation is saved as absent (not worked out), 0 (none found) or its value, and what
/// older builds read under `HeardSeconds` is the expectation once worked out, else their own.
#[test]
fn the_expectation_is_saved_as_absent_zero_or_its_value() {
    assert_eq!(ExpectedSeconds::from_wire(None), ExpectedSeconds::NotComputed);
    assert_eq!(ExpectedSeconds::from_wire(Some(0)), ExpectedSeconds::None);
    assert_eq!(ExpectedSeconds::from_wire(Some(526)), ExpectedSeconds::Some(526));
    for expected in [
        ExpectedSeconds::NotComputed,
        ExpectedSeconds::None,
        ExpectedSeconds::Some(526),
    ] {
        assert_eq!(ExpectedSeconds::from_wire(expected.to_wire()), expected);
    }
    assert_eq!(ExpectedSeconds::of(Some(0)), ExpectedSeconds::None);
    assert_eq!(ExpectedSeconds::of(None), ExpectedSeconds::None);
    assert_eq!(ExpectedSeconds::of(Some(5)), ExpectedSeconds::Some(5));
    assert_eq!(ExpectedSeconds::Some(526).value(), Some(526));
    assert_eq!(ExpectedSeconds::None.value(), None);
    assert!(!ExpectedSeconds::NotComputed.is_computed());
    assert!(ExpectedSeconds::None.is_computed());
    assert_eq!(ExpectedSeconds::NotComputed.rollback(Some(465)), Some(465));
    assert_eq!(ExpectedSeconds::None.rollback(Some(465)), None);
    assert_eq!(ExpectedSeconds::Some(526).rollback(Some(465)), Some(526));
}

/// The heard audio's length and the expectation are saved apart, the expectation once more under
/// `HeardSeconds` for older builds, and both read back.
#[test]
fn a_gate_saves_the_heard_length_and_the_expectation_apart() {
    let gate = HeartGate {
        heard_seconds: Some(465),
        expected_seconds: ExpectedSeconds::Some(526),
        ..plain_gate(AcquisitionOrigin::Heart)
    };
    let saved = serde_json::to_value(&gate).unwrap();
    assert_eq!(
        (
            &saved["HeardAudioSeconds"],
            &saved["ExpectedSeconds"],
            &saved["HeardSeconds"]
        ),
        (&json!(465), &json!(526), &json!(526))
    );
    assert_eq!(serde_json::from_value::<HeartGate>(saved).unwrap(), gate);
    let none = HeartGate {
        expected_seconds: ExpectedSeconds::None,
        ..plain_gate(AcquisitionOrigin::Heart)
    };
    let saved = serde_json::to_value(&none).unwrap();
    assert_eq!(saved["ExpectedSeconds"], json!(0));
    assert!(
        saved.get("HeardSeconds").is_none() && saved.get("HeardAudioSeconds").is_none(),
        "{saved}"
    );
    assert_eq!(serde_json::from_value::<HeartGate>(saved).unwrap(), none);
}

/// A gate an older build saved works its expectation out again before its first use, never takes
/// its `HeardSeconds` as the heard audio's length, and writes that number back unchanged
/// meanwhile; an album heart's track nobody played reads it as the expectation.
#[test]
fn a_gate_an_older_build_saved_works_its_expectation_out_again() {
    let read = |text: &str| serde_json::from_str::<HeartGate>(text).expect("an older gate reads");
    let heart = read(r#"{"User":"brandon","Origin":"Heart","HeardSeconds":465,"Reading":"NotHeard"}"#);
    assert_eq!(
        (
            heart.expected_seconds,
            heart.heard_seconds,
            heart.legacy_heard_seconds
        ),
        (ExpectedSeconds::NotComputed, None, Some(465))
    );
    let saved = serde_json::to_value(&heart).unwrap();
    assert_eq!(saved["HeardSeconds"], json!(465));
    assert!(
        saved.get("ExpectedSeconds").is_none() && saved.get("HeardAudioSeconds").is_none(),
        "{saved}"
    );

    let album = read(r#"{"User":"brandon","Origin":"AlbumHeart","HeardSeconds":201,"Reading":"NotHeard"}"#);
    assert_eq!(
        (album.expected_seconds, album.legacy_heard_seconds),
        (ExpectedSeconds::Some(201), None)
    );

    let played = read(concat!(
        r#"{"User":"brandon","Origin":"AlbumHeart","#,
        r#""Heard":{"HeardAt":"2026-10-28T12:01:00Z","Source":{"Library":{"Path":"/music/a.flac"}}},"#,
        r#""HeardSeconds":201,"Reading":{"RStays":{}}}"#
    ));
    assert_eq!(played.expected_seconds, ExpectedSeconds::NotComputed);
    assert_eq!(played.heard_seconds, None);

    let unknown = read(r#"{"User":"brandon","Origin":"AlbumHeart","Reading":"NotHeard"}"#);
    assert_eq!(unknown.expected_seconds, ExpectedSeconds::NotComputed);
}

/// What the 2026.11.15 release reads of a gate this one saves: the expectation as its length.
#[test]
fn an_older_build_reads_the_expectation_as_the_songs_length() {
    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Gate20261115 {
        user: String,
        origin: AcquisitionOrigin,
        #[serde(default)]
        heard_seconds: Option<i32>,
        reading: HeardReading,
    }
    let gate = HeartGate {
        heard_seconds: Some(465),
        expected_seconds: ExpectedSeconds::Some(526),
        ..plain_gate(AcquisitionOrigin::Heart)
    };
    let old: Gate20261115 = serde_json::from_str(&serde_json::to_string(&gate).unwrap()).unwrap();
    assert_eq!(old.heard_seconds, Some(526));
}

/// R saves the catalog track's length only when it is known.
#[test]
fn r_saves_the_catalog_tracks_length_only_when_known() {
    let r = HeardRecording {
        ids: vec!["a1".into()],
        catalog_seconds: Some(526),
        ..Default::default()
    };
    let text = serde_json::to_string(&r).unwrap();
    assert!(text.contains(r#""CatalogSeconds":526"#), "{text}");
    assert_eq!(serde_json::from_str::<HeardRecording>(&text).unwrap(), r);
    let plain = serde_json::to_string(&HeardRecording::default()).unwrap();
    assert!(!plain.contains("CatalogSeconds"), "{plain}");
}

/// A gate with a keyless clip saves it as `Clip` and reads it back; a gate with none looked for writes
/// nothing, and a gate saved before the clip existed reads as not asked. An older build ignores the
/// field.
#[test]
fn a_gate_saves_its_keyless_clip_and_reads_a_gate_without_one() {
    use crate::fingerprint::keyless::{ClipFound, KeylessClipFacts, VersionClip};
    let found = KeylessClip::Found(KeylessClipFacts {
        print: vec![1, 2, 3],
        found: ClipFound::Isrc,
        title: "Help!".into(),
        version_words_match: true,
        versions: vec![VersionClip {
            title: "Help! (Live)".into(),
            words: vec!["live".into()],
            seconds: 141,
            print: vec![4, 5],
        }],
    });
    let gate = HeartGate {
        keyless_clip: found,
        ..plain_gate(AcquisitionOrigin::Heart)
    };
    let saved = serde_json::to_value(&gate).unwrap();
    assert_eq!(saved["Clip"]["Found"]["Found"], json!("Isrc"));
    assert_eq!(saved["Clip"]["Found"]["Print"], json!([1, 2, 3]));
    assert_eq!(saved["Clip"]["Found"]["VersionWordsMatch"], json!(true));
    assert_eq!(
        saved["Clip"]["Found"]["Versions"][0]["Title"],
        json!("Help! (Live)")
    );
    assert_eq!(serde_json::from_value::<HeartGate>(saved).unwrap(), gate);

    let none = HeartGate {
        keyless_clip: KeylessClip::NoClip,
        ..plain_gate(AcquisitionOrigin::Heart)
    };
    let saved = serde_json::to_value(&none).unwrap();
    assert_eq!(saved["Clip"], json!("NoClip"));
    assert_eq!(serde_json::from_value::<HeartGate>(saved).unwrap(), none);

    let unasked = plain_gate(AcquisitionOrigin::Heart);
    let saved = serde_json::to_value(&unasked).unwrap();
    assert!(saved.get("Clip").is_none(), "{saved}");

    let older =
        serde_json::from_str::<HeartGate>(r#"{"User":"brandon","Origin":"Heart","Reading":"NotHeard"}"#)
            .expect("a gate saved before the clip reads");
    assert_eq!(older.keyless_clip, KeylessClip::NotAsked);

    #[allow(dead_code)]
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct OlderGate {
        user: String,
        origin: AcquisitionOrigin,
        reading: HeardReading,
    }
    let text = serde_json::to_string(&gate).unwrap();
    assert!(serde_json::from_str::<OlderGate>(&text).is_ok(), "{text}");
}

/// A file's facts start with no keyless reading.
#[test]
fn a_file_starts_with_no_keyless_facts() {
    let facts = FileFacts::new(AcoustIdOutcome::Off, FileLabels::default());
    assert!(!facts.keyless);
    assert_eq!(facts.clip, None);
    assert_eq!(facts.heard_version, None);
}
