//! Tests for the heart gate's keyless rules: a file AcoustID could not read, judged by the catalog's
//! clip of the song and of its other versions, by its ISRC, and by the heard print without a reading.

use super::*;
use crate::fingerprint::keyless::{
    ClipFound, FileClip, KeylessClip, KeylessClipFacts, VersionClip, first_reading, trusted,
    version_words_match,
};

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

/// `print` with `share` of the bits of its kept items flipped: a clip made of it reads exactly that far
/// from `print`.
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

/// The song's catalog clip as the judge reads it: found by album place, its words R's. The judge
/// never reads the prints.
fn found_clip() -> KeylessClip {
    KeylessClip::Found(KeylessClipFacts {
        print: Vec::new(),
        found: ClipFound::AlbumPlace,
        title: "Help!".into(),
        version_words_match: true,
        versions: Vec::new(),
    })
}

fn keyless_gate(reading: HeardReading, clip: KeylessClip) -> HeartGate {
    HeartGate {
        keyless_clip: clip,
        ..gate(reading)
    }
}

fn keyless_never_played(clip: KeylessClip) -> HeartGate {
    HeartGate {
        keyless_clip: clip,
        ..never_played()
    }
}

/// A file AcoustID could not read, as long as the song.
fn keyless_file() -> FileFacts {
    FileFacts {
        keyless: true,
        seconds: Some(SONG_SECONDS),
        ..facts(AcoustIdOutcome::Off)
    }
}

fn near(distance: f64) -> FileFacts {
    FileFacts {
        heard_distance: Some(distance),
        ..keyless_file()
    }
}

fn labeled(code: &str) -> FileFacts {
    FileFacts {
        labels: FileLabels {
            isrcs: vec![code.into()],
            recording_id: None,
        },
        ..keyless_file()
    }
}

/// What the runner answers each fact the gate asks for.
#[derive(Default, Clone)]
struct KeylessAnswers {
    clip: Option<FileClip>,
    heard_version: Option<Option<String>>,
    isrc: Option<MusicBrainzFact<Vec<AnswerRecording>>>,
    master: Option<HeardMaster>,
}

/// Judges a file to its verdict as Octo's runner does, answering each fact the gate asks for from
/// `answers` (a test fails when a fact is asked that it gives none for). Returns the verdict and what
/// was asked, in order.
fn settle_keyless(
    gate: &HeartGate,
    mut facts: FileFacts,
    answers: &KeylessAnswers,
) -> (GateVerdict, Vec<Need>) {
    let mut asked = Vec::new();
    for _ in 0..8 {
        match gate.judge(&facts, MATCH_SCORE) {
            Judgement::Verdict(verdict) => return (verdict, asked),
            Judgement::Needs(need) => {
                asked.push(need.clone());
                match need {
                    Need::HeardMaster => {
                        facts.heard_master = Some(answers.master.expect("the heard master was asked for"));
                    }
                    Need::CurrentRecording(id) => {
                        facts
                            .current_recordings
                            .push((id.clone(), MusicBrainzFact::Known(id)));
                    }
                    Need::IsrcRecordings(code) => {
                        let fact = answers.isrc.clone().expect("the ISRC was asked of MusicBrainz");
                        facts.isrc_recordings.push((code, fact));
                    }
                    Need::CatalogClip => {
                        facts.clip = Some(answers.clip.clone().expect("the catalog's clip was asked for"));
                        facts.heard_version = answers.heard_version.clone();
                    }
                }
            }
        }
    }
    panic!("the gate kept asking: {asked:?}");
}

/// The recording MusicBrainz files under Help!'s code: R's own, as long as the song.
fn help_listed() -> MusicBrainzFact<Vec<AnswerRecording>> {
    MusicBrainzFact::Known(vec![AnswerRecording {
        duration_seconds: Some(139.0),
        ..help(HELP_2009, &[ISRC_2009], 0)
    }])
}

fn catalog_song() -> GateVerdict {
    GateVerdict::Accept {
        by: Acceptance::CatalogClip,
        tags: TagClaim::SongOnly,
    }
}

fn hold_off() -> GateVerdict {
    GateVerdict::Hold(WaitingFor::AcoustIdOff)
}

// ---- Heard, no reading -------------------------------------------------------------------------

