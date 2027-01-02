//! Which video a song plays from: the play's own pick (YouTube Music's row for the song, else the
//! shim's ranked search) told apart from "no video" and from a YouTube that did not answer, the
//! video a play's start takes, and a dead video given up for a new pick.

use std::collections::HashSet;
use std::sync::Arc;

use octo_core::soulseek::SoulseekRouting;
use parking_lot::Mutex;
use tracing::info;

use super::external_id_registry::{ExternalIdRegistry, SharedRouting};
use super::other_takes::Takes;
use super::rejected_peer_registry::RejectedPeerRegistry;
use crate::services::prefetch::HeardSamples;
use crate::services::you_tube::you_tube_resolver::{Failure, Lookup};
use crate::services::you_tube::{YouTubeHit, YouTubeResolver};

pub use crate::services::you_tube::you_tube_resolver::Lane;

/// How a picked video is pinned on the song.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pin {
    /// In place of any other video the song plays: a pick past a dead chosen video, a download's
    /// pick over a video it already left.
    Replace,
    /// Only while the song plays no other video.
    Fill,
    /// Pinned with its facts in one locked write when the song has no pin, or one it refuses or
    /// that is gone; a video pinned meanwhile is adopted instead and is what the caller plays.
    Adopt,
}

/// What asking for the song's own pick came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPick {
    /// This video was found; it is pinned when the pin allowed it.
    Picked(YouTubeHit),
    /// Every lookup answered, and none had a video the song may take.
    None,
    /// No video was found, and a lookup could not answer.
    Busy,
}

/// The video a play's start takes, and the videos it left, whose copies can go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartVideo {
    pub video: Option<String>,
    pub left: Vec<String>,
}

/// Picks and keeps the video each song plays from.
pub struct VideoPicker {
    youtube: Arc<YouTubeResolver>,
    registry: Arc<ExternalIdRegistry>,
    /// The shim's rounds, which tell a video confirmed gone. Without them no pin of Octo's own is
    /// ever given up as gone.
    samples: Option<Arc<HeardSamples>>,
    rejected: Arc<RejectedPeerRegistry>,
    /// The videos whose dead check runs off a request now, one check per video.
    checking: Mutex<HashSet<String>>,
}

/// Lets a video's dead check go when it ends, however it ends.
struct CheckDone {
    picker: Arc<VideoPicker>,
    video: String,
}

impl Drop for CheckDone {
    fn drop(&mut self) {
        self.picker.checking.lock().remove(&self.video);
    }
}

impl VideoPicker {
    pub fn new(
        youtube: Arc<YouTubeResolver>,
        registry: Arc<ExternalIdRegistry>,
        samples: Option<Arc<HeardSamples>>,
        rejected: Arc<RejectedPeerRegistry>,
    ) -> Arc<Self> {
        // The registry asks the shim's rounds whether a video is gone, so no take's proven video is
        // used once YouTube confirmed it gone. Held weakly: the rounds hold the registry.
        if let Some(samples) = &samples {
            let rounds = Arc::downgrade(samples);
            registry.set_gone_check(Arc::new(move |video: &str| {
                rounds.upgrade().is_some_and(|samples| samples.is_gone(video))
            }));
        }
        Arc::new(VideoPicker {
            youtube,
            registry,
            samples,
            rejected,
            checking: Mutex::new(HashSet::new()),
        })
    }

    /// What a play's start applies to the routing: with `choice`, a person's choice that applies
    /// (or Octo's pick for a routing still marked chosen); with `pending`, the video the ranking
    /// left waiting. The videos it left that no other routing pins, so their copies can go.
    pub fn apply_start(&self, routing: &SharedRouting, choice: bool, pending: bool) -> Vec<String> {
        let mut left = Vec::new();
        if choice && let Some(video) = self.registry.apply_choice_at_start(routing) {
            left.push(video);
        }
        if pending && let Some(video) = self.registry.apply_pending_video(routing) {
            left.push(video);
        }
        left
    }

