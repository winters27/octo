//! A heart nobody played imitates a play: the video a play's start takes, else the song's own
//! pick, its whole stream copied as a play copies it, and the record it leaves is Octo's own,
//! kept only on a reading that proves it. Its tries, its skips, what holds, and the proven ids.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::sync::Arc;

use octo_core::fingerprint::keyless::KeylessClip;
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

use super::*;
use crate::services::fingerprint::heart_test_support::{
    GateRig, GateSetup, KEYLESS_ISRC, file_of, flipped, gate_fixture, gate_rig, help_clip_print, help_song,
    keyless_rig, keyless_rig_with_help, print_items, sound_bytes, synth_deezer, synth_versions, words_bytes,
};
use crate::services::prefetch::heard_samples::HeardPrints;
use crate::services::prefetch::heard_samples::tests::items_of;

const VIDEO: &str = "AAAAAAAAAA1";
const NEXT: &str = "BBBBBBBBBB2";
const BEATLES: &str = "b10bbbfc-cf9e-42e0-be17-e2c3e1d2600d";
const HELP_2009: &str = "4416d38e-0f68-4c75-93b9-c1a793fccb49";
const HELP_2015: &str = "01b6e4de-ff48-4ec0-862e-cd623c924d7b";
const YESTERDAY: &str = "e8f1ba41-0a9e-4b49-9b1b-6bd5f5ac8f17";
const HELP_CODE: &str = "GBAYE0601465";
const WALRUS_CODE: &str = "GBAYE0601638";

/// Help! by the Beatles, 139 s, playing `video`, its code `isrc`.
fn help(video: Option<&str>, isrc: Option<&str>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("Help!".into()),
        duration: Some(139),
        isrc: isrc.map(str::to_string),
        you_tube_id: video.map(str::to_string),
        ..Default::default()
    }
}

/// An AcoustID answer naming each (id, title, artist, length, submissions, ISRC), the Beatles
/// credited by their MusicBrainz id, as the catalog's R credits them.
fn answer(recordings: &[(&str, &str, &str, i32, i32, &str)]) -> String {
    let recordings: Vec<serde_json::Value> = recordings
        .iter()
        .map(|(id, title, artist, seconds, sources, isrc)| {
            let artist_id = if *artist == "The Beatles" {
                BEATLES.to_string()
            } else {
                format!("{artist}-id")
            };
            serde_json::json!({
                "id": id, "title": title, "duration": seconds, "sources": sources,
                "artists": [{"id": artist_id, "name": artist}],
                "isrcs": [isrc],
            })
        })
        .collect();
    serde_json::json!({"status": "ok", "results": [{"id": "fp", "score": 0.97, "recordings": recordings}]})
        .to_string()
}

/// The clear answer for Help! 2009.
fn help_2009() -> String {
    answer(&[(HELP_2009, "Help!", "The Beatles", 139, 40, HELP_CODE)])
}

/// MusicBrainz's code lookup of `HELP_CODE` lists Help! 2009 alone: R is that recording.
fn catalog_2009(rig: &GateRig) {
    let code = serde_json::json!({"recordings": [{
        "id": HELP_2009, "title": "Help!", "length": 139_000, "disambiguation": "", "isrcs": [],
        "first-release-date": "1965-07-19",
        "artist-credit": [{"name": "The Beatles", "artist": {"id": BEATLES, "name": "The Beatles"}}],
    }]})
    .to_string();
    rig.music_brainz().code(HELP_CODE, &code);
}

fn holder() -> Holder {
    Holder {
        user: "brandon".into(),
        ..Default::default()
    }
}

async fn imitated(rig: &GateRig, id: &str, holder: &Holder) -> (GateBuild, Imitated) {
    imitated_as(rig, id, holder, AcquisitionOrigin::Heart).await
}

async fn imitated_as(
    rig: &GateRig,
    id: &str,
    holder: &Holder,
    origin: AcquisitionOrigin,
) -> (GateBuild, Imitated) {
    let (built, imitated, _) = rig
        .service
        .build_heart_gate_for(
            "soulseek",
            id,
            holder,
            origin,
            &mut ClipPrints::default(),
            None,
            None,
            None,
            crate::services::fingerprint::catalog_clip::ClipAsk::default(),
        )
        .await;
    (built, imitated)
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

fn routing_of(rig: &GateRig, id: &str) -> SoulseekRouting {
    rig.rig
        .registry
        .resolve_song(id, false)
        .expect("registered")
        .snapshot()
}

/// YouTube's search answers the first of its videos the ask does not skip, else no hit. The rig's
/// Deezer shares the server and its `/search` path: Deezer's own track search (it alone sends
/// `limit`) finds nothing.
struct FirstNotSkipped(Vec<&'static str>);

impl Respond for FirstNotSkipped {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if request.url.query_pairs().any(|(key, _)| key == "limit") {
            return ResponseTemplate::new(200).set_body_raw(r#"{"data":[],"total":0}"#, "application/json");
        }
        let skipped: Vec<String> = request
            .url
            .query_pairs()
            .filter(|(key, _)| key == "skip")
            .flat_map(|(_, value)| value.split(',').map(str::to_string).collect::<Vec<String>>())
            .collect();
        match self
            .0
            .iter()
            .find(|video| !skipped.iter().any(|skip| skip == *video))
        {
            Some(video) => ResponseTemplate::new(200).set_body_raw(
                format!(
                    r#"{{"video_id":"{video}","title":"Help!","duration":139,"itag":"140","ext":"m4a","rank":3}}"#
                ),
                "application/json",
            ),
            None => ResponseTemplate::new(404).set_body_raw(r#"{"error":"no_hit"}"#, "application/json"),
        }
    }
}

/// YouTube Music finds nothing; the search finds the first of `videos` the ask does not skip.
async fn search_finds(rig: &GateRig, videos: &[&'static str]) {
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"tracks":[]}"#, "application/json"))
        .mount(&rig.shim)
        .await;
    Mock::given(path("/search"))
        .respond_with(FirstNotSkipped(videos.to_vec()))
        .mount(&rig.shim)
        .await;
}

/// A play's stream of `video`, at any format: a file whose sound, master and AcoustID name are
/// `print`.
async fn streams(rig: &GateRig, video: &str, print: &str) {
    Mock::given(path("/stream"))
        .and(query_param("id", video))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(sound_bytes(print, print, print), "audio/mp4"),
        )
        .mount(&rig.shim)
        .await;
}

/// How often the shim was asked at `endpoint`.
async fn asked_at(rig: &GateRig, endpoint: &str) -> usize {
    rig.shim
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| {
            request.url.path() == endpoint && !request.url.query_pairs().any(|(key, _)| key == "limit")
        })
        .count()
}

/// Deezer has no data for the song: every path no other mock of the shared server answers (album
/// rows, the ISRC, a track) is Deezer's "no data", at the lowest priority so the shim's own mocks
/// still answer theirs.
async fn no_clip(rig: &GateRig) {
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"error":{"type":"DataException","message":"no data","code":800}}"#,
            "application/json",
        ))
        .with_priority(10)
        .mount(&rig.shim)
        .await;
}

/// The record Octo made of `video` earlier, its stored whole print `raw` sent as `compressed`.
fn made_with(rig: &GateRig, video: &str, raw: Vec<u32>, whole: bool, compressed: &str) -> HeardRecord {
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
        heard_at: chrono::Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: None,
        server_made: true,
    }
}

/// The record Octo made of Help!'s `VIDEO` earlier, as [`made_with`] with its whole print, keeping
/// the video's 139 s as the song knew it when the record was made.
fn made_help(rig: &GateRig, raw: Vec<u32>, compressed: &str) -> HeardRecord {
    HeardRecord {
        seconds: Some(139),
        ..made_with(rig, VIDEO, raw, true, compressed)
    }
}

fn frozen_print(name: &str) -> Vec<u32> {
    items_of(&gate_fixture(&format!("prints/{name}.json")))
}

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

/// The video's channel, by a fresh `/facts`.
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

/// A rig with AcoustID off holding the record Octo made of the Walrus 2009 row's video, which
/// plays the 2023 mix: the song's id and the holder carrying the record.
async fn made_walrus(rig: &GateRig) -> (String, Holder) {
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
    let record = made_with(rig, VIDEO, frozen_print("walrus-2023-240"), true, "heard");
    (
        id,
        Holder {
            heard: Some(record),
            ..holder()
        },
    )
}

