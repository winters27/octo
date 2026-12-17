#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

use chrono::Utc;
use octo_core::soulseek::RoutingKind;
use tokio::sync::Notify;

use super::*;
use crate::services::soulseek::StreamChoice;
use crate::services::you_tube::YouTubeHit;
use crate::services::you_tube::you_tube_resolver::{LoudnessCompletion, LoudnessSetAnswer};

/// Waits, at most 5 s, until `ready` holds, yielding between looks.
async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("in time");
}

/// The shim, as a table: what `/facts` answers, what a pick finds, what it says it can do, and
/// what was asked. A pick lands as the play's own (adopting a pin). Its loudness endpoints, as
/// the real ones, never count as "an answer" for `next_answer`; `/loudness/done` answers what was
/// fed, else (as the real shim does with nothing queued or measured, `pending` 0) an empty list
/// of its run at once, else holds until something is fed.
#[derive(Default)]
struct FakeShim {
    registry: Mutex<Option<Arc<ExternalIdRegistry>>>,
    facts: Mutex<HashMap<String, Lookup<StreamFacts>>>,
    hits: Mutex<HashMap<String, YouTubeHit>>,
    busy_picks: AtomicUsize,
    features: Mutex<ShimFeatures>,
    epoch: AtomicU64,
    asked: Mutex<Vec<String>>,
    lanes: Mutex<Vec<Lane>>,
    picking: AtomicUsize,
    most_picking: AtomicUsize,
    sets: Mutex<Vec<(String, LoudnessClass, Vec<String>)>>,
    set_answer: Mutex<LoudnessSetAnswer>,
    refuse_sets: AtomicBool,
    done: Mutex<VecDeque<Result<LoudnessDone, Failure>>>,
    done_asks: AtomicUsize,
    /// Each `/loudness/done` asked: its `boot` and `after`.
    done_calls: Mutex<Vec<(Option<String>, u64)>>,
    /// Measurements queued or running in the shim: above 0, a request with nothing fed holds.
    pending: AtomicU64,
    /// The run and last number the fed answers named.
    run: Mutex<(String, u64)>,
    done_wake: Notify,
    answered: Notify,
    rate_limited_secs: AtomicU64,
}

impl FakeShim {
    fn listing(features: &[&str]) -> ShimFeatures {
        ShimFeatures::Listed {
            features: features.iter().map(|f| f.to_string()).collect(),
            shim: "2".into(),
            ytdlp: "2026.11.13".into(),
            boot: "b1".into(),
        }
    }

    /// One answer of another endpoint (a `/facts`, a `/health`).
    fn another_answer(&self) {
        self.answered.notify_waiters();
    }

    fn feed(&self, answer: LoudnessDone) {
        self.done.lock().push_back(Ok(answer));
        self.done_wake.notify_one();
    }
}

#[async_trait]
impl StreamFactsSource for FakeShim {
    async fn facts(&self, video_id: &str) -> Lookup<StreamFacts> {
        self.asked.lock().push(format!("facts {video_id}"));
        self.another_answer();
        self.facts.lock().get(video_id).cloned().unwrap_or(Lookup::None)
    }

    async fn pick(&self, id: &str, routing: &SharedRouting, lane: Lane) -> VideoPick {
        let now = self.picking.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_picking.fetch_max(now, Ordering::SeqCst);
        self.lanes.lock().push(lane);
        tokio::task::yield_now().await;
        let title = routing.snapshot().title.unwrap_or_default();
        self.asked.lock().push(format!("pick {title}"));
        self.picking.fetch_sub(1, Ordering::SeqCst);
        if self.busy_picks.load(Ordering::SeqCst) > 0 {
            self.busy_picks.fetch_sub(1, Ordering::SeqCst);
            return VideoPick::Busy;
        }
        let Some(hit) = self.hits.lock().get(&title).cloned() else {
            return VideoPick::None;
        };
        let registry = self.registry.lock().clone().expect("a registry");
        if registry.remember_hit_from(id, &hit) {
            VideoPick::Picked(hit)
        } else {
            match registry.adopt_pin(id, &hit.video_id) {
                Some(adopted) => VideoPick::Picked(YouTubeHit {
                    video_id: adopted,
                    ..Default::default()
                }),
                None => VideoPick::None,
            }
        }
    }

    fn features(&self) -> ShimFeatures {
        self.features.lock().clone()
    }

    fn features_epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    async fn next_answer(&self) {
        self.answered.notified().await;
    }

    async fn loudness_set(
        &self,
        caller: &str,
        class: LoudnessClass,
        videos: &[String],
    ) -> Result<LoudnessSetAnswer, Failure> {
        self.sets
            .lock()
            .push((caller.to_string(), class, videos.to_vec()));
        if self.refuse_sets.load(Ordering::SeqCst) {
            return Err(Failure::Refused);
        }
        Ok(self.set_answer.lock().clone())
    }

    async fn loudness_done(&self, boot: Option<&str>, after: u64) -> Result<LoudnessDone, Failure> {
        self.done_asks.fetch_add(1, Ordering::SeqCst);
        self.done_calls.lock().push((boot.map(str::to_string), after));
        loop {
            if let Some(answer) = self.done.lock().pop_front() {
                if let Ok(done) = &answer {
                    *self.run.lock() = (done.boot.clone(), done.seq);
                }
                return answer;
            }
            if self.pending.load(Ordering::SeqCst) == 0 {
                let (run, seq) = self.run.lock().clone();
                return Ok(LoudnessDone {
                    boot: if run.is_empty() { "b1".into() } else { run },
                    seq,
                    ..Default::default()
                });
            }
            self.done_wake.notified().await;
        }
    }