    /// The video a play's start from the first byte takes, applied now as that start applies it
    /// (the choice, then the waiting video), and the videos it left. None while the song plays no
    /// video it may take.
    pub fn start_video(&self, routing: &SharedRouting) -> StartVideo {
        let left = self.apply_start(routing, true, true);
        StartVideo {
            video: self
                .registry
                .next_video(&routing.snapshot())
                .map(|next| next.video),
            left,
        }
    }

    /// The video [`Self::start_video`] would answer for `routing` now, with nothing applied: what
    /// a row or a scrobble names as the song's video.
    pub fn song_video(&self, routing: &SoulseekRouting) -> Option<String> {
        song_video(&self.registry, routing)
    }

    /// Octo's own pick for the song under `id`: YouTube Music's row for the song first, else the
    /// shim's ranked search, `catalog_of` as the length hint, never a video in `skip` or one the
    /// song refuses, and never answering a video in `skip`. `None` only when every lookup answered
    /// and none had a usable video; `Busy` when none was picked and one could not answer
    /// (background work with YouTube Music busy stops there, leaving the song unpinned). How the
    /// pick lands is `pin`'s; with [`Pin::Adopt`] a hit the song came to refuse meanwhile is
    /// skipped and the pick made once more.
    ///
    /// A song whose takes mark videos (and no choice guards) leaves them out first: the take's
    /// proven video comes first while YouTube has not confirmed it gone, then YouTube Music's row
    /// when no take marks it; a marked row is kept as the song's fallback and the search is then
    /// not asked; with no marked video seen, the search runs leaving the marks out and its hit is
    /// taken as before. With nothing else found (every lookup answered, or one could not answer),
    /// the marked video kept is the pick, so the song never goes silent. A row or the proven video
    /// over a marked pin (or none) lands through [`ExternalIdRegistry::replace_marked`].
    pub async fn pick(
        &self,
        id: &str,
        routing: &SharedRouting,
        pin: Pin,
        lane: Lane,
        skip: &[String],
    ) -> VideoPick {
        if routing.lock().has_stream_ref() {
            return VideoPick::None;
        }
        let mut skip: Vec<String> = skip.to_vec();
        for _ in 0..2 {
            let r = routing.snapshot();
            if !r.has_artist_title() {
                return VideoPick::None;
            }
            let artist = r.artist.clone().unwrap_or_default();
            let title = r.title.clone().unwrap_or_default();
            let hint = ExternalIdRegistry::catalog_of(&r);
            let song_refuses = self.registry.refusals_for(&r);
            // The song's takes, read from the copy with no routing locked; a song a choice guards
            // keeps the rules it always had.
            let takes = if self.registry.pin_guarded(&r) {
                Takes::default()
            } else {
                self.registry.takes_for(&r)
            };
            let usable = |video: &str| {
                !video.is_empty()
                    && !r.refuses_video(video)
                    && !song_refuses.iter().any(|v| v == video)
                    && !skip.iter().any(|v| v == video)
            };
            let proven = takes.proven.clone().filter(|video| {
                !takes.is_empty() && usable(video) && !takes.marks(video) && !self.is_gone(video)
            });
            let mut failed = false;
            // A marked video found on the way: the song's fallback.
            let mut marked: Option<YouTubeHit> = None;
            let mut hit = proven.map(|video| YouTubeHit {
                duration: self.registry.video_seconds_of(id, &video),
                video_id: video,
                pick: SoulseekRouting::VIDEO_PICK,
                ..Default::default()
            });
            if hit.is_none() {
                match self
                    .youtube
                    .music_song_lookup(&artist, &title, hint, lane.is_background())
                    .await
                {
                    Lookup::Found(found) if usable(&found.video_id) && takes.marks(&found.video_id) => {
                        marked = Some(found);
                    }
                    Lookup::Found(found) if usable(&found.video_id) => hit = Some(found),
                    Lookup::Failed(_) if lane.is_background() => return VideoPick::Busy,
                    Lookup::Failed(_) => failed = true,
                    _ => {}
                }
            }
            if hit.is_none() && marked.is_none() {
                let mut avoid = r.refused_videos.clone();
                avoid.extend(song_refuses.iter().cloned());
                avoid.extend(takes.videos.iter().cloned());
                avoid.extend(skip.iter().cloned());
                match self
                    .youtube
                    .search_lookup_on(&format!("{artist} {title}"), hint, lane, &avoid)
                    .await
                {
                    Lookup::Found(found) if usable(&found.video_id) && takes.marks(&found.video_id) => {
                        marked = Some(found);
                    }
                    Lookup::Found(found) if usable(&found.video_id) => hit = Some(found),
                    Lookup::Failed(_) => failed = true,
                    _ => {}
                }
            }
            let fallback = hit.is_none() && marked.is_some();
            let Some(hit) = hit.or(marked) else {
                return if failed { VideoPick::Busy } else { VideoPick::None };
            };
            // YouTube Music's row of the song, or the take's proven video, over a pin the takes
            // mark (or none): the one writer over a marked pin lands it.
            let pinned = r
                .you_tube_id
                .clone()
                .filter(|v| !v.is_empty() && !r.refuses_video(v) && !song_refuses.iter().any(|s| s == v));
            let row_or_proof = hit.song_row || takes.proven.as_deref() == Some(hit.video_id.as_str());
            if !fallback
                && !takes.is_empty()
                && row_or_proof
                && pinned.as_deref().is_none_or(|v| takes.marks(v))
            {
                self.registry.replace_marked(id, &hit);
                return self.answer(id, routing, pin, hit, &skip);
            }
            let facts = hit.stream.clone().with_listed_seconds(hit.duration);
            match pin {
                Pin::Replace => {
                    if self.registry.set_you_tube_id(id, &hit.video_id) {
                        self.registry.remember_pick(id, &hit.video_id, hit.pick);
                        self.registry.remember_stream(id, &hit.video_id, &facts);
                    }
                    return VideoPick::Picked(hit);
                }
                Pin::Fill => {
                    if self.registry.pin_video(id, &hit.video_id, false) {
                        self.registry.remember_pick(id, &hit.video_id, hit.pick);
                        self.registry.remember_stream(id, &hit.video_id, &facts);
                    }
                    return VideoPick::Picked(hit);
                }
                Pin::Adopt => {
                    if self.registry.remember_hit_from(id, &hit) {
                        self.registry.remember_pick(id, &hit.video_id, hit.pick);
                        return VideoPick::Picked(hit);
                    }
                    // Refused while the lookup ran: skipped, and the pick made once more.
                    let now = routing.snapshot();
                    if now.refuses_video(&hit.video_id)
                        || self.registry.refusals_for(&now).contains(&hit.video_id)
                    {
                        skip.push(hit.video_id.clone());
                        continue;
                    }
                    return match self.registry.adopt_pin(id, &hit.video_id) {
                        Some(adopted) if adopted != hit.video_id && !skip.contains(&adopted) => {
                            VideoPick::Picked(YouTubeHit {
                                duration: self.registry.video_seconds_of(id, &adopted),
                                video_id: adopted,
                                pick: now.video_pick,
                                ..Default::default()
                            })
                        }
                        // The song plays the hit, holds no pin (a person's choice waits for the
                        // play's start; an id the registry does not hold), or plays a video the
                        // caller skips: the hit plays.
                        _ => VideoPick::Picked(hit),
                    };
                }
            }
        }
        VideoPick::None
    }

