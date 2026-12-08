//! A promote and a members' better copy tell the library which songs the new file replaces,
//! before the file appears, and settle that record after the move or when the move fails.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::services::family::test_support::World;
use crate::services::own_library::service::known_fake::{FakeKnown, Settle, Told};

const SONG: &str = "Artist/Album/01 Song.mp3";

fn telling(world: &World) -> Arc<Told> {
    let told = Arc::new(Told::default());
    world
        .pool
        .set_known_replacements(Arc::new(FakeKnown::new(Arc::clone(&told))));
    told
}

#[tokio::test]
async fn a_promote_records_every_members_link_as_one_replacement_before_the_move() {
    let world = World::new(None);
    let told = telling(&world);
    let pooled = world.pool_file(SONG, 10);
    let alex = world.pool.link(&pooled, "alex").await.expect("linked");
    let sam = world.pool.link(&pooled, "sam").await.expect("linked");

    let shared = world.pool.promote(&pooled).await.expect("moved");

    assert_eq!(shared, format!("{}/{SONG}", world.music()));
    assert_eq!(
        told.begun(),
        vec![(
            vec![PathBuf::from(&alex), PathBuf::from(&sam)],
            PathBuf::from(&shared)
        )],
        "one record names both members' songs"
    );
    assert_eq!(
        told.there_at_begin(),
        vec![false],
        "recorded before the file appeared"
    );
    assert_eq!(told.settled(), vec![(PathBuf::from(&shared), Settle::Landed)]);
}

#[tokio::test]
async fn a_promote_whose_move_fails_settles_its_record_from_the_disk() {
    let world = World::new(None);
    let told = Arc::new(Told::default());
    world
        .pool
        .set_known_replacements(Arc::new(FakeKnown::blocking(Arc::clone(&told))));
    let pooled = world.pool_file(SONG, 10);
    world.pool.link(&pooled, "alex").await.expect("linked");

    assert!(world.pool.promote(&pooled).await.is_err());

    let target = PathBuf::from(format!("{}/{SONG}", world.music()));
    assert_eq!(told.begun().len(), 1);
    assert_eq!(told.settled(), vec![(target, Settle::Failed)]);
    assert!(Path::new(&pooled).is_file(), "the song is where it was");
}

#[tokio::test]
async fn a_better_copy_records_each_members_link_before_it_is_made() {
    let world = World::new(None);
    let told = telling(&world);
    let mp3 = world.pool_file(SONG, 10);
    let alex_old = world.pool.link(&mp3, "alex").await.expect("linked");
    let sam_old = world.pool.link(&mp3, "sam").await.expect("linked");
    let flac_rel = SONG.replace(".mp3", ".flac");
    let flac = world.pool_file(&flac_rel, 30);
    let alex_new = format!("{}/alex/{flac_rel}", world.members());
    let sam_new = format!("{}/sam/{flac_rel}", world.members());

    let moved = world.pool.repoint(&mp3, &flac).await;

    assert_eq!(moved, ["alex", "sam"]);
    assert_eq!(
        told.begun(),
        vec![
            (vec![PathBuf::from(&alex_old)], PathBuf::from(&alex_new)),
            (vec![PathBuf::from(&sam_old)], PathBuf::from(&sam_new)),
        ]
    );
    assert_eq!(
        told.there_at_begin(),
        vec![false, false],
        "recorded before each new link"
    );
    assert_eq!(
        told.settled(),
        vec![
            (PathBuf::from(&alex_new), Settle::Landed),
            (PathBuf::from(&sam_new), Settle::Landed),
        ]
    );
}
