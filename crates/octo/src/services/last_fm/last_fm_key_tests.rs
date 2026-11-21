//! The record of what Last.fm takes: how an answer is read, per-method and whole-key marks, the
//! send-number rule, a changed key, saving and loading, and when the probe falls due.

use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::{AppSettings, LastFmSettings, SettingsStore};

use super::*;

fn settings(key: &str) -> Arc<SettingsStore> {
    Arc::new(SettingsStore::for_tests(AppSettings {
        last_fm: LastFmSettings {
            api_key: key.to_string(),
            ..Default::default()
        },
        ..Default::default()
    }))
}

fn answer(status: u16, body: &str) -> HttpAnswer {
    HttpAnswer {
        status: reqwest::StatusCode::from_u16(status).expect("a status"),
        body: bytes::Bytes::from(body.to_string()),
        retry_after: None,
    }
}

#[test]
fn only_last_fms_own_json_is_read_as_a_verdict() {
    assert_eq!(
        classify(&answer(200, r#"{"track":{"name":"Believe"}}"#)),
        KeyVerdict::Clean
    );
    assert_eq!(
        classify(&answer(403, r#"{"error":10,"message":"Invalid API key"}"#)),
        KeyVerdict::Refused(10)
    );
    assert_eq!(
        classify(&answer(403, r#"{"error":"26","message":"Suspended"}"#)),
        KeyVerdict::Refused(26)
    );
    assert_eq!(
        classify(&answer(400, r#"{"error":27,"message":"Deprecated"}"#)),
        KeyVerdict::Refused(27)
    );
    // An item Last.fm does not know is an answer: the key was taken.
    assert_eq!(
        classify(&answer(404, r#"{"error":6,"message":"Track not found"}"#)),
        KeyVerdict::Clean
    );
    // Try again later, a page that is not Last.fm's, a bare status: no verdict.
    assert_eq!(
        classify(&answer(503, r#"{"error":16,"message":"Try again"}"#)),
        KeyVerdict::NoAnswer
    );
    assert_eq!(
        classify(&answer(403, "<html>Forbidden</html>")),
        KeyVerdict::NoAnswer
    );
    assert_eq!(
        classify(&answer(200, "<html>Sign in to the wifi</html>")),
        KeyVerdict::NoAnswer
    );
    assert_eq!(classify(&answer(403, "")), KeyVerdict::NoAnswer);
    assert_eq!(classify(&answer(500, "{}")), KeyVerdict::NoAnswer);
}

#[test]
fn a_whole_key_refusal_stops_every_method_and_a_method_refusal_only_its_own() {
    let record = LastFmKey::new(settings("key"));
    assert!(record.usable("track.search"));

    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(27));
    assert!(!record.usable("artist.getsimilar"));
    assert!(record.usable("track.search"));
    assert!(record.refused());
    assert!(!record.refused_whole());

    let seq = record.begin();
    record.note("key", "track.search", seq, KeyVerdict::Refused(10));
    assert!(!record.usable("track.search"));
    assert!(!record.usable("tag.gettoptracks"));
    assert!(record.refused_whole());
}

#[test]
fn an_older_answer_never_undoes_a_newer_one() {
    let record = LastFmKey::new(settings("key"));
    let old = record.begin();
    let new = record.begin();
    // The newer refusal lands first; the older clean answer arrives late and changes nothing.
    record.note("key", "track.search", new, KeyVerdict::Refused(10));
    record.note("key", "track.search", old, KeyVerdict::Clean);
    assert!(record.refused_whole());

    // A newer clean answer clears; a late refusal sent before it does not mark again.
    let stale = record.begin();
    let clean = record.begin();
    record.note("key", "track.search", clean, KeyVerdict::Clean);
    assert!(!record.refused());
    record.note("key", "track.search", stale, KeyVerdict::Refused(10));
    assert!(!record.refused());
    // No answer is no verdict.
    let seq = record.begin();
    record.note("key", "track.search", seq, KeyVerdict::NoAnswer);
    assert!(!record.refused());
}

#[test]
fn a_new_key_is_asked_at_once_and_the_old_one_keeps_its_marks() {
    let store = settings("old");
    let record = LastFmKey::new(Arc::clone(&store));
    let seq = record.begin();
    record.note("old", "track.search", seq, KeyVerdict::Refused(10));
    assert!(record.refused());

    let mut changed = store.current().as_ref().clone();
    changed.last_fm.api_key = "new".into();
    store.set(changed.clone());
    assert!(record.usable("track.search"));
    assert!(!record.refused());

    changed.last_fm.api_key = "old".into();
    store.set(changed);
    assert!(record.refused());

    let mut cleared = store.current().as_ref().clone();
    cleared.last_fm.api_key = String::new();
    store.set(cleared);
    assert!(!record.usable("track.search"));
    assert!(!record.refused());
}

#[test]
fn refused_marks_survive_a_restart_and_a_clean_answer_still_clears_them() {
    let folder = tempfile::tempdir().expect("a temp dir");
    let path = folder.path().join("lastfm-key.json");
    let record = LastFmKey::new(settings("key"));
    record.persist_to(path.clone());
    for _ in 0..50 {
        record.begin();
    }
    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(27));
    let text = std::fs::read_to_string(&path).expect("saved");
    assert!(!text.contains("\"key\""), "the key itself is never saved: {text}");

    // A new process: the mark is back, and its send-number counter starts again below the old
    // one, yet the first clean answer clears it.
    let restarted = LastFmKey::new(settings("key"));
    restarted.persist_to(path.clone());
    assert!(!restarted.usable("artist.getsimilar"));
    assert!(restarted.usable("track.search"));
    let seq = restarted.begin();
    restarted.note("key", "artist.getsimilar", seq, KeyVerdict::Clean);
    assert!(restarted.usable("artist.getsimilar"));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("saved")).expect("json");
    assert_eq!(saved["Keys"], serde_json::json!({}));
}

#[test]
fn an_unreadable_saved_file_starts_with_no_marks() {
    let folder = tempfile::tempdir().expect("a temp dir");
    let path = folder.path().join("lastfm-key.json");
    std::fs::write(&path, "not json").expect("written");
    let record = LastFmKey::new(settings("key"));
    record.persist_to(path);
    assert!(record.usable("track.search"));
}

/// A method's probe answered with a whole-key refusal: the method's own mark is not asked again
/// at once (it would only get the key's refusal again), and an answer resets the no-answer wait.
#[tokio::test(start_paused = true)]
async fn a_whole_key_refusal_holds_back_every_method_until_it_clears() {
    let record = LastFmKey::new(settings("key"));
    record.set_recheck(Duration::from_secs(600));
    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(27));
    tokio::time::advance(Duration::from_secs(601)).await;
    assert_eq!(record.due().0, ["artist.getsimilar"]);

    // The probe for that method meets a refusal of the whole key.
    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(26));
    record.probe_answered();
    assert!(record.due().0.is_empty(), "nothing is asked again at once");
    tokio::time::advance(Duration::from_secs(601)).await;
    assert_eq!(record.due().0, [WHOLE_KEY]);

    // The key works again: the method's own mark is asked next.
    let seq = record.begin();
    record.note("key", WHOLE_KEY, seq, KeyVerdict::Clean);
    assert_eq!(record.due().0, ["artist.getsimilar"]);
}

#[tokio::test(start_paused = true)]
async fn a_mark_falls_due_one_interval_after_it_was_set() {
    let record = LastFmKey::new(settings("key"));
    record.set_recheck(Duration::from_secs(600));
    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(27));
    let (due, next) = record.due();
    assert!(due.is_empty());
    assert!(next.is_some());

    tokio::time::advance(Duration::from_secs(601)).await;
    let (due, _) = record.due();
    assert_eq!(due, ["artist.getsimilar"]);

    // A probe that got no answer waits a minute, then twice as long, up to the interval.
    record.probe_unanswered();
    assert!(record.due().0.is_empty());
    tokio::time::advance(Duration::from_secs(61)).await;
    assert_eq!(record.due().0, ["artist.getsimilar"]);
    record.probe_unanswered();
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(record.due().0.is_empty());
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(record.due().0, ["artist.getsimilar"]);
}

#[test]
fn while_the_whole_key_is_refused_it_alone_is_probed() {
    let record = LastFmKey::new(settings("key"));
    record.set_recheck(Duration::ZERO);
    let seq = record.begin();
    record.note("key", "artist.getsimilar", seq, KeyVerdict::Refused(27));
    let seq = record.begin();
    record.note("key", "track.search", seq, KeyVerdict::Refused(26));
    assert_eq!(record.due().0, [WHOLE_KEY]);
}

#[test]
fn the_key_and_method_are_read_from_the_request_url() {
    let url = "https://x/2.0/?method=track.getInfo&api_key=abc&format=json";
    assert_eq!(query_value(url, "api_key"), Some("abc"));
    assert_eq!(method_of(url).as_deref(), Some("track.getinfo"));
    assert_eq!(query_value("https://x/2.0/?method=a", "api_key"), None);
    assert_eq!(method_of("https://x/2.0/"), None);
}
