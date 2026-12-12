//! Keep-marks' undo across a restart: every undo lives in the trash note beside the file it
//! brings back, so Put back, a carry's hand back and an unfinished move all work after the
//! server starts again, from every way out of the trash.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::services::library::kept_notes::KeptCarry;
use crate::services::library::library_action_executor::AnswersAt;
use crate::services::library::library_action_journal::JournalStamp;
use crate::services::library::{LibraryActionState, QuarantineManifest};

// ---- the harness -----------------------------------------------------------------------------

/// A journal row written by hand: a real action, with no dashboard mark.
const UNSTAMPED: JournalStamp = JournalStamp {
    rehearsed: false,
    via: None,
};

/// The executor's Navidrome waits answer in milliseconds, and a forced scan reads the files.
fn configure(state: &AppState, navidrome: &Arc<FakeNavidrome>) {
    let scanned = Arc::clone(navidrome);
    state.library_action_executor.configure(move |seams| {
        seams.history_poll = Duration::from_millis(5);
        seams.history_attempts = 3;
        seams.force_scan = Some(Arc::new(move || {
            scanned.scan();
            async { true }.boxed()
        }));
    });
}

/// Every Navidrome check of a song at a path answers what `answer` says.
fn answering(state: &AppState, answer: impl Fn(&str, &str) -> Option<bool> + Send + Sync + 'static) {
    let answers: AnswersAt = Arc::new(
        move |id: String, path: String| -> BoxFuture<'static, Option<bool>> {
            let said = answer(&id, &path);
            Box::pin(async move { said })
        },
    );
    state
        .library_action_executor
        .configure(move |seams| seams.answers_at = Some(answers));
}

/// Every Navidrome check is the future `answer` makes.
fn answering_with(
    state: &AppState,
    answer: impl Fn(String, String) -> BoxFuture<'static, Option<bool>> + Send + Sync + 'static,
) {
    let answers: AnswersAt = Arc::new(answer);
    state
        .library_action_executor
        .configure(move |seams| seams.answers_at = Some(answers));
}

fn keep_of(state: &AppState) -> Arc<KeepMarks> {
    Arc::clone(
        state
            .library_health
            .keep_marks()
            .expect("keeping marks is set up"),
    )
}

impl Factory {
    /// The server started again over the same music folder and config folder: a new keep-marks
    /// (so a new owner), and a new trash, journal and restore service read from the disk.
    fn reopen(&self) -> AppState {
        let state = AppState::for_tests_with(
            (*self.state.settings.current()).clone(),
            TestServices {
                config_dir: Some(self._dir.path().join("config")),
                raw_settings: vec![(
                    "Library:DownloadPath".into(),
                    self.root.to_string_lossy().into_owned(),
                )],
                ..Default::default()
            },
        );
        configure(&state, &self.navidrome);
        (*state).clone()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

fn root_of(state: &AppState) -> String {
    state.navidrome_song_path_resolver.music_root()
}

/// The note beside a trashed file.
fn note_at(state: &AppState, trash: &str) -> QuarantineManifest {
    state
        .library_action_quarantine
        .read_note(trash)
        .expect("readable")
        .expect("a note")
}

/// The move's two trash paths: the best-sounding copy's (the move's key) and the marked copy's.
fn trash_paths(state: &AppState) -> (String, String) {
    let walk = state.library_action_quarantine.walk_kept(&root_of(state));
    let best = walk
        .notes
        .iter()
        .find(|found| found.note.kept_move.is_some())
        .expect("the move's note")
        .trash_path
        .clone();
    let marked = walk
        .notes
        .iter()
        .find(|found| found.note.kept_aside.is_some())
        .expect("the marked copy's note")
        .trash_path
        .clone();
    (best, marked)
}

/// Waits (at most 10 s) until `done` says so.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never happened");
}

/// A, the best sound nobody marked, and B, starred by the admin and the oldest, with A's place in
/// a playlist: a fix moves A's sound into B.
fn the_pair(f: &Factory) {
    f.copy("A", A_BEST, &BEST, 24, 20, false);
    f.copy("B", B_FLAC, &MARKED, 16, 1, true);
    f.playlist("p1", "Evening", false, &["x", "A", "y"]);
}

/// The pair moved (A's sound into B), its run not ended. Answers the move's two trash paths.
async fn moved(f: &Factory) -> (String, String) {
    the_pair(f);
    let keep = f.keep();
    keep.begin_run();
    let answer = keep.app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    assert_eq!(answer.state, "applied", "{answer:?}");
    trash_paths(&f.state)
}

/// The pair moved and its run ended: Navidrome kept it, and A's place is B's.
async fn moved_and_finished(f: &Factory) -> (String, String) {
    let paths = moved(f).await;
    let (failed, _) = f.keep().finish_run(&["B".to_string()]).await;
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    paths
}

/// B removed as a copy of A, which takes the admin's star and B's rating 4 (A had 2) and B's
/// place in a playlist. Answers B's trash path.
async fn removed_with_carry(f: &Factory) -> String {
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("A", 2, 0);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    let keep = f.keep();
    keep.begin_run();
    let marks = keep.marks("B").await;
    let outcome = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "B", "alice"))
        .await
        .expect("an outcome");
    assert_eq!(outcome.state, LibraryActionState::Applied, "{outcome:?}");
    let trash = outcome.quarantine_path.clone().expect("in the trash");
    keep.app_carry("B", "Teardrop", "A", &marks, Some(trash.as_str()))
        .await;
    assert_eq!(f.admin("A"), (true, 4));
    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);
    trash
}

/// The carry undone: A has its own star and rating again, and B its place.
fn carry_undone(f: &Factory) -> bool {
    f.admin("A") == (false, 2) && f.navidrome.tracks("p1") == ["x", "B", "y"]
}

fn genre(f: &Factory, relative: &str) -> Option<String> {
    tag(&f.path(relative), "genre")
}

fn row(state: &AppState, key: &str) -> LibraryActionEntry {
    state
        .library_action_journal
        .recent(usize::MAX)
        .into_iter()
        .find(|entry| entry.key == key)
        .expect("a journal entry")
}

// ---- Put back after a restart ------------------------------------------------------------------

/// A move's Put back works after a restart. Fails today: the move lives in memory only, so the
/// new keep-marks answers "There is no move of this song to put back."
#[tokio::test]
async fn a_moves_put_back_works_after_a_restart() {
    let f = Factory::new().await;
    the_pair(&f);
    let before = std::fs::read(f.path(B_FLAC)).expect("the marked copy");
    let answer = f.keep().app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    assert_eq!(answer.state, "applied", "{answer:?}");

    let state = f.reopen();
    let answer = keep_of(&state).app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(std::fs::read(f.path(B_FLAC)).expect("back"), before);
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    assert!(trashed(&f.root).is_empty());
}

/// The undo is in the notes, nowhere else. Fails today: no note carries a move, and keep-marks
/// keeps the move in a map.
#[tokio::test]
async fn the_undo_is_in_the_notes_and_nowhere_else() {
    let f = Factory::new().await;
    let (best, marked) = moved(&f).await;
    let keep = f.keep();

    let record = note_at(&f.state, &best).kept_move.expect("the move");
    assert_eq!(record.target_id, "B");
    assert_eq!(record.target_path, f.path(B_FLAC).to_string_lossy());
    assert_eq!(record.target_trash, marked);
    assert!(record.target_key.contains("keep-marks:") && record.audio_key.contains("keep-marks:"));
    assert_eq!(
        (record.user.as_str(), record.title.as_str()),
        ("alice", "Teardrop")
    );
    let placed = std::fs::metadata(f.path(B_FLAC)).expect("moved in");
    assert_eq!(record.size, placed.len());
    assert!(!record.finished && !record.from_applied_row);
    assert_eq!(record.owner, keep.owner());
    assert!(record.audio_marks.iter().any(|read| read.marks.is_some()));

    let aside = note_at(&f.state, &marked).kept_aside.expect("set aside");
    assert_eq!(aside.audio_id, "A");
    assert_eq!(aside.audio_path, f.path(A_BEST).to_string_lossy());
    assert_eq!(aside.owner, keep.owner());
    assert_eq!(aside.audio_trash.as_deref(), Some(best.as_str()));
    assert!(
        aside
            .post_stamp()
            .is_some_and(|post| post.same_as(&record.stamp()))
    );
    assert_eq!(aside.staged().size, record.size);

    assert!(!f._dir.path().join("config").join("keep-marks.json").exists());
    assert_eq!(keep.memory(), (1, 0));
}

/// The moved-in file's time survives a restart: the unchanged check passes on the untouched file
/// and refuses after its size changes, and after its time moves by two seconds. A time that is
/// lost or kept at a finer grain than a whole second fails the first case.
#[tokio::test]
async fn the_moved_in_files_time_survives_a_restart() {
    for change in ["none", "size", "time"] {
        let f = Factory::new().await;
        moved(&f).await;
        let b = f.path(B_FLAC);
        match change {
            "size" => {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&b)
                    .and_then(|mut file| file.write_all(b"x"))
                    .expect("grown");
            }
            "time" => {
                let now = std::fs::metadata(&b).and_then(|m| m.modified()).expect("a time");
                std::fs::File::options()
                    .write(true)
                    .open(&b)
                    .and_then(|file| file.set_modified(now + Duration::from_secs(2)))
                    .expect("touched");
            }
            _ => {}
        }

        let state = f.reopen();
        let answer = keep_of(&state).app_move_back("B", "alice").await;

        let expected = if change == "none" {
            PUT_BOTH_BACK
        } else {
            CHANGED_SINCE
        };
        assert_eq!(answer.detail.as_deref(), Some(expected), "{change}: {answer:?}");
    }
}

// ---- carries after a restart, and every way out of the trash -----------------------------------

/// A carry comes off after a restart, through the restore every route calls. Fails today: the
/// carry lives in memory only, so the kept copy keeps the star, the rating and the place.
#[tokio::test]
async fn a_carry_comes_off_after_a_restart() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;

    let state = f.reopen();
    let restored = state.library_edits.app_restore("B", "alice").await;

    assert_eq!(restored.state, "applied", "{restored:?}");
    until("the carry came off", || carry_undone(&f)).await;
    until("the restored note went", || {
        state
            .library_action_quarantine
            .read_restored(&trash)
            .is_ok_and(|note| note.is_none())
    })
    .await;
}

/// Every route out of the trash calls the one restore that hands keep-marks' undo over (the
/// Trash page, the apps' Recently removed, the versions page). Fails if a route restores some
/// other way, past the undo.
#[test]
fn every_restore_route_calls_the_one_restore() {
    for (route, source) in [
        ("trash", include_str!("../../controllers/admin/trash.rs")),
        ("apps", include_str!("../../controllers/subsonic/extensions.rs")),
        (
            "versions",
            include_str!("../../controllers/admin/health_versions.rs"),
        ),
    ] {
        let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            compact.contains("edits.restore(")
                || compact.contains("edits.restore_unlocked(")
                || compact.contains(".restore_scoped(")
                || compact.contains(".restore_scoped_unlocked("),
            "{route}"
        );
        assert!(!compact.contains("quarantine.restore("), "{route}");
    }
}

/// Restoring a move's best-sounding copy from the Trash page is a Put back. Fails today: that
/// copy comes back beside the moved-in copy and the marked copy stays in the trash.
#[tokio::test]
async fn restoring_a_moves_best_copy_from_the_trash_page_is_a_put_back() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;

    let answer = f.state.library_edits.app_restore("A", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    until("A's place came back", || {
        f.navidrome.tracks("p1") == ["x", "A", "y"]
    })
    .await;
}