    fn rate_limited_for(&self) -> Option<u64> {
        let secs = self.rate_limited_secs.load(Ordering::SeqCst);
        (secs > 0).then_some(secs)
    }
}

fn song(artist: &str, title: &str) -> SoulseekRouting {
    SoulseekRouting {
        kind: RoutingKind::Song,
        artist: Some(artist.into()),
        title: Some(title.into()),
        duration: Some(417),
        ..Default::default()
    }
}

fn sized(size: u64) -> StreamFacts {
    StreamFacts {
        size: Some(size),
        itag: Some("140".into()),
        ext: Some("m4a".into()),
        bit_rate: Some(129),
        ..Default::default()
    }
}

fn hit(video: &str, seconds: i32) -> YouTubeHit {
    YouTubeHit {
        video_id: video.into(),
        duration: Some(seconds),
        stream: sized(7_000_000),
        ..Default::default()
    }
}

fn over(shim: FakeShim, rate: usize) -> (Arc<ExternalIdRegistry>, Arc<FakeShim>, Arc<StreamSizeWarmer>) {
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    *shim.registry.lock() = Some(Arc::clone(&registry));
    let shim = Arc::new(shim);
    let warmer = StreamSizeWarmer::new(Arc::clone(&registry), shim.clone())
        .with_per_minute(Arc::new(move || rate))
        .shared();
    (registry, shim, warmer)
}

fn warmer_over(shim: FakeShim) -> (Arc<ExternalIdRegistry>, Arc<FakeShim>, Arc<StreamSizeWarmer>) {
    over(shim, PER_MINUTE)
}

fn completion(seq: u64, video: &str, gain: f64) -> LoudnessCompletion {
    LoudnessCompletion {
        seq,
        video: video.into(),
        state: CompletionState::Known(Loudness {
            track_gain: gain,
            track_peak: Some(0.98),
        }),
    }
}

#[test]
fn the_rate_window_lets_thirty_a_minute_start() {
    let t0 = Instant::now();
    let mut window = RateWindow::new(30);
    for i in 0..30 {
        assert_eq!(
            window.wait_before_next(t0 + Duration::from_millis(i as u64)),
            None,
            "start {i}"
        );
    }
    let at = t0 + Duration::from_secs(10);
    assert_eq!(window.wait_before_next(at), Some(Duration::from_secs(50)));
    assert!(window.try_start(t0 + Duration::from_secs(60)));
}