    /// What a pick answers once its hit went through the one writer over a marked pin: the hit,
    /// or with [`Pin::Adopt`] the video the song pins instead (pinned meanwhile) unless that is one
    /// to skip.
    fn answer(
        &self,
        id: &str,
        routing: &SharedRouting,
        pin: Pin,
        hit: YouTubeHit,
        skip: &[String],
    ) -> VideoPick {
        if pin == Pin::Adopt {
            let now = routing.snapshot();
            if let Some(adopted) = now
                .you_tube_id
                .clone()
                .filter(|v| !v.is_empty() && *v != hit.video_id && !skip.contains(v))
            {
                return VideoPick::Picked(YouTubeHit {
                    duration: self.registry.video_seconds_of(id, &adopted),
                    video_id: adopted,
                    pick: now.video_pick,
                    ..Default::default()
                });
            }
        }
        VideoPick::Picked(hit)
    }

    /// The imitation's own pick for the song under `id`, on the interactive lane, never a video in
    /// `skip`. A song whose takes mark nothing (or that a choice guards) picks as [`Self::pick`]
    /// does, pinned with [`Pin::Fill`] when its pin is one to skip, else with [`Pin::Adopt`]. With
    /// marks on its takes the marked videos are left out too: YouTube Music's row of the song
    /// first, then the shim's search, and nothing is pinned but that row, through
    /// [`ExternalIdRegistry::replace_marked`]; the imitation hears the video found whether or not it
    /// plays. `None` when nothing new was found, `Busy` when nothing was found and a lookup could not
    /// answer.
    pub async fn pick_for_imitation(&self, id: &str, routing: &SharedRouting, skip: &[String]) -> VideoPick {
        let r = routing.snapshot();
        if r.has_stream_ref() {
            return VideoPick::None;
        }
        // The song's takes, read from the copy with no routing locked.
        let takes = if self.registry.pin_guarded(&r) {
            Takes::default()
        } else {
            self.registry.takes_for(&r)
        };
        if takes.is_empty() {
            let pin = if r
                .you_tube_id
                .as_deref()
                .is_some_and(|pinned| skip.iter().any(|video| video == pinned))
            {
                Pin::Fill
            } else {
                Pin::Adopt
            };
            return self.pick(id, routing, pin, Lane::Interactive, skip).await;
        }
        if !r.has_artist_title() {
            return VideoPick::None;
        }
        let artist = r.artist.clone().unwrap_or_default();
        let title = r.title.clone().unwrap_or_default();
        let hint = ExternalIdRegistry::catalog_of(&r);
        let song_refuses = self.registry.refusals_for(&r);
        let usable = |video: &str| {
            !video.is_empty()
                && !takes.marks(video)
                && !r.refuses_video(video)
                && !song_refuses.iter().any(|v| v == video)
                && !skip.iter().any(|v| v == video)
        };
        let mut failed = false;
        match self.youtube.music_song_lookup(&artist, &title, hint, false).await {
            Lookup::Found(row) if usable(&row.video_id) => {
                self.registry.replace_marked(id, &row);
                return VideoPick::Picked(row);
            }
            Lookup::Failed(_) => failed = true,
            _ => {}
        }
        let mut avoid = r.refused_videos.clone();
        avoid.extend(song_refuses.iter().cloned());
        avoid.extend(takes.videos.iter().cloned());
        avoid.extend(skip.iter().cloned());
        match self
            .youtube
            .search_lookup_on(&format!("{artist} {title}"), hint, Lane::Interactive, &avoid)
            .await
        {
            Lookup::Found(found) if usable(&found.video_id) => VideoPick::Picked(found),
            Lookup::Failed(_) => VideoPick::Busy,
            _ if failed => VideoPick::Busy,
            _ => VideoPick::None,
        }
    }