/// Restoring a move's marked copy from the Trash page is a Put back. Fails today: the
/// replacement's undo moves the moved-in file to the trash and leaves the best-sounding copy
/// there, and its place on the kept copy.
#[tokio::test]
async fn restoring_a_moves_marked_copy_from_the_trash_page_is_a_put_back() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;

    let answer = f.state.library_edits.app_restore("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    assert!(trashed(&f.root).is_empty());
    until("A's place came back", || {
        f.navidrome.tracks("p1") == ["x", "A", "y"]
    })
    .await;
}

/// A changed file refuses the routed restore too, for either copy, and keeps both notes. Fails
/// if a routed restore puts the marked copy back over someone's newer file.
#[tokio::test]
async fn a_changed_file_refuses_the_routed_restore_too() {
    let f = Factory::new().await;
    let (best, marked) = moved(&f).await;
    std::fs::write(f.path(B_FLAC), b"someone's newer file").expect("written");

    for id in ["A", "B"] {
        let answer = f.state.library_edits.app_restore(id, "alice").await;
        assert_eq!(answer.detail.as_deref(), Some(CHANGED_SINCE), "{id}: {answer:?}");
    }

    assert_eq!(
        std::fs::read(f.path(B_FLAC)).expect("there"),
        b"someone's newer file"
    );
    assert!(note_at(&f.state, &best).kept_move.is_some());
    assert!(note_at(&f.state, &marked).kept_aside.is_some());
}

/// A restore that never reached keep-marks keeps its undo on disk, and the next start hands it
/// back. Fails today: the trash's restore deletes the note with the undo in it.
#[tokio::test]
async fn a_restore_that_never_reached_keep_marks_keeps_its_undo_on_disk() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    let back = f
        .state
        .library_action_quarantine
        .restore(&trash, Some(root_of(&f.state).as_str()));
    assert!(back.moved, "{back:?}");
    let kept = f
        .state
        .library_action_quarantine
        .read_restored(&trash)
        .expect("readable")
        .expect("a restored note");
    assert!(kept.kept_carry.as_ref().is_some_and(KeptCarry::has_work));

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert!(carry_undone(&f));
    assert!(
        state
            .library_action_quarantine
            .read_restored(&trash)
            .expect("readable")
            .is_none()
    );
}

/// A failed rename to the restored note keeps the work: with the copy back, the start pass hands
/// it back; with the trashed file deleted by hand and nothing at its old place, the note goes and
/// the marks stay. Fails if the start pass deletes a note whose file is gone without looking at
/// its old place, or never reads such a note as restored.
#[tokio::test]
async fn a_failed_restored_note_rename_keeps_the_work() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    f.state.library_action_quarantine.fail_restored_rename(true);
    let back = f
        .state
        .library_action_quarantine
        .restore(&trash, Some(root_of(&f.state).as_str()));
    assert!(back.moved, "{back:?}");
    assert!(
        note_at(&f.state, &trash).kept_carry.is_some(),
        "the note stayed where it was"
    );

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;
    assert!(carry_undone(&f));

    let g = Factory::new().await;
    let trash = removed_with_carry(&g).await;
    std::fs::remove_file(&trash).expect("deleted by hand");
    let state = g.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;
    assert!(
        state
            .library_action_quarantine
            .read_note(&trash)
            .expect("readable")
            .is_none()
    );
    assert_eq!(g.admin("A"), (true, 4), "the removal stands");
}

/// A hand back a restart cut off finishes at the next start. Fails today: the places waiting to
/// go back live in memory only.
#[tokio::test]
async fn a_hand_back_cut_off_by_a_restart_finishes_at_start() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    // Navidrome never answers this server: its hand back waits for good.
    answering_with(&f.state, |_, _| Box::pin(std::future::pending()));
    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );
    until("the star and rating came off", || f.admin("A") == (false, 2)).await;
    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert!(carry_undone(&f));
    assert!(
        state
            .library_action_quarantine
            .read_restored(&trash)
            .expect("readable")
            .is_none()
    );
}

/// A hand back run twice changes nothing more: the second run (as if a restart came before the
/// first one's delete) finds the ratings and stars already emptied and the place already back.
/// Fails if a hand back does not empty the restored note after taking marks off (the second run
/// would take a mark set since off again).
#[tokio::test]
async fn a_hand_back_run_twice_changes_nothing_more() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    let quarantine = &f.state.library_action_quarantine;
    assert!(quarantine.restore(&trash, Some(root_of(&f.state).as_str())).moved);
    let restored = LibraryActionQuarantine::restored_note_path(&trash);
    let mut emptied: QuarantineManifest =
        serde_json::from_slice(&std::fs::read(&restored).expect("a restored note")).expect("json");
    let undo = f.keep().kept_undo();
    undo.hand_back(&trash);
    until("the first hand back ended", || !Path::new(&restored).exists()).await;
    assert!(carry_undone(&f));

    // A restart came between the take-off and the delete: the note as the take-off left it.
    if let Some(carry) = emptied.kept_carry.as_mut() {
        carry.ratings.clear();
        carry.stars.clear();
    }
    std::fs::write(&restored, serde_json::to_vec(&emptied).expect("json")).expect("written");
    // Someone rates A since.
    f.mark("A", 5, 0);
    undo.hand_back(&trash);
    until("the second hand back ended", || !Path::new(&restored).exists()).await;

    assert_eq!(f.admin("A").1, 5);
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
}

// ---- a move's writes, each before what it undoes ----------------------------------------------

/// A failed write of the marked copy's note changes nothing and lets go of the claim and the
/// write gate. Fails if the move goes on without its note, or asks again for what it holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_kept_aside_write_changes_nothing_and_lets_go_of_the_claim() {
    let f = Factory::new().await;
    the_pair(&f);
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_aside.is_some());

    let answer = f.keep().app_move_sound("B", "A", "alice", &IndexMap::new()).await;

    assert_eq!(answer.state, "failed");
    let detail = answer.detail.unwrap_or_default();
    assert!(
        detail.starts_with(
            "Nothing changed: the marked copy could not be set aside (Octo could not write its note"
        ),
        "{detail}"
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert!(trashed(&f.root).is_empty());
    let (a, b) = (f.path(A_BEST), f.path(B_FLAC));
    assert!(
        f.state
            .library_action_executor
            .claim_songs(&[&a.to_string_lossy(), &b.to_string_lossy()])
            .is_some()
    );
    let job = tokio::time::timeout(
        Duration::from_secs(5),
        f.state
            .library_write_gate
            .begin_job(crate::services::gate::test_kit::leaked_unlocked(), "Tidy artists"),
    )
    .await;
    assert!(job.is_ok_and(|job| job.is_ok()), "the gate is free");
}

/// A failed post-stamp write undoes at once: the moved-in file goes, the marked copy comes back.
/// Fails if the move goes on with a marked copy whose note cannot tell Octo's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_stamp_write_undoes_at_once() {
    let f = Factory::new().await;
    the_pair(&f);
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_aside.as_ref().is_some_and(|a| a.post_stamp().is_some()));

    let answer = f.keep().app_move_sound("B", "A", "alice", &IndexMap::new()).await;

    let detail = answer.detail.unwrap_or_default();
    assert!(
        detail.starts_with("Nothing changed: Octo could not write the move's note"),
        "{detail}"
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert!(f.path(A_BEST).exists());
    assert!(trashed(&f.root).is_empty());
}

/// A failed commit write undoes at once: the best-sounding copy never left, the marked copy is
/// back, both journal entries end Failed and the claim is free. Fails if the move commits with
/// no record in the trash.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_commit_write_undoes_at_once() {
    let f = Factory::new().await;
    the_pair(&f);
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_move.is_some());

    let answer = f.keep().app_move_sound("B", "A", "alice", &IndexMap::new()).await;

    let detail = answer.detail.unwrap_or_default();
    assert!(
        detail.starts_with("Nothing changed: the best-sounding copy could not be moved to the trash"),
        "{detail}"
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    let rows = f.state.library_action_journal.recent(10);
    assert_eq!(
        rows.iter()
            .filter(|row| row.key.contains("keep-marks:") && row.state == StoredActionState::Failed)
            .count(),
        2
    );
    let (a, b) = (f.path(A_BEST), f.path(B_FLAC));
    assert!(
        f.state
            .library_action_executor
            .claim_songs(&[&a.to_string_lossy(), &b.to_string_lossy()])
            .is_some()
    );
}

/// A carry is written before it is made: with its plan unwritten, no mark and no place moves,
/// and the run says why. Fails if marks or places move before the plan is on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_carry_is_written_before_it_is_made() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("A", 2, 0);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    let keep = f.keep();
    keep.begin_run();
    let marks = keep.marks("B").await;
    let outcome = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "B", "alice"))
        .await
        .expect("an outcome");
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_carry.is_some());

    keep.app_carry("B", "Teardrop", "A", &marks, outcome.quarantine_path.as_deref())
        .await;

    assert_eq!(f.admin("A"), (false, 2));
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    assert!(
        keep.take_notes()
            .iter()
            .any(|note| note.contains("were not moved: Octo could not save their undo")),
    );
}

/// A carry with no trash path carries nothing. Fails if marks move with no note to undo them.
#[tokio::test]
async fn a_carry_with_no_trash_path_carries_nothing() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    let keep = f.keep();
    keep.begin_run();
    let marks = keep.marks("B").await;

    keep.app_carry("B", "Teardrop", "A", &marks, None).await;

    assert_eq!(f.admin("A"), (false, 0));
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    assert!(keep.take_notes().iter().any(|note| note.contains("Teardrop")));
}

/// Family members' marks whose rating writes Navidrome refuses.
#[derive(Default)]
struct RefusingMembers;

impl MemberMarks for RefusingMembers {
    fn marks_of<'a>(&'a self, song_id: &'a str) -> BoxFuture<'a, Vec<(String, Option<SongMarks>)>> {
        let rating = if song_id == "B" { 3 } else { 0 };
        Box::pin(async move { vec![("kim".to_string(), Some(rated(rating)))] })
    }

    fn set_rating<'a>(&'a self, _: &'a str, _: &'a str, _: i32) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }

    fn set_starred<'a>(&'a self, _: &'a str, _: &'a str, _: bool) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

/// A failed result write leaves an undo that works: the plan on disk is a superset of what moved,
/// and every undo is conditional, so a rating Navidrome refused is left alone on the way back.
/// Fails if the undo needs the result write (the marks stay on the kept copy).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_result_write_leaves_an_undo_that_works() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("A", 2, 0);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    let keep = f.keep();
    keep.use_members(Arc::new(RefusingMembers));
    keep.begin_run();
    let marks = keep.marks("B").await;
    let outcome = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "B", "alice"))
        .await
        .expect("an outcome");
    let trash = outcome.quarantine_path.clone().expect("in the trash");
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_carry.as_ref().is_some_and(|carry| carry.done));
    keep.app_carry("B", "Teardrop", "A", &marks, Some(trash.as_str()))
        .await;
    assert_eq!(f.admin("A"), (true, 4));
    let plan = note_at(&f.state, &trash).kept_carry.expect("the plan");
    assert!(!plan.done);
    assert!(
        plan.ratings.iter().any(|rating| rating.set == 3),
        "kim's refused rating is planned"
    );
    f.state.library_action_quarantine.clear_note_write_failures();

    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );

    until("the carry came off", || carry_undone(&f)).await;
}

// ---- the end of a run, and after a restart -----------------------------------------------------

/// A failed finish plan write leaves the move unfinished with nothing carried, and the next start
/// finishes it. Fails if the failure drops the record or puts a good move back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_finish_plan_write_leaves_the_move_unfinished_and_the_next_start_finishes_it() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_move.is_some() && note.kept_carry.is_some());

    let (failed, notes) = f.keep().finish_run(&["B".to_string()]).await;

    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);
    assert!(!note_at(&f.state, &best).kept_move.expect("the move").finished);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Octo tries again when it next starts")),
        "{notes:?}"
    );
    f.state.library_action_quarantine.clear_note_write_failures();

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    assert!(note_at(&state, &best).kept_move.expect("the move").finished);
}

