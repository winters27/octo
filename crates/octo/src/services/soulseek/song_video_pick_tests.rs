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
use crate::services::soulseek::stream_choices::StreamChoice;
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

// ---- Takes: the one writer over a marked pin, the imitation's and the warmer's picks ----------

const ISRC: &str = "GBUM71029604";
const MARKED: &str = "markedtake1";
const ROW: &str = "songrow0001";

/// "Hello" by Adele with its catalog track's ISRC; `mint` sets the ids apart.
fn track(mint: i32) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some("Adele".into()),
        title: Some("Hello".into()),
        duration: Some(mint),
        isrc: Some(ISRC.into()),
        ..Default::default()
    }
}

/// A routing of the track pinned to `video` by Octo's pick, with `video` marked another take.
fn marked_song(registry: &ExternalIdRegistry, mint: i32, video: &str) -> (String, SharedRouting) {
    let id = registry.register(track(mint));
    assert!(registry.set_you_tube_id(&id, video));
    let marked = registry.mark_take(&id, video, &["rec-hello".to_string()]);
    assert!(marked || registry.takes_for(&track(mint)).marks(video));
    let routing = registry.resolve_song(&id, false).expect("registered");
    (id, routing)
}

/// YouTube Music's songs answer with one row of "Hello" by Adele.
fn row(video: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        format!(
            r#"{{"tracks":[{{"videoId":"{video}","title":"Hello","artists":["Adele"],"durationSeconds":295,"videoType":"MUSIC_VIDEO_TYPE_ATV"}}]}}"#
        ),
        "application/json",
    )
}

/// A marked pin gives way only to the song's row or the take's proven video; a marked row
/// keeps the song on it with no search; the proven video lands with no lookup. Fails today: the
/// Adopt pick answers the marked pin.
#[tokio::test]
async fn a_marked_pin_gives_way_only_to_the_songs_row_or_the_proven_video() {
    let w = world().await;
    let (id, routing) = marked_song(&w.rig.registry, 295, MARKED);
    music(&w.shim, row(ROW)).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w
        .picker
        .pick(&id, &routing, Pin::Adopt, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(routing.snapshot().you_tube_id.as_deref(), Some(ROW));
    assert!(
        !w.rig.registry.changes_since(None, None, 100).changes.is_empty(),
        "saved copies of the old take go"
    );

    w.shim.reset().await;
    music(&w.shim, row(MARKED)).await;
    search(&w.shim, hit(PICKED)).await;
    let (other, held) = marked_song(&w.rig.registry, 296, MARKED);
    let picked = w
        .picker
        .pick(&other, &held, Pin::Adopt, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == MARKED),
        "{picked:?}"
    );
    assert_eq!(held.snapshot().you_tube_id.as_deref(), Some(MARKED));
    assert!(
        queries(&w.shim, "/search").await.is_empty(),
        "no search for a song whose row was found"
    );

    w.shim.reset().await;
    assert!(w.rig.registry.other_takes().set_proven_video(ISRC, "proven001"));
    let picked = w
        .picker
        .pick(&other, &held, Pin::Adopt, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == "proven001"),
        "{picked:?}"
    );
    assert_eq!(held.snapshot().you_tube_id.as_deref(), Some("proven001"));
    assert!(queries(&w.shim, "/ytm/search").await.is_empty());
    assert!(queries(&w.shim, "/search").await.is_empty());
}

/// A pick never answers a video in the caller's skip, even one the song pins. Fails today:
/// Adopt answers the pinned video.
#[tokio::test]
async fn a_pick_never_answers_a_video_it_was_told_to_skip() {
    let w = world().await;
    music(&w.shim, row(ROW)).await;
    search(&w.shim, hit(PICKED)).await;
    let (id, routing) = song(&w.rig.registry, "Hello");
    w.rig.registry.set_you_tube_id(&id, OTHER);
    let picked = w
        .picker
        .pick(&id, &routing, Pin::Adopt, Lane::Interactive, &[OTHER.to_string()])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(
        routing.snapshot().you_tube_id.as_deref(),
        Some(OTHER),
        "the pin stays"
    );
}

