//! The acquisition tracker: the live progress list behind the app's download ring. It watches
//! the pipeline and must tell the truth about it: one row per hearted song however many sources
//! it falls through, failed only when the last one gives up, and gone three hours after it ends.
//!
//! The pure helpers (progress from bytes or a percentage, short errors that keep server paths
//! home) are tested in `octo_core::common::acquisition_tracker`. The slskd transfer parsing of
//! the last three transfer tests is tested with `SoulseekClient`; their tracker half is here.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::TimeZone;
use futures::FutureExt;
use octo_core::fingerprint::heart_gate::WaitingFor;
use octo_core::settings::{
    AppSettings, HeartDownloadSource, HeartDownloadStep, SettingsStore, SubsonicSettings,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::common::test_fakes::until;
use crate::services::common::test_fakes::{FakeDownloads, FakeLidarr};
use crate::services::common::{
    AcquisitionRequest, HeartAcquisitionCoordinator, HeartCoordinatorExtras, HeldAcquisition,
    TrackAcquisitionQueue,
};
use crate::services::common::{HeldKind, Holder};
use octo_core::fingerprint::heart_gate::AcquisitionOrigin;

/// A clock the test moves by hand.
#[derive(Clone)]
struct ManualClock(Arc<Mutex<DateTime<Utc>>>);

impl ManualClock {
    fn new() -> ManualClock {
        ManualClock(Arc::new(Mutex::new(
            Utc.with_ymd_and_hms(2026, 9, 26, 18, 0, 0).unwrap(),
        )))
    }

    fn advance(&self, by: TimeDelta) {
        *self.0.lock() += by;
    }

    fn clock(&self) -> Clock {
        let now = self.0.clone();
        Clock::new(move || *now.lock())
    }
}

fn new_tracker() -> Arc<AcquisitionTracker> {
    Arc::new(AcquisitionTracker::new(None, Clock::system()))
}

fn tracker_at(clock: &ManualClock) -> Arc<AcquisitionTracker> {
    Arc::new(AcquisitionTracker::new(None, clock.clock()))
}

fn only(tracker: &AcquisitionTracker, user: &str) -> AcquisitionSnapshot {
    let rows = tracker.for_user(user);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().expect("one row")
}

fn begin(tracker: &AcquisitionTracker, id: &str, user: &str) {
    tracker.begin("soulseek", id, Some(id), Some(user), None, None, None);
}

fn tracks(
    list: &[(&str, &str, &str, &str)],
) -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
    list.iter()
        .map(|(id, a, t, al)| {
            (
                id.to_string(),
                Some(a.to_string()),
                Some(t.to_string()),
                Some(al.to_string()),
            )
        })
        .collect()
}

fn lookup(answer: impl Fn() -> anyhow::Result<Option<String>> + Send + Sync + 'static) -> LibraryLookup {
    let answer = Arc::new(answer);
    Arc::new(move |_, _, _| {
        let answer = answer.clone();
        async move { answer() }.boxed()
    })
}

#[tokio::test]
async fn a_star_walks_through_every_stage_to_done() {
    let tracker = new_tracker();

    tracker.begin(
        "soulseek",
        "abc",
        Some("abc"),
        Some("alice"),
        Some("Daft Punk"),
        Some("Da Funk"),
        Some("Homework"),
    );
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Queued);

    tracker.stage(
        "soulseek",
        "abc",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Searching);
    assert_eq!(only(&tracker, "alice").source.as_deref(), Some("Soulseek"));

    tracker.transfer("soulseek", "abc", Some(7_250_000), Some(29_000_000), None, None);
    let downloading = only(&tracker, "alice");
    assert_eq!(downloading.state, AcquisitionState::Downloading);
    assert_eq!(downloading.progress, Some(0.25));
    assert_eq!(downloading.bytes_done, Some(7_250_000));
    assert_eq!(downloading.bytes_total, Some(29_000_000));

    tracker.stage("soulseek", "abc", AcquisitionState::Verifying, None, None);
    let verifying = only(&tracker, "alice");
    assert_eq!(verifying.state, AcquisitionState::Verifying);
    assert_eq!(verifying.progress, None);
    assert_eq!(verifying.bytes_total, Some(29_000_000));

    tracker.stage("soulseek", "abc", AcquisitionState::Importing, None, None);
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Importing);

    // No lookup is available here, so an imported song is done at once.
    tracker.imported(
        "soulseek",
        "abc",
        Some("Daft Punk"),
        Some("Da Funk"),
        Some("/music/Daft Punk/Da Funk.flac"),
    );
    let done = only(&tracker, "alice");
    assert_eq!(done.state, AcquisitionState::Done);
    assert_eq!(done.error, None);
    assert_eq!(done.artist.as_deref(), Some("Daft Punk"));
    assert_eq!(done.title.as_deref(), Some("Da Funk"));
    assert_eq!(done.album.as_deref(), Some("Homework"));
}

#[tokio::test]
async fn a_finished_row_is_never_reopened_by_a_late_stage() {
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");
    tracker.fail("soulseek", "abc", Some("No Soulseek FLAC found for 'A - B'"));

    // A play of the same song an hour later reports stages too; they belong to no heart.
    tracker.stage("soulseek", "abc", AcquisitionState::Downloading, None, None);
    tracker.transfer("soulseek", "abc", Some(1), Some(2), None, None);
    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));

    let row = only(&tracker, "alice");
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.error.as_deref(), Some("No Soulseek FLAC found for 'A - B'"));
}

#[test]
fn a_stage_for_a_song_nobody_hearted_creates_nothing() {
    let tracker = new_tracker();

    tracker.stage(
        "soulseek",
        "played",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    tracker.transfer("soulseek", "played", Some(5), Some(10), None, None);

    assert!(tracker.all().is_empty());
}

#[test]
fn a_second_heart_joins_the_running_row_and_a_heart_after_the_end_restarts_it() {
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");
    tracker.transfer("soulseek", "abc", Some(5), Some(10), None, None);

    begin(&tracker, "abc", "bob");
    let all = tracker.all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].requested_by, ["alice", "bob"]);
    assert_eq!(all[0].state, AcquisitionState::Downloading);

    tracker.fail("soulseek", "abc", Some("gone"));
    begin(&tracker, "abc", "carol");
    let all = tracker.all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, AcquisitionState::Queued);
    assert_eq!(all[0].requested_by, ["carol"]);
    assert_eq!(all[0].error, None);
    assert!(tracker.for_user("alice").is_empty());
}

#[test]
fn each_user_sees_only_their_own_rows() {
    let tracker = new_tracker();
    begin(&tracker, "a1", "alice");
    begin(&tracker, "b1", "bob");

    assert_eq!(only(&tracker, "alice").id, "a1");
    assert_eq!(only(&tracker, "bob").id, "b1");
    assert_eq!(only(&tracker, "ALICE").id, "a1");
    assert!(tracker.for_user("mallory").is_empty());
    assert!(tracker.for_user("").is_empty());
    assert_eq!(tracker.all().len(), 2);
}

#[test]
fn the_row_carries_the_id_the_client_starred() {
    let tracker = new_tracker();
    tracker.begin(
        "soulseek",
        "12345",
        Some("ext-soulseek-song-12345"),
        Some("alice"),
        None,
        None,
        None,
    );

    let row = only(&tracker, "alice");
    assert_eq!(row.id, "ext-soulseek-song-12345");
    assert_eq!(row.external_id, "12345");
}

// --- The source chain -----------------------------------------------------------------

fn chain(
    tracker: &Arc<AcquisitionTracker>,
    order: &[HeartDownloadSource],
) -> (Arc<HeartAcquisitionCoordinator>, Arc<TrackAcquisitionQueue>) {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: order
                .iter()
                .map(|source| HeartDownloadStep {
                    source: *source,
                    enabled: Some(true),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        ..Default::default()
    }));
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        queue.clone(),
        Arc::new(FakeDownloads::default()),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            ..Default::default()
        },
    );
    (coordinator, queue)
}

async fn next(queue: &TrackAcquisitionQueue) -> Arc<AcquisitionRequest> {
    tokio::time::timeout(Duration::from_secs(10), queue.dequeue(&CancellationToken::new()))
        .await
        .expect("a request within ten seconds")
        .expect("a request")
}

