//! The album's tracks Octo holds while a hearted song's file is proven, and the put-back after a
//! search, against the fake Lidarr: Octo's own imports wait in the album's hold folder until the
//! hearted song passes its gate, a refused candidate is a track of the album in its own right,
//! every held file goes when nothing passes, a late import is judged by every person's saved gate,
//! a kept copy gives way to the song's proven import, and a pick that ends without a gated import
//! is put back step by step.

use octo_core::fingerprint::heart_gate::{ExpectedSeconds, HeardReading, HeardRecording};
use octo_core::lidarr::lidarr_client::LidarrReleaseChoice;
use tokio::task::JoinHandle;

use super::*;
use crate::services::lidarr::fake_lidarr::GrabFile;
use crate::services::lidarr::lidarr_pick::put_back_searched;
use crate::services::lidarr::{FollowEnd, HeldTrack};

/// `user`'s gate for Teardrop: what they heard is Lidarr's Teardrop recording, `rec-3`.
fn teardrop_gate(user: &str) -> HeartGate {
    HeartGate {
        user: user.into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(HeardRecording {
            ids: vec!["rec-3".into()],
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            ..Default::default()
        }),
        heard: None,
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::NotHeard,
    }
}

/// `user`'s heart of Teardrop with their own gate, in the background; `last` when Lidarr is the
/// chain's last source.
fn gated_heart(
    f: &Fixture,
    service: &LidarrHeartAcquisitionService,
    user: &str,
    last: bool,
) -> JoinHandle<bool> {
    f.tracker.begin(
        "soulseek",
        "teardrop-heart",
        None,
        Some(user),
        Some("Massive Attack"),
        Some("Teardrop"),
        Some("Mezzanine"),
    );
    let (service, user) = (service.clone(), user.to_string());
    tokio::spawn(async move {
        within(service.try_acquire_track(
            "soulseek",
            "teardrop-heart",
            last,
            Some(&user),
            AcquisitionOrigin::Heart,
            &[teardrop_gate(&user)],
        ))
        .await
    })
}

/// Mezzanine's hold folder.
fn hold_folder(f: &Fixture) -> PathBuf {
    f.root.path().join(".octo-incoming/lidarr-held/rg-mezzanine")
}

/// The files Mezzanine's hold folder holds, by the name each was imported under.
fn held_names(f: &Fixture) -> Vec<String> {
    let mut names: Vec<String> = raw_held_names(f)
        .iter()
        .map(|name| without_fresh_id(name))
        .collect();
    names.sort();
    names
}