    /// The warmer's pick for the song under `id`, on `lane`: [`Self::pick`] with [`Pin::Adopt`]
    /// for a song whose takes mark nothing (or that a choice guards), and for a song with no pin,
    /// which [`Self::pick`] fills as a play would (the proven video, else the row that no take
    /// marks, else a marked row as the fallback, queued for the recheck). For a pinned song whose
    /// takes have marks only the take's proven video (while YouTube has not confirmed it gone) or
    /// YouTube Music's row of the song that no take marks lands, through
    /// [`ExternalIdRegistry::replace_marked`], and the search is never asked; anything else lands
    /// nothing and answers [`VideoPick::None`] (a marked pin is queued for the recheck).
    pub async fn warm_pick(&self, id: &str, routing: &SharedRouting, lane: Lane) -> VideoPick {
        let r = routing.snapshot();
        if r.has_stream_ref() {
            return VideoPick::None;
        }
        // The song's takes, read from the copy with no routing locked.
        let takes = if self.registry.pin_guarded(&r) {
            Takes::default()
        } else {
            self.registry.takes_for(&r)
        };
        if takes.is_empty() || r.you_tube_id.as_deref().is_none_or(str::is_empty) {
            return self.pick(id, routing, Pin::Adopt, lane, &[]).await;
        }
        if !r.has_artist_title() {
            return VideoPick::None;
        }
        let artist = r.artist.clone().unwrap_or_default();
        let title = r.title.clone().unwrap_or_default();
        let song_refuses = self.registry.refusals_for(&r);
        let usable = |video: &str| {
            !video.is_empty()
                && !takes.marks(video)
                && !r.refuses_video(video)
                && !song_refuses.iter().any(|v| v == video)
        };
        let hit = match takes
            .proven
            .clone()
            .filter(|video| usable(video) && !self.is_gone(video))
        {
            Some(video) => YouTubeHit {
                duration: self.registry.video_seconds_of(id, &video),
                video_id: video,
                pick: SoulseekRouting::VIDEO_PICK,
                ..Default::default()
            },
            None => match self
                .youtube
                .music_song_lookup(
                    &artist,
                    &title,
                    ExternalIdRegistry::catalog_of(&r),
                    lane.is_background(),
                )
                .await
            {
                Lookup::Found(row) if usable(&row.video_id) => row,
                Lookup::Failed(_) => return VideoPick::Busy,
                _ => {
                    self.registry.recheck_if_marked(id);
                    return VideoPick::None;
                }
            },
        };
        self.registry.replace_marked(id, &hit);
        match routing.snapshot().you_tube_id.filter(|video| !video.is_empty()) {
            Some(video) if video == hit.video_id => VideoPick::Picked(hit),
            Some(other) => VideoPick::Picked(YouTubeHit {
                duration: self.registry.video_seconds_of(id, &other),
                video_id: other,
                ..Default::default()
            }),
            None => VideoPick::None,
        }
    }