#[tokio::test]
async fn a_fallback_chain_stays_one_row_and_fails_only_at_the_end() {
    let tracker = new_tracker();
    let (coordinator, queue) = chain(
        &tracker,
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
    );
    tracker.begin(
        "soulseek",
        "abc",
        Some("abc"),
        Some("alice"),
        Some("Radiohead"),
        Some("Creep"),
        None,
    );

    let running = coordinator.clone();
    let acquisition = tokio::spawn(async move {
        running
            .acquire_track("soulseek", "abc", Some("alice"), None)
            .await
    });

    let first = next(&queue).await;
    let queued = only(&tracker, "alice");
    assert_eq!(queued.state, AcquisitionState::Queued);
    assert_eq!(queued.source.as_deref(), Some("Soulseek"));

    // What the Soulseek path reports before its last peer gives up.
    tracker.stage(
        "soulseek",
        "abc",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    tracker.transfer("soulseek", "abc", Some(400), Some(1000), None, None);
    queue.release(&first);
    first
        .completion
        .try_set_error(anyhow::anyhow!("All 5 Soulseek peer attempts failed"));

    let second = next(&queue).await;
    let fell_back = only(&tracker, "alice");
    assert_eq!(fell_back.state, AcquisitionState::Searching);
    assert_eq!(fell_back.source.as_deref(), Some("YouTube"));
    assert_eq!(
        fell_back.note.as_deref(),
        Some("Soulseek couldn't get it, trying YouTube")
    );
    assert_eq!(fell_back.error, None);
    assert_eq!(fell_back.progress, None);
    assert_eq!(fell_back.bytes_done, None);

    queue.release(&second);
    second
        .completion
        .try_set_error(anyhow::anyhow!("No YouTube match for 'Radiohead - Creep'"));
    acquisition.await.expect("joined").expect("the chain ran");

    let all = tracker.all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, AcquisitionState::Failed);
    assert_eq!(
        all[0].error.as_deref(),
        Some("No YouTube match for 'Radiohead - Creep'")
    );
    assert_eq!(all[0].source.as_deref(), Some("YouTube"));
}

#[tokio::test]
async fn a_fallback_that_succeeds_never_shows_the_earlier_failure() {
    let tracker = new_tracker();
    let (coordinator, queue) = chain(
        &tracker,
        &[HeartDownloadSource::Soulseek, HeartDownloadSource::YouTube],
    );
    begin(&tracker, "abc", "alice");

    let running = coordinator.clone();
    let acquisition = tokio::spawn(async move {
        running
            .acquire_track("soulseek", "abc", Some("alice"), None)
            .await
    });
    let first = next(&queue).await;
    queue.release(&first);
    first.completion.try_set_error(anyhow::anyhow!("no peer"));

    let second = next(&queue).await;
    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.mp3"));
    queue.release(&second);
    second.completion.try_set_result("/music/b.mp3");
    acquisition.await.expect("joined").expect("the chain ran");

    let all = tracker.all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, AcquisitionState::Done);
    assert_eq!(all[0].error, None);
}

// --- Albums --------------------------------------------------------------------------

#[test]
fn an_album_heart_lists_every_track_for_whoever_hearted_it() {
    let tracker = new_tracker();
    tracker.begin_album("soulseek", "alb", Some("bob"));

    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[
            ("t1", "Air", "La Femme d'Argent", "Moon Safari"),
            ("t2", "Air", "Sexy Boy", "Moon Safari"),
        ]),
    );

    let rows = tracker.for_user("bob");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.state == AcquisitionState::Queued));
    assert!(rows.iter().all(|row| row.album.as_deref() == Some("Moon Safari")));
}

#[test]
fn a_walk_nobody_hearted_lists_nothing() {
    let tracker = new_tracker();

    tracker.announce("soulseek", Some("alb"), None, &tracks(&[("t1", "A", "B", "C")]));

    assert!(tracker.all().is_empty());
}

#[test]
fn a_walk_started_by_a_hearted_song_belongs_to_its_owner() {
    let tracker = new_tracker();
    begin(&tracker, "t0", "carol");

    tracker.announce(
        "soulseek",
        Some("alb"),
        Some("t0"),
        &tracks(&[("t1", "A", "B", "C")]),
    );

    assert_eq!(tracker.for_user("carol").len(), 2);
}

fn by_id(rows: Vec<AcquisitionSnapshot>) -> std::collections::HashMap<String, AcquisitionSnapshot> {
    rows.into_iter().map(|row| (row.id.clone(), row)).collect()
}

#[test]
fn fail_album_closes_only_tracks_still_running() {
    let tracker = new_tracker();
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[("t1", "A", "One", "C"), ("t2", "A", "Two", "C")]),
    );
    tracker.imported("soulseek", "t1", Some("A"), Some("One"), Some("/music/one.flac"));

    tracker.fail_album(
        "soulseek",
        "alb",
        Some("Lidarr import timed out after 30 minute(s)."),
    );

    let rows = by_id(tracker.for_user("bob"));
    assert_eq!(rows["t1"].state, AcquisitionState::Done);
    assert_eq!(rows["t2"].state, AcquisitionState::Failed);
    assert_eq!(
        rows["t2"].error.as_deref(),
        Some("Lidarr import timed out after 30 minute(s)")
    );
}

#[test]
fn announce_requeues_a_failed_track_but_leaves_a_done_one_alone() {
    let tracker = new_tracker();
    let list = tracks(&[("t1", "A", "One", "C"), ("t2", "A", "Two", "C")]);
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce("soulseek", Some("alb"), None, &list);
    tracker.complete("soulseek", "t1", None);
    tracker.fail("soulseek", "t2", Some("no peer"));

    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce("soulseek", Some("alb"), None, &list);

    let rows = by_id(tracker.for_user("bob"));
    assert_eq!(rows["t1"].state, AcquisitionState::Done);
    assert_eq!(rows["t2"].state, AcquisitionState::Queued);
}

// --- Expiry and the cap --------------------------------------------------------------

#[test]
fn a_finished_row_stays_three_hours_then_goes() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    begin(&tracker, "abc", "alice");
    tracker.complete("soulseek", "abc", None);

    clock.advance(TimeDelta::hours(3) - TimeDelta::minutes(1));
    assert_eq!(tracker.for_user("alice").len(), 1);

    clock.advance(TimeDelta::minutes(1));
    assert!(tracker.for_user("alice").is_empty());
}

#[test]
fn a_running_row_outlives_thirty_minutes_but_not_a_day_of_silence() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    begin(&tracker, "abc", "alice");

    clock.advance(TimeDelta::hours(2));
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Queued);

    clock.advance(TimeDelta::hours(22));
    assert!(tracker.all().is_empty());
}

#[test]
fn the_cap_drops_finished_rows_first_then_the_oldest() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    begin(&tracker, "finished", "alice");
    tracker.complete("soulseek", "finished", None);

    for i in 0..AcquisitionTracker::CAPACITY {
        clock.advance(TimeDelta::seconds(1));
        begin(&tracker, &format!("run{i}"), "alice");
    }

    let ids: std::collections::HashSet<String> = tracker.all().into_iter().map(|row| row.id).collect();
    assert_eq!(ids.len(), AcquisitionTracker::CAPACITY);
    assert!(!ids.contains("finished"));
    assert!(ids.contains("run0"));

    clock.advance(TimeDelta::seconds(1));
    begin(&tracker, "newest", "alice");

    let ids: std::collections::HashSet<String> = tracker.all().into_iter().map(|row| row.id).collect();
    assert_eq!(ids.len(), AcquisitionTracker::CAPACITY);
    assert!(!ids.contains("run0"));
    assert!(ids.contains("newest"));
}

// --- Held rows ---------------------------------------------------------------------------

fn held_record(id: &str, waiting: WaitingFor) -> HeldAcquisition {
    HeldAcquisition {
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some("alice".into()),
        waiting_for: Some(waiting),
        ..Default::default()
    }
}

#[test]
fn a_held_row_outlives_a_day_and_its_album_claim_stays_with_it() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    tracker.begin_album("soulseek", "help-album", Some("alice"));
    tracker.announce(
        "soulseek",
        Some("help-album"),
        None,
        &tracks(&[("held", "The Beatles", "Yesterday", "Help!")]),
    );
    tracker.hold_row(
        "soulseek",
        "held",
        &["alice".to_string(), "bob".to_string()],
        "Waiting for MusicBrainz",
        false,
    );
    begin(&tracker, "plain", "alice");

    clock.advance(TimeDelta::hours(25));
    let rows = tracker.all();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].external_id, "held");
    assert_eq!(rows[0].state, AcquisitionState::Searching);
    assert_eq!(rows[0].note.as_deref(), Some("Waiting for MusicBrainz"));
    assert_eq!(rows[0].requested_by, ["alice", "bob"]);
    assert!(!rows[0].keep_anyway);
    // The album the held track is listed under still lists it for whoever hearted it.
    tracker.begin_album("soulseek", "help-album", Some("carol"));
    tracker.announce(
        "soulseek",
        Some("help-album"),
        None,
        &tracks(&[("other", "The Beatles", "Help!", "Help!")]),
    );
    let other = tracker
        .for_user("alice")
        .into_iter()
        .find(|row| row.external_id == "other")
        .expect("listed for alice, whose album claim survived the day");
    assert_eq!(other.state, AcquisitionState::Queued);
}