/// An unfinished move finishes after a restart: confirmed, its place moved, the other copy's
/// rating carried. Fails today: the move is never confirmed after a restart.
#[tokio::test]
async fn an_unfinished_move_finishes_after_a_restart() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    let note = note_at(&state, &best);
    assert!(note.kept_move.expect("the move").finished);
    assert!(note.kept_carry.is_some_and(|carry| carry.done));
}

/// From the dashboard a removal with its carry, and a move with its Put back, change files on
/// default settings (Library actions off, rehearsing, nobody listed); an app's Put back on the
/// same settings only rehearses. The removal's journal entry is real and says it came from the
/// dashboard. Fails without the change because the executor, `carry`, `move_sound` and
/// `move_back` read the saved switches, so the dashboard's removal answered "skipped".
#[tokio::test]
async fn the_dashboard_removes_and_moves_on_default_settings_and_an_app_only_rehearses() {
    use crate::controllers::admin::run_caller::DashboardAdmin;

    let on_defaults = |f: &Factory| {
        f.state.settings.set(AppSettings {
            library_actions: LibraryActionSettings::default(),
            ..(*f.state.settings.current()).clone()
        });
    };
    let dashboard = |f: &Factory| {
        LibraryActionPolicy::for_run(
            &RunCaller::Dashboard(DashboardAdmin::for_test("alice")),
            &f.state.settings.current().library_actions,
        )
    };

    // A removal and its carry.
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("A", 2, 0);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    on_defaults(&f);
    f.keep().begin_run();

    let answer = f
        .state
        .library_health
        .send_through_services(
            &FixStep::remove_copy_into("B", "Teardrop", "A"),
            "alice",
            &dashboard(&f),
        )
        .await
        .expect("an answer");

    assert_eq!(answer.state, "applied", "{answer:?}");
    assert_eq!(f.admin("A"), (true, 4));
    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);
    let removed = f
        .state
        .library_action_journal
        .recent(usize::MAX)
        .into_iter()
        .find(|entry| entry.navidrome_id == "B" && entry.action == LibraryAction::Delete)
        .expect("the removal's entry");
    assert_eq!(removed.state, StoredActionState::Applied);
    assert!(!removed.dry_run);
    assert!(removed.via.is_some_and(|via| via.is_dashboard()));

    // A move, an app's Put back, then the dashboard's.
    let g = Factory::new().await;
    the_pair(&g);
    on_defaults(&g);
    let keep = g.keep();
    keep.begin_run();
    let moved = keep
        .move_sound("B", "A", "alice", &IndexMap::new(), &dashboard(&g))
        .await;
    assert_eq!(moved.state, "applied", "{moved:?}");

    let app = g
        .state
        .library_health
        .send_through_services(
            &FixStep::new(fix_actions::MOVE_BACK, "B", "Teardrop"),
            "alice",
            &keep.app_policy(Some("alice")),
        )
        .await
        .expect("an answer");
    assert_eq!(app.state, "rehearsed", "{app:?}");
    assert!(keep.has_move("B").await, "a rehearsal leaves the move in place");

    let back = g
        .state
        .library_health
        .send_through_services(
            &FixStep::new(fix_actions::MOVE_BACK, "B", "Teardrop"),
            "alice",
            &dashboard(&g),
        )
        .await
        .expect("an answer");
    assert_eq!(back.state, "applied", "{back:?}");
    assert_eq!(back.detail.as_deref(), Some(PUT_BOTH_BACK));
    assert_eq!(genre(&g, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(genre(&g, A_BEST).as_deref(), Some("best copy"));
}

/// A move finished at the start pass on default settings still finishes: `finish_one` acts for
/// the move's own person and confirms an entry that already happened. A guard: it passes at the
/// base, and fails if the finish read the saved switches and refused.
#[tokio::test]
async fn an_unfinished_move_finishes_at_start_with_library_actions_off() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let target_key = note_at(&f.state, &best).kept_move.expect("the move").target_key;
    f.state.settings.set(AppSettings {
        library_actions: LibraryActionSettings::default(),
        ..(*f.state.settings.current()).clone()
    });

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    assert!(note_at(&state, &best).kept_move.expect("the move").finished);
    let entry = row(&state, &target_key);
    assert_eq!(entry.state, StoredActionState::Applied);
    assert_eq!(entry.username, "alice");
    assert!(!entry.dry_run);
}

/// A move Navidrome does not keep is put back at the start pass too, its marked copy's entry
/// Failed. Fails if a restart leaves a move Navidrome lost in place.
#[tokio::test]
async fn a_move_navidrome_does_not_keep_is_put_back_at_start() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let target_key = note_at(&f.state, &best).kept_move.expect("the move").target_key;
    f.navidrome.blind.store(true, std::sync::atomic::Ordering::SeqCst);

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    assert_eq!(row(&state, &target_key).state, StoredActionState::Failed);
}

/// A move stopped before its commit point is undone at start: the marked copy is back byte for
/// byte, the moved-in file gone, the best-sounding copy untouched, the entry Failed; stopped
/// after the stamp, and stopped between the rename and the post-stamp. Fails today: two copies
/// of the best audio stay in the library and the marked copy waits in the trash.
#[tokio::test]
async fn a_move_stopped_before_its_commit_point_is_undone_at_start() {
    for stop in [StopAt::AfterStamp, StopAt::BeforePostStamp] {
        let f = Factory::new().await;
        the_pair(&f);
        let before = std::fs::read(f.path(B_FLAC)).expect("the marked copy");
        let keep = f.keep();
        keep.stop_at(stop);
        assert_eq!(
            keep.app_move_sound("B", "A", "alice", &IndexMap::new())
                .await
                .state,
            "stopped"
        );
        assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"));

        let state = f.reopen();
        keep_of(&state).start_pass(CancellationToken::new()).await;

        assert_eq!(std::fs::read(f.path(B_FLAC)).expect("back"), before, "{stop:?}");
        assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
        assert!(trashed(&f.root).is_empty(), "{stop:?}");
        let rows = state.library_action_journal.recent(10);
        let marked = rows
            .iter()
            .find(|row| row.key.contains("keep-marks:") && row.navidrome_id == "B")
            .expect("the marked copy's entry");
        assert_eq!(marked.state, StoredActionState::Failed);
        assert_eq!(marked.detail.as_deref(), Some(STOPPED_PART_WAY));
    }
}

/// The only copy of the audio is never deleted: with the best-sounding copy gone from its path and
/// no note naming it, the start pass touches no file. Fails if the undo removes the moved-in file
/// without the best-sounding copy at its own path.
#[tokio::test]
async fn the_only_copy_of_the_audio_is_never_deleted() {
    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::AfterStamp);
    keep.app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    // The best-sounding copy left its path with no note (moved away by hand, say).
    let away = f._dir.path().join("away.flac");
    std::fs::rename(f.path(A_BEST), &away).expect("moved away");

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(
        genre(&f, B_FLAC).as_deref(),
        Some("best copy"),
        "the only copy of the audio"
    );
    assert_eq!(trashed(&f.root).len(), 1, "the marked copy stays in the trash");
}

/// A Put back that stopped part way finishes by running it again: the first fails on the
/// best-sounding copy's half, the second puts back only that half. Fails if Put back cannot tell
/// a half already done from the disk.
#[tokio::test]
async fn a_put_back_that_stopped_part_way_finishes_by_running_it_again() {
    let f = Factory::new().await;
    let (best, _) = moved_and_finished(&f).await;
    std::fs::write(f.path(A_BEST), b"in the way").expect("written");

    let first = f.keep().app_move_back("B", "alice").await;
    let detail = first.detail.unwrap_or_default();
    assert!(
        detail.contains("the best-sounding copy is still in the trash"),
        "{detail}"
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));

    std::fs::remove_file(f.path(A_BEST)).expect("cleared");
    let state = f.reopen();
    let second = keep_of(&state).app_move_back("B", "alice").await;

    assert_eq!(second.detail.as_deref(), Some(PUT_BOTH_BACK), "{second:?}");
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert!(
        state
            .library_action_quarantine
            .read_note(&best)
            .expect("readable")
            .is_none()
    );
}

/// Put back never reads the action journal: it still works with the move's entries pushed out by
/// 2,001 later actions. Fails for any Put back that finds or resumes a move through the journal.
#[tokio::test]
async fn put_back_never_reads_the_action_journal() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;
    let file = ResolvedSongFile {
        navidrome_id: "Z".into(),
        absolute_path: f.path("Other/z.flac").to_string_lossy().into_owned(),
        size_bytes: 1,
        title: "Z".into(),
        artist: String::new(),
        album: String::new(),
        suffix: "flac".into(),
        duration_seconds: None,
        source: PathSource::None,
        album_artist: None,
        raw_path: None,
        library_id: None,
    };
    for n in 0..2001 {
        f.state.library_action_journal.record(KeepMarks::entry(
            &format!("Delete|Z|{n}"),
            LibraryAction::Delete,
            &file,
            "alice",
            false,
            UNSTAMPED,
        ));
    }

    let answer = f.keep().app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
}

/// Put back with the marked copy already back another way: the best-sounding copy comes back and
/// its place returns, the marked copy is left as it is. Fails if Put back refuses or moves the
/// marked copy again.
#[tokio::test]
async fn put_back_with_the_marked_copy_already_back() {
    let f = Factory::new().await;
    let (_, marked) = moved_and_finished(&f).await;
    std::fs::remove_file(f.path(B_FLAC)).expect("the moved-in file removed");
    assert!(
        f.state
            .library_action_quarantine
            .restore(&marked, Some(root_of(&f.state).as_str()))
            .moved
    );

    let answer = f.keep().app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    until("A's place came back", || {
        f.navidrome.tracks("p1") == ["x", "A", "y"]
    })
    .await;
}

/// Put back when a trashed copy is gone: either refusal comes before anything moves, and only an
/// undo that can never run loses its note. Fails if either check comes after a move.
#[tokio::test]
async fn put_back_when_a_trashed_copy_is_gone() {
    let f = Factory::new().await;
    let (best, marked) = moved(&f).await;
    std::fs::remove_file(&marked).expect("emptied by hand");
    let answer = f.keep().app_move_back("B", "alice").await;
    assert_eq!(answer.detail.as_deref(), Some(OLD_GONE), "{answer:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"));
    assert!(note_at(&f.state, &best).kept_move.is_some());

    let g = Factory::new().await;
    let (best, _) = moved(&g).await;
    std::fs::remove_file(&best).expect("emptied by hand");
    let answer = g.keep().app_move_back("B", "alice").await;
    assert_eq!(answer.detail.as_deref(), Some(OTHER_GONE), "{answer:?}");
    assert_eq!(genre(&g, B_FLAC).as_deref(), Some("best copy"));
    assert!(
        g.state
            .library_action_quarantine
            .read_note(&best)
            .expect("readable")
            .is_none()
    );
}

/// A changed file keeps the undo: Put back refuses and both notes stay. Fails if a refused Put
/// back deletes a note.
#[tokio::test]
async fn a_changed_file_keeps_the_undo() {
    let f = Factory::new().await;
    let (best, marked) = moved(&f).await;
    std::fs::write(f.path(B_FLAC), b"newer").expect("written");

    let answer = f.keep().app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(CHANGED_SINCE));
    assert!(note_at(&f.state, &best).kept_move.is_some());
    assert!(note_at(&f.state, &marked).kept_aside.is_some());
}

