use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::services::own_library::clock::{Clock, ManualClock};
use crate::services::own_library::mem_fs::MemFs;
use crate::services::own_library::seam::{RootSeam, SeamConfig};
use crate::services::own_library::seam_types::RootFs;
use crate::services::own_library::state::LibraryStateCell;
use crate::services::own_library::test_kit::KIT_START_MS;

fn library(id: i64, folder: &str) -> NavLibrary {
    NavLibrary {
        id,
        name: format!("Library {id}"),
        folder: PathBuf::from(folder),
        path: folder.to_owned(),
    }
}

fn seen(_: &Path) -> bool {
    true
}

fn unseen(_: &Path) -> bool {
    false
}

fn seam(fs: &Arc<MemFs>) -> Arc<RootSeam> {
    RootSeam::new(
        Arc::clone(fs) as Arc<dyn RootFs>,
        ManualClock::new(KIT_START_MS) as Arc<dyn Clock>,
        LibraryStateCell::new(),
        SeamConfig {
            watchdog: Duration::from_millis(50),
            parse_deadline: Duration::from_millis(200),
            racy_window: Duration::from_millis(2_000),
        },
    )
}

fn sample(path: &str, size: usize) -> SampleSong {
    SampleSong {
        path: LibPath::from_text(path),
        size: i64::try_from(size).expect("fits"),
    }
}

#[test]
fn a_music_folder_that_is_a_library_is_the_root() {
    let found = target(Path::new("/music"), "", &[library(1, "/music")], &seen);
    assert_eq!(found.root, PathBuf::from("/music"));
    assert_eq!(found.library.map(|library| library.id), Some(1));
    assert!(found.prefix.is_root());
    assert!(found.by_name);
}

#[test]
fn inside_a_library_its_folder_is_the_root_when_octo_can_see_it() {
    let libraries = [library(1, "/data/music")];
    let seen_root = target(Path::new("/data/music/rock"), "", &libraries, &seen);
    assert_eq!(seen_root.root, PathBuf::from("/data/music"));
    assert!(seen_root.prefix.is_root());

    let unseen_root = target(Path::new("/data/music/rock"), "", &libraries, &unseen);
    assert_eq!(unseen_root.root, PathBuf::from("/data/music/rock"));
    assert_eq!(unseen_root.prefix, LibPath::from_text("rock"));
    assert_eq!(unseen_root.library.map(|library| library.id), Some(1));
}

#[test]
fn the_deepest_library_holding_the_folder_wins() {
    let found = target(
        Path::new("/data/music/a"),
        "",
        &[library(1, "/data"), library(2, "/data/music")],
        &unseen,
    );
    assert_eq!(found.library.map(|library| library.id), Some(2));
    assert_eq!(found.prefix, LibPath::from_text("a"));
}

#[test]
fn a_folder_holding_libraries_takes_the_pinned_one_then_the_lowest_id() {
    let libraries = [library(1, "/data/a"), library(2, "/data/b")];
    assert_eq!(
        target(Path::new("/data"), "", &libraries, &seen).root,
        PathBuf::from("/data/a")
    );
    assert_eq!(
        target(Path::new("/data"), "/data/b", &libraries, &seen).root,
        PathBuf::from("/data/b")
    );
}

#[test]
fn with_no_relation_the_music_folder_stays_the_root_and_only_a_sample_places_it() {
    let found = target(Path::new("/music"), "", &[library(1, "/elsewhere")], &seen);
    assert_eq!(found.root, PathBuf::from("/music"));
    assert_eq!(found.library.map(|library| library.id), Some(1));
    assert!(!found.by_name);

    let alone = target(Path::new("/music"), "", &[], &seen);
    assert!(alone.library.is_none());
    assert!(
        alone.by_name,
        "with no Navidrome library there is nothing to place"
    );
}

