use octo_core::soulseek::{LengthSource, RoutingKind, StreamFacts};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn request(token: Option<&str>, method: &str, purpose: Option<&str>) -> StreamPlay {
    StreamPlay {
        key: "x_phone".into(),
        token: token.map(str::to_string),
        address: Some("10.0.0.2".into()),
        method: method.into(),
        purpose: purpose.map(str::to_string),
        octo_device: false,
        user_agent: "Symfonium/9".into(),
    }
}

fn bound(token: Option<&str>) -> PlayBinding {
    PlayBinding {
        key: "x_phone".into(),
        token: token.map(str::to_string),
        video: "old".into(),
        ..Default::default()
    }
}

#[test]
fn a_token_goes_on_with_its_own_binding_and_a_new_one_starts_a_play() {
    let same = request(Some("e1.0"), "GET", None);
    assert_eq!(
        play_start(&same, Some("bytes=500-"), Some(&bound(Some("e1.0")))),
        PlayStart::Continue
    );
    assert_eq!(
        play_start(&same, None, Some(&bound(Some("e1.0")))),
        PlayStart::Continue
    );
    let restarted = request(Some("e1.1"), "GET", None);
    assert_eq!(
        play_start(&restarted, Some("bytes=0-"), Some(&bound(Some("e1.0")))),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&restarted, Some("bytes=0-0"), None),
        PlayStart::Start { switch: true }
    );
    // A new token picking up past the first byte binds what the song has, without a switch.
    assert_eq!(
        play_start(&restarted, Some("bytes=4096-"), None),
        PlayStart::Start { switch: false }
    );
}

#[test]
fn without_a_token_only_an_open_read_or_avplayers_probe_restarts_a_bound_play() {
    let app = request(None, "GET", None);
    assert_eq!(
        play_start(&app, Some("bytes=0-1"), None),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&app, Some("bytes=900-"), None),
        PlayStart::Start { switch: false }
    );
    let b = bound(None);
    assert_eq!(
        play_start(&app, None, Some(&b)),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&app, Some(""), Some(&b)),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&app, Some("bytes=0-"), Some(&b)),
        PlayStart::Start { switch: true }
    );
    assert_eq!(play_start(&app, Some("bytes=0-0"), Some(&b)), PlayStart::Continue);
    assert_eq!(play_start(&app, Some("bytes=0-1"), Some(&b)), PlayStart::Continue);
    assert_eq!(
        play_start(&app, Some("bytes=0-65535"), Some(&b)),
        PlayStart::Continue
    );
    assert_eq!(
        play_start(&app, Some("bytes=900-"), Some(&b)),
        PlayStart::Continue
    );
    let avplayer = StreamPlay {
        user_agent: "AppleCoreMedia/1.0.0.21E236 (iPhone; U; CPU OS 17_4 like Mac OS X)".into(),
        ..request(None, "GET", None)
    };
    assert_eq!(
        play_start(&avplayer, Some("bytes=0-1"), Some(&b)),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&avplayer, Some("bytes=0-4000000"), Some(&b)),
        PlayStart::Continue
    );
}

#[test]
fn an_older_octo_app_bound_to_a_video_is_never_switched() {
    let older = StreamPlay {
        octo_device: true,
        ..request(None, "GET", None)
    };
    let b = bound(None);
    for range in [None, Some("bytes=0-"), Some("bytes=0-0"), Some("bytes=300-")] {
        assert_eq!(
            play_start(&older, range, Some(&b)),
            PlayStart::Continue,
            "{range:?}"
        );
    }
    assert_eq!(play_start(&older, None, None), PlayStart::Start { switch: true });
}

