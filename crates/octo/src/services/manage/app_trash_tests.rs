//! The Family members' trash under a real gate: what it lists, Restore and Empty.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_core::settings::{AppSettings, LibraryAction, SettingsStore};

use super::app_trash::{Listed, emptied, empty, list, listed_rows, note_of, purge, restore};
use super::runs::words;
use crate::services::gate::gated_fs::PassSet;
use crate::services::gate::{GateCancel, PointOneOutcome, TargetSet, TestGate};
use crate::services::library::{
    LibraryActionEntry, LibraryActionQuarantine, PathSource, ResolvedSongFile, StoredActionState,
};

/// An applied history row of `action` naming trash file `trash`.
fn applied(action: LibraryAction, trash: &str, revealed: Option<&str>) -> LibraryActionEntry {
    LibraryActionEntry {
        action,
        quarantine_path: Some(trash.to_string()),
        state: StoredActionState::Applied,
        dry_run: false,
        revealed_path: revealed.map(str::to_string),
        ..LibraryActionEntry::default()
    }
}

fn sorted(mut paths: Vec<String>) -> Vec<String> {
    paths.sort_unstable();
    paths
}

struct Rig {
    _dir: tempfile::TempDir,
    members: String,
    gate: octo_gate_ticket::Guarded<TestGate>,
    quarantine: LibraryActionQuarantine,
}

impl Rig {
    fn new() -> Rig {
        let dir = tempfile::tempdir().expect("temp dir");
        let music = dir.path().join("music");
        let members = dir.path().join("members");
        std::fs::create_dir_all(&music).expect("music");
        std::fs::create_dir_all(&members).expect("members");
        let gate = TestGate::new(&music, &members);
        let quarantine =
            LibraryActionQuarantine::new(Arc::new(SettingsStore::for_tests(AppSettings::default())));
        Rig {
            members: members.to_string_lossy().into_owned(),
            _dir: dir,
            gate,
            quarantine,
        }
    }

    async fn passes(&self) -> PassSet {
        let mut unlocked = self.gate.mint_unlocked();
        match self
            .gate
            .gate
            .point_one(&mut unlocked, TargetSet::both(), &GateCancel::none())
            .await
        {
            PointOneOutcome::Pass(pass) => pass.into_passes(),
            other => panic!("expected passes, got {other:?}"),
        }
    }

    fn put(&self, rel: &str, bytes: usize) -> PathBuf {
        let path = Path::new(&self.members).join(rel);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("folders");
        std::fs::write(&path, vec![7u8; bytes]).expect("written");
        path
    }

    /// Sends the file at `rel` to the members' trash as `by`, with `action_id` when an app
    /// action did. Answers its trash path.
    fn trash(&self, passes: &PassSet, rel: &str, by: &str, action_id: Option<&str>) -> String {
        let path = Path::new(&self.members).join(rel);
        let size = std::fs::metadata(&path).expect("there").len() as i64;
        let file = ResolvedSongFile {
            navidrome_id: String::new(),
            absolute_path: path.to_string_lossy().into_owned(),
            size_bytes: size,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            suffix: "flac".to_string(),
            duration_seconds: None,
            source: PathSource::LocalMappings,
            album_artist: None,
            raw_path: None,
            library_id: None,
        };
        let moved = self
            .quarantine
            .move_file_with_sidecars_with_pass(
                passes,
                &file,
                &self.members,
                LibraryAction::Delete,
                by,
                true,
                action_id,
            )
            .expect("moves");
        assert!(moved.moved, "{:?}", moved.error);
        moved.quarantine_path.expect("a trash path")
    }
}

