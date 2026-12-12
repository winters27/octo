//! The library action journal, and the round trip of its state-file fixture.

use std::cell::{Cell, RefCell};

use octo_core::settings::LibraryActionSettings;

use super::*;
use crate::controllers::admin::run_caller::DashboardAdmin;
use crate::services::library::library_action_policy::RunCaller;

fn entry(
    action: LibraryAction,
    id: &str,
    state: StoredActionState,
    artist: &str,
    title: &str,
    dry_run: bool,
) -> LibraryActionEntry {
    LibraryActionEntry {
        key: LibraryActionJournal::make_key(action, id, "1:2"),
        action,
        navidrome_id: id.into(),
        username: "alice".into(),
        title: title.into(),
        artist: artist.into(),
        album: "Album".into(),
        source_path: Some(format!("/music/{id}.flac")),
        quarantine_path: None,
        resolution: Some(PathSource::NativeApi),
        state,
        detail: None,
        dry_run,
        via: None,
        at_utc: Utc::now(),
        history_kept: None,
        revealed_path: None,
        copy: false,
        download_allowed: false,
        denied_source: None,
        ..Default::default()
    }
}

fn plain(action: LibraryAction, id: &str, state: StoredActionState) -> LibraryActionEntry {
    entry(action, id, state, "Artist", "Title", false)
}

fn temp_file(dir: &tempfile::TempDir) -> String {
    let path = dir
        .path()
        .join(format!("octo-recon-{}.flac", uuid::Uuid::new_v4()));
    std::fs::write(&path, [0u8; 8]).expect("written");
    path.to_string_lossy().into_owned()
}

fn detail(journal: &LibraryActionJournal) -> String {
    journal.recent(1)[0].detail.clone().unwrap_or_default()
}

#[test]
fn already_applied_same_action_and_file_content_is_true() {
    let journal = LibraryActionJournal::new();
    journal.record(plain(LibraryAction::Delete, "song-a", StoredActionState::Applied));

    assert!(journal.already_applied(LibraryAction::Delete, "song-a", "1:2"));
}

/// After a Better quality upgrade the SAME Navidrome id points at a NEW file, and the user is
/// entitled to ask for a better copy of that one too. Fingerprinting on size and mtime rather
/// than the id alone is what allows that.
#[test]
fn already_applied_same_id_different_file_content_is_false() {
    let journal = LibraryActionJournal::new();
    journal.record(plain(
        LibraryAction::BetterQuality,
        "song-a",
        StoredActionState::Applied,
    ));

    assert!(!journal.already_applied(LibraryAction::BetterQuality, "song-a", "9:9"));
}

/// The one that bit on the first live run. A rehearsal writes an entry under the same key, so
/// counting it would mean every dry run permanently disarmed the real action for that file, and
/// the sweep would answer Skipped and consume the request having done nothing.
#[test]
fn already_applied_dry_run_entry_does_not_suppress_the_real_action() {
    let journal = LibraryActionJournal::new();
    journal.record(entry(
        LibraryAction::Delete,
        "song-a",
        StoredActionState::Applied,
        "Artist",
        "Title",
        true,
    ));

    assert!(!journal.already_applied(LibraryAction::Delete, "song-a", "1:2"));
}

#[test]
fn already_applied_failed_entry_is_retried() {
    let journal = LibraryActionJournal::new();
    journal.record(plain(LibraryAction::Delete, "song-a", StoredActionState::Failed));

    assert!(!journal.already_applied(LibraryAction::Delete, "song-a", "1:2"));
}

/// A delete means the user does not want it back.
#[test]
fn is_never_requested_after_an_applied_delete_is_true() {
    let journal = LibraryActionJournal::new();
    journal.record(entry(
        LibraryAction::Delete,
        "song-a",
        StoredActionState::Applied,
        "Drake",
        "Rich Flex",
        false,
    ));

    assert!(journal.is_never_requested(Some("Drake"), Some("Rich Flex")));
    assert!(journal.is_never_requested(Some(" drake "), Some("RICH FLEX")));
    assert!(!journal.is_never_requested(Some("Drake"), Some("Something Else")));
}

/// A rehearsal must not silently stop a track being downloadable.
#[test]
fn is_never_requested_dry_run_delete_does_not_block_anything() {
    let journal = LibraryActionJournal::new();
    journal.record(entry(
        LibraryAction::Delete,
        "song-a",
        StoredActionState::Applied,
        "Drake",
        "Rich Flex",
        true,
    ));

    assert!(!journal.is_never_requested(Some("Drake"), Some("Rich Flex")));
}

#[test]
fn is_never_requested_other_actions_do_not_block_a_redownload() {
    let journal = LibraryActionJournal::new();
    journal.record(entry(
        LibraryAction::WrongSong,
        "song-a",
        StoredActionState::Applied,
        "Drake",
        "Rich Flex",
        false,
    ));

    assert!(!journal.is_never_requested(Some("Drake"), Some("Rich Flex")));
}

/// The move landed and only the bookkeeping after it was lost, so the action is done. It must
/// not run again.
#[test]
fn reconcile_quarantined_but_not_recorded_becomes_applied() {
    let dir = tempfile::tempdir().expect("temp dir");
    let quarantine = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some("/music/gone.flac".into()),
        quarantine_path: Some(quarantine),
        ..plain(LibraryAction::Delete, "song-a", StoredActionState::Pending)
    });

    assert_eq!(journal.reconcile(None), 1);
    assert!(journal.already_applied(LibraryAction::Delete, "song-a", "1:2"));
}

/// The file is still where it was, so nothing happened. Marking it Failed rather than leaving
/// it Pending stops it being treated as in flight forever.
#[test]
fn reconcile_source_still_present_becomes_failed_without_rerunning() {
    let dir = tempfile::tempdir().expect("temp dir");
    let source = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some(source),
        quarantine_path: None,
        ..plain(LibraryAction::Delete, "song-a", StoredActionState::Pending)
    });

    assert_eq!(journal.reconcile(None), 1);
    assert!(!journal.already_applied(LibraryAction::Delete, "song-a", "1:2"));
    assert!(journal.pending().is_empty());
}

// ---- Reconcile after a crash mid-replacement --------------------------------------------
//
// The executor now records the quarantine path on the Pending entry as soon as the move
// lands, before a replacement is fetched. These are the states a crash in that window leaves.

#[test]
fn reconcile_interrupted_replacement_puts_the_original_back() {
    let dir = tempfile::tempdir().expect("temp dir");
    let quarantine = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some("/music/gone.flac".into()),
        quarantine_path: Some(quarantine.clone()),
        ..plain(LibraryAction::WrongVersion, "song-r", StoredActionState::Pending)
    });
    let restored = RefCell::new(None::<String>);

    journal.reconcile(Some(&|path: &str| {
        *restored.borrow_mut() = Some(path.to_string());
        true
    }));

    assert_eq!(restored.into_inner(), Some(quarantine));
    assert!(detail(&journal).contains("original was put back"));
    assert!(journal.pending().is_empty());
}

