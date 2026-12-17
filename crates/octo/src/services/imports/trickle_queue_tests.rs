//! The trickle queue, and its file's round trip.

use std::sync::Arc;

use super::*;

/// A song's words as an English reader reads them.
trait Said {
    fn said(&self) -> Option<String>;
}

impl Said for Option<DetailFacts> {
    fn said(&self) -> Option<String> {
        self.as_ref().map(DetailFacts::english)
    }
}

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/rust-migration/fixtures/state/imports-trickle.json"
);

pub(crate) fn song(key: &str) -> ImportTrack {
    ImportTrack {
        key: key.into(),
        title: format!("Song {key}"),
        artist: "Artist".into(),
        seconds: Some(200),
        ..Default::default()
    }
}

pub(crate) fn start() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-04T12:00:00Z")
        .expect("a date")
        .with_timezone(&Utc)
}

/// A clock the test moves along.
pub(crate) fn moving_clock() -> (Arc<Mutex<DateTime<Utc>>>, Clock) {
    let now = Arc::new(Mutex::new(start()));
    let read = now.clone();
    (now, Clock::new(move || *read.lock()))
}

#[test]
fn the_fixture_round_trips_byte_for_byte() {
    let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
    let file: TrickleFile = serde_json::from_str(&text).expect("the fixture reads");
    assert_eq!(file.paused, ["anh"]);
    assert_eq!(octo_core::json::to_string(&file), text.trim_end_matches('\n'));
}

/// A job running when Octo stopped is queued again on load.
#[test]
fn a_running_job_is_queued_again_on_load() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("imports-trickle.json");
    let mut file: TrickleFile =
        serde_json::from_str(&std::fs::read_to_string(FIXTURE).expect("the fixture")).expect("reads");
    file.jobs[0].state = import_track_states::DOWNLOADING.to_string();
    assert!(save(&path, &file));
    let loaded = load(&path);
    assert_eq!(loaded.jobs[0].state, import_track_states::QUEUED);
    assert_eq!(
        loaded.jobs[0].detail.said().as_deref(),
        Some("Octo restarted while this was running; it goes again.")
    );
    assert_eq!(loaded.jobs[1], file.jobs[1]);
}

#[test]
fn the_queue_writes_its_file_as_it_read_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("imports-trickle.json");
    std::fs::copy(FIXTURE, &path).expect("copied");
    let queue = TrickleQueue::new(Some(path.clone()));
    // A change that changes nothing still writes the file whole.
    queue.set_paused("someone", true);
    queue.set_paused("someone", false);
    let text = std::fs::read_to_string(FIXTURE).expect("the fixture");
    assert_eq!(
        std::fs::read_to_string(&path).expect("written"),
        text.trim_end_matches('\n')
    );
}

fn picks_as_before(queue: &TrickleQueue, may_go: &dyn Fn(&TrickleJob) -> bool) -> Option<String> {
    let state = queue.state.lock();
    let last_by_owner = |owner: &str| -> DateTime<Utc> {
        state
            .jobs
            .values()
            .filter(|job| eq_ignore_case(&job.owner, owner))
            .filter_map(|job| job.started_utc)
            .max()
            .unwrap_or_else(datetime::min_value)
    };
    let mut queued: Vec<(DateTime<Utc>, DateTime<Utc>, String)> = state
        .jobs
        .iter()
        .filter(|(_, job)| {
            job.state == import_track_states::QUEUED
                && !state.paused.contains_key(&ordinal_ignore_case_key(&job.owner))
                && may_go(job)
        })
        .map(|(key, job)| (last_by_owner(&job.owner), job.queued_utc, key.clone()))
        .collect();
    queued.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    queued.into_iter().next().map(|(_, _, key)| key)
}

fn turns_hold(queue: &TrickleQueue, at: &str) {
    let state = queue.state.lock();
    assert_eq!(state.turns, all_turns(&state.jobs), "{at}");
}

struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            return None;
        }
        items.get(self.below(items.len()))
    }
}

