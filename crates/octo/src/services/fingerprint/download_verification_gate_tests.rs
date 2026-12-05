//! The heart gate in Octo, end to end over its own fetches and lookups: a short heard print topped
//! up before proof 2 runs, the shim holding a heart, a file of the version Octo plays checked
//! against its audio, proof 2 refusing what AcoustID or nothing would let through, a label
//! checked through MusicBrainz while AcoustID is busy, the catalog's clip deciding with AcoustID
//! off, and a label question MusicBrainz did not answer asked again until it resumes the hold.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use octo_core::fingerprint::heart_gate::{Acceptance, ExpectedSeconds, Refusal};
use octo_core::fingerprint::keyless::KeylessClip;
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::*;
use crate::services::common::{HeldAcquisition, HeldKind, acquisition_key};
use crate::services::fingerprint::heart_test_support::{
    GateRig, GateSetup, KEYLESS_ISRC, file_of, flac_header, found_help_clip, gate_fixture, gate_rig,
    help_clip_print, help_song, keyless_gate, keyless_rig, keyless_rig_with_help, print_items, sound_bytes,
    sound_flac, synth_deezer_on_demand, varied, words_bytes,
};
use crate::services::prefetch::heard_samples::HeardPrints;
use crate::services::prefetch::heard_samples::tests::items_of;

const VIDEO: &str = "AAAAAAAAAA1";
const BEATLES: &str = "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d";
const HELP_2009: &str = "4416d38e-0f68-4c75-93b9-c1a793fccb49";
const HELP_2015: &str = "01b6e4de-ff48-4ec0-862e-cd623c924d7b";
const HELP_CODE: &str = "GBAYE0601465";

fn help(duration: Option<i32>, isrc: Option<&str>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("Help!".into()),
        duration,
        isrc: isrc.map(str::to_string),
        you_tube_id: Some(VIDEO.into()),
        ..Default::default()
    }
}

/// An AcoustID answer naming each (id, title, artist, length, submissions, ISRC).
fn answer(recordings: &[(&str, &str, &str, i32, i32, &str)]) -> String {
    let recordings: Vec<serde_json::Value> = recordings
        .iter()
        .map(|(id, title, artist, seconds, sources, isrc)| {
            serde_json::json!({
                "id": id, "title": title, "duration": seconds, "sources": sources,
                "artists": [{"id": format!("{artist}-id"), "name": artist}],
                "isrcs": [isrc],
            })
        })
        .collect();
    serde_json::json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": recordings}]})
        .to_string()
}

/// `brandon` heard `video`, whose stored print is `raw` (`whole` when it covers the song).
fn heard_with(rig: &GateRig, video: &str, raw: Vec<u32>, whole: bool, compressed: &str) -> HeardRecord {
    let source = HeardSource::Video {
        id: video.into(),
        size: Some(4_000_000),
        content_type: "audio/mp4".into(),
        itag: None,
    };
    let sample_id = sample_id_of(&source);
    rig.rig.samples.store(
        &sample_id,
        &HeardPrints {
            raw,
            compressed: compressed.into(),
            seconds: 240,
            whole,
            reaches_end: false,
        },
        Some(video),
    );
    HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: None,
        server_made: false,
    }
}

async fn build(rig: &GateRig, id: &str, heard: Option<HeardRecord>) -> GateBuild {
    rig.service
        .build_heart_gate(
            "soulseek",
            id,
            "brandon",
            AcquisitionOrigin::Heart,
            heard,
            &mut ClipPrints::default(),
        )
        .await
}

fn waits(built: &GateBuild) -> Option<(WaitingFor, String)> {
    match built {
        GateBuild::Hold {
            waiting_for, line, ..
        } => Some((*waiting_for, line.clone())),
        GateBuild::Ready(_) => None,
    }
}

fn gate_of(built: GateBuild) -> HeartGate {
    match built {
        GateBuild::Ready(gate) | GateBuild::Hold { gate, .. } => gate,
    }
}

/// A file in the rig's folder whose sound is named, with `isrc` as its own tag.
fn file(
    rig: &GateRig,
    name: &str,
    print: &str,
    master: &str,
    answer: &str,
    isrc: Option<&str>,
) -> std::path::PathBuf {
    let path = rig.dir.path().join(format!("{name}.flac"));
    sound_flac(&path, 200, &sound_bytes(print, master, answer), isrc);
    path
}

fn candidate(id: &str) -> HeartCandidate {
    HeartCandidate {
        labels: LabelSource::TheFile,
        identity: None,
        acquisition_key: acquisition_key("soulseek", id, false),
    }
}

// ---- What was heard: the top-up, the shim, proof 2 ---------------------------------------------

