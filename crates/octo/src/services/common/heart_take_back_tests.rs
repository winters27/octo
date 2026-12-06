//! The heart book: its runs, marks and arrival numbers, the cleaner's channel, and the test seams
//! every other take-back test waits on.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::panic::{AssertUnwindSafe, catch_unwind};

use tokio::sync::mpsc::error::TryRecvError;

use super::*;

const SONG: &str = "soulseek:help";

fn pair(person: &str) -> Pair {
    (SONG.to_string(), person.to_string())
}

fn mark(n: u64, who: &str) -> Mark {
    Mark {
        n,
        provider: "soulseek".into(),
        external_id: "help".into(),
        who: who.into(),
    }
}

#[test]
fn a_pair_is_the_songs_row_key_and_the_trimmed_lower_case_name() {
    assert_eq!(pair_of("soulseek", "help", " Alice "), Some(pair("alice")));
    assert_eq!(pair_of("soulseek", " ", "alice"), None);
    assert_eq!(pair_of("soulseek", "help", "  "), None);
    assert_eq!(names([" Alice", "alice", "", "Bob "]), ["alice", "bob"]);
}

#[test]
fn a_run_lists_its_people_for_its_song_until_it_drops() {
    let book = HeartBook::new();
    let run = book.wrap(book.lock().register(SONG, names(["Alice", "bob"])));
    assert!(book.lock().lists(&pair("alice")));
    assert!(book.lock().lists(&pair("bob")));
    assert!(
        !book
            .lock()
            .lists(&("soulseek:yesterday".to_string(), "alice".to_string())),
        "only its own song"
    );
    assert_eq!(*book.seams.live.borrow(), 0);

    drop(run);
    assert!(!book.lock().lists(&pair("alice")));
    assert!(!book.lock().lists(&pair("bob")));
    assert_eq!(*book.seams.live.borrow(), 1, "a dropped run counts itself");
}

/// A dropped run sends the cleaner each person it listed who is marked and whom no other live run
/// lists, and only then counts itself on `live`.
#[test]
fn a_dropped_run_sends_only_its_marked_pairs_no_other_run_lists_and_counts_itself() {
    let book = HeartBook::new();
    let (sender, mut cleaner) = tokio::sync::mpsc::unbounded_channel();
    assert!(book.cleaner.set(sender).is_ok());
    let three = book.wrap(book.lock().register(SONG, names(["alice", "bob", "carol"])));
    let _bob = book.wrap(book.lock().register(SONG, names(["bob"])));
    {
        let mut state = book.lock();
        state.set_mark(pair("alice"), mark(1, "alice"));
        state.set_mark(pair("bob"), mark(1, "bob"));
    }

    drop(three);
    match cleaner.try_recv() {
        Ok(Clean::Pair(sent)) => assert_eq!(sent, pair("alice")),
        _ => panic!("alice's pair was sent"),
    }
    assert!(
        matches!(cleaner.try_recv(), Err(TryRecvError::Empty)),
        "bob is still listed by his own run, and carol is not marked"
    );
    assert_eq!(*book.seams.live.borrow(), 1);
}

#[test]
fn a_star_is_noted_only_while_an_unstar_of_its_song_is_open() {
    let book = HeartBook::new();
    book.lock().note_star(&pair("alice"), 5);
    assert!(
        !book.lock().starred_after(&pair("alice"), 0),
        "no unstar was open"
    );

    let first = book.arrive_unstar(vec![SONG.to_string()]);
    let second = book.arrive_unstar(vec![SONG.to_string()]);
    assert_eq!((first.n, second.n), (1, 2));
    book.lock().note_star(&pair("alice"), 7);
    book.lock().note_star(&pair("alice"), 6);
    assert!(
        book.lock().starred_after(&pair("alice"), 6),
        "the newest star is kept"
    );
    assert!(!book.lock().starred_after(&pair("alice"), 7));
    assert!(!book.lock().starred_after(&pair("bob"), 0));

    drop(first);
    assert!(
        book.lock().starred_after(&pair("alice"), 6),
        "an unstar of the song is still open"
    );
    drop(second);
    assert!(
        !book.lock().starred_after(&pair("alice"), 0),
        "forgotten at none open"
    );
    book.lock().note_star(&pair("alice"), 9);
    assert!(!book.lock().starred_after(&pair("alice"), 0));
}