/// A tidy between a move and its Put back: the trash's walk that follows every tidy follows the
/// move's paths too, so both files come back in the new folder. Fails if the move's own paths do
/// not follow the tidy.
#[tokio::test]
async fn a_tidy_between_a_move_and_its_put_back() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;
    let (old, new) = (
        f.path("Massive Attack/Mezzanine"),
        f.path("Massive Attack/Mezzanine (1998)"),
    );
    std::fs::rename(&old, &new).expect("tidied");
    f.state.library_action_quarantine.move_paths_batch(
        &root_of(&f.state),
        &[(
            old.to_string_lossy().into_owned(),
            new.to_string_lossy().into_owned(),
        )],
    );

    let answer = f.keep().app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(
        tag(&new.join("03 Teardrop.flac"), "genre").as_deref(),
        Some("marked copy")
    );
    assert_eq!(genre(&f, A_BEST).as_deref(), Some("best copy"));
}

/// A tidy between a restore and its hand back: the restored note follows the copy to its new
/// folder, and the hand back asks Navidrome there. Fails if a tidy leaves restored notes behind
/// (the hand back would wait on the old path for good).
#[tokio::test]
async fn a_tidy_between_a_restore_and_its_hand_back() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    answering(&f.state, |_, _| None);
    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );
    let keep = f.keep();
    until("the hand back gave up for now", || {
        f.admin("A") == (false, 2) && keep.memory().1 == 0
    })
    .await;
    let (old, new) = (
        f.path("Massive Attack/Mezzanine"),
        f.path("Massive Attack/Mezzanine (1998)"),
    );
    std::fs::rename(&old, &new).expect("tidied");
    f.state.library_action_quarantine.move_paths_batch(
        &root_of(&f.state),
        &[(
            old.to_string_lossy().into_owned(),
            new.to_string_lossy().into_owned(),
        )],
    );
    let moved_to = new.join("03 Teardrop.flac").to_string_lossy().into_owned();
    let restored = f
        .state
        .library_action_quarantine
        .read_restored(&trash)
        .expect("readable")
        .expect("kept");
    assert_eq!(restored.original_path, moved_to);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = Arc::clone(&asked);
    answering(&f.state, move |_, path| {
        heard.lock().push(path.to_string());
        Some(true)
    });

    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;

    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
    assert!(
        asked.lock().iter().all(|path| *path == moved_to),
        "{:?}",
        asked.lock()
    );
}

// ---- the cache -------------------------------------------------------------------------------

/// The sweep takes an undo with its folder: the cache holds nothing for it, and there is no move
/// to put back. Fails if keep-marks keeps a swept move in memory.
#[tokio::test]
async fn the_sweep_takes_an_undo_with_its_folder() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let day = Path::new(&best).parent().expect("a day folder").to_path_buf();
    std::fs::remove_dir_all(&day).expect("swept");
    let keep = f.keep();
    let stop = CancellationToken::new();
    stop.cancel();

    keep.after_sweep(vec![day.to_string_lossy().into_owned()], stop)
        .await;

    assert_eq!(keep.memory(), (0, 0));
    assert_eq!(
        keep.app_move_back("B", "alice").await.detail.as_deref(),
        Some(NO_MOVE)
    );
}

/// The cache drops a path only on "not found": a permission error keeps it. Fails if any error
/// counts as gone.
#[tokio::test]
async fn the_cache_drops_a_path_only_on_not_found() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let keep = f.keep();
    let quarantine = &f.state.library_action_quarantine;
    let stop = CancellationToken::new();
    stop.cancel();

    quarantine.answer_stat(&best, std::io::ErrorKind::PermissionDenied);
    keep.after_sweep(Vec::new(), stop.clone()).await;
    assert_eq!(keep.memory().0, 1);

    quarantine.answer_stat(&best, std::io::ErrorKind::NotFound);
    keep.after_sweep(Vec::new(), stop).await;
    assert_eq!(keep.memory().0, 0);
}

/// The cache is only a cache: a keep-marks that never walked finds the move with one walk on its
/// first miss. Fails if Put back reads only memory.
#[tokio::test]
async fn the_cache_is_only_a_cache() {
    let f = Factory::new().await;
    moved(&f).await;
    let state = f.reopen();
    state.library_action_quarantine.reset_walks();

    let answer = keep_of(&state).app_move_back("B", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(state.library_action_quarantine.walks(), 1);
}

/// Neither a claim nor the walks a miss makes run on the async threads, and a claim never walks.
/// Fails if a claim walks the trash (every plain restore would walk it) or a miss walks inline.
#[test]
fn a_claim_never_walks_and_every_miss_walk_runs_off_the_async_threads() {
    fn body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source.find(name).expect(name);
        let rest = &source[start..];
        &rest[..rest.find("\n    }\n").expect("its end")]
    }
    let source = include_str!("keep_marks.rs").replace("\r\n", "\n");
    for claiming in ["async fn claim_for(", "async fn key_of("] {
        let body = body(&source, claiming);
        assert!(
            !body.contains("walk_kept") && !body.contains("walk_notes"),
            "{claiming}"
        );
    }
    // Every walk is in `walk_notes`, on the blocking pool, or in the start pass's disk work,
    // which runs only there.
    assert_eq!(source.matches(".walk_kept_roots(").count(), 3, "the walk sites");
    assert!(
        body(&source, "async fn walk_notes(").contains("spawn_blocking(move || quarantine.walk_kept_roots(")
    );
    assert_eq!(source.matches("start_disk(").count(), 2, "its one call");
    assert!(source.contains("spawn_blocking(move || me.start_disk("));
    for finding in [
        "async fn record_for(",
        "async fn record_naming(",
        "async fn retry(",
    ] {
        assert!(
            body(&source, finding).contains("self.walk_notes().await"),
            "{finding}"
        );
    }
    assert!(body(&source, "pub async fn has_move(").contains("self.record_for(target_id).await"));
}

// ---- two runners, one note ---------------------------------------------------------------------

/// Two runners never share a note: while a finish holds a move, its Put back and a restore of
/// either copy answer busy and move nothing, and afterwards the marked copy's restore runs the
/// Put back once. Fails without the one claim per move.
#[tokio::test]
async fn two_runners_never_share_a_note() {
    let f = Factory::new().await;
    moved(&f).await;
    let asked = Arc::new(tokio::sync::Notify::new());
    let go = Arc::new(tokio::sync::Notify::new());
    let (asked_tx, go_rx) = (Arc::clone(&asked), Arc::clone(&go));
    answering_with(&f.state, move |_, _| {
        let (asked, go) = (Arc::clone(&asked_tx), Arc::clone(&go_rx));
        Box::pin(async move {
            asked.notify_one();
            go.notified().await;
            Some(true)
        })
    });
    let keep = f.keep();
    let finishing = tokio::spawn({
        let keep = Arc::clone(&keep);
        async move { keep.finish_run(&["B".to_string()]).await }
    });
    asked.notified().await;

    let busy = Some(LibraryActionExecutor::BUSY_TEXT);
    assert_eq!(keep.app_move_back("B", "alice").await.detail.as_deref(), busy);
    assert_eq!(
        f.state
            .library_edits
            .app_restore("B", "alice")
            .await
            .detail
            .as_deref(),
        Some(crate::services::library::library_edit_service::BUSY_TEXT)
    );
    assert_eq!(
        f.state
            .library_edits
            .app_restore("A", "alice")
            .await
            .detail
            .as_deref(),
        Some(crate::services::library::library_edit_service::BUSY_TEXT)
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"));

    go.notify_one();
    let (failed, _) = finishing.await.expect("joined");
    assert!(failed.is_empty(), "{failed:?}");
    answering(&f.state, |_, _| Some(true));
    let answer = f.state.library_edits.app_restore("B", "alice").await;
    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
}

/// A restore cannot land between a carry's plan and its marks, and the plain restore claims
/// before it reads the note: held there, the Trash page's restore answers busy; afterwards it
/// takes everything back. Fails if the restore reads the note first (it would put the copy back
/// plainly and the carry would then land on a copy already back).
#[tokio::test]
async fn a_restore_cannot_land_between_a_carrys_plan_and_its_marks() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, true);
    f.mark("A", 2, 0);
    f.mark("B", 4, 0);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    let keep = f.keep();
    let marks = keep.marks("B").await;
    let outcome = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "B", "alice"))
        .await
        .expect("an outcome");
    let trash = outcome.quarantine_path.clone().expect("in the trash");
    let held = keep.hold_at(HoldAt::CarryPlanned);
    let carrying = tokio::spawn({
        let keep = Arc::clone(&keep);
        async move {
            keep.app_carry("B", "Teardrop", "A", &marks, Some(trash.as_str()))
                .await
        }
    });
    held.reached.await.expect("the plan is written");

    let busy = f.state.library_edits.app_restore("B", "alice").await;
    assert_eq!(
        busy.detail.as_deref(),
        Some(crate::services::library::library_edit_service::BUSY_TEXT)
    );

    let _ = held.release.send(());
    carrying.await.expect("joined");
    assert_eq!(f.admin("A"), (true, 4));
    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );
    until("the carry came off", || carry_undone(&f)).await;
}

/// No count cap and no memory per fix: 300 carries leave 300 notes and nothing in keep-marks.
/// Fails if keep-marks keeps a carry in memory.
#[tokio::test]
async fn no_count_cap_and_no_memory_per_fix() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    let members = f.members();
    let keep = f.keep();
    let root = root_of(&f.state);
    for n in 0..300 {
        let relative = format!("Removed/{n}.flac");
        std::fs::create_dir_all(f.path("Removed")).expect("a folder");
        std::fs::write(f.path(&relative), b"a copy").expect("written");
        let file = ResolvedSongFile {
            navidrome_id: format!("S{n}"),
            absolute_path: f.path(&relative).to_string_lossy().into_owned(),
            size_bytes: 6,
            title: format!("Song {n}"),
            artist: String::new(),
            album: String::new(),
            suffix: "flac".into(),
            duration_seconds: None,
            source: PathSource::None,
            album_artist: None,
            raw_path: None,
            library_id: None,
        };
        let out = f
            .state
            .library_action_quarantine
            .move_file(&file, &root, LibraryAction::Delete, "alice");
        let trash = out.quarantine_path.expect("in the trash");
        let reader = Reader::Member(format!("kim{n}"));
        let marks = [ReaderMarks::read(reader, starred())];
        keep.app_carry(
            &format!("S{n}"),
            &format!("Song {n}"),
            "A",
            &marks,
            Some(trash.as_str()),
        )
        .await;
    }

    let walk = f.state.library_action_quarantine.walk_kept(&root);
    assert_eq!(
        walk.notes
            .iter()
            .filter(|found| found.note.kept_carry.as_ref().is_some_and(|carry| carry.done))
            .count(),
        300
    );
    assert!(members.get("kim299", "A").starred);
    assert_eq!(keep.memory(), (0, 0));
}

// ---- the start pass and the hourly retry -------------------------------------------------------

/// The start pass stops on the stop token, leaving the move unfinished on disk. Fails if a stop
/// waits for Navidrome.
#[tokio::test]
async fn the_start_pass_stops_on_the_stop_token() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let state = f.reopen();
    let asked = Arc::new(tokio::sync::Notify::new());
    let told = Arc::clone(&asked);
    answering_with(&state, move |_, _| {
        told.notify_one();
        Box::pin(std::future::pending())
    });
    let stop = CancellationToken::new();
    let pass = tokio::spawn({
        let keep = keep_of(&state);
        let stop = stop.clone();
        async move { keep.start_pass(stop).await }
    });
    asked.notified().await;

    stop.cancel();

    tokio::time::timeout(Duration::from_secs(5), pass)
        .await
        .expect("the pass ended")
        .expect("joined");
    assert!(!note_at(&state, &best).kept_move.expect("the move").finished);
}

