//! The albums `getLibraryActions` names as cross-library: from the last finished check only, and
//! never by starting one.

use std::sync::atomic::AtomicUsize;

use octo_core::settings::AppSettings;

use super::*;
use crate::services::library::library_snapshot::ReadPage;

fn song(id: &str, album: &str, album_id: &str, library: Option<i64>) -> LibrarySongRow {
    LibrarySongRow {
        id: id.into(),
        path: format!("{id}.flac"),
        size: 1,
        suffix: "flac".into(),
        bit_rate: 900,
        title: format!("Song {id}"),
        artist: "Artist".into(),
        duration: Some(200),
        album: Some(album.into()),
        album_id: Some(album_id.into()),
        album_artist: Some("Artist".into()),
        seconds: Some(200.0),
        year: Some(2020),
        genres: vec!["Rock".into()],
        track: Some(1),
        library_id: library,
        ..Default::default()
    }
}

/// A health service over these rows, and how many times the song list was read.
fn service(rows: Vec<LibrarySongRow>) -> (Arc<LibraryHealthService>, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let read_page: ReadPage = Arc::new(move |start, count| {
        if start == 0 {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        let page: Vec<LibrarySongRow> = rows
            .iter()
            .skip(start as usize)
            .take(count as usize)
            .cloned()
            .collect();
        let held = rows.len().saturating_sub(start as usize).min(count as usize);
        async move { Some((page, held)) }.boxed()
    });
    let clock = Clock::system();
    let snapshot = Arc::new(LibrarySnapshot::with(read_page, clock.clone()));
    let health = Arc::new(LibraryHealthService::new(
        snapshot,
        Arc::new(LibraryRescan::new(None)),
        Arc::new(SettingsStore::for_tests(AppSettings::default())),
        HealthServices::default(),
        clock,
    ));
    (health, reads)
}

#[tokio::test]
async fn there_are_no_notes_before_a_check_has_finished_and_asking_never_starts_one() {
    let (health, reads) = service(vec![
        song("a1", "One", "x", Some(1)),
        song("a2", "One", "y", Some(2)),
    ]);

    assert!(health.split_notes().is_none());
    tokio::task::yield_now().await;
    assert!(health.split_notes().is_none());
    assert_eq!(
        reads.load(Ordering::SeqCst),
        0,
        "no read of the library was started"
    );

    // The twin: once a check has run, the same call answers.
    health.report(false).await.expect("a report");
    assert_eq!(health.split_notes().expect("notes").len(), 1);
}

#[tokio::test]
async fn an_album_split_over_two_libraries_is_named_with_its_songs_and_one_inside_a_library_is_not() {
    let (health, _) = service(vec![
        song("a1", "One", "x", Some(1)),
        song("a2", "One", "y", Some(2)),
        song("b1", "Two", "p", Some(1)),
        song("b2", "Two", "q", Some(1)),
    ]);
    let report = health.report(false).await.expect("a report");
    assert_eq!(report.report.split_albums.len(), 2, "both albums are split");

    let notes = health.split_notes().expect("notes");

    assert_eq!(notes.len(), 1);
    let mut songs = notes[0].songs.clone();
    songs.sort();
    assert_eq!(songs, ["a1", "a2"]);
    assert_eq!(notes[0].reason, SPLIT_NOTE_CROSS_LIBRARY);
}

#[tokio::test]
async fn songs_whose_library_is_not_known_never_make_an_album_cross_library() {
    let (health, _) = service(vec![
        song("a1", "One", "x", Some(1)),
        song("a2", "One", "y", None),
        song("b1", "Two", "p", None),
        song("b2", "Two", "q", None),
    ]);
    health.report(false).await.expect("a report");

    assert_eq!(health.split_notes().expect("notes"), Vec::new());
}

#[tokio::test]
async fn no_more_than_the_most_notes_are_sent() {
    let mut rows = Vec::new();
    for number in 0..MAX_SPLIT_NOTES + 1 {
        let album = format!("Album {number}");
        rows.push(song(
            &format!("a{number}"),
            &album,
            &format!("x{number}"),
            Some(1),
        ));
        rows.push(song(
            &format!("b{number}"),
            &album,
            &format!("y{number}"),
            Some(2),
        ));
    }
    let (health, _) = service(rows);
    health.report(false).await.expect("a report");

    assert_eq!(health.split_notes().expect("notes").len(), MAX_SPLIT_NOTES);
}
