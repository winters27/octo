//! Deleting a member library settles the open moves and replacements that touch it first, so
//! the delete never fails on them and never leaves one behind.

use octo_core::settings::{AppSettings, FamilySettings, ServerMode};
use octo_library::LibPath;
use rusqlite::params;
use tokio_util::sync::CancellationToken;

use crate::app::{AppState, TestServices};
use crate::services::common::test_fakes::until;
use crate::services::family::navidrome_admin::AdminError;
use crate::services::own_library::state::Mounted;

const NOW: i64 = 1_733_500_000_000;

/// An Octo-mode server with Family on, its library running, and one member library at
/// `members/alice` (library 2) holding the song `s-alice`.
async fn rig() -> (
    tempfile::TempDir,
    octo_gate_ticket::Guarded<AppState>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    i64,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    let alice_dir = dir.path().join("members").join("alice");
    std::fs::create_dir_all(&music_dir).expect("mkdir music");
    std::fs::create_dir_all(&alice_dir).expect("mkdir alice");
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Octo;
    settings.subsonic.url = None;
    settings.family = FamilySettings {
        enabled: true,
        ..Default::default()
    };
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            ..Default::default()
        },
    );
    state.music_folder.set_for_tests(&music_dir);
    let stop = CancellationToken::new();
    let runner = tokio::spawn(state.own_library.clone().run(stop.clone()));
    until(|| state.own_library.live_store().is_some()).await;
    until(|| state.own_library.state().get().mounted == Mounted::Proven).await;
    let hooks = state.family.hooks(&state);
    let alice = hooks
        .accounts
        .create_library("Alice's library", &alice_dir.to_string_lossy())
        .await
        .expect("create alice lib");
    assert_eq!(alice, 2);
    // Alice's first pass has proven her folder and ended, so it cannot judge the seeded row.
    until(|| {
        state.own_library.member_state(alice).is_some_and(|cell| {
            let now = cell.get();
            now.mounted == Mounted::Proven && now.pass.is_none()
        })
    })
    .await;
    let store = state.own_library.live_store().expect("live store");
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO album (id, lib, rule, name, album_artist, created_utc, updated_utc)
                 VALUES ('al-alice', ?1, 'dir', 'Alice Album', 'Alice', ?2, ?2)",
                params![alice, NOW],
            )?;
            let ak: i64 = tx.query_row("SELECT ak FROM album WHERE id = 'al-alice'", [], |row| row.get(0))?;
            tx.execute(
                "INSERT INTO song (
                    id, id_source, lib, album_fk, rel_path, last_rel_path, size,
                    birth_utc, created_utc, created_source, updated_utc,
                    title, album, artist, artist_id, album_artist, album_artist_id,
                    suffix, duration, bit_rate, genre, explicit_status, album_id
                 ) VALUES (
                    's-alice', 'minted', ?1, ?2, ?3, ?3, 1024,
                    ?4, ?4, 'first-sight', ?4,
                    'Alice Track', 'Alice Album', 'Alice', 'ar-alice', 'Alice', 'ar-alice',
                    'flac', 210.0, 900, '', '', 'al-alice'
                 )",
                params![alice, ak, b"alice.flac".to_vec(), NOW],
            )?;
            Ok(())
        })
        .await
        .expect("seed alice's song");
    (dir, state, stop, runner, alice)
}

async fn count(state: &AppState, sql: &'static str) -> i64 {
    state
        .own_library
        .live_store()
        .expect("live store")
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)))
        .await
        .expect("reads")
}

#[tokio::test]
async fn deleting_a_library_with_an_open_replacement_settles_it_and_leaves_no_orphan() {
    let (_dir, state, stop, runner, alice) = rig().await;
    let sk: i64 = state
        .own_library
        .live_store()
        .expect("live store")
        .read(|conn| conn.query_row("SELECT sk FROM song WHERE id = 's-alice'", [], |row| row.get(0)))
        .await
        .expect("alice's row");
    // The pool's door records that a file about to land in the pool replaces Alice's song, and
    // the caller dies before the file lands.
    let pool = state.own_library.ingest_of(1).expect("the pool's door");
    let pending = pool
        .begin_replace_song(sk, &LibPath::from_text("promoted.flac"))
        .await
        .expect("records");
    drop(pending);
    assert_eq!(count(&state, "SELECT COUNT(*) FROM pending_move").await, 1);

    let hooks = state.family.hooks(&state);
    hooks
        .accounts
        .delete_library(alice)
        .await
        .expect("the delete succeeds");

    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM pending_move").await,
        0,
        "no intent is left"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM library WHERE lib = 2").await,
        0
    );
    assert_eq!(count(&state, "SELECT COUNT(*) FROM song WHERE lib = 2").await, 0);
    assert_eq!(
        count(
            &state,
            "SELECT COUNT(*) FROM song WHERE rel_path = CAST('promoted.flac' AS BLOB)"
        )
        .await,
        0,
        "nothing landed, so the replacement rolled back and no row took the new path"
    );
    stop.cancel();
    let _ = runner.await;
}

async fn member_library(state: &AppState, dir: &std::path::Path, folder: &str) -> i64 {
    let root = dir.join("members").join(folder);
    std::fs::create_dir_all(&root).expect("mkdir member");
    let lib = state
        .family
        .hooks(state)
        .accounts
        .create_library(&format!("{folder}'s library"), &root.to_string_lossy())
        .await
        .expect("create member lib");
    until(|| {
        state.own_library.member_state(lib).is_some_and(|cell| {
            let now = cell.get();
            now.mounted == Mounted::Proven && now.pass.is_none()
        })
    })
    .await;
    lib
}