/// The replacement had already moved in when Octo stopped. Putting the original back would
/// leave both in the library (or be refused at a shared path), so the action counts as done and
/// the original stays in quarantine.
#[test]
fn reconcile_replacement_already_in_place_is_applied_without_a_restore() {
    let dir = tempfile::tempdir().expect("temp dir");
    let quarantine = temp_file(&dir);
    let revealed = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some("/music/gone.mp3".into()),
        quarantine_path: Some(quarantine.clone()),
        revealed_path: Some(revealed.clone()),
        ..plain(LibraryAction::WrongVersion, "song-v", StoredActionState::Pending)
    });
    let restore_called = Cell::new(false);

    journal.reconcile(Some(&|_: &str| {
        restore_called.set(true);
        true
    }));

    assert!(!restore_called.get());
    assert!(Path::new(&quarantine).exists());
    assert!(journal.already_applied(LibraryAction::WrongVersion, "song-v", "1:2"));
    assert!(detail(&journal).contains(&revealed));
}

#[test]
fn reconcile_interrupted_replacement_that_cannot_be_restored_says_where_the_original_is() {
    let dir = tempfile::tempdir().expect("temp dir");
    let quarantine = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some("/music/gone.flac".into()),
        quarantine_path: Some(quarantine.clone()),
        ..plain(LibraryAction::WrongSong, "song-s", StoredActionState::Pending)
    });

    journal.reconcile(Some(&|_: &str| false));

    assert!(detail(&journal).contains(&quarantine));
}

/// A replacement may have landed at the original path. Restoring would overwrite it, so neither
/// file is touched and the user is told both exist.
#[test]
fn reconcile_replacement_with_a_file_back_at_the_source_touches_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let quarantine = temp_file(&dir);
    let source = temp_file(&dir);
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some(source),
        quarantine_path: Some(quarantine),
        ..plain(LibraryAction::BetterQuality, "song-q", StoredActionState::Pending)
    });
    let restore_called = Cell::new(false);

    journal.reconcile(Some(&|_: &str| {
        restore_called.set(true);
        true
    }));

    assert!(!restore_called.get());
    assert!(detail(&journal).contains("compare them"));
}

/// Used to read "nothing was changed" while the file was gone from its path.
#[test]
fn reconcile_source_gone_and_no_quarantine_recorded_does_not_claim_nothing_changed() {
    let journal = LibraryActionJournal::new();
    journal.record(LibraryActionEntry {
        source_path: Some(format!("/music/gone-{}.flac", uuid::Uuid::new_v4())),
        quarantine_path: None,
        ..plain(LibraryAction::Delete, "song-g", StoredActionState::Pending)
    });

    journal.reconcile(None);

    assert!(!detail(&journal).contains("nothing was changed"));
    assert!(detail(&journal).contains("check the quarantine folder"));
}

#[test]
fn entries_survive_a_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir
        .path()
        .join(format!("octo-actions-{}.json", uuid::Uuid::new_v4()));
    {
        let first = LibraryActionJournal::with_path(Some(path.clone()));
        first.record(entry(
            LibraryAction::Delete,
            "song-a",
            StoredActionState::Applied,
            "Drake",
            "Rich Flex",
            false,
        ));
        first.shutdown();
    }

    let second = LibraryActionJournal::with_path(Some(path));
    assert!(second.is_never_requested(Some("Drake"), Some("Rich Flex")));
    second.shutdown();
}

/// The shared journal only ever holds actions an older build knows the numbers of; Wrong lyrics
/// and Wrong cover answers are kept in a file of their own.
#[test]
fn lyrics_and_cover_answers_are_kept_in_their_own_journal_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    {
        let journal = LibraryActionJournal::with_path(Some(path.clone()));
        journal.record(plain(LibraryAction::Delete, "song-a", StoredActionState::Applied));
        journal.record(plain(
            LibraryAction::WrongLyrics,
            "song-b",
            StoredActionState::Applied,
        ));
        journal.record(plain(
            LibraryAction::WrongCover,
            "song-c",
            StoredActionState::Applied,
        ));
        journal.shutdown();
    }

    let shared: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the shared file")).expect("JSON");
    let actions: Vec<i64> = shared
        .as_array()
        .expect("a list")
        .iter()
        .map(|entry| entry["Action"].as_i64().expect("a number"))
        .collect();
    assert_eq!(actions, [0]);
    let answers =
        std::fs::read_to_string(dir.path().join("library-answer-journal.json")).expect("the answers file");
    assert!(
        answers.contains("song-b") && answers.contains("song-c"),
        "{answers}"
    );

    let reloaded = LibraryActionJournal::with_path(Some(path));
    let mut ids: Vec<String> = reloaded.recent(10).into_iter().map(|e| e.navidrome_id).collect();
    ids.sort();
    assert_eq!(ids, ["song-a", "song-b", "song-c"]);
    reloaded.shutdown();
}