const PEOPLE: [&str; 6] = ["alice", "Alice", "bob", "BOB", "carol", "dave"];

#[test]
fn people_take_turns_in_the_same_order_as_before_whatever_happens_to_the_queue() {
    for seed in 1..=6u64 {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = (seed == 1).then(|| dir.path().join("imports-trickle.json"));
        let (now, clock) = moving_clock();
        let mut queue = TrickleQueue::new(path.clone());
        queue.set_clock(clock.clone());
        let mut dice = Dice(seed);
        let mut picks = 0;
        for step in 0..1_500 {
            let at = format!("seed {seed} step {step}");
            let person = PEOPLE[dice.below(PEOPLE.len())];
            let jobs = queue.snapshot(None);
            match dice.below(12) {
                0..=2 => {
                    let count = 1 + dice.below(5);
                    let songs: Vec<ImportTrack> = (0..count)
                        .map(|_| song(&format!("k{}", dice.below(24))))
                        .collect();
                    queue.add(person, songs.iter());
                }
                3..=5 => {
                    let filter = dice.below(3);
                    let may_go = move |job: &TrickleJob| match filter {
                        0 => true,
                        1 => job.key.len().is_multiple_of(2),
                        _ => !eq_ignore_case(&job.owner, "bob"),
                    };
                    let expected = picks_as_before(&queue, &may_go);
                    let taken = queue
                        .take_next_where(may_go)
                        .map(|job| key_of(&job.owner, &job.key));
                    assert_eq!(taken, expected, "{at}");
                    picks += 1;
                }
                6 => queue.set_paused(person, dice.below(2) == 0),
                7 => {
                    if let Some(job) = dice.pick(&jobs) {
                        let finish = [
                            import_track_states::DONE,
                            import_track_states::NOT_FOUND,
                            import_track_states::SKIPPED,
                        ][dice.below(3)];
                        let shift = TimeDelta::seconds(dice.below(7) as i64 - 3);
                        let restart = dice.below(4) == 0;
                        queue.update(&job.owner, &job.key, |running| {
                            running.state = finish.to_string();
                            if restart {
                                running.started_utc = running.started_utc.map(|started| started + shift);
                            }
                        });
                    }
                }
                8 => {
                    let running: Vec<TrickleJob> = jobs
                        .iter()
                        .filter(|job| job.state == import_track_states::DOWNLOADING)
                        .cloned()
                        .collect();
                    if let Some(job) = dice.pick(&running) {
                        queue.put_back(
                            &job.owner,
                            &job.key,
                            DetailKind::WaitingHold("Waits".to_string()),
                            dice.below(2) == 0,
                        );
                    }
                }
                9 => {
                    queue.clear_finished(person);
                }
                10 => {
                    let keys: Vec<String> = jobs
                        .iter()
                        .filter(|_| dice.below(2) == 0)
                        .map(|job| job.key.clone())
                        .collect();
                    let only = dice.below(2) == 0;
                    queue.cancel_queued(person, only.then_some(keys.as_slice()));
                }
                _ => {
                    let keys: Vec<String> = jobs.iter().map(|job| job.key.clone()).collect();
                    queue.retry(person, &keys);
                }
            }
            *now.lock() += match dice.below(20) {
                0 => TimeDelta::days(15),
                1 => TimeDelta::days(3),
                n => TimeDelta::seconds((n % 3) as i64),
            };
            turns_hold(&queue, &at);
            if let Some(path) = &path
                && step % 500 == 499
            {
                queue = TrickleQueue::new(Some(path.clone()));
                queue.set_clock(clock.clone());
                turns_hold(&queue, &at);
            }
        }
        assert!(picks > 200, "seed {seed}: {picks} picks");
    }
}