/// Octo's own record of Help!'s `VIDEO`: its print is the song, its stream is the same sound, and
/// Deezer's Help! (track 116) has the synthetic clip 0.1 from the song. The record sits in the
/// holder.
async fn made_synthetic_help(rig: &GateRig) -> (String, Holder) {
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(KEYLESS_ISRC)));
    synth_deezer(
        rig,
        116,
        KEYLESS_ISRC,
        "Help!",
        139,
        "help-synth",
        words_bytes(&help_clip_print()),
    )
    .await;
    rig.printer.register("help-heard", file_of(&help_song()));
    rig.shim_streams(VIDEO, sound_bytes("help-heard", "help-master", "-"))
        .await;
    let record = made_help(rig, file_of(&help_song()), "heard");
    (
        id,
        Holder {
            heard: Some(record),
            ..holder()
        },
    )
}

/// A list heart nobody played, whose song plays nothing yet: Octo picks the song's video as a
/// play would (pinning it, as a play's pick pins a song that plays none), copies its whole stream,
/// and reads Octo's own record of it. R stays: the record is kept, never as a listen, and the run
/// holds the copy.
#[tokio::test]
async fn a_never_played_heart_with_nothing_pinned_plays_like_a_play() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO]).await;
    streams(&rig, VIDEO, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(None, Some(HELP_CODE)));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R stays: {built:?}");
    };
    assert!(
        matches!(gate.reading, HeardReading::RStays { .. }),
        "{:?}",
        gate.reading
    );
    let record = gate.heard.clone().expect("Octo's own record");
    assert!(record.server_made);
    assert_eq!(record.source.video_id(), Some(VIDEO));
    assert!(imitated.copy.is_some(), "the run holds the copy");
    assert!(imitated.tries.is_empty(), "a kept record is no try");
    assert!(!imitated.busy);
    assert_eq!(
        routing_of(&rig, &id).you_tube_id.as_deref(),
        Some(VIDEO),
        "pinned as a play's pick pins a song that plays none"
    );
    assert!(rig.streams_of(VIDEO).await >= 1);
    assert_eq!(rig.answers.asked(), ["help-2009"]);
}

/// The imitation's whole copy keeps the video length its stream's answer named: the song learns
/// the pinned video's own length from it, and Octo's record carries it, with no later lookup.
#[tokio::test]
async fn an_imitation_copy_keeps_the_length_its_stream_named() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO]).await;
    Mock::given(path("/stream"))
        .and(query_param("id", VIDEO))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Seconds", "141")
                .insert_header("X-Octo-Seconds-From", "stream")
                .insert_header("X-Octo-Itag", "140")
                .set_body_raw(sound_bytes("help-2009", "help-2009", "help-2009"), "audio/mp4"),
        )
        .mount(&rig.shim)
        .await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(None, Some(HELP_CODE)));

    let (built, _imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R stays: {built:?}");
    };
    let record = gate.heard.clone().expect("Octo's own record");
    assert_eq!(record.seconds, Some(141), "the copy's stream named its length");
    let routing = routing_of(&rig, &id);
    assert_eq!(routing.you_tube_id.as_deref(), Some(VIDEO));
    assert_eq!(
        (routing.stream_seconds, routing.stream_seconds_from),
        (Some(141), Some(octo_core::soulseek::SecondsFrom::Stream)),
        "the pinned video's own length, from the copy"
    );
}

/// Octo's imitation is never a listen: nobody's heard record, play or listening history comes
/// of it.
#[tokio::test]
async fn the_imitation_is_never_a_listen() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO]).await;
    streams(&rig, VIDEO, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(None, Some(HELP_CODE)));
    let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listened = told.clone();
    rig.rig
        .registry
        .on_heard(Arc::new(move |_: &str, _: &str, _: &HeardRecord| {
            listened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));

    let (built, _) = imitated(&rig, &id, &holder()).await;

    assert!(gate_of(built).heard.is_some_and(|record| record.server_made));
    assert_eq!(rig.rig.registry.heard_by(&id, "brandon"), None);
    let routing = routing_of(&rig, &id);
    assert!(routing.heard_by("brandon").is_none());
    assert_eq!(
        told.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no listener hears of it"
    );
    let saved = serde_json::to_string(&routing).expect("the routing as it is saved");
    assert!(!saved.contains("\"Heard\""), "nothing heard is saved: {saved}");
}

/// A holder built with no record (a saved Lidarr gate's rebuild) is read by its person's real
/// play when there is one: no imitation runs.
#[tokio::test]
async fn a_real_play_wins_over_an_empty_holder() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO]).await;
    rig.answers.answer("played", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    let played = HeardRecord {
        server_made: false,
        ..made_with(&rig, VIDEO, print_items("help-2009", 240.0), true, "played")
    };
    assert!(
        rig.rig
            .registry
            .remember_heard(&id, "brandon", played.clone(), None)
    );

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let gate = gate_of(built);
    assert_eq!(gate.heard.map(|record| record.source), Some(played.source));
    assert!(imitated.tries.is_empty() && !imitated.busy);
    assert_eq!(asked_at(&rig, "/search").await, 0, "no imitation ran");
}

/// No video and no recording: the heart holds "not yet proven" with the no-video line, nothing
/// counted as tried, and it never ends.
#[tokio::test]
async fn no_video_and_no_recording_holds_never_ends() {
    let rig = gate_rig(GateSetup::default()).await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, None));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    assert_eq!(
        waits(&built),
        Some((WaitingFor::NotYetProven, NO_VIDEO_YET.to_string()))
    );
    assert!(imitated.tries.is_empty(), "no video is no try");
    assert_eq!(asked_at(&rig, "/stream").await, 0);
    assert!(gate_of(built).heard.is_none());
}

/// A heart YouTube had no video for holds with the no-video line; once YouTube finds one, the
/// heart's next build (Octo's start recheck runs it) imitates a play of it.
#[tokio::test]
async fn a_no_video_heart_imitates_once_a_video_exists() {
    let rig = gate_rig(GateSetup::default()).await;
    search_finds(&rig, &[]).await;
    // No catalog recording: R alone could never accept a file, so the heart holds.
    let id = rig.rig.registry.register(help(None, None));
    let (built, _) = imitated(&rig, &id, &holder()).await;
    assert!(matches!(waits(&built), Some((WaitingFor::NotYetProven, line)) if line == NO_VIDEO_YET));

    rig.shim.reset().await;
    search_finds(&rig, &[VIDEO]).await;
    streams(&rig, VIDEO, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let (built, _) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("it imitates the video found: {built:?}");
    };
    assert!(gate.heard.is_some_and(|record| record.server_made));
}

/// Every video YouTube finds is one the heart may not take: it waits for a play, its pin left for
/// plays.
#[tokio::test]
async fn a_heart_with_every_video_skipped_waits_for_a_play() {
    let rig = gate_rig(GateSetup::default()).await;
    search_finds(&rig, &[VIDEO]).await;
    let id = rig.rig.registry.register(help(Some(VIDEO), None));
    let tried = Holder {
        imitation_tries: vec![VIDEO.into()],
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &tried).await;

    assert_eq!(
        waits(&built),
        Some((WaitingFor::NotYetProven, NEVER_PLAYED.to_string()))
    );
    assert_eq!(imitated.tries, [VIDEO]);
    assert_eq!(asked_at(&rig, "/stream").await, 0);
    assert_eq!(routing_of(&rig, &id).you_tube_id.as_deref(), Some(VIDEO));
}

/// The pin is one a heart of the song refused: the imitation takes the next video the search
/// finds, and the pin stays for plays.
#[tokio::test]
async fn the_imitation_skips_what_it_must() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO, NEXT]).await;
    streams(&rig, NEXT, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    rig.rejected.deny_for_heart(
        &id,
        &HeardRecording::default(),
        Some(YOUTUBE_PEER),
        Some(VIDEO),
        "another take",
    );

    let (built, _) = imitated(&rig, &id, &holder()).await;

    let gate = gate_of(built);
    assert_eq!(
        gate.heard.as_ref().and_then(|record| record.source.video_id()),
        Some(NEXT)
    );
    assert_eq!(rig.streams_of(VIDEO).await, 0, "the pin is not imitated");
    assert_eq!(
        routing_of(&rig, &id).you_tube_id.as_deref(),
        Some(VIDEO),
        "the pin stays for plays"
    );
}

/// The pinned video is another song: it is refused for the song (and unpinned), counted as tried,
/// and the next video the search finds is imitated and kept.
#[tokio::test]
async fn another_song_video_is_refused_and_the_next_tried() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[NEXT]).await;
    streams(&rig, VIDEO, "yesterday").await;
    streams(&rig, NEXT, "help-2009").await;
    rig.answers.answer(
        "yesterday",
        &answer(&[(YESTERDAY, "Yesterday", "The Beatles", 125, 40, "GBAYE0601477")]),
    );
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("the next video is kept: {built:?}");
    };
    assert_eq!(
        gate.heard.as_ref().and_then(|record| record.source.video_id()),
        Some(NEXT)
    );
    assert_eq!(imitated.tries, [VIDEO]);
    let routing = routing_of(&rig, &id);
    assert!(routing.refuses_video(VIDEO), "refused for the song");
    assert_eq!(routing.you_tube_id.as_deref(), Some(NEXT));
}