#[tokio::test]
async fn a_pinned_song_is_sized_from_one_facts_call() {
    let shim = FakeShim::default();
    shim.facts.lock().insert(
        "vid-a".into(),
        Lookup::Found(StreamFacts {
            seconds: Some(465),
            seconds_from: Some(octo_core::soulseek::stream_facts::SecondsFrom::Stream),
            seconds_itag: Some("140".into()),
            ..sized(6_755_585)
        }),
    );
    *shim.features.lock() = FakeShim::listing(&["seconds"]);
    let (registry, shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Daft Punk", "Emotion"));
    registry.set_you_tube_id(&id, "vid-a");

    assert!(warmer.want(&id, true));
    assert_eq!(warmer.warm_one(&id).await, Outcome::Answered);

    let r = registry.lookup(&id).expect("known").snapshot();
    assert_eq!((r.stream_size, r.stream_seconds), (Some(6_755_585), Some(465)));
    assert_eq!(*shim.asked.lock(), vec!["facts vid-a".to_string()]);
}

#[tokio::test]
async fn an_unpinned_song_gets_the_plays_own_pick_and_never_its_mint_length_written() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Emotion".into(), hit("vid-b", 416));
    let (registry, _shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Daft Punk", "Emotion"));

    assert!(warmer.want(&id, true));
    warmer.warm_one(&id).await;

    let r = registry.lookup(&id).expect("known").snapshot();
    assert_eq!(r.you_tube_id.as_deref(), Some("vid-b"));
    assert_eq!((r.duration, r.stream_seconds), (Some(417), Some(416)));
    assert_eq!(r.stream_size, Some(7_000_000));
}

#[tokio::test]
async fn a_long_answer_never_searches() {
    let (registry, shim, warmer) = warmer_over(FakeShim::default());
    let ids: Vec<String> = (0..=SEARCH_LISTING_MAX)
        .map(|i| registry.register(song("Artist", &format!("Unpinned {i}"))))
        .collect();
    warmer
        .listing(async {
            for id in &ids {
                warmer.outside_listed(id);
                let raw = registry.row_facts_raw(id).expect("a song");
                warmer.facts_wanted(id, warmer.wanted_of(&raw));
            }
        })
        .await;
    assert!(
        warmer.queues.lock().queued.is_empty(),
        "no search per row of a long list"
    );
    assert!(shim.asked.lock().is_empty());
}

#[test]
fn the_facts_queue_gets_one_turn_in_four() {
    let mut queues = Queues::default();
    for i in 0..4 {
        queues.size.push_back(format!("s{i}"));
        queues.queued.insert(format!("s{i}"), Which::Size);
    }
    for i in 0..2 {
        queues.facts.push_back(format!("f{i}"));
        queues.queued.insert(format!("f{i}"), Which::Facts);
    }
    let order: Vec<String> = std::iter::from_fn(|| queues.pop()).collect();
    assert_eq!(order, ["s0", "s1", "s2", "f0", "s3", "f1"]);
}

#[tokio::test]
async fn a_size_want_that_now_lacks_a_length_moves_to_the_facts_queue() {
    let (registry, shim, warmer) = warmer_over(FakeShim::default());
    let id = registry.register(song("Justice", "Genesis"));
    registry.set_you_tube_id(&id, "vid-c");
    // The shim names no lengths yet: a size want.
    assert!(warmer.want(&id, false));
    assert_eq!(warmer.queues.lock().queued.get(&id).copied(), Some(Which::Size));
    *shim.features.lock() = FakeShim::listing(&["seconds"]);
    assert!(warmer.want(&id, false));
    let queues = warmer.queues.lock();
    assert_eq!(queues.queued.get(&id).copied(), Some(Which::Facts));
    assert!(queues.size.is_empty() && queues.facts.len() == 1);
}

#[tokio::test]
async fn an_answered_miss_is_not_asked_again_until_the_shim_changes() {
    let shim = FakeShim::default();
    *shim.features.lock() = FakeShim::listing(&["seconds"]);
    let (registry, shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Velvet", "Static"));
    registry.set_you_tube_id(&id, "gone");
    assert!(warmer.want(&id, false));
    assert_eq!(warmer.warm_one(&id).await, Outcome::Miss);
    warmer.done(&id, Outcome::Miss, false);
    assert!(!warmer.want(&id, false), "answered: none");
    // A new shim or yt-dlp version ends the memo.
    shim.epoch.fetch_add(1, Ordering::SeqCst);
    assert!(warmer.want(&id, false));
}

#[test]
fn only_failures_the_shim_could_not_answer_open_the_breaker_and_one_scout_closes_it() {
    let mut breaker = Breaker::default();
    for _ in 0..BREAKER_MISSES * 2 {
        breaker.record(Outcome::Miss);
    }
    assert!(!breaker.is_open(), "empty answers are answers");
    for _ in 0..BREAKER_MISSES - 1 {
        breaker.record(Outcome::Transient);
    }
    assert!(!breaker.is_open());
    assert!(breaker.record(Outcome::Transient));
    assert!(breaker.take_scout());
    assert!(!breaker.take_scout(), "one scout at a time");
    breaker.record(Outcome::Answered);
    breaker.scout_done();
    assert!(!breaker.is_open());
}

#[tokio::test]
async fn zero_a_minute_and_a_zero_wait_start_no_flight() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Genesis".into(), hit("vid-g", 234));
    let (registry, shim, off) = over(shim, 0);
    let id = registry.register(song("Justice", "Genesis"));
    off.settle_now(&id, Duration::from_secs(5)).await;
    assert!(shim.lanes.lock().is_empty());
    assert!(!off.want(&id, true));

    let (registry, shim, warmer) = warmer_over(FakeShim::default());
    let id = registry.register(song("Justice", "Genesis"));
    warmer.settle_now(&id, Duration::ZERO).await;
    assert!(shim.lanes.lock().is_empty(), "no wait: a want, nothing asked now");
    assert!(warmer.queues.lock().queued.contains_key(&id));
}

#[tokio::test]
async fn settle_asks_no_length_of_a_shim_that_names_none() {
    let (registry, shim, warmer) = warmer_over(FakeShim::default());
    *shim.features.lock() = ShimFeatures::None;
    let id = registry.register(song("Mr. Oizo", "Positif"));
    registry.set_you_tube_id(&id, "pinned");
    warmer.settle_now(&id, Duration::from_secs(5)).await;
    assert!(shim.asked.lock().is_empty());
    assert!(warmer.queues.lock().queued.is_empty());
}

#[tokio::test]
async fn settle_picks_on_the_urgent_tier_and_lands_the_length() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Positif".into(), hit("WM8bTdBs-cw", 465));
    let (registry, shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Mr. Oizo", "Positif"));
    warmer.settle_now(&id, Duration::from_secs(5)).await;
    assert_eq!(*shim.lanes.lock(), vec![Lane::Urgent]);
    assert_eq!(registry.row_facts_raw(&id).expect("a song").seconds, Some(465));
}

#[tokio::test]
async fn a_settle_joins_the_plays_own_pick_and_asks_nothing_itself() {
    let (registry, shim, warmer) = warmer_over(FakeShim::default());
    let id = registry.register(song("Mr. Oizo", "Positif"));
    let flight = warmer.flights().play(&id);
    let settle = {
        let (warmer, id) = (Arc::clone(&warmer), id.clone());
        tokio::spawn(async move { warmer.settle_now(&id, Duration::from_secs(5)).await })
    };
    // Parked until the settle joined the play's pick.
    until(|| warmer.joins.load(Ordering::SeqCst) == 1).await;
    assert!(registry.remember_hit(
        &id,
        "played",
        &StreamFacts::default().with_listed_seconds(Some(465))
    ));
    flight.land(FlightEnd::Picked("played".into()));
    tokio::time::timeout(Duration::from_secs(5), settle)
        .await
        .expect("in time")
        .expect("settled");
    assert!(shim.lanes.lock().is_empty(), "one pick in all");
}

#[tokio::test]
async fn a_joined_play_pick_that_could_not_answer_leaves_settle_to_pick_itself() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Positif".into(), hit("vid-p", 465));
    let (registry, shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Mr. Oizo", "Positif"));
    let flight = warmer.flights().play(&id);
    let settle = {
        let (warmer, id) = (Arc::clone(&warmer), id.clone());
        tokio::spawn(async move { warmer.settle_now(&id, Duration::from_secs(5)).await })
    };
    until(|| warmer.joins.load(Ordering::SeqCst) == 1).await;
    flight.land(FlightEnd::Busy);
    tokio::time::timeout(Duration::from_secs(5), settle)
        .await
        .expect("in time")
        .expect("settled");
    assert_eq!(*shim.lanes.lock(), vec![Lane::Urgent]);
}

#[tokio::test]
async fn twenty_waiting_song_reads_pick_one_at_a_time_on_the_urgent_tier() {
    let shim = FakeShim::default();
    for i in 0..20 {
        shim.hits
            .lock()
            .insert(format!("Song {i}"), hit(&format!("v{i}"), 200 + i));
    }
    let (registry, shim, warmer) = over(shim, 100);
    let ids: Vec<String> = (0..20)
        .map(|i| registry.register(song("Artist", &format!("Song {i}"))))
        .collect();
    let settles: Vec<_> = ids
        .iter()
        .map(|id| {
            let (warmer, id) = (Arc::clone(&warmer), id.clone());
            tokio::spawn(async move { warmer.settle_now(&id, Duration::from_secs(5)).await })
        })
        .collect();
    for settle in settles {
        settle.await.expect("settled");
    }
    assert_eq!(
        shim.most_picking.load(Ordering::SeqCst),
        1,
        "settle's gate of one held"
    );
    assert!(shim.lanes.lock().iter().all(|lane| *lane == Lane::Urgent));
}

#[tokio::test]
async fn settle_and_the_queue_share_one_minute_of_starts() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("One".into(), hit("v1", 201));
    shim.hits.lock().insert("Two".into(), hit("v2", 202));
    let (registry, shim, warmer) = over(shim, 1);
    let one = registry.register(song("A", "One"));
    let two = registry.register(song("A", "Two"));
    warmer.settle_now(&one, Duration::from_secs(5)).await;
    warmer.settle_now(&two, Duration::from_secs(5)).await;
    assert_eq!(shim.lanes.lock().len(), 1, "the second became a want");
    assert!(warmer.queues.lock().queued.contains_key(&two));
}