/// A heard sample of 64 KB gives a print of a few seconds: the gate tops it up with one fetch of
/// the heard video, reads the whole print's answer, and proof 2 then runs against that whole print,
/// refusing a file AcoustID reads clear but that does not sound like what played.
#[tokio::test]
async fn a_64_kb_heard_print_is_topped_up_and_proof_2_runs_against_the_whole_print() {
    let rig = gate_rig(GateSetup {
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let short = print_items("heard-mix", 4.0);
    let record = heard_with(&rig, VIDEO, short, false, "short");
    rig.shim_streams(VIDEO, sound_bytes("heard-mix", "heard-master", "heard-whole"))
        .await;
    let clear_2015 = answer(&[(HELP_2015, "Help!", "The Beatles", 139, 40, "GBUM71505900")]);
    rig.answers.answer("heard-whole", &clear_2015);
    let id = rig.rig.registry.register(help(Some(139), None));

    let GateBuild::Ready(gate) = build(&rig, &id, Some(record.clone())).await else {
        panic!("the topped-up print was read");
    };
    assert_eq!(rig.streams_of(VIDEO).await, 1, "one fetch tops it up");
    assert_eq!(
        rig.answers.asked(),
        ["heard-whole"],
        "the whole print was looked up"
    );
    let kept = rig
        .rig
        .samples
        .prints(record.sample_id.as_deref().expect("its sample"))
        .expect("kept");
    assert!(kept.whole);
    assert_eq!(kept.raw, print_items("heard-mix", 240.0));
    assert_eq!(gate.r.as_ref().expect("R").ids, [HELP_2015]);

    rig.answers.answer("file", &clear_2015);
    let heard_mix = file(&rig, "heard", "heard-mix", "heard-master", "file", None);
    let check = rig
        .service
        .verify_for_heart(&heard_mix, &candidate(&id), &gate)
        .await;
    assert!(
        matches!(check.verdict, GateVerdict::Accept { .. }),
        "{:?}",
        check.verdict
    );
    let other_mix = file(&rig, "other", "other-mix", "other-master", "file", None);
    let check = rig
        .service
        .verify_for_heart(&other_mix, &candidate(&id), &gate)
        .await;
    assert_eq!(check.verdict, GateVerdict::Refuse(Refusal::DiffersFromHeard));
}

/// A shim that cannot fetch the heard video now holds the heart for the shim, before anything is
/// looked up.
#[tokio::test]
async fn a_transient_shim_failure_holds_the_heart_for_the_shim() {
    let rig = gate_rig(GateSetup {
        music_brainz: false,
        ..Default::default()
    })
    .await;
    Mock::given(path("/stream"))
        .respond_with(
            ResponseTemplate::new(503).set_body_raw(r#"{"error":"busy","fresh":true}"#, "application/json"),
        )
        .mount(&rig.shim)
        .await;
    let record = heard_with(&rig, VIDEO, print_items("heard", 4.0), false, "short");
    let id = rig.rig.registry.register(help(Some(139), None));
    let built = build(&rig, &id, Some(record)).await;
    assert_eq!(
        waits(&built),
        Some((
            WaitingFor::Shim,
            crate::services::common::heart_acquisition_coordinator::waiting_line(WaitingFor::Shim)
                .to_string()
        ))
    );
    assert!(rig.answers.asked().is_empty(), "nothing was looked up");
}

/// A gate whose R stays as the catalog's, for `brandon`, who heard `record`.
fn heard_gate(r: HeardRecording, record: HeardRecord, reading: HeardReading) -> HeartGate {
    HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(r),
        heard: Some(record),
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading,
    }
}

fn r_of(id: &str, isrc: &str, title: &str, artist: &str) -> HeardRecording {
    HeardRecording {
        ids: vec![id.into()],
        duplicates: vec![id.into()],
        isrcs: vec![isrc.into()],
        title: title.into(),
        artist: artist.into(),
        ..Default::default()
    }
}

fn frozen_print(name: &str) -> Vec<u32> {
    items_of(&gate_fixture(&format!("prints/{name}.json")))
}

/// Taylor's Version for a 2008 heart is refused by proof 2 even when AcoustID wrongly reads it
/// clear for the 2008 recording.
#[tokio::test]
async fn taylors_version_is_refused_by_proof_2_even_when_acoust_id_names_2008() {
    let rig = gate_rig(GateSetup::default()).await;
    let r = r_of(
        "9086b742-358b-4f73-9a14-84cb1a9ce4ce",
        "USCJY0803275",
        "Love Story",
        "Taylor Swift",
    );
    let record = heard_with(&rig, VIDEO, frozen_print("lovestory-2008-240"), true, "heard");
    rig.shim_streams(VIDEO, sound_bytes("-", "lovestory-2008", "-"))
        .await;
    let gate = heard_gate(r, record, HeardReading::RStays { tag: None });
    rig.printer
        .register("taylors-version", frozen_print("lovestory-tv-120"));
    rig.answers.answer(
        "wrongly-2008",
        &answer(&[(
            "9086b742-358b-4f73-9a14-84cb1a9ce4ce",
            "Love Story",
            "Taylor Swift",
            235,
            60,
            "USCJY0803275",
        )]),
    );
    let tv = file(
        &rig,
        "tv",
        "taylors-version",
        "lovestory-tv",
        "wrongly-2008",
        None,
    );
    let check = rig.service.verify_for_heart(&tv, &candidate("x"), &gate).await;
    assert_eq!(check.verdict, GateVerdict::Refuse(Refusal::DiffersFromHeard));
    assert_eq!(rig.answers.asked(), ["wrongly-2008"]);
}

/// The Central Park take for a studio heart is refused by proof 2 with AcoustID off: no lookup is
/// sent, and the take is never kept.
#[tokio::test]
async fn the_central_park_take_is_refused_by_proof_2_with_acoust_id_off() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        ..Default::default()
    })
    .await;
    let r = r_of(
        "df569676-9c08-4bec-8137-daa122c04ca9",
        "USSM16800249",
        "Mrs. Robinson",
        "Simon & Garfunkel",
    );
    let record = heard_with(&rig, VIDEO, frozen_print("mrsrobinson-studio-240"), true, "heard");
    rig.shim_streams(VIDEO, sound_bytes("-", "studio", "-")).await;
    let gate = heard_gate(r, record, HeardReading::Clip(ClipReading::ThisSong));
    rig.printer
        .register("central-park", frozen_print("mrsrobinson-live-120"));
    let live = file(&rig, "live", "central-park", "live", "central-park", None);
    let check = rig.service.verify_for_heart(&live, &candidate("x"), &gate).await;
    assert_eq!(check.verdict, GateVerdict::Refuse(Refusal::DiffersFromHeard));
    assert!(rig.answers.asked().is_empty(), "AcoustID is off");
}

// ---- A label checked by MusicBrainz -----------------------------------------------------------

/// MusicBrainz's code lookup listing one recording of `title` by `artist`.
fn code_of(id: &str, title: &str, artist: &str, artist_id: &str) -> String {
    serde_json::json!({"recordings": [{
        "id": id, "title": title, "length": 139_000, "disambiguation": "", "isrcs": [],
        "artist-credit": [{"name": artist, "artist": {"id": artist_id, "name": artist}}],
    }]})
    .to_string()
}

/// Help! 2009, heard by `brandon`: the heard answer was read, R stays, and the heard master is what
/// the shim sends again.
fn help_heard(rig: &GateRig) -> HeartGate {
    let record = heard_with(rig, VIDEO, print_items("help-2009", 240.0), true, "heard");
    heard_gate(
        r_of(HELP_2009, HELP_CODE, "Help!", "The Beatles"),
        record,
        HeardReading::RStays { tag: None },
    )
}

/// Prints nothing, as an fpcalc that is missing or runs out of time.
struct NoPrints;