/// The video Octo imitated is another recording of the song than the catalog's: not the song
/// asked for, so its record is dropped and the heart goes by R alone. A video a person chose is
/// followed, as a play follows it.
#[tokio::test]
async fn another_recording_is_followed_only_when_chosen() {
    let mix = answer(&[(HELP_2015, "Help!", "The Beatles", 139, 60, "GBUM71505900")]);
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[]).await;
    // Should the reading ask the catalog's clip, Deezer has none for the song.
    no_clip(&rig).await;
    streams(&rig, VIDEO, "help-2015").await;
    rig.answers.answer("help-2015", &mix);
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));

    let (built, dropped) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R alone, ready: {built:?}");
    };
    assert!(gate.heard.is_none());
    assert_eq!(gate.reading, HeardReading::NotHeard);
    assert_eq!(
        gate.r.as_ref().map(|r| r.ids.clone()),
        Some(vec![HELP_2009.to_string()])
    );
    assert_eq!(dropped.tries, [VIDEO]);
    assert!(
        !routing_of(&rig, &id).refuses_video(VIDEO),
        "the song's own recording"
    );

    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[]).await;
    streams(&rig, VIDEO, "help-2015").await;
    rig.answers.answer("help-2015", &mix);
    let id = rig.rig.registry.register(help(Some(NEXT), Some(HELP_CODE)));
    rig.rig
        .registry
        .choose_stream_video(
            &id,
            crate::services::soulseek::StreamChoice {
                video: VIDEO.into(),
                by: "brandon".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");

    let (built, _) = imitated(&rig, &id, &holder()).await;

    let gate = gate_of(built);
    assert!(
        matches!(gate.reading, HeardReading::RBecame { .. }),
        "{:?}",
        gate.reading
    );
    assert!(gate.heard.is_some_and(|record| record.server_made));
}

/// Nothing proves which recording Octo's record is (AcoustID knows nothing of it, and the
/// catalog has no clip): it is never kept; the heart goes by R alone.
#[tokio::test]
async fn an_unproven_imitation_is_never_kept() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[]).await;
    no_clip(&rig).await;
    streams(&rig, VIDEO, "nobody-knows").await;
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R alone, ready: {built:?}");
    };
    assert!(gate.heard.is_none(), "never kept");
    assert_eq!(gate.reading, HeardReading::NotHeard);
    assert_eq!(imitated.tries, [VIDEO]);
}

/// Server-made, R stays: the record is kept, and the catalog's recording is proven for the video.
#[tokio::test]
async fn server_made_reading_r_stays() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    rig.answers.answer("made", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    let made = Holder {
        heard: Some(made_help(&rig, print_items("help-2009", 240.0), "made")),
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &made).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R stays: {built:?}");
    };
    assert!(matches!(gate.reading, HeardReading::RStays { .. }));
    assert!(gate.heard.is_some_and(|record| record.server_made));
    assert!(imitated.tries.is_empty());
    assert_eq!(
        asked_at(&rig, "/search").await,
        0,
        "the record it carries is read again"
    );
}

/// Server-made, no catalog ids: the one recording that fits becomes R, and the record is kept.
#[tokio::test]
async fn server_made_reading_becomes_without_ids() {
    let rig = gate_rig(GateSetup::default()).await;
    rig.answers.answer(
        "made",
        &answer(&[(HELP_2015, "Help!", "The Beatles", 139, 40, "GBUM71505900")]),
    );
    let id = rig.rig.registry.register(help(Some(VIDEO), None));
    let made = Holder {
        heard: Some(made_help(&rig, print_items("help-2015", 240.0), "made")),
        ..holder()
    };

    let (built, _) = imitated(&rig, &id, &made).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R becomes: {built:?}");
    };
    assert!(matches!(gate.reading, HeardReading::RBecame { .. }));
    assert_eq!(gate.r.expect("R").ids, [HELP_2015]);
    assert!(gate.heard.is_some_and(|record| record.server_made));
}

/// Server-made, AcoustID off: the catalog's clip says "this song", and the record is kept.
#[tokio::test]
async fn server_made_reading_clip_this_song() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let (id, made) = made_walrus(&rig).await;
    channel(&rig, "The Beatles - Topic").await;

    let (built, _) = imitated(&rig, &id, &made).await;

    let GateBuild::Ready(gate) = built else {
        panic!("the clip read this song: {built:?}");
    };
    assert_eq!(gate.reading, HeardReading::Clip(ClipReading::ThisSong));
    assert!(gate.heard.is_some_and(|record| record.server_made));
}

/// Server-made, AcoustID off, on a channel that does not name the Beatles: the catalog's clip says
/// "this song" once MusicBrainz links the channel to an artist with the song, and the record is
/// kept.
#[tokio::test]
async fn server_made_reading_passes_by_the_channels_link() {
    let (music_brainz, rig, id, made) = linked_made_walrus().await;
    crate::services::fingerprint::heart_test_support::links_to_artist_with(
        &music_brainz,
        "I Am The Walrus (Remastered 2009)",
        276_000,
    )
    .await;

    let (built, _) = imitated(&rig, &id, &made).await;

    let GateBuild::Ready(gate) = built else {
        panic!("the clip read this song: {built:?}");
    };
    assert_eq!(gate.reading, HeardReading::Clip(ClipReading::ThisSong));
    assert!(gate.heard.is_some_and(|record| record.server_made));
}

/// Server-made, AcoustID off, MusicBrainz busy on the channel's lookup: the heart holds for
/// MusicBrainz on the very question, which its hold asks again.
#[tokio::test]
async fn server_made_reading_holds_on_a_busy_musicbrainzs_question() {
    let (music_brainz, rig, id, made) = linked_made_walrus().await;
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&music_brainz)
        .await;

    let (built, _) = imitated(&rig, &id, &made).await;

    let GateBuild::Hold {
        waiting_for: WaitingFor::MusicBrainz,
        question: Some(question),
        ..
    } = built
    else {
        panic!("held for MusicBrainz on its question: {built:?}");
    };
    assert!(question.starts_with("url?resource="), "{question}");
}

/// A song heart's build of Octo's own record notes its final check as Octo's, never as the person's
/// own, so a real play of the video is never skipped by it; the next song heart build that may not
/// ask clears it.
#[tokio::test]
async fn octos_own_final_check_is_noted_as_octos() {
    use crate::services::common::HeartGates;
    use crate::services::fingerprint::catalog_clip::ClipAsk;
    use crate::services::fingerprint::checked_videos::NoteKey;

    let (music_brainz, rig, id, made) = linked_made_walrus().await;
    // MusicBrainz knows no link of the channel: unclear, for good.
    Mock::given(path("/ws/2/url"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&music_brainz)
        .await;
    let (octos, persons) = (
        NoteKey::new(&id, "brandon", true),
        NoteKey::new(&id, "brandon", false),
    );
    let build = |ask: ClipAsk| {
        let (service, holder, id) = (rig.service.clone(), made.clone(), id.clone());
        async move {
            service
                .build_imitating(
                    "soulseek",
                    &id,
                    &holder,
                    AcquisitionOrigin::Heart,
                    Arc::new(|| {}),
                    ask,
                )
                .await
        }
    };

    build(ClipAsk::default()).await;
    let note = rig.checked.fresh(&octos).expect("Octo's own check noted");
    assert_eq!(note.video, VIDEO);
    assert_eq!(note.reading, ClipReading::Unclear);
    assert_eq!(rig.checked.fresh(&persons), None, "never as the person's own");

    build(ClipAsk { music_brainz: false }).await;
    assert_eq!(rig.checked.fresh(&octos), None, "cleared by the next build");
}

/// The walrus row, AcoustID off, the clip asking its own MusicBrainz, with a holder carrying Octo's
/// own record of the video on a channel that does not name the Beatles.
async fn linked_made_walrus() -> (wiremock::MockServer, GateRig, String, Holder) {
    use crate::services::fingerprint::heart_test_support::{clip_music_brainz, linked_channel_facts};

    let (music_brainz, client) = clip_music_brainz(std::time::Duration::from_secs(60)).await;
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        clip_music_brainz: Some(client),
        ..Default::default()
    })
    .await;
    let id = rig.rig.registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("I Am The Walrus (Remastered 2009)".into()),
        duration: Some(276),
        catalog_seconds: Some(276),
        catalog_seconds_from: Some(octo_core::soulseek::catalog_length::CatalogSource::Deezer),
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
    rig.printer
        .register("walrus-2023-heard", frozen_print("walrus-2023-240"));
    rig.shim_streams(VIDEO, sound_bytes("walrus-2023-heard", "walrus-2023-master", "-"))
        .await;
    let made = Holder {
        heard: Some(made_with(
            &rig,
            VIDEO,
            frozen_print("walrus-2023-240"),
            true,
            "heard",
        )),
        ..holder()
    };
    linked_channel_facts(&rig.shim, VIDEO, "Apple Corps Archive").await;
    (music_brainz, rig, id, made)
}

