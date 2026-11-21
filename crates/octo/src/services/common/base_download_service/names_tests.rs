//! Who asked, kept and shown: a download's log entry names its askers only while Show who asked
//! is on, and a Review question says whether it went to someone who asked.

use std::sync::Arc;

use octo_core::fingerprint::{InconclusiveReason, VerificationResult, VerificationVerdict};
use octo_core::models::domain::Song;
use octo_core::settings::{AppSettings, LibraryActionSettings};
use parking_lot::Mutex;

use super::test_support::build;
use super::*;

fn song() -> Song {
    Song {
        artist: "Massive Attack".into(),
        title: "Teardrop".into(),
        album: "Mezzanine".into(),
        ..Default::default()
    }
}

fn show_who_asked(on: bool) -> AppSettings {
    let mut settings = AppSettings::default();
    settings.subsonic.record_requested_by = on;
    settings
}

/// The log entry and the notification are made from one value: an entry finishing while Show who
/// asked is off is saved with nobody, and stays so; on, it names everyone who asked.
#[tokio::test]
async fn a_download_finishing_while_show_who_asked_is_off_is_logged_with_nobody() {
    let askers = vec!["alice".to_string(), "bob".to_string()];
    for (on, expected) in [(false, None), (true, Some(askers.clone()))] {
        let root = tempfile::tempdir().expect("a temp dir");
        let harness = build(
            root.path(),
            show_who_asked(on),
            None,
            None,
            DownloadServices::default(),
        );
        let file = root.path().join("a.flac").to_string_lossy().into_owned();
        harness
            .service
            .record_history(
                &song(),
                &file,
                true,
                Some("Soulseek"),
                Some(askers.as_slice()),
                None,
            )
            .await;
        let entries = harness.history.get_recent(10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].requested_by, expected, "Show who asked {on}");
    }
}

/// Every question a download asks: the person it went to, and whether they asked for it.
#[derive(Default)]
struct Questions(Mutex<Vec<(String, bool)>>);

impl ReviewQueue for Questions {
    fn add_review(&self, owner: &str, _: &str, _: &Song, _: &VerificationResult, asker: bool) -> bool {
        self.0.lock().push((owner.to_string(), asker));
        true
    }
}

/// With Show who asked off, a download a person on the allowlist asked for asks only them, marked
/// as theirs; one nobody on it asked for asks everyone on it, marked not.
#[tokio::test]
async fn a_review_goes_to_the_asker_marked_as_theirs_and_else_to_the_allowlist_marked_not() {
    let root = tempfile::tempdir().expect("a temp dir");
    let questions = Arc::new(Questions::default());
    let mut settings = show_who_asked(false);
    settings.library_actions = LibraryActionSettings {
        enabled: true,
        review_enabled: true,
        allowed_users: vec!["alice".into(), "bob".into()],
        ..Default::default()
    };
    let harness = build(
        root.path(),
        settings,
        None,
        None,
        DownloadServices {
            review_queue: Some(questions.clone() as Arc<dyn ReviewQueue>),
            ..Default::default()
        },
    );
    let mut asked = song();
    asked.verification = Some(Box::new(VerificationResult {
        verdict: VerificationVerdict::Inconclusive,
        reason: InconclusiveReason::NoEntry,
        ..Default::default()
    }));

    harness
        .service
        .ask_for_review(&asked, "/music/a.flac", Some(&["alice".to_string()][..]));
    harness
        .service
        .ask_for_review(&asked, "/music/b.flac", Some(&["carol".to_string()][..]));
    harness.service.ask_for_review(&asked, "/music/c.flac", None);

    let said = |owner: &str, asker: bool| (owner.to_string(), asker);
    assert_eq!(
        *questions.0.lock(),
        [
            said("alice", true),
            said("alice", false),
            said("bob", false),
            said("alice", false),
            said("bob", false),
        ]
    );
}