/// The files Mezzanine's hold folder holds, by their names there.
fn raw_held_names(f: &Fixture) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(hold_folder(f))
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Every audio file under the octo root but the fake Lidarr's own folder, by its path there.
fn audio_files(f: &Fixture) -> Vec<String> {
    fn walk(folder: &Path, root: &Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != ".fake-lidarr" {
                    walk(&path, root, found);
                }
            } else if path
                .extension()
                .is_some_and(|extension| extension == "flac" || extension == "m4a")
            {
                found.push(
                    path.strip_prefix(root)
                        .expect("under the root")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut found = Vec::new();
    walk(f.root.path(), f.root.path(), &mut found);
    found.sort();
    found
}

async fn watching(f: &Fixture, download_id: &str) {
    until(|| {
        f.pending
            .get(ALBUM_ID)
            .is_some_and(|entry| entry.owns_grab(download_id))
    })
    .await;
}

async fn over(f: &Fixture) {
    until(|| f.pending.get(ALBUM_ID).is_none() && !f.claims.heart_busy(ALBUM_ID)).await;
}

/// Waits until the follow has read Lidarr twice more from start to end, and acted on what it read.
/// Each read begins by asking Lidarr's status, so the third one from here begins after two whole
/// reads.
async fn two_whole_follow_reads(f: &Fixture) {
    let begun = || {
        f.lidarr
            .requests()
            .iter()
            .filter(|request| request.path == "/api/v1/system/status")
            .count()
    };
    let before = begun();
    until(|| begun() >= before + 3).await;
}

fn asked_as_heart(f: &Fixture) -> Vec<(String, Vec<String>)> {
    f.asked
        .lock()
        .iter()
        .filter(|asked| asked.origin == Some(AcquisitionOrigin::Heart))
        .map(|asked| (asked.file.clone(), asked.users.clone()))
        .collect()
}

/// A file kept as heard for Teardrop, held for the follow of Mezzanine.
fn hold_kept_copy(f: &Fixture) -> HeldPlacement {
    let folder = f.root.path().join(".octo-incoming/held/lidarr-follow-teardrop");
    std::fs::create_dir_all(&folder).expect("made");
    let held_path = folder.join("03 - Teardrop.m4a");
    std::fs::write(&held_path, b"the version alice heard").expect("written");
    let held = HeldPlacement {
        song: format!("soulseek:{}", f.id("Teardrop")),
        held_path: held_path.to_string_lossy().into_owned(),
        target: f
            .root
            .path()
            .join("Massive Attack/Mezzanine/03 - Teardrop.m4a")
            .to_string_lossy()
            .into_owned(),
        kept: true,
        follows: vec![ALBUM_ID.to_string()],
        users: vec!["alice".into()],
        ..Default::default()
    };
    f.pending.hold_placement(held.clone());
    held
}

/// Octo's import of Mezzanine for a heart of Teardrop, its rows one per step: Angel's file is
/// Octo's first, so it is moved into the hold folder at once and its Lidarr record deleted, and it
/// stays there, untaken, until Teardrop's file passes the heart's gate. Then Angel goes on to the
/// pipeline quietly, as one of the album's tracks under an id of its own, and the hold folder goes.
#[tokio::test]
async fn album_tracks_wait_in_the_hold_folder_until_the_hearted_song_passes() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    let service = f.service(None, 600);
    let heart = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;

    f.lidarr.set_rows_one_per_step(true);
    f.lidarr.set_command_mode(CommandMode::Held);
    f.lidarr.complete("dl-1");
    f.lidarr.refresh();
    // The refresh, the import's files, then Angel's row alone.
    f.lidarr.step();
    f.lidarr.step();
    f.lidarr.step();

    until(|| held_names(&f) == ["01 - Angel.flac"]).await;
    // T34: a held track is filed under a name with a fresh id in front.
    assert!(
        raw_held_names(&f).iter().all(|name| fresh_id_prefixed(name)),
        "{:?}",
        raw_held_names(&f)
    );
    until(|| f.lidarr.deleted() == [100]).await;
    two_whole_follow_reads(&f).await;
    assert!(
        f.taken().is_empty(),
        "nothing lands before the hearted song passes"
    );
    assert!(
        !f.root
            .path()
            .join("Massive Attack/Mezzanine/01 - Angel.flac")
            .exists()
    );
    assert_eq!(f.lidarr.deleted(), [100], "its record went once it was moved");
    assert_eq!(f.pending.get(ALBUM_ID).expect("listed").held_tracks.len(), 1);

    f.lidarr.run_commands();

    assert!(heart.await.expect("the task"));
    // The heart is in once Teardrop lands; Angel goes on after that, off a look at its folder.
    until(|| f.taken().len() == 2).await;
    assert_eq!(f.taken(), ["Angel", "Teardrop"]);
    assert!(!f.quiet("Teardrop"));
    assert!(f.quiet("Angel"));
    let id_of = |title: &str| {
        f.taken
            .lock()
            .iter()
            .find(|t| t.1 == title)
            .map(|t| t.0.clone())
            .expect("taken")
    };
    assert_eq!(id_of("Teardrop"), f.id("Teardrop"));
    assert_ne!(id_of("Angel"), f.id("Teardrop"));
    assert_eq!(
        asked_as_heart(&f),
        [("03 - Teardrop".to_string(), vec!["alice".to_string()])],
        "only the hearted song is judged by the heart's gate"
    );
    // Lidarr writes no tags in the fake, so the file's own tags are its labels.
    assert!(
        f.asked
            .lock()
            .iter()
            .all(|asked| asked.labels == Some(LabelSource::TheFile))
    );
    over(&f).await;
    assert!(!hold_folder(&f).exists(), "the hold folder goes with its entry");
}

/// The hearted song's file is refused: every held track is deleted by Octo itself (Lidarr's
/// records of them went when they were moved, so Lidarr deletes nothing of Octo's), no file is
/// left in the hold folder or the library, and the pick is put back with every delete leaving the
/// disk alone.
#[tokio::test]
async fn album_tracks_are_deleted_when_the_hearted_song_fails_and_no_file_is_left_in_the_hold_folder() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]).finished(),
    );
    f.refused_for_hearts.lock().insert("Teardrop".into());
    let service = f.service(None, 30);

    assert!(!gated_heart(&f, &service, "alice", true).await.expect("the task"));
    over(&f).await;

    assert!(f.taken().is_empty());
    assert!(!hold_folder(&f).exists());
    assert_eq!(
        audio_files(&f),
        Vec::<String>::new(),
        "no file of Octo's is left anywhere"
    );
    let mut deleted = f.lidarr.deleted();
    deleted.sort_unstable();
    assert_eq!(deleted, [100, 101], "the records went when the files were moved");
    assert_eq!(
        asked_as_heart(&f),
        [("03 - Teardrop".to_string(), vec!["alice".to_string()])]
    );
    let deletes: Vec<String> = f
        .changes()
        .into_iter()
        .filter(|change| {
            change.starts_with("DELETE /api/v1/album") || change.starts_with("DELETE /api/v1/artist")
        })
        .collect();
    assert_eq!(
        deletes,
        [
            "DELETE /api/v1/album/7?deleteFiles=false&addImportListExclusion=false",
            "DELETE /api/v1/artist/5?deleteFiles=false&addImportListExclusion=false",
        ]
    );
}

/// Lidarr matched a take of the song to the heard recording, so it is judged first: its sound
/// refuses it, and it goes back to the hold folder, a track of the album in its own right. The
/// next candidate passes, and the take then goes on to the pipeline as one of the album's tracks,
/// quietly, never as the hearted song.
#[tokio::test]
async fn a_refused_candidate_goes_back_and_lands_as_a_track_of_the_album_once_the_song_passes() {
    let f = Fixture::new().await;
    f.lidarr
        .catalog_track(ALBUM_ID, (4, "Teardrop (Take 1)", 4), "rec-3");
    f.lidarr.plan_grab(
        7,
        Grab::of(
            "dl-1",
            &[(4, "Teardrop (Take 1)", "FLAC"), (3, "Teardrop", "FLAC")],
        )
        .finished(),
    );
    f.refused_for_hearts.lock().insert("Teardrop (Take 1)".into());
    let service = f.service(None, 30);

    assert!(gated_heart(&f, &service, "alice", true).await.expect("the task"));
    over(&f).await;

    assert_eq!(
        asked_as_heart(&f),
        [
            ("04 - Teardrop (Take 1)".to_string(), vec!["alice".to_string()]),
            ("03 - Teardrop".to_string(), vec!["alice".to_string()]),
        ]
    );
    assert_eq!(f.taken(), ["Teardrop", "Teardrop (Take 1)"]);
    assert!(f.quiet("Teardrop (Take 1)"));
    let take = f
        .taken
        .lock()
        .iter()
        .find(|t| t.1 == "Teardrop (Take 1)")
        .map(|t| t.0.clone())
        .expect("taken");
    assert_ne!(take, f.id("Teardrop"), "never as the hearted song");
    assert!(!hold_folder(&f).exists());
}