#[test]
fn an_older_octo_apps_play_that_is_over_starts_again_and_its_offline_reads_take_the_plain_rule() {
    let older = StreamPlay {
        octo_device: true,
        ..request(None, "GET", None)
    };
    let over = PlayBinding {
        finished: true,
        ..bound(None)
    };
    assert_eq!(
        play_start(&older, Some("bytes=0-"), Some(&over)),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&older, None, Some(&over)),
        PlayStart::Start { switch: true }
    );
    // Its probes and later ranges still go on with the play.
    assert_eq!(
        play_start(&older, Some("bytes=0-0"), Some(&over)),
        PlayStart::Continue
    );
    assert_eq!(
        play_start(&older, Some("bytes=300-"), Some(&over)),
        PlayStart::Continue
    );
    // An offline read (save ahead, the prefetcher) takes the rule other apps take.
    let offline = StreamPlay {
        purpose: Some("offline".into()),
        ..older.clone()
    };
    assert_eq!(
        play_start(&offline, Some("bytes=0-"), Some(&bound(None))),
        PlayStart::Start { switch: true }
    );
    assert_eq!(
        play_start(&offline, Some("bytes=0-0"), Some(&bound(None))),
        PlayStart::Continue
    );
    assert_eq!(
        play_start(&offline, Some("bytes=900-"), Some(&bound(None))),
        PlayStart::Continue
    );
}

#[test]
fn a_head_or_a_scout_read_only_looks() {
    for play in [
        request(None, "HEAD", None),
        request(Some("e1.0"), "GET", Some("scout")),
        request(None, "GET", Some("scout")),
    ] {
        assert_eq!(play_start(&play, None, None), PlayStart::Peek);
        assert_eq!(
            play_start(&play, Some("bytes=0-"), Some(&bound(None))),
            PlayStart::Peek
        );
    }
    // An offline copy is a play like any other (its own key tells it apart).
    assert_eq!(
        play_start(&request(None, "GET", Some("offline")), None, None),
        PlayStart::Start { switch: true }
    );
}

fn song(artist: &str, title: &str) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some(artist.into()),
        title: Some(title.into()),
        ..Default::default()
    }
}

fn facts() -> StreamFacts {
    StreamFacts {
        size: Some(6_755_585),
        itag: Some("140".into()),
        ext: Some("m4a".into()),
        bit_rate: Some(129),
        ..Default::default()
    }
}

/// A song pinned to `video` by an older ranking, with that video's stream facts.
fn stale(registry: &ExternalIdRegistry, artist: &str, title: &str, video: &str) -> String {
    let id = registry.register(song(artist, title));
    registry.set_you_tube_id(&id, video);
    registry.remember_stream(&id, video, &facts());
    id
}

fn music_row(video: &str, artist: &str, title: &str) -> String {
    format!(
        r#"{{"tracks":[{{"videoId":"{video}","title":"{title}","artists":["{artist}"],"durationSeconds":200,"videoType":"MUSIC_VIDEO_TYPE_ATV"}}]}}"#
    )
}

