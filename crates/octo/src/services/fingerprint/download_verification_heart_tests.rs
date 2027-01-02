//! The heart gate built in Octo: what the heard audio's own answer says of R, the clip check in its
//! place, holds before any source runs, a backed-off AcoustID never waited out, a family request
//! that never holds, the context pick, and a held lookup asked again at the limiter's pace.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use octo_core::fingerprint::acoust_id_client::parse_answer;
use octo_core::fingerprint::heart_release::{CatalogAlbum, CatalogAlbumHit, CatalogTrack};
use octo_core::settings::{AppSettings, SoulseekSettings};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use parking_lot::Mutex;
use url::Url;
use wiremock::matchers::{any, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::services::common::{HeldAcquisition, HeldKind};
use crate::services::fingerprint::acoust_id_rate_limit_handler::AcoustIdRateLimitHandler;
use crate::services::fingerprint::acoust_id_rate_limiter::{AcoustIdRateLimiter, BusyKind, CallEnd, KeyLane};
use crate::services::fingerprint::music_brainz_client::MusicBrainzClient;
use crate::services::metadata::deezer_metadata_service::{DeezerAsked, DeezerMetadataService};
use crate::services::metadata::deezer_rate_limit_handler::DeezerRateLimitHandler;
use crate::services::metadata::deezer_rate_limiter::DeezerRateLimiter;
use crate::services::prefetch::heard_samples::HeardPrints;
use crate::services::prefetch::heard_samples::tests::{Rig, rig_in, song_bytes};
use crate::services::you_tube::YouTubeResolver;

const OCTO_KEY: &str = "octo-key";
const VIDEO: &str = "AAAAAAAAAA1";
const HELP_2009: &str = "4416d38e-0f68-4c75-93b9-c1a793fccb49";
const HELP_2015: &str = "01b6e4de-ff48-4ec0-862e-cd623c924d7b";

/// Deezer, never asked by these tests' identities.
struct NoCatalog;

#[async_trait]
impl CatalogQuestions for NoCatalog {
    async fn album_search(&self, _: &str, _: &str, _: Lane) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        DeezerAsked::NoData
    }

    async fn album(&self, _: &str, _: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        DeezerAsked::NoData
    }
}

struct Heart {
    service: Arc<DownloadVerificationService>,
    rig: Rig,
    holds: Arc<SoulseekHoldStore>,
    /// AcoustID.
    acoust_id: MockServer,
    /// The shim and Deezer.
    _shim: MockServer,
    _deezer: MockServer,
    limiter: Arc<AcoustIdRateLimiter>,
    settings: Arc<SettingsStore>,
    _dir: tempfile::TempDir,
}

/// The gate's service over Octo's own AcoustID key at `acoust_id`, the limiter's person gap
/// starting at `person`, MusicBrainz at `music_brainz` when given, and a Deezer that has no data.
async fn heart(person: Duration, music_brainz: Option<Arc<MusicBrainzClient>>) -> Heart {
    let acoust_id = MockServer::start().await;
    let shim = MockServer::start().await;
    let deezer = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"error":{"type":"DataException","message":"no data","code":800}}"#,
            "application/json",
        ))
        .mount(&deezer)
        .await;
    let dir = tempfile::tempdir().expect("a temp dir");
    let holds = Arc::new(SoulseekHoldStore::new(None::<PathBuf>));
    let rig = rig_in(dir.path(), &shim.uri(), holds.clone(), 16, 64 << 20);
    let settings = Arc::new(SettingsStore::for_tests(AppSettings {
        soulseek: SoulseekSettings {
            acoust_id_timeout_seconds: 2,
            ..Default::default()
        },
        ..Default::default()
    }));
    let limiter =
        Arc::new(AcoustIdRateLimiter::with_gaps(person, Duration::from_secs(20)).with_jitter(|| 1.0));
    let base = Url::parse(&format!("{}/", acoust_id.uri())).expect("parses");
    let client = Arc::new(AcoustIdClient::with_built_in_key(
        Arc::new(AcoustIdRateLimitHandler::with_base_url(limiter.clone(), base)),
        settings.clone(),
        Some(OCTO_KEY),
    ));
    let service = Arc::new(DownloadVerificationService::new(
        Arc::new(AudioFingerprinter::new()),
        client,
        settings.clone(),
        music_brainz,
        None,
    ));
    let clip = CatalogClip::new(
        Arc::new(DeezerMetadataService::with_base_url(
            Arc::new(DeezerRateLimitHandler::new(Arc::new(DeezerRateLimiter::new()))),
            settings.clone(),
            deezer.uri(),
        )),
        rig.samples.clone(),
        Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri()))),
    );
    service.use_heart(HeartParts {
        registry: rig.registry.clone(),
        samples: rig.samples.clone(),
        master: Arc::new(HeardMasterCheck::new(rig.samples.clone())),
        clip: Arc::new(clip),
        catalog: Arc::new(NoCatalog),
        holds: holds.clone(),
        rejected: Arc::new(RejectedPeerRegistry::in_memory()),
        picker: crate::services::soulseek::song_video_pick::VideoPicker::new(
            Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri()))),
            rig.registry.clone(),
            Some(rig.samples.clone()),
            Arc::new(RejectedPeerRegistry::in_memory()),
        ),
        copies: rig.copies.clone(),
        lane: Arc::new(crate::services::fingerprint::imitation_play::ImitationLane::new()),
        checked: Arc::new(crate::services::fingerprint::checked_videos::CheckedVideos::for_tests()),
    });
    Heart {
        service,
        rig,
        holds,
        acoust_id,
        _shim: shim,
        _deezer: deezer,
        limiter,
        settings,
        _dir: dir,
    }
}

fn help(duration: Option<i32>) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("The Beatles".into()),
        title: Some("Help!".into()),
        duration,
        you_tube_id: Some(VIDEO.into()),
        ..Default::default()
    }
}

/// `user` heard `VIDEO`, whose whole print is stored.
fn heard_help(heart: &Heart, reaches_end: bool) -> HeardRecord {
    let source = HeardSource::Video {
        id: VIDEO.into(),
        size: Some(1000),
        content_type: "audio/mp4".into(),
        itag: None,
    };
    let sample_id = sample_id_of(&source);
    heart.rig.samples.store(
        &sample_id,
        &HeardPrints {
            raw: (0..1200u32).collect(),
            compressed: "AQADheard".into(),
            seconds: 139,
            whole: true,
            reaches_end,
        },
        Some(VIDEO),
    );
    HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: Some(sample_id),
        seconds: None,
        server_made: false,
    }
}

/// `user` played `VIDEO`, whose whole print is stored, and the play's stream answer said the
/// video runs 139 s, which the record keeps.
fn played_help(heart: &Heart) -> HeardRecord {
    HeardRecord {
        seconds: Some(139),
        ..heard_help(heart, false)
    }
}

async fn acoust_id_answers(heart: &Heart, answer: ResponseTemplate) {
    Mock::given(path("/v2/lookup"))
        .respond_with(answer)
        .mount(&heart.acoust_id)
        .await;
}