/// A heart times out while Octo's download moves, a second person's heart joins with a gate of
/// their own, and Octo restarts: the late import is judged by every person's gate the pending
/// album saved, never by the shipped checks.
#[tokio::test]
async fn a_late_import_is_gated_from_the_pending_albums_per_person_gates() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    let service = f.service(None, 1);
    let alice = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;
    let bob = gated_heart(&f, &service, "bob", false);
    assert!(!alice.await.expect("the task"));
    assert!(!bob.await.expect("the task"));
    let saved: Vec<String> = f
        .pending
        .get(ALBUM_ID)
        .expect("listed")
        .gates
        .iter()
        .map(|gate| format!("{}:{}", gate.song, gate.gate.user))
        .collect();
    let song = format!("soulseek:{}", f.id("Teardrop"));
    assert_eq!(saved, [format!("{song}:alice"), format!("{song}:bob")]);
    stopped(&f, &service).await;

    f.lidarr.complete("dl-1");
    f.lidarr.refresh();
    let restarted = f.service(None, 1);
    assert_eq!(
        restarted.lidarr_imported(imported(&[TEARDROP])).await,
        LidarrImportOutcome::Late
    );

    until(|| f.taken.lock().len() == 2).await;
    assert_eq!(
        asked_as_heart(&f),
        [(
            "03 - Teardrop".to_string(),
            vec!["alice".to_string(), "bob".to_string()]
        )]
    );
    over(&f).await;
}

/// With Lidarr writing its own tags into what it imports, a file's tags are Lidarr's matching,
/// never a label: the hearted song's file is judged with no labels at all.
#[tokio::test]
async fn with_lidarr_writing_tags_a_hearted_songs_file_has_no_labels() {
    let f = Fixture::new().await;
    f.lidarr.set_write_audio_tags("newFiles");
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]).finished());
    let service = f.service(None, 30);

    assert!(gated_heart(&f, &service, "alice", true).await.expect("the task"));

    let asked = f.asked.lock().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].labels, Some(LabelSource::None));
    let reads = f
        .lidarr
        .requests()
        .iter()
        .filter(|request| request.path.starts_with("/api/v1/config/metadataprovider"))
        .count();
    assert_eq!(reads, 1, "read once for the follow");
}

/// An import of a song Lidarr fetched carries its own gate to the pipeline's check, which applies
/// the import rule by it; the album's other tracks keep the shipped checks. Nothing is held: an
/// import is no heart.
#[tokio::test]
async fn an_imports_file_through_lidarr_carries_its_gate_to_the_check() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]).finished(),
    );
    let service = f.service(None, 30);
    let gate = HeartGate {
        origin: AcquisitionOrigin::Import,
        ..teardrop_gate("alice")
    };

    assert!(
        within(service.try_acquire_track(
            "soulseek",
            "teardrop-heart",
            true,
            Some("alice"),
            AcquisitionOrigin::Import,
            &[gate],
        ))
        .await
    );

    let mut asked: Vec<(String, Option<AcquisitionOrigin>, Vec<String>)> = f
        .asked
        .lock()
        .iter()
        .map(|asked| (asked.title.clone(), asked.origin, asked.users.clone()))
        .collect();
    asked.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        asked,
        [
            ("Angel".to_string(), None, Vec::new()),
            (
                "Teardrop".to_string(),
                Some(AcquisitionOrigin::Import),
                vec!["alice".to_string()]
            ),
        ]
    );
    assert!(!hold_folder(&f).exists(), "nothing was held");
}

/// Lidarr's file of the hearted song waits in the one hold path for AcoustID: the heart's step
/// ends with that file, which the heart holds with, as any source's held file. Read once.
#[tokio::test]
async fn a_hearted_songs_file_that_waits_for_acoust_id_holds_the_heart_with_it() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]).finished());
    f.holding.lock().insert("Teardrop".into());
    let service = f.service(None, 30);

    assert!(!gated_heart(&f, &service, "alice", false).await.expect("the task"));

    let held = service
        .held_file("soulseek", "teardrop-heart")
        .expect("the heart holds with its file");
    assert_eq!(held.files.len(), 1);
    assert!(Path::new(&held.files[0]).is_file());
    assert_eq!(held.users, ["alice"]);
    assert!(
        service.held_file("soulseek", "teardrop-heart").is_none(),
        "read once"
    );
}

/// The heart kept the heard audio while Octo's download still moved (Lidarr last, its timeout
/// passed), and the copy waits for the follow. The song's late import passes Alice's gate: the kept
/// copy is dropped for it, never placed, and Alice ends with the proven file alone. The judging
/// takes longer than the follow takes to see every download accounted for, and the follow still
/// lets go of nothing before it is done.
#[tokio::test]
async fn a_kept_copy_gives_way_to_the_songs_proven_lidarr_import() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    f.slow.lock().insert("Teardrop".into());
    let service = f.service(None, 1);
    assert!(!gated_heart(&f, &service, "alice", true).await.expect("the task"));
    watching(&f, "dl-1").await;
    let held = hold_kept_copy(&f);

    f.lidarr.complete("dl-1");
    f.lidarr.refresh();

    until(|| !f.dropped.lock().is_empty() || !f.placed.lock().is_empty()).await;
    over(&f).await;
    assert_eq!(f.taken(), ["Teardrop"]);
    assert_eq!(dropped(&f), [(held.held_path.clone(), vec!["alice".to_string()])]);
    assert!(f.placed.lock().is_empty(), "the kept copy is never placed");
    assert!(!Path::new(&held.held_path).exists());
    assert!(f.pending.held().is_empty());
}

