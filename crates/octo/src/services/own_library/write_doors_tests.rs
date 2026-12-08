//! The doors the write reports and the tag funnel use: skips follow the library's rules, a
//! scoped pass runs on that library's scanner, a file's other names are found by its file id,
//! the copy check compares codec and length, and the hooks follow the server's mode.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use octo_core::settings::AppSettings;
use octo_library::LibPath;
use rusqlite::params;

use super::service_kit::{MUSIC, ServiceKit, Setup};
use super::*;
use crate::services::gate::file_lock::{FileLocks, StreamRegistry};
use crate::services::gate::tag_journal::FileTagJournal;
use crate::services::library::library_edit_service::LibraryRescan;
use crate::services::own_library::kinds::PassKind;
use crate::services::own_library::test_kit::song;

fn rel(path: &str) -> LibPath {
    LibPath::from_bytes(path.as_bytes().to_vec())
}

async fn started(watch: bool) -> ServiceKit {
    let kit = ServiceKit::start(Setup::default()).await;
    let mut settings: AppSettings = (*kit.state.settings.current()).clone();
    settings.own_library.watch = watch;
    kit.state.settings.set(settings);
    kit.fs(MUSIC).put("A/a.flac", &song("a", "Album", "Artist", 1));
    kit.apply().await;
    kit.wholes(1).await;
    kit
}

#[tokio::test]
async fn skips_follow_the_librarys_rules_and_a_library_not_running_skips_everything() {
    let kit = started(true).await;
    assert!(!kit.service.skips(1, &rel("A"), true));
    assert!(!kit.service.skips(1, &rel("A/a.flac"), false));
    assert!(kit.service.skips(1, &rel("@Recycle"), true));
    assert!(kit.service.skips(99, &rel("A"), true));
    kit.stop().await;
}

#[tokio::test]
async fn a_scoped_pass_runs_on_that_librarys_scanner() {
    // No watcher: only the asked pass can find the new file.
    let kit = started(false).await;
    kit.fs(MUSIC).put("A/b.flac", &song("b", "Album", "Artist", 2));

    kit.service.scoped_pass(1, BTreeSet::from([rel("A")]));
    kit.until("a watcher pass ended", |state| {
        state
            .last_pass
            .as_ref()
            .is_some_and(|pass| pass.kind == PassKind::Watcher)
    })
    .await;

    let paths: Vec<Option<String>> = kit.ids().await.into_iter().map(|(_, path)| path).collect();
    assert!(paths.contains(&Some("A/b.flac".to_owned())), "{paths:?}");
    kit.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_files_other_names_are_found_by_its_file_id() {
    let kit = started(true).await;
    kit.fs(MUSIC).put("A/b.flac", &song("b", "Album", "Artist", 2));
    kit.fs(MUSIC).put("A/c.flac", &song("c", "Album", "Artist", 3));
    kit.run_whole(PassRequest::Whole {
        full: false,
        accept: AcceptMode::No,
    })
    .await;
    kit.store()
        .write(|tx| {
            tx.execute(
                "UPDATE song SET dev = 7, ino = 42 WHERE rel_path IN (?1, ?2)",
                params![b"A/a.flac".to_vec(), b"A/b.flac".to_vec()],
            )?;
            tx.execute(
                "UPDATE song SET dev = 7, ino = 43 WHERE rel_path = ?1",
                params![b"A/c.flac".to_vec()],
            )?;
            Ok(())
        })
        .await
        .expect("file ids set");

    let service = Arc::clone(&kit.service);
    let mut found = tokio::task::spawn_blocking(move || service.paths_with_inode(7, 42))
        .await
        .expect("joins");
    found.sort();
    assert_eq!(
        found,
        vec![PathBuf::from("/music/A/a.flac"), PathBuf::from("/music/A/b.flac")]
    );
    let service = Arc::clone(&kit.service);
    let none = tokio::task::spawn_blocking(move || service.paths_with_inode(0, 0))
        .await
        .expect("joins");
    assert!(none.is_empty(), "no file id names no file");
    kit.stop().await;
}

#[tokio::test]
async fn the_main_door_answers_a_path_inside_it() {
    let kit = started(true).await;
    let (ingest, inside) = kit
        .service
        .ingest_for_rel(&rel("A/a.flac"))
        .expect("the main door");
    assert_eq!((ingest.lib(), inside), (1, rel("A/a.flac")));
    assert!(kit.service.ingest_for_rel(&LibPath::root()).is_none());
    assert_eq!(kit.service.ingest_of(1).map(|ingest| ingest.lib()), Some(1));
    assert!(kit.service.ingest_of(99).is_none());
    kit.stop().await;
}

#[tokio::test]
async fn the_copy_check_compares_codec_and_length() {
    let kit = started(true).await;
    let check = kit.service.copy_check();
    let path = Path::new("/music/A/a.flac");
    let mut original = Cursor::new(b"title=a;dur=180".to_vec());

    let mut retagged = Cursor::new(b"title=b;dur=180.05".to_vec());
    assert_eq!(check.same_audio(&mut original, &mut retagged, path), Ok(()));
    let mut longer = Cursor::new(b"title=b;dur=181".to_vec());
    assert!(check.same_audio(&mut original, &mut longer, path).is_err());
    let mut damaged = Cursor::new(b"unreadable".to_vec());
    assert!(check.same_audio(&mut original, &mut damaged, path).is_err());
    kit.stop().await;
}

fn parts(data: &Path) -> WriteParts {
    WriteParts {
        journal: Arc::new(FileTagJournal::open(data).expect("the journal")),
        locks: Arc::new(FileLocks::default()),
        streams: Arc::new(StreamRegistry::default()),
        stream_wait: Duration::ZERO,
        cancel: CancellationToken::new(),
        rescan: Arc::new(LibraryRescan::new(None)),
        runtime: tokio::runtime::Handle::current(),
    }
}

#[tokio::test]
async fn the_hooks_follow_the_servers_mode() {
    let data = tempfile::tempdir().expect("a data folder");
    let octo = ServiceKit::start(Setup::default()).await;
    let installed = octo.service.install_write_hooks(parts(data.path()));
    assert!(installed.sink.is_some(), "Octo mode reports into the library");
    assert!(
        installed.env.door.is_some(),
        "and tag commits go through its door"
    );
    octo.stop().await;

    let navidrome = ServiceKit::start(Setup {
        mode: Mode::Navidrome,
        ..Setup::default()
    })
    .await;
    let installed = navidrome.service.install_write_hooks(parts(data.path()));
    assert!(
        installed.sink.is_none(),
        "Navidrome mode asks Navidrome to rescan"
    );
    assert!(installed.env.door.is_none());
    navidrome.stop().await;
}