#[test]
fn five_hundred_and_ten_rows_with_twenty_held_keep_every_held_one() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    for i in 0..20 {
        clock.advance(TimeDelta::seconds(1));
        tracker.hold_row(
            "soulseek",
            &format!("held{i}"),
            &["alice".to_string()],
            "Waiting",
            true,
        );
    }
    for i in 0..490 {
        clock.advance(TimeDelta::seconds(1));
        begin(&tracker, &format!("run{i}"), "alice");
    }
    let rows = tracker.all();
    assert_eq!(rows.len(), AcquisitionTracker::CAPACITY);
    let held: Vec<&AcquisitionSnapshot> = rows.iter().filter(|row| row.keep_anyway).collect();
    assert_eq!(held.len(), 20, "every held row kept");
}

#[test]
fn a_held_row_is_let_go_only_once_no_hold_of_its_song_is_left() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    let holds = SoulseekHoldStore::new(None::<std::path::PathBuf>);
    let mb = holds.hold(held_record("song", WaitingFor::MusicBrainz));
    holds.hold(held_record("song", WaitingFor::AcoustIdOff));
    tracker.hold_row(
        "soulseek",
        "song",
        &["alice".to_string()],
        "AcoustID is off",
        true,
    );
    assert!(only(&tracker, "alice").keep_anyway);

    holds.release(&mb.key());
    tracker.release_row("soulseek", "song", &holds);
    assert!(
        tracker.is_held("soulseek", "song"),
        "the AcoustIdOff hold is still there"
    );

    holds.release(&held_record("song", WaitingFor::AcoustIdOff).key());
    tracker.release_row("soulseek", "song", &holds);
    assert!(!tracker.is_held("soulseek", "song"));
    assert!(!only(&tracker, "alice").keep_anyway);
    clock.advance(TimeDelta::hours(25));
    assert!(tracker.all().is_empty(), "back to the usual rules");
}

/// A copy that waits aside for a Lidarr follow: the done row says so over its own line, never
/// expires while it waits, and says its own line again once the wait ends, or keeps the line
/// that says why it ended.
#[test]
fn a_row_whose_copy_waits_aside_says_so_outlives_a_day_and_ends_with_its_own_line() {
    const WAITS: &str = "Plays now; joins your library when Lidarr's download for this artist finishes";
    const PROVEN: &str = "Octo stopped waiting for Lidarr: another copy was proven";
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    begin(&tracker, "kept", "alice");
    tracker.done_line("soulseek", "kept", "Kept the version you heard");
    tracker.complete("soulseek", "kept", None);
    tracker.wait_aside("soulseek", "kept", &["alice".to_string()], WAITS);
    assert_eq!(only(&tracker, "alice").note.as_deref(), Some(WAITS));
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Done);

    clock.advance(TimeDelta::hours(25));
    assert_eq!(
        only(&tracker, "alice").note.as_deref(),
        Some(WAITS),
        "still listed after a day"
    );

    tracker.end_aside("soulseek", "kept", None);
    assert_eq!(
        only(&tracker, "alice").note.as_deref(),
        Some("Kept the version you heard"),
        "its own line again"
    );
    clock.advance(TimeDelta::hours(4));
    assert!(tracker.all().is_empty(), "back to the usual rules");

    // A row a restart left out comes back, done, for the people the copy waits for; a proven
    // copy that ended the wait is its last line.
    tracker.wait_aside("soulseek", "again", &["bob".to_string()], WAITS);
    let row = only(&tracker, "bob");
    assert_eq!(row.state, AcquisitionState::Done);
    assert_eq!(row.note.as_deref(), Some(WAITS));
    tracker.end_aside("soulseek", "again", Some(PROVEN));
    assert_eq!(only(&tracker, "bob").note.as_deref(), Some(PROVEN));
    let lines: Vec<String> = tracker
        .detail("soulseek:again", None)
        .and_then(|row| row.events)
        .unwrap_or_default()
        .into_iter()
        .map(|event| event.text)
        .collect();
    assert_eq!(lines, [WAITS, PROVEN]);
}

// --- Seeing it in Navidrome ------------------------------------------------------------

async fn wait_for(tracker: &AcquisitionTracker, user: &str, state: AcquisitionState) -> AcquisitionSnapshot {
    for _ in 0..1000 {
        let rows = tracker.for_user(user);
        if rows.len() == 1 && rows[0].state == state {
            return rows.into_iter().next().expect("one row");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never reached {state:?}");
}

#[tokio::test]
async fn imported_waits_for_navidrome_and_records_the_library_id() {
    let tracker = new_tracker();
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(10);
        watch.library_lookup = Some(lookup(move || {
            Ok((counted.fetch_add(1, Ordering::SeqCst) + 1 >= 3).then(|| "nd-song-1".to_string()))
        }));
    });
    begin(&tracker, "abc", "alice");

    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Importing);

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id.as_deref(), Some("nd-song-1"));
}

#[tokio::test]
async fn imported_is_done_without_an_id_when_navidrome_never_shows_it() {
    let tracker = new_tracker();
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(5);
        watch.visibility_attempts = 3;
        watch.slow_visibility_attempts = 0;
        watch.library_lookup = Some(lookup(|| Err(anyhow::anyhow!("navidrome down"))));
    });
    begin(&tracker, "abc", "alice");

    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id, None);
}

#[tokio::test]
async fn a_song_still_missing_after_a_minute_asks_navidrome_to_scan_once_and_is_found_after_it() {
    let tracker = new_tracker();
    let scans = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (scanned, looked, seen) = (scans.clone(), calls.clone(), scans.clone());
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(2);
        watch.slow_visibility_poll = Duration::from_millis(2);
        watch.visibility_attempts = 4;
        watch.slow_visibility_attempts = 10;
        watch.rescan_after_attempts = 6;
        watch.rescan = Some(Arc::new(move || {
            scanned.fetch_add(1, Ordering::SeqCst);
            async {}.boxed()
        }));
        // Navidrome shows the song only once the forced scan has run.
        watch.library_lookup = Some(lookup(move || {
            looked.fetch_add(1, Ordering::SeqCst);
            Ok((seen.load(Ordering::SeqCst) > 0).then(|| "nd-song-9".to_string()))
        }));
    });
    begin(&tracker, "abc", "alice");

    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id.as_deref(), Some("nd-song-9"));
    assert_eq!(scans.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 7);
}

#[tokio::test]
async fn the_watch_outlasts_the_fast_polls_before_giving_up() {
    let tracker = new_tracker();
    let calls = Arc::new(AtomicUsize::new(0));
    let looked = calls.clone();
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(2);
        watch.slow_visibility_poll = Duration::from_millis(2);
        watch.visibility_attempts = 3;
        watch.slow_visibility_attempts = 5;
        watch.library_lookup = Some(lookup(move || {
            looked.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }));
    });
    begin(&tracker, "abc", "alice");

    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id, None);
    assert_eq!(calls.load(Ordering::SeqCst), 8);
}

// --- Found by the file's own tags ------------------------------------------------------

/// A placed FLAC tagged with this artist and title, in a temp folder of its own.
fn tagged_flac(artist: &str, title: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("song.flac");
    std::fs::write(&path, crate::services::test_support::flac()).expect("written");
    let mut file = TagFile::open(&path).expect("opens");
    file.set_performers(&[artist.to_string()]);
    file.set_title(Some(title));
    file.save_fixture().expect("saved");
    (dir, path.to_string_lossy().into_owned())
}

/// Every artist and title a lookup was asked by, in order.
type Asked = Arc<Mutex<Vec<(String, String)>>>;