#[test]
fn libraries_read_the_remote_path_first_and_come_sorted() {
    let answer = json!([
        { "id": 2, "name": "B", "path": "/b", "remotePath": "/mnt/b" },
        { "id": 1, "name": "A", "path": "/a" },
        { "name": "no id", "path": "/c" }
    ]);
    let libraries = parse_libraries(&answer);
    assert_eq!(libraries.len(), 2);
    assert_eq!(
        (libraries[0].id, libraries[0].folder.clone()),
        (1, PathBuf::from("/a"))
    );
    assert_eq!(
        (
            libraries[1].id,
            libraries[1].folder.clone(),
            libraries[1].path.as_str()
        ),
        (2, PathBuf::from("/mnt/b"), "/b")
    );
    assert!(parse_libraries(&json!({ "error": "no" })).is_empty());
}

#[test]
fn samples_keep_the_present_songs_of_the_library_by_their_inside_path() {
    let music = library(1, "/music");
    let rows = [
        json!({ "libraryId": 1, "path": "/music/A/a.flac", "size": 10 }),
        json!({ "libraryId": 2, "path": "/other/B/b.flac", "size": 11 }),
        json!({ "libraryId": 1, "path": "A/gone.flac", "size": 12, "missing": true }),
        json!({ "path": "C/c.flac", "size": 13 }),
        json!({ "libraryId": 1, "path": "D/no-size.flac" }),
    ];
    assert_eq!(
        parse_samples(&rows, &music),
        vec![sample("A/a.flac", 10), sample("C/c.flac", 13)]
    );
}

#[tokio::test]
async fn more_than_half_found_at_their_size_verifies() {
    let fs = Arc::new(MemFs::new());
    fs.put("A/a.flac", "aaaa");
    fs.put("A/b.flac", "bbbbbb");
    let place = target(Path::new("/music"), "", &[library(1, "/music")], &seen);
    let samples = [
        sample("A/a.flac", 4),
        sample("A/b.flac", 6),
        sample("A/c.flac", 9),
    ];
    assert_eq!(
        verify(&seam(&fs), &place, &samples).await,
        Verified::Yes {
            matched: 2,
            sampled: 3
        }
    );

    let wrong = [sample("A/a.flac", 4), sample("A/b.flac", 7)];
    let verified = verify(&seam(&fs), &place, &wrong).await;
    assert_eq!(
        verified,
        Verified::No {
            matched: 1,
            sampled: 2
        }
    );
    assert!(verified.line().expect("a line").contains("1 of 2 found"));
}

#[tokio::test]
async fn the_prefix_comes_off_and_songs_outside_it_are_not_sampled() {
    let fs = Arc::new(MemFs::new());
    fs.put("A/a.flac", "aaaa");
    let place = target(
        Path::new("/data/music/rock"),
        "",
        &[library(1, "/data/music")],
        &unseen,
    );
    let samples = [sample("rock/A/a.flac", 4), sample("jazz/B/b.flac", 5)];
    assert_eq!(
        verify(&seam(&fs), &place, &samples).await,
        Verified::Yes {
            matched: 1,
            sampled: 1
        }
    );
}

#[tokio::test]
async fn with_no_sample_inside_only_a_placement_by_name_stands() {
    let fs = Arc::new(MemFs::new());
    let named = target(Path::new("/music"), "", &[library(1, "/music")], &seen);
    assert!(verify(&seam(&fs), &named, &[]).await.is_yes());
    let unnamed = target(Path::new("/music"), "", &[library(1, "/elsewhere")], &seen);
    assert!(matches!(
        verify(&seam(&fs), &unnamed, &[]).await,
        Verified::CannotTell(_)
    ));
}

#[tokio::test]
async fn a_folder_that_hangs_cannot_tell_and_changes_nothing() {
    let fs = Arc::new(MemFs::new());
    fs.put("A/a.flac", "aaaa");
    fs.hang("A/a.flac");
    let place = target(Path::new("/music"), "", &[library(1, "/music")], &seen);
    let verified = verify(&seam(&fs), &place, &[sample("A/a.flac", 4)]).await;
    fs.release_all();
    assert_eq!(
        verified,
        Verified::CannotTell("the music folder is not answering".to_owned())
    );
    assert!(!verified.is_yes());
}