#[test]
fn a_pick_among_six_thousand_songs_of_three_people_is_quick() {
    let queue = TrickleQueue::default();
    let (now, clock) = moving_clock();
    queue.set_clock(clock);
    for person in ["alice", "bob", "carol"] {
        let songs: Vec<ImportTrack> = (0..2_000).map(|i| song(&format!("{person}-{i}"))).collect();
        assert_eq!(queue.add(person, songs.iter()), 2_000);
        *now.lock() += TimeDelta::seconds(1);
    }
    let picks: u32 = 30;
    let started = std::time::Instant::now();
    for _ in 0..picks {
        assert!(queue.take_next().is_some());
    }
    let each = started.elapsed() / picks;
    let budget = if cfg!(debug_assertions) {
        std::time::Duration::from_millis(27)
    } else {
        std::time::Duration::from_millis(5)
    };
    assert!(each < budget, "{each:?} a pick, over {budget:?}");
}

#[test]
fn a_dropped_abandoned_song_gives_its_person_their_turn_back() {
    let queue = TrickleQueue::default();
    let (now, clock) = moving_clock();
    queue.set_clock(clock);
    queue.add("bob", &[song("b1"), song("b2")]);
    queue.add("alice", &[song("a1"), song("a2")]);
    assert_eq!(queue.take_next().expect("a song").key, "b1");
    *now.lock() += TimeDelta::seconds(1);
    assert_eq!(queue.take_next().expect("a song").key, "a1");
    *now.lock() += TimeDelta::seconds(1);
    assert_eq!(queue.abandon_running("alice"), 1);
    assert_eq!(
        queue.drop_abandoned("Alice", "a1").map(|job| job.key).as_deref(),
        Some("a1")
    );
    turns_hold(&queue, "after drop_abandoned");
    assert_eq!(
        queue.take_next().expect("a song").key,
        "a2",
        "no song of Alice's has started now, so her turn comes before Bob's"
    );
}

#[test]
fn a_song_is_queued_once_per_person_however_many_lists_hold_it() {
    let queue = TrickleQueue::default();
    assert_eq!(queue.add("alice", &[song("a"), song("b"), song("a")]), 2);
    assert_eq!(queue.add("alice", &[song("a")]), 0);
    assert_eq!(queue.add("bob", &[song("a")]), 1);
    assert_eq!(queue.snapshot(None).len(), 3);
}

#[test]
fn a_not_found_song_is_tried_again_after_two_weeks_a_skipped_one_is_not() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);
    queue.update("alice", "a", |job| {
        job.state = import_track_states::NOT_FOUND.into()
    });
    assert_eq!(queue.skip("alice", &["b"]), 1);
    *now.lock() += TimeDelta::days(13);
    assert_eq!(queue.add("alice", &[song("a"), song("b")]), 0);
    *now.lock() += TimeDelta::days(2);
    assert_eq!(queue.add("alice", &[song("a"), song("b")]), 1);
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::QUEUED
    );
    assert_eq!(
        queue.get("alice", "b").expect("b").state,
        import_track_states::SKIPPED
    );
    assert_eq!(queue.retry("alice", &["b"]), 1);
}

#[test]
fn people_take_turns_and_a_paused_person_is_passed_over() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a1"), song("a2"), song("a3")]);
    *now.lock() += TimeDelta::seconds(1);
    queue.add("bob", &[song("b1")]);

    let next = || {
        *now.lock() += TimeDelta::minutes(1);
        let job = queue.take_next().expect("a job");
        queue.update(&job.owner, &job.key, |j| {
            j.state = import_track_states::DONE.into()
        });
        job.key
    };
    assert_eq!(next(), "a1");
    assert_eq!(next(), "b1");
    assert_eq!(next(), "a2");

    queue.set_paused("alice", true);
    assert!(queue.take_next().is_none());
    queue.set_paused("alice", false);
    assert_eq!(next(), "a3");
}

#[test]
fn a_restart_keeps_the_queue_and_the_pause_and_a_running_song_goes_again() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("imports-trickle.json");
    let queue = TrickleQueue::new(Some(path.clone()));
    queue.add("alice", &[song("a"), song("b")]);
    queue.set_paused("bob", true);
    assert_eq!(
        queue.take_next().expect("a job").state,
        import_track_states::DOWNLOADING
    );

    let again = TrickleQueue::new(Some(path));
    assert!(
        again
            .snapshot(None)
            .iter()
            .all(|job| job.state == import_track_states::QUEUED)
    );
    assert!(again.is_paused("bob"));
    assert!(again.last_start_utc().is_some());
}

