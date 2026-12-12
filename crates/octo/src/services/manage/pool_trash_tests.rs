//! Remove and Put back of a Family pool file over the pool's test world. The file moves are
//! `remove::move_file`'s (the run tests cover them); here they are made by hand, as `LiveIo`
//! makes them under the gate, between the pool's own calls.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use super::io::{
    Saved, TrashLook, check_trash, look_in_trash, names_folder, run_targets, saved_of, trash_look,
    trash_targets,
};
use super::pool_trash::{
    LinkedBack, PoolRemoved, copy_trash_of, let_go_all, link_back, mark_copies_home, move_back, place_of,
    plan, put_back_words, running, trash_of,
};
use super::remove::Moved;
use super::runs::words;
use crate::services::family::test_support::World;
use crate::services::gate::gated_fs::{GatedFsError, PassSet, Target};
use crate::services::gate::{GateCancel, PointOneOutcome, TargetSet, TestGate};

const SONG: &str = "Artist/Album/01 Song.mp3";

fn there(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn copy_on_disk(place: &Path) -> Result<bool, std::io::Error> {
    match std::fs::symlink_metadata(place) {
        Ok(meta) => Ok(meta.file_type().is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn shift(from: &str, to: &str) {
    std::fs::create_dir_all(Path::new(to).parent().expect("a folder")).expect("folders");
    std::fs::rename(from, to).expect("moved");
}

/// A pool file Alex and Sam both link, removed by run `run-1`: planned, moved to the trash, and
/// let go. Answers its path and what the removal took away.
async fn removed(world: &World) -> (String, PoolRemoved) {
    let pooled = world.pool_file(SONG, 10);
    world.pool.link(&pooled, "alex").await.expect("alex has it");
    world.pool.link(&pooled, "sam").await.expect("sam has it");
    let removed = plan(&world.pool, "run-1", &pooled, copy_on_disk)
        .expect("reads")
        .expect("a pool file");
    shift(&pooled, &removed.trash);
    let_go_all(&world.pool, &removed).await;
    (pooled, removed)
}

fn refs(world: &World, pooled: &str) -> Vec<String> {
    let mut refs = world
        .pool
        .store()
        .get(pooled)
        .map(|file| file.refs)
        .unwrap_or_default();
    refs.sort_unstable();
    refs
}

/// A pool file Alex links and Sam holds an own copy of (`bytes`), removed by run `run-3`: the
/// pool file and Sam's copy moved to the trash, and both members let go. Answers the pool path,
/// what the removal took away, Sam's place and where Sam's copy waits.
async fn removed_with_sams_copy(world: &World, bytes: &[u8]) -> (String, PoolRemoved, String, String) {
    let pooled = world.pool_file(SONG, 10);
    world.pool.link(&pooled, "alex").await.expect("alex has it");
    let sam_place = world.pool.link_path(&pooled, "sam").expect("a place");
    std::fs::create_dir_all(Path::new(&sam_place).parent().expect("a folder")).expect("folders");
    std::fs::write(&sam_place, bytes).expect("a copy");
    world.pool.store().add_ref(&pooled, "sam");
    let removed = plan(&world.pool, "run-3", &pooled, copy_on_disk)
        .expect("reads")
        .expect("a pool file");
    let sam = removed
        .links
        .iter()
        .find(|link| link.member == "sam")
        .expect("sam");
    let sam_trash = sam.copy.clone().expect("sam's copy waits in the trash");
    shift(&pooled, &removed.trash);
    shift(&sam_place, &sam_trash);
    let_go_all(&world.pool, &removed).await;
    (pooled, removed, sam_place, sam_trash)
}

/// Fresh passes over both roots, as `LiveIo::pool_step` holds them.
async fn both_passes(gate: &TestGate) -> PassSet {
    let mut unlocked = gate.mint_unlocked();
    match gate
        .gate
        .point_one(&mut unlocked, TargetSet::both(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass.into_passes(),
        other => panic!("expected passes, got {other:?}"),
    }
}

/// Alex's song saved in Alex's library trash, under the members' folder.
fn saved_copy(world: &World) -> std::path::PathBuf {
    let trashed = Path::new(&world.members()).join("alex/.octo-trash/run-1/Artist/Album/01 Song.mp3");
    std::fs::create_dir_all(trashed.parent().expect("a folder")).expect("folders");
    std::fs::write(&trashed, vec![7u8; 10]).expect("the saved copy");
    trashed
}

#[tokio::test]
async fn a_pool_file_put_back_is_linked_back_to_both_members_and_the_pool_keeps_it() {
    let world = World::new(None);
    let (pooled, removed) = removed(&world).await;
    let mut members: Vec<&str> = removed.links.iter().map(|link| link.member.as_str()).collect();
    members.sort_unstable();
    assert_eq!(members, ["alex", "sam"], "both members' links are recorded");
    assert!(
        removed
            .links
            .iter()
            .all(|link| link.rel == SONG && link.copy.is_none())
    );
    assert_eq!(removed.trash, trash_of(&world.pool.members_root(), "run-1", SONG));
    assert!(removed.record.is_some());
    let places: Vec<_> = removed
        .links
        .iter()
        .map(|link| place_of(&world.pool, link))
        .collect();
    assert!(places.iter().all(|place| !there(place)), "every member let go");
    assert!(
        world.pool.store().get(&pooled).is_none(),
        "the pool dropped its record"
    );
    assert!(
        Path::new(&removed.trash).is_file(),
        "the file waits in the run's trash, not the Family trash"
    );

    shift(&removed.trash, &pooled);
    let back = link_back(&world.pool, &removed).await;
    assert_eq!((back.linked.len(), back.gone, back.failed), (2, 0, 0));
    assert_eq!(put_back_words(&back, 0, false), None);
    assert!(places.iter().all(|place| there(place)), "both links exist again");
    assert_eq!(refs(&world, &pooled), ["alex", "sam"]);

    for _ in 0..2 {
        assert_eq!(world.pool.sweep_dangling().await, 0);
        world.later(11);
    }
    assert!(
        !world.pool.gc(&pooled).await,
        "the pool's tidy keeps a file its members link"
    );
    assert!(Path::new(&pooled).is_file());
    assert!(places.iter().all(|place| there(place)));
    assert_eq!(refs(&world, &pooled), ["alex", "sam"]);
}

#[tokio::test]
async fn a_put_back_skips_a_member_who_left_and_says_so() {
    let world = World::new(None);
    let (pooled, removed) = removed(&world).await;
    assert!(world.family.remove_member("sam"));
    shift(&removed.trash, &pooled);
    let back = link_back(&world.pool, &removed).await;
    assert_eq!((back.linked.len(), back.gone, back.failed), (1, 1, 0));
    assert_eq!(back.linked[0].member, "alex");
    assert_eq!(
        put_back_words(&back, 0, false).as_deref(),
        Some("Not linked back into 1 library that is gone.")
    );
    assert_eq!(
        words::not_linked_back(2),
        "Not linked back into 2 libraries that are gone."
    );
    let alex = removed
        .links
        .iter()
        .find(|link| link.member == "alex")
        .expect("alex");
    assert!(there(&place_of(&world.pool, alex)));
    assert_eq!(refs(&world, &pooled), ["alex"]);
    let both = LinkedBack {
        gone: 1,
        failed: 1,
        ..LinkedBack::default()
    };
    assert_eq!(
        put_back_words(&both, 1, true).as_deref(),
        Some(
            "Not linked back into 1 library that is gone. Will appear in 1 library once it starts. Octo couldn't link this song back into 1 library. Octo will show this change shortly"
        )
    );
    assert_eq!(
        words::waiting_for_start(2),
        "Will appear in 2 libraries once they start."
    );
}

#[tokio::test]
async fn remove_lets_every_member_go_and_keeps_a_members_own_copy_in_the_trash() {
    let world = World::new(None);
    let pooled = world.pool_file(SONG, 10);
    world.pool.link(&pooled, "alex").await.expect("alex has it");
    // Sam holds a copy of their own (copy mode, or a disk that refused the link).
    let sam_place = world.pool.link_path(&pooled, "sam").expect("a place");
    std::fs::create_dir_all(Path::new(&sam_place).parent().expect("a folder")).expect("folders");
    std::fs::write(&sam_place, vec![7u8; 10]).expect("a copy");
    world.pool.store().add_ref(&pooled, "sam");

    let removed = plan(&world.pool, "run-2", &pooled, copy_on_disk)
        .expect("reads")
        .expect("a pool file");
    let sam = removed
        .links
        .iter()
        .find(|link| link.member == "sam")
        .expect("sam");
    let sam_trash = copy_trash_of(&world.pool.members_root(), "run-2", "sam", SONG);
    assert_eq!(sam.copy.as_deref(), Some(sam_trash.as_str()));
    let alex = removed
        .links
        .iter()
        .find(|link| link.member == "alex")
        .expect("alex");
    assert_eq!(
        alex.copy, None,
        "a link is made again, so nothing of it waits in the trash"
    );

    shift(&pooled, &removed.trash);
    shift(&sam_place, &sam_trash);
    let_go_all(&world.pool, &removed).await;
    assert!(!there(&place_of(&world.pool, alex)) && !there(Path::new(&sam_place)));
    assert!(Path::new(&sam_trash).is_file(), "Sam's copy waits in the trash");
    assert!(world.pool.store().get(&pooled).is_none());
}

#[tokio::test]
async fn a_family_member_songs_put_back_finds_its_saved_copy_under_the_members_folder() {
    let world = World::new(None);
    assert_eq!(
        run_targets(Some(&world.pool)),
        TargetSet::both(),
        "Family on: a run's calls reach the members' folder"
    );
    let off = World::with_family(None, false);
    assert_eq!(run_targets(Some(&off.pool)), TargetSet::music_root());
    assert_eq!(run_targets(None), TargetSet::music_root());

    // Alex's song went to Alex's library trash, under the members' folder. The look goes through
    // `look_in_trash`, all `LiveIo::in_trash` does; a look that left the pool undeclared would
    // need it mid-call, which the test gate's guard fails.
    let trashed = saved_copy(&world);
    let gate = TestGate::new(world.music(), world.members());
    let parts = gate.parts();
    assert_eq!(
        look_in_trash(
            &parts,
            Some(&world.pool),
            &CancellationToken::new(),
            trashed.clone()
        )
        .await,
        Saved::There,
        "the saved copy is found, so Put back runs"
    );
    let gone = trashed.with_file_name("02 Other.mp3");
    assert_eq!(
        look_in_trash(&parts, Some(&world.pool), &CancellationToken::new(), gone).await,
        Saved::Gone,
        "a saved copy that is not there is gone"
    );

    for refusal in [
        GatedFsError::NeedsGate(Target::Pool),
        GatedFsError::Stale(Target::Pool),
    ] {
        assert!(
            trash_look(Err(refusal)).is_err(),
            "a refusal the gate retries is never read as gone"
        );
    }
    let denied = GatedFsError::UnrootedIo {
        op: "lstat",
        path: trashed.clone(),
        source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    };
    assert_eq!(
        trash_look(Err(denied)).ok(),
        Some(true),
        "a file Octo cannot look at counts as there"
    );
}

#[tokio::test]
async fn with_family_off_a_member_songs_put_back_waits_without_parking_and_says_why() {
    let off = World::with_family(None, false);
    let trashed = saved_copy(&off);
    assert_eq!(
        trash_targets(Some(&off.pool), &trashed),
        TargetSet::both(),
        "a look under the members' folder declares the pool, Family on or off"
    );
    let gate = TestGate::new(off.music(), off.members());
    gate.checker.set_wait(Target::Pool, "Family is off.", false);
    // One look and no park: the request gets its answer while the pool's folder stays closed.
    assert_eq!(
        check_trash(
            &gate.parts(),
            trash_targets(Some(&off.pool), &trashed),
            &CancellationToken::new(),
            trashed.clone()
        )
        .await,
        TrashLook::Closed(Target::Pool)
    );
    assert_eq!(
        look_in_trash(&gate.parts(), Some(&off.pool), &CancellationToken::new(), trashed).await,
        Saved::WaitsForFamily,
        "never read as gone; the song is queued and waits for Family"
    );

    // Family on, the members' disk not reachable: the song waits for its folder.
    let world = World::new(None);
    let trashed_on = saved_copy(&world);
    let closed = TestGate::new(world.music(), world.members());
    closed
        .checker
        .set_wait(Target::Pool, "The disk is not reachable.", false);
    assert_eq!(
        look_in_trash(
            &closed.parts(),
            Some(&world.pool),
            &CancellationToken::new(),
            trashed_on
        )
        .await,
        Saved::WaitsForFolder
    );
    assert_eq!(
        saved_of(TrashLook::Closed(Target::MusicRoot), false),
        Saved::WaitsForFolder
    );

    // An empty members' path reads as `/`, which names no folder: no main library path is ever
    // taken for a member's.
    assert!(!names_folder("/") && !names_folder(""));
    assert!(names_folder(&world.members()));
}

#[tokio::test]
async fn a_put_back_leaves_the_own_copy_of_a_member_who_left_in_the_trash() {
    let world = World::new(None);
    let (pooled, removed, sam_place, sam_trash) = removed_with_sams_copy(&world, b"sam's own copy").await;
    assert!(world.family.remove_member("sam"), "Sam leaves the family");
    assert!(!world.pool.has_member("sam") && world.pool.has_member("alex"));

    let gate = TestGate::new(world.music(), world.members());
    let passes = both_passes(&gate).await;
    assert_eq!(
        move_back(&passes, &world.pool, &removed).expect("moves"),
        (Moved::Done, Vec::new())
    );
    assert!(Path::new(&pooled).is_file(), "the pool file is home");
    assert!(
        !there(Path::new(&sam_place)),
        "nothing appears in the folder of a member who left"
    );
    assert!(Path::new(&sam_trash).is_file(), "the copy stays in the trash");

    let back = link_back(&world.pool, &removed).await;
    assert_eq!((back.linked.len(), back.gone, back.failed), (1, 1, 0));
    assert_eq!(
        put_back_words(&back, 0, false).as_deref(),
        Some("Not linked back into 1 library that is gone.")
    );
}

/// A copy Octo made where a link was not shown is still Octo's after the song's removal is put
/// back, so the member leaving takes it to the trash; a member's own file that took the place
/// meanwhile is never taken for it.
#[tokio::test]
async fn a_put_back_copy_octo_made_is_still_octos_and_a_new_file_in_its_place_is_not() {
    for taken in [false, true] {
        let world = World::new(None);
        let pooled = world.pool_file(SONG, 10);
        world.pool.link(&pooled, "alex").await.expect("alex has it");
        let place = world.pool.link(&pooled, "sam").await.expect("sam has it");
        assert!(world.pool.copy_unshown_link("sam", &place).await);
        let removed = plan(&world.pool, "run-4", &pooled, copy_on_disk)
            .expect("reads")
            .expect("a pool file");
        let trashed = copy_trash_of(&world.pool.members_root(), "run-4", "sam", SONG);
        shift(&pooled, &removed.trash);
        shift(&place, &trashed);
        let_go_all(&world.pool, &removed).await;
        if taken {
            std::fs::create_dir_all(Path::new(&place).parent().expect("a folder")).expect("folders");
            std::fs::write(&place, b"sam's own").expect("written");
        }

        let gate = TestGate::new(world.music(), world.members());
        let passes = both_passes(&gate).await;
        let (moved, home) = move_back(&passes, &world.pool, &removed).expect("moves");
        assert_eq!(moved, Moved::Done);
        link_back(&world.pool, &removed).await;
        mark_copies_home(&world.pool, &removed, &home);
        assert_eq!(refs(&world, &pooled), ["alex", "sam"]);

        world.pool.unlink(&pooled, "sam").await.expect("let go");
        assert_eq!(
            there(Path::new(&place)),
            taken,
            "only Sam's own file stays (taken: {taken})"
        );
    }
}

#[tokio::test]
async fn a_stopped_members_own_copy_comes_back_intact_and_their_library_shows_it_once_it_starts() {
    let world = World::new(None);
    let own: &[u8] = b"sam's own copy, edited in copy mode";
    let (pooled, removed, sam_place, sam_trash) = removed_with_sams_copy(&world, own).await;
    // Sam is still in the family; only their library is stopped.
    assert!(world.pool.has_member("sam"));

    let gate = TestGate::new(world.music(), world.members());
    let passes = both_passes(&gate).await;
    assert_eq!(
        move_back(&passes, &world.pool, &removed).expect("moves"),
        (Moved::Done, vec!["sam".to_string()])
    );
    assert!(!there(Path::new(&sam_trash)), "Sam's copy left the trash");
    let back = link_back(&world.pool, &removed).await;
    assert_eq!(
        (back.linked.len(), back.gone, back.failed),
        (2, 0, 0),
        "a stopped library is not a gone one"
    );
    let meta = std::fs::symlink_metadata(&sam_place).expect("Sam's copy is home");
    assert!(
        meta.file_type().is_file(),
        "the pool's link step left Sam's copy as it is, not a new link"
    );
    assert_eq!(
        std::fs::read(&sam_place).expect("reads"),
        own,
        "the copy's bytes are unchanged"
    );
    assert_eq!(refs(&world, &pooled), ["alex", "sam"]);

    // Alex's library runs; Sam's is stopped.
    let (handles, stopped) = running(&world.pool, &back.linked, |place| {
        (place != Path::new(&sam_place)).then(|| place.to_path_buf())
    });
    assert_eq!((handles.len(), stopped), (1, 1));
    assert_eq!(
        put_back_words(&back, stopped, false).as_deref(),
        Some("Will appear in 1 library once it starts.")
    );

    // What Sam's library reads when it starts: the pool's link step asked library 4 to scan and
    // told the index the file is placed there. The pool's test world has no `OwnLibraryService`,
    // so `sync_secondary_libraries` itself does not run here.
    assert!(
        world.library.targeted().contains(&4),
        "Sam's library is asked to scan the file"
    );
    assert_eq!(world.index.placed_library_of(&sam_place), Some(4));
}
