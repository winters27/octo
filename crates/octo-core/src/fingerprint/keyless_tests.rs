//! Tests for the keyless rules over prints built to a known distance from one another: the sound
//! words, the nearest version, the trusted reading, the judgement and the ISRC rule.

use super::*;
use crate::fingerprint::acoust_id_client::{AcoustIdOutcome, AnswerArtist};
use crate::fingerprint::heart_gate::{
    AcquisitionOrigin, ExpectedSeconds, FileLabels, FileNames, HeardReading,
};
use crate::models::domain::explicit_status;

const CODE: &str = "GBAYE0601465";

/// `n` items that change at every step, every bit of them as likely set as not (xorshift).
fn varied(seed: u32, n: usize) -> Vec<u32> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        })
        .collect()
}

/// `print` with `share` of the bits of its kept items (the clip check drops each end) flipped, so a
/// clip made of it reads exactly that far from `print` itself.
fn flipped(print: &[u32], share: f64) -> Vec<u32> {
    let kept = clip_check::EDGE_ITEMS..print.len() - clip_check::EDGE_ITEMS;
    let items = kept.len();
    let count = (share * (32 * items) as f64).round() as usize;
    let mut out = print.to_vec();
    for j in 0..count {
        out[kept.start + j % items] ^= 1u32 << (j / items);
    }
    out
}

/// A file's print: ten unrelated items, the song, ten more.
fn file_of(song: &[u32]) -> Vec<u32> {
    [varied(901, 10), song.to_vec(), varied(902, 10)].concat()
}

fn clip_of(print: Vec<u32>, found: ClipFound, versions: Vec<VersionClip>) -> KeylessClipFacts {
    KeylessClipFacts {
        print,
        found,
        title: "Help!".into(),
        version_words_match: true,
        versions,
    }
}

fn version(title: &str, print: Vec<u32>) -> VersionClip {
    VersionClip {
        title: title.into(),
        words: vec!["instrumental".into()],
        seconds: 139,
        print,
    }
}

fn song_r() -> HeardRecording {
    HeardRecording {
        ids: vec!["rec-1".into()],
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    }
}

fn mb_recording(id: &str, title: &str, artist: &str, seconds: f64) -> AnswerRecording {
    AnswerRecording {
        id: id.into(),
        title: title.into(),
        artists: vec![AnswerArtist {
            id: Some(format!("artist-{artist}")),
            name: artist.into(),
        }],
        duration_seconds: Some(seconds),
        isrcs: vec![CODE.into()],
        sources: 0,
    }
}

/// A file read while AcoustID cannot answer, `seconds` long.
fn file(seconds: f64) -> FileFacts {
    FileFacts {
        keyless: true,
        seconds: Some(seconds),
        ..FileFacts::new(AcoustIdOutcome::Off, FileLabels::default())
    }
}

/// A file labeled with [`CODE`], whose code MusicBrainz was asked about and answered `listed`.
fn isrc_file(seconds: f64, listed: MusicBrainzFact<Vec<AnswerRecording>>) -> FileFacts {
    FileFacts {
        labels: FileLabels {
            isrcs: vec![CODE.into()],
            recording_id: None,
        },
        isrc_recordings: vec![(CODE.into(), listed)],
        ..file(seconds)
    }
}

fn gate_with(clip: KeylessClip, ids: &[&str]) -> HeartGate {
    HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(HeardRecording {
            ids: ids.iter().map(|id| id.to_string()).collect(),
            ..song_r()
        }),
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::Some(139),
        legacy_heard_seconds: None,
        reading: HeardReading::NotHeard,
        keyless_clip: clip,
    }
}

#[test]
fn the_keyless_print_is_cut_to_120_seconds() {
    let items = keyless_print_items();
    assert!((items as f64 * ITEM_SECONDS - f64::from(KEYLESS_PRINT_SECONDS)).abs() < ITEM_SECONDS);
    let long = varied(1, items + 500);
    assert_eq!(keyless_print(&long), &long[..items]);
    let short = varied(2, 300);
    assert_eq!(keyless_print(&short), &short[..]);
    assert_eq!(keyless_print(&[]), &[] as &[u32]);
}