/// A shared journal an earlier build of this version wrote answers into gives them up to the
/// answers file on the next flush.
#[test]
fn answers_found_in_the_shared_journal_move_to_their_own_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    std::fs::write(
        &path,
        r#"[{"Key":"a","Action":0,"State":1},{"Key":"b","Action":5,"State":1}]"#,
    )
    .expect("written");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    assert!(journal.flush());

    let shared = std::fs::read_to_string(&path).expect("the shared file");
    assert!(!shared.contains(r#""Key":"b""#), "{shared}");
    let answers =
        std::fs::read_to_string(dir.path().join("library-answer-journal.json")).expect("the answers file");
    assert!(answers.contains(r#""Key":"b""#), "{answers}");
    assert_eq!(journal.recent(10).len(), 2);
    journal.shutdown();
}

#[test]
fn recent_is_newest_first() {
    let journal = LibraryActionJournal::new();
    journal.record(plain(LibraryAction::Delete, "song-a", StoredActionState::Applied));
    journal.record(plain(LibraryAction::Delete, "song-b", StoredActionState::Applied));

    assert_eq!(journal.recent(200)[0].navidrome_id, "song-b");
}

// ---- The state file ------------------------------------------------------------------------

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/rust-migration/fixtures/state/library-actions.json")
}

/// Read, write, compare, byte for byte.
#[test]
fn the_fixture_round_trips_byte_for_byte() {
    let original = std::fs::read_to_string(fixture()).expect("the fixture");
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    std::fs::write(&path, &original).expect("copied");

    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    let recent = journal.recent(10);
    assert_eq!(recent.len(), 5);
    let applied = &recent[4];
    assert_eq!(applied.action, LibraryAction::Delete);
    assert_eq!(applied.artist, "Sigur Rós");
    assert_eq!(applied.resolution, Some(PathSource::NativeApi));
    assert_eq!(applied.state, StoredActionState::Applied);
    assert!(applied.blocks_downloads());
    assert_eq!(recent[3].resolution, Some(PathSource::LocalMappings));
    assert_eq!(recent[3].history_kept, Some(true));
    assert!(journal.is_never_requested(Some("Sigur Rós"), Some("Svefn-g-englar")));
    // A removed copy, a song allowed again and a put back block nothing.
    assert!(recent[2].copy && !recent[2].blocks_downloads());
    assert!(recent[1].download_allowed && !recent[1].blocks_downloads());
    assert_eq!(recent[0].state, StoredActionState::Restored);
    assert!(!journal.is_never_requested(Some("宇多田ヒカル"), Some("First Love")));
    assert!(!journal.is_never_requested(Some("Portishead"), Some("Roads")));

    // Nothing changed, so nothing is written; re-recording one entry writes the whole file again.
    assert!(journal.flush());
    journal.record(recent[0].clone());
    assert!(journal.flush());
    assert_eq!(std::fs::read_to_string(&path).expect("written"), original);
    assert!(!state_file::tmp_path(&path).exists());
    journal.shutdown();
}

/// The fixture's entries name no denied Soulseek file and still load; one that does keeps it
/// across a write, and one that does not writes no field for it.
#[test]
fn a_denied_source_is_optional_and_kept_when_there_is_one() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    std::fs::copy(fixture(), &path).expect("copied");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    assert_eq!(journal.recent(10).len(), 5);
    assert!(journal.recent(10).iter().all(|e| e.denied_source.is_none()));

    journal.record(plain(
        LibraryAction::WrongSong,
        "song-a",
        StoredActionState::Pending,
    ));
    journal.set_denied_source(
        "WrongSong|song-a|1:2",
        DeniedSource {
            username: "peer".into(),
            filename: "Music\\a.flac".into(),
            scope: None,
        },
    );
    assert!(journal.flush());
    journal.shutdown();
    let text = std::fs::read_to_string(&path).expect("written");
    assert_eq!(text.matches("\"DeniedSource\"").count(), 1, "{text}");

    let again = LibraryActionJournal::with_path(Some(path));
    let entry = again
        .recent(10)
        .into_iter()
        .find(|e| e.navidrome_id == "song-a")
        .expect("the Wrong song");
    assert_eq!(
        entry.denied_source,
        Some(DeniedSource {
            username: "peer".into(),
            filename: "Music\\a.flac".into(),
            scope: None,
        })
    );
    again.shutdown();
}

/// Entries with an empty key are skipped, and a file that is not JSON leaves the journal empty.
#[test]
fn a_bad_file_or_an_entry_without_a_key_is_skipped() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    std::fs::write(
        &path,
        r#"[{"Key":"","Action":0},{"Key":"k","Action":4,"State":1}]"#,
    )
    .expect("written");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    let entries = journal.recent(10);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].action, LibraryAction::Keep);
    assert_eq!(entries[0].at_utc, datetime::min_value());
    journal.shutdown();

    std::fs::write(&path, "not json").expect("written");
    let broken = LibraryActionJournal::with_path(Some(path));
    assert!(broken.recent(10).is_empty());
    broken.shutdown();
}

/// The write-ahead flush reports a failure, so the executor can refuse to touch the file.
#[test]
fn a_flush_that_cannot_write_says_so_and_stays_dirty() {
    let dir = tempfile::tempdir().expect("temp dir");
    // A directory where the file should be: the rename over it fails.
    let path = dir.path().join("library-actions.json");
    std::fs::create_dir_all(path.join("in-the-way")).expect("a directory");
    let seam = FlusherSaveSeam::new();
    seam.set_manual_tick(true);
    let journal = LibraryActionJournal::with_path_and_seam(
        Some(path.clone()),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Arc::clone(&seam),
    );
    journal.record(plain(LibraryAction::Delete, "song-a", StoredActionState::Pending));

    assert!(!journal.flush());
    assert!(journal.is_dirty());
    std::fs::remove_dir_all(&path).expect("cleared");
    seam.fire_tick();
    assert!(journal.flush());
    assert!(!journal.is_dirty());
    journal.shutdown();
}

/// At most 2,000 entries, the oldest dropped first.
#[test]
fn the_journal_keeps_the_newest_two_thousand() {
    let journal = LibraryActionJournal::new();
    for i in 0..2005 {
        journal.record(plain(
            LibraryAction::Delete,
            &format!("song-{i}"),
            StoredActionState::Applied,
        ));
    }
    let all = journal.recent(5000);
    assert_eq!(all.len(), 2000);
    assert_eq!(all.last().map(|e| e.navidrome_id.as_str()), Some("song-5"));
}

/// The "wrong version asked" mark is the Wrong version Octo answered with the Find songs words. A
/// pick of a copy that did not replace the file keeps it; a pick that replaced it, or any other
/// action on the song, ends it; another song's actions never touch it.
#[test]
fn the_wrong_version_mark_lasts_until_a_pick_replaces_the_file_or_another_action_runs() {
    const ASKED: &str = "pick the copy you want";
    let journal = LibraryActionJournal::new();
    let at = |seconds: i64| Utc::now() + chrono::TimeDelta::seconds(seconds);
    assert!(!journal.wrong_version_asked("nd-1", ASKED));

    journal.record(LibraryActionEntry {
        detail: Some(ASKED.into()),
        at_utc: at(1),
        ..plain(LibraryAction::WrongVersion, "nd-1", StoredActionState::Skipped)
    });
    assert!(journal.wrong_version_asked("nd-1", ASKED));
    assert!(!journal.wrong_version_asked("nd-1", "other words"));

    let pick = |state: StoredActionState, seconds: i64| LibraryActionEntry {
        key: LibraryActionJournal::make_key(
            LibraryAction::WrongVersion,
            "nd-1",
            &format!("1:2{PICK_SUFFIX}"),
        ),
        at_utc: at(seconds),
        ..plain(LibraryAction::WrongVersion, "nd-1", state)
    };
    journal.record(pick(StoredActionState::Failed, 2));
    assert!(
        journal.wrong_version_asked("nd-1", ASKED),
        "a pick refused keeps the mark"
    );
    journal.record(LibraryActionEntry {
        at_utc: at(3),
        ..plain(LibraryAction::BetterQuality, "nd-2", StoredActionState::Applied)
    });
    assert!(
        journal.wrong_version_asked("nd-1", ASKED),
        "another song's action"
    );

    journal.record(pick(StoredActionState::Applied, 4));
    assert!(
        !journal.wrong_version_asked("nd-1", ASKED),
        "a pick replaced the file"
    );

    let other = LibraryActionJournal::new();
    other.record(LibraryActionEntry {
        detail: Some(ASKED.into()),
        at_utc: at(1),
        ..plain(LibraryAction::WrongVersion, "nd-1", StoredActionState::Skipped)
    });
    other.record(LibraryActionEntry {
        at_utc: at(2),
        ..plain(LibraryAction::WrongSong, "nd-1", StoredActionState::Failed)
    });
    assert!(
        !other.wrong_version_asked("nd-1", ASKED),
        "another action on the song"
    );
}

#[test]
fn keys_and_fingerprints_keep_their_format() {
    assert_eq!(
        LibraryActionJournal::make_key(
            LibraryAction::BetterQuality,
            "nd-1",
            &LibraryActionJournal::fingerprint(8650752, 639322000000000000)
        ),
        "BetterQuality|nd-1|8650752:639322000000000000"
    );
}

