//! A replay of the very video a song heart's last check read for good is not checked again, while
//! the note of that check holds; and a row's line says a replay will not change it only while that
//! holds for everyone in its holds.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::TimeDelta;
use octo_core::common::Clock;
use octo_core::fingerprint::heart_gate::{ClipReading, ExpectedSeconds, HeardReading};

use super::*;
use crate::services::common::soulseek_hold_store::{HeldAlbumTrack, HoldRoute};
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr, until};
use crate::services::fingerprint::checked_videos::{CheckedAnswer, CheckedFacts, CheckedVideo};
use crate::services::fingerprint::download_verification_service::{
    ANOTHER_SONG_OR_TAKE, ANOTHER_SONG_OR_TAKE_FINAL, COULD_NOT_TELL, COULD_NOT_TELL_FINAL, NEVER_PLAYED,
    NEVER_PLAYED_OCTO_FINAL,
};

const VIDEO: &str = "AAAAAAAAAA1";
const OTHER: &str = "BBBBBBBBBB2";

/// Gates that hold every holder again on the clip check, noting whom they built for.
#[derive(Default)]
struct Rebuilt {
    built: Mutex<Vec<String>>,
}

#[async_trait]
impl HeartGates for Rebuilt {
    async fn build(&self, _: &str, _: &str, holder: &Holder, origin: AcquisitionOrigin) -> GateStart {
        self.built.lock().push(holder.user.clone());
        GateStart::Hold {
            gate: HeartGate {
                user: holder.user.clone(),
                origin,
                r: None,
                heard: holder.heard.clone(),
                heard_seconds: None,
                expected_seconds: ExpectedSeconds::NotComputed,
                legacy_heard_seconds: None,
                reading: HeardReading::NotHeard,
            },
            waiting_for: WaitingFor::AcoustIdOff,
            line: COULD_NOT_TELL.into(),
            question: None,
        }
    }
}

/// A coordinator over holds, a downloads list and the notes, with AcoustID, the shim's links and
/// the refusals each settable.
struct World {
    coordinator: Arc<HeartAcquisitionCoordinator>,
    holds: Arc<SoulseekHoldStore>,
    tracker: Arc<AcquisitionTracker>,
    gates: Arc<Rebuilt>,
    checked: Arc<CheckedVideos>,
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
    let checked = Arc::new(CheckedVideos::new(CheckedFacts {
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
            Arc::new(move |_: &str, _: &str| refused.load(Ordering::SeqCst))
        },
    }));
    let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let tracker = Arc::new(AcquisitionTracker::new(None, Clock::system()));
    let gates = Arc::new(Rebuilt::default());
    let coordinator = HeartAcquisitionCoordinator::new(
        Arc::new(SettingsStore::for_tests(Default::default())),
        Arc::new(TrackAcquisitionQueue::new()),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(holds.clone()),
            gates: Some(gates.clone()),
            checked: Some(checked.clone()),
            acoust_id_on: Some({
                let off = off.clone();
                Arc::new(move || !off.load(Ordering::SeqCst))
            }),
            ..Default::default()
        },
    );
    World {
        coordinator,
        holds,
        tracker,
        gates,
        checked,
        off,
        channels,
        refused,
    }
}

/// A play of `video`, `minutes` from now.
fn played(video: &str, minutes: i64) -> HeardRecord {
    HeardRecord {
        heard_at: Utc::now() + TimeDelta::minutes(minutes),
        source: HeardSource::Video {
            id: video.into(),
            size: Some(10),
            content_type: "audio/mp4".into(),
            itag: None,
        },
        sample_id: None,
        seconds: None,
        server_made: false,
    }
}

/// The song "help" held as a song heart's own hold the clip check could not tell, each person in
/// it having played the video named beside them a while ago.
fn song_hold(users: &[(&str, &str)], waiting: WaitingFor, line: &str) -> HeldAcquisition {
    HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: "help".into(),
        requested_by: users.first().map(|(user, _)| user.to_string()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(waiting),
        holders: users
            .iter()
            .map(|(user, video)| Holder {
                user: user.to_string(),
                heard: (!video.is_empty()).then(|| played(video, -30)),
                ..Default::default()
            })
            .collect(),
        line: Some(line.into()),
        ..Default::default()
    }
}

