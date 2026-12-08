use super::*;

fn read_with(tags: &[(&str, String)]) -> RawRead {
    RawRead {
        container: Container::Flac,
        source: ExtractSource::Rust,
        tags: tags
            .iter()
            .map(|(name, value)| (name.to_string(), vec![value.clone()]))
            .collect(),
        audio: AudioProperties {
            duration_ms: 215_000,
            bit_rate: 900,
            sample_rate: 44_100,
            bit_depth: Some(16),
            channels: 2,
            codec: "FLAC".to_owned(),
        },
        has_picture: true,
        lyrics: BTreeMap::from([("lyrics".to_owned(), vec!["la la".to_owned()])]),
        picture_marks: None,
    }
}

#[test]
fn a_read_under_the_cap_is_stored_whole_with_its_lyrics_apart() {
    let read = read_with(&[("title", "Halo".to_owned()), ("artist", "Beyoncé".to_owned())]);
    let stored = read.stored();
    assert!(!stored.raw_cut);
    assert!(!stored.raw.contains("la la"));
    let back = RawRead::from_stored(&stored.raw, stored.raw_lyrics.as_deref()).expect("reads");
    assert_eq!(back, read);
}

#[test]
fn a_read_over_the_cap_is_cut_by_whole_tags_and_flagged() {
    let big = "x".repeat(RAW_CAP_BYTES);
    let read = read_with(&[
        ("album", "A".to_owned()),
        ("comment", big),
        ("title", "T".to_owned()),
    ]);
    let stored = read.stored();
    assert!(stored.raw_cut);
    assert!(stored.raw.len() <= RAW_CAP_BYTES);
    let back = RawRead::from_stored(&stored.raw, stored.raw_lyrics.as_deref()).expect("reads");
    assert_eq!(back.tags.get("album"), Some(&vec!["A".to_owned()]));
    assert_eq!(back.tags.get("comment"), None);
    assert_eq!(back.audio, read.audio);
    assert_eq!(back.lyrics, read.lyrics);
}

#[test]
fn an_expired_budget_stops_the_parse() {
    let budget = ParseBudget::new();
    assert_eq!(budget.check(), Ok(()));
    let watchdog = budget.clone();
    watchdog.expire();
    let error = budget.check().expect_err("expired");
    assert!(error.parse_deadline);
    assert_eq!(error.class, ErrorClass::Permanent);
    assert_eq!(extract_key(Container::Mp4, 3), "mp4:3");
    assert_eq!(Container::ALL.len(), 12);
}

#[test]
fn picture_marks_are_never_stored() {
    let mut read = read_with(&[("title", "One".to_owned())]);
    let plain = read.stored();
    read.picture_marks = Some(vec![PictureMark::of(b"front")]);
    let marked = read.stored();
    assert_eq!(marked, plain, "the stored read is the same with or without marks");
    assert!(!marked.raw.contains("picture_marks"));
    let back = RawRead::from_stored(&marked.raw, marked.raw_lyrics.as_deref()).expect("it reads back");
    assert_eq!(back.picture_marks, None, "a read from the store carries no marks");
}