/// A Pending entry of a duplicate fix, keyed as keep-marks keys its own.
fn keep_marks_row(
    action: LibraryAction,
    id: &str,
    source: Option<&str>,
    trashed: Option<&str>,
    revealed: Option<&str>,
) -> LibraryActionEntry {
    LibraryActionEntry {
        key: LibraryActionJournal::make_key(action, id, &format!("{KEEP_MARKS_MARK}639322000000000000")),
        source_path: source.map(str::to_string),
        quarantine_path: trashed.map(str::to_string),
        revealed_path: revealed.map(str::to_string),
        ..plain(action, id, StoredActionState::Pending)
    }
}

fn state_of(journal: &LibraryActionJournal, key: &str) -> LibraryActionEntry {
    journal
        .recent(usize::MAX)
        .into_iter()
        .find(|entry| entry.key == key)
        .expect("the entry")
}

#[test]
fn reconcile_leaves_a_duplicate_fixs_own_entries_to_library_health() {
    let dir = tempfile::tempdir().expect("temp dir");
    let journal = LibraryActionJournal::new();
    let revealed = temp_file(&dir);
    let trashed = temp_file(&dir);
    let marked = keep_marks_row(
        LibraryAction::BetterQuality,
        "target",
        None,
        Some(&trashed),
        Some(&revealed),
    );
    journal.record(marked.clone());
    let other = LibraryActionEntry {
        quarantine_path: Some(temp_file(&dir)),
        source_path: None,
        ..plain(LibraryAction::Delete, "song-b", StoredActionState::Pending)
    };
    journal.record(other.clone());

    assert_eq!(journal.reconcile(None), 1);

    assert_eq!(state_of(&journal, &marked.key).state, StoredActionState::Pending);
    assert_eq!(state_of(&journal, &other.key).state, StoredActionState::Applied);
}

#[test]
fn reconcile_named_settles_only_the_named_entries_by_the_same_rules_and_puts_nothing_back() {
    let dir = tempfile::tempdir().expect("temp dir");
    let journal = LibraryActionJournal::new();
    let revealed = temp_file(&dir);
    let source = temp_file(&dir);
    let trashed = temp_file(&dir);
    let fetching_trash = temp_file(&dir);
    let later_trash = temp_file(&dir);
    let in_place = keep_marks_row(LibraryAction::BetterQuality, "a", None, None, Some(&revealed));
    let never_began = keep_marks_row(LibraryAction::BetterQuality, "b", Some(&source), None, None);
    let removed = keep_marks_row(LibraryAction::Delete, "c", None, Some(&trashed), None);
    let fetching = keep_marks_row(
        LibraryAction::BetterQuality,
        "d",
        None,
        Some(&fetching_trash),
        None,
    );
    let later = keep_marks_row(LibraryAction::Delete, "e", None, Some(&later_trash), None);
    for row in [&in_place, &never_began, &removed, &fetching, &later] {
        journal.record(row.clone());
    }
    let named: Vec<String> = [&in_place, &never_began, &removed, &fetching]
        .iter()
        .map(|row| row.key.clone())
        .collect();

    assert_eq!(journal.reconcile_named(&named), 4);

    assert_eq!(
        state_of(&journal, &in_place.key).state,
        StoredActionState::Applied
    );
    let began = state_of(&journal, &never_began.key);
    assert_eq!(began.state, StoredActionState::Failed);
    assert_eq!(
        began.detail.as_deref(),
        Some("Octo stopped before this action was applied; nothing was changed.")
    );
    assert_eq!(state_of(&journal, &removed.key).state, StoredActionState::Applied);
    assert_eq!(state_of(&journal, &fetching.key).state, StoredActionState::Failed);
    assert!(Path::new(&fetching_trash).exists(), "nothing is put back");
    assert_eq!(state_of(&journal, &later.key).state, StoredActionState::Pending);
    assert_eq!(
        journal.reconcile_named(&named),
        0,
        "a settled entry is not settled again"
    );
}

// ---- Stored state, backward compatibility, flusher and rename licensing --------------------

/// Legacy reader matching the pre-slice journal schema: parses states 0..=6 only and ignores
/// unknown JSON fields, proving a rolled-back server reads every written journal cleanly.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LegacyJournalEntry {
    #[serde(default)]
    key: String,
    #[serde(default)]
    action: i32,
    #[serde(default)]
    state: StoredActionState,
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default)]
    revealed_path: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[test]
fn stored_action_state_cannot_hold_folder_unavailable_and_json_stays_within_six() {
    // Exhaustive match with no wildcard: adding FolderUnavailable to StoredActionState fails
    // compilation.
    let all = [
        StoredActionState::Pending,
        StoredActionState::Applied,
        StoredActionState::Failed,
        StoredActionState::Unresolved,
        StoredActionState::Skipped,
        StoredActionState::Rehearsed,
        StoredActionState::Restored,
    ];
    for (idx, state) in all.into_iter().enumerate() {
        let code = match state {
            StoredActionState::Pending => 0,
            StoredActionState::Applied => 1,
            StoredActionState::Failed => 2,
            StoredActionState::Unresolved => 3,
            StoredActionState::Skipped => 4,
            StoredActionState::Rehearsed => 5,
            StoredActionState::Restored => 6,
        };
        assert_eq!(code, idx as i32);
        assert_eq!(StoredActionState::from_outcome(state.into_outcome()), Some(state));
        assert_eq!(state.name(), state.into_outcome().name());
    }
    assert_eq!(
        StoredActionState::from_outcome(LibraryActionState::FolderUnavailable),
        None
    );
    assert_eq!(LibraryActionState::FolderUnavailable.name(), "FolderUnavailable");

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    for state in all {
        journal.record(plain(
            LibraryAction::Delete,
            &format!("song-{}", state as i32),
            state,
        ));
    }
    assert!(journal.flush());
    journal.shutdown();

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("json")).expect("parse");
    for item in raw.as_array().expect("array") {
        let num = item["State"].as_i64().expect("state number");
        assert!((0..=6).contains(&num), "state out of stored range: {num}");
    }
}