/// With AcoustID unable to read the file, a file near the heard print is the same take on the keyless
/// line (0.12), not the keyed one (0.25), and every other guard stays.
#[test]
fn keyless_a_file_near_the_heard_print_is_the_same_take_without_a_reading() {
    let gate = keyless_gate(HeardReading::Clip(ClipReading::ThisSong), found_clip());
    let answers = KeylessAnswers {
        clip: Some(FileClip::ThisSong),
        heard_version: Some(None),
        master: Some(HeardMaster::Differs),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&gate, near(0.06), &answers);
    assert_eq!(verdict, same_take());
    assert_eq!(asked, [Need::HeardMaster, Need::CatalogClip]);

    // 0.2 is under the match line and over the keyless same-take line: the heard copy stays, and the
    // clip is never asked for.
    let (verdict, asked) = settle_keyless(&gate, near(0.2), &answers);
    assert_eq!(verdict, KEEP);
    assert_eq!(asked, [Need::HeardMaster]);
    // With a key, AcoustID's same-recording answer keeps the old line.
    let keyed = FileFacts {
        heard_distance: Some(0.2),
        ..another_master()
    };
    assert_eq!(
        verdict_of(&r_stays(), keyed, Some(HeardMaster::Differs)),
        same_take()
    );
    // Over the match line the file is refused as before.
    assert_eq!(
        settle_keyless(&gate, near(0.3), &answers).0,
        GateVerdict::Refuse(Refusal::DiffersFromHeard)
    );

    // A file whose names say another version, one longer than the song, or one with no distance, is
    // not the same take.
    let live = FileFacts {
        names: FileNames {
            title: Some("Help! (Live)".into()),
            ..Default::default()
        },
        ..near(0.06)
    };
    assert_eq!(settle_keyless(&gate, live, &answers).0, KEEP);
    let long = FileFacts {
        seconds: Some(SONG_SECONDS + 30.0),
        ..near(0.06)
    };
    assert_eq!(settle_keyless(&gate, long, &answers).0, KEEP);
    assert_eq!(settle_keyless(&gate, keyless_file(), &answers).0, KEEP);

    // A file that is not keyless (AcoustID could not print it on an install whose AcoustID works) is
    // judged exactly as before: with no reading it is never the same take.
    let not_keyless = FileFacts {
        keyless: false,
        ..near(0.06)
    };
    let (verdict, asked) = settle_keyless(&gate, not_keyless, &answers);
    assert_eq!(verdict, KEEP);
    assert_eq!(asked, [Need::HeardMaster]);
}

/// A heard song with no catalog clip is kept only when the file's ISRC names R's recording; the heard
/// audio and the heard master need it too.
#[test]
fn keyless_a_heard_song_with_no_clip_needs_its_isrc() {
    let gate = keyless_gate(HeardReading::Clip(ClipReading::NoClip), KeylessClip::NoClip);
    let agreeing = KeylessAnswers {
        isrc: Some(help_listed()),
        master: Some(HeardMaster::Differs),
        ..Default::default()
    };
    let file = FileFacts {
        heard_distance: Some(0.06),
        ..labeled(ISRC_2009)
    };
    let (verdict, asked) = settle_keyless(&gate, file, &agreeing);
    assert_eq!(verdict, same_take());
    assert_eq!(asked, [Need::IsrcRecordings(ISRC_2009.into()), Need::HeardMaster]);

    // The very audio that played is kept only with the ISRC too.
    let identical = FileFacts {
        identical: true,
        ..labeled(ISRC_2009)
    };
    assert_eq!(
        settle_keyless(&gate, identical.clone(), &agreeing).0,
        as_heard(Acceptance::HeardAudio)
    );
    // The heard master likewise.
    let master = KeylessAnswers {
        master: Some(HeardMaster::Same),
        ..agreeing.clone()
    };
    assert_eq!(
        settle_keyless(&gate, labeled(ISRC_2009), &master).0,
        as_heard(Acceptance::HeardMaster)
    );

    // No ISRC label: nothing proves it, and nothing is asked.
    let (verdict, asked) = settle_keyless(&gate, near(0.06), &agreeing);
    assert_eq!(verdict, hold_off());
    assert!(asked.is_empty());
    // An ISRC MusicBrainz files under another recording.
    let another = KeylessAnswers {
        isrc: Some(MusicBrainzFact::Known(vec![AnswerRecording {
            duration_seconds: Some(139.0),
            ..help("another-recording", &[ISRC_2009], 0)
        }])),
        ..agreeing.clone()
    };
    assert_eq!(settle_keyless(&gate, identical, &another).0, hold_off());
    // MusicBrainz busy holds for MusicBrainz.
    let busy = KeylessAnswers {
        isrc: Some(MusicBrainzFact::Busy),
        ..agreeing
    };
    assert_eq!(
        settle_keyless(&gate, labeled(ISRC_2009), &busy).0,
        GateVerdict::Hold(WaitingFor::MusicBrainz)
    );
}

