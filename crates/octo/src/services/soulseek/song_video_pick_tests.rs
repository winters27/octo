//! The song's video picks: the play's pick as before, no video told from a busy YouTube, the
//! video a start takes, what an imitation skips, and a dead pin of Octo's own picked again.

use std::path::PathBuf;
use std::sync::Arc;

use octo_core::fingerprint::heart_gate::HeardRecording;
use octo_core::soulseek::{RoutingKind, SecondsFrom, SoulseekRouting};
use wiremock::matchers::{path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{Lane, Pin, VideoPick, VideoPicker};
use crate::services::common::SoulseekHoldStore;
use crate::services::prefetch::heard_samples::tests::{Rig, rig_in};
use crate::services::soulseek::{ExternalIdRegistry, RejectedPeerRegistry, SharedRouting};
use crate::services::you_tube::YouTubeResolver;

const PICKED: &str = "pickvideo01";
const OTHER: &str = "othervideo1";
const DEAD: &str = "deadvideo01";
const REFUSED: &str = "refusedvid1";

struct World {
    picker: Arc<VideoPicker>,
    rig: Rig,
    rejected: Arc<RejectedPeerRegistry>,
    shim: MockServer,
    _dir: tempfile::TempDir,
}

async fn world() -> World {
    let shim = MockServer::start().await;
    let dir = tempfile::tempdir().expect("a folder");
    let rig = rig_in(
        dir.path(),
        &shim.uri(),
        Arc::new(SoulseekHoldStore::new(None::<PathBuf>)),
        16,
        1 << 20,
    );
    let rejected = Arc::new(RejectedPeerRegistry::in_memory());
    let picker = VideoPicker::new(
        Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri()))),
        rig.registry.clone(),
        Some(rig.samples.clone()),
        rejected.clone(),
    );
    World {
        picker,
        rig,
        rejected,
        shim,
        _dir: dir,
    }
}

/// A song by Adele with no video yet.
fn song(registry: &ExternalIdRegistry, title: &str) -> (String, SharedRouting) {
    let id = registry.register(SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Adele".into()),
        title: Some(title.into()),
        ..Default::default()
    });
    let routing = registry.resolve_song(&id, false).expect("registered");
    (id, routing)
}

async fn music(shim: &MockServer, answer: ResponseTemplate) {
    Mock::given(path("/ytm/search"))
        .respond_with(answer)
        .mount(shim)
        .await;
}

async fn search(shim: &MockServer, answer: ResponseTemplate) {
    Mock::given(path("/search"))
        .respond_with(answer)
        .mount(shim)
        .await;
}

fn no_rows() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(r#"{"tracks":[]}"#, "application/json")
}

fn busy() -> ResponseTemplate {
    ResponseTemplate::new(503).set_body_raw(r#"{"error":"busy"}"#, "application/json")
}

fn no_hit() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_raw(r#"{"error":"no_hit"}"#, "application/json")
}

fn hit(video: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        format!(
            r#"{{"video_id":"{video}","title":"Hello","duration":295,"size":12000,"itag":"140","ext":"m4a","rank":3}}"#
        ),
        "application/json",
    )
}

/// The query strings the shim was asked at `endpoint`, in order of asking.
async fn queries(shim: &MockServer, endpoint: &str) -> Vec<String> {
    shim.received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.url.path() == endpoint)
        .map(|r| r.url.query().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn the_picker_tells_busy_from_none() {
    let w = world().await;
    let (id, routing) = song(&w.rig.registry, "Hello");

    // Both lookups answered, neither with a video.
    music(&w.shim, no_rows()).await;
    search(&w.shim, no_hit()).await;
    assert_eq!(
        w.picker
            .pick(&id, &routing, Pin::Fill, Lane::Interactive, &[])
            .await,
        VideoPick::None
    );

    // The only video found is one to skip.
    w.shim.reset().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    assert_eq!(
        w.picker
            .pick(&id, &routing, Pin::Fill, Lane::Interactive, &[PICKED.to_string()])
            .await,
        VideoPick::None
    );

    // YouTube Music busy, the search with nothing.
    w.shim.reset().await;
    music(&w.shim, busy()).await;
    search(&w.shim, no_hit()).await;
    assert_eq!(
        w.picker
            .pick(&id, &routing, Pin::Fill, Lane::Interactive, &[])
            .await,
        VideoPick::Busy
    );

    // The search busy.
    w.shim.reset().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, busy()).await;
    assert_eq!(
        w.picker
            .pick(&id, &routing, Pin::Fill, Lane::Interactive, &[])
            .await,
        VideoPick::Busy
    );
    assert_eq!(
        routing.snapshot().you_tube_id,
        None,
        "nothing is pinned without a pick"
    );

    // A video found while YouTube Music is busy is still the pick.
    w.shim.reset().await;
    music(&w.shim, busy()).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w
        .picker
        .pick(&id, &routing, Pin::Fill, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == PICKED),
        "{picked:?}"
    );
}