/// The library's files of a song, by their path under the octo root.
fn files_of(f: &Fixture, title: &str) -> Vec<String> {
    audio_files(f)
        .into_iter()
        .filter(|path| path.contains(title))
        .collect()
}

/// The kept copies the pipeline dropped, by where each was held, and for whom.
fn dropped(f: &Fixture) -> Vec<(String, Vec<String>)> {
    f.dropped
        .lock()
        .iter()
        .map(|(copy, users)| (copy.held_path.clone(), users.clone()))
        .collect()
}

/// Alice's follow ends (her download made no progress) while Octo's download cannot be removed
/// from Lidarr's queue yet: Lidarr may still import it, so her kept copy stays held and is never
/// placed. Lidarr does import it, and the late import is judged as during the follow: it passes
/// her gate, her copy gives way to it, and the library ends with one Teardrop, Lidarr's proven one.
#[tokio::test]
async fn a_late_import_after_the_follow_ended_is_judged_before_the_kept_copy_is_placed() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 1);
    assert!(!gated_heart(&f, &service, "alice", false).await.expect("the task"));
    watching(&f, "dl-1").await;
    let held = hold_kept_copy(&f);
    f.lidarr.fail_next("DELETE", "queue", 100_000);

    assert!(f.pending.request_end(ALBUM_ID, FollowEnd::DeadDownload));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        f.placed.lock().is_empty(),
        "never placed while Octo's download may still be imported"
    );
    assert!(
        Path::new(&held.held_path).is_file(),
        "it plays from the hold path"
    );

    f.lidarr.complete("dl-1");
    f.lidarr.refresh();

    until(|| !f.dropped.lock().is_empty()).await;
    over(&f).await;
    assert_eq!(f.taken(), ["Teardrop"]);
    assert!(f.placed.lock().is_empty(), "the kept copy is never placed");
    assert_eq!(dropped(&f), [(held.held_path.clone(), vec!["alice".to_string()])]);
    assert_eq!(
        files_of(&f, "Teardrop"),
        ["Massive Attack - Teardrop.flac"],
        "one Teardrop, Lidarr's proven one"
    );
}

/// Alice and Bob each heart Teardrop with their own gate, on one follow of Octo's download of
/// Mezzanine, their hearts holding with nothing landed yet.
async fn alice_and_bob_wait_on_teardrop(f: &Fixture) -> LidarrHeartAcquisitionService {
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 1);
    let alice = gated_heart(f, &service, "alice", false);
    watching(f, "dl-1").await;
    let bob = gated_heart(f, &service, "bob", false);
    assert!(!alice.await.expect("the task"));
    assert!(!bob.await.expect("the task"));
    until(|| {
        f.pending
            .get(ALBUM_ID)
            .is_some_and(|entry| entry.holders.len() == 2)
    })
    .await;
    service
}

/// A kept copy of Teardrop for `users`, held for the follow of Mezzanine at `name`.
fn hold_kept_copy_for(f: &Fixture, name: &str, users: &[&str]) -> HeldPlacement {
    let folder = f.root.path().join(".octo-incoming/held/lidarr-follow-teardrop");
    std::fs::create_dir_all(&folder).expect("made");
    let held_path = folder.join(name);
    std::fs::write(&held_path, format!("the version {} heard", users.join(" and "))).expect("written");
    let held = HeldPlacement {
        song: format!("soulseek:{}", f.id("Teardrop")),
        held_path: held_path.to_string_lossy().into_owned(),
        target: f
            .root
            .path()
            .join(format!("Massive Attack/Mezzanine/{name}"))
            .to_string_lossy()
            .into_owned(),
        kept: true,
        follows: vec![ALBUM_ID.to_string()],
        users: users.iter().map(|user| user.to_string()).collect(),
        ..Default::default()
    };
    f.pending.hold_placement(held.clone());
    held
}

/// One kept copy of Teardrop for Alice and Bob, held for the follow in the shared library. Lidarr's
/// Teardrop passes Bob's gate alone (Alice's refuses it): that proof is saved on the copy before
/// anything is dropped, so when dropping it fails at once (its record could not be written), the
/// follow's end drops it instead of placing it. The library ends with one Teardrop, Lidarr's
/// proven one, never the kept copy beside it.
#[tokio::test]
async fn a_shared_copy_whose_drop_failed_gives_way_at_the_follows_end_never_placed() {
    let f = Fixture::new().await;
    alice_and_bob_wait_on_teardrop(&f).await;
    let held = hold_kept_copy_for(&f, "03 - Teardrop.m4a", &["alice", "bob"]);
    f.refused_users.lock().insert("alice".into());
    *f.drops_failing.lock() = Some(());

    f.lidarr.complete("dl-1");
    f.lidarr.refresh();

    until(|| !f.dropped.lock().is_empty() || !f.placed.lock().is_empty()).await;
    over(&f).await;
    assert_eq!(f.taken(), ["Teardrop"]);
    assert!(f.placed.lock().is_empty(), "the kept copy is never placed");
    assert_eq!(
        dropped(&f),
        [(held.held_path.clone(), vec!["bob".to_string()])],
        "it gave way at the follow's end, for bob's proof"
    );
    assert_eq!(
        files_of(&f, "Teardrop"),
        ["Massive Attack - Teardrop.flac"],
        "one Teardrop, Lidarr's proven one"
    );
}