#[test]
fn sound_words_are_the_different_sound_words_of_a_titles_version_part() {
    let words = |title: &str| sound_words(title).into_iter().collect::<Vec<_>>().join(",");
    assert_eq!(words("Song (Instrumental)"), "instrumental");
    assert_eq!(words("Song [Instrumental]"), "instrumental");
    assert_eq!(words("Song - Live at Wembley"), "live");
    assert_eq!(words("Song - A COLORS SHOW"), "show");
    assert_eq!(words("Song (Remix) (Live)"), "live,remix");
    assert_eq!(words("Song (A Cappella)"), "a cappella");
    assert_eq!(words("Song (Acapella)"), "a cappella");
    assert_eq!(words("Song (Sped Up)"), "sped");
    // "Take" counts only when numbered.
    assert_eq!(words("Song (Take 9)"), "take");
    assert_eq!(words("Song - Alternate Take 2"), "take");
    assert_eq!(words("Song (Take)"), "");
    assert_eq!(words("Greatest Takes"), "");
    assert_eq!(words("Song (Take Two)"), "");
    // Words count by where they sit: the version part is read, the song's own name never is, even
    // when the name carries the same word.
    assert_eq!(words("Take Me Home (Take 3)"), "take");
    assert_eq!(words("Take Me Home"), "");
    assert_eq!(words("Live Forever (Live)"), "live");
    assert_eq!(words("Live Forever"), "");
    assert_eq!(words("Live Forever - Live at Knebworth"), "live");
    // Full-width brackets and en dashes read as the plain ones (the title is folded first).
    assert_eq!(words("Song \u{3010}Live\u{3011}"), "live");
    assert_eq!(words("Song \u{2013} Live at Wembley"), "live");

    // An album's name has no version part: every word of it is read.
    let anywhere = |text: &str| {
        sound_words_anywhere(text)
            .into_iter()
            .collect::<Vec<_>>()
            .join(",")
    };
    assert_eq!(anywhere("Live at Wembley"), "live");
    assert_eq!(anywhere("Unplugged in New York"), "unplugged");
    assert_eq!(anywhere("Greatest Takes"), "");
    assert_eq!(anywhere("Take 3"), "take");
    assert_eq!(anywhere("Live!"), "live");
    assert_eq!(anywhere("Abbey Road"), "");
    // Same-recording words say nothing of another sound.
    for plain in [
        "Song (2004 Remaster)",
        "Song (Radio Edit)",
        "Song - Single Version",
        "Song (Extended Mix)",
        "Song (Clean)",
        "Song (Album Version)",
        "Song",
    ] {
        assert_eq!(words(plain), "", "{plain}");
    }
    // A word of the song's own title is never a sound word.
    assert_eq!(words("Dub Be Good to Me"), "");
    assert_eq!(words("Dub Be Good to Me (Instrumental)"), "instrumental");
}

#[test]
fn a_clips_version_words_match_r_only_when_both_name_the_same_different_sounds() {
    for (clip, r, want) in [
        ("Help!", "Help! (Remastered 2009)", true),
        ("Help! (2015 Remaster)", "Help!", true),
        ("Help! (Radio Edit)", "Help!", true),
        ("Help! (Instrumental)", "Help!", false),
        ("Help!", "Help! (Instrumental)", false),
        ("Help! - Live", "Help! (Live)", true),
        ("Help! (Live)", "Help!", false),
        ("Help! (Live)", "Help! (Demo)", false),
        ("Help! (A Cappella)", "Help! (Acapella)", true),
        ("Take Me Home (Take 3)", "Take Me Home", false),
        ("Take Me Home", "Take Me Home", true),
        ("Live Forever (Live)", "Live Forever", false),
        ("Live Forever - Live", "Live Forever (Live)", true),
        ("Song Live", "Song", false),
        ("Song", "Song Live", false),
        ("Song Live", "Song (Live)", true),
        ("Dub Be Good to Me", "Dub Be Good to Me", true),
        // `plain` keeps "!"; the word split on non-alphanumerics drops it, so this reads `song live`.
        ("Song LIVE!", "Song (Live)", true),
        ("Song \u{3010}Live\u{3011}", "Song (Live)", true),
        ("Song Remastered", "Song", true),
        ("Song Take 2", "Song", false),
        ("Songs Live", "Song", true),
    ] {
        assert_eq!(version_words_match(clip, r), want, "{clip} / {r}");
    }
    assert_eq!(base_title("Help! (Remastered 2009)"), "Help!");
    assert_eq!(base_title("Help! (Instrumental)"), "Help!");
}