fn ok(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(body)
}

async fn lookups(heart: &Heart) -> usize {
    heart
        .acoust_id
        .received_requests()
        .await
        .unwrap_or_default()
        .len()
}

async fn build(heart: &Heart, id: &str, origin: AcquisitionOrigin, heard: Option<HeardRecord>) -> GateBuild {
    heart
        .service
        .build_heart_gate(
            "soulseek",
            id,
            "brandon",
            origin,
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

/// While the person gap is backed off by a busy answer, a heart whose heard lookup's turn is not
/// free at once holds for AcoustID at once, waiting nothing out and sending nothing more.
#[tokio::test]
async fn a_heart_behind_a_backed_off_person_gap_holds_at_once() {
    let heart = heart(AcoustIdRateLimiter::PERSON_GAP, None).await;
    acoust_id_answers(&heart, ResponseTemplate::new(503)).await;
    let id = heart.rig.registry.register(help(Some(139)));
    let record = played_help(&heart);
    // Another heart's lookup met a busy AcoustID: the person gap doubled to 4 s.
    let first = build(&heart, &id, AcquisitionOrigin::Heart, Some(record.clone())).await;
    assert_eq!(
        waits(&first),
        Some((WaitingFor::AcoustId, HEARD_LOOKUP_BUSY.to_string()))
    );
    assert!(heart.limiter.backing_off(KeyLane::BuiltIn, LookupClass::Heart));
    assert_eq!(lookups(&heart).await, 1);

    let started = std::time::Instant::now();
    let second = build(&heart, &id, AcquisitionOrigin::Heart, Some(record)).await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited {:?}",
        started.elapsed()
    );
    assert_eq!(
        waits(&second),
        Some((WaitingFor::AcoustId, HEARD_LOOKUP_BUSY.to_string()))
    );
    assert_eq!(lookups(&heart).await, 1, "nothing more was sent");
}

/// At the starting gap a heart's heard lookup waits its turn inline, and its answer settles the
/// gate.
#[tokio::test]
async fn at_the_starting_gap_a_hearts_lookup_waits_its_turn() {
    let heart = heart(Duration::from_millis(300), None).await;
    acoust_id_answers(&heart, ok(r#"{"status":"ok","results":[]}"#)).await;
    let id = heart.rig.registry.register(help(Some(139)));
    let record = played_help(&heart);
    let first = build(&heart, &id, AcquisitionOrigin::Heart, Some(record.clone())).await;
    assert_eq!(waits(&first), None);
    let started = std::time::Instant::now();
    let second = build(&heart, &id, AcquisitionOrigin::Heart, Some(record)).await;
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "it waited its turn"
    );
    assert_eq!(gate_of(second).reading, HeardReading::OnlyHeardOrMaster);
    assert_eq!(lookups(&heart).await, 2);
}

/// A heart on a SoundCloud or Bandcamp row never imitates a YouTube video: its pinned stream_ref
/// is not a video id, so the gate must not wait for a gone answer from the shim.
#[tokio::test]
async fn a_stream_ref_heart_does_not_imitate_a_youtube_video() {
    let heart = heart(Duration::from_millis(10), None).await;
    let mut routing = help(Some(139));
    routing.you_tube_id = None;
    routing.stream_ref = Some("sc:123".into());
    let id = heart.rig.registry.register(routing);
    let known_r = HeardRecording {
        names_only: true,
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    };
    let built = heart
        .service
        .build_heart_gate_with(
            "soulseek",
            &id,
            "brandon",
            AcquisitionOrigin::Heart,
            None,
            &mut ClipPrints::default(),
            Some(known_r),
            Some(139),
        )
        .await;
    assert_eq!(waits(&built), None);
    let gate = gate_of(built);
    assert_eq!(gate.r.as_ref().map(|r| r.names_only), Some(true));
    assert_eq!(gate.heard, None);
    assert!(
        heart
            ._shim
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "no YouTube request for a stream_ref heart"
    );
}

/// A family request never holds: with MusicBrainz busy it goes on with the routing's names alone,
/// where a heart holds for MusicBrainz naming the question.
#[tokio::test]
async fn a_family_request_never_holds_for_music_brainz() {
    let music_brainz_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&music_brainz_server)
        .await;
    let base = Url::parse(&format!("{}/ws/2/", music_brainz_server.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let music_brainz =
        Arc::new(MusicBrainzClient::with_base_url(base).with_pace(quick, Duration::from_millis(200), quick));
    let heart = heart(Duration::from_millis(10), Some(music_brainz)).await;
    let id = heart.rig.registry.register(SoulseekRouting {
        isrc: Some("GBAYE0601465".into()),
        ..help(Some(139))
    });
    let request = build(&heart, &id, AcquisitionOrigin::Request, None).await;
    let GateBuild::Ready(gate) = request else {
        panic!("a request held: {request:?}");
    };
    let r = gate.r.expect("the routing's names");
    assert!(r.ids.is_empty());
    assert_eq!(r.title, "Help!");
    assert!(r.names_only, "checked by the routing's names alone");

    let held = build(&heart, &id, AcquisitionOrigin::Heart, None).await;
    match held {
        GateBuild::Hold {
            waiting_for: WaitingFor::MusicBrainz,
            question: Some(question),
            ..
        } => assert!(question.contains("GBAYE0601465"), "{question}"),
        other => panic!("a heart did not hold for MusicBrainz: {other:?}"),
    }
}

/// The heard answer names another song by another artist: its video is refused for the song, the
/// heart keeps nothing, and with no catalog R to try it holds "not yet proven" with its line.
#[tokio::test]
async fn a_heard_answer_of_another_song_refuses_the_video_and_holds() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(
        &heart,
        ok(r#"{"status":"ok","results":[{"id":"fp","score":0.97,"recordings":[
            {"id":"wonderwall","title":"Wonderwall","artists":[{"id":"oasis","name":"Oasis"}],"duration":258,"sources":900},
            {"id":"help","title":"Help!","artists":[{"id":"beatles","name":"The Beatles"}],"duration":139,"sources":20}]}]}"#),
    )
    .await;
    let id = heart.rig.registry.register(help(Some(139)));
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(played_help(&heart))).await;
    assert_eq!(
        waits(&built),
        Some((WaitingFor::NotYetProven, ANOTHER_SONG_PLAYED.to_string()))
    );
    assert_eq!(gate_of(built).reading, HeardReading::AnotherSong);
    let routing = heart
        .rig
        .registry
        .resolve_song(&id, false)
        .expect("registered")
        .snapshot();
    assert!(
        routing.refuses_video(VIDEO),
        "the song's next play gets another video"
    );
}