/// A folder import of the user's that Lidarr gave a guessed id of Octo's names no client: it is
/// not Octo's, so the webhook's word about it wakes nothing and answers NotOurs, while an import of
/// Octo's own download wakes its follow.
#[tokio::test]
async fn a_folder_imports_webhook_with_a_guessed_id_of_octos_is_not_ours() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 30);
    let _heart = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;

    let mut folder = imported(&[ANGEL]);
    folder.download_client = None;
    assert_eq!(
        service.lidarr_imported(folder).await,
        LidarrImportOutcome::NotOurs
    );
    let mut users_own = imported(&[ANGEL]);
    users_own.download_id = Some("users-own".into());
    assert_eq!(
        service.lidarr_imported(users_own).await,
        LidarrImportOutcome::NotOurs
    );
    // Octo's own, upgrade or not.
    let mut own = imported(&[TEARDROP]);
    own.is_upgrade = true;
    assert_eq!(service.lidarr_imported(own).await, LidarrImportOutcome::Woke);
}

/// Two people who heard different versions of Teardrop wait on one Lidarr import: it is judged by
/// both their gates at once, and each is answered by their own: Alice's gate passed it, so it is
/// hers; Bob's refused it, so his heart is not answered with her file and goes on once the follow
/// ends.
#[tokio::test]
async fn two_people_on_one_import_each_get_only_what_their_own_gate_passed() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    f.refused_users.lock().insert("bob".into());
    let service = f.service(None, 30);
    let alice = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;
    let bob = gated_heart(&f, &service, "bob", false);
    until(|| {
        service
            .askers_of(ALBUM_ID)
            .is_some_and(|askers| askers.len() == 2)
    })
    .await;

    f.lidarr.complete("dl-1");
    f.lidarr.refresh();

    assert!(alice.await.expect("the task"), "hers by her own gate");
    assert!(!bob.await.expect("the task"), "never his by hers");
    assert_eq!(
        asked_as_heart(&f),
        [(
            "03 - Teardrop".to_string(),
            vec!["alice".to_string(), "bob".to_string()]
        )]
    );
    over(&f).await;
}

/// After a restart, a hold folder no pending entry names is left from a pick that is over: it goes
/// with what it holds, once the hold folder's marker carries a token the store's own held tracks
/// carry. One a listed entry names stays, and so does the marker.
#[tokio::test]
async fn a_restart_removes_a_hold_folder_no_entry_names() {
    let f = Fixture::new().await;
    let held = f.root.path().join(".octo-incoming/lidarr-held");
    let token = "00112233445566778899aabbccddeeff";
    let kept = held.join("rg-listed/0123456789abcdef0123456789abcdef-01 - Kept.flac");
    for file in [held.join("rg-gone/01 - Gone.flac"), kept.clone()] {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("made");
        std::fs::write(&file, b"a held track").expect("written");
    }
    std::fs::write(
        held.join(".octo-folder"),
        format!("Octo keeps held files in this folder.\ntoken: {token}\n"),
    )
    .expect("marked");
    let track: HeldTrack = serde_json::from_value(serde_json::json!({
        "TrackFileId": 1,
        "Title": "Kept",
        "Path": kept.to_string_lossy(),
        "Token": token,
    }))
    .expect("a held track");
    f.pending.remember(PendingAlbum {
        foreign_album_id: "rg-listed".into(),
        search_command: 3,
        held_tracks: vec![track],
        ..Default::default()
    });

    f.service(None, 30).put_back_after_restart().await;

    assert!(!held.join("rg-gone").exists());
    assert!(kept.is_file());
    assert!(held.join(".octo-folder").is_file(), "the marker stays");
}

// ---- Put back ------------------------------------------------------------------------------------

/// Octo's grab fails and Lidarr queues its own new search of the album: nothing is put back while
/// that search waits. Once it ran, its grab (in Octo's window, so Octo's) is removed from the queue
/// first, and only then is the album Octo's add created deleted.
#[tokio::test]
async fn a_re_search_queued_during_the_put_back_finishes_before_the_delete() {
    let f = Fixture::new().await;
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 30);
    let heart = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;

    f.lidarr.set_command_mode(CommandMode::Held);
    f.lidarr.fail("dl-1");
    until(|| f.pending.get(ALBUM_ID).is_some_and(|entry| entry.ended.is_some())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let album_deleted = |f: &Fixture| f.changes().iter().any(|c| c.starts_with("DELETE /api/v1/album/"));
    assert!(
        !album_deleted(&f),
        "never while Lidarr's search of the album waits"
    );
    assert!(f.pending.get(ALBUM_ID).is_some());

    f.lidarr
        .plan_grab(7, Grab::of("dl-2", &[(3, "Teardrop", "FLAC")]));
    f.lidarr.set_command_mode(CommandMode::Instant);
    f.lidarr.run_commands();
    f.lidarr.refresh();

    assert!(!heart.await.expect("the task"));
    over(&f).await;
    let changes = f.changes();
    let queue_delete = changes
        .iter()
        .rposition(|c| c.starts_with("DELETE /api/v1/queue/"))
        .expect("the re-search's grab is removed");
    let album_delete = changes
        .iter()
        .position(|c| c.starts_with("DELETE /api/v1/album/7?deleteFiles=false"))
        .expect("the album Octo's add created is deleted");
    assert!(queue_delete < album_delete, "{changes:#?}");
    assert_eq!(
        f.lidarr.searches(),
        2,
        "Octo's search and Lidarr's own, nothing more"
    );
}