#[test]
fn the_nearest_version_is_named_only_a_margin_nearer_than_the_base_clip() {
    let song = varied(21, 100);
    let file = file_of(&song);
    let instrumental = version("Help! (Instrumental)", flipped(&song, 0.02));
    // The song's clip reads 0.218 from the file and a version's 0.02: the file is that version.
    let far_base = flipped(&song, 0.218);
    assert_eq!(
        nearest_version(&far_base, std::slice::from_ref(&instrumental), &file),
        Some("Help! (Instrumental)".to_string())
    );
    // 0.09 against 0.066 is a margin of 0.024, under the line: the song.
    let close_base = flipped(&song, 0.09);
    let close = version("Help! (Live)", flipped(&song, 0.066));
    assert_eq!(nearest_version(&close_base, &[close], &file), None);
    // The nearest of several wins, and a version too flat to slide is skipped.
    let flat = version("Help! (Demo)", vec![7; 100]);
    let farther = version("Help! (Live)", flipped(&song, 0.1));
    assert_eq!(
        nearest_version(
            &far_base,
            &[flat.clone(), farther.clone(), instrumental.clone()],
            &file
        ),
        Some("Help! (Instrumental)".to_string())
    );
    assert_eq!(
        nearest_version(&far_base, std::slice::from_ref(&flat), &file),
        None
    );
    // No versions, or a song clip too flat to read, name nothing.
    assert_eq!(nearest_version(&far_base, &[], &file), None);
    assert_eq!(nearest_version(&[7u32; 100], &[instrumental], &file), None);
    // The margin is the line itself.
    assert_eq!(VERSION_MARGIN, 0.05);
}

#[test]
fn the_120_second_reading_names_the_nearest_version_and_the_whole_print_only_refuses() {
    let song = varied(41, 100);
    let file = file_of(&song);
    let clip = clip_of(
        flipped(&song, 0.1),
        ClipFound::AlbumPlace,
        vec![version("Help! (Live)", flipped(&song, 0.01))],
    );
    let first = first_reading(&clip, &file, false);
    assert_eq!(first.reading, SoundReading::ThisSong);
    assert_eq!(first.version.as_deref(), Some("Help! (Live)"));
    assert!(!first.whole);
    // With no version nearer, the song stays the song.
    let plain = clip_of(flipped(&song, 0.1), ClipFound::AlbumPlace, Vec::new());
    assert_eq!(first_reading(&plain, &file, true).version, None);
    assert!(first_reading(&plain, &file, true).whole);
    // An unrelated print reads as another song and names no version.
    let other = first_reading(&clip, &varied(42, 300), false);
    assert_eq!(other.reading, SoundReading::OtherSongOrTake);
    assert_eq!(other.version, None);
    // The whole print only refuses: a reading of the song on it is unclear, never an accept.
    assert_eq!(
        whole_reading(&clip, &file),
        RawReading {
            reading: SoundReading::Unclear,
            whole: true,
            version: None,
        }
    );
    assert_eq!(
        whole_reading(&clip, &varied(42, 300)).reading,
        SoundReading::OtherSongOrTake
    );
    // A clip too short to read leaves every reading unclear.
    let tiny = clip_of(vec![1; 10], ClipFound::AlbumPlace, Vec::new());
    assert_eq!(first_reading(&tiny, &file, true).reading, SoundReading::Unclear);
    assert_eq!(whole_reading(&tiny, &file).reading, SoundReading::Unclear);
}