/// A heard clip that read unclear needs the file's own clip to read as the song (or as the version that
/// played) before the heard audio, the heard master or the same take may keep it.
#[test]
fn keyless_an_unclear_heard_clip_needs_the_files_own_clip_to_read_this_song() {
    let gate = keyless_gate(HeardReading::Clip(ClipReading::Unclear), found_clip());
    let with = |clip: FileClip| KeylessAnswers {
        clip: Some(clip),
        heard_version: Some(None),
        master: Some(HeardMaster::Differs),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&gate, near(0.06), &with(FileClip::ThisSong));
    assert_eq!(verdict, same_take());
    assert_eq!(asked, [Need::CatalogClip, Need::HeardMaster]);

    // Any other reading of the file holds, and the clip is the only thing asked.
    for clip in [
        FileClip::Unclear,
        FileClip::OtherSongOrTake,
        FileClip::Unprinted,
        FileClip::NoClip,
    ] {
        let (verdict, asked) = settle_keyless(&gate, near(0.06), &with(clip.clone()));
        assert_eq!(verdict, hold_off(), "{clip:?}");
        assert_eq!(asked, [Need::CatalogClip], "{clip:?}");
    }
    assert_eq!(
        settle_keyless(&gate, near(0.06), &with(FileClip::Busy)).0,
        GateVerdict::Hold(WaitingFor::Deezer)
    );

    // The very audio and the heard master are held to the same clip.
    let identical = FileFacts {
        identical: true,
        ..keyless_file()
    };
    assert_eq!(
        settle_keyless(&gate, identical.clone(), &with(FileClip::ThisSong)).0,
        as_heard(Acceptance::HeardAudio)
    );
    assert_eq!(
        settle_keyless(&gate, identical, &with(FileClip::Unclear)).0,
        hold_off()
    );
    let master = |clip: FileClip| KeylessAnswers {
        master: Some(HeardMaster::Same),
        ..with(clip)
    };
    assert_eq!(
        settle_keyless(&gate, keyless_file(), &master(FileClip::ThisSong)).0,
        as_heard(Acceptance::HeardMaster)
    );
    assert_eq!(
        settle_keyless(&gate, keyless_file(), &master(FileClip::Unclear)).0,
        hold_off()
    );

    // A heard clip that read another song or take holds whatever the file is, and asks nothing.
    let other = keyless_gate(HeardReading::Clip(ClipReading::AnotherSongOrTake), found_clip());
    let (verdict, asked) = settle_keyless(&other, near(0.06), &with(FileClip::ThisSong));
    assert_eq!(verdict, hold_off());
    assert!(asked.is_empty());
}

// ---- Nothing heard -----------------------------------------------------------------------------

/// A heart nobody played is judged by the catalog's clip: the song accepts with no recording tags, a
/// trusted refusal refuses, and anything else leaves it "not yet proven".
#[test]
fn keyless_a_heart_nobody_played_is_proven_by_the_catalog_clip() {
    let gate = keyless_never_played(found_clip());
    let answers = |clip: FileClip| KeylessAnswers {
        clip: Some(clip),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&gate, keyless_file(), &answers(FileClip::ThisSong));
    assert_eq!(verdict, catalog_song());
    assert_eq!(asked, [Need::CatalogClip]);

    let (verdict, asked) = settle_keyless(&gate, keyless_file(), &answers(FileClip::OtherSongOrTake));
    assert_eq!(verdict, GateVerdict::Refuse(Refusal::NotTheSong));
    assert_eq!(asked, [Need::CatalogClip]);

    for clip in [FileClip::Unclear, FileClip::Unprinted] {
        assert_eq!(
            settle_keyless(&gate, keyless_file(), &answers(clip.clone())).0,
            NOT_YET,
            "{clip:?}"
        );
    }
    assert_eq!(
        settle_keyless(&gate, keyless_file(), &answers(FileClip::Busy)).0,
        GateVerdict::Hold(WaitingFor::Deezer)
    );
    // The guards still apply: a file far longer than the song is not proven by its clip.
    let long = FileFacts {
        seconds: Some(SONG_SECONDS + 30.0),
        ..keyless_file()
    };
    assert_eq!(
        settle_keyless(&gate, long, &answers(FileClip::ThisSong)).0,
        NOT_YET
    );
    let live = FileFacts {
        names: FileNames {
            title: Some("Help! (Live)".into()),
            ..Default::default()
        },
        ..keyless_file()
    };
    assert_eq!(
        settle_keyless(&gate, live, &answers(FileClip::ThisSong)).0,
        NOT_YET
    );
    // An album heart's track and a play are judged the same way.
    for origin in [AcquisitionOrigin::AlbumHeart, AcquisitionOrigin::Play] {
        let personal = HeartGate {
            origin,
            ..gate.clone()
        };
        assert_eq!(
            settle_keyless(&personal, keyless_file(), &answers(FileClip::ThisSong)).0,
            catalog_song(),
            "{origin:?}"
        );
    }
    // An import's gate is not: the shipped path judges its files.
    let import = HeartGate {
        origin: AcquisitionOrigin::Import,
        ..gate.clone()
    };
    let (verdict, asked) = settle_keyless(&import, keyless_file(), &answers(FileClip::ThisSong));
    assert_eq!(verdict, NOT_YET);
    assert!(asked.is_empty());
}