/// A song whose only video is marked still plays it (queued for the recheck); with no
/// marked video seen the search runs leaving the marks out and its hit is taken as before; with
/// YouTube Music busy an interactive pick still plays a marked video the search handed back. Fails
/// today: nothing is queued and the search is not told to leave the marks out.
#[tokio::test]
async fn a_song_whose_videos_are_all_marked_still_plays_and_a_search_hit_skips_the_marks() {
    let w = world().await;
    marked_song(&w.rig.registry, 295, MARKED);
    let bare = w.rig.registry.register(track(296));
    let routing = w.rig.registry.resolve_song(&bare, false).expect("registered");
    w.rig.registry.take_rechecks();
    music(&w.shim, row(MARKED)).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w
        .picker
        .pick(&bare, &routing, Pin::Fill, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == MARKED),
        "{picked:?}"
    );
    assert_eq!(routing.snapshot().you_tube_id.as_deref(), Some(MARKED));
    assert_eq!(
        w.rig.registry.take_rechecks(),
        vec![bare.clone()],
        "the recheck looks for better"
    );

    let fresh = w.rig.registry.register(track(297));
    let empty = w.rig.registry.resolve_song(&fresh, false).expect("registered");
    w.shim.reset().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w
        .picker
        .pick(&fresh, &empty, Pin::Fill, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == PICKED),
        "{picked:?}"
    );
    assert_eq!(empty.snapshot().you_tube_id.as_deref(), Some(PICKED));
    let asked = queries(&w.shim, "/search").await;
    assert!(asked.iter().any(|q| q.contains(MARKED)), "{asked:?}");

    let last = w.rig.registry.register(track(298));
    let unpinned = w.rig.registry.resolve_song(&last, false).expect("registered");
    w.shim.reset().await;
    music(&w.shim, busy()).await;
    search(&w.shim, hit(MARKED)).await;
    let picked = w
        .picker
        .pick(&last, &unpinned, Pin::Fill, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == MARKED),
        "{picked:?}"
    );
}

/// With no marks the imitation's pick pins as before (Adopt, or Fill when its pin is to
/// skip); with marks only the song's row lands, a search hit is heard unpinned, and nothing new
/// is None.
#[tokio::test]
async fn the_imitations_pick_pins_as_before_without_marks_and_only_the_row_with_them() {
    let w = world().await;
    music(&w.shim, row(ROW)).await;
    search(&w.shim, hit(PICKED)).await;
    let (plain, open) = song(&w.rig.registry, "Hello");
    let picked = w.picker.pick_for_imitation(&plain, &open, &[]).await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(open.snapshot().you_tube_id.as_deref(), Some(ROW));

    let skipped = w.rig.registry.register(SoulseekRouting {
        isrc: None,
        ..track(300)
    });
    let held = w.rig.registry.resolve_song(&skipped, false).expect("registered");
    w.rig.registry.set_you_tube_id(&skipped, OTHER);
    let picked = w
        .picker
        .pick_for_imitation(&skipped, &held, &[OTHER.to_string()])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(
        held.snapshot().you_tube_id.as_deref(),
        Some(OTHER),
        "a pin to skip is never replaced"
    );

    let (marked, routing) = marked_song(&w.rig.registry, 295, MARKED);
    let picked = w
        .picker
        .pick_for_imitation(&marked, &routing, &[MARKED.to_string()])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(
        routing.snapshot().you_tube_id.as_deref(),
        Some(ROW),
        "the row replaces the marked pin"
    );

    let (again, kept) = marked_song(&w.rig.registry, 296, "markedtake2");
    w.shim.reset().await;
    music(&w.shim, row("markedtake2")).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w
        .picker
        .pick_for_imitation(&again, &kept, &["markedtake2".to_string()])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == PICKED),
        "{picked:?}"
    );
    assert_eq!(kept.snapshot().you_tube_id.as_deref(), Some("markedtake2"));

    w.shim.reset().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, no_hit()).await;
    assert_eq!(
        w.picker
            .pick_for_imitation(&again, &kept, &["markedtake2".to_string()])
            .await,
        VideoPick::None
    );
}