    /// The song's `video` would not open. A person's choice (or an earlier one) that a fresh
    /// resolve says is gone or refused is forgotten, and the song's own pick is found and pinned
    /// in its place now. Octo's own pin of it is let go only once YouTube confirmed it gone (two
    /// gone answers with a working-shim proof between): when it already is, it is let go and
    /// picked again past now; otherwise this answers None at once and the check runs off the
    /// request ([`Self::check_dead`]), so no failed start waits for it. The new video; None when
    /// the song plays another video, the video is not known gone, or no video was found.
    pub async fn after_dead(
        self: &Arc<Self>,
        id: &str,
        routing: &SharedRouting,
        video: &str,
    ) -> Option<String> {
        let snapshot = routing.snapshot();
        if self.registry.pin_guarded(&snapshot) {
            if self.registry.song_video(&snapshot).as_deref() != Some(video) {
                return None;
            }
            match self.youtube.facts_fresh(video).await {
                Lookup::Failed(Failure::Gone | Failure::Refused) => {}
                _ => return None,
            }
            self.registry.other_takes().clear_proven_video(video);
            info!(
                "The version chosen for {id} (video {video}) cannot be played any more; Octo's own pick plays"
            );
            self.registry.forget_pick_video(id, video);
            return match self.pick(id, routing, Pin::Replace, Lane::Interactive, &[]).await {
                VideoPick::Picked(hit) => Some(hit.video_id),
                VideoPick::None | VideoPick::Busy => None,
            };
        }
        let samples = self.samples.as_ref()?;
        if snapshot.you_tube_id.as_deref() != Some(video) {
            return None;
        }
        if samples.is_gone(video) {
            return self.pick_past_gone(id, routing, video).await;
        }
        self.check_later(id, routing, video);
        None
    }