/// Server-made, AcoustID off: a clip that cannot tell drops the record; nothing can accept a file,
/// so the heart waits for a play, the video tried.
#[tokio::test]
async fn server_made_reading_clip_unclear_is_ready_keyless() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let (id, made) = made_walrus(&rig).await;
    channel(&rig, "Some Uploader").await;

    let (built, imitated) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none(), "{:?}", waits(&built));
    assert!(gate_of(built).heard.is_none());
    assert_eq!(imitated.tries, [VIDEO]);
}

/// A heart nobody played, with no video yet but a catalog recording, is judged by that recording
/// alone: ready while AcoustID can be used; held "not yet proven" while it cannot, though switched
/// on (here the date lookups need a user key has come, and none is connected), so no file is
/// fetched that no check could accept.
#[tokio::test]
async fn r_alone_holds_while_acoustid_cannot_be_used() {
    for usable in [true, false] {
        let clock: crate::services::fingerprint::acoust_id_link::Clock = Arc::new(move || {
            let day = if usable {
                "2026-12-01T00:00:00Z"
            } else {
                "2027-01-02T00:00:00Z"
            };
            chrono::DateTime::parse_from_rfc3339(day)
                .expect("a test day")
                .with_timezone(&chrono::Utc)
        });
        let rig = gate_rig(GateSetup {
            acoust_id_clock: Some(clock),
            ..Default::default()
        })
        .await;
        catalog_2009(&rig);
        search_finds(&rig, &[]).await;
        if !usable {
            Mock::given(path(format!("/track/isrc:{HELP_CODE}")))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    r#"{"error":{"type":"DataException","message":"no data","code":800}}"#,
                    "application/json",
                ))
                .mount(&rig.shim)
                .await;
            Mock::given(wiremock::matchers::path_regex(r"^/search"))
                .and(wiremock::matchers::query_param_contains("limit", ""))
                .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"data":[]}"#, "application/json"))
                .with_priority(1)
                .mount(&rig.shim)
                .await;
        }
        let id = rig.rig.registry.register(help(None, Some(HELP_CODE)));

        let (built, _) = imitated(&rig, &id, &holder()).await;

        let GateBuild::Ready(gate) = built else {
            panic!("R alone, ready (usable={usable}): {built:?}");
        };
        assert_eq!(gate.r.map(|r| r.ids), Some(vec![HELP_2009.to_string()]));
        if !usable {
            assert_eq!(gate.keyless_clip, KeylessClip::NoClip);
        }
        assert!(rig.answers.asked().is_empty(), "nothing was looked up");
    }
}

/// Server-made, with AcoustID switched on but needing a user key nobody connected: the
/// imitation's lookup meets code 21, and the heart holds "not yet proven" until a play or a key,
/// never fetching files no check could accept.
#[tokio::test]
async fn server_made_with_a_user_key_needed_is_ready_keyless() {
    let rig = gate_rig(GateSetup {
        user_key_required: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let (id, made) = made_walrus(&rig).await;
    channel(&rig, "Some Uploader").await;

    let (built, _) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none(), "{:?}", waits(&built));
    let gate = gate_of(built);
    assert!(gate.heard.is_none());
    assert!(matches!(gate.keyless_clip, KeylessClip::Found(_)));
}

/// Server-made, the shim busy for its top-up: the heart holds for the shim, keeping the record.
#[tokio::test]
async fn server_made_reading_shim_busy() {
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
    let id = rig.rig.registry.register(help(Some(VIDEO), None));
    let made = Holder {
        heard: Some(made_with(&rig, VIDEO, print_items("heard", 4.0), false, "short")),
        ..holder()
    };

    let (built, _) = imitated(&rig, &id, &made).await;

    assert_eq!(waits(&built).map(|(waiting, _)| waiting), Some(WaitingFor::Shim));
    assert!(gate_of(built).heard.is_some_and(|record| record.server_made));
    assert!(rig.answers.asked().is_empty(), "nothing was looked up");
}

/// Server-made, AcoustID off: the catalog's clip says another song or take. The video is refused
/// for this heart only, and the imitation stops: no next video is asked for.
#[tokio::test]
async fn heart_deny_stops_another_song_moves_on() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    on_deezer(&rig, HELP_CODE, "Help! (Remastered 2009)", 139, "help-2009").await;
    channel(&rig, "Simon & Garfunkel - Topic").await;
    let made = Holder {
        heard: Some(made_help(&rig, frozen_print("mrsrobinson-studio-240"), "heard")),
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none(), "{:?}", waits(&built));
    let gate = gate_of(built);
    let r = gate.r.clone().expect("R");
    assert!(
        rig.rejected
            .is_denied_for_heart(&id, &r, Some(YOUTUBE_PEER), Some(VIDEO)),
        "refused for this heart"
    );
    assert!(
        !routing_of(&rig, &id).refuses_video(VIDEO),
        "never for every user"
    );
    assert_eq!(imitated.tries, [VIDEO]);
    assert_eq!(asked_at(&rig, "/search").await, 0, "no next video");
}

/// Plays, imports and hearted albums' tracks never imitate a play.
#[tokio::test]
async fn other_origins_never_imitate() {
    let rig = gate_rig(GateSetup::default()).await;
    let id = rig.rig.registry.register(help(Some(VIDEO), None));
    for origin in [
        AcquisitionOrigin::Play,
        AcquisitionOrigin::Import,
        AcquisitionOrigin::AlbumHeart,
    ] {
        let (built, imitated) = imitated_as(&rig, &id, &holder(), origin).await;
        assert!(gate_of(built).heard.is_none(), "{origin:?}");
        assert!(imitated.tries.is_empty(), "{origin:?}");
    }
    assert_eq!(asked_at(&rig, "/search").await, 0);
    assert_eq!(asked_at(&rig, "/stream").await, 0);
}

/// A holder whose person played the song is read as always, and clears what an imitation left.
#[tokio::test]
async fn a_holder_with_a_record_never_imitates() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    rig.answers.answer("played", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    let played = Holder {
        heard: Some(HeardRecord {
            server_made: false,
            ..made_with(&rig, VIDEO, print_items("help-2009", 240.0), true, "played")
        }),
        imitation_tries: vec![NEXT.into()],
        imitation_busy: true,
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &played).await;

    assert!(gate_of(built).heard.is_some_and(|record| !record.server_made));
    assert!(imitated.tries.is_empty() && !imitated.busy && imitated.video.is_none());
    assert_eq!(asked_at(&rig, "/search").await, 0);
}

/// Proven ids come only from a proof by sound of the very video: R staying writes them on the
/// song; R becoming the recording of Octo's own record never does.
#[tokio::test]
async fn proven_ids_come_only_from_a_proof() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[VIDEO]).await;
    streams(&rig, VIDEO, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(None, Some(HELP_CODE)));
    imitated(&rig, &id, &holder()).await;
    let proven = rig.rig.registry.proven_now(&id).expect("proven by its sound");
    assert_eq!(proven.video, VIDEO);
    assert_eq!(proven.recording.as_deref(), Some(HELP_2009));
    assert_eq!(proven.artist_ids, [BEATLES]);

    let rig = gate_rig(GateSetup::default()).await;
    rig.answers.answer(
        "made",
        &answer(&[(HELP_2015, "Help!", "The Beatles", 139, 40, "GBUM71505900")]),
    );
    let id = rig.rig.registry.register(help(Some(VIDEO), None));
    let made = Holder {
        heard: Some(made_help(&rig, print_items("help-2015", 240.0), "made")),
        ..holder()
    };
    let (built, _) = imitated(&rig, &id, &made).await;
    assert!(matches!(gate_of(built).reading, HeardReading::RBecame { .. }));
    assert_eq!(
        rig.rig.registry.proven_now(&id),
        None,
        "only a real play proves what became R"
    );
}

/// A video whose first answer is gone holds the heart on the shim's rounds for that video, the
/// video tried and kept as the one it waits on.
#[tokio::test]
async fn a_gone_once_waits_on_its_video() {
    let rig = gate_rig(GateSetup::default()).await;
    let gone = || {
        ResponseTemplate::new(410).set_body_raw(
            r#"{"error":"video_unavailable","fresh":true}"#,
            "application/json",
        )
    };
    Mock::given(path("/stream"))
        .and(query_param("id", VIDEO))
        .respond_with(gone())
        .mount(&rig.shim)
        .await;
    Mock::given(path("/facts"))
        .and(query_param("id", VIDEO))
        .respond_with(gone())
        .mount(&rig.shim)
        .await;
    let id = rig.rig.registry.register(help(Some(VIDEO), None));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    assert_eq!(
        waits(&built),
        Some((WaitingFor::Shim, waiting_line(WaitingFor::Shim).to_string()))
    );
    assert_eq!(imitated.video.as_deref(), Some(VIDEO));
    assert_eq!(imitated.tries, [VIDEO]);
}