#[tokio::test]
async fn a_waiting_choice_with_no_length_gets_that_videos_facts_on_its_record() {
    let shim = FakeShim::default();
    *shim.features.lock() = FakeShim::listing(&["seconds"]);
    shim.facts.lock().insert(
        "chosen".into(),
        Lookup::Found(StreamFacts {
            seconds: Some(250),
            ..Default::default()
        }),
    );
    let (registry, _shim, warmer) = warmer_over(shim);
    let id = registry.register(song("Drake", "Started"));
    registry.set_you_tube_id(&id, "old");
    registry
        .choose_stream_video(
            &id,
            StreamChoice {
                video: "chosen".into(),
                by: "ede".into(),
                at: Utc::now(),
                ..Default::default()
            },
        )
        .expect("stored");
    warmer.settle_now(&id, Duration::from_secs(5)).await;
    assert_eq!(registry.row_facts_raw(&id).expect("a song").seconds, Some(250));
}

/// Two songs pinned, the shim measuring loudness, the feed running.
async fn feeding(
    shim: FakeShim,
) -> (
    Arc<ExternalIdRegistry>,
    Arc<FakeShim>,
    Arc<StreamSizeWarmer>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
    [String; 2],
) {
    *shim.features.lock() = FakeShim::listing(&["seconds", "loudness"]);
    let (registry, shim, warmer) = warmer_over(shim);
    let next = registry.register(song("A", "Next"));
    registry.set_you_tube_id(&next, "n1");
    let other = registry.register(song("B", "Other"));
    registry.set_you_tube_id(&other, "o1");
    let token = CancellationToken::new();
    let feed = tokio::spawn(Arc::clone(&warmer).run_loudness_feed(token.clone()));
    (registry, shim, warmer, token, feed, [next, other])
}

async fn stop(shim: &FakeShim, token: CancellationToken, feed: tokio::task::JoinHandle<anyhow::Result<()>>) {
    token.cancel();
    shim.done_wake.notify_one();
    tokio::time::timeout(Duration::from_secs(5), feed)
        .await
        .expect("in time")
        .expect("joins")
        .expect("ends cleanly");
}