/// The stream stood in with another version of the song that AcoustID names alone: R becomes it.
#[tokio::test]
async fn the_recording_that_played_becomes_r() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(
        &heart,
        ok(r#"{"status":"ok","results":[{"id":"fp","score":0.97,"recordings":[
            {"id":"help-2015","title":"Help!","artists":[{"id":"beatles","name":"The Beatles"}],"duration":139,"sources":40,"isrcs":["GBUM71505900"]}]}]}"#),
    )
    .await;
    let id = heart.rig.registry.register(help(Some(139)));
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(played_help(&heart))).await;
    let GateBuild::Ready(gate) = built else {
        panic!("held: {built:?}");
    };
    let r = gate.r.expect("R");
    assert_eq!(r.ids, ["help-2015"]);
    assert_eq!(r.isrcs, ["GBUM71505900"]);
    assert_eq!(
        gate.reading,
        HeardReading::RBecame {
            tag: Some("help-2015".into())
        }
    );
}

/// A heard sample AcoustID answers with code 3 cannot be read by its sound: the catalog's clip
/// decides instead, and with no clip the heart holds as AcoustID being off does, offering Keep
/// anyway, but saying what is true with AcoustID on: Octo could not tell what played. The same
/// request is never sent again.
#[tokio::test]
async fn a_heard_sample_answered_with_code_3_runs_the_clip_check() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(
        &heart,
        ok(r#"{"status":"error","error":{"code":3,"message":"invalid fingerprint"}}"#),
    )
    .await;
    let id = heart.rig.registry.register(help(Some(139)));
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(played_help(&heart))).await;
    assert_eq!(
        waits(&built),
        Some((WaitingFor::AcoustIdOff, COULD_NOT_TELL.to_string()))
    );
    assert_eq!(gate_of(built).reading, HeardReading::Clip(ClipReading::NoClip));
    assert_eq!(lookups(&heart).await, 1);
}

/// The hold's line says AcoustID is off by whether AcoustID can be used when the hold is made,
/// never by one lookup's outcome: a code 3 that came back as AcoustID was switched off says off.
#[tokio::test]
async fn the_off_line_reads_whether_acoustid_can_be_used_now() {
    struct OffWhileAnswering(Arc<SettingsStore>);
    impl wiremock::Respond for OffWhileAnswering {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            let mut off = (*self.0.current()).clone();
            off.soulseek.acoust_id_api_key = "off".into();
            self.0.set(off);
            ResponseTemplate::new(400)
                .set_body_string(r#"{"status":"error","error":{"code":3,"message":"invalid fingerprint"}}"#)
        }
    }
    let heart = heart(Duration::from_millis(10), None).await;
    Mock::given(path("/v2/lookup"))
        .respond_with(OffWhileAnswering(heart.settings.clone()))
        .mount(&heart.acoust_id)
        .await;
    let id = heart.rig.registry.register(help(Some(139)));
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(played_help(&heart))).await;
    assert_eq!(
        waits(&built),
        None,
        "keyless heard build is ready once AcoustID switches off"
    );
    let gate = gate_of(built);
    assert_eq!(gate.reading, HeardReading::Clip(ClipReading::NoClip));
    assert_eq!(gate.keyless_clip, KeylessClip::NoClip);
}

/// AcoustID on, and its heard answer names another song too faintly to believe (one submission):
/// the catalog's clip decides, and with no clip the heart holds with Keep anyway, saying Octo
/// could not tell what played, never that AcoustID is off.
#[tokio::test]
async fn a_faint_other_song_the_clip_cannot_settle_holds_saying_octo_could_not_tell() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(
        &heart,
        ok(r#"{"status":"ok","results":[{"id":"fp","score":0.97,"recordings":[
            {"id":"wonderwall","title":"Wonderwall","artists":[{"id":"oasis","name":"Oasis"}],"duration":258,"sources":1}]}]}"#),
    )
    .await;
    let id = heart.rig.registry.register(help(Some(139)));
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(played_help(&heart))).await;
    assert_eq!(
        waits(&built),
        Some((WaitingFor::AcoustIdOff, COULD_NOT_TELL.to_string()))
    );
    assert_eq!(gate_of(built).reading, HeardReading::Clip(ClipReading::NoClip));
}