/// An imitation skips the takes' marks of an unguarded song, and not of one a person's choice
/// guards.
#[tokio::test]
async fn an_imitation_skips_the_takes_marks_unless_a_choice_guards_the_song() {
    let w = world().await;
    let (id, routing) = marked_song(&w.rig.registry, 295, MARKED);
    let skip = w.picker.imitation_skip(&id, &routing.snapshot(), "youtube", &[]);
    assert!(skip.contains(&MARKED.to_string()), "{skip:?}");
    w.rig
        .registry
        .choose_stream_video(
            &id,
            StreamChoice {
                video: MARKED.into(),
                by: "ede".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    let guarded = w.picker.imitation_skip(&id, &routing.snapshot(), "youtube", &[]);
    assert!(!guarded.contains(&MARKED.to_string()), "{guarded:?}");
}

/// A take's proven video YouTube confirmed gone is forgotten when its pin is given up, and the
/// registry asks the shim's rounds whether a video is gone.
#[tokio::test]
async fn a_proven_video_youtube_confirmed_gone_is_forgotten() {
    let w = world().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    fresh_facts(&w.shim).await;
    let (id, routing) = marked_song(&w.rig.registry, 295, MARKED);
    assert!(w.rig.registry.other_takes().set_proven_video(ISRC, DEAD));
    assert_eq!(w.rig.registry.pin_proven(&id, DEAD), 1);
    assert!(!w.rig.registry.is_gone(DEAD));

    assert!(!w.rig.samples.gone_answer(DEAD));
    assert!(w.rig.samples.prove_now(DEAD).await, "a probe answered");
    assert!(w.rig.samples.gone_answer(DEAD));
    assert!(
        w.rig.registry.is_gone(DEAD),
        "the registry asks the shim's rounds"
    );

    w.picker.after_gone(&id, DEAD).await;
    assert_eq!(w.rig.registry.takes_for(&routing.snapshot()).proven, None);
    assert_ne!(routing.snapshot().you_tube_id.as_deref(), Some(DEAD));
}

/// The warmer fills an empty pin of a song with marks as a play would: a marked row is pinned
/// as the song's fallback and queued for the recheck, and the take's proven video comes first. A
/// set marked pin gives way only to the song's row or the proven video: neither a marked row nor a
/// search hit lands, and the search is never asked.
#[tokio::test]
async fn the_warmer_fills_an_empty_pin_and_a_set_marked_pin_takes_only_the_row_or_the_proven_video() {
    let w = world().await;
    let (held, kept) = marked_song(&w.rig.registry, 295, MARKED);
    let bare = w.rig.registry.register(track(296));
    let routing = w.rig.registry.resolve_song(&bare, false).expect("registered");
    w.rig.registry.take_rechecks();
    music(&w.shim, row(MARKED)).await;
    search(&w.shim, hit(PICKED)).await;
    let picked = w.picker.warm_pick(&bare, &routing, Lane::Background).await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == MARKED),
        "{picked:?}"
    );
    assert_eq!(
        routing.snapshot().you_tube_id.as_deref(),
        Some(MARKED),
        "the marked row is the song's fallback"
    );
    assert_eq!(w.rig.registry.take_rechecks(), vec![bare.clone()]);
    assert!(queries(&w.shim, "/search").await.is_empty());

    // A set marked pin: neither the marked row nor a search hit lands, and the pin is queued.
    assert_eq!(
        w.picker.warm_pick(&held, &kept, Lane::Background).await,
        VideoPick::None
    );
    assert_eq!(kept.snapshot().you_tube_id.as_deref(), Some(MARKED));
    assert_eq!(w.rig.registry.take_rechecks(), vec![held.clone()]);
    assert!(queries(&w.shim, "/search").await.is_empty());

    w.shim.reset().await;
    music(&w.shim, row(ROW)).await;
    let picked = w.picker.warm_pick(&held, &kept, Lane::Background).await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(kept.snapshot().you_tube_id.as_deref(), Some(ROW));

    // With a proven video, an empty pin takes it with no lookup.
    w.shim.reset().await;
    let fresh = w.rig.registry.register(track(297));
    let empty = w.rig.registry.resolve_song(&fresh, false).expect("registered");
    assert!(w.rig.registry.other_takes().set_proven_video(ISRC, "proven001"));
    let picked = w.picker.warm_pick(&fresh, &empty, Lane::Background).await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == "proven001"),
        "{picked:?}"
    );
    assert_eq!(empty.snapshot().you_tube_id.as_deref(), Some("proven001"));
    assert!(queries(&w.shim, "/ytm/search").await.is_empty());
}

