//! The one-time fill of `missing_kind`: a missing song a trash note names is marked trashed, a
//! missing song no note names stays unknown, a present song is untouched, and each store is
//! filled once.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::FutureExt;
use rusqlite::params;

use super::missing_kind::{self, TrashNotes};
use super::service_kit::{MUSIC, ServiceKit, Setup};
use crate::services::own_library::test_kit::song;

/// Notes naming `ids`, counting how many times they were read.
fn counting_notes(ids: Vec<String>) -> (TrashNotes, Arc<AtomicUsize>) {
    let read = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&read);
    let notes: TrashNotes = Arc::new(move |_music_root: String| {
        counted.fetch_add(1, Ordering::SeqCst);
        let ids = ids.clone();
        async move { Some(ids) }.boxed()
    });
    (notes, read)
}

async fn kind_of(kit: &ServiceKit, id: &str) -> Option<String> {
    let id = id.to_owned();
    kit.store()
        .read(move |conn| {
            conn.query_row("SELECT missing_kind FROM song WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
        })
        .await
        .expect("the song reads")
}

#[tokio::test]
async fn songs_a_trash_note_names_are_marked_trashed_once() {
    let kit = ServiceKit::start(Setup::default()).await;
    let fs = kit.fs(MUSIC);
    fs.put("A/a.flac", &song("a", "Album", "Artist", 1));
    fs.put("A/b.flac", &song("b", "Album", "Artist", 2));
    fs.put("A/c.flac", &song("c", "Album", "Artist", 3));
    kit.apply().await;
    kit.wholes(1).await;
    let ids = kit.ids().await;
    let id_of = |path: &str| {
        ids.iter()
            .find(|(_, at)| at.as_deref() == Some(path))
            .expect("indexed")
            .0
            .clone()
    };
    let (a, b, c) = (id_of("A/a.flac"), id_of("A/b.flac"), id_of("A/c.flac"));
    // Songs that went missing before the column existed: missing, kind unknown.
    {
        let (a, b) = (a.clone(), b.clone());
        kit.store()
            .write(move |tx| {
                tx.execute(
                    "UPDATE song SET rel_path = NULL, missing_since = 1, missing_kind = NULL WHERE id IN (?1, ?2)",
                    params![a, b],
                )?;
                Ok(())
            })
            .await
            .expect("marked missing");
    }
    let (notes, read) = counting_notes(vec![a.clone(), c.clone(), "not-a-song".to_owned()]);

    missing_kind::run_once(&kit.store(), &notes, MUSIC.to_owned()).await;
    assert_eq!(kind_of(&kit, &a).await.as_deref(), Some("trashed"));
    assert_eq!(kind_of(&kit, &b).await, None, "missing, and no note names it");
    assert_eq!(kind_of(&kit, &c).await, None, "named, but not missing");
    assert!(missing_kind::backfilled(&kit.store()).await.expect("read"));

    missing_kind::run_once(&kit.store(), &notes, MUSIC.to_owned()).await;
    assert_eq!(
        read.load(Ordering::SeqCst),
        1,
        "the notes are read once per store"
    );
    assert_eq!(
        missing_kind::backfill(&kit.store(), vec![b.clone()])
            .await
            .expect("ran"),
        None,
        "a filled store is not filled again"
    );
    assert_eq!(kind_of(&kit, &b).await, None);
    kit.stop().await;
}

#[tokio::test]
async fn the_start_reads_the_trash_notes_once_per_store() {
    let kit = ServiceKit::start(Setup::default()).await;
    kit.fs(MUSIC).put("A/a.flac", &song("a", "Album", "Artist", 1));
    let (notes, read) = counting_notes(Vec::new());
    kit.service.set_trash_notes(notes);
    kit.apply().await;
    kit.wholes(1).await;
    assert_eq!(read.load(Ordering::SeqCst), 1);
    assert!(missing_kind::backfilled(&kit.store()).await.expect("read"));

    kit.set_enabled(false).await;
    kit.set_enabled(true).await;
    kit.wholes(2).await;
    assert_eq!(
        read.load(Ordering::SeqCst),
        1,
        "a store filled once is not filled again"
    );
    kit.stop().await;
}

/// The real reader over a trash holding one removal's note answers that note's song id.
#[tokio::test]
async fn the_real_reader_answers_the_song_id_of_each_trash_note() {
    use octo_core::settings::{AppSettings, SettingsStore};

    use crate::services::library::{LibraryActionJournal, LibraryActionQuarantine};

    let music = tempfile::tempdir().expect("a music folder");
    let root = music.path().to_string_lossy().into_owned();
    let quarantine = Arc::new(LibraryActionQuarantine::new(Arc::new(SettingsStore::for_tests(
        AppSettings::default(),
    ))));
    let day = format!(
        "{}/{}",
        quarantine.root_for(&root),
        chrono::Utc::now().format("%Y-%m-%d")
    );
    std::fs::create_dir_all(&day).expect("a day folder");
    let trashed = format!("{day}/Teardrop.flac");
    std::fs::write(&trashed, b"audio").expect("the trashed song");
    std::fs::write(
        format!("{trashed}{}", LibraryActionQuarantine::MANIFEST_SUFFIX),
        r#"{"OriginalPath":"/music/Teardrop.flac","NavidromeId":"nd-teardrop","Action":"Delete"}"#,
    )
    .expect("its note");

    let notes = missing_kind::trash_notes(quarantine, Arc::new(LibraryActionJournal::new()));

    assert_eq!(notes(root).await, Some(vec!["nd-teardrop".to_string()]));
}
