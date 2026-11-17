//! Which video a song plays from: the play's own pick (YouTube Music's row for the song, else the
//! shim's ranked search) told apart from "no video" and from a YouTube that did not answer, the
//! video a play's start takes, and a dead video given up for a new pick.

use std::collections::HashSet;
use std::sync::Arc;

use octo_core::soulseek::SoulseekRouting;
use parking_lot::Mutex;
use tracing::{debug, info};

use super::external_id_registry::{ExternalIdRegistry, PickState, SharedRouting};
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
    /// song refuses. `None` only when every lookup answered and none had a usable video; `Busy`
    /// when none was picked and one could not answer (background work with YouTube Music busy
    /// stops there, leaving the song unpinned). How the pick lands is `pin`'s; with
    /// [`Pin::Adopt`] a hit the song came to refuse meanwhile is skipped and the pick made once
    /// more.
    pub async fn pick(
        &self,
        id: &str,
        routing: &SharedRouting,
        pin: Pin,
        lane: Lane,
        skip: &[String],
    ) -> VideoPick {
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
            let usable = |video: &str| {
                !video.is_empty()
                    && !r.refuses_video(video)
                    && !song_refuses.iter().any(|v| v == video)
                    && !skip.iter().any(|v| v == video)
            };
            let mut failed = false;
            let mut hit = match self
                .youtube
                .music_song_lookup(&artist, &title, hint, lane.is_background())
                .await
            {
                Lookup::Found(hit) if usable(&hit.video_id) => Some(hit),
                Lookup::Failed(_) if lane.is_background() => return VideoPick::Busy,
                Lookup::Failed(_) => {
                    failed = true;
                    None
                }
                _ => None,
            };
            if hit.is_none() {
                let mut avoid = r.refused_videos.clone();
                avoid.extend(song_refuses.iter().cloned());
                avoid.extend(skip.iter().cloned());
                match self
                    .youtube
                    .search_lookup_on(&format!("{artist} {title}"), hint, lane, &avoid)
                    .await
                {
                    Lookup::Found(found) if usable(&found.video_id) => hit = Some(found),
                    Lookup::Failed(_) => failed = true,
                    _ => {}
                }
            }
            let Some(hit) = hit else {
                return if failed { VideoPick::Busy } else { VideoPick::None };
            };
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
                        || self.registry.refusals_for(&now).iter().any(|v| *v == hit.video_id)
                    {
                        skip.push(hit.video_id.clone());
                        continue;
                    }
                    return match self.registry.adopt_pin(id, &hit.video_id) {
                        Some(adopted) if adopted != hit.video_id => VideoPick::Picked(YouTubeHit {
                            duration: self.registry.video_seconds_of(id, &adopted),
                            video_id: adopted,
                            pick: now.video_pick,
                            ..Default::default()
                        }),
                        // The song plays the hit, or holds no pin (a person's choice waits for the
                        // play's start; an id the registry does not hold): the hit plays.
                        _ => VideoPick::Picked(hit),
                    };
                }
            }
        }
        VideoPick::None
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
            info!(
                "The version chosen for {id} (video {video}) cannot be played any more; Octo's own pick plays"
            );
            self.registry.forget_pick_video(id, video);
            return match self
                .pick(id, routing, Pin::Replace, Lane::Interactive, &[])
                .await
            {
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
    /// the ones in `tried`, and of its pin, its waiting video and its heard videos the ones YouTube
    /// confirmed gone or a heart of the song refused under `peer` for any recording (read through
    /// the refusals' file index, video by video).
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

/// The routing's artist and title, empty when missing.
fn names(routing: &SoulseekRouting) -> (String, String) {
    (
        routing.artist.clone().unwrap_or_default(),
        routing.title.clone().unwrap_or_default(),
    )
}

#[cfg(test)]
#[path = "song_video_pick_tests.rs"]
mod tests;