/// A lookup that answers `id` only when asked by `shown`, the artist and title Navidrome lists
/// the song under, and records every ask.
fn shown_under(shown: (&'static str, &'static str), id: &'static str, asked: &Asked) -> LibraryLookup {
    let asked = asked.clone();
    Arc::new(move |artist: String, title: String, _: String| {
        let answer = (artist == shown.0 && title == shown.1).then(|| id.to_string());
        asked.lock().push((artist, title));
        async move { Ok::<_, anyhow::Error>(answer) }.boxed()
    })
}

fn asks(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(a, t)| (a.to_string(), t.to_string())).collect()
}

/// A tracker that asks through `lookup` three times, a millisecond apart.
fn watching(lookup: LibraryLookup) -> Arc<AcquisitionTracker> {
    let tracker = new_tracker();
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(1);
        watch.visibility_attempts = 3;
        watch.slow_visibility_attempts = 0;
        watch.library_lookup = Some(lookup);
    });
    tracker
}

#[tokio::test]
async fn library_id_by_the_files_own_tags() {
    // Asked by romanized names; Navidrome lists the file under the native names in its tags.
    let (_dir, path) = tagged_flac("千葉雄喜", "踊りたくなる");
    let asked = Asked::default();
    let tracker = watching(shown_under(("千葉雄喜", "踊りたくなる"), "nd-own", &asked));
    begin(&tracker, "abc", "alice");

    tracker.imported(
        "soulseek",
        "abc",
        Some("Yuki Chiba"),
        Some("Odoritakunaru"),
        Some(&path),
    );

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id.as_deref(), Some("nd-own"));
    assert_eq!(*asked.lock(), asks(&[("千葉雄喜", "踊りたくなる")]));
}

#[tokio::test]
async fn the_watch_then_asks_by_the_requests_names() {
    let (_dir, path) = tagged_flac("Yuki Chiba & Jin Dogg", "Odoritakunaru");
    let asked = Asked::default();
    let tracker = watching(shown_under(("Yuki Chiba", "Odoritakunaru"), "nd-asked", &asked));
    begin(&tracker, "abc", "alice");

    tracker.imported(
        "soulseek",
        "abc",
        Some("Yuki Chiba"),
        Some("Odoritakunaru"),
        Some(&path),
    );

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id.as_deref(), Some("nd-asked"));
    assert_eq!(
        *asked.lock(),
        asks(&[
            ("Yuki Chiba & Jin Dogg", "Odoritakunaru"),
            ("Yuki Chiba", "Odoritakunaru")
        ])
    );
}

#[tokio::test]
async fn names_the_file_shares_with_the_request_are_asked_once_a_try() {
    let (_dir, path) = tagged_flac("Massive Attack", "Teardrop");
    let asked = Asked::default();
    let tracker = watching(shown_under(("Portishead", "Roads"), "nd-other", &asked));
    begin(&tracker, "abc", "alice");

    tracker.imported(
        "soulseek",
        "abc",
        Some("MASSIVE ATTACK"),
        Some(" teardrop"),
        Some(&path),
    );

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id, None);
    let once = ("Massive Attack", "Teardrop");
    assert_eq!(*asked.lock(), asks(&[once, once, once]));
}

#[tokio::test]
async fn a_file_whose_tags_cannot_be_read_is_asked_by_the_requests_names() {
    let asked = Asked::default();
    let tracker = watching(shown_under(("A", "B"), "nd-song", &asked));
    begin(&tracker, "abc", "alice");

    tracker.imported(
        "soulseek",
        "abc",
        Some("A"),
        Some("B"),
        Some("/music/missing.flac"),
    );

    let row = wait_for(&tracker, "alice", AcquisitionState::Done).await;
    assert_eq!(row.library_id.as_deref(), Some("nd-song"));
    assert_eq!(*asked.lock(), asks(&[("A", "B")]));
}

// --- Words beside the ring -------------------------------------------------------------

#[test]
fn a_transfer_that_has_not_moved_a_byte_has_no_progress_rather_than_zero() {
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");

    tracker.transfer(
        "soulseek",
        "abc",
        Some(0),
        Some(29_000_000),
        Some(0.0),
        Some("Soulseek"),
    );
    let connecting = only(&tracker, "alice");
    assert_eq!(connecting.state, AcquisitionState::Downloading);
    assert_eq!(connecting.progress, None);
    assert_eq!(connecting.bytes_total, Some(29_000_000));

    tracker.transfer(
        "soulseek",
        "abc",
        Some(2_900_000),
        Some(29_000_000),
        Some(10.0),
        Some("Soulseek"),
    );
    assert_eq!(only(&tracker, "alice").progress, Some(0.1));
}

#[test]
fn a_queued_song_counts_the_downloads_ahead_of_it_whoever_asked_for_them() {
    let tracker = new_tracker();
    begin(&tracker, "first", "bob");
    tracker.announce(
        "soulseek",
        None,
        Some("first"),
        &tracks(&[("t1", "A", "One", "Album"), ("t2", "A", "Two", "Album")]),
    );
    begin(&tracker, "mine", "alice");

    assert_eq!(only(&tracker, "alice").ahead, Some(3));

    // Running and finished rows have no place in the queue, and finished ones free a slot.
    tracker.transfer("soulseek", "first", Some(1), Some(2), None, None);
    tracker.fail("soulseek", "t1", Some("gone"));
    let bob = by_id(tracker.for_user("bob"));
    assert_eq!(bob["first"].ahead, None);
    assert_eq!(only(&tracker, "alice").ahead, Some(2));
    assert_eq!(bob["t2"].ahead, Some(1));
}

#[test]
fn a_note_stays_until_another_replaces_it_and_goes_when_the_song_arrives() {
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");

    tracker.stage(
        "soulseek",
        "abc",
        AcquisitionState::Searching,
        Some("YouTube"),
        Some("Soulseek couldn't get it, trying YouTube"),
    );
    tracker.stage("soulseek", "abc", AcquisitionState::Searching, None, None);
    assert_eq!(
        only(&tracker, "alice").note.as_deref(),
        Some("Soulseek couldn't get it, trying YouTube")
    );

    tracker.complete("soulseek", "abc", Some("nd-1"));
    assert_eq!(only(&tracker, "alice").note, None);
}

/// The tracker half of a transfer poll: slskd's figures for a transfer part way through
/// (12,180,000 of 29,000,000 bytes, 42%) become the row's progress. Reading them out of slskd's
/// answer is tested with `SoulseekClient`.
#[test]
fn a_transfer_poll_becomes_the_rows_progress() {
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");
    tracker.transfer(
        "soulseek",
        "abc",
        Some(12_180_000),
        Some(29_000_000),
        Some(42.0),
        Some("Soulseek"),
    );

    let row = only(&tracker, "alice");
    assert_eq!(row.state, AcquisitionState::Downloading);
    assert_eq!(row.progress, Some(0.42));
    assert_eq!(row.bytes_done, Some(12_180_000));
    assert_eq!(row.bytes_total, Some(29_000_000));
}

// --- listeners and keys ---------------------------------------------------------------

/// Listeners hear each end once, outside the lock; one that panics is skipped and the next is
/// still told; an unsubscribed one hears nothing.
#[test]
fn listeners_hear_each_end_and_a_panicking_one_is_skipped() {
    let tracker = new_tracker();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let record = heard.clone();
    tracker.subscribe_ended(Arc::new(|_| panic!("a listener that throws")));
    let id = tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        record.lock().push(end.clone())
    }));
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce("soulseek", Some("alb"), None, &tracks(&[("t1", "A", "One", "C")]));

    tracker.complete("soulseek", "t1", Some("nd-1"));
    tracker.complete("soulseek", "t1", Some("nd-2"));

    let heard_now = heard.lock().clone();
    assert_eq!(heard_now.len(), 1);
    assert_eq!(heard_now[0].key, "soulseek:t1");
    assert!(heard_now[0].done);
    assert_eq!(heard_now[0].library_id.as_deref(), Some("nd-1"));
    assert_eq!(heard_now[0].album_keys, ["soulseek:alb"]);

    tracker.unsubscribe_ended(id);
    begin(&tracker, "t2", "bob");
    tracker.fail("soulseek", "t2", None);
    assert_eq!(heard.lock().len(), 1);
    assert_eq!(
        by_id(tracker.for_user("bob"))["t2"].error.as_deref(),
        Some("The download failed.")
    );
}

/// The key is the provider trimmed and lower case, the id as it is.
#[test]
fn the_key_is_the_provider_in_lower_case_and_the_id_as_given() {
    assert_eq!(key_of(" SoulSeek ", "AbC"), "soulseek:AbC");
    let tracker = new_tracker();
    begin(&tracker, "abc", "alice");
    tracker.stage("SOULSEEK", "abc", AcquisitionState::Searching, None, None);
    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Searching);
    assert_eq!(AcquisitionState::Searching.wire_name(), "searching");
}