fn ranked(video: &str) -> String {
    format!(r#"{{"video_id":"{video}","title":"T","duration":200,"rank":3}}"#)
}

async fn music_answers(shim: &MockServer, body: &str) {
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(shim)
        .await;
}

async fn search_answers(shim: &MockServer, status: u16, body: &str) {
    Mock::given(path("/search"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(shim)
        .await;
}

fn worker(registry: &Arc<ExternalIdRegistry>, shim: &MockServer) -> PinRecheck {
    PinRecheck::new(
        registry.clone(),
        Arc::new(YouTubeResolver::with_base_url(Some(&shim.uri()))),
    )
    .with_pause(Duration::ZERO)
}

async fn asked(shim: &MockServer) -> Vec<(String, String)> {
    shim.received_requests()
        .await
        .expect("recorded")
        .iter()
        .map(|r| (r.url.path().to_string(), r.url.query().unwrap_or("").to_string()))
        .collect()
}

/// What a play of the song does with a waiting video: only a request from the first byte takes
/// it, and the old video's copy is the one to drop.
fn play(registry: &ExternalIdRegistry, id: &str, range: Option<&str>) -> Option<String> {
    let routing = registry.lookup(id).expect("known");
    if starts_at_first_byte(range) {
        registry.apply_pending_video(&routing)
    } else {
        None
    }
}

#[test]
fn only_a_request_from_the_first_byte_to_the_end_starts_at_the_first_byte() {
    assert!(starts_at_first_byte(None));
    assert!(starts_at_first_byte(Some("")));
    assert!(starts_at_first_byte(Some("bytes=0-")));
    assert!(!starts_at_first_byte(Some("bytes=0-1")));
    assert!(!starts_at_first_byte(Some("bytes=1000-")));
    assert!(!starts_at_first_byte(Some("bytes=-500")));
}

#[tokio::test]
async fn a_stale_pin_the_new_pick_agrees_with_is_stamped_and_keeps_its_stream_facts() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-a", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    assert_eq!(registry.stale_pins(), std::slice::from_ref(&id));

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(
        (report.checked, report.kept, report.better, report.failed),
        (1, 1, 0, 0)
    );
    let routing = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(routing.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(routing.pending.as_ref().map(|p| p.video.as_str()), None);
    assert_eq!(routing.stream_facts(), facts());
    assert!(registry.stale_pins().is_empty());
}

#[tokio::test]
async fn a_different_pick_waits_for_a_play_from_the_first_byte() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-b", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    registry.remember_length(&id, Some(250), LengthSource::Video);

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;
    assert_eq!((report.checked, report.kept, report.better), (1, 0, 1));
    let waiting = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(waiting.pending.as_ref().map(|p| p.video.as_str()), Some("vid-b"));
    assert_eq!(waiting.you_tube_id.as_deref(), Some("vid-a"));

    // A play that picks up past the first byte still opens the old video.
    assert_eq!(play(&registry, &id, Some("bytes=1000-")), None);
    let mid = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(mid.you_tube_id.as_deref(), Some("vid-a"));
    assert_eq!(mid.pending.as_ref().map(|p| p.video.as_str()), Some("vid-b"));
    assert_eq!(mid.stream_facts(), facts());

    // A play from byte 0 opens the new one, with the old video's facts and length gone; the new
    // video's listed length, kept while it waited, is its length now.
    assert_eq!(play(&registry, &id, Some("bytes=0-")).as_deref(), Some("vid-a"));
    let now = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(now.you_tube_id.as_deref(), Some("vid-b"));
    assert_eq!(now.pending.as_ref().map(|p| p.video.as_str()), None);
    assert_eq!(now.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(
        now.stream_facts(),
        StreamFacts::default().with_listed_seconds(Some(200))
    );
    assert_eq!(now.shown_duration_source, LengthSource::None);
    assert_eq!(now.shown_duration, None);
}

#[tokio::test]
async fn the_old_video_is_not_left_to_drop_while_another_song_pins_it() {
    let registry = ExternalIdRegistry::in_memory();
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let _other = stale(&registry, "Daft Punk", "Emotion (Radio Edit)", "vid-a");
    assert!(registry.set_pending_video(&id, "vid-a", "vid-b", None));

    assert_eq!(play(&registry, &id, None), None);
    let now = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(now.you_tube_id.as_deref(), Some("vid-b"));
}

#[tokio::test]
async fn named_videos_are_never_looked_at() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-b", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = registry.register(SoulseekRouting {
        you_tube_id: Some("vid-a".into()),
        ..song("Daft Punk", "Emotion")
    });
    assert_eq!(
        registry.lookup(&id).expect("known").snapshot().video_pick,
        SoulseekRouting::VIDEO_NAMED
    );
    assert!(registry.stale_pins().is_empty());

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(report, PassReport::default());
    assert!(asked(&shim).await.is_empty());
}

#[tokio::test]
async fn a_busy_youtube_music_leaves_the_pin_unstamped_and_ends_the_pass() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(&shim)
        .await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(report.failed, 1);
    assert_eq!(asked(&shim).await.len(), 1, "the pass ended at the first");
    for id in [first, second] {
        assert_eq!(registry.lookup(&id).expect("known").snapshot().video_pick, 0);
    }
    assert_eq!(registry.stale_pins().len(), 2);
}