#[test]
fn new_fields_round_trip_and_defaults_match_existing_fixture_and_numbers() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let at = datetime::parse_utc("2026-10-03T15:00:00.1234567Z").expect("ts");
    let rich = LibraryActionEntry {
        key: LibraryActionJournal::make_key(LibraryAction::WrongVersion, "nd-rich", "10:20:pick"),
        action: LibraryAction::WrongVersion,
        navidrome_id: "nd-rich".into(),
        username: String::new(),
        title: "Joga".into(),
        artist: "Bjork".into(),
        album: "Homogenic".into(),
        source_path: Some("/music/Bjork/Homogenic/01.flac".into()),
        quarantine_path: Some("/music/.octo-trash/2026-10-03/01.flac".into()),
        resolution: Some(PathSource::LocalMappings),
        state: StoredActionState::Pending,
        detail: Some("Waiting for the music folder.".into()),
        dry_run: false,
        via: None,
        at_utc: at,
        history_kept: Some(false),
        revealed_path: Some("/music/Bjork/Homogenic/01-new.flac".into()),
        copy: true,
        download_allowed: false,
        denied_source: Some(DeniedSource {
            username: "peer".into(),
            filename: "01.flac".into(),
            scope: Some("scope-1".into()),
        }),
        action_id: Some("act-0001".into()),
        asker: "alice".into(),
        by_person: true,
        promised: true,
        refused: false,
        waiting_for_folder: Some(Target::Pool),
        anyway: Some(AnywaySong {
            title: "Joga".into(),
            album: Some("Homogenic".into()),
            length: Some(305),
            retitle: true,
        }),
        only_source: Some(DownloadSource::Soulseek),
        picked: true,
        picked_id: Some("pick-42".into()),
        queued: Some(QueuedActionDownload {
            provider: "soulseek".into(),
            id: "dl-99".into(),
        }),
        fix_id: Some("fix-42".into()),
    };
    let refused_entry = LibraryActionEntry {
        key: LibraryActionJournal::make_key(LibraryAction::Delete, "nd-refused", "10:21:refuse"),
        action: LibraryAction::Delete,
        navidrome_id: "nd-refused".into(),
        state: StoredActionState::Failed,
        detail: Some("Refused before running.".into()),
        at_utc: at - chrono::Duration::seconds(1),
        action_id: Some("act-0002".into()),
        asker: "bob".into(),
        by_person: true,
        promised: false,
        refused: true,
        waiting_for_folder: None,
        ..Default::default()
    };

    {
        let journal = LibraryActionJournal::with_path(Some(path.clone()));
        journal.record(rich.clone());
        journal.record(refused_entry.clone());
        journal.shutdown();
    }
    let reloaded = LibraryActionJournal::with_path(Some(path.clone()));
    let got = reloaded.recent(10);
    assert_eq!(got.len(), 2);
    assert!(got.contains(&rich));
    assert!(got.contains(&refused_entry));
    reloaded.shutdown();

    // Default-only entry produces no new JSON keys and matches the fixture byte for byte.
    let original = std::fs::read_to_string(fixture()).expect("fixture");
    let entries: Vec<LibraryActionEntry> = serde_json::from_str(&original).expect("parse fixture");
    assert_eq!(octo_core::json::to_string(&entries), original);

    // Verify stored numbers for keep-marks / library-edit states and admin display names.
    let encoded_states: Vec<i64> = [
        StoredActionState::Pending,
        StoredActionState::Applied,
        StoredActionState::Failed,
        StoredActionState::Unresolved,
        StoredActionState::Skipped,
        StoredActionState::Rehearsed,
        StoredActionState::Restored,
    ]
    .into_iter()
    .map(|s| serde_json::to_value(s).expect("num").as_i64().expect("i64"))
    .collect();
    assert_eq!(encoded_states, [0, 1, 2, 3, 4, 5, 6]);
    assert_eq!(
        [
            StoredActionState::Pending.name(),
            StoredActionState::Applied.name(),
            StoredActionState::Failed.name(),
            StoredActionState::Unresolved.name(),
            StoredActionState::Skipped.name(),
            StoredActionState::Rehearsed.name(),
            StoredActionState::Restored.name(),
        ],
        [
            "Pending",
            "Applied",
            "Failed",
            "Unresolved",
            "Skipped",
            "Rehearsed",
            "Restored",
        ]
    );
}

#[test]
fn rolled_back_reader_parses_waiting_promised_and_action_id_entries() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    {
        let journal = LibraryActionJournal::with_path(Some(path.clone()));
        // Action-id keyed pending entry with waiting_for_folder and promised set.
        journal.record(LibraryActionEntry {
            key: "act-wait".into(),
            action: LibraryAction::Delete,
            navidrome_id: "nd-wait".into(),
            username: "alice".into(),
            state: StoredActionState::Pending,
            action_id: Some("act-wait".into()),
            promised: true,
            waiting_for_folder: Some(Target::MusicRoot),
            ..Default::default()
        });
        // An action whose pre-touch Wait won is forgotten and never written.
        journal.record(LibraryActionEntry {
            key: "act-closed".into(),
            action: LibraryAction::Delete,
            navidrome_id: "nd-closed".into(),
            action_id: Some("act-closed".into()),
            state: StoredActionState::Pending,
            ..Default::default()
        });
        journal.apply(Edit::Forget {
            id: ActionKey::new("act-closed".into()),
            close_row: None,
        });
        journal.record(plain(
            LibraryAction::Delete,
            "nd-done",
            StoredActionState::Applied,
        ));
        journal.shutdown();
    }

    let raw = std::fs::read_to_string(&path).expect("written");
    let legacy: Vec<LegacyJournalEntry> = serde_json::from_str(&raw).expect("old reader parses whole file");
    assert_eq!(legacy.len(), 2);
    assert_eq!(legacy[0].key, "act-wait");
    assert_eq!(legacy[0].action, 0);
    assert_eq!(legacy[0].state, StoredActionState::Pending);
    assert!(legacy[0].source_path.is_none());
    assert_eq!(legacy[1].state, StoredActionState::Applied);
    assert!(!legacy[1].dry_run);
    assert!(legacy[1].revealed_path.is_none());
}