/// A check line keeps the other recordings AcoustID heard; a line without any keeps none.
#[test]
fn a_check_line_keeps_what_acoust_id_heard() {
    let tracker = new_tracker();
    tracker.begin(
        "soulseek",
        "t1",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Teardrop"),
        None,
    );
    let heard = vec![AcquisitionHeard {
        title: "Angel".into(),
        artist: "Massive Attack".into(),
        score: 40,
    }];
    tracker.log_heard(
        "soulseek",
        "t1",
        acquisition_event_kinds::CHECK,
        "Passed the checks",
        Some("the right length; AcoustID: the same recording, 92% sure (needs 85%)"),
        heard.clone(),
    );
    tracker.log_heard(
        "soulseek",
        "t1",
        acquisition_event_kinds::NOTE,
        "Nothing heard",
        None,
        Vec::new(),
    );

    let row = tracker.detail(&key_of("soulseek", "t1"), None).expect("the row");
    let events = row.events.expect("the log");
    let check = events
        .iter()
        .find(|e| e.text == "Passed the checks")
        .expect("the check line");
    assert_eq!(check.heard.as_ref(), Some(&heard));
    assert_eq!(
        check.detail.as_deref(),
        Some("the right length; AcoustID: the same recording, 92% sure (needs 85%)")
    );
    let plain = events
        .iter()
        .find(|e| e.text == "Nothing heard")
        .expect("the plain line");
    assert_eq!(plain.heard, None);
}

/// A heart that ended with nothing says why: a row that already failed says it instead of what it
/// failed with, a row left looking fails with it, and a row with a file on its way or landed keeps
/// its line.
#[test]
fn a_heart_that_ended_with_nothing_says_why_on_its_row() {
    let tracker = new_tracker();
    let why = "MusicBrainz could not answer for this song";
    for id in ["failed", "looking", "landing", "landed"] {
        tracker.begin("soulseek", id, None, Some("alice"), None, Some(id), None);
    }
    tracker.fail("soulseek", "failed", Some("No source had it"));
    tracker.stage("soulseek", "landing", AcquisitionState::Importing, None, None);
    tracker.complete("soulseek", "landed", Some("nd-1"));

    for id in ["failed", "looking", "landing", "landed"] {
        tracker.ended_with_nothing("soulseek", id, why);
    }

    let row = |id: &str| tracker.detail(&key_of("soulseek", id), None).expect("the row");
    assert_eq!(row("failed").error.as_deref(), Some(why));
    // A row still looking is the coordinator's to end, for the people nothing fetches for.
    assert_eq!(row("looking").state, AcquisitionState::Queued);
    assert_eq!(row("landing").state, AcquisitionState::Importing);
    assert_eq!(row("landed").state, AcquisitionState::Done);
    assert_ne!(row("landed").error.as_deref(), Some(why));
}

#[test]
fn open_row_reads_a_row_only_while_it_has_not_ended() {
    let tracker = new_tracker();
    assert_eq!(tracker.open_row("soulseek:help"), None);
    begin(&tracker, "help", "alice");
    let row = tracker.open_row("soulseek:help").expect("running");
    assert_eq!(row.kind, "download");
    assert_eq!(row.owners, ["alice"]);
    tracker.complete("soulseek", "help", None);
    assert_eq!(tracker.open_row("soulseek:help"), None, "done");
}

#[test]
fn leave_owner_takes_a_person_off_a_held_row_and_removes_a_row_left_with_nobody() {
    let tracker = new_tracker();
    let both = ["alice".to_string(), "bob".to_string()];
    tracker.hold_row("soulseek", "help", &both, "Waiting", false);
    assert!(
        !tracker.leave_owner("soulseek", "help", "alice"),
        "bob is still on it"
    );
    assert_eq!(only(&tracker, "bob").requested_by, ["bob"]);
    assert!(tracker.for_user("alice").is_empty());
    assert!(
        tracker.leave_owner("soulseek", "help", "bob"),
        "nobody is left: removed"
    );
    assert!(tracker.open_row("soulseek:help").is_none());
    assert!(
        tracker.leave_owner("soulseek", "help", "bob"),
        "no such row counts as gone"
    );

    // A row that is not held is left to `leave_row`, and a finished one stays as it is.
    begin(&tracker, "plain", "alice");
    assert!(!tracker.leave_owner("soulseek", "plain", "alice"));
    assert_eq!(only(&tracker, "alice").external_id, "plain");
    tracker.hold_row("soulseek", "done", &["alice".to_string()], "Waiting", false);
    tracker.complete("soulseek", "done", None);
    assert!(!tracker.leave_owner("soulseek", "done", "alice"));
}

#[test]
fn leaving_an_album_claim_drops_the_person_from_the_claim_only() {
    let tracker = new_tracker();
    tracker.begin_album("soulseek", "alb", Some("alice"));
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce("soulseek", Some("alb"), None, &tracks(&[("t1", "A", "T", "Al")]));
    assert!(tracker.claims_list("soulseek", "t1", "alice"));

    tracker.leave_album_claim("soulseek", "alb", "alice");

    assert!(!tracker.claims_list("soulseek", "t1", "alice"));
    assert!(tracker.claims_list("soulseek", "t1", "bob"));
    assert_eq!(
        only(&tracker, "alice").external_id,
        "t1",
        "a row already listed keeps its owners"
    );
}

/// A coordinator over `tracker`, Soulseek its one source of songs and albums, a hold store in
/// memory, its album walks answered by `downloads`.
struct Waiting {
    coordinator: Arc<HeartAcquisitionCoordinator>,
    queue: Arc<TrackAcquisitionQueue>,
    holds: Arc<SoulseekHoldStore>,
}

fn waiting(tracker: &Arc<AcquisitionTracker>, downloads: FakeDownloads) -> Waiting {
    let queue = Arc::new(TrackAcquisitionQueue::new());
    let holds = Arc::new(SoulseekHoldStore::new(None::<std::path::PathBuf>));
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            heart_download_sources: vec![HeartDownloadStep {
                source: HeartDownloadSource::Soulseek,
                enabled: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    }));
    let coordinator = HeartAcquisitionCoordinator::new(
        settings,
        queue.clone(),
        Arc::new(downloads),
        Arc::new(FakeLidarr::default()),
        HeartCoordinatorExtras {
            tracker: Some(tracker.clone()),
            holds: Some(holds.clone()),
            ..Default::default()
        },
    );
    Waiting {
        coordinator,
        queue,
        holds,
    }
}

/// Every row end the tracker raises: its key and whether it was done.
fn ends_heard(tracker: &AcquisitionTracker) -> Arc<Mutex<Vec<(String, bool)>>> {
    let ends: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let seen = ends.clone();
    let _ = tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push((end.key.clone(), end.done));
    }));
    ends
}

/// `user`'s hearted album `id`, held for MusicBrainz before any song was fetched.
fn album_hold(id: &str, user: &str) -> HeldAcquisition {
    HeldAcquisition {
        kind: HeldKind::Album,
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some(user.into()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::AlbumHeart),
        waiting_for: Some(WaitingFor::MusicBrainz),
        holders: vec![Holder {
            user: user.into(),
            ..Default::default()
        }],
        line: Some("Waiting for MusicBrainz".into()),
        ..Default::default()
    }
}

/// Bob's album chain runs out of sources while Alice's own download of one of its songs is still
/// on its way: her row is not failed, and when her file lands the row ends done, told once.
#[tokio::test]
async fn an_album_chain_that_runs_out_of_sources_leaves_a_song_another_heart_still_fetches() {
    let tracker = new_tracker();
    let rig = waiting(&tracker, FakeDownloads::default());
    let ended = ends_heard(&tracker);
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[("t1", "Air", "Sexy Boy", "Moon Safari")]),
    );
    begin(&tracker, "t1", "alice");
    let running = rig.coordinator.clone();
    let song =
        tokio::spawn(async move { running.acquire_track("soulseek", "t1", Some("alice"), None).await });
    let request = next(&rig.queue).await;

    rig.coordinator
        .acquire_album("soulseek", "alb", Some("bob"), None)
        .await
        .expect("ran");
    assert_ne!(
        tracker.state_of("soulseek", "t1"),
        Some(AcquisitionState::Failed),
        "Alice's download is still on its way"
    );
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());

    tracker.imported(
        "soulseek",
        "t1",
        Some("Air"),
        Some("Sexy Boy"),
        Some("/music/t1.flac"),
    );
    rig.queue.release(&request);
    request.completion.try_set_result("/music/t1.flac");
    song.await.expect("joined").expect("the chain ran");
    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), true)]);
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Done));
}