/// A run's summary waits for its hand backs, so the summary says how they went. Fails if the run
/// ends before a hand back it started.
#[tokio::test]
async fn a_runs_summary_waits_for_its_hand_backs() {
    let f = Factory::new().await;
    removed_with_carry(&f).await;
    answering(&f.state, |_, _| Some(false));
    let keep = f.keep();
    keep.begin_run();
    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );

    let (_, notes) = keep.finish_run(&[]).await;

    assert!(
        notes
            .iter()
            .any(|note| note.contains("Navidrome has not shown Teardrop again yet")),
        "{notes:?}"
    );
}

/// The start pass leaves a live run's move alone: made while its walk was held, the move is
/// neither confirmed nor carried by the pass, and the run's end confirms it once. Fails without
/// the owner rule.
#[tokio::test]
async fn the_start_pass_leaves_a_live_runs_move_alone() {
    let f = Factory::new().await;
    the_pair(&f);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    answering(&f.state, move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Some(true)
    });
    let keep = f.keep();
    let held = keep.hold_at(HoldAt::StartWalk);
    let pass = tokio::spawn({
        let keep = Arc::clone(&keep);
        async move { keep.start_pass(CancellationToken::new()).await }
    });
    held.reached.await.expect("the walk is held");
    keep.begin_run();
    assert_eq!(
        keep.app_move_sound("B", "A", "alice", &IndexMap::new())
            .await
            .state,
        "applied"
    );
    let _ = held.release.send(());
    pass.await.expect("joined");
    assert_eq!(asked.load(Ordering::SeqCst), 0);

    let (failed, _) = keep.finish_run(&["B".to_string()]).await;

    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
}

/// The start pass undoes another keep-marks' uncommitted move, not its own: the other's is put
/// back, this one's (its claims held by the test, as a live move holds them) is untouched. Fails
/// without the owner rule.
#[tokio::test]
async fn the_start_pass_undoes_another_owners_uncommitted_move_not_its_own() {
    let f = Factory::new().await;
    the_pair(&f);
    f.copy(
        "C",
        "Portishead/Dummy (Deluxe)/03 Glory Box.flac",
        &BEST,
        24,
        20,
        false,
    );
    f.copy("D", "Portishead/Dummy/03 Glory Box.flac", &MARKED, 16, 1, true);
    let old = f.keep();
    old.stop_at(StopAt::AfterStamp);
    assert_eq!(
        old.app_move_sound("B", "A", "alice", &IndexMap::new())
            .await
            .state,
        "stopped"
    );
    let state = f.reopen();
    let keep = keep_of(&state);
    keep.stop_at(StopAt::AfterStamp);
    assert_eq!(
        keep.app_move_sound("D", "C", "alice", &IndexMap::new())
            .await
            .state,
        "stopped"
    );
    let d = f.path("Portishead/Dummy/03 Glory Box.flac");
    let _live = state
        .library_action_executor
        .claim_songs(&[&d.to_string_lossy()])
        .expect("free");

    keep.start_pass(CancellationToken::new()).await;

    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(
        tag(&d, "genre").as_deref(),
        Some("best copy"),
        "the live move is left"
    );
}

/// The uncommitted undo claims and re-checks: with the marked copy's place claimed it is
/// skipped, and the hourly retry undoes it once the claim is let go. Fails if the undo acts
/// without the executor's claim.
#[tokio::test]
async fn the_uncommitted_undo_claims_and_re_checks() {
    let f = Factory::new().await;
    the_pair(&f);
    let old = f.keep();
    old.stop_at(StopAt::AfterStamp);
    old.app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    let state = f.reopen();
    let keep = keep_of(&state);
    let b = f.path(B_FLAC);
    let held = state
        .library_action_executor
        .claim_songs(&[&b.to_string_lossy()])
        .expect("free");

    keep.start_pass(CancellationToken::new()).await;
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"));

    drop(held);
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    assert!(keep.retry_running(), "the retry started");
    until("the retry ended", || !keep.retry_running()).await;
    assert_eq!(
        genre(&f, B_FLAC).as_deref(),
        Some("marked copy"),
        "the retry undid it"
    );
}

/// A finished move is confirmed once: neither the start pass nor the hourly retry asks again.
/// Fails if a finish does not skip a finished move.
#[tokio::test]
async fn a_finish_run_twice_confirms_once() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;
    let state = f.reopen();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    answering(&state, move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Some(true)
    });
    let keep = keep_of(&state);

    keep.start_pass(CancellationToken::new()).await;
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;

    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
}

/// A finish that stopped after its plan re-runs the plan: the rest of the planned marks are set,
/// only the planned places move, no new plan is made, and a later restore takes every planned
/// mark off. Fails if the finish plans again (it would read the rating already set as the kept
/// copy's own and leave it out, so the restore would leave it on).
#[tokio::test]
async fn a_finish_that_stopped_after_its_plan_re_runs_the_plan() {
    let f = Factory::new().await;
    let members = f.members();
    f.copy("A", A_BEST, &BEST, 24, 20, false);
    f.copy("B", B_FLAC, &MARKED, 16, 1, true);
    f.playlist("p1", "Evening", false, &["x", "A", "y"]);
    f.mark("A", 4, 0);
    members.set("kim", "A", rated(3));
    let keep = f.keep();
    keep.begin_run();
    assert_eq!(
        keep.app_move_sound("B", "A", "alice", &IndexMap::new())
            .await
            .state,
        "applied"
    );
    let (best, _) = trash_paths(&f.state);
    keep.stop_at(StopAt::AfterFirstPlannedRating);
    keep.finish_run(&["B".to_string()]).await;
    let plan = note_at(&f.state, &best).kept_carry.expect("the plan");
    assert!(!plan.done);
    assert_eq!(f.admin("B").1, 4, "the first planned rating landed");

    let state = f.reopen();
    let again = keep_of(&state);
    again.use_members(Arc::clone(&members) as Arc<dyn MemberMarks>);
    again.start_pass(CancellationToken::new()).await;

    let done = note_at(&state, &best).kept_carry.expect("the carry");
    assert!(done.done);
    assert_eq!(
        (done.ratings, done.stars, done.places),
        (plan.ratings, plan.stars, plan.places)
    );
    assert_eq!(members.get("kim", "B").rating, 3);
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);

    assert_eq!(
        state.library_edits.app_restore("A", "alice").await.state,
        "applied"
    );
    until("every planned mark came off", || {
        f.admin("B").1 == 0 && members.get("kim", "B").rating == 0
    })
    .await;
}

/// A carry a stop cut short is made at start by its plan: the planned place moves, a place the
/// kept copy has elsewhere since is left, and the carry is marked done. Fails if the start pass
/// skips cut-short carries or rewrites every place the copy has now.
#[tokio::test]
async fn a_carry_a_stop_cut_short_is_made_at_start_by_its_plan() {
    let f = Factory::new().await;
    f.copy("A", A_BEST, &BEST, 24, 1, false);
    f.copy("B", B_FLAC, &MARKED, 16, 20, false);
    f.playlist("p1", "Evening", false, &["x", "B", "y"]);
    f.playlist("p2", "Night", false, &["B"]);
    let outcome = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "B", "alice"))
        .await
        .expect("an outcome");
    let trash = outcome.quarantine_path.clone().expect("in the trash");
    f.state
        .library_action_quarantine
        .update_note(&trash, |note| {
            note.kept_carry = Some(KeptCarry {
                into: "A".into(),
                places: vec![crate::services::library::kept_notes::NotePlace {
                    playlist_id: "p1".into(),
                    position: 2,
                }],
                done: false,
                owner: "another server".into(),
                ..KeptCarry::default()
            });
        })
        .expect("written");

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);
    assert_eq!(f.navidrome.tracks("p2"), ["B"]);
    assert!(note_at(&state, &trash).kept_carry.is_some_and(|carry| carry.done));
}

/// The hourly retry finishes another owner's move Navidrome could not confirm at start. Fails
/// without the retry (the move waits for the next restart).
#[tokio::test]
async fn the_hourly_retry_finishes_another_owners_move() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let state = f.reopen();
    answering(&state, |_, _| None);
    let keep = keep_of(&state);
    keep.start_pass(CancellationToken::new()).await;
    assert!(!note_at(&state, &best).kept_move.expect("the move").finished);

    answering(&state, |_, _| Some(true));
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;

    assert!(note_at(&state, &best).kept_move.expect("the move").finished);
    assert_eq!(f.navidrome.tracks("p1"), ["x", "B", "y"]);
}

/// No answer from Navidrome never puts a good move back: the move stays, its entry is not marked
/// lost, its note is released for the retry, which then finishes it. Fails with a wait that reads
/// an outage as "not kept".
#[tokio::test]
async fn no_answer_from_navidrome_never_puts_a_good_move_back() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let target_key = note_at(&f.state, &best).kept_move.expect("the move").target_key;
    answering(&f.state, |_, _| None);
    let keep = f.keep();

    let (failed, notes) = keep.finish_run(&["B".to_string()]).await;

    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"));
    assert_ne!(row(&f.state, &target_key).history_kept, Some(false));
    let record = note_at(&f.state, &best).kept_move.expect("the move");
    assert!(!record.finished && record.owner.is_empty());
    assert!(
        notes
            .iter()
            .any(|note| note.contains("Navidrome did not answer, so Teardrop was not checked yet")),
        "{notes:?}"
    );

    answering(&f.state, |_, _| Some(true));
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;
    assert!(note_at(&f.state, &best).kept_move.expect("the move").finished);
}

/// An answer of "not there" still puts the move back, its entry Failed. Guards that the three-way
/// wait keeps today's put back.
#[tokio::test]
async fn an_answer_of_not_there_still_puts_the_move_back() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let target_key = note_at(&f.state, &best).kept_move.expect("the move").target_key;
    answering(&f.state, |_, _| Some(false));

    let (failed, _) = f.keep().finish_run(&["B".to_string()]).await;

    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(row(&f.state, &target_key).state, StoredActionState::Failed);
}

/// The retry skips while the start pass runs, and the pass finishes the move once. Fails if the
/// retry runs beside the start pass.
#[tokio::test]
async fn the_retry_skips_while_the_start_pass_runs() {
    let f = Factory::new().await;
    moved(&f).await;
    let state = f.reopen();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    answering(&state, move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Some(true)
    });
    let keep = keep_of(&state);
    let held = keep.hold_at(HoldAt::StartWalk);
    let pass = tokio::spawn({
        let keep = Arc::clone(&keep);
        async move { keep.start_pass(CancellationToken::new()).await }
    });
    held.reached.await.expect("the walk is held");

    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    assert_eq!(keep.retries(), 0);

    let _ = held.release.send(());
    pass.await.expect("joined");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// This owner's own unfinished carry is left alone by the retry and done by the next start's new
/// keep-marks. Fails if the retry or a live start pass makes this owner's carry again (the rating
/// a person set since would be overwritten).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn this_owners_own_unfinished_carry_is_left_alone() {
    let f = Factory::new().await;
    f.state
        .library_action_quarantine
        .fail_note_writes_when(|_, note| note.kept_carry.as_ref().is_some_and(|carry| carry.done));
    let trash = removed_with_carry(&f).await;
    f.state.library_action_quarantine.clear_note_write_failures();
    assert!(!note_at(&f.state, &trash).kept_carry.expect("the plan").done);
    f.mark("A", 1, 0);
    let keep = f.keep();

    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;
    assert_eq!(f.admin("A").1, 1);

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;
    assert_eq!(f.admin("A").1, 4);
    assert!(note_at(&state, &trash).kept_carry.is_some_and(|carry| carry.done));
}