/// An imitation that waits for its turn on the lane says so through its lane word, then runs.
#[tokio::test]
async fn the_lane_wait_is_told_while_the_imitation_waits() {
    let rig = gate_rig(GateSetup::default()).await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, None));
    let parts = rig.service.heart.get().cloned().expect("the heart's parts");
    let turn = parts.lane.turn().await;
    let told = Arc::new(tokio::sync::Notify::new());
    let wait: LaneWait = {
        let told = told.clone();
        Arc::new(move || told.notify_one())
    };
    let service = rig.service.clone();
    let song = id.clone();
    let build = tokio::spawn(async move {
        service
            .build_heart_gate_for(
                "soulseek",
                &song,
                &holder(),
                AcquisitionOrigin::Heart,
                &mut ClipPrints::default(),
                None,
                None,
                Some(&wait),
                crate::services::fingerprint::catalog_clip::ClipAsk::default(),
            )
            .await
            .0
    });

    told.notified().await;
    drop(turn);
    let built = build.await.expect("built");

    assert_eq!(
        waits(&built),
        Some((WaitingFor::NotYetProven, NO_VIDEO_YET.to_string()))
    );
}

/// A heart whose person is already in a hold of the song (a hold's run, woken again) takes the
/// lane ahead of the fresh hearts that asked for it before, and they keep their order behind it.
#[tokio::test]
async fn a_held_heart_takes_the_lane_ahead_of_fresh_ones() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let rig = gate_rig(GateSetup::default()).await;
    search_finds(&rig, &[]).await;
    let parts = rig.service.heart.get().cloned().expect("the heart's parts");
    let songs: Vec<(&str, String)> = ["Girl", "Michelle", "Yesterday", "Taxman"]
        .into_iter()
        .map(|title| {
            let routing = SoulseekRouting {
                title: Some(title.into()),
                ..help(None, None)
            };
            (title, rig.rig.registry.register(routing))
        })
        .collect();
    // Brandon already waits in Taxman's hold for YouTube to check it.
    parts.holds.hold(crate::services::common::HeldAcquisition {
        provider: "soulseek".into(),
        external_id: songs[3].1.clone(),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(WaitingFor::NotYetProven),
        holders: vec![holder()],
        ..Default::default()
    });
    let turn = parts.lane.turn().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let wait: LaneWait = {
        let asked = asked.clone();
        Arc::new(move || {
            asked.fetch_add(1, Ordering::SeqCst);
        })
    };
    let mut builds = Vec::new();
    for (n, (_, id)) in songs.iter().enumerate() {
        let (service, song, wait) = (rig.service.clone(), id.clone(), wait.clone());
        builds.push(tokio::spawn(async move {
            service
                .build_heart_gate_for(
                    "soulseek",
                    &song,
                    &holder(),
                    AcquisitionOrigin::Heart,
                    &mut ClipPrints::default(),
                    None,
                    None,
                    Some(&wait),
                    crate::services::fingerprint::catalog_clip::ClipAsk::default(),
                )
                .await
                .0
        }));
        // Each waits for the lane before the next one asks.
        crate::services::common::test_fakes::until(|| asked.load(Ordering::SeqCst) == n + 1).await;
    }

    drop(turn);
    for build in builds {
        build.await.expect("built");
    }

    let requests = rig.shim.received_requests().await.unwrap_or_default();
    let first_search = |title: &str| {
        requests
            .iter()
            .position(|request| {
                // The video search (as `video_searches` tells it: `/search` without `limit`, which
                // is Deezer's on the same server) runs only inside the lane turn.
                request.url.path() == "/search"
                    && !request.url.query_pairs().any(|(key, _)| key == "limit")
                    && request.url.query().is_some_and(|query| query.contains(title))
            })
            .expect("its video was searched")
    };
    let mut order: Vec<&str> = songs.iter().map(|(title, _)| *title).collect();
    order.sort_by_key(|title| first_search(title));
    assert_eq!(order, ["Taxman", "Girl", "Michelle", "Yesterday"]);
}

// ---- Another take of the routing's own catalog track ------------------------------------------

/// [`help`] with the catalog length a mint sets from Deezer's own row of the track (139 s), so the
/// gate's expectation is known and the ISRC clip's length can be checked.
fn help_known(video: Option<&str>, isrc: Option<&str>) -> SoulseekRouting {
    SoulseekRouting {
        catalog_seconds: Some(139),
        catalog_seconds_from: Some(octo_core::soulseek::catalog_length::CatalogSource::Deezer),
        ..help(video, isrc)
    }
}

/// AcoustID's answer for the audio of another take: Help! 2015, which MusicBrainz does not file
/// under `HELP_CODE`, carrying its own code.
fn take_answer() -> String {
    answer(&[(HELP_2015, "Help!", "The Beatles", 139, 60, "GBUM71505900")])
}

/// What Deezer's track for `HELP_CODE` (139 s) serves as its clip.
#[derive(Clone, Copy)]
enum CodeClip {
    /// The frozen clip print of this name.
    Frozen(&'static str),
    /// Bytes `fpcalc` cannot print.
    Unprintable,
    /// No track: Deezer has no data.
    NoTrack,
}

/// A rig for the proof: MusicBrainz files Help! 2009 alone under `HELP_CODE`; the song's video
/// `VIDEO` streams audio whose whole print is the frozen print `heard`, which AcoustID answers
/// with `acoust_id`; Deezer's track for `HELP_CODE` serves `clip`. No YouTube lookup is mounted.
async fn take_rig(acoust_id: &str, heard: &str, clip: CodeClip) -> GateRig {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    match clip {
        CodeClip::Frozen(name) => on_deezer(&rig, HELP_CODE, "Help! (Remastered 2009)", 139, name).await,
        CodeClip::Unprintable => {
            let preview = format!("{}/clip/unprintable.mp3?hdnea=exp=1~hmac=x", rig.shim.uri());
            Mock::given(path(format!("/track/isrc:{HELP_CODE}")))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    format!(
                        r#"{{"id":116,"title":"Help!","duration":139,"isrc":"{HELP_CODE}","preview":"{preview}","artist":{{"id":1,"name":"The Beatles"}},"album":{{"id":9,"title":"x"}}}}"#
                    ),
                    "application/json",
                ))
                .mount(&rig.shim)
                .await;
            Mock::given(path("/clip/unprintable.mp3"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(b"ab".to_vec(), "audio/mpeg"))
                .mount(&rig.shim)
                .await;
        }
        CodeClip::NoTrack => no_clip(&rig).await,
    }
    rig.printer.register("take", frozen_print(heard));
    streams(&rig, VIDEO, "take").await;
    rig.answers.answer("take", acoust_id);
    rig
}

/// MusicBrainz's code lookup of `HELP_CODE` lists Help! 2009 and Help! 2015 both.
fn catalog_both(rig: &GateRig) {
    let recording = |id: &str| {
        serde_json::json!({
            "id": id, "title": "Help!", "length": 139_000, "disambiguation": "", "isrcs": [],
            "first-release-date": "1965-07-19",
            "artist-credit": [{"name": "The Beatles", "artist": {"id": BEATLES, "name": "The Beatles"}}],
        })
    };
    let code = serde_json::json!({"recordings": [recording(HELP_2009), recording(HELP_2015)]}).to_string();
    rig.music_brainz().code(HELP_CODE, &code);
}

/// R as an album track gives it: Help! 2009 alone under `isrc`, 139 s.
fn r_2009(isrc: &str) -> HeardRecording {
    HeardRecording {
        ids: vec![HELP_2009.into()],
        duplicates: vec![HELP_2009.into()],
        isrcs: vec![isrc.into()],
        title: "Help!".into(),
        artist: "The Beatles".into(),
        artist_ids: vec![BEATLES.into()],
        catalog_seconds: Some(139),
        ..Default::default()
    }
}

/// [`imitated`] with R known (`r`, 139 s): no catalog R is built from the routing's code.
async fn imitated_with_r(
    rig: &GateRig,
    id: &str,
    holder: &Holder,
    r: HeardRecording,
) -> (GateBuild, Imitated) {
    let (built, imitated, _) = rig
        .service
        .build_heart_gate_for(
            "soulseek",
            id,
            holder,
            AcquisitionOrigin::Heart,
            &mut ClipPrints::default(),
            Some(r),
            Some(139),
            None,
            crate::services::fingerprint::catalog_clip::ClipAsk::default(),
        )
        .await;
    (built, imitated)
}