#[test]
fn a_reading_is_trusted_only_where_the_clip_can_be_trusted() {
    let raw = |reading: SoundReading, whole: bool, version: Option<&str>| RawReading {
        reading,
        whole,
        version: version.map(str::to_string),
    };
    let clip = |found: ClipFound, matches: bool| KeylessClipFacts {
        version_words_match: matches,
        ..clip_of(Vec::new(), found, Vec::new())
    };
    let album = clip(ClipFound::AlbumPlace, true);
    let by_isrc = clip(ClipFound::Isrc, true);
    let by_title = clip(ClipFound::TitleSearch, true);

    // Another song or take refuses only on a whole print against a clip found by album place or ISRC.
    let other_whole = raw(SoundReading::OtherSongOrTake, true, None);
    assert_eq!(trusted(&other_whole, &album), FileClip::OtherSongOrTake);
    assert_eq!(trusted(&other_whole, &by_isrc), FileClip::OtherSongOrTake);
    assert_eq!(trusted(&other_whole, &by_title), FileClip::Unclear);
    let other_short = raw(SoundReading::OtherSongOrTake, false, None);
    assert_eq!(trusted(&other_short, &album), FileClip::Unclear);

    // Another version is trusted against those two finders and unclear against a title search.
    let version = raw(SoundReading::ThisSong, true, Some("Help! (Instrumental)"));
    let named = FileClip::AnotherVersion {
        title: "Help! (Instrumental)".into(),
    };
    assert_eq!(trusted(&version, &album), named);
    assert_eq!(trusted(&version, &by_isrc), named);
    assert_eq!(trusted(&version, &by_title), FileClip::Unclear);

    // The song reads as the song whichever way its clip was found.
    let song = raw(SoundReading::ThisSong, false, None);
    for found in [&album, &by_isrc, &by_title] {
        assert_eq!(trusted(&song, found), FileClip::ThisSong);
    }
    assert_eq!(
        trusted(&raw(SoundReading::Unclear, true, None), &album),
        FileClip::Unclear
    );

    // A clip whose sound words are not R's speaks for nothing.
    let wrong_words = clip(ClipFound::AlbumPlace, false);
    for reading in [
        &other_whole,
        &version,
        &song,
        &raw(SoundReading::Unclear, true, None),
    ] {
        assert_eq!(trusted(reading, &wrong_words), FileClip::Unclear);
    }
}

#[test]
fn a_trusted_refusal_wins_over_every_guard() {
    // A file that fails every guard: far too short, the clean edit of an explicit song, a live title.
    let failing = FileFacts {
        advisory: Some(2),
        names: FileNames {
            title: Some("Help! (Live)".into()),
            ..Default::default()
        },
        ..file(30.0)
    };
    let explicit = HeardRecording {
        explicit: Some(explicit_status::EXPLICIT),
        ..song_r()
    };
    assert_eq!(
        keyless_judgement(&FileClip::OtherSongOrTake, &failing, &explicit, Some(139)),
        KeylessSays::NotTheSong { version: None }
    );
    assert_eq!(
        keyless_judgement(
            &FileClip::AnotherVersion {
                title: "Help! (Instrumental)".into()
            },
            &failing,
            &explicit,
            None
        ),
        KeylessSays::NotTheSong {
            version: Some("Help! (Instrumental)".into())
        }
    );
    // The same file with an agreeing ISRC and no clip is still judged by the ISRC, never refused.
    assert_eq!(
        keyless_judgement(&FileClip::OtherSongOrTake, &file(139.4), &song_r(), Some(139)),
        KeylessSays::NotTheSong { version: None }
    );
}