/// A finish completes the entries a stop left Pending after the move committed. Fails if they
/// stay Pending (reconcile skips them).
#[tokio::test]
async fn a_finish_completes_leftover_pending_rows() {
    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::AfterCommit);
    assert_eq!(
        keep.app_move_sound("B", "A", "alice", &IndexMap::new())
            .await
            .state,
        "stopped"
    );
    let (best, _) = trash_paths(&f.state);
    let record = note_at(&f.state, &best).kept_move.expect("the move");

    let state = f.reopen();
    state.library_action_journal.reconcile(None);
    assert_eq!(row(&state, &record.audio_key).state, StoredActionState::Pending);
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(row(&state, &record.target_key).state, StoredActionState::Applied);
    assert_eq!(row(&state, &record.audio_key).state, StoredActionState::Applied);
}

/// Reconcile leaves keep-marks entries to the start pass, which undoes the stopped move and ends
/// its entry Failed. Fails if reconcile settles it (Applied, with the moved-in file in place).
#[tokio::test]
async fn reconcile_leaves_keep_marks_entries_to_the_start_pass() {
    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::AfterStamp);
    keep.app_move_sound("B", "A", "alice", &IndexMap::new()).await;

    let state = f.reopen();
    state.library_action_journal.reconcile(None);
    let marked = |state: &AppState| {
        state
            .library_action_journal
            .recent(10)
            .into_iter()
            .find(|row| row.key.contains("keep-marks:") && row.navidrome_id == "B")
            .expect("the marked copy's entry")
    };
    assert_eq!(marked(&state).state, StoredActionState::Pending);

    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(marked(&state).state, StoredActionState::Failed);
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
}

/// The uncommitted undo spares a person's file: a file of another size at the marked copy's place
/// is left, and the marked copy stays in the trash. Fails if the undo removes whatever is there.
#[tokio::test]
async fn the_uncommitted_undo_spares_a_persons_file() {
    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::BeforePostStamp);
    keep.app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    std::fs::write(f.path(B_FLAC), b"a person's own file").expect("written");

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert_eq!(
        std::fs::read(f.path(B_FLAC)).expect("there"),
        b"a person's own file"
    );
    assert_eq!(trashed(&f.root).len(), 1, "the marked copy stays in the trash");
}

/// A disk error is never "gone": Put back answers it and keeps both notes, and the start pass
/// keeps a note whose trashed file it cannot read. Fails if any error counts as gone.
#[tokio::test]
async fn a_disk_error_is_never_gone_in_put_back_or_the_start_pass() {
    let f = Factory::new().await;
    let (best, marked) = moved_and_finished(&f).await;
    let quarantine = &f.state.library_action_quarantine;
    quarantine.answer_stat(&best, std::io::ErrorKind::PermissionDenied);

    let answer = f.keep().app_move_back("B", "alice").await;
    let detail = answer.detail.unwrap_or_default();
    assert!(detail.starts_with(&format!("Could not read {best}")), "{detail}");
    assert!(note_at(&f.state, &best).kept_move.is_some());
    assert!(note_at(&f.state, &marked).kept_aside.is_some());

    let g = Factory::new().await;
    let trash = removed_with_carry(&g).await;
    let state = g.reopen();
    state
        .library_action_quarantine
        .answer_stat(&trash, std::io::ErrorKind::PermissionDenied);
    keep_of(&state).start_pass(CancellationToken::new()).await;
    assert!(note_at(&state, &trash).kept_carry.is_some());
}

/// Note paths outside their roots are refused: a library path outside the music folder and a
/// trash path that is no trash. Fails if Put back acts on a note's paths unchecked.
#[tokio::test]
async fn note_paths_outside_their_roots_are_refused() {
    for (field, words) in [
        ("TargetPath", "outside the music folder"),
        ("TargetTrash", "outside the server's trash"),
    ] {
        let f = Factory::new().await;
        let (best, _) = moved(&f).await;
        let elsewhere = match field {
            "TargetPath" => f.root.join("../outside.flac").to_string_lossy().into_owned(),
            _ => f.path("Albums/x.flac").to_string_lossy().into_owned(),
        };
        f.state
            .library_action_quarantine
            .update_note(&best, |note| {
                if let Some(record) = note.kept_move.as_mut() {
                    if field == "TargetPath" {
                        record.target_path = elsewhere.clone();
                    } else {
                        record.target_trash = elsewhere.clone();
                    }
                }
            })
            .expect("edited");

        let answer = f.keep().app_move_back("B", "alice").await;

        let detail = answer.detail.unwrap_or_default();
        assert!(
            detail.starts_with("Octo will not touch") && detail.contains(words),
            "{field}: {detail}"
        );
        assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"), "{field}");
        assert!(note_at(&f.state, &best).kept_move.is_some(), "{field}");
    }
}

// ---- moves an older build made ---------------------------------------------------------------

/// A move as an older build leaves it: its two notes without keep-marks parts, its entries as
/// `history_kept` says. Answers the two trash paths.
async fn moved_by_an_older_build(f: &Factory, kept: Option<bool>) -> (String, String) {
    let (best, marked) = moved(f).await;
    let record = note_at(&f.state, &best).kept_move.expect("the move");
    let quarantine = &f.state.library_action_quarantine;
    for trash in [&best, &marked] {
        quarantine
            .update_note(trash, |note| {
                note.kept_move = None;
                note.kept_aside = None;
                note.kept_carry = None;
            })
            .expect("an older note");
    }
    f.state.library_action_journal.complete(
        &record.target_key,
        StoredActionState::Applied,
        Some("Replaced."),
        None,
        kept,
        None,
    );
    f.state.library_action_journal.flush();
    (best, marked)
}

/// Moves made before the update can be put back: the start pass gives them notes from the
/// journal. Fails without the backfill ("There is no move of this song to put back.").
#[tokio::test]
async fn moves_made_before_the_update_can_be_put_back() {
    let f = Factory::new().await;
    let (best, marked) = moved_by_an_older_build(&f, Some(true)).await;

    let state = f.reopen();
    let keep = keep_of(&state);
    keep.start_pass(CancellationToken::new()).await;

    let record = note_at(&state, &best).kept_move.expect("a record");
    assert!(record.finished && record.from_applied_row);
    let aside = note_at(&state, &marked).kept_aside.expect("set aside");
    assert_eq!(aside.audio_trash.as_deref(), Some(best.as_str()));
    let placed = std::fs::metadata(f.path(B_FLAC)).expect("moved in");
    assert_eq!(aside.post_stamp().map(|stamp| stamp.size), Some(placed.len()));
    assert_eq!(
        keep.app_move_back("B", "alice").await.detail.as_deref(),
        Some(PUT_BOTH_BACK)
    );

    let g = Factory::new().await;
    let (best, _) = moved_by_an_older_build(&g, None).await;
    let state = g.reopen();
    answering(&state, |_, _| None);
    let keep = keep_of(&state);
    keep.start_pass(CancellationToken::new()).await;
    assert!(!note_at(&state, &best).kept_move.expect("a record").finished);
    answering(&state, |_, _| Some(true));
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;
    assert!(note_at(&state, &best).kept_move.expect("a record").finished);
}

/// A backfilled pair is done once and needs both files: a second start writes nothing, and a
/// pair whose marked copy left the trash gets no notes. Fails if every start writes again, or a
/// half pair gets a record.
#[tokio::test]
async fn a_backfilled_pair_is_done_once_and_needs_both_files() {
    let f = Factory::new().await;
    let (best, marked) = moved_by_an_older_build(&f, Some(true)).await;
    keep_of(&f.reopen()).start_pass(CancellationToken::new()).await;
    let once = (
        std::fs::read(format!("{best}.octo-action.json")).expect("a note"),
        std::fs::read(format!("{marked}.octo-action.json")).expect("a note"),
    );
    keep_of(&f.reopen()).start_pass(CancellationToken::new()).await;
    let twice = (
        std::fs::read(format!("{best}.octo-action.json")).expect("a note"),
        std::fs::read(format!("{marked}.octo-action.json")).expect("a note"),
    );
    assert_eq!(once, twice);

    let g = Factory::new().await;
    let (best, marked) = moved_by_an_older_build(&g, Some(true)).await;
    std::fs::remove_file(&marked).expect("left the trash");
    let state = g.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;
    assert!(note_at(&state, &best).kept_move.is_none());
}

/// A restart in a test is a new owner: B's start pass finishes A's move as another's, while A's
/// own start pass leaves A's second move alone. Fails with one id for every keep-marks.
#[tokio::test]
async fn a_restart_in_a_test_is_a_new_owner() {
    let f = Factory::new().await;
    let (best, _) = moved(&f).await;
    let first = f.keep();
    let state = f.reopen();
    let second = keep_of(&state);
    assert_ne!(first.owner(), second.owner());
    assert_eq!(
        note_at(&state, &best).kept_move.expect("the move").owner,
        first.owner()
    );

    first.start_pass(CancellationToken::new()).await;
    assert!(
        !note_at(&f.state, &best).kept_move.expect("the move").finished,
        "its own move"
    );

    second.start_pass(CancellationToken::new()).await;
    assert!(
        note_at(&state, &best).kept_move.expect("the move").finished,
        "another's move"
    );
}

/// A move the update's restart cut off is backfilled unfinished, finished by the next check, and
/// can be put back. Fails without the Pending case (no record, and the entry stays Pending).
#[tokio::test]
async fn a_move_the_updates_restart_cut_off_is_backfilled_unfinished() {
    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::AfterCommit);
    keep.app_move_sound("B", "A", "alice", &IndexMap::new()).await;
    let (best, marked) = trash_paths(&f.state);
    let record = note_at(&f.state, &best).kept_move.expect("the move");
    for trash in [&best, &marked] {
        f.state
            .library_action_quarantine
            .update_note(trash, |note| {
                note.kept_move = None;
                note.kept_aside = None;
            })
            .expect("an older note");
    }
    f.state.library_action_journal.complete(
        &record.audio_key,
        StoredActionState::Applied,
        Some("Removed."),
        Some(best.as_str()),
        None,
        None,
    );
    f.state.library_action_journal.flush();

    let state = f.reopen();
    let again = keep_of(&state);
    again.start_pass(CancellationToken::new()).await;

    assert!(
        note_at(&state, &best)
            .kept_move
            .is_some_and(|record| record.finished)
    );
    assert_eq!(row(&state, &record.target_key).state, StoredActionState::Applied);
    assert_eq!(
        again.app_move_back("B", "alice").await.detail.as_deref(),
        Some(PUT_BOTH_BACK)
    );
}