#[async_trait::async_trait]
impl crate::services::prefetch::heard_samples::Printer for NoPrints {
    async fn raw(&self, _: &std::path::Path, _: i32, _: i32) -> Option<octo_media::audio::RawFingerprint> {
        None
    }

    async fn compressed(&self, _: &std::path::Path, _: i32, _: i32) -> Option<(String, i32)> {
        None
    }
}

/// A file fpcalc could not print here is never refused for it: AcoustID was never asked, so the
/// file is judged as with AcoustID off. Another master is not kept and is no refusal; the master
/// that played is kept as heard.
#[tokio::test]
async fn a_file_fpcalc_could_not_print_is_judged_without_acoust_id() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    let gate = help_heard(&rig);
    rig.rig.samples.use_printer(Arc::new(NoPrints));
    let other = file(&rig, "other", "help-2009", "another-master", "help", None);
    let check = rig.service.verify_for_heart(&other, &candidate("x"), &gate).await;
    assert_eq!(
        check.verdict,
        GateVerdict::Undecided(octo_core::fingerprint::heart_gate::Undecided::KeepHeardCopy)
    );
    let master = file(&rig, "master", "help-2009", "help-2009-master", "help", None);
    let check = rig
        .service
        .verify_for_heart(&master, &candidate("x"), &gate)
        .await;
    assert!(
        matches!(
            check.verdict,
            GateVerdict::Accept {
                by: Acceptance::HeardMaster,
                ..
            }
        ),
        "{:?}",
        check.verdict
    );
    assert!(rig.answers.asked().is_empty(), "nothing was sent to AcoustID");
}

/// A heart's file whose lookup meets code 21 (a user key needed, none connected) is never refused
/// as unreadable: it is judged as with AcoustID off. Another master is no refusal and keeps the
/// heard copy; the master that played is kept as heard.
#[tokio::test]
async fn a_file_whose_lookup_needs_a_user_key_is_judged_without_acoust_id() {
    let rig = gate_rig(GateSetup {
        user_key_required: true,
        ..Default::default()
    })
    .await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    let gate = help_heard(&rig);
    let other = file(&rig, "other", "help-2009", "another-master", "help", None);
    let check = rig.service.verify_for_heart(&other, &candidate("x"), &gate).await;
    assert_eq!(
        check.verdict,
        GateVerdict::Undecided(octo_core::fingerprint::heart_gate::Undecided::KeepHeardCopy)
    );
    let master = file(&rig, "master", "help-2009", "help-2009-master", "help", None);
    let check = rig
        .service
        .verify_for_heart(&master, &candidate("x"), &gate)
        .await;
    assert!(
        matches!(
            check.verdict,
            GateVerdict::Accept {
                by: Acceptance::HeardMaster,
                ..
            }
        ),
        "{:?}",
        check.verdict
    );
}

/// Octo's own file check reads a file's length and its names for the same take: another master
/// of the take heard, which AcoustID cannot tell from the other mix, is kept as the same take
/// when it is as long as the song; named live, or 30 s off the song's length, the heard copy is
/// kept instead.
#[tokio::test]
async fn another_master_as_long_as_the_song_is_kept_as_the_same_take() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    rig.answers.answer(
        "clustered",
        &answer(&[
            (HELP_2009, "Help!", "The Beatles", 139, 700, HELP_CODE),
            (HELP_2015, "Help!", "The Beatles", 139, 300, "GBUM71505900"),
        ]),
    );
    let lasting = |seconds: u32| HeartGate {
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::Some(seconds),
        ..help_heard(&rig)
    };
    let keep = GateVerdict::Undecided(octo_core::fingerprint::heart_gate::Undecided::KeepHeardCopy);
    // Audio after the header, so the file's container gives its 200 s.
    let lasting_file = |name: &str| {
        let path = rig.dir.path().join(format!("{name}.flac"));
        let mut bytes = flac_header(200);
        bytes.extend_from_slice(&sound_bytes("help-2009", "another-master", "clustered"));
        bytes.extend(std::iter::repeat_n(0u8, 256 * 1024));
        std::fs::write(&path, bytes).expect("the file is written");
        path
    };

    let other = lasting_file("Help!");
    let check = rig
        .service
        .verify_for_heart(&other, &candidate("help"), &lasting(200))
        .await;
    assert_eq!(
        check.verdict,
        GateVerdict::Accept {
            by: Acceptance::SameTake,
            tags: TagClaim::AsHeard,
        }
    );
    let check = rig
        .service
        .verify_for_heart(&other, &candidate("help"), &lasting(170))
        .await;
    assert_eq!(check.verdict, keep);
    let live = lasting_file("Help! (Live)");
    let check = rig
        .service
        .verify_for_heart(&live, &candidate("help"), &lasting(200))
        .await;
    assert_eq!(check.verdict, keep);
}

/// An explicit song hearted without a play, whose gate carries the record Octo made of the song's
/// video: a FLAC that is that video's master is kept as the same recording, checked against the
/// video's own audio fetched through the shim; another master of the song is kept as the same
/// take; a clean edit, by its own advisory tag, is not provably the version Octo plays.
#[tokio::test]
async fn an_explicit_hearts_flac_of_the_version_octo_plays_is_kept() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    rig.answers.answer(
        "clustered",
        &answer(&[
            (HELP_2009, "Help!", "The Beatles", 139, 700, HELP_CODE),
            (HELP_2015, "Help!", "The Beatles", 139, 300, "GBUM71505900"),
        ]),
    );
    let stored = heard_with(&rig, VIDEO, print_items("help-2009", 240.0), true, "made");
    let gate = HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(HeardRecording {
            explicit: Some(1),
            ..r_of(HELP_2009, HELP_CODE, "Help!", "The Beatles")
        }),
        heard: Some(HeardRecord {
            server_made: true,
            ..stored
        }),
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::Some(200),
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::RStays {
            tag: Some(HELP_2009.into()),
        },
    };
    // Audio after the header, so the file's container gives its 200 s.
    let flac = |name: &str, master: &str| {
        let path = rig.dir.path().join(format!("{name}.flac"));
        let mut bytes = flac_header(200);
        bytes.extend_from_slice(&sound_bytes("help-2009", master, "clustered"));
        bytes.extend(std::iter::repeat_n(0u8, 256 * 1024));
        std::fs::write(&path, bytes).expect("the file is written");
        path
    };

    let master = flac("master", "help-2009-master");
    let check = rig
        .service
        .verify_for_heart(&master, &candidate("help"), &gate)
        .await;
    assert!(
        matches!(
            &check.verdict,
            GateVerdict::Accept {
                by: Acceptance::HeardMaster,
                tags: TagClaim::Recording { id, .. },
            } if id == HELP_2009
        ),
        "{:?}",
        check.verdict
    );
    let other = flac("other", "another-master");
    let check = rig
        .service
        .verify_for_heart(&other, &candidate("help"), &gate)
        .await;
    assert!(
        matches!(
            &check.verdict,
            GateVerdict::Accept {
                by: Acceptance::SameTake,
                tags: TagClaim::Recording { id, .. },
            } if id == HELP_2009
        ),
        "{:?}",
        check.verdict
    );
    let clean = flac("clean", "clean-master");
    {
        let mut tagged = octo_media::tags::TagFile::open(&clean).expect("the FLAC opens");
        octo_media::tags::tag_writer_extras::set_advisory(&mut tagged, Some(2));
        tagged.save().expect("the advisory is saved");
    }
    let check = rig
        .service
        .verify_for_heart(&clean, &candidate("help"), &gate)
        .await;
    assert_eq!(
        check.verdict,
        GateVerdict::Undecided(octo_core::fingerprint::heart_gate::Undecided::KeepHeardCopy)
    );
}