/// YouTube Music's own row of Help! is `row`; the search finds the first of `videos` the ask does
/// not skip.
async fn row_and_search(rig: &GateRig, row: &str, videos: &[&'static str]) {
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"tracks":[{{"videoId":"{row}","title":"Help!","artists":["The Beatles"],"durationSeconds":139,"videoType":"MUSIC_VIDEO_TYPE_ATV"}}]}}"#
            ),
            "application/json",
        ))
        .mount(&rig.shim)
        .await;
    Mock::given(path("/search"))
        .respond_with(FirstNotSkipped(videos.to_vec()))
        .mount(&rig.shim)
        .await;
}

/// The videos the take of the song under `id` marks.
fn marked(rig: &GateRig, id: &str) -> Vec<String> {
    rig.rig.registry.takes_for(&routing_of(rig, id)).videos
}

/// How often YouTube's search was asked: the shim's `/search` without the `limit` query that
/// Deezer's track search alone sends on the same path.
async fn video_searches(rig: &GateRig) -> usize {
    rig.shim
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path() == "/search")
        .filter(|request| !request.url.query_pairs().any(|(key, _)| key == "limit"))
        .count()
}

/// How often Deezer was asked for the track of `HELP_CODE`: only a clip check asks it here.
async fn code_track_asks(rig: &GateRig) -> usize {
    asked_at(rig, &format!("/track/isrc:{HELP_CODE}")).await
}

/// Both proofs mark the pin (YouTube Music's own row of the song) as another take of the catalog
/// track; the loop goes on to the video the search answers, which is imitated without being
/// pinned, and its reading that keeps R pins it on every routing of the take before its ids are
/// proven. Fails without the proof (no mark, the loop ends) and without the proven video (both
/// routings keep the marked pin, and no ids are proven).
#[tokio::test]
async fn two_proofs_mark_the_take_and_the_proven_video_pins_every_routing_of_it() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    row_and_search(&rig, VIDEO, &[VIDEO, NEXT]).await;
    streams(&rig, NEXT, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    let other = rig.rig.registry.register(SoulseekRouting {
        duration: Some(140),
        ..help_known(Some(VIDEO), Some(HELP_CODE))
    });
    assert_ne!(id, other, "two routings of the track");

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("the proven video is kept: {built:?}");
    };
    assert!(
        matches!(gate.reading, HeardReading::RStays { .. }),
        "{:?}",
        gate.reading
    );
    assert_eq!(
        gate.heard.as_ref().and_then(|record| record.source.video_id()),
        Some(NEXT)
    );
    assert_eq!(imitated.tries, [VIDEO]);
    let takes = rig.rig.registry.takes_for(&routing_of(&rig, &id));
    assert_eq!(takes.videos, [VIDEO], "the marked take");
    assert_eq!(
        takes.recordings,
        [HELP_2009],
        "the code's recordings, saved with the mark"
    );
    assert_eq!(takes.proven.as_deref(), Some(NEXT));
    assert_eq!(routing_of(&rig, &id).you_tube_id.as_deref(), Some(NEXT));
    assert_eq!(
        routing_of(&rig, &other).you_tube_id.as_deref(),
        Some(NEXT),
        "every routing of the take"
    );
    assert_eq!(
        rig.rig
            .registry
            .proven_now(&id)
            .map(|proven| proven.video)
            .as_deref(),
        Some(NEXT),
        "its ids proven once it is what the song plays"
    );
    assert!(rig.streams_of(NEXT).await >= 1);
    assert_eq!(
        code_track_asks(&rig).await,
        1,
        "the clip of the code's own track, once"
    );
}

/// The proof is about the routing's own ISRC alone. With an R from another album (an album
/// track's or a context's, naming Help! 2009 alone) while MusicBrainz files Help! 2015 under the
/// routing's code too, and with an R known by names alone, nothing is marked; the same video
/// against the code's own recordings is marked (the control). The clip side (a title search's
/// track, a track without the code) is tested at the clip. Fails if the proof reads R, or if no
/// proof runs at all (the control).
#[tokio::test]
async fn only_the_routings_own_isrc_proves() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    imitated(&rig, &id, &holder()).await;
    assert_eq!(marked(&rig, &id), [VIDEO], "the control marks");

    // An R from another album, while the routing's own code files Help! 2015 too.
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    catalog_both(&rig);
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    let (built, _) = imitated_with_r(&rig, &id, &holder(), r_2009("GBAYE0601999")).await;
    assert!(gate_of(built).heard.is_none(), "dropped as before");
    assert!(
        marked(&rig, &id).is_empty(),
        "one of the code's own recordings is no other take"
    );
    assert_eq!(code_track_asks(&rig).await, 0, "proof 1 fails: no clip is asked");

    // An R known by names alone.
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    let names = HeardRecording {
        title: "Help!".into(),
        artist: "The Beatles".into(),
        isrcs: vec![HELP_CODE.into()],
        names_only: true,
        ..Default::default()
    };
    imitated_with_r(&rig, &id, &holder(), names).await;
    assert!(marked(&rig, &id).is_empty(), "an R by names never proves");
}

/// Proof 1 fails for a recording that carries the routing's code although MusicBrainz does not
/// file it there; proof 2 fails on "this song", "unclear", no clip and a clip `fpcalc` cannot
/// print: nothing is marked, nothing holds, and the heart goes by R alone with no next video. The
/// control (another take) marks. Fails without the proof (the control), without the code check, or
/// with any of these readings taken as a proof.
#[tokio::test]
async fn a_recording_carrying_the_code_or_a_clip_that_proves_nothing_never_marks_or_holds() {
    let carrying = answer(&[(HELP_2015, "Help!", "The Beatles", 139, 60, HELP_CODE)]);
    let cases: [(&str, String, &str, CodeClip, bool); 6] = [
        (
            "another take",
            take_answer(),
            "mrsrobinson-studio-240",
            CodeClip::Frozen("help-2009"),
            true,
        ),
        (
            "carrying the code",
            carrying,
            "mrsrobinson-studio-240",
            CodeClip::Frozen("help-2009"),
            false,
        ),
        (
            "this song",
            take_answer(),
            "help-2015-240",
            CodeClip::Frozen("help-2009"),
            false,
        ),
        (
            "unclear",
            take_answer(),
            "lovestory-tv-240",
            CodeClip::Frozen("lovestory-2008"),
            false,
        ),
        (
            "no clip",
            take_answer(),
            "mrsrobinson-studio-240",
            CodeClip::NoTrack,
            false,
        ),
        (
            "unprinted",
            take_answer(),
            "mrsrobinson-studio-240",
            CodeClip::Unprintable,
            false,
        ),
    ];
    for (case, acoust_id, heard, clip, marks) in cases {
        let rig = take_rig(&acoust_id, heard, clip).await;
        search_finds(&rig, &[]).await;
        let id = rig
            .rig
            .registry
            .register(help_known(Some(VIDEO), Some(HELP_CODE)));

        let (built, imitated) = imitated(&rig, &id, &holder()).await;

        assert!(waits(&built).is_none(), "{case}: never holds: {built:?}");
        assert!(gate_of(built).heard.is_none(), "{case}: the record is dropped");
        assert_eq!(imitated.tries, [VIDEO], "{case}");
        if marks {
            assert_eq!(marked(&rig, &id), [VIDEO], "{case}");
        } else {
            assert!(marked(&rig, &id).is_empty(), "{case}");
            assert_eq!(asked_at(&rig, "/search").await, 0, "{case}: no next video");
        }
    }
}

/// MusicBrainz not answering the routing's code holds the gate for it, its question named and
/// Octo's record kept on the hold, before any clip is asked; the resume reads the kept record
/// again, proves and marks. Fails without the hold (the record is dropped unproven).
#[tokio::test]
async fn a_busy_music_brainz_holds_with_the_record_and_its_resume_marks() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    rig.music_brainz().code_status(HELP_CODE, 503);
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));

    let (built, _first) = imitated_with_r(&rig, &id, &holder(), r_2009(HELP_CODE)).await;

    match &built {
        GateBuild::Hold {
            waiting_for: WaitingFor::MusicBrainz,
            question: Some(question),
            ..
        } => assert!(question.contains(HELP_CODE), "{question}"),
        other => panic!("held for MusicBrainz: {other:?}"),
    }
    let record = gate_of(built).heard.expect("Octo's record stays on the hold");
    assert!(record.server_made);
    assert_eq!(record.source.video_id(), Some(VIDEO));
    assert!(marked(&rig, &id).is_empty());
    assert_eq!(code_track_asks(&rig).await, 0, "no clip before proof 1");

    catalog_2009(&rig);
    let resumed = Holder {
        heard: Some(record),
        ..holder()
    };
    let (built, _) = imitated_with_r(&rig, &id, &resumed, r_2009(HELP_CODE)).await;

    assert!(waits(&built).is_none(), "{built:?}");
    assert_eq!(marked(&rig, &id), [VIDEO], "the resume proves and marks");
}