/// The put-back after a search, step by step: Octo's own files are deleted, the album's release
/// choice is given back and its rescan waited out, and an import of Octo's that lands meanwhile is
/// found and deleted too, by Octo, from disk, before the album Octo's add created is deleted with
/// its files left alone. A library file the restore's rescan adopted (no import row) is never
/// deleted.
#[tokio::test]
async fn an_import_landing_between_the_deletes_and_the_album_read_is_removed() {
    let f = Fixture::new().await;
    f.lidarr.set_recycle_bin(true);
    f.lidarr.catalog_album(protection());
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 1);
    assert!(!f.heart_teardrop(&service).await);
    watching(&f, "dl-1").await;
    stopped(&f, &service).await;
    let client = f.client();
    let pinned = client
        .album(7)
        .await
        .expect("read")
        .expect("Lidarr has it")
        .release_choice();
    f.pending.update(ALBUM_ID, |entry| {
        entry.pin = Some(pinned.clone());
        entry.release_choice = Some(LidarrReleaseChoice {
            any_release_ok: true,
            ..pinned.clone()
        });
    });
    // A library file lying in another album's folder of the artist, which the restore's rescan
    // adopts with no import row.
    let adopted = f.lidarr.place_file(
        "/data/music/Massive Attack/Protection/01 - Karmacoma.flac",
        b"the user's own Karmacoma",
    );
    // Octo's download finishes while Octo is down; its import runs only as Lidarr's commands move,
    // which the restore's rescan wait does.
    f.lidarr.set_command_mode(CommandMode::PerPoll);
    f.lidarr.complete("dl-1");
    f.lidarr.refresh();
    let entry = f.pending.get(ALBUM_ID).expect("listed");

    put_back_searched(
        &client,
        Some(&f.pending),
        &service.artist_music(),
        &entry,
        Duration::from_millis(20),
    )
    .await
    .expect("put back");

    assert!(
        !f.root.path().join(TEARDROP_FILE).exists(),
        "the import of Octo's that landed meanwhile is gone"
    );
    assert!(
        !f.root
            .path()
            .join(".fake-lidarr/recycle/03 - Teardrop.flac")
            .exists(),
        "Octo deleted it itself, so Lidarr's recycle bin never kept it"
    );
    assert!(adopted.is_file(), "the adopted library file survives");
    assert_eq!(
        f.lidarr.deleted().len(),
        1,
        "only the record of Octo's own import"
    );
    assert!(
        f.changes()
            .iter()
            .any(|c| c == "DELETE /api/v1/album/7?deleteFiles=false&addImportListExclusion=false")
    );
    assert!(f.pending.get(ALBUM_ID).is_none(), "forgotten last");
}