/// A walk's song is in the library folder and the watch waits for Navidrome to show it; the album
/// chain then runs out of sources. The song is not failed: it ends done with its id once
/// Navidrome shows it, told once.
#[tokio::test]
async fn a_landed_song_navidrome_has_not_shown_yet_is_never_failed_by_an_album_chains_end() {
    let tracker = new_tracker();
    let shown = Arc::new(tokio::sync::Notify::new());
    let gate = shown.clone();
    tracker.configure_watch(|watch| {
        watch.library_lookup = Some(Arc::new(move |_: String, _: String, _: String| {
            let gate = gate.clone();
            async move {
                gate.notified().await;
                Ok(Some("nd-t1".to_string()))
            }
            .boxed()
        }));
    });
    let rig = waiting(&tracker, FakeDownloads::default());
    let ended = ends_heard(&tracker);
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[("t1", "Air", "Sexy Boy", "Moon Safari")]),
    );
    tracker.imported(
        "soulseek",
        "t1",
        Some("Air"),
        Some("Sexy Boy"),
        Some("/music/t1.flac"),
    );
    assert_eq!(
        tracker.state_of("soulseek", "t1"),
        Some(AcquisitionState::Importing)
    );

    rig.coordinator
        .acquire_album("soulseek", "alb", Some("bob"), None)
        .await
        .expect("ran");
    assert_eq!(
        tracker.state_of("soulseek", "t1"),
        Some(AcquisitionState::Importing),
        "landed, waiting for Navidrome"
    );

    // One waiter: `notify_one` keeps its permit, so the wake cannot be lost.
    shown.notify_one();
    until(|| tracker.state_of("soulseek", "t1") == Some(AcquisitionState::Done)).await;
    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), true)]);
    assert_eq!(
        tracker.landed_library_id("soulseek", "t1").as_deref(),
        Some("nd-t1")
    );
}

/// Songs a walk listed, then the album held for MusicBrainz: after a day of waiting the songs are
/// still listed and open and the claim still names its person. Once the hold ends and nothing else
/// keeps the album, the claim goes by the day's rule.
#[tokio::test]
async fn songs_listed_before_their_album_was_held_stay_listed_while_it_waits_a_day() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    let rig = waiting(&tracker, FakeDownloads::default());
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[
            ("t1", "Air", "La Femme d'Argent", "Moon Safari"),
            ("t2", "Air", "Sexy Boy", "Moon Safari"),
        ]),
    );
    let album = rig.holds.hold(album_hold("alb", "bob"));
    rig.coordinator.hold_row_for(&album);

    clock.advance(TimeDelta::hours(25));
    let rows = by_id(tracker.for_user("bob"));
    assert!(
        rows.contains_key("t1") && rows.contains_key("t2"),
        "{:?}",
        rows.keys().collect::<Vec<_>>()
    );
    assert_eq!(rows["t1"].state, AcquisitionState::Queued);
    assert!(tracker.claims_album("soulseek", "alb", "bob"));

    rig.holds.release(&album.key());
    tracker.release_row("soulseek", "alb", &rig.holds);
    clock.advance(TimeDelta::hours(25));
    let _ = tracker.all();
    assert!(
        !tracker.claims_album("soulseek", "alb", "bob"),
        "nothing pins it now"
    );
}

/// GUARD. Alice's hold of a song waits; Bob's copy lands: the row ends done, told once.
#[test]
fn a_song_one_person_waits_for_in_a_hold_ends_done_when_anothers_copy_lands() {
    let tracker = new_tracker();
    let holds = SoulseekHoldStore::new(None::<std::path::PathBuf>);
    holds.hold(held_record("t1", WaitingFor::NotYetProven));
    tracker.hold_row("soulseek", "t1", &["alice".to_string()], "Not yet proven", false);
    begin(&tracker, "t1", "bob");
    let ended = ends_heard(&tracker);

    tracker.imported("soulseek", "t1", Some("A"), Some("B"), Some("/music/t1.flac"));

    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), true)]);
}

/// GUARD. The end a landing raises carries the id Navidrome gave the song.
#[tokio::test]
async fn a_landing_tells_its_listeners_the_id_navidrome_gave_it() {
    let tracker = watching(lookup(|| Ok(Some("nd-1".to_string()))));
    let ids: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = ids.clone();
    let _ = tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push(end.library_id.clone());
    }));
    begin(&tracker, "abc", "alice");

    tracker.imported("soulseek", "abc", Some("A"), Some("B"), Some("/music/b.flac"));

    until(|| !ids.lock().is_empty()).await;
    assert_eq!(*ids.lock(), [Some("nd-1".to_string())]);
}

/// The album's first chain lands t1 and finds no source for t2. Later the album waits for
/// MusicBrainz and runs again after more than three hours, when both finished rows have aged off
/// the list. Its row ends done: a song of it landed.
#[tokio::test]
async fn an_album_whose_landed_songs_aged_off_the_list_still_ends_done() {
    let clock = ManualClock::new();
    let tracker = tracker_at(&clock);
    let walker = tracker.clone();
    let mut walks = 0;
    let downloads = FakeDownloads::albums(move |_, _| {
        walks += 1;
        if walks == 1 {
            walker.complete("soulseek", "t1", None);
        }
        Ok(false)
    });
    let rig = waiting(&tracker, downloads);
    tracker.begin_album("soulseek", "alb", Some("bob"));
    tracker.announce(
        "soulseek",
        Some("alb"),
        None,
        &tracks(&[
            ("t1", "Air", "La Femme d'Argent", "Moon Safari"),
            ("t2", "Air", "Sexy Boy", "Moon Safari"),
        ]),
    );
    rig.coordinator
        .acquire_album("soulseek", "alb", Some("bob"), None)
        .await
        .expect("ran");
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Done));

    let album = rig.holds.hold(album_hold("alb", "bob"));
    rig.coordinator.hold_row_for(&album);
    clock.advance(TimeDelta::hours(3) + TimeDelta::minutes(1));
    let _ = tracker.all();
    rig.coordinator.resume_held(&album.key());
    until(|| {
        matches!(
            tracker.state_of("soulseek", "alb"),
            Some(AcquisitionState::Done | AcquisitionState::Failed)
        )
    })
    .await;

    assert_eq!(
        tracker.state_of("soulseek", "alb"),
        Some(AcquisitionState::Done),
        "{:?}",
        tracker.detail("soulseek:alb", None)
    );
}

/// An import is put back (it will try again by itself), and the row stays open. Its next turn
/// finds nothing: the row fails with that turn's line, told once.
#[test]
fn a_fetchers_newer_failure_replaces_its_own_older_try_again_later() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    let ended = ends_heard(&tracker);

    let first = tracker.attempt("soulseek", "t1").expect("the row is open");
    first.later("Waiting for MusicBrainz");
    drop(first);
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Queued));

    let next_turn = tracker.attempt("soulseek", "t1").expect("still open");
    next_turn.failed("Nobody on Soulseek had it.");
    drop(next_turn);

    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), false)]);
    assert_eq!(
        tracker
            .detail("soulseek:t1", None)
            .and_then(|row| row.error)
            .as_deref(),
        Some("Nobody on Soulseek had it.")
    );
}

/// A turn made for one person speaks for that person alone: her miss leaves his want open, and the
/// row ends once his turn ends too.
#[test]
fn a_turn_made_for_one_person_never_ends_anothers_want() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    begin(&tracker, "t1", "bob");
    let ended = ends_heard(&tracker);

    let hers = tracker
        .attempt_for("soulseek", "t1", &["Alice".to_string()])
        .expect("the row is open");
    hers.failed("Lidarr did not bring it.");
    drop(hers);

    assert_eq!(tracker.open_wants("soulseek", "t1"), ["bob"]);
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Queued));
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());

    let his = tracker
        .attempt_for("soulseek", "t1", &["bob".to_string()])
        .expect("the row is open");
    his.failed("Lidarr did not bring it.");
    drop(his);

    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), false)]);
}