#[tokio::test]
async fn loudness_asks_are_kept_per_caller_and_a_completion_reaches_the_song_and_stamps_it() {
    let shim = FakeShim::default();
    *shim.set_answer.lock() = LoudnessSetAnswer {
        queued: vec!["n1".into()],
        ..Default::default()
    };
    // Measurements wait in the shim: the feed's request holds until an answer is fed.
    shim.pending.store(1, Ordering::SeqCst);
    let (registry, shim, warmer, token, feed, [next, other]) = feeding(shim).await;
    warmer.ask_loudness_for(
        "alice|10.0.0.1|octo",
        LoudnessClass::Next,
        std::slice::from_ref(&next),
    );
    warmer.ask_loudness_for(
        "bob|10.0.0.2|feishin",
        LoudnessClass::Next,
        std::slice::from_ref(&other),
    );
    // Each caller's ask reaches the shim as its own set before anything it asked is measured.
    let (alice, bob) = (
        loudness_caller("alice|10.0.0.1|octo"),
        loudness_caller("bob|10.0.0.2|feishin"),
    );
    until(|| {
        let sets = shim.sets.lock();
        sets.iter()
            .any(|(caller, _, videos)| *caller == alice && videos == &["n1".to_string()])
            && sets
                .iter()
                .any(|(caller, _, videos)| *caller == bob && videos == &["o1".to_string()])
    })
    .await;
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        seq: 0,
        restarted: true,
        ..Default::default()
    });
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        seq: 1,
        done: vec![completion(1, "n1", -6.5)],
        ..Default::default()
    });
    until(|| {
        registry
            .lookup(&next)
            .expect("known")
            .snapshot()
            .track_gain
            .is_some()
    })
    .await;
    let r = registry.lookup(&next).expect("known").snapshot();
    assert_eq!(r.track_gain, Some(-6.5));
    assert!(
        r.facts_changed_at.is_some(),
        "the list's changed moves before the song plays"
    );
    // The completed next ask is done with that video.
    assert!(
        warmer
            .loudness
            .lock()
            .asks
            .get(&(alice.clone(), LoudnessClass::Next))
            .is_none()
    );
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn an_ask_the_shim_refuses_is_dropped_and_other_answers_never_send_it_again() {
    let shim = FakeShim::default();
    shim.refuse_sets.store(true, Ordering::SeqCst);
    let (_registry, shim, warmer, token, feed, [next, _]) = feeding(shim).await;
    warmer.ask_loudness_for("alice|10.0.0.1|octo", LoudnessClass::Next, &[next]);
    until(|| shim.sets.lock().len() == 1).await;
    for _ in 0..50 {
        shim.another_answer();
        tokio::task::yield_now().await;
    }
    assert_eq!(shim.sets.lock().len(), 1, "a refused ask is sent once");
    assert!(
        shim.done_asks.load(Ordering::SeqCst) <= 2,
        "the feed stays parked"
    );
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn a_wake_fired_before_the_feed_parks_is_not_lost() {
    let shim = FakeShim::default();
    // A new run, then nothing queued (the feed would park), then a completion.
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        seq: 1,
        done: vec![completion(1, "n1", -4.0)],
        ..Default::default()
    });
    let registry = Arc::new(ExternalIdRegistry::in_memory());
    *shim.registry.lock() = Some(Arc::clone(&registry));
    *shim.features.lock() = FakeShim::listing(&["loudness"]);
    let shim = Arc::new(shim);
    let warmer = StreamSizeWarmer::new(Arc::clone(&registry), shim.clone()).shared();
    let id = registry.register(song("A", "Next"));
    registry.set_you_tube_id(&id, "n1");
    // The play's interest lands before the feed has parked even once.
    warmer.note_interest("n1", &id, true);
    let token = CancellationToken::new();
    let feed = tokio::spawn(Arc::clone(&warmer).run_loudness_feed(token.clone()));
    until(|| {
        registry
            .lookup(&id)
            .expect("known")
            .snapshot()
            .track_gain
            .is_some()
    })
    .await;
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn a_restart_and_a_lost_ring_send_the_asks_again_and_a_lost_answer_applies_what_it_carries() {
    let shim = FakeShim::default();
    shim.pending.store(1, Ordering::SeqCst);
    let (registry, shim, warmer, token, feed, [next, other]) = feeding(shim).await;
    warmer.ask_loudness_for(
        "alice|10.0.0.1|octo",
        LoudnessClass::List,
        std::slice::from_ref(&other),
    );
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    until(|| !shim.sets.lock().is_empty()).await;
    let first = shim.sets.lock().len();
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        seq: 9,
        lost: true,
        done: vec![completion(9, "n1", -3.0)],
        ..Default::default()
    });
    until(|| registry.lookup(&next).expect("known").snapshot().track_gain == Some(-3.0)).await;
    until(|| shim.sets.lock().len() > first).await;
    // After `lost`, the feed goes on from the answer's own number.
    until(|| shim.done_calls.lock().last() == Some(&(Some("b1".to_string()), 9))).await;
    shim.feed(LoudnessDone {
        boot: "b2".into(),
        restarted: true,
        ..Default::default()
    });
    let lost = shim.sets.lock().len();
    until(|| shim.sets.lock().len() > lost).await;
    // A new run starts from its first completion.
    until(|| shim.done_calls.lock().last() == Some(&(Some("b2".to_string()), 0))).await;
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn the_feed_asks_from_the_last_number_it_applied() {
    let shim = FakeShim::default();
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        seq: 1,
        done: vec![completion(1, "n1", -5.0)],
        ..Default::default()
    });
    let (_registry, shim, _warmer, token, feed, _) = feeding(shim).await;
    until(|| shim.done_calls.lock().len() == 3).await;
    assert_eq!(
        *shim.done_calls.lock(),
        vec![
            (None, 0),
            (Some("b1".to_string()), 0),
            (Some("b1".to_string()), 1)
        ]
    );
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn an_idle_feed_parks_and_a_set_that_queued_something_asks_exactly_once_more() {
    let shim = FakeShim::default();
    let (_registry, shim, warmer, token, feed, [next, _]) = feeding(shim).await;
    // The new run's answer, then the idle answer: parked.
    until(|| shim.done_asks.load(Ordering::SeqCst) == 2).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shim.done_asks.load(Ordering::SeqCst),
        2,
        "an idle feed asks nothing more"
    );
    *shim.set_answer.lock() = LoudnessSetAnswer {
        queued: vec!["n1".into()],
        ..Default::default()
    };
    warmer.ask_loudness_for("alice|10.0.0.1|octo", LoudnessClass::Next, &[next]);
    until(|| shim.done_asks.load(Ordering::SeqCst) == 3).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shim.done_asks.load(Ordering::SeqCst),
        3,
        "one more request, then parked again"
    );
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn two_new_runs_in_a_row_wait_for_another_answer_of_the_shim() {
    let shim = FakeShim::default();
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        restarted: true,
        ..Default::default()
    });
    let (_registry, shim, _warmer, token, feed, _) = feeding(shim).await;
    until(|| shim.done_asks.load(Ordering::SeqCst) == 2).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shim.done_asks.load(Ordering::SeqCst),
        2,
        "the second new run waits"
    );
    until(|| {
        shim.another_answer();
        shim.done_asks.load(Ordering::SeqCst) == 3
    })
    .await;
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn a_new_run_clears_queued_marks_and_askers_no_kept_ask_names() {
    let shim = FakeShim::default();
    shim.pending.store(1, Ordering::SeqCst);
    let (registry, shim, warmer, token, feed, [next, other]) = feeding(shim).await;
    shim.feed(LoudnessDone {
        boot: "b1".into(),
        ..Default::default()
    });
    let queued = StreamFacts {
        loudness: LoudnessState::Queued,
        ..Default::default()
    };
    registry.remember_stream(&next, "n1", &queued);
    warmer.note_interest("o1", &other, false);
    warmer.ask_loudness("c", LoudnessClass::List, &[(next.clone(), "n1".to_string())]);
    shim.feed(LoudnessDone {
        boot: "b2".into(),
        restarted: true,
        ..Default::default()
    });
    until(|| registry.lookup(&next).expect("known").snapshot().stream_loudness == LoudnessState::None).await;
    let (kept, old) = {
        let asks = warmer.loudness.lock();
        (asks.interest.contains_key("n1"), asks.interest.contains_key("o1"))
    };
    assert!(kept, "a kept ask's video keeps its askers");
    assert!(!old, "a play's interest of the old run goes");
    stop(&shim, token, feed).await;
}