#[tokio::test]
async fn a_note_whose_row_is_past_the_end_of_the_apps_trash_list_shows_here() {
    let rig = Rig::new();
    let passes = rig.passes().await;
    rig.put("alice/B/new.flac", 11);
    rig.put("alice/B/old.flac", 12);
    let new = rig.trash(&passes, "alice/B/new.flac", "alice", Some("act-new"));
    let old = rig.trash(&passes, "alice/B/old.flac", "alice", Some("act-old"));
    let rows = [
        LibraryActionEntry {
            key: "k-new".to_string(),
            ..applied(LibraryAction::Delete, &new, None)
        },
        LibraryActionEntry {
            key: "k-old".to_string(),
            ..applied(LibraryAction::Delete, &old, None)
        },
    ];
    // The apps' list stopped before the older row, so only k-new is shown there.
    let shown: std::collections::HashSet<String> = ["k-new".to_string()].into();
    let history = listed_rows(&rows, Some(&shown));
    assert_eq!(
        history,
        vec![Listed {
            trash_path: new.clone(),
            revealed: None
        }]
    );
    let listed = list(&passes, &rig.quarantine, &rig.members, &history).expect("lists");
    let paths: Vec<String> = listed.iter().map(|entry| entry.trash_path.clone()).collect();
    assert_eq!(
        paths,
        vec![old],
        "the row the capped list leaves out hands its note to this list"
    );
}

#[tokio::test]
async fn every_family_trash_note_shows_in_one_list_and_restore_puts_one_back() {
    let rig = Rig::new();
    let passes = rig.passes().await;
    let one = rig.put(".pool/A/one.flac", 11);
    rig.put(".pool/A/two.flac", 12);
    rig.put("alice/B/kept.flac", 13);
    rig.put("alice/B/aged.flac", 14);
    rig.put("alice/B/swapped.flac", 15);
    let first = rig.trash(&passes, ".pool/A/one.flac", "family", None);
    let second = rig.trash(&passes, ".pool/A/two.flac", "family", None);
    let kept = rig.trash(&passes, "alice/B/kept.flac", "alice", Some("act-1"));
    let aged = rig.trash(&passes, "alice/B/aged.flac", "alice", Some("act-2"));
    let swapped = rig.trash(&passes, "alice/B/swapped.flac", "alice", Some("act-3"));
    // act-1's row is still in the history; act-2's row aged out; act-3 is a replacement whose new
    // file is gone, so library_edits.trash() leaves its row out.
    let gone_new = format!("{}/alice/B/swapped (new).flac", rig.members);
    let history = listed_rows(
        &[
            applied(LibraryAction::Delete, &kept, None),
            applied(LibraryAction::BetterQuality, &swapped, Some(&gone_new)),
        ],
        None,
    );
    assert_eq!(
        history,
        vec![
            Listed {
                trash_path: kept.clone(),
                revealed: None
            },
            Listed {
                trash_path: swapped.clone(),
                revealed: Some(gone_new.clone())
            },
        ]
    );

    let listed = list(&passes, &rig.quarantine, &rig.members, &history).expect("lists");
    let paths = sorted(listed.iter().map(|entry| entry.trash_path.clone()).collect());
    assert_eq!(
        paths,
        sorted(vec![first.clone(), second.clone(), aged.clone(), swapped.clone()]),
        "an app note whose history row is gone or left out lists here; one a listed row names does not"
    );
    let by_aged = listed
        .iter()
        .find(|entry| entry.trash_path == aged)
        .expect("listed");
    assert_eq!(by_aged.removed_by, "alice");
    assert!(listed.iter().all(|entry| entry.removed_at > 0));
    let titles: Vec<&str> = listed.iter().map(|entry| entry.title.as_str()).collect();
    assert!(titles.contains(&"one") && titles.contains(&"two"), "{titles:?}");
    let everything = list(&passes, &rig.quarantine, &rig.members, &[]).expect("lists");
    assert_eq!(everything.len(), 5, "with no history every note lists here");

    restore(&passes, &rig.quarantine, &rig.members, &first)
        .expect("the gate holds")
        .expect("put back");
    assert!(one.exists() && !Path::new(&first).exists());
    assert!(
        !Path::new(&note_of(&first)).exists(),
        "the note leaves with the file"
    );
    let left = list(&passes, &rig.quarantine, &rig.members, &history).expect("lists");
    assert_eq!(
        sorted(left.iter().map(|entry| entry.trash_path.clone()).collect()),
        sorted(vec![second, aged, swapped])
    );
}