#[test]
fn a_clip_match_with_any_guard_failing_proves_nothing() {
    let r = song_r();
    let says = |facts: &FileFacts, expected: Option<u32>| {
        keyless_judgement(&FileClip::ThisSong, facts, &r, expected)
    };
    assert_eq!(says(&file(139.4), Some(139)), KeylessSays::Song);

    // Length: within the larger of 3 s and 2%; none known fails.
    assert_eq!(says(&file(142.0), Some(139)), KeylessSays::Song);
    assert_eq!(says(&file(142.5), Some(139)), KeylessSays::Neither);
    assert_eq!(says(&file(100.0), Some(139)), KeylessSays::Neither);
    assert_eq!(says(&file(139.4), None), KeylessSays::Neither);
    assert_eq!(says(&file(139.4), Some(0)), KeylessSays::Neither);

    // Advisory: the clean edit of an explicit song.
    let explicit = HeardRecording {
        explicit: Some(explicit_status::EXPLICIT),
        ..song_r()
    };
    let clean = FileFacts {
        advisory: Some(2),
        ..file(139.4)
    };
    assert_eq!(
        keyless_judgement(&FileClip::ThisSong, &clean, &explicit, Some(139)),
        KeylessSays::Neither
    );
    assert_eq!(
        keyless_judgement(&FileClip::ThisSong, &clean, &r, Some(139)),
        KeylessSays::Song
    );

    // Names: a version R's title lacks.
    let live = FileFacts {
        names: FileNames {
            title: Some("Help! (Live)".into()),
            ..Default::default()
        },
        ..file(139.4)
    };
    assert_eq!(says(&live, Some(139)), KeylessSays::Neither);

    // A label that names another song; one naming another recording of the same song is no bar.
    let another_song = isrc_file(
        139.4,
        MusicBrainzFact::Known(vec![mb_recording("w1", "Wonderwall", "Oasis", 139.0)]),
    );
    assert_eq!(says(&another_song, Some(139)), KeylessSays::Neither);
    let another_mix = isrc_file(
        139.4,
        MusicBrainzFact::Known(vec![mb_recording(
            "rec-9",
            "Help! (2023 Mix)",
            "The Beatles",
            139.0,
        )]),
    );
    assert_eq!(says(&another_mix, Some(139)), KeylessSays::Song);
    let own = isrc_file(
        139.4,
        MusicBrainzFact::Known(vec![mb_recording("rec-1", "Help!", "The Beatles", 139.0)]),
    );
    assert_eq!(says(&own, Some(139)), KeylessSays::Song);

    // A clip that is not a clear match accepts nothing, an agreeing ISRC or not.
    for clip in [FileClip::Unclear, FileClip::Unprinted, FileClip::Busy] {
        assert_eq!(
            keyless_judgement(&clip, &own, &r, Some(139)),
            KeylessSays::Neither,
            "{clip:?}"
        );
    }
}

#[test]
fn an_isrc_accepts_only_with_no_clip_rs_recording_title_and_length() {
    let r = song_r();
    let says = |facts: &FileFacts, clip: &FileClip| keyless_judgement(clip, facts, &r, Some(139));
    let proven = KeylessSays::Isrc {
        recording: "rec-1".into(),
        code: CODE.into(),
    };
    let listed = |id: &str, title: &str, seconds: f64| {
        MusicBrainzFact::Known(vec![mb_recording(id, title, "The Beatles", seconds)])
    };

    assert_eq!(
        says(
            &isrc_file(139.4, listed("rec-1", "Help!", 139.0)),
            &FileClip::NoClip
        ),
        proven
    );
    // A remaster's title is the same recording's title.
    assert_eq!(
        says(
            &isrc_file(139.4, listed("rec-1", "Help! (2009 Remaster)", 139.0)),
            &FileClip::NoClip
        ),
        proven
    );
    // One second off is the line, inclusive; 1.4 s off is not.
    assert_eq!(
        says(
            &isrc_file(140.0, listed("rec-1", "Help!", 139.0)),
            &FileClip::NoClip
        ),
        proven
    );
    assert_eq!(
        says(
            &isrc_file(140.4, listed("rec-1", "Help!", 139.0)),
            &FileClip::NoClip
        ),
        KeylessSays::Neither
    );
    // Another title, another version of the title, another recording than R's.
    for (id, title) in [
        ("rec-1", "Another Song"),
        ("rec-1", "Help! (Live)"),
        ("rec-9", "Help!"),
    ] {
        assert_eq!(
            says(&isrc_file(139.4, listed(id, title, 139.0)), &FileClip::NoClip),
            KeylessSays::Neither,
            "{id} {title}"
        );
    }
    // An R that names no recording agrees with none.
    let no_ids = HeardRecording {
        ids: Vec::new(),
        ..song_r()
    };
    assert_eq!(
        keyless_judgement(
            &FileClip::NoClip,
            &isrc_file(139.4, listed("rec-1", "Help!", 139.0)),
            &no_ids,
            Some(139)
        ),
        KeylessSays::Neither
    );
    // The advisory tag opposing R's, or a version in the file's names, stops it.
    let explicit = HeardRecording {
        explicit: Some(explicit_status::EXPLICIT),
        ..song_r()
    };
    let clean = FileFacts {
        advisory: Some(2),
        ..isrc_file(139.4, listed("rec-1", "Help!", 139.0))
    };
    assert_eq!(
        keyless_judgement(&FileClip::NoClip, &clean, &explicit, Some(139)),
        KeylessSays::Neither
    );
    // MusicBrainz busy, not knowing the code, giving up, and no code at all, prove nothing.
    for fact in [
        MusicBrainzFact::Busy,
        MusicBrainzFact::NotKnown,
        MusicBrainzFact::GaveUp,
    ] {
        assert_eq!(
            says(&isrc_file(139.4, fact), &FileClip::NoClip),
            KeylessSays::Neither
        );
    }
    assert_eq!(says(&file(139.4), &FileClip::NoClip), KeylessSays::Neither);
    // A clip beside it, or an unreadable file, never lets the ISRC accept.
    let agreeing = isrc_file(100.0, listed("rec-1", "Help!", 100.0));
    assert_eq!(says(&agreeing, &FileClip::ThisSong), KeylessSays::Neither);
    for clip in [FileClip::Unclear, FileClip::Unprinted, FileClip::Busy] {
        assert_eq!(
            says(&isrc_file(139.4, listed("rec-1", "Help!", 139.0)), &clip),
            KeylessSays::Neither,
            "{clip:?}"
        );
    }
}