#[tokio::test]
async fn the_play_picks_as_before() {
    let w = world().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;

    // The play's pick: pinned in place of any other, with what its answer told.
    let (id, routing) = song(&w.rig.registry, "Hello");
    routing.lock().refuse_video(REFUSED);
    let picked = w
        .picker
        .pick(&id, &routing, Pin::Replace, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == PICKED),
        "{picked:?}"
    );
    let r = routing.snapshot();
    assert_eq!(r.you_tube_id.as_deref(), Some(PICKED));
    assert_eq!(r.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(r.stream_size, Some(12_000));
    assert_eq!(
        (r.stream_seconds, r.stream_seconds_from),
        (Some(295), Some(SecondsFrom::Listed))
    );
    assert_eq!(r.shown_duration, None, "no shown length from a video");
    // Asked as a play asks: the interactive lane, skipping only what the song refuses.
    let asked = queries(&w.shim, "/search").await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(!asked[0].contains("bg=1"), "{asked:?}");
    assert!(asked[0].contains(&format!("skip={REFUSED}")), "{asked:?}");

    // A Fill of a song with no video keeps the same.
    let (fill, filled) = song(&w.rig.registry, "Someone Like You");
    w.picker
        .pick(&fill, &filled, Pin::Fill, Lane::Interactive, &[])
        .await;
    let r = filled.snapshot();
    assert_eq!(r.you_tube_id.as_deref(), Some(PICKED));
    assert_eq!(r.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(r.stream_size, Some(12_000));
    assert_eq!(
        (r.stream_seconds, r.stream_seconds_from),
        (Some(295), Some(SecondsFrom::Listed))
    );

    // A Fill never takes another pin's place, and keeps nothing of a video that does not play.
    let (kept, held) = song(&w.rig.registry, "Rolling in the Deep");
    w.rig.registry.set_you_tube_id(&kept, OTHER);
    let picked = w
        .picker
        .pick(&kept, &held, Pin::Fill, Lane::Interactive, &[])
        .await;
    assert!(matches!(picked, VideoPick::Picked(_)), "{picked:?}");
    let r = held.snapshot();
    assert_eq!(r.you_tube_id.as_deref(), Some(OTHER));
    assert_eq!(r.video_pick, 0);
    assert_eq!(r.stream_size, None);
    assert_eq!(
        r.stream_seconds, None,
        "no length from a video that does not play"
    );
}

/// The shim's fresh `/facts`: `DEAD` removed, every other video served.
async fn fresh_facts(shim: &MockServer) {
    Mock::given(path("/facts"))
        .and(query_param("id", DEAD))
        .respond_with(ResponseTemplate::new(410).set_body_raw(
            r#"{"error":"video_unavailable","fresh":true}"#,
            "application/json",
        ))
        .with_priority(1)
        .mount(shim)
        .await;
    Mock::given(path("/facts"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"fresh":true,"size":1000}"#, "application/json"),
        )
        .mount(shim)
        .await;
}

/// How many fresh `/facts` asked about `video`.
async fn facts_about(shim: &MockServer, video: &str) -> usize {
    queries(shim, "/facts")
        .await
        .iter()
        .filter(|q| q.contains(&format!("id={video}")))
        .count()
}

/// Waits until the routing plays `video`: the dead check runs off the request.
async fn until_pinned(routing: &SharedRouting, video: &str) {
    for _ in 0..1000 {
        if routing.snapshot().you_tube_id.as_deref() == Some(video) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("the song never played {video}");
}

#[tokio::test]
async fn a_gone_octo_pin_is_picked_again() {
    let w = world().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    fresh_facts(&w.shim).await;
    let (id, routing) = song(&w.rig.registry, "Hello");
    w.rig.registry.set_you_tube_id(&id, DEAD);
    assert_eq!(w.rig.samples.shim_waits(), 0, "no hold waits, so no round runs");

    // A failed start answers at once, twice, with the pin as it was: the check runs off it.
    assert_eq!(w.picker.after_dead(&id, &routing, DEAD).await, None);
    assert_eq!(w.picker.after_dead(&id, &routing, DEAD).await, None);
    assert_eq!(routing.snapshot().you_tube_id.as_deref(), Some(DEAD));

    // The one check: a first gone answer, a proof that the shim works, a second gone answer; then
    // the pin is let go and the song picks again past it, on the background lane.
    until_pinned(&routing, PICKED).await;
    assert!(w.rig.samples.is_gone(DEAD));
    assert_eq!(facts_about(&w.shim, DEAD).await, 2, "one check, two answers");
    let asked = queries(&w.shim, "/search").await;
    assert!(
        asked
            .last()
            .is_some_and(|q| q.contains(&format!("skip={DEAD}")) && q.contains("bg=1")),
        "{asked:?}"
    );

    // The rounds hand a video they confirmed gone to its song, which picks again at once without
    // asking YouTube about that video again.
    let (other, again) = song(&w.rig.registry, "Skyfall");
    w.rig.registry.set_you_tube_id(&other, DEAD);
    w.picker.after_gone(&other, DEAD).await;
    assert_eq!(again.snapshot().you_tube_id.as_deref(), Some(PICKED));
    assert_eq!(facts_about(&w.shim, DEAD).await, 2);

    // A song that plays another video is left alone.
    let (moved, kept) = song(&w.rig.registry, "Set Fire to the Rain");
    w.rig.registry.set_you_tube_id(&moved, OTHER);
    assert_eq!(w.picker.after_dead(&moved, &kept, DEAD).await, None);
    assert_eq!(kept.snapshot().you_tube_id.as_deref(), Some(OTHER));
}

#[tokio::test]
async fn the_song_video_is_what_a_start_takes() {
    let w = world().await;
    let (id, routing) = song(&w.rig.registry, "Hello");
    w.rig.registry.set_you_tube_id(&id, OTHER);
    assert!(w.rig.registry.set_pending_video(&id, OTHER, PICKED, None));

    assert_eq!(w.picker.song_video(&routing.snapshot()).as_deref(), Some(PICKED));
    assert_eq!(
        routing.snapshot().you_tube_id.as_deref(),
        Some(OTHER),
        "a read applies nothing"
    );
    let start = w.picker.start_video(&routing);
    assert_eq!(start.video.as_deref(), Some(PICKED));
    assert_eq!(start.left, vec![OTHER.to_string()]);
    assert_eq!(w.picker.song_video(&routing.snapshot()), start.video);
}

#[tokio::test]
async fn an_imitation_skips_what_the_song_never_takes() {
    let w = world().await;
    fresh_facts(&w.shim).await;
    let (id, routing) = song(&w.rig.registry, "Hello");
    w.rig.registry.set_you_tube_id(&id, OTHER);
    assert!(w.rig.registry.set_pending_video(&id, OTHER, DEAD, None));
    routing.lock().refuse_video(REFUSED);
    let tried = vec!["triedvid001".to_string()];
    let skip = |w: &World| {
        w.picker
            .imitation_skip(&id, &routing.snapshot(), "youtube", &tried)
    };

    // Another song's heart refusal of the pin, and a waiting video not gone, skip nothing.
    w.rejected.deny_for_heart(
        "another-song",
        &HeardRecording::default(),
        Some("youtube"),
        Some(OTHER),
        "another take",
    );
    assert_eq!(skip(&w), vec![REFUSED.to_string(), "triedvid001".to_string()]);

    // A heart of this song refused the pin: it is skipped.
    w.rejected.deny_for_heart(
        &id,
        &HeardRecording::default(),
        Some("youtube"),
        Some(OTHER),
        "another take",
    );
    assert_eq!(
        skip(&w),
        vec![REFUSED.to_string(), "triedvid001".to_string(), OTHER.to_string()]
    );

    // The waiting video gone twice around a proof that the shim works: skipped too.
    assert!(!w.rig.samples.gone_answer(DEAD));
    assert!(w.rig.samples.prove_now(DEAD).await, "a probe answered");
    assert!(w.rig.samples.gone_answer(DEAD));
    assert_eq!(
        skip(&w),
        vec![
            REFUSED.to_string(),
            "triedvid001".to_string(),
            OTHER.to_string(),
            DEAD.to_string()
        ]
    );
}