/// A turn whose person took their heart back ends their want as left: nothing fails, nothing is
/// told, no want stays open, and the row nobody owns any more is gone.
#[test]
fn a_turn_that_left_fails_nothing() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    let ended = ends_heard(&tracker);

    let turn = tracker.attempt("soulseek", "t1").expect("the row is open");
    turn.left();
    drop(turn);

    assert!(tracker.open_wants("soulseek", "t1").is_empty());
    assert_eq!(tracker.state_of("soulseek", "t1"), None);
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());
}

/// A person who leaves a row two people own comes off its owners; the row goes with the last one.
#[test]
fn a_want_that_ends_left_takes_its_person_off_the_row() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    begin(&tracker, "t1", "bob");

    let hers = tracker
        .attempt_for("soulseek", "t1", &["alice".to_string()])
        .expect("open");
    hers.left();
    drop(hers);
    assert_eq!(only(&tracker, "bob").requested_by, ["bob"]);
    assert!(tracker.for_user("alice").is_empty());

    let his = tracker.attempt("soulseek", "t1").expect("open");
    his.left();
    drop(his);
    assert_eq!(tracker.state_of("soulseek", "t1"), None);
}

/// `stage` moves a row along but never ends it: Done and Failed are refused.
#[test]
fn a_stage_never_ends_a_row() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    let ended = ends_heard(&tracker);

    tracker.stage("soulseek", "t1", AcquisitionState::Done, None, None);
    tracker.stage("soulseek", "t1", AcquisitionState::Failed, None, Some("gone"));

    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Queued));
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alice"]);
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());
}

/// A want a turn speaks for is the turn's to end: another fetcher's miss leaves it open.
#[test]
fn a_miss_leaves_open_a_want_a_turn_speaks_for() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    begin(&tracker, "t1", "bob");
    let his = tracker
        .attempt_for("soulseek", "t1", &["bob".to_string()])
        .expect("open");

    tracker.fail_wants(
        "soulseek",
        "t1",
        &["alice".to_string(), "bob".to_string()],
        Some("none"),
    );
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["bob"]);

    his.failed("Lidarr did not bring it.");
    drop(his);
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Failed));
}

/// Asking again re-opens only the people the call names, not everyone whose want failed.
#[test]
fn a_heart_again_reopens_only_the_person_it_names() {
    let tracker = new_tracker();
    for user in ["alice", "bob", "carol"] {
        begin(&tracker, "t1", user);
    }
    tracker.fail_wants(
        "soulseek",
        "t1",
        &["alice".to_string(), "bob".to_string()],
        Some("none"),
    );
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["carol"]);

    begin(&tracker, "t1", "alice");

    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alice", "carol"]);
}

/// Each person reads their own want: one who landed reads done with their library, one whose want
/// failed reads failed, whatever the row says.
#[test]
fn each_person_reads_their_own_want_of_a_row_that_ended_two_ways() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    begin(&tracker, "t1", "bob");
    tracker.fail_wants(
        "soulseek",
        "t1",
        &["bob".to_string()],
        Some("Bob's source had none"),
    );

    tracker.complete("soulseek", "t1", Some("nd-1"));

    assert_eq!(only(&tracker, "alice").state, AcquisitionState::Done);
    assert_eq!(only(&tracker, "alice").library_id.as_deref(), Some("nd-1"));
    let bob = only(&tracker, "bob");
    assert_eq!(bob.state, AcquisitionState::Failed);
    assert_eq!(bob.error.as_deref(), Some("Bob's source had none"));
    assert_eq!(tracker.landed_library_id_for("soulseek", "t1", "bob"), None);
    assert_eq!(
        tracker
            .landed_library_id_for("soulseek", "t1", "alice")
            .as_deref(),
        Some("nd-1")
    );
}

/// Navidrome shows the file under `/members/alex/` in Alex's library and any other in the shared
/// one; Alex sees only his, the owner only the shared one.
fn two_libraries() -> Arc<AcquisitionTracker> {
    let tracker = new_tracker();
    tracker.configure_watch(|watch| {
        watch.visibility_poll = Duration::from_millis(10);
        watch.library_lookup = Some(Arc::new(|_, _, path: String| {
            let id = if path.contains("/members/alex/") {
                "alex-song"
            } else {
                "shared-song"
            };
            async move { Ok(Some(id.to_string())) }.boxed()
        }));
    });
    tracker.use_visibility(Arc::new(|person: String, _key: String, library: String| {
        async move { (person == "alex") == (library == "alex-song") }.boxed()
    }));
    tracker
}

/// Every end told: each want it tells, with the library it landed in.
fn landings_heard(tracker: &AcquisitionTracker) -> Arc<Mutex<Vec<Vec<(String, Option<String>)>>>> {
    let heard: Arc<Mutex<Vec<Vec<(String, Option<String>)>>>> = Arc::default();
    let seen = heard.clone();
    let _ = tracker.subscribe_ended(Arc::new(move |end: &AcquisitionEnd| {
        seen.lock().push(
            end.wants
                .iter()
                .map(|want| {
                    let library = match &want.outcome {
                        WantOutcome::Landed { library_id, .. } => library_id.clone(),
                        _ => None,
                    };
                    (want.person.clone(), library)
                })
                .collect(),
        );
    }));
    heard
}

/// Alex's copy lands in his library first: only his want ends, in his library, and the row stays
/// open for the owner. The owner's own copy then lands in the shared library: the row takes it,
/// her want ends there and the row is done. Each person reads their own library.
#[tokio::test]
async fn a_copy_lands_only_the_wants_of_people_who_see_its_library() {
    let tracker = two_libraries();
    let heard = landings_heard(&tracker);
    begin(&tracker, "t1", "owner");
    begin(&tracker, "t1", "alex");

    tracker.imported(
        "soulseek",
        "t1",
        Some("A"),
        Some("B"),
        Some("/members/alex/a.flac"),
    );
    until(|| !heard.lock().is_empty()).await;
    assert_eq!(
        *heard.lock(),
        [vec![("alex".to_string(), Some("alex-song".to_string()))]]
    );
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["owner"]);
    assert_ne!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Done));

    tracker.imported("soulseek", "t1", Some("A"), Some("B"), Some("/music/a.flac"));
    until(|| heard.lock().len() == 2).await;
    assert_eq!(
        heard.lock()[1],
        [("owner".to_string(), Some("shared-song".to_string()))]
    );
    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Done));
    assert_eq!(only(&tracker, "alex").library_id.as_deref(), Some("alex-song"));
    assert_eq!(only(&tracker, "owner").library_id.as_deref(), Some("shared-song"));
    assert_eq!(
        tracker.landed_library_id_for("soulseek", "t1", "alex").as_deref(),
        Some("alex-song")
    );
}

/// Both copies are being looked for at once: each is taken by the people who see it, and neither
/// watch leaves the other's want open for good.
#[tokio::test]
async fn two_copies_looked_for_at_once_each_land_their_own_people() {
    let tracker = two_libraries();
    let heard = landings_heard(&tracker);
    begin(&tracker, "t1", "owner");
    begin(&tracker, "t1", "alex");

    tracker.imported(
        "soulseek",
        "t1",
        Some("A"),
        Some("B"),
        Some("/members/alex/a.flac"),
    );
    tracker.imported("soulseek", "t1", Some("A"), Some("B"), Some("/music/a.flac"));

    until(|| tracker.state_of("soulseek", "t1") == Some(AcquisitionState::Done)).await;
    let mut told: Vec<(String, Option<String>)> = heard.lock().iter().flatten().cloned().collect();
    told.sort();
    assert_eq!(
        told,
        [
            ("alex".to_string(), Some("alex-song".to_string())),
            ("owner".to_string(), Some("shared-song".to_string())),
        ]
    );
}

/// A row closed on a library song already known (a song found in the library, or a copy the
/// library gave) lands only the wants of people who see that library, as a copy the watch finds does.
#[tokio::test]
async fn a_row_closed_on_a_known_library_song_lands_only_the_wants_that_see_it() {
    let tracker = two_libraries();
    let heard = landings_heard(&tracker);
    begin(&tracker, "t1", "owner");
    begin(&tracker, "t1", "alex");

    tracker.complete_in("soulseek", "t1", "shared-song");

    until(|| !heard.lock().is_empty()).await;
    assert_eq!(
        *heard.lock(),
        [vec![("owner".to_string(), Some("shared-song".to_string()))]]
    );
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alex"]);
    assert_ne!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Done));
}