    /// Picks an alternate playable video on the interactive lane for one play whose auto-pin
    /// returned HTTP 410, without mutating or dropping the stored pin (background
    /// [`Self::check_dead`] still decides whether to replace the pin). Returns [`VideoPick::None`]
    /// when a person's choice guards the song, and [`VideoPick::Busy`] when YouTube's interactive
    /// cooldown is already running.
    pub async fn pick_fallback(&self, id: &str, routing: &SharedRouting, skip: &[String]) -> VideoPick {
        let r = routing.snapshot();
        if self.registry.pin_guarded(&r) || !r.has_artist_title() {
            return VideoPick::None;
        }
        if self.youtube.rate_limited_for().is_some() {
            return VideoPick::Busy;
        }
        let artist = r.artist.clone().unwrap_or_default();
        let title = r.title.clone().unwrap_or_default();
        let hint = ExternalIdRegistry::catalog_of(&r);
        let song_refuses = self.registry.refusals_for(&r);
        let takes = self.registry.takes_for(&r);
        let usable = |video: &str| {
            !video.is_empty()
                && !r.refuses_video(video)
                && !song_refuses.iter().any(|v| v == video)
                && !skip.iter().any(|v| v == video)
                && !self.is_gone(video)
        };
        if let Some(current) = r.you_tube_id.clone().filter(|v| usable(v) && !takes.marks(v)) {
            return VideoPick::Picked(YouTubeHit {
                duration: self.registry.video_seconds_of(id, &current),
                video_id: current,
                pick: r.video_pick,
                ..Default::default()
            });
        }
        let proven = takes
            .proven
            .clone()
            .filter(|video| !takes.is_empty() && usable(video) && !takes.marks(video));
        let mut failed = false;
        let mut marked: Option<YouTubeHit> = None;
        let mut hit = proven.map(|video| YouTubeHit {
            duration: self.registry.video_seconds_of(id, &video),
            video_id: video,
            pick: SoulseekRouting::VIDEO_PICK,
            ..Default::default()
        });
        if hit.is_none() {
            match self.youtube.music_song_lookup(&artist, &title, hint, false).await {
                Lookup::Found(found) if usable(&found.video_id) && takes.marks(&found.video_id) => {
                    marked = Some(found);
                }
                Lookup::Found(found) if usable(&found.video_id) => hit = Some(found),
                Lookup::Failed(_) => failed = true,
                _ => {}
            }
        }
        if hit.is_none() && marked.is_none() {
            if self.youtube.rate_limited_for().is_some() {
                return VideoPick::Busy;
            }
            let mut avoid = r.refused_videos.clone();
            avoid.extend(song_refuses.iter().cloned());
            avoid.extend(takes.videos.iter().cloned());
            avoid.extend(skip.iter().cloned());
            match self
                .youtube
                .search_lookup_on(&format!("{artist} {title}"), hint, Lane::Interactive, &avoid)
                .await
            {
                Lookup::Found(found) if usable(&found.video_id) && takes.marks(&found.video_id) => {
                    marked = Some(found);
                }
                Lookup::Found(found) if usable(&found.video_id) => hit = Some(found),
                Lookup::Failed(_) => failed = true,
                _ => {}
            }
        }
        match hit.or(marked) {
            Some(found) => VideoPick::Picked(found),
            None if failed => VideoPick::Busy,
            None => VideoPick::None,
        }
    }

    /// Starts the dead check of Octo's own pin `video` off the request, unless one runs for it.
    fn check_later(self: &Arc<Self>, id: &str, routing: &SharedRouting, video: &str) {
        if !self.checking.lock().insert(video.to_string()) {
            return;
        }
        let picker = Arc::clone(self);
        let (id, routing, video) = (id.to_string(), routing.clone(), video.to_string());
        tokio::spawn(async move {
            let done = CheckDone {
                picker: Arc::clone(&picker),
                video: video.clone(),
            };
            picker.check_dead(&id, &routing, &video).await;
            drop(done);
        });
    }

    /// Whether Octo's own pin `video` is gone, by a fresh resolve: a first gone answer is followed
    /// by a proof that the shim works now and a second resolve; confirmed gone, the pin is let go
    /// and the song picks again past it. Any other answer leaves the pin.
    async fn check_dead(&self, id: &str, routing: &SharedRouting, video: &str) {
        let Some(samples) = &self.samples else {
            return;
        };
        for _ in 0..2 {
            if !matches!(
                self.youtube.facts_fresh(video).await,
                Lookup::Failed(Failure::Gone | Failure::Refused)
            ) {
                return;
            }
            if samples.gone_answer(video) {
                let _ = self.pick_past_gone(id, routing, video).await;
                return;
            }
            if !samples.prove_now(video).await {
                return;
            }
        }
    }