/// Deezer not answering for the ISRC clip holds the gate for Deezer with the clip's busy reading,
/// Octo's record kept on the hold; the resume reads the kept record again, proves and marks. Fails
/// without the hold (the record is dropped unproven).
#[tokio::test]
async fn a_busy_deezer_clip_holds_with_the_record_and_its_resume_marks() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    Mock::given(path(format!("/track/isrc:{HELP_CODE}")))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.shim)
        .await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));

    let (built, _first) = imitated(&rig, &id, &holder()).await;

    assert_eq!(
        waits(&built),
        Some((WaitingFor::Deezer, waiting_line(WaitingFor::Deezer).to_string()))
    );
    let gate = gate_of(built);
    assert_eq!(
        gate.reading,
        HeardReading::Clip(ClipReading::Busy(WaitingFor::Deezer))
    );
    let record = gate.heard.expect("Octo's record stays on the hold");
    assert_eq!(record.source.video_id(), Some(VIDEO));
    assert!(marked(&rig, &id).is_empty());

    let resumed = Holder {
        heard: Some(record),
        ..holder()
    };
    let (built, _) = imitated(&rig, &id, &resumed).await;

    assert!(waits(&built).is_none(), "{built:?}");
    assert_eq!(marked(&rig, &id), [VIDEO], "the resume proves and marks");
}

/// A person's choice of the video, an earlier choice holding the routing, and a person's real play
/// never run the proof, while the same video imitated for a routing nothing holds is marked (the
/// control). Fails if the proof runs for a guarded routing or a real play.
#[tokio::test]
async fn a_choice_an_earlier_choice_and_a_real_play_never_mark() {
    let control = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&control, &[]).await;
    let id = control
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    imitated(&control, &id, &holder()).await;
    assert_eq!(marked(&control, &id), [VIDEO], "the control marks");

    // A person's choice of the video: followed, as a play follows it.
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help_known(Some(NEXT), Some(HELP_CODE)));
    rig.rig
        .registry
        .choose_stream_video(
            &id,
            crate::services::soulseek::StreamChoice {
                video: VIDEO.into(),
                by: "brandon".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    let (built, _) = imitated(&rig, &id, &holder()).await;
    assert!(
        matches!(gate_of(built).reading, HeardReading::RBecame { .. }),
        "the choice is followed"
    );
    assert!(marked(&rig, &id).is_empty(), "a person's choice");
    assert_eq!(code_track_asks(&rig).await, 0);

    // An earlier choice still holds the routing.
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(SoulseekRouting {
        video_pick: SoulseekRouting::VIDEO_CHOSEN,
        ..help_known(Some(VIDEO), Some(HELP_CODE))
    });
    assert!(
        rig.rig.registry.pin_guarded(&routing_of(&rig, &id)),
        "an earlier choice holds the routing"
    );
    imitated(&rig, &id, &holder()).await;
    assert!(marked(&rig, &id).is_empty(), "an earlier choice");
    assert_eq!(code_track_asks(&rig).await, 0);

    // A person's real play of the video.
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    let played = HeardRecord {
        server_made: false,
        ..made_with(&rig, VIDEO, frozen_print("mrsrobinson-studio-240"), true, "take")
    };
    let built = rig
        .service
        .build_heart_gate(
            "soulseek",
            &id,
            "brandon",
            AcquisitionOrigin::Heart,
            Some(played),
            &mut ClipPrints::default(),
        )
        .await;
    assert!(
        gate_of(built).heard.is_some_and(|record| !record.server_made),
        "the real play is read as always"
    );
    assert!(marked(&rig, &id).is_empty(), "a real play");
    assert_eq!(code_track_asks(&rig).await, 0);
}

/// Once the pin is marked, the loop asks for the next video exactly once (the first imitation
/// took the pin as its start video, with no search); with nothing new found the heart goes by R
/// alone, no other video tried. Fails without the loop going on (nothing is searched) and with a
/// loop that asks again past nothing new.
#[tokio::test]
async fn the_loop_ends_when_nothing_new_is_found_after_a_mark() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[VIDEO]).await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));

    let (built, imitated) = imitated(&rig, &id, &holder()).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R alone, ready: {built:?}");
    };
    assert!(gate.heard.is_none());
    assert_eq!(marked(&rig, &id), [VIDEO]);
    assert_eq!(imitated.tries, [VIDEO], "no other video was found or tried");
    assert_eq!(
        video_searches(&rig).await,
        1,
        "the next video was asked for once, after the mark"
    );
}

/// A tried video an imitation answers again ends the loop; the video a first gone answer waited
/// on is read once more; a new video goes on. Fails without `comes_back` or with it sparing no
/// video.
#[test]
fn a_tried_video_coming_back_ends_the_loop() {
    let tries = vec![VIDEO.to_string()];
    assert!(comes_back(&tries, None, VIDEO), "a tried video comes back");
    assert!(
        !comes_back(&tries, Some(VIDEO), VIDEO),
        "the video a first gone answer waited on"
    );
    assert!(!comes_back(&tries, None, NEXT), "a new video");
}

/// The record of the routing's own pin, which the take already marks, is still kept as the
/// version the song plays and read again: it is dropped without proving it again (no clip is
/// asked), the take's change number stays, and the loop goes on past it to one search. Fails
/// without the already-marked skip (the clip is asked).
#[tokio::test]
async fn an_already_marked_video_never_runs_the_proof_again() {
    let rig = take_rig(
        &take_answer(),
        "mrsrobinson-studio-240",
        CodeClip::Frozen("help-2009"),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig
        .rig
        .registry
        .register(help_known(Some(VIDEO), Some(HELP_CODE)));
    assert!(rig.rig.registry.mark_take(&id, VIDEO, &[HELP_2009.to_string()]));
    let seq = rig.rig.registry.takes_for(&routing_of(&rig, &id)).seq;
    let made = Holder {
        heard: Some(made_with(
            &rig,
            VIDEO,
            frozen_print("mrsrobinson-studio-240"),
            true,
            "take",
        )),
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &made).await;

    assert!(gate_of(built).heard.is_none(), "dropped");
    assert_eq!(code_track_asks(&rig).await, 0, "never proven again");
    assert_eq!(rig.rig.registry.takes_for(&routing_of(&rig, &id)).seq, seq);
    assert_eq!(marked(&rig, &id), [VIDEO]);
    assert_eq!(imitated.tries, [VIDEO]);
    assert_eq!(video_searches(&rig).await, 1, "the loop went on past it");
}

/// Octo's record of the routing's own marked pin, still kept as the version the song plays and
/// read as one of the code's own recordings, unmarks the video first and then pins it where the
/// take marks the pin (another routing of the track), the video proven on the take. Fails without
/// unmarking (the video stays marked) or with the proven video tried before the unmark (a marked
/// video is never proven).
#[tokio::test]
async fn octos_record_unmarks_its_video_then_pins_it_where_the_take_marks_the_pin() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[]).await;
    rig.answers.answer("proven", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    let other = rig.rig.registry.register(help(Some(NEXT), Some(HELP_CODE)));
    let recordings = [HELP_2009.to_string()];
    assert!(rig.rig.registry.mark_take(&id, VIDEO, &recordings));
    assert!(rig.rig.registry.mark_take(&other, NEXT, &recordings));
    // The record knows the video's 139 s, so its own lookup answers with no stream.
    let made = Holder {
        heard: Some(made_help(&rig, print_items("help-2009", 240.0), "proven")),
        ..holder()
    };

    let (built, _) = imitated(&rig, &id, &made).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R stays: {built:?}");
    };
    assert!(
        matches!(gate.reading, HeardReading::RStays { .. }),
        "{:?}",
        gate.reading
    );
    assert_eq!(
        gate.heard.as_ref().and_then(|record| record.source.video_id()),
        Some(VIDEO)
    );
    let takes = rig.rig.registry.takes_for(&routing_of(&rig, &id));
    assert_eq!(takes.videos, [NEXT], "unmarked");
    assert_eq!(takes.proven.as_deref(), Some(VIDEO), "proven once unmarked");
    assert_eq!(
        routing_of(&rig, &other).you_tube_id.as_deref(),
        Some(VIDEO),
        "the marked pin replaced"
    );
    assert_eq!(routing_of(&rig, &id).you_tube_id.as_deref(), Some(VIDEO));
    assert_eq!(rig.answers.asked(), ["proven"], "the record's own lookup alone");
}

