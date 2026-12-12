use std::path::Path;

use octo_core::soulseek::{RoutingKind, SoulseekRouting};
use wiremock::matchers::path as url_path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::fingerprint::heart_test_support::{
    GateRig, GateSetup, gate_fixture, gate_rig, sound_bytes, sound_flac_sized,
};
use crate::services::prefetch::heard_samples::tests::items_of;

const CODE: &str = "USCM51400001";
const SONG: &str = "help-2009-file";
const OTHER: &str = "mrsrobinson-studio-file";

fn routing() -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Started".into()),
        duration: Some(139),
        isrc: Some(CODE.into()),
        ..Default::default()
    }
}

fn song_r() -> HeardRecording {
    HeardRecording {
        ids: vec!["rec-started".into()],
        duplicates: vec!["rec-started".into()],
        isrcs: vec![CODE.into()],
        title: "Started".into(),
        artist: "Drake".into(),
        ..Default::default()
    }
}

/// The catalog's ISRC lookup answers a track of the song whose clip the CDN serves as Help's clip
/// print, and no other version is listed.
async fn serve_clip(shim: &MockServer) {
    let preview = format!("{}/clip/help.mp3", shim.uri());
    Mock::given(url_path(format!("/track/isrc:{CODE}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"id":116,"title":"Started","duration":139,"isrc":"{CODE}","preview":"{preview}","artist":{{"id":1,"name":"Drake"}},"album":{{"id":9,"title":"Nothing Was the Same"}}}}"#
            ),
            "application/json",
        ))
        .with_priority(1)
        .mount(shim)
        .await;
    let clip = std::fs::read(gate_fixture("../clip").join("help-2009-clip.json")).expect("the clip print");
    Mock::given(url_path("/clip/help.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(clip, "audio/mpeg"))
        .with_priority(1)
        .mount(shim)
        .await;
    Mock::given(url_path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json"))
        .with_priority(1)
        .mount(shim)
        .await;
}

/// Deezer has no track under the code: a 200 whose body is the error object of code 800, and no
/// title search hit.
async fn serve_no_clip(shim: &MockServer) {
    Mock::given(url_path(format!("/track/isrc:{CODE}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"error":{"type":"DataException","message":"no data","code":800}}"#,
            "application/json",
        ))
        .with_priority(1)
        .mount(shim)
        .await;
    Mock::given(url_path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json"))
        .with_priority(1)
        .mount(shim)
        .await;
}

/// A 139 s FLAC in the rig's folder whose print is `print` (registered as `items`), with `isrc`
/// tagged.
fn file_in(rig: &GateRig, print: &str, items: &str, isrc: Option<&str>) -> String {
    rig.printer.register(print, items_of(&gate_fixture(items)));
    let path = rig.dir.path().join(format!("{print}.flac"));
    sound_flac_sized(&path, 139, &sound_bytes(print, "-", "-"), isrc);
    path.to_string_lossy().into_owned()
}

fn song_file(rig: &GateRig, isrc: Option<&str>) -> String {
    file_in(rig, SONG, "prints/help-2009-240.json", isrc)
}

fn other_file(rig: &GateRig) -> String {
    file_in(rig, OTHER, "prints/mrsrobinson-studio-240.json", None)
}

async fn read(rig: &GateRig, path: &str) -> KeylessRead {
    let routing = routing();
    let r = song_r();
    rig.service
        .keyless_read(&KeylessAsk {
            routing: &routing,
            expected: routing.duration.filter(|seconds| *seconds > 0),
            r: &r,
            origin: Some(AcquisitionOrigin::Heart),
            path,
            labels: &LabelSource::TheFile,
        })
        .await
}

fn keyless() -> GateSetup {
    GateSetup {
        acoust_id_off: true,
        music_brainz: true,
        ..Default::default()
    }
}

struct NoPrints;

#[async_trait::async_trait]
impl crate::services::prefetch::heard_samples::Printer for NoPrints {
    async fn raw(&self, _: &Path, _: i32, _: i32) -> Option<octo_media::audio::RawFingerprint> {
        None
    }

    async fn compressed(&self, _: &Path, _: i32, _: i32) -> Option<(String, i32)> {
        None
    }
}

#[tokio::test]
async fn a_file_that_is_the_clip_reads_as_the_song() {
    let rig = gate_rig(keyless()).await;
    serve_clip(&rig.shim).await;
    let path = song_file(&rig, None);
    assert_eq!(read(&rig, &path).await, KeylessRead::Says(KeylessSays::Song));
}

#[tokio::test]
async fn another_take_is_refused() {
    let rig = gate_rig(keyless()).await;
    serve_clip(&rig.shim).await;
    let path = other_file(&rig);
    assert_eq!(
        read(&rig, &path).await,
        KeylessRead::Says(KeylessSays::NotTheSong { version: None })
    );
}

#[tokio::test]
async fn no_clip_and_a_matching_isrc_reads_as_that_recording() {
    let rig = gate_rig(keyless()).await;
    serve_no_clip(&rig.shim).await;
    rig.music_brainz().code(
        CODE,
        &serde_json::json!({
            "recordings": [{
                "id": "rec-started",
                "title": "Started",
                "length": 139_000,
                "disambiguation": "",
                "isrcs": [CODE],
                "artist-credit": [{"name": "Drake", "artist": {"id": "drake", "name": "Drake"}}],
            }]
        })
        .to_string(),
    );
    let path = song_file(&rig, Some(CODE));
    assert_eq!(
        read(&rig, &path).await,
        KeylessRead::Says(KeylessSays::Isrc {
            recording: "rec-started".into(),
            code: CODE.into(),
        })
    );
}

#[tokio::test]
async fn a_busy_catalog_waits() {
    let rig = gate_rig(keyless()).await;
    Mock::given(url_path(format!("/track/isrc:{CODE}")))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.shim)
        .await;
    serve_clip(&rig.shim).await;
    let path = song_file(&rig, None);
    assert_eq!(read(&rig, &path).await, KeylessRead::Wait(WaitingFor::Deezer));
}

#[tokio::test]
async fn an_unprintable_file_reads_as_neither() {
    let rig = gate_rig(keyless()).await;
    serve_clip(&rig.shim).await;
    let first = song_file(&rig, None);
    assert_eq!(read(&rig, &first).await, KeylessRead::Says(KeylessSays::Song));
    rig.rig.samples.use_printer(Arc::new(NoPrints));
    let second = other_file(&rig);
    assert_eq!(read(&rig, &second).await, KeylessRead::Says(KeylessSays::Neither));
}

#[test]
fn a_shipped_files_lane_follows_its_origin() {
    assert_eq!(shipped_lane(Some(AcquisitionOrigin::Heart)), Lane::Heart);
    assert_eq!(shipped_lane(Some(AcquisitionOrigin::Import)), Lane::Background);
    assert_eq!(
        shipped_lane(Some(AcquisitionOrigin::Replacement)),
        Lane::Background
    );
    assert_eq!(shipped_lane(Some(AcquisitionOrigin::Play)), Lane::Heart);
    assert_eq!(shipped_lane(None), Lane::Foreground);
}