#[test]
fn quarantine_manifest_action_id_and_revealing_to_round_trip_and_skip_when_none() {
    use crate::services::library::QuarantineManifest;

    let base = QuarantineManifest {
        original_path: "/music/a.flac".into(),
        navidrome_id: "nd-1".into(),
        action: "Delete".into(),
        username: "alice".into(),
        at_utc: datetime::parse_utc("2026-10-03T15:00:00Z").expect("ts"),
        ..Default::default()
    };
    let base_json = octo_core::json::to_string(&base);
    assert!(!base_json.contains("ActionId"), "{base_json}");
    assert!(!base_json.contains("RevealingTo"), "{base_json}");

    let with_fields = QuarantineManifest {
        action_id: Some("act-123".into()),
        revealing_to: Some("/music/a-new.flac".into()),
        ..base
    };
    let full_json = octo_core::json::to_string(&with_fields);
    assert!(full_json.contains(r#""ActionId":"act-123""#), "{full_json}");
    assert!(
        full_json.contains(r#""RevealingTo":"/music/a-new.flac""#),
        "{full_json}"
    );
    let parsed: QuarantineManifest = serde_json::from_str(&full_json).expect("round trip");
    assert_eq!(parsed, with_fields);
}

#[test]
fn trim_spares_pending_entries_and_just_written_record_and_stops() {
    let journal = LibraryActionJournal::new();
    for i in 0..2005 {
        journal.record(plain(
            LibraryAction::Delete,
            &format!("pending-{i}"),
            StoredActionState::Pending,
        ));
    }
    assert_eq!(journal.recent(usize::MAX).len(), 2005);

    // Writing a new Applied Delete while every older entry is Pending trims nothing and spares
    // the just-written entry so its download block holds.
    journal.record(entry(
        LibraryAction::Delete,
        "fresh-delete",
        StoredActionState::Applied,
        "Massive Attack",
        "Angel",
        false,
    ));
    assert_eq!(journal.recent(usize::MAX).len(), 2006);
    assert!(journal.is_never_requested(Some("Massive Attack"), Some("Angel")));

    // Completing 10 pending entries allows the next record to trim the oldest finished ones
    // until only pending entries plus the newest finished entries remain.
    for i in 0..10 {
        journal.complete(
            &LibraryActionJournal::make_key(LibraryAction::Delete, &format!("pending-{i}"), "1:2"),
            StoredActionState::Applied,
            None,
            None,
            None,
            None,
        );
    }
    journal.record(plain(
        LibraryAction::Delete,
        "after-ten",
        StoredActionState::Applied,
    ));
    let remaining = journal.recent(usize::MAX);
    // Of 2007 entries (1995 Pending + 10 completed + fresh-delete + after-ten), trimming the 7
    // oldest finished entries brings the ledger back to 2000 while keeping all 1995 Pending
    // entries and the just-written record.
    assert_eq!(remaining.len(), 2000);
    assert_eq!(
        remaining
            .iter()
            .filter(|e| e.state == StoredActionState::Pending)
            .count(),
        1995
    );
    assert!(remaining.iter().any(|e| e.navidrome_id == "after-ten"));
}

#[test]
fn one_action_id_rekeys_and_old_reader_sees_fingerprint_applied() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));

    let id = ActionKey::new("act-single".into());
    let open_key = OpenKey {
        action: ActionKind::WrongVersion,
        navidrome_id: "nd-one".into(),
        picked_id: None,
        anyway: None,
        only_source: None,
    };
    let (_ans_tx, ans_rx) = root_channel(octo_action_driver::ActionAnswer::Deciding);
    let asks = Arc::new(RootSend::new(octo_action_driver::Asks::default()));
    let open_res = journal.open(
        open_key.clone(),
        LibraryActionEntry {
            key: "act-single".into(),
            action: LibraryAction::WrongVersion,
            navidrome_id: "nd-one".into(),
            username: "alice".into(),
            state: StoredActionState::Pending,
            action_id: Some("act-single".into()),
            ..Default::default()
        },
        OpenRow {
            id: id.clone(),
            answer: ans_rx,
            asks,
        },
    );
    assert!(matches!(open_res, OpenResult::Opened { .. }));
    assert_eq!(journal.recent(10).len(), 1);

    // Mark promised, then re-key at pre-touch, then complete: still exactly 1 entry.
    journal.apply(Edit::Promise { id: id.clone() });
    let fp_key = LibraryActionJournal::make_key(LibraryAction::WrongVersion, "nd-one", "55:66");
    journal.apply(Edit::Rekey {
        id: id.clone(),
        facts: octo_action_driver::Facts {
            key: fp_key.clone(),
            source_path: Some("/music/one.flac".into()),
            title: "One".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            match_key: SongIdentity::match_key("Artist", "One"),
            resolution: Some(Resolution::NativeApi),
        },
        state: None,
        detail: None,
        at_ms: Some(utc_to_ledger_time(Utc::now())),
        close_row: None,
    });
    assert_eq!(journal.recent(10).len(), 1);

    journal.apply(Edit::Complete {
        target: EntryTarget::Id(id),
        state: EntryState::Applied,
        detail: Some("Replaced.".into()),
        quarantine_path: Some("/music/.octo-trash/one.flac".into()),
        history_kept: None,
        revealed_path: Some("/music/one-new.flac".into()),
        at_ms: Some(utc_to_ledger_time(Utc::now())),
        close_row: Some(open_key),
    });
    assert!(journal.flush());
    journal.shutdown();

    let raw = std::fs::read_to_string(&path).expect("written");
    let legacy: Vec<LegacyJournalEntry> = serde_json::from_str(&raw).expect("old reader parses");
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].key, fp_key);
    assert_eq!(legacy[0].state, StoredActionState::Applied);

    let reloaded = LibraryActionJournal::with_path(Some(path));
    assert!(reloaded.already_applied(LibraryAction::WrongVersion, "nd-one", "55:66"));
    reloaded.shutdown();
}

#[test]
fn ledger_calls_return_while_licensed_save_is_held() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let seam = FlusherSaveSeam::new();
    seam.hold_write(true);
    let journal = LibraryActionJournal::with_path_and_seam(
        Some(path),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Arc::clone(&seam),
    );

    let first = journal.apply(Edit::Record {
        entry: entry_to_ledger(&plain(
            LibraryAction::Delete,
            "nd-held",
            StoredActionState::Pending,
        )),
    });
    journal.want_saved(first.seq);
    seam.wait_write_entered(1);

    // While the flusher is blocked inside save_atomic_licensed, apply, query, snapshot, and take
    // all return immediately without blocking on the flusher's disk lock.
    let second = journal.apply(Edit::Record {
        entry: entry_to_ledger(&plain(
            LibraryAction::Delete,
            "nd-other",
            StoredActionState::Applied,
        )),
    });
    assert!(second.seq > first.seq);
    assert!(journal.already_applied(LibraryAction::Delete, "nd-other", "1:2"));
    assert_eq!(journal.snapshot().entries.len(), 2);
    let guard = journal
        .take(&[BusyKey::Song("nd-other".into())])
        .expect("busy take returns while save is held");
    drop(guard);

    seam.release_write();
    journal.shutdown();
}

