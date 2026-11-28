//! A row with a hold record is waiting and never failed; the shim's round says what is wrong over
//! the row's own line only while the row is held and unfinished, and the row takes it back where
//! it moves; a hearted album's claim tells how its tracks stand.

use super::*;
use crate::services::common::{HeldAcquisition, HeldKind};

const BUSY: &str = "The YouTube helper is busy; Octo checks again when it frees up.";

fn tracker() -> Arc<AcquisitionTracker> {
    Arc::new(AcquisitionTracker::new(None, Clock::system()))
}

fn row(tracker: &AcquisitionTracker, id: &str) -> AcquisitionSnapshot {
    tracker.detail(&key_of("soulseek", id), None).expect("the row")
}

fn listed(ids: &[&str]) -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
    ids.iter()
        .map(|id| {
            (
                id.to_string(),
                Some("The Beatles".to_string()),
                Some(id.to_string()),
                Some("Help!".to_string()),
            )
        })
        .collect()
}

fn song_hold(id: &str) -> HeldAcquisition {
    HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some("alice".into()),
        held_since_utc: Utc::now(),
        waiting_for: Some(octo_core::fingerprint::heart_gate::WaitingFor::Shim),
        ..Default::default()
    }
}

/// A row with a hold record is waiting, not failed: the album chain's closing line, a direct
/// fail and a heart that ended with nothing all leave it, its listener hears nothing, and a track
/// with no hold fails as before. Once its hold is released the row fails.
#[test]
fn a_held_row_is_waiting_never_failed_until_its_hold_is_released() {
    let tracker = tracker();
    let holds = SoulseekHoldStore::new(None::<std::path::PathBuf>);
    let ends: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen = ends.clone();
    tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push((end.key.clone(), end.done));
    }));
    tracker.begin_album("soulseek", "help-album", Some("alice"));
    tracker.announce("soulseek", Some("help-album"), None, &listed(&["held", "bare"]));
    let record = holds.hold(song_hold("held"));
    tracker.hold_row("soulseek", "held", &["alice".to_string()], "1 track waits", true);

    tracker.fail_album(
        "soulseek",
        "help-album",
        Some("No download source could get this track."),
    );

    let held = row(&tracker, "held");
    assert_eq!(held.state, AcquisitionState::Searching);
    assert!(held.keep_anyway);
    assert_eq!(held.error, None);
    assert_eq!(row(&tracker, "bare").state, AcquisitionState::Failed);
    assert_eq!(*ends.lock(), [("soulseek:bare".to_string(), false)]);

    tracker.fail("soulseek", "held", Some("a source gave up"));
    tracker.ended_with_nothing("soulseek", "held", "nothing was found");
    assert_eq!(row(&tracker, "held").state, AcquisitionState::Searching);
    assert_eq!(ends.lock().len(), 1, "a waiting row ends no listener");

    holds.release(&record.key());
    tracker.release_row("soulseek", "held", &holds);
    tracker.fail("soulseek", "held", Some("No source had it"));
    assert_eq!(row(&tracker, "held").state, AcquisitionState::Failed);
    assert_eq!(ends.lock().len(), 2);
}

/// What the shim's round says shows over a held, unfinished row's own line and nowhere else; the
/// row's own line is never rewritten; a play that resumes the row, a hold filed again, a release,
/// a finish and a failure each take it back.
#[test]
fn the_shim_note_shows_only_on_a_held_unfinished_row_and_goes_where_the_row_moves() {
    let tracker = tracker();
    let holds = SoulseekHoldStore::new(None::<std::path::PathBuf>);
    let own = "Waiting for YouTube";
    let hold = |tracker: &AcquisitionTracker| {
        tracker.hold_row("soulseek", "song", &["alice".to_string()], own, false)
    };

    tracker.begin("soulseek", "plain", None, Some("alice"), None, None, None);
    tracker.shim_note("soulseek", "plain", Some(BUSY));
    assert_ne!(row(&tracker, "plain").note.as_deref(), Some(BUSY), "never held");

    hold(&tracker);
    tracker.shim_note("soulseek", "song", Some(BUSY));
    assert_eq!(row(&tracker, "song").note.as_deref(), Some(BUSY));
    assert_eq!(
        tracker.note_of("soulseek", "song").as_deref(),
        Some(own),
        "the row's own line is kept"
    );

    tracker.resume_row("soulseek", "song");
    assert_eq!(row(&tracker, "song").note, None, "a play shows the search");

    hold(&tracker);
    assert_eq!(row(&tracker, "song").note.as_deref(), Some(own));
    tracker.shim_note("soulseek", "song", Some(BUSY));
    tracker.shim_note("soulseek", "song", None);
    assert_eq!(row(&tracker, "song").note.as_deref(), Some(own), "a proven round");
    tracker.shim_note("soulseek", "song", Some(BUSY));
    hold(&tracker);
    assert_eq!(row(&tracker, "song").note.as_deref(), Some(own), "filed again");

    tracker.shim_note("soulseek", "song", Some(BUSY));
    tracker.release_row("soulseek", "song", &holds);
    assert!(!tracker.is_held("soulseek", "song"));
    assert_ne!(row(&tracker, "song").note.as_deref(), Some(BUSY), "released");

    hold(&tracker);
    tracker.shim_note("soulseek", "song", Some(BUSY));
    tracker.complete("soulseek", "song", None);
    assert_eq!(row(&tracker, "song").state, AcquisitionState::Done);
    assert_ne!(row(&tracker, "song").note.as_deref(), Some(BUSY), "finished");

    hold(&tracker);
    tracker.shim_note("soulseek", "song", Some(BUSY));
    tracker.release_row("soulseek", "song", &holds);
    tracker.fail("soulseek", "song", Some("No source had it"));
    assert_eq!(row(&tracker, "song").state, AcquisitionState::Failed);
    assert_ne!(row(&tracker, "song").note.as_deref(), Some(BUSY), "failed");
}

/// An album's tally: an album with no claim is all zero; queued and searching tracks run; a track
/// that is done or importing landed; failed tracks are neither.
#[test]
fn an_albums_tally_counts_landed_and_running_tracks() {
    let tracker = tracker();
    assert_eq!(tracker.album_tally("soulseek", "none"), AlbumTally::default());

    tracker.begin_album("soulseek", "one", Some("alice"));
    tracker.announce("soulseek", Some("one"), None, &listed(&["a", "b"]));
    assert_eq!(
        tracker.album_tally("soulseek", "one"),
        AlbumTally {
            listed: 2,
            landed: false,
            running: true
        }
    );
    tracker.fail("soulseek", "a", Some("no"));
    tracker.fail("soulseek", "b", Some("no"));
    assert_eq!(
        tracker.album_tally("soulseek", "one"),
        AlbumTally {
            listed: 2,
            landed: false,
            running: false
        }
    );

    tracker.begin_album("soulseek", "two", Some("alice"));
    tracker.announce("soulseek", Some("two"), None, &listed(&["c", "d"]));
    tracker.stage("soulseek", "c", AcquisitionState::Importing, None, None);
    tracker.fail("soulseek", "d", Some("no"));
    assert_eq!(
        tracker.album_tally("soulseek", "two"),
        AlbumTally {
            listed: 2,
            landed: true,
            running: false
        }
    );
    assert_eq!(
        tracker.state_of("soulseek", "c"),
        Some(AcquisitionState::Importing)
    );
    assert_eq!(tracker.state_of("soulseek", "missing"), None);
}
