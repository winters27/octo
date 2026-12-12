//! App edits as Manage runs: the `app` run a retag starts, the answers a finished run gives, an
//! admin's stop, undo of the caller's own run only, restore from a remove run's trash, and the
//! edits that stay with the edit service.

use indexmap::IndexMap;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::app_runs::{
    ALREADY_THERE, AnswerKind, AppAsk, AppEdit, CHANGED, COVER_ADDED, ItemEnd, JOIN_LABEL, JOINED,
    RETAG_LABEL, RunEnd, SAME, STILL_APART, STILL_WORKING, STOPPED, SongFile, Started, TrashedItem,
    UNDO_CHANGED, UndoTarget, answer_of, app_set, app_values, found_words, join_check, trashed_item,
    undo_target,
};
use super::art::{ArtPlan, CoverSources, covers_dir};
use super::image_in::Picture;
use super::test_fixture::{Fixture, SongSpec};
use crate::services::health::health_words::{CROSS_LIBRARY_LINE, OLD_APP_LINE};
use crate::services::library::library_action_policy::{LibraryActionPolicy, RunCaller};
use crate::services::own_library::schema::test_db;
use octo_core::settings::LibraryActionSettings;

const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn ask(id: &str, user: &str, edit: AppEdit) -> AppAsk {
    AppAsk {
        song_id: id.to_string(),
        username: user.to_string(),
        edit,
        policy: LibraryActionPolicy::for_run(
            &RunCaller::App {
                user: Some(user.to_string()),
            },
            &LibraryActionSettings::default(),
        ),
    }
}

fn changes(pairs: &[(&str, &str)]) -> IndexMap<String, Option<String>> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), Some((*value).to_string())))
        .collect()
}