/// With no clip of the song, a heart nobody played is proven only by its ISRC, and the clip is never
/// asked for.
#[test]
fn keyless_a_heart_nobody_played_with_no_clip_is_proven_by_its_isrc() {
    let gate = keyless_never_played(KeylessClip::NoClip);
    let answers = KeylessAnswers {
        isrc: Some(help_listed()),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&gate, labeled(ISRC_2009), &answers);
    assert_eq!(
        verdict,
        GateVerdict::Accept {
            by: Acceptance::Isrc,
            tags: TagClaim::Recording {
                id: HELP_2009.into(),
                isrcs: vec![ISRC_2009.into()],
            },
        }
    );
    assert_eq!(asked, [Need::IsrcRecordings(ISRC_2009.into())]);

    // No label: nothing to ask, and nothing proves it.
    let (verdict, asked) = settle_keyless(&gate, keyless_file(), &answers);
    assert_eq!(verdict, NOT_YET);
    assert!(asked.is_empty());
    // MusicBrainz files the code under another recording, or is busy.
    let another = KeylessAnswers {
        isrc: Some(MusicBrainzFact::Known(vec![AnswerRecording {
            duration_seconds: Some(139.0),
            ..help("another-recording", &[ISRC_2009], 0)
        }])),
        ..Default::default()
    };
    assert_eq!(settle_keyless(&gate, labeled(ISRC_2009), &another).0, NOT_YET);
    let busy = KeylessAnswers {
        isrc: Some(MusicBrainzFact::Busy),
        ..Default::default()
    };
    assert_eq!(
        settle_keyless(&gate, labeled(ISRC_2009), &busy).0,
        GateVerdict::Hold(WaitingFor::MusicBrainz)
    );
    // A length 1.4 s off the recording's is not the recording.
    let off = FileFacts {
        seconds: Some(140.4),
        ..labeled(ISRC_2009)
    };
    assert_eq!(settle_keyless(&gate, off, &answers).0, NOT_YET);
}

/// A file AcoustID answered, or an install whose AcoustID works, never asks for the catalog's clip.
#[test]
fn a_gate_with_an_acoustid_answer_never_asks_for_the_catalog_clip() {
    let gates = || {
        [
            never_played(),
            keyless_never_played(found_clip()),
            keyless_gate(HeardReading::Clip(ClipReading::ThisSong), found_clip()),
            keyless_gate(HeardReading::Clip(ClipReading::Unclear), found_clip()),
            keyless_gate(HeardReading::Clip(ClipReading::NoClip), KeylessClip::NoClip),
            r_stays(),
        ]
    };
    let outcomes = || {
        [
            AcoustIdOutcome::Off,
            answered(clear()),
            answered(clustered()),
            AcoustIdOutcome::Busy,
            AcoustIdOutcome::Unreadable { code: Some(3) },
        ]
    };
    for gate in gates() {
        for outcome in outcomes() {
            // `settle` panics when the gate asks for the catalog's clip.
            let file = FileFacts {
                seconds: Some(SONG_SECONDS),
                ..facts(outcome)
            };
            settle(&gate, file, Some(HeardMaster::Differs));
        }
    }
    // The heart nobody played still waits for a play when AcoustID is off and nothing reads the file.
    let off = FileFacts {
        seconds: Some(SONG_SECONDS),
        ..facts(AcoustIdOutcome::Off)
    };
    assert_eq!(verdict_of(&never_played(), off, None), NOT_YET);
}