    /// Lets go of Octo's own pin `video`, which YouTube confirmed gone, and picks again past it on
    /// the shim's background lane. The new video; None when the song plays another video now, a
    /// person's choice holds it, or no video was found.
    async fn pick_past_gone(&self, id: &str, routing: &SharedRouting, video: &str) -> Option<String> {
        // A take's proven video YouTube confirmed gone is never used again.
        self.registry.other_takes().clear_proven_video(video);
        if self.registry.pin_guarded(&routing.snapshot()) {
            return None;
        }
        if !routing.lock().unpin_video(video) {
            return None;
        }
        self.registry.mark_changed_routing(routing);
        info!("Octo's own pick for {id} (video {video}) is gone from YouTube; Octo picks again");
        match self
            .pick(id, routing, Pin::Adopt, Lane::Background, &[video.to_string()])
            .await
        {
            VideoPick::Picked(hit) => Some(hit.video_id),
            VideoPick::None | VideoPick::Busy => None,
        }
    }

    /// The shim's rounds confirmed `video` gone for a hold of the song under `id`: a pin of it is
    /// given up as [`Self::after_dead`] gives it up.
    pub async fn after_gone(self: &Arc<Self>, id: &str, video: &str) {
        if let Some(routing) = self.registry.resolve_song(id, false) {
            let _ = self.after_dead(id, &routing, video).await;
        }
    }

    /// Whether YouTube confirmed `video` gone.
    pub fn is_gone(&self, video: &str) -> bool {
        self.samples
            .as_ref()
            .is_some_and(|samples| samples.is_gone(video))
    }

    /// The videos an imitation of the song under `id` never takes: the ones refused for the song,
    /// the ones in `tried`, the ones the song's takes mark unless a choice guards the song, and of
    /// its pin, its waiting video and its heard videos the ones YouTube confirmed gone or a heart of
    /// the song refused under `peer` for any recording (read through the refusals' file index,
    /// video by video). `routing` is a copy: the take store is read with no routing locked.
    pub fn imitation_skip(
        &self,
        id: &str,
        routing: &SoulseekRouting,
        peer: &str,
        tried: &[String],
    ) -> Vec<String> {
        let known: Vec<String> = routing
            .you_tube_id
            .iter()
            .chain(routing.pending.iter().map(|pending| &pending.video))
            .cloned()
            .chain(
                routing
                    .heard
                    .iter()
                    .filter_map(|heard| heard.record.source.video_id().map(str::to_string)),
            )
            .collect();
        let mut skip: Vec<String> = Vec::new();
        let mut add = |video: &str| {
            if !video.is_empty() && !skip.iter().any(|known| known == video) {
                skip.push(video.to_string());
            }
        };
        for video in &routing.refused_videos {
            add(video.as_str());
        }
        for video in self.registry.refusals_for(routing) {
            add(video.as_str());
        }
        for video in tried {
            add(video.as_str());
        }
        // Another take of the track is never an imitation's start video.
        if !self.registry.pin_guarded(routing) {
            for video in self.registry.takes_for(routing).videos {
                add(video.as_str());
            }
        }
        for video in &known {
            if self.is_gone(video)
                || self
                    .rejected
                    .is_denied_for_song_hearts(id, Some(peer), Some(video))
            {
                add(video.as_str());
            }
        }
        skip
    }
}

/// The video a play's start from the first byte would take for `routing` now, with nothing
/// applied: a person's choice that applies, Octo's pick for a routing still marked chosen, the
/// routing's own video while it is still marked chosen, else the waiting video the song does not
/// refuse, else its pin. None while the song plays no video it may take.
pub(crate) fn song_video(registry: &ExternalIdRegistry, routing: &SoulseekRouting) -> Option<String> {
    registry.next_video(routing).map(|next| next.video)
}

#[cfg(test)]
#[path = "song_video_pick_tests.rs"]
mod tests;