#[test]
fn flusher_acknowledges_coalesced_wants_never_spins_on_failure_and_handles_pathless() {
    // Pathless journal acknowledges immediately in want_saved.
    let pathless = LibraryActionJournal::new();
    let mut pathless_saved = pathless.saved();
    let out = pathless.apply(Edit::Record {
        entry: entry_to_ledger(&plain(
            LibraryAction::Delete,
            "nd-mem",
            StoredActionState::Pending,
        )),
    });
    pathless.want_saved(out.seq);
    assert_eq!(pathless_saved.current_and_mark().through, out.seq);

    // Coalescing and single in-flight save while held.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let seam = FlusherSaveSeam::new();
    seam.set_manual_tick(true);
    seam.hold_write(true);
    let journal = LibraryActionJournal::with_path_and_seam(
        Some(path),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Arc::clone(&seam),
    );

    let s1 = journal
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(LibraryAction::Delete, "nd-1", StoredActionState::Pending)),
        })
        .seq;
    journal.want_saved(s1);
    seam.wait_write_entered(1);

    // Three more writes and wants while save 1 is held coalesce into exactly one more save.
    let mut last_seq = s1;
    for i in 2..=4 {
        last_seq = journal
            .apply(Edit::Record {
                entry: entry_to_ledger(&plain(
                    LibraryAction::Delete,
                    &format!("nd-{i}"),
                    StoredActionState::Pending,
                )),
            })
            .seq;
        journal.want_saved(last_seq);
    }
    assert_eq!(seam.in_flight_max(), 1);

    seam.release_write();
    // Wait until saved.through covers all four writes.
    let saved = journal.saved();
    while saved.current().through < last_seq {
        std::thread::yield_now();
    }
    assert_eq!(seam.in_flight_max(), 1);
    assert_eq!(seam.save_count(), 2);

    // Pre-rename failure publishes failed_through and does not spin on repeated wants.
    seam.fail_before_rename(true);
    let parked_before = {
        seam.wait_parked(1);
        seam.parked_count()
    };
    let saves_before_fail = seam.save_count();
    let fail_seq = journal
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(
                LibraryAction::Delete,
                "nd-fail",
                StoredActionState::Pending,
            )),
        })
        .seq;
    journal.want_saved(fail_seq);
    while saved.current().failed_through < fail_seq {
        std::thread::yield_now();
    }
    seam.wait_parked(parked_before + 1);
    for _ in 0..50 {
        journal.want_saved(fail_seq);
    }
    assert_eq!(seam.save_count(), saves_before_fail + 1);

    // Firing the tick runs exactly one more save.
    seam.fail_before_rename(false);
    seam.fire_tick();
    while saved.current().through < fail_seq {
        std::thread::yield_now();
    }
    assert_eq!(seam.save_count(), saves_before_fail + 2);

    // Rename failure publishes maybe_through and does not spin.
    seam.fail_at_rename(true);
    let saves_before_maybe = seam.save_count();
    let maybe_seq = journal
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(
                LibraryAction::Delete,
                "nd-maybe",
                StoredActionState::Pending,
            )),
        })
        .seq;
    journal.want_saved(maybe_seq);
    while saved.current().maybe_through < maybe_seq {
        std::thread::yield_now();
    }
    assert_eq!(seam.save_count(), saves_before_maybe + 1);
    seam.fail_at_rename(false);
    journal.shutdown();
}

#[test]
fn rename_license_refuses_stale_promise_and_tombstone_clears_after_save() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let seam = FlusherSaveSeam::new();
    seam.hold_write(true);
    let journal = LibraryActionJournal::with_path_and_seam(
        Some(path.clone()),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Arc::clone(&seam),
    );

    let id = ActionKey::new("act-refuse".into());
    journal.record(LibraryActionEntry {
        key: "act-refuse".into(),
        action: LibraryAction::Delete,
        navidrome_id: "nd-refuse".into(),
        state: StoredActionState::Pending,
        action_id: Some("act-refuse".into()),
        ..Default::default()
    });
    let p_seq = journal.apply(Edit::Promise { id: id.clone() }).seq;
    journal.want_saved(p_seq);
    seam.wait_write_entered(1);

    // Refuse and forget while the snapshot holding Promise is held before license.
    let refused = journal.ledger().refuse_unless_renaming(&id, p_seq);
    let r_seq = match refused {
        octo_action_driver::RefuseOutcome::Refused { seq } => seq,
        octo_action_driver::RefuseOutcome::MayBeSaved => panic!("rename had not started"),
    };
    journal.apply(Edit::Forget {
        id: id.clone(),
        close_row: None,
    });
    assert_eq!(journal.ledger().tombstone_count(), 1);

    // Releasing the held write refuses its license via the tombstone, removes the temp file,
    // and immediately saves a fresh snapshot that drops the tombstone.
    seam.release_write();
    let saved = journal.saved();
    while saved.current().through < r_seq {
        std::thread::yield_now();
    }
    assert!(
        seam.license_results().contains(&(p_seq, false)),
        "stale promise snapshot must be refused: {:?}",
        seam.license_results()
    );
    assert!(!state_file::tmp_path(&path).exists());
    assert_eq!(journal.ledger().tombstone_count(), 0);
    let disk = std::fs::read_to_string(&path).expect("written");
    assert!(
        !disk.contains("act-refuse"),
        "refused promise never landed: {disk}"
    );

    // Held in rename (after license granted): refuse_unless_renaming sees MayBeSaved.
    let id2 = ActionKey::new("act-renaming".into());
    journal.record(LibraryActionEntry {
        key: "act-renaming".into(),
        action: LibraryAction::Delete,
        navidrome_id: "nd-renaming".into(),
        state: StoredActionState::Pending,
        action_id: Some("act-renaming".into()),
        ..Default::default()
    });
    let p2_seq = journal.apply(Edit::Promise { id: id2.clone() }).seq;
    seam.hold_rename(true);
    journal.want_saved(p2_seq);
    seam.wait_rename_entered(2);
    assert_eq!(
        journal.ledger().refuse_unless_renaming(&id2, p2_seq),
        octo_action_driver::RefuseOutcome::MayBeSaved
    );

    // Held in publish (rename already landed on disk): still MayBeSaved.
    seam.hold_publish(true);
    seam.release_rename();
    seam.wait_publish_entered(2);
    assert_eq!(
        journal.ledger().refuse_unless_renaming(&id2, p2_seq),
        octo_action_driver::RefuseOutcome::MayBeSaved
    );
    seam.release_publish();
    while saved.current().through < p2_seq {
        std::thread::yield_now();
    }
    journal.shutdown();
}

#[test]
fn flusher_thread_marks_quiet_guarded_recovers_from_panic_and_respects_shutdown_and_drop() {
    let dir = tempfile::tempdir().expect("temp dir");

    // 1. Thread name, QuietLevel::Guarded, and catch_unwind recovery after a serialize panic.
    let path1 = dir.path().join("journal-1.json");
    let seam1 = FlusherSaveSeam::new();
    let j1 = LibraryActionJournal::with_path_and_seam(
        Some(path1.clone()),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Arc::clone(&seam1),
    );
    seam1.wait_started();
    assert_eq!(
        seam1.flusher_started_thread().as_deref(),
        Some(FLUSHER_THREAD_NAME)
    );
    assert_eq!(seam1.flusher_quiet_level(), Some(QuietLevel::Guarded));

    seam1.panic_next_serialize();
    let s1 = j1
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(
                LibraryAction::Delete,
                "nd-panic",
                StoredActionState::Pending,
            )),
        })
        .seq;
    j1.want_saved(s1);
    let saved1 = j1.saved();
    while saved1.current().failed_through < s1 {
        std::thread::yield_now();
    }
    assert_eq!(seam1.panic_count(), 1);

    // Next want still saves cleanly on the same flusher thread.
    let s2 = j1
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(
                LibraryAction::Delete,
                "nd-after-panic",
                StoredActionState::Applied,
            )),
        })
        .seq;
    j1.want_saved(s2);
    while saved1.current().through < s2 {
        std::thread::yield_now();
    }
    assert!(
        seam1
            .thread_names()
            .iter()
            .all(|name| name == FLUSHER_THREAD_NAME)
    );
    j1.shutdown();

    // 2. Dropping a journal without shutdown() writes nothing in Drop.
    let path2 = dir.path().join("journal-drop.json");
    let seam2 = FlusherSaveSeam::new();
    {
        let j2 = LibraryActionJournal::with_path_and_seam(
            Some(path2.clone()),
            Duration::from_secs(60),
            Duration::from_secs(5),
            Arc::clone(&seam2),
        );
        seam2.wait_started();
        j2.record(plain(
            LibraryAction::Delete,
            "nd-dropped",
            StoredActionState::Applied,
        ));
    }
    assert_eq!(seam2.save_count(), 0);
    assert!(!path2.exists(), "Drop must not flush the journal");

    // 3. Shutdown gives up at ConfigWatchdogMs (fired through TimerSeam) when a save is hung.
    let path3 = dir.path().join("journal-hung.json");
    let seam3 = FlusherSaveSeam::new();
    let timer = octo_gate_ticket::TimerSeam::new();
    seam3.set_shutdown_timer(timer.clone());
    seam3.hold_write(true);
    let j3 = Arc::new(LibraryActionJournal::with_path_and_seam(
        Some(path3),
        Duration::from_secs(60),
        Duration::from_secs(60),
        Arc::clone(&seam3),
    ));
    let s3 = j3
        .apply(Edit::Record {
            entry: entry_to_ledger(&plain(
                LibraryAction::Delete,
                "nd-hung",
                StoredActionState::Pending,
            )),
        })
        .seq;
    j3.want_saved(s3);
    seam3.wait_write_entered(1);

    let j3_shutdown = Arc::clone(&j3);
    let shutdown_thread = std::thread::spawn(move || j3_shutdown.shutdown());
    timer.wait_armed_blocking("journal-shutdown");
    timer.fire_label("journal-shutdown");
    shutdown_thread.join().expect("shutdown returns at watchdog");
    assert_eq!(seam3.thread_names(), vec![FLUSHER_THREAD_NAME.to_string()]);
    seam3.release_write();
}