/// With AcoustID busy for the file itself, a file that is the very master that played (A2) lands
/// when its own ISRC is one MusicBrainz lists on another release of the same song, and is refused
/// when its ISRC names another song.
#[tokio::test]
async fn with_acoust_id_busy_an_a2_passing_file_from_another_release_lands_and_one_naming_another_song_is_refused()
 {
    let rig = gate_rig(GateSetup::default()).await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    rig.answers.status("busy", 503);
    rig.music_brainz().code(
        "GBXYZ1500001",
        &code_of(
            "6c3e0c2f-5b3a-4b8f-9a55-7f1e2c3d4a01",
            "Help!",
            "The Beatles",
            BEATLES,
        ),
    );
    rig.music_brainz().code(
        "GBXYZ9500002",
        &code_of(
            "7d4f1d3a-6c4b-4c9a-8b66-8a2f3d4e5b02",
            "Wonderwall",
            "Oasis",
            "39ab1aed-75e0-4140-bd47-540276886b60",
        ),
    );
    let gate = help_heard(&rig);

    let reissue = file(
        &rig,
        "reissue",
        "help-2009",
        "help-2009-master",
        "busy",
        Some("GBXYZ1500001"),
    );
    let check = rig
        .service
        .verify_for_heart(&reissue, &candidate("help"), &gate)
        .await;
    assert!(
        matches!(
            check.verdict,
            GateVerdict::Accept {
                by: Acceptance::HeardMaster,
                ..
            }
        ),
        "{:?}",
        check.verdict
    );

    let another = file(
        &rig,
        "another",
        "help-2009",
        "help-2009-master",
        "busy",
        Some("GBXYZ9500002"),
    );
    let check = rig
        .service
        .verify_for_heart(&another, &candidate("help"), &gate)
        .await;
    assert_eq!(check.verdict, GateVerdict::Refuse(Refusal::Label));
    let asked = rig.music_brainz().asked();
    assert!(
        asked.iter().any(|p| p.ends_with("/isrc/GBXYZ1500001")),
        "{asked:?}"
    );
    assert!(
        asked.iter().any(|p| p.ends_with("/isrc/GBXYZ9500002")),
        "{asked:?}"
    );
}