#[tokio::test]
async fn the_empty_count_is_every_requested_place_left_empty_however_often_it_runs() {
    let rig = Rig::new();
    let passes = rig.passes().await;
    rig.put(".pool/A/one.flac", 11);
    rig.put(".pool/A/two.flac", 12);
    let first = rig.trash(&passes, ".pool/A/one.flac", "family", None);
    let second = rig.trash(&passes, ".pool/A/two.flac", "family", None);
    let outside = format!("{}/alice/B/never.flac", rig.members);
    let request = vec![first.clone(), second.clone(), first.clone(), outside];

    assert_eq!(
        empty(&passes, &rig.quarantine, &rig.members, &request).expect("empties"),
        2
    );
    assert!(!Path::new(&first).exists() && !Path::new(&second).exists());
    // The same work again, as when the gate parks and runs it twice: every entry is passed.
    assert_eq!(
        empty(&passes, &rig.quarantine, &rig.members, &request).expect("empties"),
        2,
        "the count is the state the work left, not what the last try deleted"
    );
    assert_eq!(
        emptied(&passes, &rig.quarantine, &rig.members, &[]).expect("counts"),
        0
    );
}

#[tokio::test]
async fn restore_and_empty_refuse_a_place_outside_the_trash() {
    let rig = Rig::new();
    let passes = rig.passes().await;
    let kept = rig.put("alice/B/kept.flac", 9);
    let kept_text = kept.to_string_lossy().into_owned();
    assert!(
        rig.quarantine.trash_roots(&rig.members).is_empty(),
        "a fresh library has no trash folder"
    );
    assert!(
        list(&passes, &rig.quarantine, &rig.members, &[])
            .expect("no trash folder lists as empty")
            .is_empty()
    );
    let refused = restore(&passes, &rig.quarantine, &rig.members, &kept_text).expect("the gate holds");
    assert_eq!(refused, Err(words::NOT_IN_APP_TRASH.to_string()));
    // The trash folder exists once anything was trashed; `trash_roots` lists only folders that do.
    std::fs::create_dir_all(rig.quarantine.root_for(&rig.members)).expect("the trash folder");
    let trash_root = rig.quarantine.trash_roots(&rig.members)[0].clone();
    let vanished = format!("{trash_root}/alice/B/vanished.flac");
    let gone = restore(&passes, &rig.quarantine, &rig.members, &vanished).expect("the gate holds");
    assert_eq!(
        gone,
        Err("The saved copy is gone, so this can't be undone.".to_string())
    );
    assert!(!purge(&passes, &rig.quarantine, &rig.members, &kept_text).expect("the gate holds"));
    let trash = rig.quarantine.trash_roots(&rig.members)[0].clone();
    let climbing = format!("{trash}/../alice/B/kept.flac");
    assert!(!purge(&passes, &rig.quarantine, &rig.members, &climbing).expect("the gate holds"));
    assert!(kept.exists(), "nothing outside the trash is touched");
}

#[tokio::test]
async fn emptying_the_family_trash_deletes_the_file_its_sidecars_and_its_note() {
    let rig = Rig::new();
    let passes = rig.passes().await;
    rig.put(".pool/A/one.flac", 11);
    rig.put(".pool/A/one.lrc", 3);
    let trashed = rig.trash(&passes, ".pool/A/one.flac", "family", None);
    let note = rig
        .quarantine
        .read_note_with_pass(&passes, &trashed)
        .expect("the gate holds")
        .expect("reads")
        .expect("a note");
    let sidecars: Vec<String> = note
        .sidecars
        .unwrap_or_default()
        .into_iter()
        .map(|sidecar| sidecar.quarantine_path)
        .collect();
    assert!(!sidecars.is_empty(), "the lyrics went with the song");
    assert!(sidecars.iter().all(|path| Path::new(path).exists()));

    assert!(purge(&passes, &rig.quarantine, &rig.members, &trashed).expect("the gate holds"));
    assert!(!Path::new(&trashed).exists());
    assert!(!Path::new(&note_of(&trashed)).exists());
    assert!(
        sidecars.iter().all(|path| !Path::new(path).exists()),
        "{sidecars:?}"
    );
    assert!(
        list(&passes, &rig.quarantine, &rig.members, &[])
            .expect("lists")
            .is_empty()
    );
    assert!(
        !purge(&passes, &rig.quarantine, &rig.members, &trashed).expect("the gate holds"),
        "an entry already emptied is passed"
    );
}