#[test]
fn reconcile_named_skips_entries_held_in_the_open_index() {
    let dir = tempfile::tempdir().expect("temp dir");
    let trashed = temp_file(&dir);
    let journal = LibraryActionJournal::new();

    let open_entry = LibraryActionEntry {
        key: LibraryActionJournal::make_key(LibraryAction::Delete, "nd-open", "1:2"),
        action: LibraryAction::Delete,
        navidrome_id: "nd-open".into(),
        quarantine_path: Some(trashed.clone()),
        state: StoredActionState::Pending,
        action_id: Some("act-open".into()),
        ..Default::default()
    };
    let open_key = open_key_of(&open_entry);
    let (_ans_tx, ans_rx) = root_channel(octo_action_driver::ActionAnswer::Deciding);
    let asks = Arc::new(RootSend::new(octo_action_driver::Asks::default()));
    let opened = journal.open(
        open_key,
        open_entry.clone(),
        OpenRow {
            id: ActionKey::new("act-open".into()),
            answer: ans_rx,
            asks,
        },
    );
    assert!(matches!(opened, OpenResult::Opened { .. }));

    let settled = journal.reconcile_named(std::slice::from_ref(&open_entry.key));
    assert_eq!(settled, 0);
    assert_eq!(
        state_of(&journal, &open_entry.key).state,
        StoredActionState::Pending
    );
}

fn stamp(rehearsed: bool, via: Option<Via>) -> JournalStamp {
    JournalStamp { rehearsed, via }
}

/// T-R2z. A stamp says what the run decided (a dashboard run is real, the rest rehearse on default
/// settings) and marks only dashboard runs; `happened` is real for every caller, so an app Keep
/// under rehearsal is journaled as real. Fails without the change because there is no stamp at
/// the base: every entry's `dry_run` is the saved setting.
#[test]
fn a_stamp_says_what_the_run_decided_and_where_it_came_from() {
    let rehearsing = LibraryActionSettings::default();
    let run = |caller: RunCaller| LibraryActionPolicy::for_run(&caller, &rehearsing);
    let dashboard = run(RunCaller::Dashboard(DashboardAdmin::for_test("root")));
    let app = run(RunCaller::App {
        user: Some("alice".into()),
    });
    let unattended = run(RunCaller::Unattended { as_user: None });
    let display = run(RunCaller::Display);

    assert_eq!(JournalStamp::of(&dashboard), stamp(false, Some(Via::Dashboard)));
    assert_eq!(JournalStamp::of(&app), stamp(true, None));
    assert_eq!(JournalStamp::of(&unattended), stamp(true, None));
    assert_eq!(JournalStamp::of(&display), stamp(true, None));
    assert_eq!(JournalStamp::happened(&app), stamp(false, None));
    assert_eq!(
        JournalStamp::happened(&dashboard),
        stamp(false, Some(Via::Dashboard))
    );
}

/// T-R2z. A dashboard entry is written with `"Via": "dashboard"` and reads back as
/// `Some(Via::Dashboard)` after the journal is reopened from its file; an app entry is written
/// with no `Via` key. Fails without the change because `Written` has no `via`, so the mark never
/// reaches the file.
#[test]
fn a_dashboard_entry_keeps_its_mark_through_the_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    {
        let journal = LibraryActionJournal::with_path(Some(path.clone()));
        let mut removed = plain(LibraryAction::Delete, "song-a", StoredActionState::Applied);
        removed.via = Some(Via::Dashboard);
        journal.record(removed);
        journal.record(plain(
            LibraryAction::Delete,
            "song-b",
            StoredActionState::Applied,
        ));
        assert!(journal.flush());
    }

    let text = std::fs::read_to_string(&path).expect("the journal file");
    let written: Vec<serde_json::Value> = serde_json::from_str(&text).expect("JSON");
    let by_id = |id: &str| {
        written
            .iter()
            .find(|entry| entry["NavidromeId"] == id)
            .expect("the entry")
            .clone()
    };
    assert_eq!(by_id("song-a")["Via"], "dashboard");
    assert_eq!(by_id("song-b").get("Via"), None);

    let reopened = LibraryActionJournal::with_path(Some(path));
    let read_back = |id: &str| {
        reopened
            .recent(10)
            .into_iter()
            .find(|entry| entry.navidrome_id == id)
            .map(|entry| entry.via)
    };
    assert_eq!(read_back("song-a"), Some(Some(Via::Dashboard)));
    assert_eq!(read_back("song-b"), Some(None));
}

/// T-R2z. A journal file an older build wrote has no `Via`: its entry reads as app, and an app
/// entry recorded now is written without the key, so an older build reads the file as before.
/// Fails without the change if `via` lacked `serde(default)` (the old file would not load) or
/// `Written` lacked the skip rule (`"Via":null` on every app entry).
#[test]
fn an_old_journal_reads_as_app_and_an_app_entry_writes_no_mark() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("library-actions.json");
    let old = r#"[{"Key":"a","Action":0,"State":1,"DryRun":false}]"#;
    std::fs::write(&path, old).expect("written");
    let journal = LibraryActionJournal::with_path(Some(path.clone()));
    let entries = journal.recent(10);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].via, None);

    journal.record(plain(
        LibraryAction::Delete,
        "song-b",
        StoredActionState::Applied,
    ));
    assert!(journal.flush());
    let text = std::fs::read_to_string(&path).expect("the journal file");
    assert!(!text.contains("\"Via\""), "{text}");
}
