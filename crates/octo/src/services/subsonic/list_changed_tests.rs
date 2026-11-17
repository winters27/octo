//! The lists' `changed`: it moves when a served value of a song moves or the serve rules change,
//! never on a repeat, never back, survives a restart, and a listing forgets only Octo's own lists.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;

use super::*;
use crate::services::soulseek::ExternalIdRegistry;

fn at(minute: i64) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap() + TimeDelta::minutes(minute)
}

/// An Octo mix's id (22 characters, `og` first), numbered.
fn mix(number: u32) -> String {
    format!("og{number:020}")
}

/// A held playlist's id as Navidrome names one: 22 base-62 characters, like Octo's own, but not
/// under one of Octo's first letters.
const HELD: &str = "1roadtripaaaaaaaaaaaaa";

/// The service reading "now" from `clock`: a rule seen for the first time is stamped at the
/// clock's time.
fn changed_at(
    registry: Arc<ExternalIdRegistry>,
    path: Option<PathBuf>,
    clock: Arc<Mutex<DateTime<Utc>>>,
) -> ListChanged {
    ListChanged::new(path, registry).with_clock(Arc::new(move || *clock.lock()))
}

/// [`changed_at`] with the clock an hour before every `at` a test uses, so the rule's stamp is
/// older than every value served.
fn changed(registry: Arc<ExternalIdRegistry>) -> ListChanged {
    changed_at(registry, None, Arc::new(Mutex::new(at(-60))))
}

fn song(registry: &ExternalIdRegistry, title: &str) -> String {
    registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("A".into()),
        title: Some(title.into()),
        ..Default::default()
    })
}

fn stamp(registry: &ExternalIdRegistry, id: &str, when: DateTime<Utc>) {
    registry
        .peek(id)
        .expect("registered")
        .lock()
        .stamp_facts_changed(when);
}

#[test]
fn with_no_saved_rule_the_first_serve_gives_now() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed_at(registry, None, Arc::new(Mutex::new(at(30))));
    assert_eq!(changed.served("rows=152;r", "alice", &mix(1), at(0), &[]), at(30));
    assert_eq!(
        changed.served("rows=152;r", "alice", &mix(2), at(0), &[]),
        at(30),
        "every list, once"
    );
}

#[test]
fn a_song_stamp_moves_the_list_and_a_repeat_does_not() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry.clone());
    let id = song(&registry, "One");
    assert_eq!(
        changed.served("r", "alice", &mix(1), at(0), std::slice::from_ref(&id)),
        at(0)
    );
    stamp(&registry, &id, at(5));
    assert_eq!(
        changed.served("r", "alice", &mix(1), at(0), std::slice::from_ref(&id)),
        at(5)
    );
    assert_eq!(
        changed.served("r", "alice", &mix(1), at(0), std::slice::from_ref(&id)),
        at(5)
    );
}

#[test]
fn it_never_goes_back() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry);
    assert_eq!(changed.served("r", "alice", &mix(1), at(9), &[]), at(9));
    assert_eq!(changed.served("r", "alice", &mix(1), at(1), &[]), at(9));
}

#[test]
fn the_serve_rules_changing_moves_every_list_once() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let now = Arc::new(Mutex::new(at(30)));
    let changed = changed_at(registry, None, now.clone());
    assert_eq!(
        changed.served("prefetch=false", "alice", &mix(1), at(0), &[]),
        at(30)
    );
    *now.lock() = at(40);
    assert_eq!(
        changed.served("prefetch=true", "alice", &mix(1), at(0), &[]),
        at(40)
    );
    assert_eq!(
        changed.served("prefetch=true", "alice", &mix(2), at(0), &[]),
        at(40),
        "every list"
    );
    *now.lock() = at(50);
    assert_eq!(
        changed.served("prefetch=true", "alice", &mix(1), at(0), &[]),
        at(40),
        "once"
    );
}

#[test]
fn the_last_served_value_survives_a_restart() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("list-changed.json");
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let clock = Arc::new(Mutex::new(at(-60)));
    let first = changed_at(registry.clone(), Some(path.clone()), clock.clone());
    assert_eq!(first.served("r", "alice", &mix(1), at(9), &[]), at(9));
    first.flush();
    drop(first);
    let again = changed_at(registry, Some(path), clock);
    assert_eq!(again.served("r", "alice", &mix(1), at(1), &[]), at(9));
}