/// A failure left unheard while a turn held the want is kept for the chain that said it. When a file
/// has landed since, and the want went back to open because its person sees nothing of that file,
/// the old line is not what ends it: only a failure said after the landing does.
#[tokio::test]
async fn a_landing_clears_the_failure_an_earlier_turn_left_unheard() {
    let tracker = two_libraries();
    let heard = landings_heard(&tracker);
    begin(&tracker, "t1", "owner");
    begin(&tracker, "t1", "alex");
    let turn = tracker
        .attempt_for("soulseek", "t1", &["alex".to_string()])
        .expect("the row is open");
    tracker.fail_wants(
        "soulseek",
        "t1",
        &["alex".to_string()],
        Some("The play could not get it"),
    );
    turn.withdraw();
    drop(turn);
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["owner", "alex"]);

    tracker.imported("soulseek", "t1", Some("A"), Some("B"), Some("/music/a.flac"));
    until(|| !heard.lock().is_empty()).await;
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alex"]);

    tracker.settle_deferred("soulseek", "t1", &|_| false);

    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alex"]);
    assert_ne!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Failed));
}

/// A want whose fetcher said it will try again by itself is no want nothing fetches: the failure an
/// earlier chain left unheard does not end it.
#[test]
fn a_want_that_will_try_again_is_not_ended_by_a_failure_left_unheard() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    let ended = ends_heard(&tracker);
    let first = tracker.attempt("soulseek", "t1").expect("the row is open");
    first.later("Waiting for Soulseek");
    drop(first);
    let turn = tracker.attempt("soulseek", "t1").expect("still open");
    tracker.fail_wants(
        "soulseek",
        "t1",
        &["alice".to_string()],
        Some("No source brought it"),
    );
    turn.withdraw();
    drop(turn);

    tracker.settle_deferred("soulseek", "t1", &|_| false);

    assert_eq!(tracker.state_of("soulseek", "t1"), Some(AcquisitionState::Queued));
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());
}

/// A person's own ended want lets them clear the row while another person's goes on.
#[test]
fn a_person_whose_own_want_ended_can_clear_a_row_another_persons_keeps_running() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    begin(&tracker, "t1", "bob");
    tracker.fail_wants("soulseek", "t1", &["alice".to_string()], Some("Nothing had it"));
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["bob"]);

    assert_eq!(
        tracker.clear("bob", Some("soulseek:t1")),
        0,
        "Bob's own want goes on"
    );
    assert_eq!(tracker.clear("alice", Some("soulseek:t1")), 1);

    assert!(tracker.for_user("alice").is_empty());
    assert_eq!(tracker.for_user("bob").len(), 1, "the row stays for Bob");
}

/// A turn withdrawn leaves its wants as they are when it ends, where one dropped unsaid fails them.
#[test]
fn a_withdrawn_turn_leaves_its_wants_open_and_an_unsaid_one_fails_them() {
    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");
    let ended = ends_heard(&tracker);

    let turn = tracker.attempt("soulseek", "t1").expect("the row is open");
    turn.withdraw();
    drop(turn);
    assert_eq!(tracker.open_wants("soulseek", "t1"), ["alice"]);
    assert!(ended.lock().is_empty(), "{:?}", ended.lock());

    drop(tracker.attempt("soulseek", "t1").expect("still open"));
    assert_eq!(*ended.lock(), [("soulseek:t1".to_string(), false)]);
}

#[tokio::test]
async fn while_saves_are_off_a_queued_row_says_it_waits_for_them() {
    use crate::services::outside_music::{SAVES_OFF_WAITING, set_outside_music};
    use octo_core::common::Clock;
    use octo_core::settings::{AppSettings, OutsideMusic, SettingsStore};

    let tracker = AcquisitionTracker::new(None, Clock::system());
    let settings = Arc::new(SettingsStore::for_tests(AppSettings::default()));
    tracker.use_settings(settings.clone());
    tracker.begin(
        "soulseek",
        "t1",
        None,
        Some("alice"),
        Some("Massive Attack"),
        Some("Teardrop"),
        None,
    );
    let note = |rows: Vec<AcquisitionSnapshot>| rows.into_iter().next().and_then(|row| row.note);
    assert_ne!(note(tracker.all()).as_deref(), Some(SAVES_OFF_WAITING));

    set_outside_music(&settings, OutsideMusic::StreamOnly);
    assert_eq!(note(tracker.all()).as_deref(), Some(SAVES_OFF_WAITING));
    assert_eq!(
        note(tracker.for_user("alice")).as_deref(),
        Some(SAVES_OFF_WAITING)
    );
    assert_eq!(
        tracker
            .detail("soulseek:t1", None)
            .and_then(|row| row.note)
            .as_deref(),
        Some(SAVES_OFF_WAITING)
    );

    set_outside_music(&settings, OutsideMusic::StreamAndSave);
    assert_ne!(note(tracker.all()).as_deref(), Some(SAVES_OFF_WAITING));
}

#[test]
fn soulseek_searching_preserves_peer_and_quality_while_source_switch_or_research_clears_them() {
    use octo_core::models::download::AcquisitionCandidate;

    let peer1 = || AcquisitionCandidate {
        source: "Soulseek".into(),
        peer: Some("peer1".into()),
        format: Some("FLAC".into()),
        bit_rate: Some(1000),
        ..Default::default()
    };
    let peer2 = || AcquisitionCandidate {
        source: "Soulseek".into(),
        peer: Some("peer2".into()),
        format: Some("MP3".into()),
        bit_rate: Some(320),
        ..Default::default()
    };

    let tracker = new_tracker();
    begin(&tracker, "t1", "alice");

    // Normal Soulseek flow: stage(Searching) -> trying(FLAC, peer1) -> stage(Searching, None)
    // -> stage(Searching, Some("Waiting...")) -> transfer("Soulseek") -> Verifying -> Importing.
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    tracker.trying("soulseek", "t1", peer1(), "Trying peer1", None);
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        Some("Waiting for peer1"),
    );
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.peer.as_deref(), Some("peer1"));
    assert_eq!(row.quality.as_deref(), Some("FLAC 1000 kbps"));

    tracker.transfer("soulseek", "t1", Some(1024), Some(4096), None, Some("Soulseek"));
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.peer.as_deref(), Some("peer1"));
    assert_eq!(row.quality.as_deref(), Some("FLAC 1000 kbps"));
    assert!(
        row.events
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|ev| ev.text == "Downloading from Soulseek (peer1)"),
        "transfer log should include peer1: {:?}",
        row.events
    );

    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Verifying,
        Some("Soulseek"),
        None,
    );
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Importing,
        Some("Soulseek"),
        None,
    );
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.peer.as_deref(), Some("peer1"));
    assert_eq!(row.quality.as_deref(), Some("FLAC 1000 kbps"));

    // Peer 1 Downloading -> trying(MP3, peer2) -> stage(Searching, "Soulseek", None) keeps peer2 pills.
    tracker.transfer("soulseek", "t1", Some(2048), Some(4096), None, Some("Soulseek"));
    tracker.trying("soulseek", "t1", peer2(), "Trying peer2", None);
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.state, AcquisitionState::Searching);
    assert_eq!(row.peer.as_deref(), Some("peer2"));
    assert_eq!(row.quality.as_deref(), Some("MP3 320 kbps"));
    assert_eq!(row.bytes_done, None);
    assert_eq!(row.bytes_total, None);

    // Re-entering Searching directly from Downloading clears stale pills.
    tracker.transfer("soulseek", "t1", Some(512), Some(4096), None, Some("Soulseek"));
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        Some("Looking again"),
    );
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.quality, None);
    assert_eq!(row.peer, None);

    // Switching from Soulseek to YouTube in stage() clears both quality and peer.
    tracker.trying("soulseek", "t1", peer1(), "Trying peer1", None);
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Downloading,
        Some("YouTube"),
        None,
    );
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.source.as_deref(), Some("YouTube"));
    assert_eq!(row.quality, None);
    assert_eq!(row.peer, None);

    // Switching from Soulseek to YouTube in transfer() clears both quality and peer.
    tracker.stage(
        "soulseek",
        "t1",
        AcquisitionState::Searching,
        Some("Soulseek"),
        None,
    );
    tracker.trying("soulseek", "t1", peer1(), "Trying peer1", None);
    tracker.transfer("soulseek", "t1", Some(1024), Some(4096), None, Some("YouTube"));
    let row = tracker.detail("soulseek:t1", None).expect("row");
    assert_eq!(row.source.as_deref(), Some("YouTube"));
    assert_eq!(row.quality, None);
    assert_eq!(row.peer, None);
}