/// A heard lookup is never sent with a guessed or zero length: with no length known and a stored
/// print that did not reach the song's end, the heard audio itself is printed whole once, and the
/// lookup is sent with that audio's own length (the whole print kept for the catalog's clip).
#[tokio::test]
async fn a_heard_lookup_is_never_sent_with_a_zero_length() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(&heart, ok(r#"{"status":"ok","results":[]}"#)).await;
    Mock::given(path("/stream"))
        .and(query_param("fresh", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(song_bytes(300.0, 7), "audio/mp4"),
        )
        .mount(&heart._shim)
        .await;
    let id = heart.rig.registry.register(help(None));
    let mut prints = ClipPrints::default();
    let built = heart
        .service
        .build_heart_gate(
            "soulseek",
            &id,
            "brandon",
            AcquisitionOrigin::Heart,
            Some(heard_help(&heart, false)),
            &mut prints,
        )
        .await;
    let sent = heart.acoust_id.received_requests().await.unwrap_or_default();
    assert_eq!(sent.len(), 1);
    let body = String::from_utf8_lossy(&sent[0].body).to_string();
    assert!(body.contains("duration=300"), "{body}");
    assert!(!body.contains("duration=0"), "{body}");
    assert!(
        prints.whole_heard.is_some(),
        "the whole print serves the clip too"
    );
    assert_eq!(gate_of(built).reading, HeardReading::OnlyHeardOrMaster);
}

/// A print that reached the song's end gives the length a lookup sends when the routing has none.
#[tokio::test]
async fn a_print_that_reached_the_end_gives_the_length() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(&heart, ok(r#"{"status":"ok","results":[]}"#)).await;
    let id = heart.rig.registry.register(help(None));
    build(
        &heart,
        &id,
        AcquisitionOrigin::Heart,
        Some(heard_help(&heart, true)),
    )
    .await;
    let sent = heart.acoust_id.received_requests().await.unwrap_or_default();
    assert_eq!(sent.len(), 1);
    assert!(String::from_utf8_lossy(&sent[0].body).contains("duration=139"));
}

/// A heart that heard a 465 s video of a song whose catalog track runs 526 s sends AcoustID the
/// 465 s it heard, and its gate keeps the heard length apart from the catalog's expectation.
#[tokio::test]
async fn a_heard_lookup_sends_the_heard_length_and_the_gate_expects_the_catalogs() {
    use octo_core::fingerprint::heart_gate::ExpectedSeconds;
    use octo_core::soulseek::catalog_length::CatalogSource;
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(&heart, ok(r#"{"status":"ok","results":[]}"#)).await;
    let id = heart.rig.registry.register(help(None));
    heart
        .rig
        .registry
        .remember_catalog(&id, Some(526), CatalogSource::Deezer);
    let record = HeardRecord {
        seconds: Some(465),
        ..heard_help(&heart, false)
    };
    let built = build(&heart, &id, AcquisitionOrigin::Heart, Some(record)).await;
    let sent = heart.acoust_id.received_requests().await.unwrap_or_default();
    assert_eq!(sent.len(), 1);
    assert!(String::from_utf8_lossy(&sent[0].body).contains("duration=465"));
    let gate = gate_of(built);
    assert_eq!(gate.heard_seconds, Some(465));
    assert_eq!(gate.expected_seconds, ExpectedSeconds::Some(526));
}

/// A heart never played whose song names no recording and that YouTube has no video of never ends:
/// it holds "not yet proven" with the line that says so, waiting for a video or a play.
#[tokio::test]
async fn a_heart_never_played_with_no_video_and_no_recording_holds_until_a_play() {
    let heart = heart(Duration::from_millis(10), None).await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"tracks":[]}"#, "application/json"))
        .mount(&heart._shim)
        .await;
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(404).set_body_raw(r#"{"error":"no_hit"}"#, "application/json"))
        .mount(&heart._shim)
        .await;
    let id = heart.rig.registry.register(SoulseekRouting {
        you_tube_id: None,
        ..help(Some(139))
    });
    let built = build(&heart, &id, AcquisitionOrigin::Heart, None).await;
    assert_eq!(
        waits(&built),
        Some((
            WaitingFor::NotYetProven,
            crate::services::common::heart_acquisition_coordinator::NO_VIDEO_YET.to_string()
        ))
    );
    let gate = gate_of(built);
    assert_eq!(gate.reading, HeardReading::NotHeard);
    assert!(gate.heard.is_none());
    assert_eq!(lookups(&heart).await, 0, "nothing was heard to look up");
}

/// A play is built as its own gate and judged by A1 alone when nothing played; an import's gate
/// carries R and no heard reading.
#[tokio::test]
async fn plays_and_imports_get_their_own_gates() {
    let heart = heart(Duration::from_millis(10), None).await;
    let id = heart.rig.registry.register(help(Some(139)));
    for origin in [AcquisitionOrigin::Play, AcquisitionOrigin::Import] {
        let GateBuild::Ready(gate) = build(&heart, &id, origin, None).await else {
            panic!("{origin:?} held");
        };
        assert_eq!(gate.reading, HeardReading::NotHeard);
        assert_eq!(gate.origin, origin);
        assert_eq!(gate.r.expect("R").title, "Help!");
    }
    assert_eq!(lookups(&heart).await, 0);
}

/// An unreachable AcoustID holds the heart; filed, its held lookup is asked again at the lane's
/// pace, and that resumes the hold.
#[tokio::test]
async fn an_unreachable_acoust_id_holds_and_is_asked_again_at_the_limiters_pace() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(&heart, ResponseTemplate::new(503)).await;
    let resumed: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = resumed.clone();
    heart
        .service
        .on_resume(Arc::new(move |key: &str| seen.lock().push(key.to_string())));
    let id = heart.rig.registry.register(help(Some(139)));
    let holder = Holder {
        user: "brandon".into(),
        heard: Some(played_help(&heart)),
        ..Default::default()
    };
    let gates: &dyn HeartGates = heart.service.as_ref();
    let start = gates
        .build("soulseek", &id, &holder, AcquisitionOrigin::Heart)
        .await;
    assert!(matches!(
        start,
        GateStart::Hold {
            waiting_for: WaitingFor::AcoustId,
            ..
        }
    ));
    let record = heart.holds.hold(HeldAcquisition {
        kind: HeldKind::Track,
        provider: "soulseek".into(),
        external_id: id.clone(),
        requested_by: Some("brandon".into()),
        held_since_utc: Utc::now(),
        origin: Some(AcquisitionOrigin::Heart),
        waiting_for: Some(WaitingFor::AcoustId),
        holders: vec![holder],
        ..Default::default()
    });
    gates.on_filed(&record, "brandon");
    let key = record.key();
    for _ in 0..200 {
        if resumed.lock().contains(&key) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*resumed.lock(), [key]);
}

fn answer(name: &str) -> AcoustIdAnswer {
    let text = std::fs::read_to_string(
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../octo-core/tests/fixtures/heart_album/gate/answers"
        ))
        .join(name),
    )
    .expect("the frozen answer");
    let root: serde_json::Value = serde_json::from_str(&text).expect("json");
    parse_answer(&root["answer"]).expect("reads").expect("status ok")
}

fn r_of_mix(id: &str, isrc: &str) -> HeardRecording {
    HeardRecording {
        ids: vec![id.into()],
        duplicates: vec![id.into()],
        isrcs: vec![isrc.into()],
        title: "Help!".into(),
        artist: "The Beatles".into(),
        ..Default::default()
    }
}

fn help_song() -> HeartSong {
    HeartSong {
        artist: "The Beatles".into(),
        title: "Help!".into(),
        ..Default::default()
    }
}

/// Contexts that disagree on the ISRC give their overlap with no heard answer, and with the heard
/// 2015 Help! answer too (led by the 2009 recording, it reads clear against neither); contexts
/// that agree give the first.
#[test]
fn contexts_that_disagree_give_their_overlap_unless_the_answer_reads_clear_for_one() {
    let min = 0.85;
    let candidates = || {
        vec![
            r_of_mix(HELP_2009, "GBAYE0601465"),
            r_of_mix(HELP_2015, "GBUM71505900"),
        ]
    };
    let none = settle_candidates(&help_song(), candidates(), None, min);
    assert!(none.ids.is_empty(), "{:?}", none.ids);
    assert_eq!(none.isrcs, ["GBAYE0601465", "GBUM71505900"]);
    let heard_2015 = AcoustIdOutcome::Answered(answer("help-2015-240.json"));
    let overlap = settle_candidates(&help_song(), candidates(), Some(&heard_2015), min);
    assert!(
        overlap.ids.is_empty(),
        "never the 2009 context: {:?}",
        overlap.ids
    );

    let clear_2009 = AcoustIdOutcome::Answered(answer("constructed-clear-2009-120.json"));
    let picked = settle_candidates(&help_song(), candidates(), Some(&clear_2009), min);
    assert_eq!(picked.ids, [HELP_2009]);

    let agreeing = vec![
        r_of_mix(HELP_2009, "GBAYE0601465"),
        r_of_mix("other", "GBAYE0601465"),
    ];
    assert_eq!(
        settle_candidates(&help_song(), agreeing, None, min).ids,
        [HELP_2009]
    );
}

/// R names its listened catalog track's length: an identity's R carries it, an overlap keeps it
/// only when every candidate's fits the first's, and two people heard from two albums whose
/// tracks run 524 s and 530 s each get their own expectation, the download the first gate's.
#[tokio::test]
async fn each_gate_expects_its_own_catalog_tracks_length() {
    use crate::services::common::expected_length::{DownloadAsk, ExpectedOutcome, after_r, expected_for};
    use octo_core::fingerprint::heart_gate::ExpectedSeconds;
    use octo_core::fingerprint::heart_release::catalog_track_seconds;

    let song = HeartSong {
        disc: Some(1),
        position: Some(2),
        ..help_song()
    };
    let track = |position: u32, seconds: u32| CatalogTrack {
        id: format!("t{position}"),
        title: "Help!".into(),
        disc: Some(1),
        position: Some(position),
        isrc: String::new(),
        seconds,
        explicit: None,
    };
    assert_eq!(
        catalog_track_seconds(&song, &[track(1, 300), track(2, 524)]),
        Some(524)
    );
    assert_eq!(
        catalog_track_seconds(&song, &[track(2, 0)]),
        None,
        "no length above zero"
    );
    assert_eq!(
        catalog_track_seconds(&help_song(), &[track(2, 524)]),
        None,
        "no place"
    );

    let identity = |seconds: u32| HeardIdentity {
        recordings: vec![HELP_2009.into()],
        recordings_uncapped: vec![HELP_2009.into()],
        catalog_seconds: Some(seconds),
        ..Default::default()
    };
    let (a, b) = (r_of(&song, &identity(524)), r_of(&song, &identity(530)));
    assert_eq!((a.catalog_seconds, b.catalog_seconds), (Some(524), Some(530)));
    assert_eq!(
        overlap(&song, &[a.clone(), b.clone()]).catalog_seconds,
        Some(524),
        "they fit"
    );
    let far = r_of(&song, &identity(600));
    assert_eq!(
        overlap(&song, &[a.clone(), far]).catalog_seconds,
        None,
        "they do not fit"
    );

    // Each person's gate keeps its own R's length; the download takes the first gate's.
    let routing = help(Some(465));
    let gate = |user: &str, r: &HeardRecording| HeartGate {
        user: user.into(),
        origin: AcquisitionOrigin::Heart,
        r: Some(r.clone()),
        heard: None,
        heard_seconds: None,
        expected_seconds: after_r(&routing, ExpectedOutcome::None, r.catalog_seconds).stored(),
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::NotHeard,
    };
    let gates = vec![gate("ann", &a), gate("bob", &b)];
    assert_eq!(gates[0].expected_seconds, ExpectedSeconds::Some(524));
    assert_eq!(gates[1].expected_seconds, ExpectedSeconds::Some(530));
    let waits = DownloadAsk {
        may_wait: true,
        ..Default::default()
    };
    assert_eq!(
        expected_for(waits, &gates, Some(&routing), None).await,
        ExpectedOutcome::Value(524)
    );
}

fn context(user: &str, album: &str, listed: i64, played: Option<i64>) -> AlbumContext {
    let at = |seconds: i64| chrono::DateTime::from_timestamp(seconds, 0).expect("a time");
    AlbumContext {
        user: user.into(),
        catalog_album_id: album.into(),
        listed_at: at(listed),
        played_at: played.map(at),
        ..Default::default()
    }
}

/// List A, list B sharing the song, play from A, heart: A. A person's own most recent listed
/// context comes next, and with none of their own every context, each album once.
#[test]
fn the_context_a_heart_reads_is_the_persons_most_recent_played_then_listed() {
    let contexts = vec![
        context("brandon", "A", 100, Some(150)),
        context("brandon", "B", 200, None),
        context("anna", "C", 300, Some(310)),
    ];
    let picked = pick_contexts(&contexts, "Brandon");
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].catalog_album_id, "A");
    let listed_only = vec![
        context("brandon", "A", 100, None),
        context("brandon", "B", 200, None),
    ];
    assert_eq!(pick_contexts(&listed_only, "brandon")[0].catalog_album_id, "B");
    let others = pick_contexts(&contexts, "carol");
    let albums: Vec<&str> = others.iter().map(|c| c.catalog_album_id.as_str()).collect();
    assert_eq!(albums, ["A", "B", "C"]);
}