#[test]
fn a_song_put_back_gives_its_turn_back_and_waits_behind_the_others() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b"), song("c")]);
    // A real fetch first, so the slot given back is a real one.
    assert_eq!(queue.take_next().expect("a song").key, "a");
    assert!(queue.begin_attempt("alice", "a"));
    queue.update("alice", "a", |job| {
        job.state = import_track_states::DONE.to_string()
    });
    let before = queue.last_start_utc();
    assert!(before.is_some());
    *now.lock() += TimeDelta::seconds(1);
    assert_eq!(queue.take_next().expect("a song").key, "b");
    *now.lock() += TimeDelta::seconds(1);
    queue.put_back("alice", "b", DetailKind::WaitingForAnswer, true);
    assert_eq!(
        queue.last_start_utc(),
        before,
        "the slot is given back, not erased"
    );
    let job = queue.get("alice", "b").expect("the job");
    assert_eq!(job.state, import_track_states::QUEUED);
    assert_eq!(job.attempts, 0);
    assert_eq!(
        job.detail.said().as_deref(),
        Some("Waiting for MusicBrainz to answer")
    );
    assert_eq!(
        queue.take_next().expect("the next").key,
        "c",
        "it waits behind the others"
    );
}

#[test]
fn canceling_takes_back_only_what_has_not_run() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a"), song("b"), song("c")]);
    queue.take_next();
    queue.begin_attempt("alice", "a");
    assert_eq!(queue.cancel_queued("alice", Some(&["b".to_string()])), 1);
    assert_eq!(queue.cancel_queued("alice", None), 1);
    assert_eq!(queue.snapshot(Some("alice")).len(), 1);
}

#[test]
fn only_the_song_just_taken_is_put_back_and_one_that_keeps_its_turn_stays_paced() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);
    let taken = queue.take_next().expect("a song");
    let slot = queue.last_start_utc();
    *now.lock() += TimeDelta::seconds(1);
    queue.put_back(
        "alice",
        "b",
        DetailKind::WaitingHold("Never taken".to_string()),
        true,
    );
    assert_eq!(
        queue.get("alice", "b").expect("b").detail,
        None,
        "a song that was not taken is left as it is"
    );
    queue.put_back("alice", &taken.key, DetailKind::ReadingLibrary, false);
    assert_eq!(queue.last_start_utc(), slot, "its turn stays used");
    assert_eq!(
        queue.get("alice", &taken.key).expect("a").state,
        import_track_states::QUEUED
    );
    queue.put_back(
        "alice",
        &taken.key,
        DetailKind::WaitingHold("Again".to_string()),
        true,
    );
    assert_eq!(
        queue
            .get("alice", &taken.key)
            .expect("a")
            .detail
            .said()
            .as_deref(),
        Some("Waiting to read your library"),
        "a second put-back does nothing"
    );
}

#[test]
fn songs_a_filter_holds_wait_and_an_attempt_counts_once_begun() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a"), song("b")]);
    let taken = queue.take_next_where(|job| job.key != "a").expect("a song");
    assert_eq!(taken.key, "b");
    assert_eq!(taken.attempts, 0, "taking a song is not an attempt");
    assert!(queue.begin_attempt("alice", "b"));
    assert_eq!(queue.get("alice", "b").expect("b").attempts, 1);
    assert!(queue.take_next_where(|job| job.key != "a").is_none());
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::QUEUED
    );
}