#[test]
fn the_isrc_question_is_asked_before_it_is_read() {
    assert_eq!(file_isrc(&file(139.4)), None);
    let blank_first = FileFacts {
        labels: FileLabels {
            isrcs: vec!["  ".into(), format!(" {CODE} ")],
            recording_id: None,
        },
        ..file(139.4)
    };
    assert_eq!(file_isrc(&blank_first).as_deref(), Some(CODE));

    assert_eq!(isrc_wait(&file(139.4)), None);
    let unasked = FileFacts {
        labels: FileLabels {
            isrcs: vec![CODE.into()],
            recording_id: None,
        },
        ..file(139.4)
    };
    assert_eq!(
        isrc_wait(&unasked),
        Some(Judgement::Needs(Need::IsrcRecordings(CODE.into())))
    );
    assert_eq!(
        isrc_wait(&isrc_file(139.4, MusicBrainzFact::Busy)),
        Some(Judgement::Verdict(GateVerdict::Hold(WaitingFor::MusicBrainz)))
    );
    for fact in [
        MusicBrainzFact::Known(Vec::new()),
        MusicBrainzFact::NotKnown,
        MusicBrainzFact::GaveUp,
    ] {
        assert_eq!(isrc_wait(&isrc_file(139.4, fact)), None);
    }
    // The code is matched ignoring case.
    let lower = FileFacts {
        isrc_recordings: vec![(CODE.to_lowercase(), MusicBrainzFact::NotKnown)],
        ..unasked
    };
    assert_eq!(isrc_wait(&lower), None);
}

#[test]
fn a_gate_can_accept_by_its_clip_or_by_an_isrc_only() {
    let found = |matches: bool| {
        KeylessClip::Found(KeylessClipFacts {
            version_words_match: matches,
            ..clip_of(Vec::new(), ClipFound::AlbumPlace, Vec::new())
        })
    };
    // The clip route needs the clip's sound words to be R's, and nothing about recordings.
    assert!(can_accept(&gate_with(found(true), &[])));
    assert!(can_accept(&gate_with(found(true), &["rec-1"])));
    assert!(!can_accept(&gate_with(found(false), &["rec-1"])));
    // The ISRC route needs R to name recordings; a gate nobody looked for a clip of is held to it too.
    assert!(can_accept(&gate_with(KeylessClip::NoClip, &["rec-1"])));
    assert!(!can_accept(&gate_with(KeylessClip::NoClip, &[])));
    assert!(can_accept(&gate_with(KeylessClip::NotAsked, &["rec-1"])));
    assert!(!can_accept(&gate_with(KeylessClip::NotAsked, &[])));
    let no_r = HeartGate {
        r: None,
        ..gate_with(KeylessClip::NoClip, &["rec-1"])
    };
    assert!(!can_accept(&no_r));
    assert!(KeylessClip::NotAsked.is_not_asked());
    assert!(!KeylessClip::NoClip.is_not_asked());
    assert!(found(true).facts().is_some());
    assert!(KeylessClip::NoClip.facts().is_none());
}