/// The backfill writes the move's record first, and the next start writes the marked copy's
/// note it left, undoing nothing. Fails if the marked copy's note goes first (it reads as a move
/// that did not commit) or a pair counts as done once either note has a part.
#[tokio::test]
async fn the_backfill_writes_its_record_first_and_finishes_a_half_backfill() {
    let f = Factory::new().await;
    let (best, marked) = moved_by_an_older_build(&f, Some(true)).await;
    let state = f.reopen();
    let keep = keep_of(&state);
    keep.stop_at(StopAt::BetweenBackfillWrites);
    keep.start_pass(CancellationToken::new()).await;
    assert!(note_at(&state, &best).kept_move.is_some());
    assert!(note_at(&state, &marked).kept_aside.is_none());
    let record = std::fs::read(format!("{best}.octo-action.json")).expect("a note");

    let state = f.reopen();
    keep_of(&state).start_pass(CancellationToken::new()).await;

    assert!(note_at(&state, &marked).kept_aside.is_some());
    assert_eq!(
        std::fs::read(format!("{best}.octo-action.json")).expect("a note"),
        record
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"), "nothing undone");
}

/// A move an older build finished that Navidrome does not show is left as it is; one it shows has
/// its places moved. Fails if the finish puts back a move the older build finished.
#[tokio::test]
async fn a_backfilled_applied_move_navidrome_does_not_show_is_left_as_it_is() {
    for shown in [false, true] {
        let f = Factory::new().await;
        let (best, _) = moved_by_an_older_build(&f, None).await;
        let state = f.reopen();
        answering(&state, move |_, _| Some(shown));

        keep_of(&state).start_pass(CancellationToken::new()).await;

        assert_eq!(genre(&f, B_FLAC).as_deref(), Some("best copy"), "{shown}");
        assert!(
            note_at(&state, &best).kept_move.expect("a record").finished,
            "{shown}"
        );
        let places = if shown { ["x", "B", "y"] } else { ["x", "A", "y"] };
        assert_eq!(f.navidrome.tracks("p1"), places, "{shown}");
    }
}

/// A hand back with no answer keeps its note for the hourly retry, which puts the place back; an
/// answer of "not there" deletes the note with today's words. Fails with a wait that reads an
/// outage as "not shown" (the place would stay on the other copy for good).
#[tokio::test]
async fn a_hand_back_with_no_answer_keeps_its_note() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    answering(&f.state, |_, _| None);
    assert_eq!(
        f.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );
    until("the star and rating came off", || f.admin("A") == (false, 2)).await;
    let keep = f.keep();
    until("the hand back gave up", || keep.memory().1 == 0).await;
    let kept = f
        .state
        .library_action_quarantine
        .read_restored(&trash)
        .expect("readable")
        .expect("kept");
    assert!(kept.kept_carry.is_some_and(|carry| !carry.places.is_empty()));
    assert_eq!(f.navidrome.tracks("p1"), ["x", "A", "y"]);

    answering(&f.state, |_, _| Some(true));
    keep.after_sweep(Vec::new(), CancellationToken::new()).await;
    until("the retry ended", || !keep.retry_running()).await;
    assert!(carry_undone(&f));
    assert!(
        f.state
            .library_action_quarantine
            .read_restored(&trash)
            .expect("readable")
            .is_none()
    );

    let g = Factory::new().await;
    let trash = removed_with_carry(&g).await;
    answering(&g.state, |_, _| Some(false));
    assert_eq!(
        g.state.library_edits.app_restore("B", "alice").await.state,
        "applied"
    );
    until("the note went", || {
        g.state
            .library_action_quarantine
            .read_restored(&trash)
            .is_ok_and(|note| note.is_none())
    })
    .await;
    assert_eq!(g.navidrome.tracks("p1"), ["x", "A", "y"]);
}

/// Leftover keep-marks entries no note names are settled by reconcile's own rules, and one newer
/// than the walk stays Pending. Fails if they are skipped (Pending for good) or settled with a
/// restore (a file would move).
#[tokio::test]
async fn leftover_keep_marks_rows_are_settled_by_todays_rules() {
    let f = Factory::new().await;
    f.copy("R", "Leftovers/revealed.flac", &BEST, 24, 1, false);
    f.copy("S", "Leftovers/source.flac", &BEST, 24, 1, false);
    let file = |id: &str, relative: &str| ResolvedSongFile {
        navidrome_id: id.into(),
        absolute_path: f.path(relative).to_string_lossy().into_owned(),
        size_bytes: 1,
        title: id.into(),
        artist: String::new(),
        album: String::new(),
        suffix: "flac".into(),
        duration_seconds: None,
        source: PathSource::None,
        album_artist: None,
        raw_path: None,
        library_id: None,
    };
    let journal = &f.state.library_action_journal;
    let mut revealed = KeepMarks::entry(
        "BetterQuality|R|keep-marks:1",
        LibraryAction::BetterQuality,
        &file("R", "Leftovers/gone-now.flac"),
        "alice",
        false,
        UNSTAMPED,
    );
    revealed.revealed_path = Some(f.path("Leftovers/revealed.flac").to_string_lossy().into_owned());
    journal.record(revealed);
    journal.record(KeepMarks::entry(
        "BetterQuality|S|keep-marks:2",
        LibraryAction::BetterQuality,
        &file("S", "Leftovers/source.flac"),
        "alice",
        false,
        UNSTAMPED,
    ));
    let root = root_of(&f.state);
    std::fs::write(f.path("Leftovers/trashed.flac"), b"trashed").expect("written");
    let out = f.state.library_action_quarantine.move_file(
        &file("T", "Leftovers/trashed.flac"),
        &root,
        LibraryAction::Delete,
        "alice",
    );
    let mut deleted = KeepMarks::entry(
        "Delete|T|keep-marks:3",
        LibraryAction::Delete,
        &file("T", "Leftovers/trashed.flac"),
        "alice",
        true,
        UNSTAMPED,
    );
    deleted.quarantine_path = out.quarantine_path.clone();
    journal.record(deleted);
    journal.flush();
    std::fs::remove_file(format!(
        "{}.octo-action.json",
        out.quarantine_path.as_deref().expect("trashed")
    ))
    .expect("no note names it");

    let state = f.reopen();
    let keep = keep_of(&state);
    let held = keep.hold_at(HoldAt::StartWalk);
    let pass = tokio::spawn({
        let keep = Arc::clone(&keep);
        async move { keep.start_pass(CancellationToken::new()).await }
    });
    held.reached.await.expect("the walk is held");
    tokio::time::sleep(Duration::from_millis(5)).await;
    state.library_action_journal.record(KeepMarks::entry(
        "Delete|U|keep-marks:4",
        LibraryAction::Delete,
        &file("U", "Leftovers/live.flac"),
        "alice",
        true,
        UNSTAMPED,
    ));
    let _ = held.release.send(());
    pass.await.expect("joined");

    // Settled by reconcile's own rules (its own tests pin which state each gets).
    let state_of = |key: &str| row(&state, key).state;
    for key in [
        "BetterQuality|R|keep-marks:1",
        "BetterQuality|S|keep-marks:2",
        "Delete|T|keep-marks:3",
    ] {
        assert_ne!(state_of(key), StoredActionState::Pending, "{key}");
    }
    assert_eq!(state_of("Delete|U|keep-marks:4"), StoredActionState::Pending);
    assert!(f.path("Leftovers/source.flac").exists(), "nothing moved");
}

/// A plain restore never walks the trash to pick its claim: 50 plain removals come back with no
/// walk. Fails with a claim that looks the trash path up by walking (50 walks).
#[tokio::test]
async fn a_plain_restore_never_walks_the_trash() {
    let f = Factory::new().await;
    let root = root_of(&f.state);
    let quarantine = &f.state.library_action_quarantine;
    std::fs::create_dir_all(f.path("Plain")).expect("a folder");
    for n in 0..50 {
        let relative = format!("Plain/{n}.flac");
        std::fs::write(f.path(&relative), b"plain").expect("written");
        quarantine.move_file(
            &ResolvedSongFile {
                navidrome_id: format!("P{n}"),
                absolute_path: f.path(&relative).to_string_lossy().into_owned(),
                size_bytes: 5,
                title: format!("Plain {n}"),
                artist: String::new(),
                album: String::new(),
                suffix: "flac".into(),
                duration_seconds: None,
                source: PathSource::None,
                album_artist: None,
                raw_path: None,
                library_id: None,
            },
            &root,
            LibraryAction::Delete,
            "alice",
        );
    }
    {
        let quarantine = Arc::clone(quarantine);
        let journal = Arc::clone(&f.state.library_action_journal);
        let root = root.clone();
        tokio::task::spawn_blocking(move || quarantine.fill_index(&root, &journal))
            .await
            .expect("filled");
    }
    quarantine.reset_walks();

    for n in 0..50 {
        let answer = f.state.library_edits.app_restore(&format!("P{n}"), "alice").await;
        assert_eq!(answer.state, "applied", "{n}: {answer:?}");
    }

    assert_eq!(quarantine.walks(), 0);
    assert!(f.path("Plain/49.flac").exists());
}

// ---- the hourly retry, as its own task ---------------------------------------------------------

/// The move pairs `n` copies make: the best sound Ai moved into the marked Bi, each by `keep`.
async fn moves_of(f: &Factory, n: usize) {
    let keep = f.keep();
    for i in 0..n {
        let best = format!("Artist {i}/Deluxe/01 Song.flac");
        let marked = format!("Artist {i}/Album/01 Song.flac");
        f.copy(&format!("A{i}"), &best, &BEST, 24, 20, false);
        f.copy(&format!("B{i}"), &marked, &MARKED, 16, 1, true);
        let answer = keep
            .app_move_sound(&format!("B{i}"), &format!("A{i}"), "alice", &IndexMap::new())
            .await;
        assert_eq!(answer.state, "applied", "{answer:?}");
    }
}

/// A held retry never runs twice, and a stop ends it: a second sweep starts no second retry
/// while the first waits on Navidrome, and cancelling the token ends it with the move still
/// unfinished. Fails if each sweep starts a retry, or the retry ignores the token.
#[tokio::test]
async fn a_held_retry_never_runs_twice_and_a_stop_ends_it() {
    let f = Factory::new().await;
    moves_of(&f, 1).await;
    let state = f.reopen();
    let asked = Arc::new(tokio::sync::Notify::new());
    let told = Arc::clone(&asked);
    answering_with(&state, move |_, _| {
        told.notify_one();
        Box::pin(std::future::pending())
    });
    let keep = keep_of(&state);
    let stop = CancellationToken::new();

    keep.after_sweep(Vec::new(), stop.clone()).await;
    asked.notified().await;
    keep.after_sweep(Vec::new(), stop.clone()).await;
    assert_eq!(keep.retries(), 1);

    stop.cancel();
    tokio::time::timeout(
        Duration::from_secs(1),
        until("the retry ended", || !keep.retry_running()),
    )
    .await
    .expect("ended at once");
    let (best, _) = trash_paths(&state);
    assert!(!note_at(&state, &best).kept_move.expect("the move").finished);
}