/// A release's kind ranks a context: an album (a soundtrack or a live album too) first, a single
/// or an EP next, then a compilation, then anything else.
#[test]
fn a_contexts_release_ranks_by_its_kind() {
    let group = |primary: &str, secondary: &[&str]| GroupFacts {
        primary_type: primary.into(),
        secondary_types: secondary.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    assert_eq!(kind_of_group(&group("Album", &[])), 0);
    assert_eq!(kind_of_group(&group("Album", &["Soundtrack"])), 0);
    assert_eq!(kind_of_group(&group("Single", &[])), 1);
    assert_eq!(kind_of_group(&group("Album", &["Compilation"])), 2);
    assert_eq!(kind_of_group(&group("Album", &["Remix"])), 3);
}

/// A gate accepting a file as heard writes no recording id and no name from the match; one
/// accepting it by its sound writes the recording it proved.
#[test]
fn a_kept_files_verdict_claims_only_what_the_sound_proved() {
    let gate = HeartGate {
        user: "brandon".into(),
        origin: AcquisitionOrigin::Heart,
        r: None,
        heard: Some(HeardRecord {
            heard_at: Utc::now(),
            source: HeardSource::Video {
                id: VIDEO.into(),
                size: Some(1),
                content_type: "audio/mp4".into(),
                itag: None,
            },
            sample_id: None,
            seconds: None,
            server_made: false,
        }),
        heard_seconds: None,
        expected_seconds: ExpectedSeconds::NotComputed,
        legacy_heard_seconds: None,
        keyless_clip: octo_core::fingerprint::keyless::KeylessClip::NotAsked,
        reading: HeardReading::OnlyHeardOrMaster,
    };
    let shipped = VerificationResult {
        verdict: VerificationVerdict::Confirmed,
        recording_id: Some("2009".into()),
        matched_title: Some("Help!".into()),
        tags_authoritative: true,
        ..Default::default()
    };
    let as_heard = DownloadVerificationService::kept_verification(
        &HeartCheck {
            verdict: GateVerdict::Accept {
                by: octo_core::fingerprint::heart_gate::Acceptance::HeardMaster,
                tags: TagClaim::AsHeard,
            },
            reading: None,
            verification: shipped.clone(),
        },
        &gate,
    );
    assert_eq!(as_heard.recording_id, None);
    assert!(!as_heard.tags_authoritative);
    assert_eq!(as_heard.proof, RecordingProof::as_heard(Some(VIDEO.into())));
    let mut song = octo_core::models::domain::Song::default();
    as_heard.apply_tags_to(&mut song);
    assert_eq!(song.music_brainz_recording_id, None);

    let proven = DownloadVerificationService::kept_verification(
        &HeartCheck {
            verdict: GateVerdict::Accept {
                by: octo_core::fingerprint::heart_gate::Acceptance::Sound,
                tags: TagClaim::Recording {
                    id: "2015".into(),
                    isrcs: vec!["GBUM71505900".into()],
                },
            },
            reading: None,
            verification: shipped,
        },
        &gate,
    );
    assert_eq!(proven.recording_id.as_deref(), Some("2015"));
    assert_eq!(proven.proof, RecordingProof::Proven);
    proven.apply_tags_to(&mut song);
    assert_eq!(song.music_brainz_recording_id.as_deref(), Some("2015"));
}

/// A busy answer to another call backs a later heart's pace off too: the shared person gap.
#[tokio::test]
async fn a_busy_answer_backs_the_person_pace_off() {
    let heart = heart(Duration::from_millis(10), None).await;
    let turn = heart
        .limiter
        .permit(KeyLane::BuiltIn, LookupClass::Family, true)
        .await
        .expect("a turn");
    turn.end(CallEnd::Busy(BusyKind::Outage));
    assert!(heart.service.client.backing_off(LookupClass::Heart));
    assert!(!heart.service.client.backing_off(LookupClass::Bulk));
}

/// The video a heart's imitation takes is the one a play's start takes: the pin, until a person
/// chooses another version, which it then is; the old video's stream facts stay that video's.
#[test]
fn a_hearts_imitation_takes_the_chosen_version_with_no_facts_of_the_video_it_leaves() {
    let registry = crate::services::soulseek::ExternalIdRegistry::in_memory();
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Drake".into()),
        title: Some("Started".into()),
        ..Default::default()
    });
    registry.set_you_tube_id(&id, "old");
    registry.remember_stream(
        &id,
        "old",
        &octo_core::soulseek::StreamFacts {
            size: Some(4_000_000),
            size_confirmed: true,
            ext: Some("webm".into()),
            itag: Some("251".into()),
            ..Default::default()
        },
    );
    let at = chrono::Utc::now();
    let routing = || registry.lookup(&id).expect("registered").snapshot();
    assert_eq!(
        crate::services::soulseek::song_video_pick::song_video(&registry, &routing()).as_deref(),
        Some("old")
    );
    assert_eq!(
        registry
            .song_stream_facts(&id)
            .and_then(|facts| facts.itag)
            .as_deref(),
        Some("251")
    );

    registry
        .choose_stream_video(
            &id,
            crate::services::soulseek::StreamChoice {
                video: "new".into(),
                by: "ede".into(),
                at,
                ..Default::default()
            },
        )
        .expect("stored");
    assert_eq!(
        crate::services::soulseek::song_video_pick::song_video(&registry, &routing()).as_deref(),
        Some("new"),
        "the chosen video"
    );
    assert_eq!(
        routing().you_tube_id.as_deref(),
        Some("old"),
        "nothing of the old video is taken for the new one until a start applies it"
    );
}