/// The rule's stamp is saved with the lists: a list first served after a restart takes the
/// stamp the rule got before it, not the time of the restart, and keeps it across another.
#[test]
fn the_rules_stamp_survives_restarts() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("list-changed.json");
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let clock = Arc::new(Mutex::new(at(30)));
    let first = changed_at(registry.clone(), Some(path.clone()), clock.clone());
    assert_eq!(first.served("rows=152;r", "alice", &mix(1), at(0), &[]), at(30));
    first.flush();
    drop(first);

    *clock.lock() = at(50);
    let second = changed_at(registry.clone(), Some(path.clone()), clock.clone());
    assert_eq!(
        second.served("rows=152;r", "alice", &mix(2), at(0), &[]),
        at(30),
        "a new list"
    );
    second.flush();
    drop(second);

    *clock.lock() = at(70);
    let third = changed_at(registry, Some(path), clock);
    assert_eq!(third.served("rows=152;r", "alice", &mix(2), at(0), &[]), at(30));
}

#[test]
fn the_file_is_written_once_per_answer_and_only_when_something_moved() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("list-changed.json");
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed_at(registry, Some(path.clone()), Arc::new(Mutex::new(at(-60))));
    // One answer serving three lists writes nothing until its flush.
    for list in [mix(1), mix(2), mix(3)] {
        changed.served("r", "alice", &list, at(9), &[]);
    }
    assert!(!path.exists());
    changed.flush();
    let written = std::fs::metadata(&path)
        .expect("written")
        .modified()
        .expect("a time");
    std::fs::remove_file(&path).expect("removed");
    // A repeat moves nothing, so its flush writes nothing.
    changed.served("r", "alice", &mix(1), at(9), &[]);
    changed.flush();
    assert!(!path.exists(), "nothing moved since {written:?}");
}

#[test]
fn a_kept_draw_raises_its_list_and_it_never_goes_back() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry);
    assert_eq!(changed.served("r", "alice", &mix(1), at(1), &[]), at(1));
    changed.raise("alice", &mix(1), at(20));
    assert_eq!(changed.served("r", "alice", &mix(1), at(1), &[]), at(20));
    changed.raise("alice", &mix(1), at(5));
    assert_eq!(changed.served("r", "alice", &mix(1), at(1), &[]), at(20));
}

/// A raise only marks what moved: the file is written by the flush that follows the kept draws'
/// write, once for many raises.
#[test]
fn raises_are_written_by_the_next_flush_once() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("list-changed.json");
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed_at(registry, Some(path.clone()), Arc::new(Mutex::new(at(-60))));
    changed.raise("alice", &mix(1), at(20));
    changed.raise("alice", &mix(2), at(20));
    assert!(!path.exists(), "nothing written by a raise");
    changed.flush();
    let written = std::fs::read_to_string(&path).expect("written once");
    assert!(
        written.contains(&mix(1)) && written.contains(&mix(2)),
        "{written}"
    );
}

#[test]
fn every_song_of_a_list_is_read_without_making_it_recent() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry.clone());
    let ids: Vec<String> = (0..1500).map(|i| song(&registry, &format!("S{i}"))).collect();
    stamp(&registry, &ids[1499], at(50));
    assert_eq!(
        changed.served("r", "alice", &mix(9), at(0), &ids),
        at(50),
        "the last song counts too"
    );
}

#[test]
fn a_users_octo_lists_they_no_longer_have_are_forgotten() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry);
    changed.served("r", "alice", &mix(1), at(9), &[]);
    changed.served("r", "alice", &mix(2), at(9), &[]);
    changed.forget_others("alice", &[mix(2)]);
    assert_eq!(changed.served("r", "alice", &mix(1), at(1), &[]), at(1));
    assert_eq!(changed.served("r", "alice", &mix(2), at(1), &[]), at(9));
}

/// A held playlist is Navidrome's, so a getPlaylists of Octo's rows (which never lists it)
/// forgets nothing of it.
#[test]
fn a_held_playlists_value_survives_a_listing() {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let changed = changed(registry);
    assert_eq!(changed.served("r", "alice", HELD, at(9), &[]), at(9));
    changed.forget_others("alice", &[mix(2)]);
    assert_eq!(changed.served("r", "alice", HELD, at(1), &[]), at(9));
}
