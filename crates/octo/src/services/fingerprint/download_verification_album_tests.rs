//! A whole album's files filed among its catalog tracks by their own sound: positions never decide,
//! a label is judged only against the track a file is filed against, and a bonus track the catalog
//! album lacks is another recording than every track.

use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, Refusal};
use octo_core::fingerprint::keyless::KeylessClip;

use super::*;
use crate::services::common::album_gates::{AlbumGate, AlbumGateTrack, TrackFiling};
use crate::services::common::heart_acquisition_coordinator::HeartGates;
use crate::services::fingerprint::heart_test_support::{
    GateRig, GateSetup, KEYLESS_ISRC, WALRUS_ISRC, file_of, flipped, found_help_clip, gate_rig,
    help_clip_print, help_song, keyless_gate, keyless_rig, keyless_rig_with_help, keyless_routing,
    sound_bytes, sound_flac, synth_deezer, varied, walrus_song, words_bytes,
};

fn track(id: &str, title: &str, seconds: i32, isrc: &str) -> AlbumGateTrack {
    AlbumGateTrack {
        catalog_track_id: id.into(),
        title: title.into(),
        artist: "The Beatles".into(),
        duration_seconds: Some(seconds),
        r: HeardRecording {
            ids: vec![format!("rec-{id}")],
            duplicates: vec![format!("rec-{id}")],
            isrcs: vec![isrc.into()],
            title: title.into(),
            artist: "The Beatles".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The catalog album: Help!, The Night Before, Yesterday.
fn help_album() -> AlbumGate {
    AlbumGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::AlbumHeart,
        tracks: vec![
            track("help", "Help!", 139, "GBAYE0601465"),
            track("night", "The Night Before", 154, "GBAYE0601466"),
            track("yesterday", "Yesterday", 125, "GBAYE0601477"),
        ],
    }
}

/// AcoustID's clear answer naming one recording of the Beatles with its own ISRC.
fn clear(id: &str, title: &str, seconds: i32, isrc: &str) -> String {
    format!(
        r#"{{"status":"ok","results":[{{"id":"fp","score":0.97,"recordings":[{{"id":"{id}","title":"{title}","duration":{seconds},"sources":40,"isrcs":["{isrc}"],"artists":[{{"name":"The Beatles"}}]}}]}}]}}"#
    )
}

/// A deluxe edition's import: its files at other positions than the catalog album's, each tagged
/// with its own track's ISRC, and a bonus track the catalog album lacks. Each file is filed as the
/// catalog track its own sound is, none is refused for its position or its label, and the bonus is
/// another recording than every track.
#[tokio::test]
async fn a_deluxe_imports_files_are_filed_by_their_sound_whatever_their_positions() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.answers.answer(
        "yesterday",
        &clear("rec-yesterday", "Yesterday", 125, "GBAYE0601477"),
    );
    rig.answers
        .answer("help", &clear("rec-help", "Help!", 139, "GBAYE0601465"));
    rig.answers.answer(
        "night",
        &clear("rec-night", "The Night Before", 154, "GBAYE0601466"),
    );
    rig.answers.answer(
        "bonus",
        &clear("rec-ticket", "Ticket to Ride", 190, "GBAYE0601468"),
    );
    let import = |position: u32, sound: &str, seconds: u64, isrc: Option<&str>| {
        let path = rig.dir.path().join(format!("{position:02} - track.flac"));
        sound_flac(&path, seconds, &sound_bytes(sound, sound, sound), isrc);
        path
    };
    // The deluxe edition's order: Yesterday first, the bonus second, Help! third, The Night Before
    // last.
    let files = [
        (import(1, "yesterday", 125, Some("GBAYE0601477")), Some(2)),
        (import(2, "bonus", 190, None), None),
        (import(3, "help", 139, Some("GBAYE0601465")), Some(0)),
        (import(4, "night", 154, Some("GBAYE0601466")), Some(1)),
    ];
    let gate = help_album();
    let mut unfilled: Vec<usize> = (0..gate.tracks.len()).collect();

    for (path, filed_as) in files {
        let (filing, verification) = rig
            .service
            .file_album_file(
                &path,
                LabelSource::TheFile,
                &gate,
                &unfilled,
                "soulseek:help-album",
            )
            .await;
        match filed_as {
            Some(track) => {
                assert!(
                    matches!(filing, TrackFiling::Land { track: landed, .. } if landed == track),
                    "{} filed as {track}: {filing:?}",
                    path.display()
                );
                let verification = verification.expect("the verdict it is tagged by");
                assert_eq!(
                    verification.recording_id.as_deref(),
                    Some(gate.tracks[track].r.ids[0].as_str())
                );
                unfilled.retain(|index| *index != track);
            }
            None => assert_eq!(filing, TrackFiling::Refuse(Refusal::AnotherRecording)),
        }
    }
    assert!(unfilled.is_empty(), "every catalog track is filled");
}

/// A file whose sound is one track's, tagged with another track's ISRC: its label names another
/// recording than the track it is filed against, and it is refused.
#[tokio::test]
async fn a_label_naming_another_track_than_the_files_own_sound_refuses_it() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.answers
        .answer("help", &clear("rec-help", "Help!", 139, "GBAYE0601465"));
    let path = rig.dir.path().join("mislabelled.flac");
    sound_flac(
        &path,
        139,
        &sound_bytes("help", "help", "help"),
        Some("GBAYE0601477"),
    );
    let gate = help_album();

    let (filing, _) = rig
        .service
        .file_album_file(
            &path,
            LabelSource::TheFile,
            &gate,
            &[0, 1, 2],
            "soulseek:help-album",
        )
        .await;

    assert_eq!(filing, TrackFiling::Refuse(Refusal::Label));
    assert_eq!(
        rig.answers.asked(),
        ["help"],
        "printed and looked up once for every track"
    );
}