/// A library with songs `s1` and `s2`; answers their keys.
async fn songs(fixture: &Fixture) -> (i64, i64) {
    let lib = fixture.add_library("Music").await;
    let one = fixture.add_song(SongSpec::new(lib, "s1", "One")).await;
    let two = fixture.add_song(SongSpec::new(lib, "s2", "Two")).await;
    (one, two)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunRow {
    run: String,
    kind: String,
    state: String,
    label: String,
    by: String,
    target: Option<String>,
    undone_by: Option<String>,
    set: Option<String>,
}

async fn runs(fixture: &Fixture) -> Vec<RunRow> {
    fixture
        .store
        .read(|conn| {
            let mut rows = conn.prepare(
                "SELECT run, kind, state, label, started_by, target_run, undone_by, set_json FROM edit_run \
                 ORDER BY rowid",
            )?;
            rows.query_map([], |row| {
                Ok(RunRow {
                    run: row.get(0)?,
                    kind: row.get(1)?,
                    state: row.get(2)?,
                    label: row.get(3)?,
                    by: row.get(4)?,
                    target: row.get(5)?,
                    undone_by: row.get(6)?,
                    set: row.get(7)?,
                })
            })?
            .collect()
        })
        .await
        .expect("the runs read")
}

/// The items of `run`: (sk, state, undo_of).
async fn items(fixture: &Fixture, run: &str) -> Vec<(Option<i64>, String, Option<i64>)> {
    let run = run.to_string();
    fixture
        .store
        .read(move |conn| {
            let mut rows =
                conn.prepare("SELECT sk, state, undo_of FROM edit_file WHERE run = ?1 ORDER BY pk")?;
            rows.query_map([run], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .await
        .expect("the items read")
}

/// A finished run of `kind` by `by` that changed song `sk`, with a trash path for a remove.
async fn finished(fixture: &Fixture, run: &str, kind: &str, by: &str, sk: i64, song_id: &str) {
    let trash = if kind == "remove" { "x'2f6d7573'" } else { "NULL" };
    fixture
        .exec(&format!(
            "INSERT INTO edit_run (run, kind, state, label, started_by, total, created_at, finished_at) \
             VALUES ('{run}', '{kind}', 'done', 'x', '{by}', 1, 1, 2); \
             INSERT INTO edit_file (run, seq, role, sk, song_id, lib, rel_path, target, state, changed, before, after, trash_path) \
             VALUES ('{run}', 0, 'song', {sk}, '{song_id}', 1, x'61', 'library', 'done', 1, \
                     '{{\"title\":\"Old\"}}', '{{\"title\":\"New\"}}', {trash});"
        ))
        .await;
}

#[tokio::test]
async fn an_app_retag_starts_one_app_run_with_the_checked_set_and_answers_pending_while_it_waits() {
    let fixture = Fixture::start().await;
    let (one, _) = songs(&fixture).await;
    let edit = AppEdit::Retag(changes(&[
        ("title", "New"),
        ("albumArtist", "Band"),
        ("genre", ""),
    ]));

    let state = &fixture.state;
    let covers = CoverSources {
        deezer: &state.deezer_metadata,
        archive: &state.cover_art_archive,
        music_brainz: &state.music_brainz,
    };
    let outcome = fixture
        .service
        .app_edit(
            &state.library_edits,
            covers,
            &state.http,
            ask("s1", "owner", edit),
            WAIT,
        )
        .await;

    assert_eq!(
        (outcome.state.as_str(), outcome.detail.as_deref()),
        ("pending", Some(STILL_WORKING))
    );
    let runs = runs(&fixture).await;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(
        (
            runs[0].kind.as_str(),
            runs[0].state.as_str(),
            runs[0].label.as_str(),
            runs[0].by.as_str()
        ),
        ("app", "queued", RETAG_LABEL, "owner")
    );
    let set: Value = serde_json::from_str(runs[0].set.as_deref().expect("a set")).expect("JSON");
    assert_eq!(set["title"], json!("New"));
    assert_eq!(
        set["albumartist"],
        json!(["Band"]),
        "the app's albumArtist is Manage's albumartist"
    );
    assert!(set.get("genre").is_some(), "an empty field clears it");
    assert_eq!(
        items(&fixture, &runs[0].run).await,
        vec![(Some(one), "queued".to_string(), None)]
    );
}

#[tokio::test]
async fn a_run_an_admin_stopped_answers_failed_with_the_admins_words() {
    let fixture = Fixture::start().await;
    songs(&fixture).await;
    let store = fixture.service.library().expect("open");
    let title = changes(&[("title", "New")]);
    let started = fixture
        .service
        .start_app_retag(&store, &ask("s1", "owner", AppEdit::Retag(title.clone())), &title)
        .await;
    let Started::Run(run, kind) = started else {
        panic!("a run starts: {started:?}");
    };

    fixture.service.engine.cancel(&run).await.expect("stopped");
    let outcome = fixture.service.app_answer(&store, &run, kind, WAIT).await;

    assert_eq!(
        (outcome.state.as_str(), outcome.detail.as_deref()),
        ("failed", Some(STOPPED))
    );
}

#[tokio::test]
async fn undo_puts_back_the_callers_newest_app_run_on_that_song_only() {
    let fixture = Fixture::start().await;
    let (one, two) = songs(&fixture).await;
    finished(&fixture, "a1", "app", "owner", one, "s1").await;
    finished(&fixture, "a2", "app", "owner", two, "s2").await;
    let store = fixture.service.library().expect("open");

    let started = fixture
        .service
        .start_app_undo(&store, &ask("s1", "owner", AppEdit::Undo))
        .await;

    let Started::Run(undo, AnswerKind::Undo) = started else {
        panic!("an undo run starts: {started:?}");
    };
    let runs = runs(&fixture).await;
    let undo_row = runs.iter().find(|row| row.run == undo).expect("the undo run");
    assert_eq!(undo_row.target.as_deref(), Some("a1"));
    assert_eq!(
        runs[0].undone_by.as_deref(),
        Some(undo.as_str()),
        "a1 is put back"
    );
    assert_eq!(runs[1].undone_by, None, "a2 is left alone");
    assert_eq!(items(&fixture, &undo).await.len(), 1);
}

#[tokio::test]
async fn an_undo_after_a_later_change_answers_unchanged_and_starts_nothing() {
    let fixture = Fixture::start().await;
    let (one, _) = songs(&fixture).await;
    finished(&fixture, "a1", "app", "owner", one, "s1").await;
    finished(&fixture, "e1", "edit", "lee", one, "s1").await;
    let store = fixture.service.library().expect("open");

    let started = fixture
        .service
        .start_app_undo(&store, &ask("s1", "owner", AppEdit::Undo))
        .await;

    let Started::Answered(outcome) = started else {
        panic!("answered at once: {started:?}");
    };
    assert_eq!(
        (
            outcome.state.as_str(),
            outcome.detail.as_deref(),
            outcome.unchanged
        ),
        ("failed", Some(UNDO_CHANGED), true)
    );
    assert_eq!(runs(&fixture).await.len(), 2, "no undo run");
}

#[tokio::test]
async fn restore_puts_back_a_song_from_a_remove_runs_trash_as_an_undo_of_that_item() {
    let fixture = Fixture::start().await;
    let (one, _) = songs(&fixture).await;
    finished(&fixture, "rm", "remove", "owner", one, "s1").await;
    let store = fixture.service.library().expect("open");

    let started = fixture
        .service
        .start_app_restore(&store, &ask("s1", "owner", AppEdit::Restore))
        .await;

    let Started::Run(undo, AnswerKind::Restore) = started else {
        panic!("an undo run starts: {started:?}");
    };
    let rm_item: i64 = fixture
        .store
        .read(|conn| conn.query_row("SELECT pk FROM edit_file WHERE run = 'rm'", [], |row| row.get(0)))
        .await
        .expect("the item");
    assert_eq!(items(&fixture, &undo).await[0].2, Some(rm_item));
}

#[tokio::test]
async fn edits_manage_does_not_run_go_to_the_edit_service() {
    let fixture = Fixture::start().await;
    songs(&fixture).await;
    let store = fixture.service.library().expect("open");

    let title = changes(&[("title", "New")]);
    let elsewhere = fixture
        .service
        .start_app_retag(
            &store,
            &ask("nd-elsewhere", "owner", AppEdit::Retag(title.clone())),
            &title,
        )
        .await;
    let no_run = fixture
        .service
        .start_app_undo(&store, &ask("s1", "owner", AppEdit::Undo))
        .await;
    let not_trashed = fixture
        .service
        .start_app_restore(&store, &ask("s1", "owner", AppEdit::Restore))
        .await;
    let join = AppEdit::JoinAlbum {
        like: "s2".into(),
        marker: true,
    };
    let no_join = fixture
        .service
        .start_app_join(&store, &ask("nd-elsewhere", "owner", join), "s2", true)
        .await;

    assert!(matches!(elsewhere, Started::Elsewhere), "{elsewhere:?}");
    assert!(matches!(no_run, Started::Elsewhere), "{no_run:?}");
    assert!(matches!(not_trashed, Started::Elsewhere), "{not_trashed:?}");
    assert!(matches!(no_join, Started::Elsewhere), "{no_join:?}");
    assert!(runs(&fixture).await.is_empty());
}

#[tokio::test]
async fn an_app_join_is_an_app_join_run_in_the_list_and_undo_puts_it_back() {
    let fixture = Fixture::start().await;
    let (one, _) = songs(&fixture).await;
    let join = ask(
        "s1",
        "owner",
        AppEdit::JoinAlbum {
            like: "s2".into(),
            marker: true,
        },
    );

    let started = fixture
        .service
        .start_app_join_run(&join, "s1".into(), json!({"album": "Alpha"}), false)
        .await;

    let Started::Run(run, AnswerKind::Join { apart: false }) = started else {
        panic!("a join run starts: {started:?}");
    };
    let view = fixture
        .service
        .engine
        .view(&run)
        .await
        .expect("the run is listed");
    assert_eq!(
        (view.kind.as_str(), view.label.as_str()),
        ("app_join", JOIN_LABEL)
    );
    let rows = runs(&fixture).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].kind.as_str(), rows[0].by.as_str()),
        ("app_join", "owner")
    );
    let set: Value = serde_json::from_str(rows[0].set.as_deref().expect("a set")).expect("JSON");
    assert_eq!(set["album"], json!("Alpha"));
    assert_eq!(
        items(&fixture, &run).await,
        vec![(Some(one), "queued".to_string(), None)]
    );
    fixture.service.engine.cancel(&run).await.expect("stopped");

    finished(&fixture, "j1", "app_join", "owner", one, "s1").await;
    let store = fixture.service.library().expect("open");
    let undone = fixture
        .service
        .start_app_undo(&store, &ask("s1", "owner", AppEdit::Undo))
        .await;
    let Started::Run(undo, AnswerKind::Undo) = undone else {
        panic!("an undo run starts: {undone:?}");
    };
    let rows = runs(&fixture).await;
    let j1 = rows.iter().find(|row| row.run == "j1").expect("j1");
    assert_eq!(
        j1.undone_by.as_deref(),
        Some(undo.as_str()),
        "the app's join is put back"
    );
    let undo_row = rows.iter().find(|row| row.run == undo).expect("the undo run");
    assert_eq!(
        (undo_row.kind.as_str(), undo_row.target.as_deref()),
        ("undo", Some("j1"))
    );
}

#[tokio::test]
async fn an_app_cover_is_an_app_cover_run_in_the_list_and_undo_puts_it_back_as_a_cover_run() {
    let fixture = Fixture::start().await;
    let (one, _) = songs(&fixture).await;
    let cover = ask("s1", "owner", AppEdit::Cover);
    let picture = Picture {
        jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
        width: 1,
        height: 1,
    };

    let started = fixture.service.start_app_picture(&cover, "s1", picture).await;

    let Started::Run(run, AnswerKind::Cover) = started else {
        panic!("a cover run starts: {started:?}");
    };
    let view = fixture
        .service
        .engine
        .view(&run)
        .await
        .expect("the run is listed");
    assert_eq!(view.kind, "app_cover");
    assert_eq!(view.label, "Cover of One from an app");
    assert!(
        fixture.service.is_art_run(&run).await.expect("reads"),
        "Manage puts it back as a cover run"
    );
    let mine = items(&fixture, &run).await;
    assert_eq!(mine.len(), 1, "the song itself takes the cover");
    assert_eq!(mine[0].0, Some(one));

    finished(&fixture, "c1", "app_cover", "owner", one, "s1").await;
    let plan = ArtPlan::Cover {
        remove: false,
        album: None,
        songs: Vec::new(),
        folders: Vec::new(),
    };
    let plan = serde_json::to_string(&plan).expect("JSON").replace('\'', "''");
    fixture
        .exec(&format!(
            "UPDATE edit_run SET set_json = '{plan}' WHERE run = 'c1'"
        ))
        .await;
    std::fs::create_dir_all(covers_dir(&fixture.service.parts.data_dir, "c1")).expect("the saved pictures");
    let store = fixture.service.library().expect("open");
    let undone = fixture
        .service
        .start_app_undo(&store, &ask("s1", "owner", AppEdit::Undo))
        .await;
    let Started::Run(undo, AnswerKind::Undo) = undone else {
        panic!("an undo run starts: {undone:?}");
    };
    let rows = runs(&fixture).await;
    let undo_row = rows.iter().find(|row| row.run == undo).expect("the undo run");
    assert_eq!(
        (undo_row.kind.as_str(), undo_row.target.as_deref()),
        ("undo", Some("c1"))
    );
    let undo_plan: ArtPlan =
        serde_json::from_str(undo_row.set.as_deref().expect("a plan")).expect("an art plan");
    assert!(
        matches!(undo_plan, ArtPlan::UndoCover { .. }),
        "a cover undo, not an engine undo"
    );
}

#[test]
fn an_app_cover_goes_inside_the_song_even_beside_a_cover_image() {
    use super::art::takes_cover;
    assert!(
        takes_cover(false, true, false, true),
        "an app's cover goes inside the song"
    );
    assert!(
        !takes_cover(false, true, false, false),
        "Manage's own cover leaves it to the image beside it"
    );
    assert!(takes_cover(false, false, false, false));
    assert!(
        takes_cover(true, true, true, false),
        "a song with a picture inside is changed by a remove"
    );
    assert!(
        !takes_cover(false, false, true, true),
        "a remove never touches a song with no picture"
    );
}

#[test]
fn a_join_runs_only_where_it_can_and_says_when_it_still_shows_apart() {
    let song = |sk: i64| SongFile {
        sk,
        id: format!("s{sk}"),
    };
    let at = |lib: i64, release: &str| (lib, release.to_string());
    let words = |result: Result<bool, Box<crate::services::library::LibraryEditOutcome>>| {
        result.expect_err("answered").detail.unwrap_or_default()
    };
    assert_eq!(
        words(join_check(&song(1), &song(1), &at(1, ""), &at(1, ""), true)),
        ALREADY_THERE
    );
    assert_eq!(
        words(join_check(&song(1), &song(2), &at(1, ""), &at(2, ""), true)),
        CROSS_LIBRARY_LINE
    );
    assert_eq!(
        words(join_check(&song(1), &song(2), &at(1, "r1"), &at(1, "r2"), false)),
        OLD_APP_LINE
    );
    assert!(join_check(&song(1), &song(2), &at(1, "r1"), &at(1, "r2"), true).expect("runs"));
    assert!(!join_check(&song(1), &song(2), &at(1, "r1"), &at(1, " r1 "), false).expect("runs"));

    let joined = answer_of(
        &end("done", "done", true, None),
        AnswerKind::Join { apart: false },
    );
    assert_eq!(joined.detail.as_deref(), Some(JOINED));
    let apart = answer_of(&end("done", "done", true, None), AnswerKind::Join { apart: true });
    assert_eq!(apart.detail, Some(format!("{JOINED} {STILL_APART}")));
    let covered = answer_of(&end("done", "done", true, None), AnswerKind::Cover);
    assert_eq!(
        (covered.state.as_str(), covered.detail.as_deref()),
        ("applied", Some(COVER_ADDED))
    );
    let picture = Picture {
        jpeg: Vec::new(),
        width: 1200,
        height: 1000,
    };
    assert_eq!(
        found_words(&picture, "Deezer"),
        "Found a 1200 pixel cover from Deezer."
    );
}

/// Every join answer says whether the song now shows on the album, and why not, as the edit
/// service's join does; a cover answer carries no tag values rather than empty ones.
#[test]
fn a_join_answer_says_whether_it_merges_and_a_cover_has_no_empty_values() {
    let song = |sk: i64| SongFile {
        sk,
        id: format!("s{sk}"),
    };
    let at = |lib: i64, release: &str| (lib, release.to_string());
    let merges = |outcome: &crate::services::library::LibraryEditOutcome| {
        (outcome.merges.clone(), outcome.merge_reason.clone())
    };
    let s = |text: &str| Some(text.to_string());
    let refused = |result: Result<bool, Box<crate::services::library::LibraryEditOutcome>>| {
        *result.expect_err("answered")
    };
    assert_eq!(
        merges(&refused(join_check(
            &song(1),
            &song(1),
            &at(1, ""),
            &at(1, ""),
            true
        ))),
        (s("yes"), None)
    );
    assert_eq!(
        merges(&refused(join_check(
            &song(1),
            &song(2),
            &at(1, ""),
            &at(2, ""),
            true
        ))),
        (s("no"), s("libraries"))
    );
    assert_eq!(
        merges(&refused(join_check(
            &song(1),
            &song(2),
            &at(1, "r1"),
            &at(1, "r2"),
            false
        ))),
        (s("no"), s("releaseIds"))
    );
    let joined = answer_of(
        &end("done", "done", true, None),
        AnswerKind::Join { apart: false },
    );
    assert_eq!(merges(&joined), (s("yes"), None));
    let apart = answer_of(&end("done", "done", true, None), AnswerKind::Join { apart: true });
    assert_eq!(merges(&apart), (s("no"), s("releaseIds")));
    let same = answer_of(
        &end("done", "done", false, None),
        AnswerKind::Join { apart: false },
    );
    assert_eq!(
        (same.state.as_str(), merges(&same)),
        ("skipped", (s("yes"), None))
    );
    let failed = answer_of(
        &end("done", "failed", false, Some("unreadable")),
        AnswerKind::Join { apart: false },
    );
    assert_eq!(
        merges(&failed),
        (None, None),
        "a join that failed says nothing of the album"
    );

    let mut cover = end("done", "done", true, None);
    if let Some(item) = cover.item.as_mut() {
        item.before = Some(r#"{"front":"0123456789abcdef"}"#.to_string());
        item.after = Some(r#"{"front":"fedcba9876543210"}"#.to_string());
    }
    let covered = answer_of(&cover, AnswerKind::Cover);
    assert_eq!(
        (covered.before, covered.after),
        (None, None),
        "no tag values, so none, not an empty set"
    );
}

#[test]
fn a_retag_set_is_checked_as_manage_checks_it() {
    let set = app_set(&changes(&[("title", " New "), ("track", "3")])).expect("valid");
    assert_eq!(set["title"], json!("New"));
    assert_eq!(set["track"], json!(3));
    let refused = app_set(&changes(&[("track", "three")])).expect_err("not a number");
    assert_eq!(refused.code, 10);
    assert!(app_set(&IndexMap::new()).is_err(), "nothing to change");
    let only = app_set(&changes(&[("title", "T"), ("comment", "note")])).expect("valid");
    assert!(
        only.get("comment").is_none(),
        "only the app's nine fields reach the set: {only}"
    );
}

fn end(run_state: &str, state: &str, changed: bool, error_kind: Option<&str>) -> RunEnd {
    RunEnd {
        run_state: run_state.to_string(),
        item: Some(ItemEnd {
            state: state.to_string(),
            changed,
            before: Some(r#"{"title":"Old","albumartist":["A","B"]}"#.to_string()),
            after: Some(r#"{"title":"New","albumartist":["A","B"]}"#.to_string()),
            message: Some("Octo can't read this song's file.".to_string()),
            error_kind: error_kind.map(str::to_string),
        }),
    }
}

#[test]
fn a_finished_run_answers_the_apps_envelope() {
    let applied = answer_of(&end("done", "done", true, None), AnswerKind::Retag);
    assert_eq!(
        (applied.state.as_str(), applied.detail.as_deref()),
        ("applied", Some(CHANGED))
    );
    let before = applied.before.expect("before");
    assert_eq!(before.get("title"), Some(&Some("Old".to_string())));
    assert_eq!(
        before.get("albumArtist"),
        Some(&Some("A; B".to_string())),
        "the app's key"
    );

    let same = answer_of(&end("done", "done", false, None), AnswerKind::Retag);
    assert_eq!(
        (same.state.as_str(), same.detail.as_deref(), same.unchanged),
        ("skipped", Some(SAME), true)
    );

    let stopped = answer_of(&end("cancelled", "cancelled", false, None), AnswerKind::Retag);
    assert_eq!(
        (stopped.state.as_str(), stopped.detail.as_deref()),
        ("failed", Some(STOPPED))
    );

    let since = answer_of(
        &end("done", "skipped", false, Some("changed_since")),
        AnswerKind::Undo,
    );
    assert_eq!(
        (since.state.as_str(), since.detail.as_deref(), since.unchanged),
        ("failed", Some(UNDO_CHANGED), true)
    );

    let failed = answer_of(
        &end("done", "failed", false, Some("unreadable")),
        AnswerKind::Retag,
    );
    assert_eq!(
        (failed.state.as_str(), failed.detail.as_deref()),
        ("failed", Some("Octo can't read this song's file."))
    );
    assert!(app_values("not json").is_empty());
}

fn db() -> Connection {
    let conn = Connection::open_in_memory().expect("memory db");
    test_db::apply(&conn);
    conn
}

fn run_row(conn: &Connection, run: &str, kind: &str, by: &str) {
    conn.execute(
        "INSERT INTO edit_run (run, kind, state, label, started_by, created_at) VALUES (?1, ?2, 'done', 'x', ?3, 0)",
        params![run, kind, by],
    )
    .expect("a run");
}

fn file_row(
    conn: &Connection,
    run: &str,
    state: &str,
    changed: bool,
    trash: Option<&[u8]>,
    undo_of: Option<i64>,
) {
    conn.execute(
        "INSERT INTO edit_file (run, seq, role, sk, song_id, state, changed, trash_path, undo_of) \
         VALUES (?1, 0, 'song', 7, 's-7', ?2, ?3, ?4, ?5)",
        params![run, state, changed, trash, undo_of],
    )
    .expect("a file");
}

#[test]
fn the_undo_target_is_the_callers_newest_changed_app_run() {
    let conn = db();
    run_row(&conn, "a1", "app", "amy");
    file_row(&conn, "a1", "done", true, None, None);
    run_row(&conn, "a2", "app", "amy");
    file_row(&conn, "a2", "done", false, None, None);

    assert_eq!(
        undo_target(&conn, "amy", 7).expect("reads"),
        UndoTarget::Run("a1".into())
    );
    assert_eq!(undo_target(&conn, "lee", 7).expect("reads"), UndoTarget::Nothing);

    run_row(&conn, "e1", "edit", "lee");
    file_row(&conn, "e1", "done", true, None, None);
    assert_eq!(
        undo_target(&conn, "amy", 7).expect("reads"),
        UndoTarget::ChangedSince
    );
}

fn put_back(conn: &Connection, run: &str, by: &str) {
    conn.execute(
        "UPDATE edit_run SET undone_by = ?2 WHERE run = ?1",
        params![run, by],
    )
    .expect("put back");
}

#[test]
fn a_second_undo_puts_back_the_retag_before_the_one_already_put_back() {
    let conn = db();
    run_row(&conn, "a1", "app", "amy");
    file_row(&conn, "a1", "done", true, None, None);
    run_row(&conn, "a2", "app", "amy");
    file_row(&conn, "a2", "done", true, None, None);
    assert_eq!(
        undo_target(&conn, "amy", 7).expect("reads"),
        UndoTarget::Run("a2".into())
    );

    run_row(&conn, "u2", "undo", "amy");
    file_row(&conn, "u2", "done", true, None, Some(2));
    put_back(&conn, "a2", "u2");
    assert_eq!(
        undo_target(&conn, "amy", 7).expect("reads"),
        UndoTarget::Run("a1".into()),
        "the second undo puts the first retag back"
    );

    run_row(&conn, "u1", "undo", "amy");
    file_row(&conn, "u1", "done", true, None, Some(1));
    put_back(&conn, "a1", "u1");
    assert_eq!(undo_target(&conn, "amy", 7).expect("reads"), UndoTarget::Nothing);
}

#[test]
fn a_song_in_a_remove_runs_trash_is_found_until_put_back() {
    let conn = db();
    run_row(&conn, "rm", "remove", "amy");
    file_row(
        &conn,
        "rm",
        "done",
        true,
        Some(b"/music/.octo-trash/rm/A/seven.flac"),
        None,
    );

    assert_eq!(
        trashed_item(&conn, "s-7").expect("reads"),
        Some(TrashedItem {
            run: "rm".into(),
            pk: 1
        })
    );

    run_row(&conn, "un", "undo", "amy");
    file_row(&conn, "un", "queued", false, None, Some(1));
    assert_eq!(trashed_item(&conn, "s-7").expect("reads"), None);
}