/// One answer that lists the song `id`, its row going out without what it lacks.
async fn list_once(warmer: &StreamSizeWarmer, registry: &ExternalIdRegistry, id: &str) {
    warmer
        .listing(async {
            warmer.outside_listed(id);
            let raw = registry.row_facts_raw(id).expect("a song");
            warmer.facts_wanted(id, warmer.wanted_of(&raw));
        })
        .await;
}

#[tokio::test]
async fn a_queued_mark_nobody_waits_on_ends_at_none_and_is_not_queued_again() {
    let shim = FakeShim::default();
    *shim.features.lock() = FakeShim::listing(&["seconds", "loudness"]);
    shim.facts.lock().insert(
        "q1".into(),
        Lookup::Found(StreamFacts {
            seconds: Some(300),
            ..sized(5_000_000)
        }),
    );
    let (registry, _shim, warmer) = warmer_over(shim);
    let id = registry.register(song("A", "Queued"));
    registry.set_you_tube_id(&id, "q1");
    registry.remember_stream(
        &id,
        "q1",
        &StreamFacts {
            loudness: LoudnessState::Queued,
            ..Default::default()
        },
    );
    list_once(&warmer, &registry, &id).await;
    assert!(warmer.queues.lock().queued.contains_key(&id));
    let outcome = warmer.warm_one(&id).await;
    warmer.done(&id, outcome, false);
    assert_eq!(
        registry.lookup(&id).expect("known").snapshot().stream_loudness,
        LoudnessState::None
    );
    list_once(&warmer, &registry, &id).await;
    assert!(warmer.queues.lock().queued.is_empty(), "nothing is lacking now");
}

#[tokio::test]
async fn a_song_whose_gain_is_known_is_not_asked_and_its_next_ask_goes_empty() {
    let shim = FakeShim::default();
    let (registry, shim, warmer, token, feed, [next, _]) = feeding(shim).await;
    registry.remember_stream(
        &next,
        "n1",
        &StreamFacts {
            track_gain: Some(-6.0),
            track_peak: Some(0.9),
            loudness: LoudnessState::Known,
            ..Default::default()
        },
    );
    warmer.ask_loudness_for("alice|10.0.0.1|octo", LoudnessClass::Next, &[next]);
    let alice = loudness_caller("alice|10.0.0.1|octo");
    until(|| {
        shim.sets.lock().iter().any(|(caller, class, videos)| {
            *caller == alice && *class == LoudnessClass::Next && videos.is_empty()
        })
    })
    .await;
    assert!(shim.sets.lock().iter().all(|(_, _, videos)| videos.is_empty()));
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn a_pin_anyone_lands_sends_the_ask_that_waited_for_it() {
    let shim = FakeShim::default();
    let (registry, shim, warmer, token, feed, _) = feeding(shim).await;
    let later = registry.register(song("A", "Later"));
    warmer.ask_loudness_for(
        "alice|10.0.0.1|octo",
        LoudnessClass::Next,
        std::slice::from_ref(&later),
    );
    // A person's pin, not one of the warmer's own picks.
    assert!(registry.set_you_tube_id(&later, "l9"));
    let alice = loudness_caller("alice|10.0.0.1|octo");
    until(|| {
        shim.sets
            .lock()
            .iter()
            .any(|(caller, _, videos)| *caller == alice && videos == &["l9".to_string()])
    })
    .await;
    // A pick's pin through `remember_hit`, of another player's next song.
    let soon = registry.register(song("A", "Soon"));
    warmer.ask_loudness_for(
        "bob|10.0.0.2|feishin",
        LoudnessClass::Next,
        std::slice::from_ref(&soon),
    );
    assert!(registry.remember_hit(&soon, "m9", &StreamFacts::default()));
    let bob = loudness_caller("bob|10.0.0.2|feishin");
    until(|| {
        shim.sets
            .lock()
            .iter()
            .any(|(caller, _, videos)| *caller == bob && videos == &["m9".to_string()])
    })
    .await;
    stop(&shim, token, feed).await;
}

#[tokio::test]
async fn list_asks_join_and_go_three_to_a_set() {
    let shim = FakeShim::default();
    let (registry, shim, warmer, token, feed, _) = feeding(shim).await;
    let videos: Vec<(String, String)> = (0..5)
        .map(|i| (registry.register(song("A", &format!("L{i}"))), format!("lv{i}")))
        .collect();
    warmer.ask_loudness("c", LoudnessClass::List, &videos[..1]);
    warmer.ask_loudness("c", LoudnessClass::List, &videos[1..]);
    let kept: Vec<String> = warmer
        .loudness
        .lock()
        .asks
        .get(&("c".to_string(), LoudnessClass::List))
        .map(|asked| asked.iter().map(|(_, video)| video.clone()).collect())
        .unwrap_or_default();
    assert_eq!(
        kept,
        ["lv0", "lv1", "lv2", "lv3", "lv4"],
        "the second list ask joins the first"
    );
    until(|| {
        let sets = shim.sets.lock();
        sets.iter().any(|(_, _, set)| set.len() == 3) && sets.iter().any(|(_, _, set)| set.len() == 2)
    })
    .await;
    assert!(shim.sets.lock().iter().all(|(_, _, set)| set.len() <= NEXT_ASKS));
    stop(&shim, token, feed).await;
}

#[test]
fn only_the_scouts_end_gives_the_next_scout_its_turn() {
    let (_registry, _shim, warmer) = warmer_over(FakeShim::default());
    for _ in 0..BREAKER_MISSES {
        warmer.breaker.lock().record(Outcome::Transient);
    }
    assert!(warmer.breaker.lock().take_scout());
    warmer.done("other", Outcome::Transient, false);
    assert!(
        !warmer.breaker.lock().take_scout(),
        "another lookup leaves the scout's turn"
    );
    warmer.done("scout", Outcome::Transient, true);
    assert!(warmer.breaker.lock().take_scout());
}

#[tokio::test]
async fn the_queue_never_searches_a_song_a_play_is_picking() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Picked".into(), hit("pv", 200));
    let (registry, shim, warmer) = warmer_over(shim);
    let id = registry.register(song("A", "Picked"));
    let flight = warmer.flights().play(&id);
    assert!(warmer.want(&id, true));
    assert_eq!(warmer.warm_one(&id).await, Outcome::Nothing);
    assert!(shim.lanes.lock().is_empty());
    flight.land(FlightEnd::Answered);
}