// ---- Versions ----------------------------------------------------------------------------------

/// A version of the song whose clip reads nearer than the song's own refuses the file; a plain file
/// that no version reads nearer is the song.
#[test]
fn keyless_a_version_clip_nearer_than_the_song_clip_refuses_the_file() {
    let song = varied(31, 100);
    let file_print = file_of(&song);
    let instrumental = VersionClip {
        title: "Help! (Instrumental)".into(),
        words: vec!["instrumental".into()],
        seconds: 139,
        print: flipped(&song, 0.02),
    };
    let read = |base: Vec<u32>, version: VersionClip| {
        let clip = KeylessClipFacts {
            print: base,
            found: ClipFound::AlbumPlace,
            title: "Help!".into(),
            version_words_match: true,
            versions: vec![version],
        };
        let file_clip = trusted(&first_reading(&clip, &file_print, true), &clip);
        (clip, file_clip)
    };

    // An instrumental file: the song's clip reads 0.218 from it, the instrumental's 0.02.
    let (clip, file_clip) = read(flipped(&song, 0.218), instrumental.clone());
    assert_eq!(
        file_clip,
        FileClip::AnotherVersion {
            title: "Help! (Instrumental)".into()
        }
    );
    let gate = keyless_never_played(KeylessClip::Found(clip));
    let answers = KeylessAnswers {
        clip: Some(file_clip.clone()),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&gate, keyless_file(), &answers);
    assert_eq!(verdict, GateVerdict::Refuse(Refusal::NotTheSong));
    assert_eq!(asked, [Need::CatalogClip]);
    assert_eq!(file_clip.version_title(), Some("Help! (Instrumental)"));

    // A plain file: the song's clip reads 0.03 from it, the instrumental's 0.2.
    let (clip, file_clip) = read(
        flipped(&song, 0.03),
        VersionClip {
            print: flipped(&song, 0.2),
            ..instrumental
        },
    );
    assert_eq!(file_clip, FileClip::ThisSong);
    let gate = keyless_never_played(KeylessClip::Found(clip));
    let answers = KeylessAnswers {
        clip: Some(file_clip),
        ..Default::default()
    };
    assert_eq!(settle_keyless(&gate, keyless_file(), &answers).0, catalog_song());
}

/// The same take of what played must also be the same version: a file whose clip names another version
/// than the heard print is refused, one that reads as the song is accepted.
#[test]
fn keyless_same_take_refuses_a_file_whose_clip_names_another_version() {
    let gate = keyless_gate(HeardReading::Clip(ClipReading::ThisSong), found_clip());
    let with = |clip: FileClip| KeylessAnswers {
        clip: Some(clip),
        heard_version: Some(None),
        master: Some(HeardMaster::Differs),
        ..Default::default()
    };
    let instrumental = FileClip::AnotherVersion {
        title: "Help! (Instrumental)".into(),
    };
    let (verdict, asked) = settle_keyless(&gate, near(0.06), &with(instrumental));
    assert_eq!(verdict, GateVerdict::Refuse(Refusal::NotTheSong));
    assert_eq!(asked, [Need::HeardMaster, Need::CatalogClip]);
    assert_eq!(
        settle_keyless(&gate, near(0.06), &with(FileClip::OtherSongOrTake)).0,
        GateVerdict::Refuse(Refusal::NotTheSong)
    );
    assert_eq!(
        settle_keyless(&gate, near(0.06), &with(FileClip::ThisSong)).0,
        same_take()
    );
}