/// A guarded choice YouTube says is gone clears the video as the take's proven video.
#[tokio::test]
async fn a_guarded_dead_choice_clears_it_as_the_proven_video() {
    let w = world().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    fresh_facts(&w.shim).await;
    let (id, routing) = marked_song(&w.rig.registry, 295, MARKED);
    assert!(w.rig.registry.other_takes().set_proven_video(ISRC, DEAD));
    w.rig
        .registry
        .choose_stream_video(
            &id,
            StreamChoice {
                video: DEAD.into(),
                by: "ede".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    assert!(w.rig.registry.pin_guarded(&routing.snapshot()));

    w.picker.after_dead(&id, &routing, DEAD).await;

    assert_eq!(w.rig.registry.takes_for(&routing.snapshot()).proven, None);
}

/// The play's pick and the warmer's pass over a proven video YouTube confirmed gone that the
/// take store still names, and take the song's row.
#[tokio::test]
async fn the_pick_and_the_warmer_pass_over_a_proven_video_youtube_confirmed_gone() {
    let w = world().await;
    fresh_facts(&w.shim).await;
    music(&w.shim, row(ROW)).await;
    search(&w.shim, hit(PICKED)).await;
    let (id, routing) = marked_song(&w.rig.registry, 295, MARKED);
    let (warmed, held) = marked_song(&w.rig.registry, 296, MARKED);
    assert!(w.rig.registry.other_takes().set_proven_video(ISRC, DEAD));
    assert!(!w.rig.samples.gone_answer(DEAD));
    assert!(w.rig.samples.prove_now(DEAD).await, "a probe answered");
    assert!(w.rig.samples.gone_answer(DEAD));
    assert!(w.rig.registry.is_gone(DEAD));

    let picked = w
        .picker
        .pick(&id, &routing, Pin::Adopt, Lane::Interactive, &[])
        .await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(routing.snapshot().you_tube_id.as_deref(), Some(ROW));

    let picked = w.picker.warm_pick(&warmed, &held, Lane::Background).await;
    assert!(
        matches!(&picked, VideoPick::Picked(found) if found.video_id == ROW),
        "{picked:?}"
    );
    assert_eq!(held.snapshot().you_tube_id.as_deref(), Some(ROW));
    assert_eq!(
        w.rig.registry.takes_for(&routing.snapshot()).proven.as_deref(),
        Some(DEAD),
        "the take store still names it"
    );
}

#[tokio::test]
async fn pick_fallback_skips_dead_pin_without_mutating_and_respects_guarded_choice() {
    let w = world().await;
    music(&w.shim, no_rows()).await;
    search(&w.shim, hit(PICKED)).await;
    let (id, routing) = song(&w.rig.registry, "Hello");
    w.rig.registry.set_you_tube_id(&id, DEAD);

    let fallback = w.picker.pick_fallback(&id, &routing, &[DEAD.to_string()]).await;
    assert!(
        matches!(&fallback, VideoPick::Picked(found) if found.video_id == PICKED),
        "{fallback:?}"
    );
    assert_eq!(
        routing.snapshot().you_tube_id.as_deref(),
        Some(DEAD),
        "inline fallback must not mutate or drop the stored auto-pin"
    );
    let asked = queries(&w.shim, "/search").await;
    assert!(
        asked
            .last()
            .is_some_and(|q| q.contains(&format!("skip={DEAD}")) && !q.contains("bg=1")),
        "fallback search runs on the interactive lane skipping the dead pin: {asked:?}"
    );

    // A guarded person's choice is never bypassed by pick_fallback.
    let (guarded_id, guarded_routing) = song(&w.rig.registry, "Skyfall");
    w.rig
        .registry
        .choose_stream_video(
            &guarded_id,
            StreamChoice {
                video: DEAD.into(),
                by: "brandon".into(),
                at: chrono::Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    assert_eq!(
        w.picker
            .pick_fallback(&guarded_id, &guarded_routing, &[DEAD.to_string()])
            .await,
        VideoPick::None
    );
}