/// A person's real play of a marked video, read as one of the code's own recordings, unmarks it
/// by a re-read alone (no clip asked, the play's own lookup the only one) and proves no video for
/// the take, since only an imitation pins. Fails without unmarking.
#[tokio::test]
async fn a_real_play_unmarks_with_no_lookup() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    rig.answers.answer("played", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    assert!(rig.rig.registry.mark_take(&id, VIDEO, &[HELP_2009.to_string()]));
    // The play knows the video's 139 s, so its own lookup answers with no stream.
    let played = HeardRecord {
        server_made: false,
        ..made_help(&rig, print_items("help-2009", 240.0), "played")
    };

    let built = rig
        .service
        .build_heart_gate(
            "soulseek",
            &id,
            "brandon",
            AcquisitionOrigin::Heart,
            Some(played),
            &mut ClipPrints::default(),
        )
        .await;

    assert!(matches!(gate_of(built).reading, HeardReading::RStays { .. }));
    let takes = rig.rig.registry.takes_for(&routing_of(&rig, &id));
    assert!(takes.videos.is_empty(), "unmarked");
    assert_eq!(takes.proven, None, "a real play pins nothing");
    assert_eq!(code_track_asks(&rig).await, 0);
    assert_eq!(rig.answers.asked(), ["played"], "the play's own lookup alone");
}

/// A resumed heart whose first gone answer waited on its video reads that video once more,
/// although it is among the tries, and keeps its record: the loop's end on a tried video coming
/// back spares it. Fails when that end takes the waited-on video as a tried one (the record is
/// dropped and the heart goes by R alone).
#[tokio::test]
async fn a_resumed_gone_once_reads_its_waited_on_video_once_more() {
    let rig = gate_rig(GateSetup::default()).await;
    catalog_2009(&rig);
    search_finds(&rig, &[]).await;
    streams(&rig, VIDEO, "help-2009").await;
    rig.answers.answer("help-2009", &help_2009());
    let id = rig.rig.registry.register(help(Some(VIDEO), Some(HELP_CODE)));
    let resumed = Holder {
        imitation_video: Some(VIDEO.into()),
        imitation_tries: vec![VIDEO.into()],
        ..holder()
    };

    let (built, imitated) = imitated(&rig, &id, &resumed).await;

    let GateBuild::Ready(gate) = built else {
        panic!("R stays: {built:?}");
    };
    assert!(
        matches!(gate.reading, HeardReading::RStays { .. }),
        "{:?}",
        gate.reading
    );
    assert_eq!(
        gate.heard.as_ref().and_then(|record| record.source.video_id()),
        Some(VIDEO),
        "the waited-on video, read once more"
    );
    assert_eq!(imitated.tries, [VIDEO]);
    assert_eq!(
        asked_at(&rig, "/search").await,
        0,
        "no other video was looked for"
    );
    assert_eq!(rig.answers.asked(), ["help-2009"]);
}

#[tokio::test]
async fn keyless_heart_a_never_played_heart_is_ready_with_its_clip_fetched_once() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    on_deezer(&rig, "GBAYE0601477", "Help!", 139, "help-2009").await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, Some("GBAYE0601477")));

    let (first, _) = imitated(&rig, &id, &holder()).await;
    let (second, _) = imitated(&rig, &id, &holder()).await;

    assert!(waits(&first).is_none(), "ready, not held not yet proven");
    let gate = gate_of(first);
    assert!(matches!(gate.keyless_clip, KeylessClip::Found(_)));
    assert!(gate.heard.is_none());
    assert!(matches!(gate_of(second).keyless_clip, KeylessClip::Found(_)));
    let clip_gets = rig
        .shim
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|request| request.url.path().starts_with("/clip/"))
        .count();
    assert_eq!(clip_gets, 1, "the clip is fetched once for both builds");
}

#[tokio::test]
async fn keyless_heart_a_no_clip_song_with_no_recording_holds_for_an_account_and_a_play_fetches_nothing() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, None));

    let (heart, _) = imitated_as(&rig, &id, &holder(), AcquisitionOrigin::Heart).await;
    let (play, _) = imitated_as(&rig, &id, &holder(), AcquisitionOrigin::Play).await;

    assert_eq!(
        waits(&heart),
        Some((WaitingFor::NotYetProven, NEEDS_ACOUST_ID.to_string()))
    );
    assert_eq!(
        waits(&play).map(|(waiting, _)| waiting),
        Some(WaitingFor::NotYetProven),
        "a play whose gate holds fetches nothing"
    );
}

#[tokio::test]
async fn keyless_heart_a_clip_of_another_version_by_name_holds_when_r_has_no_recording() {
    let rig = gate_rig(GateSetup {
        acoust_id_off: true,
        music_brainz: false,
        ..Default::default()
    })
    .await;
    on_deezer(&rig, "GBAYE0601477", "Help! (Live)", 139, "help-2009").await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, Some("GBAYE0601477")));

    let (built, _) = imitated(&rig, &id, &holder()).await;

    assert_eq!(
        waits(&built),
        Some((WaitingFor::NotYetProven, NEEDS_ACOUST_ID.to_string()))
    );
}

#[tokio::test]
async fn keyless_heart_a_dropped_imitation_still_carries_the_clip() {
    let rig = keyless_rig().await;
    let (id, made) = made_walrus(&rig).await;
    channel(&rig, "Some Uploader").await;

    let (built, _) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none());
    let gate = gate_of(built);
    assert!(gate.heard.is_none(), "the take proved nothing and was dropped");
    assert!(
        matches!(gate.keyless_clip, KeylessClip::Found(_)),
        "{:?}",
        gate.keyless_clip
    );
}

#[tokio::test]
async fn keyless_heart_a_prefilled_clip_print_still_gives_found_facts() {
    let rig = keyless_rig_with_help().await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, Some(KEYLESS_ISRC)));
    let mut prints = ClipPrints {
        clip: Some(help_clip_print()),
        ..Default::default()
    };

    let (built, _, _) = rig
        .service
        .build_heart_gate_for(
            "soulseek",
            &id,
            &holder(),
            AcquisitionOrigin::Heart,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
        )
        .await;

    match gate_of(built).keyless_clip {
        KeylessClip::Found(found) => assert_eq!(found.title, "Help!"),
        other => panic!("expected a found clip, got {other:?}"),
    }
}

#[tokio::test]
async fn keyless_heart_an_unprintable_clip_holds_on_the_sound_line() {
    let rig = keyless_rig().await;
    synth_deezer(
        &rig,
        116,
        KEYLESS_ISRC,
        "Help!",
        139,
        "help-unprintable",
        b"x".to_vec(),
    )
    .await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, Some(KEYLESS_ISRC)));

    let (built, _) = imitated(&rig, &id, &holder()).await;

    assert_eq!(
        waits(&built),
        Some((ClipReading::UNPRINTED_WAITS_FOR, SOUND_NOT_READ.to_string()))
    );
}

#[tokio::test]
async fn keyless_heart_a_keyed_build_never_asks_for_a_clip_or_searches_versions() {
    let rig = gate_rig(GateSetup {
        music_brainz: false,
        ..Default::default()
    })
    .await;
    on_deezer(&rig, "GBAYE0601477", "Help!", 139, "help-2009").await;
    search_finds(&rig, &[]).await;
    let id = rig.rig.registry.register(help(None, Some("GBAYE0601477")));

    let (built, _) = imitated(&rig, &id, &holder()).await;

    assert!(matches!(gate_of(built).keyless_clip, KeylessClip::NotAsked));
    let requests = rig.shim.received_requests().await.unwrap_or_default();
    let version_searches = requests
        .iter()
        .filter(|request| {
            request.url.path() == "/search" && request.url.query().is_some_and(|q| q.contains("limit"))
        })
        .count();
    assert_eq!(version_searches, 0, "no version search while keyed");
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path().starts_with("/clip/"))
            .count(),
        0,
        "no clip fetch for a keyed gate"
    );
}

#[tokio::test]
async fn keyless_heart_a_take_that_sounds_like_a_version_is_dropped() {
    let rig = keyless_rig().await;
    let (id, made) = made_synthetic_help(&rig).await;
    synth_versions(
        &rig,
        &[(201, "Help! (Instrumental)", flipped(&help_song(), 0.01))],
    )
    .await;
    channel(&rig, "The Beatles - Topic").await;

    let (built, _) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none());
    let gate = gate_of(built);
    assert!(gate.heard.is_none(), "the take is dropped, not landed");
    assert!(matches!(gate.reading, HeardReading::NotHeard));
}

#[tokio::test]
async fn keyless_heart_a_take_no_version_is_nearer_than_the_song_is_kept() {
    let rig = keyless_rig().await;
    let (id, made) = made_synthetic_help(&rig).await;
    synth_versions(&rig, &[(201, "Help! (Instrumental)", flipped(&help_song(), 0.3))]).await;
    channel(&rig, "The Beatles - Topic").await;

    let (built, _) = imitated(&rig, &id, &made).await;

    assert!(waits(&built).is_none());
    let gate = gate_of(built);
    assert!(gate.heard.is_some(), "the take is the song and stays");
    assert!(matches!(gate.reading, HeardReading::Clip(ClipReading::ThisSong)));
}