/// A file's label question MusicBrainz does not answer holds the file for MusicBrainz; filed, the
/// hold asks that question again until it answers, and the answer resumes the hold.
#[tokio::test]
async fn a_label_question_musicbrainz_does_not_answer_is_asked_again_and_resumes_its_hold() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.shim_streams(VIDEO, sound_bytes("-", "help-2009-master", "-"))
        .await;
    rig.answers.status("busy", 503);
    rig.music_brainz().code_status("GBXYZ1500001", 503);
    let resumed: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = resumed.clone();
    rig.service
        .on_resume(Arc::new(move |key: &str| seen.lock().push(key.to_string())));
    let id = rig.rig.registry.register(help(Some(139), Some(HELP_CODE)));
    let gate = help_heard(&rig);
    let reissue = file(
        &rig,
        "reissue",
        "help-2009",
        "help-2009-master",
        "busy",
        Some("GBXYZ1500001"),
    );
    let check = rig
        .service
        .verify_for_heart(&reissue, &candidate(&id), &gate)
        .await;
    assert_eq!(check.verdict, GateVerdict::Hold(WaitingFor::MusicBrainz));

    let record = rig.holds.hold(HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: id.clone(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(WaitingFor::MusicBrainz),
        holders: vec![Holder {
            user: "brandon".into(),
            heard: gate.heard.clone(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let gates: &dyn HeartGates = rig.service.as_ref();
    gates.on_filed(&record, "brandon");
    rig.music_brainz().code(
        "GBXYZ1500001",
        &code_of(
            "6c3e0c2f-5b3a-4b8f-9a55-7f1e2c3d4a01",
            "Help!",
            "The Beatles",
            BEATLES,
        ),
    );
    let key = record.key();
    for _ in 0..400 {
        if resumed.lock().contains(&key) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*resumed.lock(), [key], "the answer resumed the hold");
}

// ---- AcoustID off: the catalog's clip -----------------------------------------------------------

/// Deezer's track for `isrc`, `seconds` long, whose clip the CDN serves as a frozen clip print.
async fn on_deezer(rig: &GateRig, isrc: &str, title: &str, seconds: i32, clip: &str) {
    let preview = format!("{}/clip/{clip}.mp3?hdnea=exp=1~hmac=x", rig.shim.uri());
    Mock::given(path(format!("/track/isrc:{isrc}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":116,"title":"{title}","duration":{seconds},"isrc":"{isrc}","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"x"}}}}"#
            ),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
    let clip_print =
        std::fs::read(gate_fixture("../clip").join(format!("{clip}-clip.json"))).expect("the clip print");
    Mock::given(path(format!("/clip/{clip}.mp3")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(clip_print, "audio/mpeg"))
        .mount(&rig.shim)
        .await;
}

/// The heard video's channel, by a fresh `/facts`.
async fn channel(rig: &GateRig, name: &str) {
    Mock::given(path("/facts"))
        .and(query_param("id", VIDEO))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(r#"{{"fresh":true,"channel":"{name}"}}"#),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
}

const WALRUS_CODE: &str = "GBAYE0601638";

/// Walrus 2009's row, whose stream played the 2023 mix: its heard print and its audio again.
async fn walrus_heard(rig: &GateRig) -> (String, HeardRecord) {
    let id = rig.rig.registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("I Am The Walrus (Remastered 2009)".into()),
        duration: Some(276),
        isrc: Some(WALRUS_CODE.into()),
        you_tube_id: Some(VIDEO.into()),
        ..Default::default()
    });
    on_deezer(
        rig,
        WALRUS_CODE,
        "I Am The Walrus (Remastered 2009)",
        276,
        "walrus-2009",
    )
    .await;
    rig.printer
        .register("walrus-2023-heard", frozen_print("walrus-2023-240"));
    rig.shim_streams(VIDEO, sound_bytes("walrus-2023-heard", "walrus-2023-master", "-"))
        .await;
    let record = heard_with(rig, VIDEO, frozen_print("walrus-2023-240"), true, "heard");
    (id, record)
}

/// With AcoustID off, a 2009 Walrus row whose stream played the 2023 mix on "The Beatles - Topic"
/// reads "this song" by the catalog's clip, and the master that played is kept by A2; on another
/// channel the same stream is unclear, and the heart holds for AcoustID being off.
#[tokio::test]
async fn with_acoust_id_off_walrus_2023_on_the_topic_channel_is_this_song_and_its_master_is_kept() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let (id, record) = walrus_heard(&rig).await;
    channel(&rig, "The Beatles - Topic").await;
    let GateBuild::Ready(gate) = build(&rig, &id, Some(record)).await else {
        panic!("the clip read this song");
    };
    assert_eq!(gate.reading, HeardReading::Clip(ClipReading::ThisSong));
    rig.printer
        .register("walrus-2023-file", frozen_print("walrus-2023-120"));
    let master = file(
        &rig,
        "master",
        "walrus-2023-file",
        "walrus-2023-master",
        "x",
        None,
    );
    let check = rig
        .service
        .verify_for_heart(&master, &candidate(&id), &gate)
        .await;
    assert!(
        matches!(
            check.verdict,
            GateVerdict::Accept {
                by: Acceptance::HeardMaster,
                ..
            }
        ),
        "{:?}",
        check.verdict
    );
    assert!(rig.answers.asked().is_empty(), "AcoustID is off");
}

#[tokio::test]
async fn with_acoust_id_off_walrus_2023_on_another_channel_is_ready() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let (id, record) = walrus_heard(&rig).await;
    channel(&rig, "Some Uploader").await;
    let built = build(&rig, &id, Some(record)).await;
    assert!(waits(&built).is_none(), "{:?}", waits(&built));
    assert_eq!(gate_of(built).reading, HeardReading::Clip(ClipReading::Unclear));
}

/// With AcoustID off, a catalog clip fpcalc cannot print says nothing of what played: the heart
/// holds under the wait whose wake-ups run the check again (Octo's next start, the song's next
/// play), saying Octo could not read the sound, never that it waits for a Deezer that answered.
#[tokio::test]
async fn with_acoust_id_off_a_clip_fpcalc_cannot_print_holds_saying_the_sound_was_not_read() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let id = rig.rig.registry.register(help(Some(139), Some(HELP_CODE)));
    let preview = format!("{}/clip/unprintable.mp3?hdnea=exp=1~hmac=x", rig.shim.uri());
    Mock::given(path(format!("/track/isrc:{HELP_CODE}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":116,"title":"Help! (Remastered 2009)","duration":139,"isrc":"{HELP_CODE}","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"x"}}}}"#
            ),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
    Mock::given(path("/clip/unprintable.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"ab".to_vec(), "audio/mpeg"))
        .mount(&rig.shim)
        .await;
    // The play's stream answer said the video runs 139 s.
    let record = HeardRecord {
        seconds: Some(139),
        ..heard_with(&rig, VIDEO, frozen_print("help-2009-240"), true, "heard")
    };
    let built = build(&rig, &id, Some(record)).await;
    assert_eq!(
        waits(&built),
        Some((ClipReading::UNPRINTED_WAITS_FOR, SOUND_NOT_READ.to_string()))
    );
    assert_eq!(gate_of(built).reading, HeardReading::Clip(ClipReading::Unprinted));
}

/// With AcoustID off, a Mrs. Robinson stream for a Help! row reads "another song or another take":
/// that video is refused for this heart only (a live take would read the same), never for every
/// user, and the heart holds with its line.
#[tokio::test]
async fn with_acoust_id_off_a_mrs_robinson_stream_for_help_is_refused_for_this_heart_only() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let id = rig.rig.registry.register(help(Some(139), Some(HELP_CODE)));
    on_deezer(&rig, HELP_CODE, "Help! (Remastered 2009)", 139, "help-2009").await;
    channel(&rig, "Simon & Garfunkel - Topic").await;
    // The play's stream answer said the video runs 139 s.
    let record = HeardRecord {
        seconds: Some(139),
        ..heard_with(&rig, VIDEO, frozen_print("mrsrobinson-studio-240"), true, "heard")
    };
    let built = build(&rig, &id, Some(record)).await;
    assert_eq!(
        waits(&built),
        Some((WaitingFor::AcoustIdOff, ANOTHER_SONG_OR_TAKE.to_string()))
    );
    let gate = gate_of(built);
    let r = gate.r.clone().expect("R");
    assert!(
        rig.rejected
            .is_denied_for_heart(&id, &r, Some(YOUTUBE_PEER), Some(VIDEO)),
        "refused for this heart"
    );
    let routing = rig
        .rig
        .registry
        .resolve_song(&id, false)
        .expect("registered")
        .snapshot();
    assert!(!routing.refuses_video(VIDEO), "never for every user");
}

// ---- The channel's links, and the notes of final checks ---------------------------------------

/// The walrus row with AcoustID off (on with `acoust_id_on`), the clip asking its own MusicBrainz,
/// which keeps a channel's answers `ttl`, the heard video on a channel that does not name the
/// Beatles, from a shim answering `features`.
async fn walrus_rig(
    ttl: Duration,
    features: &str,
    acoust_id_on: bool,
) -> (GateRig, wiremock::MockServer, String, HeardRecord) {
    let (music_brainz, client) =
        crate::services::fingerprint::heart_test_support::clip_music_brainz(ttl).await;
    let rig = gate_rig(GateSetup {
        acoust_id_off: !acoust_id_on,
        music_brainz: false,
        clip_music_brainz: Some(client),
        ..Default::default()
    })
    .await;
    let (id, record) =
        crate::services::fingerprint::heart_test_support::walrus_on_a_channel(&rig, features).await;
    (rig, music_brainz, id, record)
}

/// [`walrus_rig`] with AcoustID off and a shim that names the channel's links.
async fn linked_walrus(ttl: Duration) -> (GateRig, wiremock::MockServer, String, HeardRecord) {
    walrus_rig(
        ttl,
        crate::services::fingerprint::heart_test_support::LINKED_SHIM,
        false,
    )
    .await
}

/// `brandon`'s song heart gate, built as a hold's run builds it, letting the clip ask `ask`.
async fn song_heart_build(
    rig: &GateRig,
    id: &str,
    record: &HeardRecord,
    ask: crate::services::fingerprint::catalog_clip::ClipAsk,
) -> HolderGate {
    let holder = Holder {
        user: "brandon".into(),
        heard: Some(record.clone()),
        ..Default::default()
    };
    rig.service
        .build_imitating(
            "soulseek",
            id,
            &holder,
            AcquisitionOrigin::Heart,
            Arc::new(|| {}),
            ask,
        )
        .await
}

/// A note of `brandon`'s own check of `video`, read unclear with AcoustID's answer `answer`, asserted
/// fresh as the rig's notes read it.
fn seed_note(
    rig: &GateRig,
    id: &str,
    video: &str,
    answer: crate::services::fingerprint::checked_videos::CheckedAnswer,
) {
    use crate::services::fingerprint::checked_videos::{CheckedVideo, NoteKey};
    let key = NoteKey::new(id, "brandon", false);
    rig.checked.note(
        key.clone(),
        CheckedVideo {
            video: video.into(),
            reading: ClipReading::Unclear,
            answer,
            shim_channels: true,
            at: rig.checked.now(),
        },
    );
    assert!(rig.checked.fresh(&key).is_some(), "the seeded note stands");
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A channel that does not name the artist passes when MusicBrainz links it to an artist with the
/// song. While MusicBrainz does not answer, the heart holds for it on the very question, which once
/// answered gives the reading.
#[tokio::test]
async fn a_linked_channel_passes_and_a_busy_musicbrainz_holds_on_its_question() {
    let (rig, music_brainz, id, record) = linked_walrus(DAY).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(4)
        .with_priority(1)
        .mount(&music_brainz)
        .await;
    crate::services::fingerprint::heart_test_support::links_to_artist_with(
        &music_brainz,
        "I Am The Walrus (Remastered 2009)",
        276_000,
    )
    .await;
    let held = build(&rig, &id, Some(record.clone())).await;
    let GateBuild::Hold {
        waiting_for: WaitingFor::MusicBrainz,
        question: Some(question),
        ..
    } = held
    else {
        panic!("held for MusicBrainz on its question: {held:?}");
    };
    assert!(question.starts_with("url?resource="), "{question}");
    let GateBuild::Ready(gate) = build(&rig, &id, Some(record)).await else {
        panic!("MusicBrainz answered: this song");
    };
    assert_eq!(gate.reading, HeardReading::Clip(ClipReading::ThisSong));
}

/// A song heart's final check is noted by its gate's build, of the heard video; a check that comes
/// out unclear but could change forgets it. Every other build notes nothing: a play's, an album
/// heart's, a hearted album's track, and a rebuild that may not ask MusicBrainz, which asks nothing.
#[tokio::test]
async fn only_a_song_hearts_build_notes_its_final_check() {
    use crate::services::common::HeartGates;
    use crate::services::fingerprint::catalog_clip::ClipAsk;
    use crate::services::fingerprint::checked_videos::{CheckedAnswer, NoteKey};
    use crate::services::fingerprint::heart_test_support::asked_at_path;

    // Nothing is kept of the channel's answers, so the second check asks again.
    let (rig, music_brainz, id, record) = linked_walrus(Duration::ZERO).await;
    // MusicBrainz knows no link of the channel: unclear, for good.
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&music_brainz)
        .await;
    let holder = Holder {
        user: "brandon".into(),
        heard: Some(record.clone()),
        ..Default::default()
    };
    let key = NoteKey::new(&id, "brandon", false);
    let builds = |origin: AcquisitionOrigin, ask: ClipAsk| {
        let (service, holder, id) = (rig.service.clone(), holder.clone(), id.clone());
        async move {
            service
                .build_imitating("soulseek", &id, &holder, origin, Arc::new(|| {}), ask)
                .await
        }
    };

    builds(AcquisitionOrigin::Play, ClipAsk::default()).await;
    builds(AcquisitionOrigin::AlbumHeart, ClipAsk::default()).await;
    HeartGates::build(
        rig.service.as_ref(),
        "soulseek",
        &id,
        &holder,
        AcquisitionOrigin::Heart,
    )
    .await;
    HeartGates::build_for_track(
        rig.service.as_ref(),
        "soulseek",
        &id,
        &holder,
        AcquisitionOrigin::AlbumHeart,
        &HeardRecording::default(),
        Some(276),
    )
    .await;
    assert_eq!(rig.checked.fresh(&key), None, "nothing noted yet");
    let asked = asked_at_path(&music_brainz, "/ws/2/url").await;
    builds(AcquisitionOrigin::Heart, ClipAsk { music_brainz: false }).await;
    assert_eq!(rig.checked.fresh(&key), None, "a rebuild that may not ask");
    assert_eq!(
        asked_at_path(&music_brainz, "/ws/2/url").await,
        asked,
        "and it asked nothing"
    );

    let HolderGate { start, .. } = builds(AcquisitionOrigin::Heart, ClipAsk::default()).await;
    assert!(
        matches!(
            start,
            GateStart::Hold {
                waiting_for: WaitingFor::AcoustIdOff,
                ..
            }
        ),
        "{start:?}"
    );
    let note = rig.checked.fresh(&key).expect("noted");
    assert_eq!(note.video, VIDEO);
    assert_eq!(note.reading, ClipReading::Unclear);
    assert_eq!(note.answer, CheckedAnswer::Off);
    assert!(note.shim_channels);
    // A Soulseek rebuild of the heart's gate leaves the note standing.
    HeartGates::build(
        rig.service.as_ref(),
        "soulseek",
        &id,
        &holder,
        AcquisitionOrigin::Heart,
    )
    .await;
    assert!(rig.checked.fresh(&key).is_some(), "a Soulseek rebuild keeps it");

    // MusicBrainz now refuses the question: the check learns nothing, and the note goes.
    music_brainz.reset().await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&music_brainz)
        .await;
    rig.service
        .build_imitating(
            "soulseek",
            &id,
            &holder,
            AcquisitionOrigin::Heart,
            Arc::new(|| {}),
            ClipAsk::default(),
        )
        .await;
    assert_eq!(
        rig.checked.fresh(&key),
        None,
        "a later check that could change forgets it"
    );
}

/// A rebuild that may not ask MusicBrainz clears the person's older note, as every later check of
/// their song does, and writes none, even where its own read is final (a shim too old to name
/// links); the same builds that may ask write.
#[tokio::test]
async fn a_rebuild_that_may_not_ask_clears_and_never_writes() {
    use crate::services::fingerprint::catalog_clip::ClipAsk;
    use crate::services::fingerprint::checked_videos::{CheckedAnswer, NoteKey};
    use crate::services::fingerprint::heart_test_support::OLD_SHIM;

    // A rebuild whose read is not final clears the older note.
    let (rig, music_brainz, id, record) = linked_walrus(Duration::ZERO).await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&music_brainz)
        .await;
    let key = NoteKey::new(&id, "brandon", false);
    seed_note(&rig, &id, "an-earlier1", CheckedAnswer::Off);
    song_heart_build(&rig, &id, &record, ClipAsk { music_brainz: false }).await;
    assert_eq!(rig.checked.count(), 0, "cleared, nothing written");
    song_heart_build(&rig, &id, &record, ClipAsk::default()).await;
    assert_eq!(
        rig.checked.fresh(&key).map(|note| note.video).as_deref(),
        Some(VIDEO),
        "a build that may ask writes"
    );

    // A shim too old to name links: the read is final either way; only a build that may ask notes.
    let (old, _music_brainz, id, record) = walrus_rig(Duration::ZERO, OLD_SHIM, false).await;
    let key = NoteKey::new(&id, "brandon", false);
    song_heart_build(&old, &id, &record, ClipAsk { music_brainz: false }).await;
    assert_eq!(old.checked.count(), 0, "not written");
    song_heart_build(&old, &id, &record, ClipAsk::default()).await;
    assert_eq!(old.checked.count(), 1, "written");
    let note = old
        .checked
        .fresh(&key)
        .expect("fresh while the shim still names no links");
    assert!(!note.shim_channels);
}

/// A song heart build that settles without reading the clip leaves no older note of the person's
/// standing: AcoustID does not answer, so it holds for AcoustID; or AcoustID names the recording
/// that played, so the gate is ready.
#[tokio::test]
async fn a_build_that_never_reads_the_clip_forgets_the_old_note() {
    use crate::services::fingerprint::catalog_clip::ClipAsk;
    use crate::services::fingerprint::checked_videos::{CheckedAnswer, NoteKey};

    for proves in [false, true] {
        let (rig, music_brainz, id, record) = walrus_rig(
            Duration::ZERO,
            crate::services::fingerprint::heart_test_support::LINKED_SHIM,
            true,
        )
        .await;
        if proves {
            rig.answers.answer(
                "heard",
                &answer(&[(
                    "c0ffee00-0000-4000-8000-000000000001",
                    "I Am the Walrus",
                    "The Beatles",
                    276,
                    40,
                    WALRUS_CODE,
                )]),
            );
        } else {
            rig.answers.status("heard", 503);
        }
        seed_note(&rig, &id, VIDEO, CheckedAnswer::Answered);
        let HolderGate { start, .. } = song_heart_build(&rig, &id, &record, ClipAsk::default()).await;
        match (&start, proves) {
            (GateStart::Ready(gate), true) => {
                assert!(
                    !matches!(gate.reading, HeardReading::Clip(_)),
                    "{:?}",
                    gate.reading
                )
            }
            (
                GateStart::Hold {
                    waiting_for: WaitingFor::AcoustId,
                    ..
                },
                false,
            ) => {}
            other => panic!("proves {proves}: {other:?}"),
        }
        assert_eq!(
            music_brainz.received_requests().await.unwrap_or_default().len(),
            0,
            "the clip was never read"
        );
        assert_eq!(
            rig.checked.fresh(&NoteKey::new(&id, "brandon", false)),
            None,
            "proves {proves}"
        );
    }
}

/// Another song or take read from a copy fetched ahead refuses the video the copy was made from,
/// for this heart: the copy's own source names none.
#[tokio::test]
async fn another_take_from_a_copy_refuses_the_video_it_was_made_from() {
    use crate::services::prefetch::{AheadSidecar, file_name, prepare_folder, write_sidecar};

    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let id = rig.rig.registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("I Am The Walrus (Remastered 2009)".into()),
        duration: Some(276),
        isrc: Some(WALRUS_CODE.into()),
        you_tube_id: Some(VIDEO.into()),
        ..Default::default()
    });
    on_deezer(
        &rig,
        WALRUS_CODE,
        "I Am The Walrus (Remastered 2009)",
        276,
        "walrus-2009",
    )
    .await;
    let folder = rig.dir.path().join("prefetch");
    prepare_folder(&folder).expect("made");
    let copy_file = folder.join(file_name("soulseek", &id, "m4a"));
    std::fs::write(&copy_file, b"x").expect("written");
    let ready_at = Utc::now();
    write_sidecar(
        &copy_file,
        &AheadSidecar {
            provider: "soulseek".into(),
            external_id: id.clone(),
            ready_at: Some(ready_at),
            video_id: Some(VIDEO.into()),
            ..Default::default()
        },
    )
    .expect("written");
    let source = HeardSource::Copy {
        key: format!("soulseek:{id}"),
        ready_at: Some(ready_at),
        source_file: None,
    };
    assert_eq!(rig.rig.samples.copy_video(&source).as_deref(), Some(VIDEO));
    let sample_id = sample_id_of(&source);
    rig.rig.samples.store(
        &sample_id,
        &HeardPrints {
            raw: frozen_print("mrsrobinson-studio-240"),
            compressed: "heard".into(),
            seconds: 240,
            whole: true,
            reaches_end: true,
        },
        None,
    );
    let record = HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: Some(276),
        server_made: false,
    };
    let built = build(&rig, &id, Some(record.clone())).await;
    assert_eq!(
        waits(&built),
        Some((WaitingFor::AcoustIdOff, ANOTHER_SONG_OR_TAKE.to_string()))
    );
    let gate = gate_of(built);
    let r = gate.r.clone().expect("R");
    assert!(
        rig.rejected
            .is_denied_for_heart(&id, &r, Some(YOUTUBE_PEER), Some(VIDEO)),
        "the copy's video is refused for this heart"
    );
    // The song heart's build notes the check, fresh while the refusals themselves hold the video.
    song_heart_build(
        &rig,
        &id,
        &record,
        crate::services::fingerprint::catalog_clip::ClipAsk::default(),
    )
    .await;
    let note = rig
        .checked
        .fresh(&crate::services::fingerprint::checked_videos::NoteKey::new(
            &id, "brandon", false,
        ))
        .expect("fresh while the video is refused");
    assert_eq!(note.reading, ClipReading::AnotherSongOrTake);
    assert_eq!(note.video, VIDEO);
}

#[tokio::test]
async fn keyless_heart_a_not_asked_gate_is_asked_once_by_its_song_at_the_judgement() {
    let rig = keyless_rig_with_help().await;
    let (id, gate) = keyless_gate(&rig, KeylessClip::NotAsked);
    let path = rig.synth_file("help-file", file_of(&help_song()), 139);
    let candidate = candidate(&id);

    let first = rig.service.verify_for_heart(&path, &candidate, &gate).await;
    let second = rig.service.verify_for_heart(&path, &candidate, &gate).await;

    assert!(
        matches!(first.verdict, GateVerdict::Accept { .. }),
        "{:?}",
        first.verdict
    );
    assert!(matches!(second.verdict, GateVerdict::Accept { .. }));
    assert_eq!(rig.shim_requests("/clip/").await, 1, "gate_clip is memoized");
}

#[tokio::test]
async fn keyless_heart_a_no_clip_gate_asks_nothing() {
    let rig = keyless_rig_with_help().await;
    let (id, gate) = keyless_gate(&rig, KeylessClip::NoClip);
    let path = rig.synth_file("help-file", file_of(&help_song()), 139);

    rig.service.verify_for_heart(&path, &candidate(&id), &gate).await;

    assert_eq!(rig.shim_requests("/clip/").await, 0);
    assert_eq!(rig.shim_requests("/track/").await, 0);
}

#[tokio::test]
async fn keyless_heart_a_busy_catalog_holds_on_deezer_and_is_not_remembered() {
    let rig = keyless_rig().await;
    let busy = synth_deezer_on_demand(
        &rig,
        116,
        KEYLESS_ISRC,
        "Help!",
        139,
        "help-synth",
        words_bytes(&help_clip_print()),
    )
    .await;
    let (id, gate) = keyless_gate(&rig, KeylessClip::NotAsked);
    let path = rig.synth_file("help-file", file_of(&help_song()), 139);
    let candidate = candidate(&id);

    busy.store(true, std::sync::atomic::Ordering::SeqCst);
    let held = rig.service.verify_for_heart(&path, &candidate, &gate).await;
    assert_eq!(
        held.verdict,
        GateVerdict::Hold(WaitingFor::Deezer),
        "a busy catalog is never a verdict"
    );

    busy.store(false, std::sync::atomic::Ordering::SeqCst);
    let answered = rig.service.verify_for_heart(&path, &candidate, &gate).await;
    assert!(
        matches!(answered.verdict, GateVerdict::Accept { .. }),
        "the answer is read once Deezer answers: {:?}",
        answered.verdict
    );
}

#[tokio::test]
async fn keyless_heart_a_sixty_second_setting_makes_one_extra_hundred_twenty_second_print() {
    let rig = keyless_rig_with_help().await;
    rig.set_fingerprint_seconds(60);
    let counting = rig.counting_prints();
    let (id, gate) = keyless_gate(&rig, found_help_clip());
    let path = rig.synth_file("help-file", file_of(&help_song()), 139);

    let check = rig.service.verify_for_heart(&path, &candidate(&id), &gate).await;

    assert!(
        matches!(check.verdict, GateVerdict::Accept { .. }),
        "{:?}",
        check.verdict
    );
    let lengths = counting.lengths();
    assert_eq!(
        lengths.iter().filter(|len| **len == 120).count(),
        1,
        "{lengths:?}"
    );
}

#[tokio::test]
async fn keyless_heart_a_six_hundred_second_setting_reads_only_the_first_hundred_twenty() {
    let rig = keyless_rig_with_help().await;
    rig.set_fingerprint_seconds(600);
    let counting = rig.counting_prints();
    let (id, gate) = keyless_gate(&rig, found_help_clip());
    // The song is there, but only from 150 s in (item 1211 on): not in the first 120 s.
    let late = [varied(500, 1210), help_song(), varied(501, 50)].concat();
    let path = rig.synth_file("help-late", late, 139);

    let check = rig.service.verify_for_heart(&path, &candidate(&id), &gate).await;

    assert!(
        !matches!(check.verdict, GateVerdict::Accept { .. }),
        "a match at 150 s never accepts: {:?}",
        check.verdict
    );
    assert_eq!(
        counting.lengths().iter().filter(|len| **len == 120).count(),
        0,
        "the 600 s print is cut to its first 120 s, not printed again"
    );
    // The file's own print asks 600 s, and the reading, finding the first 120 s another song of a
    // file longer than that, asks the whole file once: two prints longer than 120 s (or whole).
    let long = counting
        .lengths()
        .iter()
        .filter(|len| **len == 0 || **len > 120)
        .count();
    assert_eq!(
        long,
        2,
        "the reading ran and made its one whole print: {:?}",
        counting.lengths()
    );
}