/// R's MusicBrainz names, its recording titles and whether it was checked by names only reach
/// every R: an identity's are R's, the overlap of two contexts holds both sets, the routing's
/// names alone hold none, and an R that became the recording that played keeps the catalog's and
/// adds that recording's credited names and title.
#[test]
fn asked_names_reach_every_r_site() {
    let song = HeartSong {
        artist: "Yuki Chiba".into(),
        title: "Odoritakunaru".into(),
        isrc: "JPXX02400001".into(),
        ..HeartSong::default()
    };
    let identity = HeardIdentity {
        recordings: vec!["rec-odori".into()],
        recordings_uncapped: vec!["rec-odori".into()],
        artist_ids: vec!["chiba".into()],
        artist_names: vec!["千葉雄喜".into(), "Yuki Chiba".into()],
        mb_titles: vec!["踊りたくなる".into()],
        names_only: true,
        ..HeardIdentity::default()
    };
    let r = r_of(&song, &identity);
    assert_eq!(r.artist_names, ["千葉雄喜", "Yuki Chiba"]);
    assert_eq!(r.mb_titles, ["踊りたくなる"]);
    assert!(r.names_only);

    let named = named_r(&song);
    assert!(named.artist_names.is_empty() && named.mb_titles.is_empty() && !named.names_only);

    let other = HeardRecording {
        artist_names: vec!["Yuki Chiba".into(), "チバユウキ".into()],
        mb_titles: vec!["Odoritakunaru".into()],
        names_only: false,
        ..r.clone()
    };
    let both = overlap(&song, &[r.clone(), other]);
    assert_eq!(both.artist_names, ["千葉雄喜", "Yuki Chiba", "チバユウキ"]);
    assert_eq!(both.mb_titles, ["踊りたくなる", "Odoritakunaru"]);
    assert!(both.names_only);

    let dominant = WeighedRecording {
        id: "rec-live".into(),
        title: "踊りたくなる (Live)".into(),
        artists: vec![octo_core::fingerprint::acoust_id_client::AnswerArtist {
            id: Some("chiba".into()),
            name: "千葉雄喜 feat. KOHH".into(),
        }],
        ..WeighedRecording::default()
    };
    let (again, _) = became(&AcoustIdAnswer::default(), &dominant, &[], &r, 0.85);
    assert_eq!(
        again.artist_names,
        ["千葉雄喜", "Yuki Chiba", "千葉雄喜 feat. KOHH"]
    );
    assert_eq!(again.mb_titles, ["踊りたくなる", "踊りたくなる (Live)"]);
    assert!(!again.names_only);
}

/// An import's gate asks MusicBrainz on the background lane, which asks a busy question once,
/// where a heart's gate asks on the heart lane, which asks it again three times; both hold for
/// MusicBrainz.
#[tokio::test]
async fn an_import_gate_asks_on_the_background_lane() {
    for (origin, sent) in [(AcquisitionOrigin::Import, 1), (AcquisitionOrigin::Heart, 4)] {
        let music_brainz_server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(503))
            .mount(&music_brainz_server)
            .await;
        let base = Url::parse(&format!("{}/ws/2/", music_brainz_server.uri())).expect("parses");
        let quick = Duration::from_millis(5);
        let music_brainz = Arc::new(MusicBrainzClient::with_base_url(base).with_pace(
            quick,
            Duration::from_millis(200),
            quick,
        ));
        let heart = heart(Duration::from_millis(10), Some(music_brainz)).await;
        let id = heart.rig.registry.register(SoulseekRouting {
            isrc: Some("GBAYE0601465".into()),
            ..help(Some(139))
        });
        let built = build(&heart, &id, origin, None).await;
        assert!(
            matches!(
                built,
                GateBuild::Hold {
                    waiting_for: WaitingFor::MusicBrainz,
                    ..
                }
            ),
            "{origin:?}: {built:?}"
        );
        let asked = music_brainz_server
            .received_requests()
            .await
            .unwrap_or_default()
            .len();
        assert_eq!(asked, sent, "{origin:?}");
    }
}