/// A keyless rig whose Deezer knows Help! (track 116) and the walrus (track 117), each with its own
/// synthetic clip, and the album gate of both, each track carrying the id its song is registered
/// under.
async fn keyless_album_rig() -> (GateRig, AlbumGate) {
    let rig = keyless_rig().await;
    synth_deezer(
        &rig,
        116,
        KEYLESS_ISRC,
        "Help!",
        139,
        "help-synth",
        words_bytes(&help_clip_print()),
    )
    .await;
    synth_deezer(
        &rig,
        117,
        WALRUS_ISRC,
        "I Am The Walrus",
        276,
        "walrus-synth",
        words_bytes(&flipped(&walrus_song(), 0.1)),
    )
    .await;
    let help_id = rig
        .rig
        .registry
        .register(keyless_routing("Help!", 139, Some(KEYLESS_ISRC)));
    let walrus_id = rig
        .rig
        .registry
        .register(keyless_routing("I Am The Walrus", 276, Some(WALRUS_ISRC)));
    let gate = AlbumGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::AlbumHeart,
        tracks: vec![
            track(&help_id, "Help!", 139, KEYLESS_ISRC),
            track(&walrus_id, "I Am The Walrus", 276, WALRUS_ISRC),
        ],
    };
    (rig, gate)
}

#[tokio::test]
async fn keyless_heart_an_album_file_asks_each_tracks_clip_by_its_own_id_and_lands_on_the_right_track() {
    let (rig, gate) = keyless_album_rig().await;
    let path = rig.synth_file("I Am The Walrus", file_of(&walrus_song()), 276);

    let (filing, _) = rig
        .service
        .file_album_file(&path, LabelSource::TheFile, &gate, &[0, 1], "soulseek:the-album")
        .await;

    assert!(
        matches!(filing, TrackFiling::Land { track: 1, .. }),
        "the walrus file lands on the walrus track: {filing:?}"
    );
    assert_eq!(
        rig.shim_requests("/clip/").await,
        2,
        "one clip per track, each asked by its own id"
    );
}

#[tokio::test]
async fn keyless_heart_an_owned_copy_is_judged_by_the_clip_the_hook_filled() {
    let rig = keyless_rig_with_help().await;
    let (id, gate) = keyless_gate(&rig, KeylessClip::NotAsked);
    let mut gates = vec![gate];
    rig.service.settle_expectations(&id, &mut gates).await;
    assert!(
        matches!(gates[0].keyless_clip, KeylessClip::Found(_)),
        "the hook filled the clip"
    );
    let path = rig.synth_file("help-file", file_of(&help_song()), 139);

    assert!(rig.service.owned_passes(&path.to_string_lossy(), &gates[0]).await);
}

#[tokio::test]
async fn keyless_heart_an_album_file_prints_the_whole_file_at_most_once_for_three_gates() {
    let rig = keyless_rig_with_help().await;
    let counting = rig.counting_prints();
    let (id, gate) = keyless_gate(&rig, found_help_clip());
    let gates = vec![gate.clone(), gate.clone(), gate];
    let path = rig.synth_file("other-song", varied(77, 1500), 139);
    let candidate = HeartCandidate {
        labels: LabelSource::TheFile,
        identity: None,
        acquisition_key: format!("soulseek:{id}"),
    };

    let checks = rig.service.verify_for_album(&path, &candidate, &gates).await;

    assert_eq!(checks.len(), 3);
    // The file's own print asks 120 s; a whole print asks the file's whole length (0, or more than
    // 120 s).
    let whole = counting
        .lengths()
        .iter()
        .filter(|len| **len == 0 || **len > 120)
        .count();
    assert_eq!(
        whole,
        1,
        "one whole print for three gates: {:?}",
        counting.lengths()
    );
}
