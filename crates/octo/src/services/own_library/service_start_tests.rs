//! A root's start: the store's reader functions, the one lyric walk, the startup mode's ids, and
//! the album refresh a stop cut off.

use std::future::Future;
use std::pin::Pin;

use octo_store::Store;

use super::service_kit::{MUSIC, ServiceKit, Setup};
use super::*;
use crate::services::own_library::kinds::PassPhase;
use crate::services::own_library::navidrome_walk::VersionReport;
use crate::services::own_library::scanner::{HookAction, PhaseHook, album_refresh_pending_key};
use crate::services::own_library::test_kit::song;

/// A hook for the gap between a batch's two commits that stops the pass there.
fn stop_between() -> PhaseHook {
    Arc::new(
        |_phase: PassPhase| -> Pin<Box<dyn Future<Output = HookAction> + Send>> {
            Box::pin(async { HookAction::Stop })
        },
    )
}

/// Stops the service's root, runs `change` on the closed `library.db`, and starts the root again.
async fn restart_with<F>(kit: &ServiceKit, change: F)
where
    F: FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send + 'static,
{
    kit.set_enabled(false).await;
    let closed = Store::open(kit.db_path(), schema::schema()).expect("the store starts");
    closed.opened().await.expect("the file is free");
    closed
        .write(move |tx| {
            change(tx)?;
            Ok(())
        })
        .await
        .expect("changed");
    closed.close().await;
    kit.set_enabled(true).await;
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |conn| conn.query_row(sql, [], |row| row.get(0)))
        .await
        .expect("reads")
}

async fn marks(store: &Store, lib: i64) -> i64 {
    let key = album_refresh_pending_key(lib);
    store
        .read(move |conn| {
            conn.query_row("SELECT COUNT(*) FROM meta WHERE key = ?1", [&key], |row| {
                row.get(0)
            })
        })
        .await
        .expect("reads")
}

async fn stale_album_links(store: &Store) -> i64 {
    count(
        store,
        "SELECT COUNT(*) FROM song s JOIN album a ON a.ak = s.album_fk
          WHERE s.rel_path IS NOT NULL AND a.name != s.album",
    )
    .await
}

fn running_scanner(kit: &ServiceKit) -> Scanner {
    kit.service
        .live
        .lock()
        .root
        .as_ref()
        .expect("root running")
        .scanner
        .clone()
}

#[tokio::test]
async fn the_real_store_opener_registers_the_rule_functions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = (Seams::real().open_store)(&dir.path().join("library.db")).expect("opens");
    store.opened().await.expect("open");
    let folded: Option<String> = store
        .read(|conn| conn.query_row("SELECT octo_fold('  Ünïcode ')", [], |row| row.get(0)))
        .await
        .expect("the reader knows octo_fold");
    assert_eq!(folded.as_deref(), Some("ünïcode"));
    assert!(!store.status().single_connection);
    let written: Option<String> = store
        .write(|tx| Ok(tx.query_row("SELECT octo_fold('A')", [], |row| row.get(0))?))
        .await
        .expect("a write knows octo_fold");
    assert_eq!(written.as_deref(), Some("a"));
    store.close().await;
}

#[tokio::test]
async fn a_restart_fills_every_folder_that_never_recorded_its_lyrics() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/01.flac", &song("One", "Alpha", "Band", 1));
    fs.put("A/01.lrc", "[00:01.00]One");
    fs.put("B/02.flac", &song("Two", "Beta", "Band", 1));
    kit.apply().await;
    kit.wholes(1).await;
    // Rows from before the column was written.
    restart_with(&kit, |conn| {
        conn.execute("UPDATE folder SET lyrics = NULL", [])?;
        Ok(())
    })
    .await;
    kit.wholes(2).await;
    let store = kit.store();
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM folder WHERE lyrics IS NULL AND missing_since IS NULL"
        )
        .await,
        0,
        "every present folder recorded its lyrics"
    );
    let a_lyrics: Option<String> = store
        .read(|conn| {
            conn.query_row(
                "SELECT lyrics FROM folder WHERE rel_path = CAST('A' AS BLOB)",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("reads");
    assert_eq!(a_lyrics.as_deref(), Some(r#"["01"]"#));
    kit.stop().await;
}

#[tokio::test]
async fn the_running_reader_set_answers_the_startup_mode_not_the_stored_version() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/01.flac", &song("One", "Alpha", "Band", 1));
    kit.apply().await;
    kit.wholes(1).await;
    // A library that came over from Navidrome keeps the version Navidrome reported.
    restart_with(&kit, |conn| {
        let (report, _) = VersionReport::for_version(Some("0.65.0"));
        meta::set_json(conn, meta::keys::NAVIDROME_VERSION, &report).map_err(|error| match error {
            LibraryError::Sql(error) => error,
            other => rusqlite::Error::InvalidParameterName(other.to_string()),
        })
    })
    .await;
    kit.wholes(2).await;
    let readers = running_scanner(&kit).readers();
    assert!(readers.version.is_some(), "the stored version is read");
    assert!(
        readers.octo_ids,
        "an Octo-mode server records ids whatever version Navidrome once reported"
    );
    kit.stop().await;
}

#[tokio::test]
async fn a_restart_finishes_the_album_refresh_a_stop_cut_off() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    for i in 1..=3 {
        fs.put(
            &format!("A/{i:02}.flac"),
            &song(&format!("Song {i}"), "Alpha", "Band", i),
        );
    }
    kit.apply().await;
    kit.wholes(1).await;
    let lib = kit.main_row().await.lib;
    for i in 1..=3 {
        fs.put(
            &format!("A/{i:02}.flac"),
            &song(&format!("Song {i}"), "Omega", "Band", i),
        );
    }
    let scanner = running_scanner(&kit);
    scanner.set_between_commits_hook(Some(stop_between()));
    let stopped = scanner
        .run_pass(
            PassRequest::Whole {
                full: false,
                accept: AcceptMode::No,
            },
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(stopped, Err(PassError::Stopped)), "{stopped:?}");
    scanner.set_between_commits_hook(None);
    let store = kit.store();
    assert_eq!(marks(&store, lib).await, 1, "the rows commit left its mark");
    assert_eq!(
        stale_album_links(&store).await,
        3,
        "the songs read Omega and still link Alpha"
    );
    let ended = *kit.service.wholes.borrow();
    restart_with(&kit, |_| Ok(())).await;
    kit.wholes(ended + 1).await;
    let store = kit.store();
    assert_eq!(
        stale_album_links(&store).await,
        0,
        "every song links the album its tags name"
    );
    assert_eq!(marks(&store, lib).await, 0, "the mark is cleared");
    kit.stop().await;
}