/// R "Help! (Instrumental)": the plain song, which its sibling clip reads nearer, is refused; the
/// instrumental, which the plain clip reads farther from, is the song.
#[test]
fn keyless_a_versioned_r_refuses_the_plain_song_and_takes_its_own_version() {
    let song = varied(51, 100);
    let file_print = file_of(&song);
    let r = HeardRecording {
        title: "Help! (Instrumental)".into(),
        ..help_r()
    };
    let plain = |print: Vec<u32>| VersionClip {
        title: "Help!".into(),
        words: Vec::new(),
        seconds: 139,
        print,
    };
    let read = |base: Vec<u32>, sibling: Vec<u32>| {
        let clip = KeylessClipFacts {
            print: base,
            found: ClipFound::AlbumPlace,
            title: "Help! (Instrumental)".into(),
            version_words_match: version_words_match("Help! (Instrumental)", &r.title),
            versions: vec![plain(sibling)],
        };
        assert!(clip.version_words_match);
        let file_clip = trusted(&first_reading(&clip, &file_print, true), &clip);
        let gate = HeartGate {
            r: Some(r.clone()),
            keyless_clip: KeylessClip::Found(clip),
            ..never_played()
        };
        let answers = KeylessAnswers {
            clip: Some(file_clip.clone()),
            ..Default::default()
        };
        (file_clip, settle_keyless(&gate, keyless_file(), &answers).0)
    };

    // The plain song as the file: R's clip (the instrumental) reads 0.2 from it, the plain sibling 0.03.
    let (file_clip, verdict) = read(flipped(&song, 0.2), flipped(&song, 0.03));
    assert_eq!(
        file_clip,
        FileClip::AnotherVersion {
            title: "Help!".into()
        }
    );
    assert_eq!(verdict, GateVerdict::Refuse(Refusal::NotTheSong));

    // The instrumental as the file: R's clip reads 0.03 from it, the plain sibling 0.2.
    let (file_clip, verdict) = read(flipped(&song, 0.03), flipped(&song, 0.2));
    assert_eq!(file_clip, FileClip::ThisSong);
    assert_eq!(verdict, catalog_song());
}

/// What played and the file must be the same version: the heard instrumental's own file is kept, a plain
/// file beside a heard version is not, and A2 asks nothing of the clip.
#[test]
fn keyless_heard_versions_must_agree() {
    let title = "Help! (Instrumental)";
    let instrumental = FileClip::AnotherVersion { title: title.into() };

    // Heard the instrumental (its clip read unclear against the song's): the file that is that very
    // version is kept by A2 and as the same take.
    let heard_instrumental = keyless_gate(HeardReading::Clip(ClipReading::Unclear), found_clip());
    let answers = |master: HeardMaster| KeylessAnswers {
        clip: Some(instrumental.clone()),
        heard_version: Some(Some(title.into())),
        master: Some(master),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&heard_instrumental, keyless_file(), &answers(HeardMaster::Same));
    assert_eq!(verdict, as_heard(Acceptance::HeardMaster));
    assert_eq!(asked, [Need::CatalogClip, Need::HeardMaster]);
    let (verdict, asked) = settle_keyless(&heard_instrumental, near(0.06), &answers(HeardMaster::Differs));
    assert_eq!(verdict, same_take());
    assert_eq!(asked, [Need::CatalogClip, Need::HeardMaster]);
    // Another version than the one that played is not kept.
    let another = KeylessAnswers {
        heard_version: Some(Some("Help! (Live)".into())),
        ..answers(HeardMaster::Differs)
    };
    assert_eq!(
        settle_keyless(&heard_instrumental, near(0.06), &another).0,
        hold_off()
    );

    // Heard the song: a file whose clip names a version is refused as the same take, and A2 is not
    // asked about the clip at all.
    let heard_song = keyless_gate(HeardReading::Clip(ClipReading::ThisSong), found_clip());
    let song_answers = |master: HeardMaster| KeylessAnswers {
        heard_version: Some(None),
        master: Some(master),
        ..answers(master)
    };
    let (verdict, asked) = settle_keyless(&heard_song, near(0.06), &song_answers(HeardMaster::Differs));
    assert_eq!(verdict, GateVerdict::Refuse(Refusal::NotTheSong));
    assert_eq!(asked, [Need::HeardMaster, Need::CatalogClip]);
    let (verdict, asked) = settle_keyless(&heard_song, keyless_file(), &song_answers(HeardMaster::Same));
    assert_eq!(verdict, as_heard(Acceptance::HeardMaster));
    assert_eq!(asked, [Need::HeardMaster]);

    // Heard a version, the file reads as the plain song: the heard copy stays.
    let plain_file = KeylessAnswers {
        clip: Some(FileClip::ThisSong),
        heard_version: Some(Some("Help! (Live)".into())),
        master: Some(HeardMaster::Differs),
        ..Default::default()
    };
    let (verdict, asked) = settle_keyless(&heard_song, near(0.06), &plain_file);
    assert_eq!(verdict, KEEP);
    assert_eq!(asked, [Need::HeardMaster, Need::CatalogClip]);
}