#[test]
fn canceling_takes_back_a_song_still_being_checked_with_its_turn() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);
    queue.take_next().expect("a");
    assert!(queue.begin_attempt("alice", "a"));
    let a_start = queue.last_start_utc();
    *now.lock() += TimeDelta::seconds(1);
    assert_eq!(queue.take_next().expect("b").key, "b");
    assert_eq!(queue.cancel_queued("alice", None), 1);
    assert!(
        queue.get("alice", "b").is_none(),
        "taken back while it was checked"
    );
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::DOWNLOADING,
        "one that began runs to its end"
    );
    assert_eq!(queue.last_start_utc(), a_start, "its turn is given back");
    assert!(!queue.begin_attempt("alice", "b"), "nothing may start");
    queue.put_back("alice", "b", DetailKind::WaitingForAnswer, true);
    assert!(
        queue.get("alice", "b").is_none(),
        "a put-back brings nothing back"
    );
}

#[test]
fn skipping_a_song_being_checked_keeps_it_from_starting() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a")]);
    queue.take_next().expect("a");
    assert_eq!(queue.skip("alice", &["a"]), 1);
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::SKIPPED
    );
    assert!(!queue.begin_attempt("alice", "a"));
    queue.put_back("alice", "a", DetailKind::WaitingForAnswer, true);
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::SKIPPED,
        "it stays skipped"
    );
}

#[test]
fn words_go_on_queued_songs_only_and_open_songs_name_their_isrcs() {
    let queue = TrickleQueue::default();
    let mut coded = song("a");
    coded.isrc = Some("GBAAA9400010".into());
    queue.add("alice", &[coded, song("b")]);
    queue.take_next_where(|job| job.key == "b").expect("b");
    queue.set_queued_details(&[
        ("alice".into(), "a".into(), Some(DetailKind::WaitingForAnswer)),
        (
            "alice".into(),
            "b".into(),
            Some(DetailKind::WaitingHold("Not for a running song".into())),
        ),
    ]);
    assert_eq!(
        queue.get("alice", "a").expect("a").detail.said().as_deref(),
        Some("Waiting for MusicBrainz to answer")
    );
    assert_eq!(queue.get("alice", "b").expect("b").detail, None);
    queue.set_queued_details(&[("alice".into(), "a".into(), None)]);
    assert_eq!(queue.get("alice", "a").expect("a").detail, None);
    assert_eq!(queue.open_isrcs(), HashSet::from(["GBAAA9400010".to_string()]));
}

#[test]
fn skipping_the_song_being_checked_gives_its_turn_back() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);
    assert_eq!(queue.take_next().expect("a").key, "a");
    assert!(queue.begin_attempt("alice", "a"));
    let a_start = queue.last_start_utc();
    *now.lock() += TimeDelta::seconds(1);
    assert_eq!(queue.take_next().expect("b").key, "b");
    assert_eq!(queue.skip("alice", &["b"]), 1);
    assert_eq!(queue.last_start_utc(), a_start, "its turn is given back");
}

#[test]
fn a_song_that_ended_its_check_is_left_alone_by_cancel_and_skip() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a")]);
    queue.take_next().expect("a");
    queue.end_check("alice", "a");
    queue.update("alice", "a", |job| {
        job.state = import_track_states::DONE.to_string()
    });
    assert_eq!(queue.cancel_queued("alice", None), 0);
    assert_eq!(queue.skip("alice", &["a"]), 0);
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::DONE
    );
}

#[test]
fn checking_words_go_only_on_a_song_still_running() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a")]);
    queue.take_next().expect("a");
    queue.say_while_running("alice", "a", DetailKind::Checking);
    assert_eq!(
        queue.get("alice", "a").expect("a").detail.said().as_deref(),
        Some("Checking against the music database")
    );
    assert_eq!(queue.skip("alice", &["a"]), 1);
    queue.say_while_running("alice", "a", DetailKind::Checking);
    assert_eq!(
        queue.get("alice", "a").expect("a").detail.said().as_deref(),
        Some("Skipped"),
        "a skipped song keeps its own words"
    );
}