#[test]
fn a_marks_number_is_only_ever_raised() {
    let book = HeartBook::new();
    let mut state = book.lock();
    state.raise_mark(&pair("alice"), 4);
    assert!(state.marks.is_empty(), "no mark, nothing raised");
    state.set_mark(pair("alice"), mark(5, "alice"));
    state.set_mark(pair("alice"), mark(3, "alice"));
    assert_eq!(state.marks[&pair("alice")].n, 5);
    state.raise_mark(&pair("alice"), 2);
    assert_eq!(state.marks[&pair("alice")].n, 5);
    state.raise_mark(&pair("alice"), 8);
    assert_eq!(state.marks[&pair("alice")].n, 8);
}

#[test]
fn a_marked_run_drops_quietly_with_no_cleaner() {
    let book = HeartBook::new();
    let run = book.wrap(book.lock().register(SONG, names(["alice"])));
    book.lock().set_mark(pair("alice"), mark(1, "alice"));
    drop(run);
    assert_eq!(*book.seams.live.borrow(), 1);
    assert!(
        book.lock().marks.contains_key(&pair("alice")),
        "nothing ran a cleanup"
    );
}

#[test]
fn the_lock_taken_again_on_one_thread_panics_and_stays_usable_after_a_caught_panic() {
    let book = HeartBook::new();
    let held = book.lock();
    let again = catch_unwind(AssertUnwindSafe(|| drop(book.lock())));
    let message = again.expect_err("a nested take panics");
    assert!(
        message
            .downcast_ref::<String>()
            .is_some_and(|text| text.contains("taken again on the same thread")),
        "the depth check says why"
    );
    drop(held);

    let inside = catch_unwind(AssertUnwindSafe(|| {
        let _state = book.lock();
        if std::hint::black_box(true) {
            panic!("a panic while the lock is held");
        }
    }));
    assert!(inside.is_err());
    assert!(
        !book.lock().lists(&pair("alice")),
        "the lock is taken again after both panics"
    );
}

#[tokio::test]
async fn taking_the_lock_while_another_thread_holds_it_counts_a_contention() {
    let book = HeartBook::new();
    let (held, holding) = std::sync::mpsc::sync_channel(1);
    let (go, waiting) = std::sync::mpsc::sync_channel::<()>(1);
    let holder = {
        let book = Arc::clone(&book);
        std::thread::spawn(move || {
            let _state = book.lock();
            held.send(()).expect("the test waits for it");
            waiting.recv_timeout(TEST_WAIT).expect("let go");
        })
    };
    holding.recv_timeout(TEST_WAIT).expect("the lock is held");
    assert_eq!(*book.seams.contended.borrow(), 0);

    let taker = {
        let book = Arc::clone(&book);
        std::thread::spawn(move || drop(book.lock()))
    };
    book.wait_contended(1).await;
    go.send(()).expect("the holder waits");
    holder.join().expect("the holder ended");
    taker.join().expect("the taker got the lock");
    assert_eq!(*book.seams.contended.borrow(), 1);
}

#[tokio::test]
async fn quiet_waits_for_the_pairs_last_run_and_settle_with_no_cleaner_answers_at_once() {
    let book = HeartBook::new();
    book.settle().await;
    let first = book.wrap(book.lock().register(SONG, names(["alice"])));
    let second = book.wrap(book.lock().register(SONG, names(["alice"])));
    let _bob = book.wrap(book.lock().register(SONG, names(["bob"])));

    let quiet = book.quiet("soulseek", "help", "alice");
    tokio::pin!(quiet);
    assert!(futures::poll!(quiet.as_mut()).is_pending());
    drop(first);
    assert!(
        futures::poll!(quiet.as_mut()).is_pending(),
        "her second run is still live"
    );
    drop(second);
    quiet.await;
    assert!(!book.lock().lists(&pair("alice")));
    assert!(
        book.lock().lists(&pair("bob")),
        "another person's run is not waited for"
    );
}