#[test]
fn a_caller_key_is_a_hash() {
    let key = loudness_caller("alice|10.0.0.1|octo");
    assert_eq!(key.len(), 16);
    assert!(!key.contains("alice"));
    assert_eq!(key, loudness_caller("alice|10.0.0.1|octo"));
}

#[test]
fn the_next_asks_of_one_caller_are_at_most_three_and_callers_are_capped() {
    let (registry, _shim, warmer) = warmer_over(FakeShim::default());
    let videos: Vec<(String, String)> = (0..5)
        .map(|i| (registry.register(song("A", &format!("S{i}"))), format!("v{i}")))
        .collect();
    warmer.ask_loudness("c", LoudnessClass::Next, &videos);
    assert_eq!(
        warmer
            .loudness
            .lock()
            .asks
            .get(&("c".to_string(), LoudnessClass::Next))
            .map(Vec::len),
        Some(NEXT_ASKS)
    );
    for i in 0..=MAX_CALLERS {
        warmer.ask_loudness(&format!("caller {i}"), LoudnessClass::List, &videos[..1]);
    }
    let asks = warmer.loudness.lock();
    let callers: HashSet<&String> = asks.asks.keys().map(|(caller, _)| caller).collect();
    assert_eq!(callers.len(), MAX_CALLERS);
    assert!(
        !callers.contains(&"c".to_string()),
        "the oldest caller went first"
    );
}

#[tokio::test]
async fn an_unpinned_next_song_is_asked_again_once_its_pin_lands() {
    let shim = FakeShim::default();
    shim.hits.lock().insert("Later".into(), hit("l1", 300));
    *shim.features.lock() = FakeShim::listing(&["loudness"]);
    let (registry, _shim, warmer) = over(shim, 100);
    let id = registry.register(song("A", "Later"));
    warmer.ask_loudness_for(
        "alice|10.0.0.1|octo",
        LoudnessClass::Next,
        std::slice::from_ref(&id),
    );
    let caller = loudness_caller("alice|10.0.0.1|octo");
    assert_eq!(
        warmer
            .loudness
            .lock()
            .asks
            .get(&(caller.clone(), LoudnessClass::Next))
            .map(Vec::len),
        Some(0)
    );
    warmer.warm_one(&id).await;
    assert_eq!(
        warmer.asked_videos("alice|10.0.0.1|octo", LoudnessClass::Next),
        ["l1"]
    );
    assert_eq!(
        warmer
            .loudness
            .lock()
            .asks
            .get(&(caller, LoudnessClass::Next))
            .cloned(),
        Some(vec![(id, "l1".to_string())])
    );
}

#[tokio::test]
async fn the_worker_learns_what_was_queued_and_stops_on_shutdown() {
    let shim = FakeShim::default();
    shim.facts.lock().insert("vid-a".into(), Lookup::Found(sized(42)));
    let (registry, _shim, warmer) = over(shim, 100);
    let id = registry.register(song("Daft Punk", "Emotion"));
    registry.set_you_tube_id(&id, "vid-a");
    warmer.want(&id, true);
    let token = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&warmer).run(token.clone()));
    until(|| registry.stream_facts(&id).is_some()).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("in time")
        .expect("joins")
        .expect("ends cleanly");
}

struct PanickingOrHeldShim {
    panic_pick: AtomicBool,
    facts_gate: Arc<Notify>,
    facts_started: Arc<Notify>,
    facts_calls: AtomicUsize,
}

#[async_trait]
impl StreamFactsSource for PanickingOrHeldShim {
    async fn facts(&self, _video_id: &str) -> Lookup<StreamFacts> {
        self.facts_calls.fetch_add(1, Ordering::SeqCst);
        self.facts_started.notify_one();
        self.facts_gate.notified().await;
        Lookup::Found(StreamFacts {
            seconds: Some(210),
            ..Default::default()
        })
    }

    async fn pick(&self, _id: &str, _routing: &SharedRouting, _lane: Lane) -> VideoPick {
        if self.panic_pick.load(Ordering::SeqCst) {
            panic!("simulated settle panic");
        }
        VideoPick::None
    }

    fn features(&self) -> ShimFeatures {
        FakeShim::listing(&["seconds"])
    }

    fn features_epoch(&self) -> u64 {
        1
    }

    async fn next_answer(&self) {}