/// Checks that hold until `target` of them are in flight at once, at most a second, and answer
/// shown only then; answers how many were in flight at most.
fn side_by_side(state: &AppState, target: usize) -> Arc<AtomicUsize> {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let (now, high) = (Arc::clone(&in_flight), Arc::clone(&most));
    answering_with(state, move |_, _| {
        let (now, high) = (Arc::clone(&now), Arc::clone(&high));
        Box::pin(async move {
            let here = now.fetch_add(1, Ordering::SeqCst) + 1;
            high.fetch_max(here, Ordering::SeqCst);
            let mut reached = false;
            for _ in 0..100 {
                if now.load(Ordering::SeqCst) >= target {
                    reached = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Wait for the rest of this group to see it too before leaving.
            tokio::time::sleep(Duration::from_millis(20)).await;
            now.fetch_sub(1, Ordering::SeqCst);
            reached.then_some(true)
        })
    });
    most
}

/// The retry and the start pass confirm moves side by side, at most eight at once. Fails if
/// either confirms one after another (no check ever sees three in flight, so each times out and
/// stays unfinished) or without the bound (nine in flight).
#[tokio::test]
async fn the_retry_and_the_start_pass_confirm_side_by_side_at_most_eight() {
    for start in [false, true] {
        let f = Factory::new().await;
        moves_of(&f, 3).await;
        let state = f.reopen();
        side_by_side(&state, 3);
        let keep = keep_of(&state);
        if start {
            keep.start_pass(CancellationToken::new()).await;
        } else {
            keep.after_sweep(Vec::new(), CancellationToken::new()).await;
            until("the retry ended", || !keep.retry_running()).await;
        }
        let walk = state.library_action_quarantine.walk_kept(&root_of(&state));
        let finished = walk
            .notes
            .iter()
            .filter_map(|found| found.note.kept_move.as_ref())
            .filter(|record| record.finished)
            .count();
        assert_eq!(finished, 3, "start {start}");
    }
    for start in [false, true] {
        let f = Factory::new().await;
        moves_of(&f, 9).await;
        let state = f.reopen();
        let most = side_by_side(&state, 8);
        let keep = keep_of(&state);
        if start {
            keep.start_pass(CancellationToken::new()).await;
        } else {
            keep.after_sweep(Vec::new(), CancellationToken::new()).await;
            until("the retry ended", || !keep.retry_running()).await;
        }
        assert_eq!(most.load(Ordering::SeqCst), 8, "start {start}");
    }
}

// ---- words -------------------------------------------------------------------------------------

/// The words Put back and the start pass say are plain and use no dash.
#[test]
fn the_undo_words_are_plain_and_use_no_dash() {
    for line in [
        NO_MOVE,
        PUT_BOTH_BACK,
        OTHER_GONE,
        OLD_GONE,
        NOT_KEPT,
        NOT_KEPT_CHANGED,
        STOPPED_PART_WAY,
        could_not_read("/music/a.flac", "Permission denied").as_str(),
    ] {
        assert!(
            !(line.contains('\u{2014}') || line.contains('\u{2013}') || line.contains(" - ")),
            "{line}"
        );
    }
}

// ---- end to end through the restore every page calls -------------------------------------------

/// Pushes every entry the journal had out of it with 2,001 later actions of another song.
fn push_past_the_cap(state: &AppState) {
    let file = ResolvedSongFile {
        navidrome_id: "Z".into(),
        absolute_path: "/elsewhere/z.flac".into(),
        size_bytes: 1,
        title: "Z".into(),
        artist: String::new(),
        album: String::new(),
        suffix: "flac".into(),
        duration_seconds: None,
        source: PathSource::None,
        album_artist: None,
        raw_path: None,
        library_id: None,
    };
    for n in 0..2001 {
        state.library_action_journal.record(KeepMarks::entry(
            &format!("Delete|Z|pushed-{n}"),
            LibraryAction::Delete,
            &file,
            "alice",
            false,
            UNSTAMPED,
        ));
    }
    state.library_action_journal.flush();
}

/// An outside song Octo knew a file as.
fn outside(id: &str) -> crate::services::local::LocalSongMapping {
    crate::services::local::LocalSongMapping {
        external_provider: "soulseek".into(),
        external_id: id.into(),
        local_path: "/elsewhere/old.flac".into(),
        title: "Teardrop".into(),
        artist: "Massive Attack".into(),
        album: "Mezzanine".into(),
        ..Default::default()
    }
}

/// Whether the library maps the outside song `id` to `path`.
async fn maps(state: &AppState, id: &str, path: &Path) -> bool {
    state
        .local_library
        .get_mappings()
        .await
        .iter()
        .any(|mapping| mapping.external_id == id && Path::new(&mapping.local_path) == path)
}

/// The Move back step's check: a move answers there is something to put back, and nothing once
/// it was put back another way (a Trash page restore). Fails if `has_move` reads a move put back
/// since (the undo run would try it again).
#[tokio::test]
async fn has_move_follows_a_put_back_made_another_way() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;
    let keep = f.keep();
    assert!(keep.has_move("B").await);

    let answer = f.state.library_edits.app_restore("A", "alice").await;

    assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{answer:?}");
    assert!(!keep.has_move("B").await);
}

/// Trash in an older trash folder: a removal and a move whose notes sit in `old-bin`, a name an
/// earlier setting used, are found by the start pass and the index although the setting names
/// another folder now. The removal, its journal entry gone, is listed and put back; the move,
/// another owner's and unfinished, is finished. Fails if the walks read only today's trash folder
/// (the removal is "not in the server's trash" and the move is never finished).
#[tokio::test]
async fn the_walks_read_older_trash_folders_too() {
    let f = Factory::new().await;
    let set_folder = |name: &str| {
        let mut settings = (*f.state.settings.current()).clone();
        settings.library_actions.quarantine_directory = name.to_string();
        f.state.settings.set(settings);
    };
    set_folder("old-bin");
    let quarantine = &f.state.library_action_quarantine;
    assert!(quarantine.trash_folder_names().contains(&"old-bin".to_string()));
    let (best, _) = moved(&f).await;
    f.copy("C", C_FLAC, &MARKED, 16, 5, false);
    let removed = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "C", "alice"))
        .await
        .expect("an outcome");
    let trash = removed.quarantine_path.clone().expect("in the trash");
    assert!(
        trash.contains("/old-bin/") && best.contains("/old-bin/"),
        "{trash} {best}"
    );
    quarantine
        .update_note(&best, |note| {
            if let Some(record) = note.kept_move.as_mut() {
                record.owner = "another server".into();
            }
        })
        .expect("another owner's");
    set_folder(".octo-trash");
    push_past_the_cap(&f.state);

    f.keep().start_pass(CancellationToken::new()).await;

    assert!(note_at(&f.state, &best).kept_move.expect("the move").finished);
    let listed = f.state.library_edits.trash();
    assert!(
        listed.iter().any(|song| song.id == "C" && song.key.is_none()),
        "{listed:?}"
    );
    let answer = f.state.library_edits.app_restore("C", "alice").await;
    assert_eq!(answer.state, "applied", "{answer:?}");
    assert!(f.path(C_FLAC).exists());
}

/// A carried removal put back through the Trash page's restore, with the real keep-marks: the
/// outside songs point at the copy again, its entry is `Restored`, one scan is asked for, and then
/// the marks come off. Fails if the routed restore skips the plain restore's steps (mappings lost,
/// the entry left Applied, no scan) or never hands the marks back.
#[tokio::test]
async fn a_routed_carry_restore_does_the_plain_restores_steps() {
    let f = Factory::new().await;
    let trash = removed_with_carry(&f).await;
    f.state
        .library_action_quarantine
        .record_mappings(&trash, &[outside("teardrop-b")]);
    let removal = f
        .state
        .library_action_journal
        .recent(10)
        .into_iter()
        .find(|row| row.navidrome_id == "B" && row.action == LibraryAction::Delete)
        .expect("the removal's entry");
    let rescan = &f.state.library_rescan;
    let (asked, scheduled) = (rescan.asked(), rescan.scheduled());

    let answer = f.state.library_edits.app_restore("B", "alice").await;

    assert_eq!(answer.state, "applied", "{answer:?}");
    assert!(maps(&f.state, "teardrop-b", &f.path(B_FLAC)).await);
    assert_eq!(row(&f.state, &removal.key).state, StoredActionState::Restored);
    assert_eq!(rescan.scheduled(), scheduled + 1, "one scan for the put back");
    assert!(rescan.asked() > asked, "the put back asked for a scan");
    until("the carry came off", || carry_undone(&f)).await;
}

/// A move put back through the Trash page's restore of either copy, with the real keep-marks:
/// both entries `Restored`, the best-sounding copy's outside songs point at it again, one scan
/// is asked for. Fails if the routed Put back skips a half's mappings or entry, or the scan.
#[tokio::test]
async fn a_routed_put_back_does_both_halves_steps_and_asks_for_a_scan() {
    for id in ["A", "B"] {
        let f = Factory::new().await;
        let (best, _) = moved_and_finished(&f).await;
        f.state
            .library_action_quarantine
            .record_mappings(&best, &[outside("teardrop-a")]);
        let record = note_at(&f.state, &best).kept_move.expect("the move");
        let rescan = &f.state.library_rescan;
        let (asked, scheduled) = (rescan.asked(), rescan.scheduled());

        let answer = f.state.library_edits.app_restore(id, "alice").await;

        assert_eq!(answer.detail.as_deref(), Some(PUT_BOTH_BACK), "{id}: {answer:?}");
        assert_eq!(
            row(&f.state, &record.target_key).state,
            StoredActionState::Restored,
            "{id}"
        );
        assert_eq!(
            row(&f.state, &record.audio_key).state,
            StoredActionState::Restored,
            "{id}"
        );
        assert!(maps(&f.state, "teardrop-a", &f.path(A_BEST)).await, "{id}");
        assert_eq!(
            rescan.scheduled(),
            scheduled + 1,
            "{id}: one scan for the put back"
        );
        assert!(rescan.asked() > asked, "{id}: the put back asked for a scan");
    }
}

/// Trash past the journal's cap, with the real keep-marks: a move and a carried removal whose
/// entries 2,001 later actions pushed out are still put back through the restore every page
/// calls, the move as a Put back and the removal with its marks taken off. Fails if the restore
/// finds trashed songs only through the journal ("This song is not in the server's trash.").
#[tokio::test]
async fn trash_past_the_journal_cap_is_put_back_with_its_undo() {
    let f = Factory::new().await;
    moved_and_finished(&f).await;
    f.copy("D", C_FLAC, &MARKED, 16, 5, false);
    f.mark("D", 4, 0);
    let keep = f.keep();
    let marks = keep.marks("D").await;
    let removed = f
        .state
        .library_action_executor
        .apply_app(LibraryActionRequest::app(LibraryAction::Delete, "D", "alice"))
        .await
        .expect("an outcome");
    let trash = removed.quarantine_path.clone().expect("in the trash");
    keep.app_carry("D", "Teardrop", "B", &marks, Some(trash.as_str()))
        .await;
    assert_eq!(f.admin("B").1, 4);
    push_past_the_cap(&f.state);

    let moved_back = f.state.library_edits.app_restore("A", "alice").await;
    let removal_back = f.state.library_edits.app_restore("D", "alice").await;

    assert_eq!(
        moved_back.detail.as_deref(),
        Some(PUT_BOTH_BACK),
        "{moved_back:?}"
    );
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
    assert_eq!(removal_back.state, "applied", "{removal_back:?}");
    assert!(f.path(C_FLAC).exists());
    until("the carried rating came off", || f.admin("B").1 == 0).await;
}

#[tokio::test]
async fn start_pass_waits_for_reconciled_and_music_root_outer_loop() {
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::ScriptedChecker;

    let f = Factory::new().await;
    the_pair(&f);
    let keep = f.keep();
    keep.stop_at(StopAt::AfterStamp);
    assert_eq!(
        keep.app_move_sound("B", "A", "alice", &IndexMap::new())
            .await
            .state,
        "stopped"
    );

    let mut settings = (*f.state.settings.current()).clone();
    settings.gate.gate_probe_start_ms = 5;
    settings.gate.gate_probe_cap_ms = 20;
    let checker = Arc::new(ScriptedChecker::new(f.root.clone(), f._dir.path().join("pool")));
    checker.set_wait(Target::MusicRoot, "The music folder is not answering.", false);

    // Build a reopened app with startup adoption held so start_pass proves both waits.
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(f._dir.path().join("config")),
            raw_settings: vec![(
                "Library:DownloadPath".into(),
                f.root.to_string_lossy().into_owned(),
            )],
            gate_checker: Some(checker.clone()),
            hold_action_reconcile: true,
            ..Default::default()
        },
    );
    configure(&state, &f.navidrome);

    let stop = CancellationToken::new();
    let started = tokio::spawn({
        let keep = keep_of(&state);
        let stop = stop.clone();
        async move { keep.start_pass(stop).await }
    });

    // While reconciled is false, start_pass must not touch or check the music root.
    tokio::task::yield_now().await;
    assert_eq!(
        checker.checks_for(Target::MusicRoot),
        0,
        "start_pass must await journal.reconciled() before checking the music root"
    );

    // Run startup adoption while the music root is still closed: reconciled flips true and
    // start_pass checks and parks on the closed root.
    state.library_action_executor.start_runtime();
    until("start_pass parked on closed music root", || {
        checker.checks_for(Target::MusicRoot) >= 1 && state.placement_gate.parked(Target::MusicRoot) >= 1
    })
    .await;

    // Reopen the music root: start_pass runs start_disk and undoes the uncommitted move.
    checker.set_pass(Target::MusicRoot);
    started.await.expect("start_pass finished");
    assert_eq!(genre(&f, B_FLAC).as_deref(), Some("marked copy"));
}