async fn seed_song(state: &AppState, lib: i64, id: &'static str, rel: &'static str, created: i64) -> i64 {
    state
        .own_library
        .live_store()
        .expect("live store")
        .write(move |tx| {
            let album = format!("al-{id}");
            tx.execute(
                "INSERT INTO album (id, lib, rule, name, album_artist, created_utc, updated_utc)
                 VALUES (?1, ?2, 'dir', ?1, 'Artist', ?3, ?3)",
                params![album, lib, created],
            )?;
            let ak: i64 = tx.query_row("SELECT ak FROM album WHERE id = ?1", [&album], |row| row.get(0))?;
            tx.execute(
                "INSERT INTO song (
                    id, id_source, lib, album_fk, rel_path, last_rel_path, size,
                    birth_utc, created_utc, created_source, updated_utc,
                    title, album, artist, artist_id, album_artist, album_artist_id,
                    suffix, duration, bit_rate, genre, explicit_status, album_id
                 ) VALUES (
                    ?1, 'minted', ?2, ?3, ?4, ?4, 1024,
                    ?5, ?5, 'first-sight', ?5,
                    ?1, ?6, 'Artist', 'ar-artist', 'Artist', 'ar-artist',
                    'flac', 210.0, 900, '', '', ?6
                 )",
                params![id, lib, ak, rel.as_bytes().to_vec(), created, album],
            )?;
            let sk: i64 = tx.query_row("SELECT sk FROM song WHERE id = ?1", [id], |row| row.get(0))?;
            Ok(sk)
        })
        .await
        .expect("seeds a song")
}

#[tokio::test]
async fn deleting_a_library_settles_a_replacement_filed_under_another_members_older_song() {
    let (dir, state, stop, runner, alice) = rig().await;
    let bob = member_library(&state, dir.path(), "bob").await;
    assert_eq!(bob, 3);
    let bob_sk = seed_song(&state, bob, "s-bob", "bob.flac", NOW - 1).await;
    let alice_sk: i64 = state
        .own_library
        .live_store()
        .expect("live store")
        .read(|conn| conn.query_row("SELECT sk FROM song WHERE id = 's-alice'", [], |row| row.get(0)))
        .await
        .expect("alice's row");
    let pool = state.own_library.ingest_of(1).expect("the pool's door");
    let pending = pool
        .begin_replace_songs(&[alice_sk, bob_sk], &LibPath::from_text("promoted.flac"))
        .await
        .expect("records");
    drop(pending);
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM pending_move WHERE lib = 3").await,
        1,
        "Bob's song is the older, so the record is filed under his library"
    );

    state
        .family
        .hooks(&state)
        .accounts
        .delete_library(alice)
        .await
        .expect("the delete succeeds");

    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM pending_move").await,
        0,
        "no intent naming the deleted library's song is left"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM song WHERE id = 's-bob' AND lib = 3").await,
        1,
        "nothing landed, so Bob's song stays in his library"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM library WHERE lib = 2").await,
        0
    );
    stop.cancel();
    let _ = runner.await;
}

#[tokio::test]
async fn deleting_a_library_an_open_move_lands_in_drops_it_with_the_library() {
    let (_dir, state, stop, runner, alice) = rig().await;
    // A plain move the pool recorded whose new path is in Alice's library and that moved no row:
    // Alice's door settles it (nothing to move, so it is dropped) before the library goes.
    state
        .own_library
        .live_store()
        .expect("live store")
        .write(move |tx| {
            tx.execute(
                "INSERT INTO pending_move (lib, sks, from_path, to_path, kind, pass_mark, at_utc, to_lib, sources)
                 VALUES (1, '[]', CAST('old.flac' AS BLOB), CAST('moved.flac' AS BLOB), 'move', 0, ?1, ?2, NULL)",
                params![NOW, alice],
            )?;
            Ok(())
        })
        .await
        .expect("an open move");

    let hooks = state.family.hooks(&state);
    hooks
        .accounts
        .delete_library(alice)
        .await
        .expect("the delete succeeds");

    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM pending_move").await,
        0,
        "no intent is left"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM library WHERE lib = 2").await,
        0
    );
    stop.cancel();
    let _ = runner.await;
}

#[tokio::test]
async fn deleting_a_library_while_a_file_is_being_placed_there_refuses_with_409() {
    let (_dir, state, stop, runner, alice) = rig().await;
    let sk: i64 = state
        .own_library
        .live_store()
        .expect("live store")
        .read(|conn| conn.query_row("SELECT sk FROM song WHERE id = 's-alice'", [], |row| row.get(0)))
        .await
        .expect("alice's row");
    // The pool's door is placing a file that replaces Alice's song, and the call is still going:
    // its `Pending` stays alive across the delete, so the settle skips it.
    let pool = state.own_library.ingest_of(1).expect("the pool's door");
    let pending = pool
        .begin_replace_song(sk, &LibPath::from_text("promoted.flac"))
        .await
        .expect("records");

    let hooks = state.family.hooks(&state);
    let refused = hooks
        .accounts
        .delete_library(alice)
        .await
        .expect_err("the delete waits for the file being placed");
    match refused {
        AdminError::Status { status, body } => {
            assert_eq!(status, 409);
            assert_eq!(
                body,
                "A file is being placed in this library right now. Try again in a moment."
            );
        }
        other => panic!("expected a 409, got {other:?}"),
    }
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM library WHERE lib = 2").await,
        1,
        "the library stays"
    );
    assert_eq!(
        count(&state, "SELECT COUNT(*) FROM pending_move").await,
        1,
        "the held intent stays"
    );

    drop(pending);
    stop.cancel();
    let _ = runner.await;
}
