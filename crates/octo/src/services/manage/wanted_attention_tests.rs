//! Wanted's failures as Needs attention reads them.

use octo_core::settings::AppSettings;

use super::attention::words;
use super::wanted::{FailureNote, WantedError};
use super::wanted_attention::*;
use crate::app::AppState;

#[test]
fn a_failure_keeps_every_part_needs_attention_shows() {
    let row = row_of(FailureNote {
        user: "sam".into(),
        key: "imp:job-1".into(),
        import: true,
        title: "Alien Superstar".into(),
        artist: "Beyonce".into(),
        album: "RENAISSANCE".into(),
        why: "No source had this song.".into(),
        at_ms: 42,
    });
    assert_eq!(
        (row.user.as_str(), row.key.as_str(), row.import),
        ("sam", "imp:job-1", true)
    );
    assert_eq!(
        (row.title.as_str(), row.why.as_str(), row.at_ms),
        ("Alien Superstar", "No source had this song.", 42)
    );
}

#[test]
fn refusals_carry_wanteds_words() {
    assert_eq!(refusal_of(WantedError::NotFound).code, 70);
    assert_eq!(
        refusal_of(WantedError::Changed).code,
        70,
        "a gone item reads as changed in Needs attention too"
    );
    let refused = refusal_of(WantedError::Refused(
        "Asking for copies is off for this account.".into(),
    ));
    assert_eq!(refused.words, "Asking for copies is off for this account.");
    assert_eq!(started_words(false), RETRY_STARTED);
    assert_eq!(started_words(true), LOOKING_AGAIN);
}

#[test]
fn failures_that_cannot_be_read_answer_try_again() {
    let refused = failure_rows(Err(WantedError::Store)).expect_err("a failed read is not an empty list");
    assert_eq!(refused.words, words::TRY_AGAIN);
    assert!(
        failure_rows(Ok(Vec::new()))
            .expect("an empty list reads")
            .is_empty()
    );
}

#[test]
fn the_server_registers_wanteds_failures() {
    let state = AppState::for_tests(AppSettings::default());
    assert!(
        state.attention.failure_source().is_none(),
        "the test builder wires nothing"
    );
    wire(&state);
    assert!(state.attention.failure_source().is_some());
}