#[test]
fn a_song_whose_check_failed_is_left_alone_by_cancel_and_skip() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a")]);
    queue.take_next().expect("a");
    let slot = queue.last_start_utc();
    queue.update("alice", "a", |job| {
        job.state = import_track_states::NOT_FOUND.to_string()
    });
    assert_eq!(queue.cancel_queued("alice", None), 0);
    assert_eq!(queue.skip("alice", &["a"]), 0);
    assert_eq!(queue.last_start_utc(), slot, "its turn stays used");
    assert_eq!(
        queue.get("alice", "a").expect("a").state,
        import_track_states::NOT_FOUND
    );
}

#[test]
fn a_song_its_chain_sends_back_after_it_began_waits_for_its_next_turn() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);
    assert_eq!(queue.take_next().expect("a").key, "a");
    let slot = queue.last_start_utc();
    assert!(queue.begin_attempt("alice", "a"));
    *now.lock() += TimeDelta::seconds(1);
    queue.put_back("alice", "a", DetailKind::WaitingForAnswer, true);
    let job = queue.get("alice", "a").expect("a");
    assert_eq!(job.state, import_track_states::QUEUED, "it is not lost");
    assert_eq!(job.attempts, 0, "a wait is not an attempt");
    assert_eq!(
        job.detail.said().as_deref(),
        Some("Waiting for MusicBrainz to answer")
    );
    assert_eq!(job.queued_utc, *now.lock());
    assert_eq!(queue.last_start_utc(), slot, "its turn stays used");
    queue.put_back("alice", "a", DetailKind::WaitingHold("Again".to_string()), true);
    assert_eq!(
        queue.get("alice", "a").expect("a").detail.said().as_deref(),
        Some("Waiting for MusicBrainz to answer"),
        "a second put-back does nothing"
    );
    assert_eq!(
        queue.take_next().expect("the next").key,
        "b",
        "it waits behind the others"
    );
}

#[test]
fn an_attempt_end_and_a_put_back_in_either_order_neither_lose_nor_requeue_the_song() {
    let queue = TrickleQueue::default();
    queue.add("alice", &[song("a"), song("b")]);
    assert_eq!(queue.take_next().expect("a").key, "a");
    assert!(queue.begin_attempt("alice", "a"));
    queue.update("alice", "a", |job| {
        job.state = import_track_states::DONE.to_string();
        job.detail = Some(DetailKind::Fetched { source: None }.into());
    });
    queue.put_back("alice", "a", DetailKind::WaitingForAnswer, false);
    let ended = queue.get("alice", "a").expect("a");
    assert_eq!(
        ended.state,
        import_track_states::DONE,
        "an ended attempt stays ended"
    );
    assert_eq!(ended.detail.said().as_deref(), Some("Fetched"));
    assert_eq!(ended.attempts, 1);

    assert_eq!(queue.take_next().expect("b").key, "b");
    assert!(queue.begin_attempt("alice", "b"));
    queue.update("alice", "b", |job| {
        job.acquisition_key = Some("soulseek:b".to_string())
    });
    queue.put_back("alice", "b", DetailKind::WaitingForAnswer, true);
    assert_eq!(
        queue.get("alice", "b").expect("b").state,
        import_track_states::QUEUED
    );
    let again = queue.take_next().expect("b again");
    assert_eq!(again.key, "b");
    assert_eq!(again.attempts, 0);
    assert!(
        queue.all_by_acquisition("soulseek:b").is_empty(),
        "the end of the attempt it left cannot settle its next one"
    );
}