fn could_not_tell(users: &[(&str, &str)]) -> HeldAcquisition {
    song_hold(users, WaitingFor::AcoustIdOff, COULD_NOT_TELL)
}

/// `user`'s final check of `video` (of their own play, or Octo's imitation when `made`).
fn note(w: &World, user: &str, made: bool, video: &str, reading: ClipReading, answer: CheckedAnswer) {
    w.checked.note(
        NoteKey::new("help", user, made),
        CheckedVideo {
            video: video.into(),
            reading,
            answer,
            shim_channels: true,
            at: w.checked.now(),
        },
    );
}

fn final_unclear(w: &World, user: &str, video: &str) {
    note(
        w,
        user,
        false,
        video,
        ClipReading::Unclear,
        CheckedAnswer::Answered,
    );
}

/// Whether the hold `key` was claimed for a run: a run's claim is made at once, before any of it
/// runs.
fn runs(w: &World, key: &str) -> bool {
    w.coordinator.resuming.lock().contains(key)
}

async fn runs_out(w: &World) {
    until(|| w.coordinator.resuming.lock().is_empty()).await;
}

// ---- The replay -------------------------------------------------------------------------------

/// The same video again within the note's days: the record is swapped in and nothing runs. Another
/// video runs as ever.
#[tokio::test]
async fn a_replay_of_the_video_a_final_check_read_is_not_checked_again() {
    let w = world();
    let key = w.holds.hold(could_not_tell(&[("brandon", VIDEO)])).key();
    final_unclear(&w, "brandon", VIDEO);
    let replay = played(VIDEO, 0);
    w.coordinator.heard_again("help", "Brandon", &replay);
    assert!(!runs(&w, &key), "no run is claimed");
    let kept = w.holds.get(&key).expect("still held");
    assert_eq!(
        kept.holders[0].heard.as_ref().map(|heard| heard.heard_at),
        Some(replay.heard_at),
        "the play is the hold's now"
    );
    tokio::task::yield_now().await;
    assert!(w.gates.built.lock().is_empty());

    w.coordinator.heard_again("help", "brandon", &played(OTHER, 1));
    assert!(runs(&w, &key), "another video runs");
    runs_out(&w).await;
    assert_eq!(*w.gates.built.lock(), ["brandon"]);
}