/// The whole print a heard lookup takes is kept for the record's own sample, in place of a whole
/// print of another sample the prints carried. Fails without `whole_of` in the lookup
/// (`get_or_insert` keeps the other sample's print).
#[tokio::test]
async fn a_heard_lookup_replaces_another_samples_whole_print() {
    let heart = heart(Duration::from_millis(10), None).await;
    acoust_id_answers(&heart, ok(r#"{"status":"ok","results":[]}"#)).await;
    Mock::given(path("/stream"))
        .and(query_param("fresh", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Octo-Fresh", "1")
                .set_body_raw(song_bytes(300.0, 7), "audio/mp4"),
        )
        .mount(&heart._shim)
        .await;
    let id = heart.rig.registry.register(help(None));
    let record = heard_help(&heart, false);
    let mut prints = ClipPrints {
        whole_heard: Some(vec![7; 10]),
        whole_of: Some("another sample".into()),
        ..Default::default()
    };

    heart
        .service
        .build_heart_gate(
            "soulseek",
            &id,
            "brandon",
            AcquisitionOrigin::Heart,
            Some(record.clone()),
            &mut prints,
        )
        .await;

    assert!(
        prints
            .whole_heard
            .as_ref()
            .is_some_and(|items| *items != vec![7; 10]),
        "the record's own whole print replaced another sample's"
    );
    assert_eq!(prints.whole_of, record.sample_id.clone());
}

/// Prints a hold keeps are read back only while the sample stored beside the whole print is the
/// sample of the record its holder carries: a labeled print of the holder's record is read; a
/// print with no record, and a print stored with no sample (a hold kept before the sample was
/// stored), are never read, so they are taken again. Fails without the stored sample check (the
/// unlabeled print is slid over the record's audio).
#[tokio::test]
async fn prints_from_a_hold_take_the_holders_record_sample() {
    let heart = heart(Duration::from_millis(10), None).await;
    let record = heard_help(&heart, true);
    let cases = [
        ("help", Some(record.clone()), record.sample_id.clone()),
        ("yesterday", None, None),
        ("walrus", Some(record.clone()), None),
    ];
    for (song, heard, whole_heard_of) in cases {
        heart.holds.hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: song.into(),
            held_since_utc: Utc::now(),
            waiting_for: Some(WaitingFor::AcoustIdOff),
            holders: vec![Holder {
                user: "anna".into(),
                heard,
                whole_heard_print: Some(vec![1, 2, 3]),
                whole_heard_of,
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    let anna = Holder {
        user: "anna".into(),
        ..Default::default()
    };

    let prints = heart.service.prints_for("soulseek", "help", &anna);
    assert_eq!(prints.whole_heard, Some(vec![1, 2, 3]));
    assert_eq!(
        prints.whole_of, record.sample_id,
        "the sample of the holder's record"
    );

    let prints = heart.service.prints_for("soulseek", "yesterday", &anna);
    assert_eq!(prints.whole_heard, None, "no record, no whole print read");
    assert_eq!(prints.whole_of, None);

    let prints = heart.service.prints_for("soulseek", "walrus", &anna);
    assert_eq!(
        prints.whole_heard, None,
        "a print stored with no sample is never read"
    );
    assert_eq!(prints.whole_of, None);
}

/// A hold filed for the shim keeps the video its holder's wait asks about and joins the rounds
/// with it, whichever way the person heard it: a video, a copy fetched ahead (its video), or never
/// (the video Octo's imitation waits on); a holder with no video at all waits with none.
#[tokio::test]
async fn a_hold_filed_for_the_shim_names_its_video_whichever_way_it_was_heard() {
    use crate::services::prefetch::store::{AheadSidecar, file_name, prepare_folder, write_sidecar};
    use octo_core::fingerprint::heart_gate::{HeardRecord, HeardSource};

    let heart = heart(Duration::from_millis(10), None).await;
    let gates: &dyn HeartGates = heart.service.as_ref();
    let heard_of = |source: HeardSource| HeardRecord {
        heard_at: Utc::now(),
        source,
        sample_id: None,
        seconds: None,
        server_made: false,
    };
    let folder = heart._dir.path().join("prefetch");
    prepare_folder(&folder).expect("made");
    let file = folder.join(file_name("soulseek", "copy-song", "m4a"));
    std::fs::write(&file, b"x").expect("written");
    let ready_at = Utc::now();
    write_sidecar(
        &file,
        &AheadSidecar {
            provider: "soulseek".into(),
            external_id: "copy-song".into(),
            ready_at: Some(ready_at),
            video_id: Some("COPYVIDEO01".into()),
            ..Default::default()
        },
    )
    .expect("written");
    let anna = |heard: Option<HeardRecord>, imitation_video: Option<&str>| Holder {
        user: "anna".into(),
        heard,
        imitation_video: imitation_video.map(str::to_string),
        ..Default::default()
    };
    let cases: Vec<(&str, Holder, Option<&str>)> = vec![
        (
            "copy-song",
            anna(
                Some(heard_of(HeardSource::Copy {
                    key: "soulseek:copy-song".into(),
                    ready_at: Some(ready_at),
                    source_file: None,
                })),
                None,
            ),
            Some("COPYVIDEO01"),
        ),
        (
            "video-song",
            anna(
                Some(heard_of(HeardSource::Video {
                    id: "HEARDVIDEO1".into(),
                    size: Some(10),
                    content_type: "audio/mp4".into(),
                    itag: None,
                })),
                None,
            ),
            Some("HEARDVIDEO1"),
        ),
        ("made-song", anna(None, Some("MADEVIDEO01")), Some("MADEVIDEO01")),
        ("blank-song", anna(None, None), None),
    ];

    for (song, holder, video) in cases {
        let record = heart.holds.hold(HeldAcquisition {
            kind: HeldKind::Track,
            provider: "soulseek".into(),
            external_id: song.into(),
            requested_by: Some("anna".into()),
            held_since_utc: Utc::now(),
            origin: Some(AcquisitionOrigin::Heart),
            waiting_for: Some(WaitingFor::Shim),
            holders: vec![holder],
            ..Default::default()
        });
        gates.on_filed(&record, "anna");
        let kept = heart.holds.get(&record.key()).expect("held");
        assert_eq!(kept.holders[0].shim_video.as_deref(), video, "{song}");
    }
    assert_eq!(
        heart.rig.samples.shim_waits(),
        4,
        "every hold waits for a round, one of them with no video"
    );
}

struct BusyCatalog;

#[async_trait]
impl CatalogQuestions for BusyCatalog {
    async fn album_search(&self, _: &str, _: &str, _: Lane) -> DeezerAsked<Vec<CatalogAlbumHit>> {
        DeezerAsked::Busy
    }

    async fn album(&self, _: &str, _: Lane) -> DeezerAsked<(CatalogAlbum, Vec<CatalogTrack>)> {
        DeezerAsked::Busy
    }
}

#[tokio::test]
async fn import_allow_catalog_fallback_proceeds_names_only_on_musicbrainz_and_deezer_busy() {
    let mb_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&mb_server)
        .await;
    let base = Url::parse(&format!("{}/ws/2/", mb_server.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let music_brainz =
        Arc::new(MusicBrainzClient::with_base_url(base).with_pace(quick, Duration::from_millis(200), quick));
    let heart = heart(Duration::from_millis(10), Some(music_brainz)).await;
    let id = heart.rig.registry.register(SoulseekRouting {
        isrc: Some("GBAYE0601465".into()),
        ..help(Some(139))
    });
    let holder = Holder {
        user: "alice".into(),
        ..Default::default()
    };

    // MusicBrainz busy: without fallback Import holds; with fallback Import proceeds names_only.
    let mut prints = ClipPrints::default();
    let (held, _, _) = heart
        .service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &id,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            false,
        )
        .await;
    assert!(matches!(
        held,
        GateBuild::Hold {
            waiting_for: WaitingFor::MusicBrainz,
            ..
        }
    ));

    let (ready, _, _) = heart
        .service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &id,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            true,
        )
        .await;
    match ready {
        GateBuild::Ready(gate) => {
            assert!(gate.r.expect("r").names_only, "fallback must set names_only");
        }
        other => panic!("expected Ready names_only fallback on MusicBrainz busy, got {other:?}"),
    }

    // Heart origin must NEVER fall back even if allow_catalog_fallback is true.
    let (heart_held, _, _) = heart
        .service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &id,
            &holder,
            AcquisitionOrigin::Heart,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            true,
        )
        .await;
    assert!(matches!(
        heart_held,
        GateBuild::Hold {
            waiting_for: WaitingFor::MusicBrainz,
            ..
        }
    ));

    // Deezer busy: without fallback Import holds; with fallback Import proceeds names_only.
    let mb_empty = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(404))
        .mount(&mb_empty)
        .await;
    let base_empty = Url::parse(&format!("{}/ws/2/", mb_empty.uri())).expect("parses");
    let mb_none = Arc::new(MusicBrainzClient::with_base_url(base_empty).with_pace(
        quick,
        Duration::from_millis(200),
        quick,
    ));
    let mut parts = heart.service.heart.get().expect("parts").clone();
    parts.catalog = Arc::new(BusyCatalog);
    let deezer_service = Arc::new(DownloadVerificationService::new(
        Arc::new(AudioFingerprinter::new()),
        heart.service.client.clone(),
        heart.settings.clone(),
        Some(mb_none),
        None,
    ));
    deezer_service.use_heart(parts);
    let no_isrc_id = heart.rig.registry.register(SoulseekRouting {
        album: Some("Help!".into()),
        ..help(Some(139))
    });

    let (dz_held, _, _) = deezer_service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &no_isrc_id,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            false,
        )
        .await;
    assert!(matches!(
        dz_held,
        GateBuild::Hold {
            waiting_for: WaitingFor::Deezer,
            ..
        }
    ));

    let (dz_ready, _, _) = deezer_service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &no_isrc_id,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            true,
        )
        .await;
    match dz_ready {
        GateBuild::Ready(gate) => {
            assert!(
                gate.r.expect("r").names_only,
                "Deezer fallback must set names_only"
            );
        }
        other => panic!("expected Ready names_only fallback on Deezer busy, got {other:?}"),
    }
}

#[tokio::test]
async fn import_fallback_never_bypasses_reachable_musicbrainz_and_names_only_still_rejects_wrong_song() {
    use octo_core::fingerprint::heart_gate::GateVerdict;

    let mb_ok_server = MockServer::start().await;
    Mock::given(path("/ws/2/isrc/GBAYE0601465"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"{{"isrc":"GBAYE0601465","recordings":[{{"id":"{HELP_2009}","title":"Help!","length":139000,"artist-credit":[{{"name":"The Beatles"}}]}}],"releases":[]}}"#
            ),
            "application/json",
        ))
        .mount(&mb_ok_server)
        .await;
    let base_ok = Url::parse(&format!("{}/ws/2/", mb_ok_server.uri())).expect("parses");
    let quick = Duration::from_millis(5);
    let mb_ok = Arc::new(MusicBrainzClient::with_base_url(base_ok).with_pace(
        quick,
        Duration::from_millis(200),
        quick,
    ));
    let heart_ok = heart(Duration::from_millis(10), Some(mb_ok)).await;
    let id_ok = heart_ok.rig.registry.register(SoulseekRouting {
        isrc: Some("GBAYE0601465".into()),
        ..help(Some(139))
    });
    let holder = Holder {
        user: "alice".into(),
        ..Default::default()
    };

    // Part A: With MusicBrainz reachable, even allow_catalog_fallback == true MUST still query
    // MusicBrainz ISRC and produce full recording proof (names_only == false).
    let mut prints = ClipPrints::default();
    let (built_ok, _, _) = heart_ok
        .service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &id_ok,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            true,
        )
        .await;
    let GateBuild::Ready(gate_ok) = built_ok else {
        panic!("expected Ready gate with reachable MusicBrainz, got {built_ok:?}");
    };
    let r_ok = gate_ok.r.expect("recording proof");
    assert!(
        !r_ok.names_only,
        "reachable MusicBrainz must never fall back to names_only even with allow_catalog_fallback=true"
    );
    assert!(
        r_ok.ids.iter().any(|id| id == HELP_2009),
        "must preserve full MusicBrainz ISRC recording ID: {:?}",
        r_ok.ids
    );
    assert!(
        !mb_ok_server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "MusicBrainz ISRC endpoint must be queried"
    );

    // Part B: During a MusicBrainz outage fallback (names_only == true), strict artist/title/duration
    // metadata is preserved AND AcoustID verification STILL rejects a wrong song.
    let mb_down_server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&mb_down_server)
        .await;
    let base_down = Url::parse(&format!("{}/ws/2/", mb_down_server.uri())).expect("parses");
    let mb_down = Arc::new(MusicBrainzClient::with_base_url(base_down).with_pace(
        quick,
        Duration::from_millis(200),
        quick,
    ));
    let heart_down = heart(Duration::from_millis(10), Some(mb_down)).await;
    let id_down = heart_down.rig.registry.register(SoulseekRouting {
        isrc: Some("GBAYE0601465".into()),
        ..help(Some(139))
    });
    heart_down.rig.registry.remember_catalog(
        &id_down,
        Some(139),
        octo_core::soulseek::catalog_length::CatalogSource::Import,
    );
    let (built_fallback, _, _) = heart_down
        .service
        .build_heart_gate_for_with_fallback(
            "soulseek",
            &id_down,
            &holder,
            AcquisitionOrigin::Import,
            &mut prints,
            None,
            None,
            None,
            ClipAsk::default(),
            true,
        )
        .await;
    let GateBuild::Ready(fallback_gate) = built_fallback else {
        panic!("expected Ready names_only fallback gate, got {built_fallback:?}");
    };
    let r_fb = fallback_gate.r.as_ref().expect("fallback r");
    assert!(r_fb.names_only);
    assert_eq!(r_fb.title, "Help!");
    assert_eq!(r_fb.artist, "The Beatles");
    assert_eq!(fallback_gate.expected_seconds, ExpectedSeconds::Some(139));

    acoust_id_answers(
        &heart_down,
        ok(r#"{"status":"ok","results":[{"id":"fp-wrong","score":0.97,"recordings":[
            {"id":"wonderwall-id","title":"Wonderwall","artists":[{"id":"oasis","name":"Oasis"}],"duration":258,"sources":900}]}]}"#),
    )
    .await;
    let wrong_file = heart_down._dir.path().join("wrong-song.m4a");
    std::fs::write(&wrong_file, song_bytes(258.0, 3)).expect("write wrong audio");
    let candidate = HeartCandidate {
        labels: LabelSource::TheFile,
        identity: None,
        acquisition_key: format!("soulseek:{id_down}"),
    };
    let check = heart_down
        .service
        .verify_for_heart(&wrong_file, &candidate, &fallback_gate)
        .await;
    assert!(
        matches!(check.verdict, GateVerdict::Refuse(_)),
        "names_only fallback must still refuse a wrong song from AcoustID, got {:?}",
        check.verdict
    );
}