/// A late import the pipeline refuses is gone from disk, with Lidarr's recycle bin on and off:
/// Octo deletes the file itself before Lidarr's record, so the bin never keeps it.
#[tokio::test]
async fn a_refused_late_import_is_gone_from_disk_with_and_without_a_recycle_bin() {
    for bin in [false, true] {
        let f = Fixture::new().await;
        f.lidarr.set_recycle_bin(bin);
        let _service = heart_gave_up_on(&f, "dl-1", &[(3, "Teardrop", "FLAC")]).await;
        f.refused.lock().insert("Teardrop".into());
        f.lidarr.complete("dl-1");
        f.lidarr.refresh();

        over(&f).await;
        assert!(f.taken().is_empty(), "bin {bin}");
        assert!(!f.root.path().join(TEARDROP_FILE).exists(), "bin {bin}");
        assert_eq!(audio_files(&f), Vec::<String>::new(), "bin {bin}");
        let recycled = std::fs::read_dir(f.root.path().join(".fake-lidarr/recycle"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(recycled, 0, "bin {bin}: nothing in Lidarr's recycle bin");
    }
}

/// The user's folder import onto another album of the artist, which Lidarr gave a guessed id of
/// Octo's, makes Octo step aside: the user's file and its record are untouched, the album Octo's
/// add created is deleted with its files left alone, and the artist, which now holds the user's
/// file, stays.
#[tokio::test]
async fn a_folder_import_of_the_users_survives_a_refused_pick_and_the_album_delete_leaves_files_alone() {
    let f = Fixture::new().await;
    f.lidarr.catalog_album(protection());
    f.lidarr
        .plan_grab(7, Grab::of("dl-1", &[(3, "Teardrop", "FLAC")]));
    let service = f.service(None, 30);
    let heart = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;

    f.lidarr.user_folder_import(
        &[GrabFile {
            album_id: 9,
            track_id: 40,
            title: "Karmacoma".into(),
            quality: "FLAC".into(),
            rejection: None,
        }],
        Some("dl-1"),
    );

    assert!(!heart.await.expect("the task"));
    over(&f).await;
    assert!(f.lidarr.deleted().is_empty(), "nothing of the user's is deleted");
    assert_eq!(audio_files(&f).len(), 1);
    assert!(audio_files(&f)[0].ends_with("Karmacoma.flac"));
    let changes = f.changes();
    assert!(
        changes
            .iter()
            .any(|c| c == "DELETE /api/v1/album/7?deleteFiles=false&addImportListExclusion=false"),
        "{changes:#?}"
    );
    assert!(!changes.iter().any(|c| c.starts_with("DELETE /api/v1/artist/")));
    assert!(!changes.iter().any(|c| c.starts_with("DELETE /api/v1/album/9")));
}

// ---- A hold folder that is not mounted yet -------------------------------------------------------

/// Hides the octo root's incoming folder as a share not mounted yet does: the folder moves away and
/// an empty one stands in its place. Answers where it went.
fn unmount_incoming(f: &Fixture) -> PathBuf {
    let incoming = f.root.path().join(".octo-incoming");
    let away = f.root.path().join("incoming-not-mounted");
    std::fs::rename(&incoming, &away).expect("moved away");
    std::fs::create_dir(&incoming).expect("the bare mount point");
    away
}

/// Mounts it again: whatever was written onto the bare mount point goes, and the folder is back.
fn mount_incoming(f: &Fixture, away: &Path) {
    let incoming = f.root.path().join(".octo-incoming");
    std::fs::remove_dir_all(&incoming).expect("the bare mount point goes");
    std::fs::rename(away, &incoming).expect("mounted");
}

/// T11. Octo starts while the incoming folder is not mounted yet: the album's held Teardrop cannot
/// be told, so the restart's sweep and settle change nothing and judge nothing. Once the folder is
/// back, the album wakes and Teardrop is judged and lands.
#[tokio::test]
async fn a_restart_with_the_hold_folder_not_mounted_drops_no_held_track() {
    let f = Fixture::new().await;
    let song = format!("soulseek:{}", f.id("Teardrop"));
    std::fs::create_dir_all(hold_folder(&f)).expect("made");
    let held = hold_folder(&f).join("0123456789abcdef0123456789abcdef-03 - Teardrop.flac");
    std::fs::write(&held, b"Lidarr's Teardrop").expect("written");
    let entry = PendingAlbum {
        foreign_album_id: ALBUM_ID.into(),
        lidarr_album_id: 7,
        artist: "Massive Attack".into(),
        title: "Mezzanine".into(),
        search_command: 3,
        songs: vec![song.clone()],
        gates: vec![SongGate {
            song: song.clone(),
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            gate: teardrop_gate("alice"),
            imitation_tries: Vec::new(),
        }],
        held_tracks: vec![HeldTrack {
            track_file_id: 101,
            track_id: 3,
            album_id: 7,
            title: "Teardrop".into(),
            path: held.to_string_lossy().into_owned(),
            ..Default::default()
        }],
        ..Default::default()
    };
    f.pending.remember(entry.clone());
    let away = unmount_incoming(&f);

    let service = f.service(None, 30);
    let inner = service.inner.clone();
    inner.sweep_hold_folders().await;
    let job = Arc::new(AlbumJob::resumed(
        crate::services::lidarr::LidarrAlbumCandidate {
            id: 7,
            foreign_album_id: ALBUM_ID.into(),
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            year: None,
            resource: Default::default(),
        },
        Album {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            ..Default::default()
        },
        &entry,
        f.pending.clone(),
    ));
    inner.clone().settle(job, ALBUM_ID.to_string(), false).await;

    assert_eq!(
        f.pending.get(ALBUM_ID).expect("listed").held_tracks.len(),
        1,
        "the track that cannot be told stays listed"
    );
    assert!(
        f.asked.lock().is_empty(),
        "nothing is judged while it cannot be told"
    );

    mount_incoming(&f, &away);

    until(|| f.taken() == ["Teardrop"]).await;
}

/// T11b. A restart keeps every Lidarr hold folder while no marker the store's own records carry
/// shows it is the folder their tracks were filed in.
#[tokio::test]
async fn a_restart_keeps_every_hold_folder_it_cannot_prove() {
    let f = Fixture::new().await;
    let held = f.root.path().join(".octo-incoming/lidarr-held");
    std::fs::create_dir_all(held.join("rg-gone")).expect("made");
    std::fs::write(held.join("rg-gone/01 - Gone.flac"), b"a held track").expect("written");

    f.service(None, 30).put_back_after_restart().await;

    assert!(held.join("rg-gone/01 - Gone.flac").is_file());
}

/// T12. A copy whose placing failed while its folder is not mounted is held again, not let go;
/// once the folder is back it is placed.
#[tokio::test]
async fn a_held_copy_that_cannot_be_told_is_held_again_and_placed_once_its_folder_is_back() {
    let f = Fixture::new().await;
    hold_kept_copy(&f);
    let service = f.service(None, 30);
    let free = f.pending.release_unfollowed();
    assert_eq!(free.len(), 1, "no follow holds it");
    let away = unmount_incoming(&f);

    service.inner.place_held(free[0].clone(), FollowEnd::Done).await;

    assert_eq!(f.pending.held().len(), 1, "held again");
    assert!(f.placed.lock().is_empty());

    mount_incoming(&f, &away);

    until(|| f.placed.lock().len() == 1).await;
}

/// T21. The follow ends while Angel, held before the folder went, cannot be told: Teardrop (filed
/// onto the bare mount point and refused) is deleted, Angel stays listed, and nothing is put back.
/// Once the folder is back the follow ends again: Angel is deleted and the pick is put back once.
#[tokio::test]
async fn a_follow_ending_while_a_held_track_cannot_be_told_keeps_its_entry_until_the_folder_is_back() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    f.refused_for_hearts.lock().insert("Teardrop".into());
    let service = f.service(None, 30);
    let _heart = gated_heart(&f, &service, "alice", true);
    watching(&f, "dl-1").await;
    f.lidarr.set_rows_one_per_step(true);
    f.lidarr.set_command_mode(CommandMode::Held);
    f.lidarr.complete("dl-1");
    f.lidarr.refresh();
    f.lidarr.step();
    f.lidarr.step();
    f.lidarr.step();
    until(|| held_names(&f) == ["01 - Angel.flac"]).await;

    let away = unmount_incoming(&f);
    f.lidarr.run_commands();
    until(|| !f.pending.is_running(ALBUM_ID)).await;

    let entry = f
        .pending
        .get(ALBUM_ID)
        .expect("the entry is kept while Angel cannot be told");
    assert_eq!(
        entry
            .held_tracks
            .iter()
            .map(|track| track.title.as_str())
            .collect::<Vec<_>>(),
        ["Angel"]
    );
    let put_back = "DELETE /api/v1/album/7?deleteFiles=false&addImportListExclusion=false";
    assert!(!f.changes().iter().any(|c| c == put_back), "nothing is put back");

    mount_incoming(&f, &away);

    over(&f).await;
    assert_eq!(
        f.changes().iter().filter(|c| *c == put_back).count(),
        1,
        "the end steps run once"
    );
    assert!(!hold_folder(&f).exists());
    assert_eq!(audio_files(&f), Vec::<String>::new());
}

/// Octo stops while Angel waits in the hold folder; Teardrop's import comes in meanwhile. After the
/// restart the follow resumes with what its entry saved: Teardrop is held too and judged, refused,
/// and both held files are deleted as the pick is put back.
#[tokio::test]
async fn a_restart_mid_pick_resumes_its_held_tracks_and_puts_back() {
    let f = Fixture::new().await;
    f.lidarr.plan_grab(
        7,
        Grab::of("dl-1", &[(1, "Angel", "FLAC"), (3, "Teardrop", "FLAC")]),
    );
    f.refused_for_hearts.lock().insert("Teardrop".into());
    let service = f.service(None, 30);
    let _heart = gated_heart(&f, &service, "alice", false);
    watching(&f, "dl-1").await;
    f.lidarr.set_rows_one_per_step(true);
    f.lidarr.set_command_mode(CommandMode::Held);
    f.lidarr.complete("dl-1");
    f.lidarr.refresh();
    f.lidarr.step();
    f.lidarr.step();
    f.lidarr.step();
    until(|| held_names(&f) == ["01 - Angel.flac"]).await;
    service.stop_following();
    until(|| !f.pending.is_running(ALBUM_ID)).await;

    f.lidarr.set_command_mode(CommandMode::Instant);
    f.lidarr.run_commands();
    let restarted = f.service(None, 30);
    restarted.put_back_after_restart().await;

    over(&f).await;
    assert!(f.taken().is_empty());
    assert!(!hold_folder(&f).exists());
    assert_eq!(audio_files(&f), Vec::<String>::new());
    assert_eq!(
        asked_as_heart(&f),
        [("03 - Teardrop".to_string(), vec!["alice".to_string()])]
    );
    assert!(
        f.changes()
            .iter()
            .any(|c| c == "DELETE /api/v1/album/7?deleteFiles=false&addImportListExclusion=false")
    );
}

#[tokio::test]
async fn while_saves_are_off_a_settle_judges_hands_on_and_deletes_nothing() {
    use crate::services::outside_music::set_outside_music;
    use octo_core::settings::OutsideMusic;

    let f = Fixture::new().await;
    let song = format!("soulseek:{}", f.id("Teardrop"));
    std::fs::create_dir_all(hold_folder(&f)).expect("made");
    let held = hold_folder(&f).join("0123456789abcdef0123456789abcdef-03 - Teardrop.flac");
    std::fs::write(&held, b"Lidarr's Teardrop").expect("written");
    let entry = PendingAlbum {
        foreign_album_id: ALBUM_ID.into(),
        lidarr_album_id: 7,
        artist: "Massive Attack".into(),
        title: "Mezzanine".into(),
        search_command: 3,
        songs: vec![song.clone()],
        gates: vec![SongGate {
            song: song.clone(),
            title: "Teardrop".into(),
            artist: "Massive Attack".into(),
            gate: teardrop_gate("alice"),
            imitation_tries: Vec::new(),
        }],
        held_tracks: vec![HeldTrack {
            track_file_id: 101,
            track_id: 3,
            album_id: 7,
            title: "Teardrop".into(),
            path: held.to_string_lossy().into_owned(),
            ..Default::default()
        }],
        ..Default::default()
    };
    f.pending.remember(entry.clone());
    let service = f.service(None, 30);
    set_outside_music(&f.settings(), OutsideMusic::StreamOnly);
    let inner = service.inner.clone();
    let job = Arc::new(AlbumJob::resumed(
        crate::services::lidarr::LidarrAlbumCandidate {
            id: 7,
            foreign_album_id: ALBUM_ID.into(),
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            year: None,
            resource: Default::default(),
        },
        Album {
            title: "Mezzanine".into(),
            artist: "Massive Attack".into(),
            ..Default::default()
        },
        &entry,
        f.pending.clone(),
    ));

    inner
        .clone()
        .settle(job.clone(), ALBUM_ID.to_string(), true)
        .await;
    assert!(held.is_file(), "the held track stays on disk");
    assert_eq!(
        f.pending.get(ALBUM_ID).expect("listed").held_tracks.len(),
        1,
        "and on the entry"
    );
    assert!(f.asked.lock().is_empty(), "nothing is judged");

    inner.clone().settle(job, ALBUM_ID.to_string(), false).await;
    assert!(f.taken().is_empty());
    set_outside_music(&f.settings(), OutsideMusic::StreamAndSave);
    until(|| f.taken() == ["Teardrop"]).await;
}

#[tokio::test]
async fn a_copy_left_for_later_while_saves_were_off_is_placed_once_they_return() {
    use crate::services::outside_music::{counted, set_outside_music};
    use octo_core::settings::OutsideMusic;

    let f = Fixture::new().await;
    hold_kept_copy(&f);
    let service = f.service(None, 30);
    let wake = tokio::spawn(service.inner.clone().place_held_when_saves_return());
    set_outside_music(&f.settings(), OutsideMusic::StreamOnly);
    until(|| counted::waited() >= 1).await;
    assert!(f.placed.lock().is_empty());

    set_outside_music(&f.settings(), OutsideMusic::StreamAndSave);
    until(|| f.placed.lock().len() == 1).await;
    service.stop_following();
    wake.await.expect("the wake ends with the service");
}