    async fn loudness_set(
        &self,
        _caller: &str,
        _class: LoudnessClass,
        _videos: &[String],
    ) -> Result<LoudnessSetAnswer, Failure> {
        Ok(LoudnessSetAnswer::default())
    }

    async fn loudness_done(&self, _boot: Option<&str>, _after: u64) -> Result<LoudnessDone, Failure> {
        Ok(LoudnessDone::default())
    }
}

#[tokio::test]
async fn panicking_settle_flight_clears_entry_and_wakes_waiters() {
    let registry = Arc::new(ExternalIdRegistry::new(None::<std::path::PathBuf>));
    let shim = Arc::new(PanickingOrHeldShim {
        panic_pick: AtomicBool::new(true),
        facts_gate: Arc::new(Notify::new()),
        facts_started: Arc::new(Notify::new()),
        facts_calls: AtomicUsize::new(0),
    });
    let warmer = StreamSizeWarmer::new(Arc::clone(&registry), shim)
        .with_per_minute(Arc::new(|| 100))
        .shared();
    let id = registry.register(song("Artist", "Boom"));

    tokio::time::timeout(
        Duration::from_secs(2),
        warmer.settle_now(&id, Duration::from_secs(2)),
    )
    .await
    .expect("waiter woke after panic");

    until(|| !warmer.pick_running(&id) && warmer.settles.lock().is_empty()).await;
}

#[tokio::test]
async fn concurrent_facts_flight_joins_existing_flight_even_when_gate_is_full() {
    let registry = Arc::new(ExternalIdRegistry::new(None::<std::path::PathBuf>));
    let facts_gate = Arc::new(Notify::new());
    let facts_started = Arc::new(Notify::new());
    let shim = Arc::new(PanickingOrHeldShim {
        panic_pick: AtomicBool::new(false),
        facts_gate: Arc::clone(&facts_gate),
        facts_started: Arc::clone(&facts_started),
        facts_calls: AtomicUsize::new(0),
    });
    let warmer = StreamSizeWarmer::new(
        Arc::clone(&registry),
        Arc::clone(&shim) as Arc<dyn StreamFactsSource>,
    )
    .with_per_minute(Arc::new(|| 100))
    .shared();
    let id = registry.register(song("Artist", "SharedFacts"));
    registry.set_you_tube_id(&id, "vid-shared");

    // Take all other permits on `gate` except 1 so the first facts_flight saturates `gate`.
    let held_permits: Vec<_> = (0..(CONCURRENT - 1))
        .map(|_| Arc::clone(&warmer.gate).try_acquire_owned().expect("permit"))
        .collect();

    let w1 = Arc::clone(&warmer);
    let id1 = id.clone();
    let t1 = tokio::spawn(async move { w1.settle_now(&id1, Duration::from_secs(5)).await });
    facts_started.notified().await;
    assert_eq!(warmer.gate.available_permits(), 0);

    // Second caller arrives while gate is completely full: must join the running flight.
    let w2 = Arc::clone(&warmer);
    let id2 = id.clone();
    let t2 = tokio::spawn(async move { w2.settle_now(&id2, Duration::from_secs(5)).await });
    until(|| warmer.joins.load(Ordering::SeqCst) == 1).await;

    facts_gate.notify_one();
    t1.await.expect("t1");
    t2.await.expect("t2");
    drop(held_permits);
    assert_eq!(shim.facts_calls.load(Ordering::SeqCst), 1);
    assert!(warmer.settles.lock().is_empty());
}

#[test]
fn paced_rate_window_spreads_starts_across_the_minute_instead_of_bursting() {
    let t0 = Instant::now();
    let mut window = RateWindow::new(5);
    assert_eq!(window.wait_before_next_paced(t0), None);
    // Immediate second start must wait 12s (60 / 5), not burst right away.
    assert_eq!(
        window.wait_before_next_paced(t0 + Duration::from_secs(1)),
        Some(Duration::from_secs(11))
    );
    assert_eq!(window.wait_before_next_paced(t0 + Duration::from_secs(12)), None);
    // Urgent try_start still respects only the per-minute window, not the background spacing.
    assert!(window.try_start(t0 + Duration::from_secs(12)));
}

#[tokio::test]
async fn worker_pauses_while_rate_limited_without_leaking_scout_and_settle_defers() {
    let shim = FakeShim::default();
    *shim.features.lock() = FakeShim::listing(&["seconds"]);
    shim.facts
        .lock()
        .insert("vid-rl".into(), Lookup::Found(sized(99)));
    shim.rate_limited_secs.store(1, Ordering::SeqCst);
    let (registry, shim, warmer) = over(shim, 600);
    let id = registry.register(song("Artist", "RateLimited"));
    registry.set_you_tube_id(&id, "vid-rl");

    // settle_now queues as a want and makes zero shim calls while rate-limited.
    warmer.settle_now(&id, Duration::from_secs(5)).await;
    assert!(shim.asked.lock().is_empty());
    assert!(warmer.queues.lock().queued.contains_key(&id));

    // Open the breaker so we also prove pausing while rate-limited does not leak the scout lock.
    {
        let mut breaker = warmer.breaker.lock();
        for _ in 0..BREAKER_MISSES {
            breaker.record(Outcome::Transient);
        }
        assert!(breaker.is_open());
    }

    let token = CancellationToken::new();
    let worker = tokio::spawn(Arc::clone(&warmer).run(token.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        shim.asked.lock().is_empty(),
        "must not query shim while rate-limited"
    );

    // Clear the cooldown; the worker must resume and complete the queued item.
    shim.rate_limited_secs.store(0, Ordering::SeqCst);
    until(|| registry.stream_facts(&id).is_some()).await;
    token.cancel();
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("in time")
        .expect("joins")
        .expect("ends cleanly");
}