/// Every reason the note does not hold runs the replay as ever: a keep asked, only Octo's own
/// imitation noted, a note past its days or from the future, one read with AcoustID off now that it
/// is on, one an older shim left now that the shim names links, and another take whose refusal
/// lapsed.
#[tokio::test]
async fn a_replay_runs_whenever_the_note_does_not_hold() {
    type Case = (&'static str, fn(&World, &str));
    let cases: [Case; 7] = [
        ("a keep was asked", |w, key| {
            final_unclear(w, "brandon", VIDEO);
            w.holds
                .update(key, |record| record.keep_requested.push("brandon".into()))
                .expect("held");
        }),
        ("only Octo's imitation is noted", |w, _| {
            note(
                w,
                "brandon",
                true,
                VIDEO,
                ClipReading::Unclear,
                CheckedAnswer::Answered,
            );
        }),
        ("the note is eight days old", |w, _| {
            final_unclear(w, "brandon", VIDEO);
            let later = w.checked.now() + TimeDelta::days(8);
            w.checked.set_clock(Arc::new(move || later));
        }),
        ("the note is from the future", |w, _| {
            w.checked.note(
                NoteKey::new("help", "brandon", false),
                CheckedVideo {
                    video: VIDEO.into(),
                    reading: ClipReading::Unclear,
                    answer: CheckedAnswer::Answered,
                    shim_channels: true,
                    at: w.checked.now() + TimeDelta::hours(1),
                },
            );
        }),
        ("AcoustID was off for the note", |w, _| {
            note(
                w,
                "brandon",
                false,
                VIDEO,
                ClipReading::Unclear,
                CheckedAnswer::Off,
            );
        }),
        ("the shim names links now", |w, _| {
            w.checked.note(
                NoteKey::new("help", "brandon", false),
                CheckedVideo {
                    video: VIDEO.into(),
                    reading: ClipReading::Unclear,
                    answer: CheckedAnswer::Answered,
                    shim_channels: false,
                    at: w.checked.now(),
                },
            );
        }),
        ("another take no longer refused", |w, _| {
            note(
                w,
                "brandon",
                false,
                VIDEO,
                ClipReading::AnotherSongOrTake,
                CheckedAnswer::Answered,
            );
            w.refused.store(false, Ordering::SeqCst);
        }),
    ];
    for (why, set_up) in cases {
        let w = world();
        let key = w.holds.hold(could_not_tell(&[("brandon", VIDEO)])).key();
        set_up(&w, &key);
        w.coordinator.heard_again("help", "brandon", &played(VIDEO, 0));
        assert!(runs(&w, &key), "{why}: it runs");
        runs_out(&w).await;
    }
    // AcoustID off itself: a play never runs the hold, note or not, as before.
    let w = world();
    w.off.store(true, Ordering::SeqCst);
    let key = w.holds.hold(could_not_tell(&[("brandon", VIDEO)])).key();
    w.coordinator.heard_again("help", "brandon", &played(VIDEO, 0));
    assert!(!runs(&w, &key));
    assert!(w.channels.load(Ordering::SeqCst));
}

/// The skip is the replaying person's own: of two holders, a replay by the one whose check was
/// final is not checked again, and the other's replay runs.
#[tokio::test]
async fn one_holders_note_skips_only_their_own_replay() {
    let w = world();
    let key = w
        .holds
        .hold(could_not_tell(&[("anna", VIDEO), ("bob", OTHER)]))
        .key();
    final_unclear(&w, "anna", VIDEO);
    w.coordinator.heard_again("help", "anna", &played(VIDEO, 0));
    assert!(!runs(&w, &key));
    w.coordinator.heard_again("help", "bob", &played(OTHER, 0));
    assert!(runs(&w, &key), "bob has no note");
    runs_out(&w).await;
}

/// A real play always wins over Octo's own imitation of one: a holder still carrying Octo's record
/// runs on their play, whatever their old note says.
#[tokio::test]
async fn a_real_play_in_place_of_octos_record_always_runs() {
    let w = world();
    let mut hold = could_not_tell(&[("brandon", VIDEO)]);
    hold.holders[0].heard.as_mut().expect("a record").server_made = true;
    let key = w.holds.hold(hold).key();
    final_unclear(&w, "brandon", VIDEO);
    w.coordinator.heard_again("help", "brandon", &played(VIDEO, 0));
    assert!(runs(&w, &key));
    runs_out(&w).await;
}

/// Only a person running in the hold by their heart of the song skips: one in it only by their
/// album heart runs, as does everyone in a hold an album heart filed, and a held album track runs
/// as it always did.
#[tokio::test]
async fn only_a_song_hearts_own_run_skips() {
    for (why, routes, origin, album, skips) in [
        (
            "by the song",
            vec![HoldRoute::Song],
            AcquisitionOrigin::Heart,
            false,
            true,
        ),
        (
            "by the album alone",
            vec![HoldRoute::Album],
            AcquisitionOrigin::Heart,
            false,
            false,
        ),
        (
            "an album heart's hold",
            vec![],
            AcquisitionOrigin::AlbumHeart,
            false,
            false,
        ),
        (
            "a held album track",
            vec![],
            AcquisitionOrigin::Heart,
            true,
            false,
        ),
    ] {
        let w = world();
        let mut hold = could_not_tell(&[("brandon", VIDEO)]);
        hold.origin = Some(origin);
        hold.holders[0].routes = routes;
        if album {
            hold.album_track = Some(HeldAlbumTrack {
                album_key: "soulseek:help-album".into(),
                song_ids: vec!["help".into()],
                artist: "The Beatles".into(),
                title: "Help!".into(),
                duration_seconds: Some(139),
                r: HeardRecording::default(),
            });
        }
        let key = w.holds.hold(hold).key();
        final_unclear(&w, "brandon", VIDEO);
        w.coordinator.heard_again("help", "brandon", &played(VIDEO, 0));
        assert_eq!(!runs(&w, &key), skips, "{why}");
        runs_out(&w).await;
    }
}

// ---- The line ---------------------------------------------------------------------------------

/// The row's line as `user` is served it.
fn served(w: &World, user: &str) -> Option<String> {
    let marks = w.coordinator.keep_marks(user);
    let mut row = w
        .tracker
        .for_user(user)
        .into_iter()
        .find(|row| row.key == "soulseek:help")
        .expect("the row");
    marks.mark(&mut row);
    row.note
}

/// The hold is filed, and its row says its line.
fn file(w: &World, hold: HeldAcquisition) -> String {
    let kept = w.holds.hold(hold);
    w.coordinator.hold_row_for(&kept);
    kept.key()
}

/// "A replay won't change that" only while every holder's note holds, of the video each heard
/// last: one without, or of another video, is the hold's own line; it changes as soon as a holder
/// leaves, a note runs out or goes, with nothing run.
#[tokio::test]
async fn the_line_says_a_replay_wont_change_it_only_while_every_holder_is_checked() {
    let w = world();
    let key = file(&w, could_not_tell(&[("anna", VIDEO), ("bob", OTHER)]));
    final_unclear(&w, "anna", VIDEO);
    assert_eq!(
        served(&w, "anna").as_deref(),
        Some(COULD_NOT_TELL),
        "bob has no note"
    );
    final_unclear(&w, "bob", VIDEO);
    assert_eq!(
        served(&w, "anna").as_deref(),
        Some(COULD_NOT_TELL),
        "bob's note is of another video"
    );
    final_unclear(&w, "bob", OTHER);
    assert_eq!(served(&w, "anna").as_deref(), Some(COULD_NOT_TELL_FINAL));
    assert_eq!(served(&w, "bob").as_deref(), Some(COULD_NOT_TELL_FINAL));

    w.checked.forget(&NoteKey::new("help", "bob", false));
    assert_eq!(served(&w, "anna").as_deref(), Some(COULD_NOT_TELL));
    w.holds
        .update(&key, |record| {
            record.holders.retain(|holder| holder.user != "bob")
        })
        .expect("held");
    assert_eq!(
        served(&w, "anna").as_deref(),
        Some(COULD_NOT_TELL_FINAL),
        "bob left"
    );

    let later = w.checked.now() + TimeDelta::days(7);
    w.checked.set_clock(Arc::new(move || later));
    assert_eq!(
        served(&w, "anna").as_deref(),
        Some(COULD_NOT_TELL),
        "the note ran out"
    );
    assert!(w.coordinator.resuming.lock().is_empty(), "nothing ran");
}

/// A note read with AcoustID off, or while the shim named no links, keeps the hold's own line.
#[tokio::test]
async fn a_note_with_acoust_id_off_or_an_older_shim_keeps_the_holds_line() {
    let w = world();
    file(&w, could_not_tell(&[("anna", VIDEO)]));
    w.off.store(true, Ordering::SeqCst);
    note(&w, "anna", false, VIDEO, ClipReading::Unclear, CheckedAnswer::Off);
    assert_eq!(served(&w, "anna").as_deref(), Some(COULD_NOT_TELL));
    w.off.store(false, Ordering::SeqCst);

    w.channels.store(false, Ordering::SeqCst);
    w.checked.note(
        NoteKey::new("help", "anna", false),
        CheckedVideo {
            video: VIDEO.into(),
            reading: ClipReading::Unclear,
            answer: CheckedAnswer::Answered,
            shim_channels: false,
            at: w.checked.now(),
        },
    );
    assert_eq!(served(&w, "anna").as_deref(), Some(COULD_NOT_TELL));
}

/// Every hold of the row must say the same and be a song heart's own: a row also held "not yet
/// proven", a holder in only by their album heart, and an album heart's hold keep their own line.
#[tokio::test]
async fn every_hold_of_the_row_must_be_a_song_hearts_own() {
    let w = world();
    file(
        &w,
        song_hold(&[("carol", OTHER)], WaitingFor::NotYetProven, NEVER_PLAYED),
    );
    // The row says the last hold's line.
    file(&w, could_not_tell(&[("anna", VIDEO)]));
    final_unclear(&w, "anna", VIDEO);
    assert_eq!(served(&w, "anna").as_deref(), Some(COULD_NOT_TELL));

    for (routes, origin, shown) in [
        (
            vec![HoldRoute::Song],
            AcquisitionOrigin::Heart,
            COULD_NOT_TELL_FINAL,
        ),
        (vec![HoldRoute::Album], AcquisitionOrigin::Heart, COULD_NOT_TELL),
        (vec![], AcquisitionOrigin::AlbumHeart, COULD_NOT_TELL),
    ] {
        let w = world();
        let mut hold = could_not_tell(&[("anna", VIDEO)]);
        hold.holders[0].routes = routes.clone();
        hold.origin = Some(origin);
        file(&w, hold);
        final_unclear(&w, "anna", VIDEO);
        assert_eq!(
            served(&w, "anna").as_deref(),
            Some(shown),
            "{routes:?} {origin:?}"
        );
    }
}

/// Another song or take says so for good only from a note of that kind.
#[tokio::test]
async fn another_take_says_so_for_good_only_from_its_own_kind_of_note() {
    let w = world();
    file(
        &w,
        song_hold(&[("anna", VIDEO)], WaitingFor::AcoustIdOff, ANOTHER_SONG_OR_TAKE),
    );
    final_unclear(&w, "anna", VIDEO);
    assert_eq!(served(&w, "anna").as_deref(), Some(ANOTHER_SONG_OR_TAKE));
    note(
        &w,
        "anna",
        false,
        VIDEO,
        ClipReading::AnotherSongOrTake,
        CheckedAnswer::Answered,
    );
    assert_eq!(served(&w, "anna").as_deref(), Some(ANOTHER_SONG_OR_TAKE_FINAL));
}

/// A heart nobody played whose imitation of a play proved nothing for anyone in it says so, and
/// still asks for one play; once someone plays it, or without Octo's own note, its own line.
#[tokio::test]
async fn a_heart_nobody_played_says_octo_could_not_prove_it() {
    let w = world();
    let key = file(
        &w,
        song_hold(
            &[("anna", ""), ("bob", "")],
            WaitingFor::NotYetProven,
            NEVER_PLAYED,
        ),
    );
    note(
        &w,
        "anna",
        true,
        VIDEO,
        ClipReading::Unclear,
        CheckedAnswer::Answered,
    );
    assert_eq!(
        served(&w, "anna").as_deref(),
        Some(NEVER_PLAYED),
        "bob's imitation has no note"
    );
    note(
        &w,
        "bob",
        true,
        VIDEO,
        ClipReading::NoClip,
        CheckedAnswer::Answered,
    );
    assert_eq!(served(&w, "anna").as_deref(), Some(NEVER_PLAYED_OCTO_FINAL));
    assert!(NEVER_PLAYED_OCTO_FINAL.ends_with("so Octo can keep the version you hear"));

    w.holds
        .update(&key, |record| record.holders[1].heard = Some(played(OTHER, 0)))
        .expect("held");
    assert_eq!(served(&w, "anna").as_deref(), Some(NEVER_PLAYED), "bob played it");
}