#[tokio::test]
async fn a_youtube_music_that_times_out_never_falls_back_to_the_search() {
    let shim = MockServer::start().await;
    Mock::given(path("/ytm/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(music_row("vid-b", "Daft Punk", "Emotion"))
                .set_delay(YouTubeResolver::MUSIC_TIMEOUT + Duration::from_millis(500)),
        )
        .mount(&shim)
        .await;
    search_answers(&shim, 200, &ranked("vid-b")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(report.failed, 1);
    assert!(asked(&shim).await.iter().all(|(p, _)| p == "/ytm/search"));
    let routing = registry.lookup(&id).expect("known").snapshot();
    assert_eq!((routing.video_pick, routing.pending.is_none()), (0, true));
}

#[tokio::test]
async fn a_refused_video_is_never_the_pending_pick() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-b", "Daft Punk", "Emotion")).await;
    search_answers(&shim, 404, r#"{"error":"no_hit"}"#).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    registry.refuse_video(&id, "vid-b");
    assert!(!registry.set_pending_video(&id, "vid-a", "vid-b", None));

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!((report.kept, report.better), (1, 0));
    let after = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(after.pending.as_ref().map(|p| p.video.as_str()), None);
    assert_eq!(after.you_tube_id.as_deref(), Some("vid-a"));
    // The search that decided was told to leave the refused video out.
    let searches: Vec<String> = asked(&shim)
        .await
        .into_iter()
        .filter(|(p, _)| p == "/search")
        .map(|(_, q)| q)
        .collect();
    assert_eq!(searches.len(), 1);
    assert!(searches[0].contains("skip=vid-b"), "{searches:?}");
}

#[tokio::test]
async fn nothing_better_anywhere_stamps_the_pin() {
    let shim = MockServer::start().await;
    music_answers(&shim, r#"{"tracks":[]}"#).await;
    search_answers(&shim, 404, r#"{"error":"no_hit"}"#).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!((report.kept, report.failed), (1, 0));
    let routing = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(routing.video_pick, SoulseekRouting::VIDEO_PICK);
    assert_eq!(routing.you_tube_id.as_deref(), Some("vid-a"));
}

#[tokio::test]
async fn a_failed_ranked_search_leaves_that_pin_and_the_pass_goes_on() {
    let shim = MockServer::start().await;
    music_answers(&shim, r#"{"tracks":[]}"#).await;
    search_answers(&shim, 500, "{}").await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!((report.checked, report.failed), (2, 2));
    for id in [first, second] {
        assert_eq!(registry.lookup(&id).expect("known").snapshot().video_pick, 0);
    }
}

#[tokio::test]
async fn a_busy_search_leaves_that_pin_unstamped_and_ends_the_pass() {
    let shim = MockServer::start().await;
    music_answers(&shim, r#"{"tracks":[]}"#).await;
    search_answers(&shim, 503, r#"{"error":"busy"}"#).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!((report.checked, report.failed), (1, 1));
    let requests = asked(&shim).await;
    assert_eq!(
        requests.iter().filter(|(p, _)| p == "/search").count(),
        1,
        "{requests:?}"
    );
    assert_eq!(requests.len(), 2, "the second pin was never looked at");
    for id in [first, second] {
        assert_eq!(registry.lookup(&id).expect("known").snapshot().video_pick, 0);
    }
}

#[tokio::test]
async fn an_unreachable_shim_ends_the_pass_after_the_first_pin() {
    // Nothing listens on port 1, so every connection is refused.
    let uri = "http://127.0.0.1:1".to_string();
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");
    let worker = PinRecheck::new(
        registry.clone(),
        Arc::new(YouTubeResolver::with_base_url(Some(&uri))),
    )
    .with_pause(Duration::ZERO);

    let report = worker.pass(&CancellationToken::new()).await;

    assert_eq!((report.checked, report.failed), (1, 1));
    for id in [first, second] {
        assert_eq!(registry.lookup(&id).expect("known").snapshot().video_pick, 0);
    }
}

#[tokio::test]
async fn a_non_json_answer_from_youtube_music_leaves_that_pin_and_the_pass_goes_on() {
    let shim = MockServer::start().await;
    music_answers(&shim, "<html>oops</html>").await;
    search_answers(&shim, 200, &ranked("vid-a")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!((report.checked, report.failed), (2, 2));
    let requests = asked(&shim).await;
    assert_eq!(requests.len(), 2, "both pins were asked, neither fell back");
    assert!(requests.iter().all(|(p, _)| p == "/ytm/search"));
    for id in [first, second] {
        assert_eq!(registry.lookup(&id).expect("known").snapshot().video_pick, 0);
    }
}

#[tokio::test]
async fn the_background_requests_say_so() {
    let shim = MockServer::start().await;
    music_answers(&shim, r#"{"tracks":[]}"#).await;
    search_answers(&shim, 200, &ranked("vid-a")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    stale(&registry, "Daft Punk", "Emotion", "vid-a");

    worker(&registry, &shim).pass(&CancellationToken::new()).await;

    let requests = asked(&shim).await;
    let music = requests
        .iter()
        .find(|(p, _)| p == "/ytm/search")
        .expect("music asked");
    assert!(music.1.split('&').any(|q| q == "bg=1"), "{music:?}");
    let search = requests
        .iter()
        .find(|(p, _)| p == "/search")
        .expect("search asked");
    assert!(search.1.split('&').any(|q| q == "bg=1"), "{search:?}");
    assert!(search.1.split('&').any(|q| q == "resolve=0"), "{search:?}");
}

#[tokio::test]
async fn a_song_a_background_pick_disagreed_with_is_rechecked_as_it_comes() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-b", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let recheck = Arc::new(worker(&registry, &shim));
    let token = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&recheck).run(token.clone()));
    registry.queue_recheck(&id);
    // Wait on the work: the recheck sets the better video waiting, with its listed length.
    loop {
        let r = registry.lookup(&id).expect("known").snapshot();
        if r.pending.is_some() {
            assert_eq!(r.pending.as_ref().map(|p| p.video.as_str()), Some("vid-b"));
            break;
        }
        tokio::task::yield_now().await;
    }
    token.cancel();
    run.await.expect("joins").expect("ends");
}

// ---- Pins a take marks ------------------------------------------------------------------------

const ISRC: &str = "FRZ039800212";

fn recordings() -> Vec<String> {
    vec!["rec-emotion".to_string()]
}

/// "Emotion" by Daft Punk with its catalog track's ISRC, pinned to `video` by the current ranking
/// and `video` marked another take; the queue the mark filled is emptied.
fn marked(registry: &ExternalIdRegistry, video: &str) -> String {
    let id = registry.register(SoulseekRouting {
        isrc: Some(ISRC.into()),
        ..song("Daft Punk", "Emotion")
    });
    registry.set_you_tube_id(&id, video);
    registry.stamp_pick(&id, video);
    registry.mark_take(&id, video, &recordings());
    registry.take_rechecks();
    id
}

async fn music_busy(shim: &MockServer) {
    Mock::given(path("/ytm/search"))
        .respond_with(ResponseTemplate::new(503).set_body_string(r#"{"error":"busy"}"#))
        .mount(shim)
        .await;
}

/// The marked branch runs for a pin the current ranking picked (3) and one the song was named
/// by (255), and replaces both at once with the song's row, never as a waiting video. Fails today:
/// the first is left waiting, the second never looked at.
#[tokio::test]
async fn the_marked_branch_replaces_a_current_or_a_named_pin_with_the_songs_row() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-row", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let current = marked(&registry, "vid-m");
    let named = registry.register(SoulseekRouting {
        isrc: Some(ISRC.into()),
        you_tube_id: Some("vid-n".into()),
        ..song("Daft Punk", "Emotion")
    });
    assert_eq!(
        registry.lookup(&named).expect("known").snapshot().video_pick,
        SoulseekRouting::VIDEO_NAMED
    );
    assert!(registry.mark_take(&named, "vid-n", &recordings()));
    let stale = registry.stale_pins();
    assert!(stale.contains(&current) && stale.contains(&named), "{stale:?}");

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(report.better, 2, "{report:?}");
    for id in [&current, &named] {
        let now = registry.lookup(id).expect("known").snapshot();
        assert_eq!(now.you_tube_id.as_deref(), Some("vid-row"));
        assert_eq!(now.pending, None, "replaced at once, never left waiting");
        assert_eq!(now.video_pick, SoulseekRouting::VIDEO_PICK);
    }
}

/// A marked hit is never a better pick for another pin of the track (stamped, never pending);
/// the take's proven video lands first, with no lookup. Fails today: the marked row is set waiting.
#[tokio::test]
async fn the_proven_video_lands_first_and_a_marked_hit_is_never_pending() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-m", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = marked(&registry, "vid-m");
    let older = registry.register(SoulseekRouting {
        isrc: Some(ISRC.into()),
        duration: Some(301),
        ..song("Daft Punk", "Emotion")
    });
    registry.set_you_tube_id(&older, "vid-old");

    worker(&registry, &shim).pass(&CancellationToken::new()).await;

    let after = registry.lookup(&older).expect("known").snapshot();
    assert_eq!(after.pending, None);
    assert_eq!(after.you_tube_id.as_deref(), Some("vid-old"));
    assert_eq!(
        after.video_pick,
        SoulseekRouting::VIDEO_PICK,
        "a marked hit is nothing better"
    );
    assert_eq!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("vid-m"),
        "its row is the marked video: the pin stays"
    );

    shim.reset().await;
    assert!(registry.other_takes().set_proven_video(ISRC, "vid-proof"));
    let recheck = worker(&registry, &shim);
    assert_eq!(recheck.check(&id).await, Checks::Better);
    assert_eq!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("vid-proof")
    );
    assert!(asked(&shim).await.is_empty());
}

/// A look at a marked pin is kept only when YouTube Music answered, and asked again once
/// the take changed (another video marked, then its proven video landing).
#[tokio::test]
async fn a_look_at_a_marked_pin_is_kept_only_for_an_answer_and_asked_again_when_the_take_changes() {
    let shim = MockServer::start().await;
    music_busy(&shim).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = marked(&registry, "vid-m");
    let recheck = worker(&registry, &shim);
    assert_eq!(recheck.check(&id).await, Checks::Stop);
    assert_eq!(recheck.check(&id).await, Checks::Stop);
    assert_eq!(asked(&shim).await.len(), 2, "a busy answer is no look");

    shim.reset().await;
    music_answers(&shim, &music_row("vid-m", "Daft Punk", "Emotion")).await;
    assert_eq!(recheck.check(&id).await, Checks::Kept);
    assert_eq!(recheck.check(&id).await, Checks::Kept);
    assert_eq!(asked(&shim).await.len(), 1, "an answer is kept for this take");

    // Another video marked raises the take's change number with no proven video: asked again.
    assert!(registry.mark_take(&id, "vid-other", &recordings()));
    assert_eq!(recheck.check(&id).await, Checks::Kept);
    assert_eq!(
        asked(&shim).await.len(),
        2,
        "the take changed, so YouTube Music is asked again"
    );

    assert!(registry.other_takes().set_proven_video(ISRC, "vid-proof"));
    assert_eq!(recheck.check(&id).await, Checks::Better);
    assert_eq!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("vid-proof")
    );
}

/// A Stop queues the song being checked and every one after it in the taken batch, in order.
/// Fails today: only the current one is queued again.
#[tokio::test]
async fn a_stop_queues_the_song_and_every_one_after_it_again() {
    let shim = MockServer::start().await;
    music_busy(&shim).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let first = stale(&registry, "Daft Punk", "Emotion", "vid-a");
    let second = stale(&registry, "Adele", "Hello", "vid-c");
    let third = stale(&registry, "Sade", "Smooth Operator", "vid-d");
    let ids = vec![first, second, third];

    let stopped = worker(&registry, &shim)
        .run_batch(&ids, &CancellationToken::new())
        .await;

    assert!(stopped);
    assert_eq!(asked(&shim).await.len(), 1);
    assert_eq!(registry.take_rechecks(), ids);
}

/// A start pass the shim stopped queues every marked pin it did not finish, and no other.
#[tokio::test]
async fn a_stopped_start_pass_queues_the_marked_pins_it_did_not_reach() {
    let shim = MockServer::start().await;
    music_busy(&shim).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let _plain = stale(&registry, "Adele", "Hello", "vid-c");
    let one = marked(&registry, "vid-m");
    let two = registry.register(SoulseekRouting {
        isrc: Some(ISRC.into()),
        duration: Some(301),
        ..song("Daft Punk", "Emotion")
    });
    registry.set_you_tube_id(&two, "vid-n");
    assert!(registry.mark_take(&two, "vid-n", &recordings()));
    registry.take_rechecks();

    let report = worker(&registry, &shim).pass(&CancellationToken::new()).await;

    assert_eq!(report.failed, 1);
    let mut queued = registry.take_rechecks();
    queued.sort();
    let mut wanted = vec![one, two];
    wanted.sort();
    assert_eq!(queued, wanted);
}

/// The recheck of a marked pin passes over a proven video YouTube confirmed gone that the take
/// store still names, and takes the song's row.
#[tokio::test]
async fn the_marked_recheck_passes_over_a_proven_video_youtube_confirmed_gone() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-row", "Daft Punk", "Emotion")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let id = marked(&registry, "vid-m");
    assert!(registry.other_takes().set_proven_video(ISRC, "vid-gone"));
    registry.set_gone_check(Arc::new(|video: &str| video == "vid-gone"));

    assert_eq!(worker(&registry, &shim).check(&id).await, Checks::Better);

    assert_eq!(
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .you_tube_id
            .as_deref(),
        Some("vid-row")
    );
}

#[tokio::test]
async fn a_whole_pass_keeps_looks_only_for_marked_pins() {
    let shim = MockServer::start().await;
    music_answers(&shim, &music_row("vid-m", "Daft Punk", "Emotion")).await;
    search_answers(&shim, 200, &ranked("vid-x")).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let marked_id = marked(&registry, "vid-m");
    let first = stale(&registry, "Adele", "Hello", "vid-c");
    let second = stale(&registry, "Sade", "Smooth Operator", "vid-d");
    let recheck = worker(&registry, &shim);
    for id in [&marked_id, &first, &second] {
        recheck.looked.lock().insert(id.to_string(), 0);
    }

    let report = recheck.pass(&CancellationToken::new()).await;

    assert_eq!(report.failed, 0, "{report:?}");
    let looked = recheck.looked.lock();
    assert_eq!(looked.len(), 1, "{looked:?}");
    assert!(looked.contains_key(&marked_id));
}

#[tokio::test]
async fn a_stopped_pass_lets_go_of_no_look() {
    let shim = MockServer::start().await;
    music_busy(&shim).await;
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    let marked_id = marked(&registry, "vid-m");
    let first = stale(&registry, "Adele", "Hello", "vid-c");
    let second = stale(&registry, "Sade", "Smooth Operator", "vid-d");
    let recheck = worker(&registry, &shim);
    for id in [&marked_id, &first, &second] {
        recheck.looked.lock().insert(id.to_string(), 0);
    }

    recheck.pass(&CancellationToken::new()).await;

    assert_eq!(
        recheck.looked.lock().len(),
        3,
        "a pass the shim stopped forgets nothing"
    );
}