#[test]
fn put_back_music_db_uses_short_backoff_and_persists_wait_count() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("imports-trickle.json");
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::new(Some(path.clone()));
    queue.set_clock(clock);
    queue.add("alice", &[song("a"), song("b")]);

    let before_slot = queue.last_start_utc();
    assert_eq!(queue.take_next().expect("a").key, "a");
    assert!(queue.begin_attempt("alice", "a"));
    *now.lock() += TimeDelta::seconds(2);
    queue.put_back_music_db(
        "alice",
        "a",
        DetailKind::WaitingForAnswer,
        true,
        TrickleQueue::MUSIC_DB_BACKOFF,
    );

    let job = queue.get("alice", "a").expect("a");
    assert_eq!(job.state, import_track_states::QUEUED);
    assert_eq!(job.attempts, 0);
    assert_eq!(job.music_db_waits, 1);
    assert_eq!(
        queue.last_start_utc(),
        before_slot,
        "pre-download MusicBrainz wait restores last_start instead of burning a 5-min slot"
    );
    assert_eq!(
        queue.next_after_utc(),
        Some(*now.lock() + TrickleQueue::MUSIC_DB_BACKOFF)
    );

    // Reloading from disk preserves music_db_waits.
    let reloaded = TrickleQueue::new(Some(path));
    assert_eq!(reloaded.get("alice", "a").expect("a").music_db_waits, 1);

    // Legacy JSON without MusicDbWaits defaults to 0.
    let legacy: super::super::TrickleJob =
        serde_json::from_str(r#"{"Owner":"alice","Key":"legacy","Title":"T","Artist":"A"}"#)
            .expect("legacy json deserializes");
    assert_eq!(legacy.music_db_waits, 0);

    // retry() resets music_db_waits back to 0.
    queue.update("alice", "a", |job| {
        job.state = import_track_states::NOT_FOUND.to_string();
    });
    assert_eq!(queue.retry("alice", &["a"]), 1);
    assert_eq!(queue.get("alice", "a").expect("a").music_db_waits, 0);
}

/// Fails without the change: one person's open songs could only be read by copying every job.
#[test]
fn open_keys_are_one_persons_queued_and_running_songs() {
    let queue = TrickleQueue::default();
    queue.add("alice", [song("a"), song("b"), song("c")].iter());
    queue.add("bob", [song("d")].iter());
    queue.update("alice", "c", |job| {
        job.state = import_track_states::DONE.to_string();
    });
    let running = queue.take_next_where(|job| job.key == "b").expect("b starts");
    assert_eq!(running.key, "b");
    assert_eq!(
        queue.open_keys_of("ALICE"),
        HashSet::from(["a".to_string(), "b".to_string()])
    );
}

/// Fails without the change: counting each person's queued songs meant copying every job.
#[test]
fn queued_songs_are_counted_by_person_leaving_out_paused_people() {
    let queue = TrickleQueue::default();
    queue.add("Alice", [song("a"), song("b"), song("c")].iter());
    queue.add("bob", [song("d")].iter());
    queue.add("carol", [song("e"), song("f")].iter());
    queue.update("alice", "c", |job| {
        job.state = import_track_states::DONE.to_string();
    });
    queue.set_paused("CAROL", true);
    assert_eq!(
        queue.queued_by_owner(),
        HashMap::from([("alice".to_string(), 2), ("bob".to_string(), 1)])
    );
}

/// Fails without the change: nothing said how many songs adding them would queue, so a song not
/// found lately looked like one more to keep.
#[test]
fn keepable_songs_are_exactly_the_ones_adding_them_queues() {
    let (now, clock) = moving_clock();
    let queue = TrickleQueue::default();
    queue.set_clock(clock);
    let keys = [
        "queued", "running", "done", "skipped", "long-ago", "lately", "new", " ",
    ];
    let tracks: Vec<ImportTrack> = keys.into_iter().map(song).collect();
    queue.add("alice", tracks[..6].iter());
    queue.update("alice", "long-ago", |job| {
        job.state = import_track_states::NOT_FOUND.to_string();
    });
    *now.lock() += RETRY_NOT_FOUND_AFTER + TimeDelta::days(1);
    queue.update("alice", "lately", |job| {
        job.state = import_track_states::NOT_FOUND.to_string();
    });
    queue.update("alice", "done", |job| {
        job.state = import_track_states::DONE.to_string();
    });
    assert_eq!(queue.skip("alice", &["skipped"]), 1);
    assert!(queue.take_next_where(|job| job.key == "running").is_some());

    assert_eq!(queue.keepable_of("ALICE", keys), (2, 1));
    assert_eq!(queue.add("alice", tracks.iter()), 2, "long-ago and new");
    assert_eq!(queue.keepable_of("alice", keys), (0, 1));
}
