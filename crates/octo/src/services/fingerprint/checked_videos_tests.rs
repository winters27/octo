//! The notes of final clip checks: written, replaced, forgotten, and fresh only while what they
//! read still stands.

use std::sync::atomic::{AtomicBool, Ordering};

use chrono::TimeZone;

use super::*;

fn at(day: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
}

fn checked(video: &str, reading: ClipReading, answer: CheckedAnswer, when: DateTime<Utc>) -> CheckedVideo {
    CheckedVideo {
        video: video.into(),
        reading,
        answer,
        shim_channels: true,
        at: when,
    }
}

/// Notes on a settable clock, with AcoustID, the shim and the refusals each settable.
struct World {
    notes: CheckedVideos,
    now: Arc<Mutex<DateTime<Utc>>>,
    off: Arc<AtomicBool>,
    channels: Arc<AtomicBool>,
    refused: Arc<AtomicBool>,
}

fn world() -> World {
    let (off, channels, refused) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(true)),
    );
    let notes = CheckedVideos::new(CheckedFacts {
        acoust_id_off: {
            let off = off.clone();
            Arc::new(move || off.load(Ordering::SeqCst))
        },
        shim_channels: {
            let channels = channels.clone();
            Arc::new(move || channels.load(Ordering::SeqCst))
        },
        refused: {
            let refused = refused.clone();
            Arc::new(move |song: &str, video: &str| {
                song == "deezer-1" && video == "vid" && refused.load(Ordering::SeqCst)
            })
        },
    });
    let now = Arc::new(Mutex::new(at(10)));
    let clock = now.clone();
    notes.set_clock(Arc::new(move || *clock.lock()));
    World {
        notes,
        now,
        off,
        channels,
        refused,
    }
}

#[test]
fn a_note_is_kept_per_song_person_and_kind_of_record_and_replaced_by_a_later_one() {
    let w = world();
    let mine = NoteKey::new(" deezer-1 ", " Anna ", false);
    assert_eq!(mine, NoteKey::new("deezer-1", "anna", false));
    w.notes.note(
        mine.clone(),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(10)),
    );
    assert_eq!(
        w.notes.fresh(&NoteKey::new("deezer-1", "anna", true)),
        None,
        "Octo's own is apart"
    );
    assert_eq!(w.notes.fresh(&NoteKey::new("deezer-1", "bob", false)), None);
    assert_eq!(w.notes.fresh(&NoteKey::new("deezer-2", "anna", false)), None);
    w.notes.note(
        mine.clone(),
        checked("other", ClipReading::NoClip, CheckedAnswer::Answered, at(10)),
    );
    assert_eq!(
        w.notes.fresh(&mine).map(|note| note.video).as_deref(),
        Some("other")
    );
    assert_eq!(w.notes.count(), 1);
    w.notes.forget(&mine);
    assert_eq!(w.notes.fresh(&mine), None);
}

#[test]
fn a_note_is_fresh_for_seven_days_and_never_from_the_future() {
    let w = world();
    let key = NoteKey::new("deezer-1", "anna", false);
    w.notes.note(
        key.clone(),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(10)),
    );
    *w.now.lock() = at(16);
    assert!(w.notes.fresh(&key).is_some(), "six days on");
    *w.now.lock() = at(17);
    assert_eq!(w.notes.fresh(&key), None, "seven days on");
    assert_eq!(w.notes.count(), 0, "a note past its days goes");

    *w.now.lock() = at(10);
    w.notes.note(
        key.clone(),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(11)),
    );
    assert_eq!(w.notes.fresh(&key), None, "a note from the future");
}

#[test]
fn an_acoust_id_off_note_holds_only_while_it_is_off() {
    let w = world();
    let key = NoteKey::new("deezer-1", "anna", false);
    w.off.store(true, Ordering::SeqCst);
    w.notes.note(
        key.clone(),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Off, at(10)),
    );
    assert!(w.notes.fresh(&key).is_some());
    w.off.store(false, Ordering::SeqCst);
    assert_eq!(w.notes.fresh(&key), None);
}

#[test]
fn a_note_an_older_shim_left_holds_only_while_the_shim_still_names_no_links() {
    let w = world();
    let key = NoteKey::new("deezer-1", "anna", false);
    w.channels.store(false, Ordering::SeqCst);
    w.notes.note(
        key.clone(),
        CheckedVideo {
            shim_channels: false,
            ..checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(10))
        },
    );
    assert!(w.notes.fresh(&key).is_some());
    w.channels.store(true, Ordering::SeqCst);
    assert_eq!(w.notes.fresh(&key), None);
}

#[test]
fn another_take_holds_only_while_its_video_is_refused() {
    let w = world();
    let key = NoteKey::new("deezer-1", "anna", false);
    w.notes.note(
        key.clone(),
        checked(
            "vid",
            ClipReading::AnotherSongOrTake,
            CheckedAnswer::Answered,
            at(10),
        ),
    );
    assert!(w.notes.fresh(&key).is_some());
    w.refused.store(false, Ordering::SeqCst);
    assert_eq!(w.notes.fresh(&key), None);
}

#[test]
fn notes_past_their_days_go_at_any_write() {
    let w = world();
    w.notes.note(
        NoteKey::new("deezer-1", "anna", false),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(10)),
    );
    *w.now.lock() = at(18);
    w.notes.note(
        NoteKey::new("deezer-2", "anna", false),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(18)),
    );
    assert_eq!(w.notes.count(), 1, "the note past its days went at the write");
}

#[test]
fn the_notes_stay_bounded_oldest_first() {
    let w = world();
    for n in 0..MOST_NOTES {
        let when = at(10) - TimeDelta::seconds(i64::try_from(MOST_NOTES - n).unwrap());
        w.notes.note(
            NoteKey::new(&format!("song-{n}"), "anna", false),
            checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, when),
        );
    }
    assert_eq!(w.notes.count(), MOST_NOTES);
    let newest = NoteKey::new("newest", "anna", false);
    w.notes.note(
        newest.clone(),
        checked("vid", ClipReading::Unclear, CheckedAnswer::Answered, at(10)),
    );
    assert_eq!(w.notes.count(), MOST_NOTES);
    assert!(w.notes.fresh(&newest).is_some());
    assert_eq!(
        w.notes.fresh(&NoteKey::new("song-0", "anna", false)),
        None,
        "the oldest went"
    );
    assert!(w.notes.fresh(&NoteKey::new("song-1", "anna", false)).is_some());
}

#[test]
fn only_a_busy_answer_has_no_kind() {
    assert_eq!(CheckedAnswer::of(&AcoustIdOutcome::Busy), None);
    assert_eq!(CheckedAnswer::of(&AcoustIdOutcome::Off), Some(CheckedAnswer::Off));
    assert_eq!(
        CheckedAnswer::of(&AcoustIdOutcome::Unreadable { code: Some(3) }),
        Some(CheckedAnswer::Unreadable)
    );
}
