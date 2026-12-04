//! Held files judged by their folder's token: stamping, merging, parking and the store's side of the watchdog.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{TimeZone, Utc};
use octo_core::fingerprint::heart_gate::WaitingFor;
use parking_lot::Mutex;

use super::{FOLDER_LINE, HeldAcquisition, HeldKind, SoulseekHoldStore, held_root};
use crate::services::common::folder_token::{self, FileState, MarkerRead};

fn record(id: &str, files: &[&Path]) -> HeldAcquisition {
    HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: id.into(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc.with_ymd_and_hms(2026, 12, 4, 12, 0, 0).unwrap(),
        held_files: files
            .iter()
            .map(|file| file.to_string_lossy().into_owned())
            .collect(),
        ..Default::default()
    }
}

/// A held file under `root`'s hold folder for `id`, written.
fn held_file(root: &Path, id: &str, name: &str) -> PathBuf {
    let folder = root.join(format!("Track_soulseek_{id}"));
    std::fs::create_dir_all(&folder).expect("a folder");
    let file = folder.join(folder_token::unique_name(name));
    std::fs::write(&file, b"x").expect("written");
    file
}

/// Hides `music` behind an empty folder of the same name, as an unmounted share looks; answers where it went.
fn hide(music: &Path) -> PathBuf {
    let away = music.with_extension("away");
    std::fs::rename(music, &away).expect("hidden");
    std::fs::create_dir_all(music).expect("a bare mount point");
    away
}

fn show(music: &Path, away: &Path) {
    std::fs::remove_dir_all(music).expect("the bare folder gone");
    std::fs::rename(away, music).expect("shown");
}

#[test]
fn a_held_file_is_stamped_with_its_folders_token_and_the_token_round_trips() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("soulseek-holds.json");
    let root = held_root(&dir.path().join("music"));
    let file = held_file(&root, "a", "a.flac");
    let store = SoulseekHoldStore::new(Some(&path));
    let held = store.hold(record("a", &[&file]));
    store.stamp_now();
    let MarkerRead::Token(token) = folder_token::read_marker_now(&root) else {
        panic!("no marker minted");
    };
    let stamped = store.get(&held.key()).expect("held");
    assert_eq!(stamped.file_tokens.get(&*file.to_string_lossy()), Some(&token));
    assert!(
        std::fs::read_to_string(&path)
            .expect("written")
            .contains("\"FileTokens\"")
    );
    drop(store);
    let reopened = SoulseekHoldStore::new(Some(&path));
    assert_eq!(
        reopened.get(&held.key()).expect("held").file_tokens,
        stamped.file_tokens
    );
}

#[test]
fn a_hold_again_of_the_same_song_keeps_its_files_token() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(&dir.path().join("music"));
    let file = held_file(&root, "a", "a.flac");
    let store = SoulseekHoldStore::new(None::<PathBuf>);
    store.hold(record("a", &[&file]));
    store.stamp_now();
    let first = store.snapshot()[0].file_tokens.clone();
    assert_eq!(first.len(), 1);
    let again = store.hold(HeldAcquisition {
        waiting_for: Some(WaitingFor::SoundUnread),
        ..record("a", &[&file])
    });
    assert_eq!(again.file_tokens, first);
}

#[test]
fn a_file_that_leaves_a_hold_takes_its_token_with_it() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(&dir.path().join("music"));
    let (one, two) = (
        held_file(&root, "a", "one.flac"),
        held_file(&root, "a", "two.flac"),
    );
    let store = SoulseekHoldStore::new(None::<PathBuf>);
    let held = store.hold(record("a", &[&one, &two]));
    store.stamp_now();
    let kept = store
        .update(&held.key(), |record| {
            record.held_files.retain(|file| *file != *two.to_string_lossy())
        })
        .expect("held");
    assert_eq!(
        kept.file_tokens.keys().collect::<Vec<_>>(),
        vec![&*one.to_string_lossy()]
    );
}

/// T3, the store's side: a start with the share hidden sweeps nothing and tells nothing; back, the file is told.
#[tokio::test]
async fn a_hidden_share_is_neither_swept_nor_told_until_it_is_back() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("soulseek-holds.json");
    let music = dir.path().join("music");
    let root = held_root(&music);
    let file = held_file(&root, "a", "a.flac");
    let store = SoulseekHoldStore::new(Some(&path));
    let held = store.hold(record("a", &[&file]));
    store.stamp_now();
    drop(store);

    let away = hide(&music);
    let restarted = SoulseekHoldStore::new(Some(&path));
    assert_eq!(restarted.sweep_unnamed(&root), 0);
    let record = restarted.get(&held.key()).expect("held");
    let told = restarted.tell_async(&record).await;
    assert_eq!(told[0].1.state, FileState::CannotTell);
    show(&music, &away);
    let told = restarted.tell_async(&record).await;
    assert_eq!(told[0].1.state, FileState::Present);
    assert!(file.is_file());
}

/// T20: the store's lock is never held while a tell waits on a hung folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_returns_while_a_tell_waits_on_a_hung_folder() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(&dir.path().join("music"));
    let file = held_file(&root, "a", "a.flac");
    let store = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let held = store.hold(record("a", &[&file]));
    let (release, waiting) = std::sync::mpsc::channel::<()>();
    let waiting = Mutex::new(waiting);
    let entered = Arc::new(AtomicUsize::new(0));
    let seen = entered.clone();
    *store.proof().before_read.lock() = Some(Arc::new(move |_: &Path| {
        seen.fetch_add(1, Ordering::SeqCst);
        let _ = waiting.lock().recv();
    }));
    let telling = tokio::spawn({
        let store = store.clone();
        async move { store.tell_async(&held).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while entered.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the tell reached the folder");
    assert_eq!(store.snapshot().len(), 1);
    let _ = release.send(());
    let _ = telling.await;
}

/// T28: tells stuck on a hung folder never hold up the runtime: a timer still fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eight_tells_on_a_hung_folder_leave_the_runtime_free() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(&dir.path().join("music"));
    let file = held_file(&root, "a", "a.flac");
    let store = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let held = store.hold(record("a", &[&file]));
    let (release, waiting) = std::sync::mpsc::channel::<()>();
    let waiting = Mutex::new(waiting);
    *store.proof().before_read.lock() = Some(Arc::new(move |_: &Path| {
        let _ = waiting.lock().recv();
    }));
    let tells: Vec<_> = (0..8)
        .map(|_| {
            let (store, held) = (store.clone(), held.clone());
            tokio::spawn(async move { store.tell_async(&held).await })
        })
        .collect();
    let fired = Arc::new(AtomicBool::new(false));
    let timer = tokio::spawn({
        let fired = fired.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            fired.store(true, Ordering::SeqCst);
        }
    });
    tokio::time::timeout(Duration::from_secs(5), timer)
        .await
        .expect("the timer ran while the tells waited")
        .expect("the timer");
    assert!(fired.load(Ordering::SeqCst));
    drop(release);
    for tell in tells {
        let _ = tell.await;
    }
}

/// Parking: the row says why, the wake runs the hold by its key then and puts its line back.
#[tokio::test]
async fn a_parked_hold_wakes_through_the_hook_once_its_folder_is_back() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let music = dir.path().join("music");
    let root = held_root(&music);
    let file = held_file(&root, "a", "a.flac");
    let store = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    store.proof().set_times(folder_token::ProofTimes {
        check_within: Duration::from_secs(5),
        retry_every: Duration::from_millis(10),
    });
    let held = store.hold(HeldAcquisition {
        line: Some("Checking the sound".into()),
        ..record("a", &[&file])
    });
    store.stamp_now();
    let away = hide(&music);
    store.park_folder_wait(&held.base_key());
    assert_eq!(
        store.get(&held.key()).expect("held").line.as_deref(),
        Some(FOLDER_LINE)
    );
    let woke: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = woke.clone();
    store.set_wake(Arc::new(move |key: &str| seen.lock().push(key.to_string())));
    show(&music, &away);
    tokio::time::timeout(Duration::from_secs(5), async {
        while woke.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("woken");
    assert_eq!(*woke.lock(), vec![held.key()]);
    assert_eq!(
        store.get(&held.key()).expect("held").line.as_deref(),
        Some("Checking the sound")
    );
    assert!(store.proof().parked().is_empty());
}

/// T18: a parked hold whose key changes through `update` (what it waits for changes) still wakes, by its new key.
#[tokio::test]
async fn a_parked_hold_whose_key_changes_wakes_by_its_new_key() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let music = dir.path().join("music");
    let root = held_root(&music);
    let file = held_file(&root, "a", "a.flac");
    let store = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    store.proof().set_times(folder_token::ProofTimes {
        check_within: Duration::from_secs(5),
        retry_every: Duration::from_millis(10),
    });
    let held = store.hold(HeldAcquisition {
        waiting_for: Some(WaitingFor::NotYetProven),
        ..record("a", &[&file])
    });
    store.stamp_now();
    let away = hide(&music);
    store.park_folder_wait(&held.base_key());
    let moved = store
        .update(&held.key(), |record| {
            record.waiting_for = Some(WaitingFor::SoundUnread)
        })
        .expect("held");
    assert_ne!(moved.key(), held.key());
    let woke: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = woke.clone();
    store.set_wake(Arc::new(move |key: &str| seen.lock().push(key.to_string())));
    show(&music, &away);
    tokio::time::timeout(Duration::from_secs(5), async {
        while woke.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("woken");
    assert_eq!(*woke.lock(), vec![moved.key()]);
}

/// While no hook is set the waiter stays parked; setting it wakes what can be told.
#[tokio::test]
async fn a_hold_parked_before_the_hook_is_set_wakes_when_it_is() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = held_root(&dir.path().join("music"));
    let file = held_file(&root, "a", "a.flac");
    let store = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let held = store.hold(record("a", &[&file]));
    store.stamp_now();
    store.park_folder_wait(&held.base_key());
    let woke = Arc::new(AtomicBool::new(false));
    let seen = woke.clone();
    store.set_wake(Arc::new(move |_: &str| seen.store(true, Ordering::SeqCst)));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !woke.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("woken once the hook was set");
}
