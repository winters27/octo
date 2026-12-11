//! Radio from one song, album or artist (getSimilarSongs): every source asked at once, their
//! answers blended, resolved local first, and each song marked with the source it came from.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use octo_core::common::skipped_takes;
use octo_core::last_fm::last_fm_radio_placement::{self, Spacing};
use octo_core::last_fm::last_fm_radio_recommendation_service::{
    IgnoreCaseKeys, Randomizer, default_randomizer,
};
use octo_core::last_fm::last_fm_radio_seed_normalizer as seed_normalizer;
use octo_core::last_fm::last_fm_radio_spacing;
use octo_core::models::domain::Song;
use octo_core::radio::radio_blend::{self, RadioPick};
use octo_core::radio::radio_provider::{self, LIBRARY, SOUNDS_ALIKE};
use octo_core::radio::{RadioAnswer, RadioMatch, RadioSeed};
use octo_core::settings::{ExplicitFilter, SettingsStore};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tracing::{debug, info};

use super::radio_outcome_store::RadioOutcomeStore;
use super::radio_source::IRadioSource;
use super::radio_source_set::RadioSourceSet;
use crate::services::family::{FamilyStore, kid_filter};
use crate::services::last_fm::LastFmRadioTrackResolver;
use crate::services::sonic::SonicStore;

/// Picks resolved beyond the count asked for, so the sound check has some to drop.
pub const PICK_HEADROOM: f64 = 1.5;

/// Soft wall-clock budget for batched discovery resolution so high-ownership libraries return
/// promptly with partial supply instead of timing out.
pub const DISCOVERY_RESOLVE_BUDGET: Duration = Duration::from_millis(4_500);

/// Number of picks resolved concurrently in each discovery batch.
const DISCOVERY_BATCH_SIZE: usize = 12;

/// Song radio: the parts shared across requests, with each request's resolver handed to
/// [`SongRadioService::build`].
pub struct SongRadioService {
    sources: Arc<RadioSourceSet>,
    /// The Last.fm, radio source and Subsonic settings.
    settings: Arc<SettingsStore>,
    sonic: Option<Arc<SonicStore>>,
    outcomes: Option<Arc<RadioOutcomeStore>>,
    /// Source of the placement's draw. Tests replace it with a seeded one so a radio repeats
    /// exactly.
    randomizer: Mutex<Randomizer>,
    /// Soft time budget for discovery-targeted resolution; tests tighten it to exercise cap paths.
    resolve_budget: Mutex<Duration>,
    /// The family, whose kid profiles get clean radio.
    family: Option<Arc<FamilyStore>>,
}

impl SongRadioService {
    pub fn new(
        sources: Arc<RadioSourceSet>,
        settings: Arc<SettingsStore>,
        sonic: Option<Arc<SonicStore>>,
        outcomes: Option<Arc<RadioOutcomeStore>>,
    ) -> Self {
        SongRadioService {
            sources,
            settings,
            sonic,
            outcomes,
            randomizer: Mutex::new(default_randomizer()),
            resolve_budget: Mutex::new(DISCOVERY_RESOLVE_BUDGET),
            family: None,
        }
    }

    /// The draw placement uses from now on, as the station service's `set_randomizer`.
    pub fn set_randomizer(&self, randomizer: Randomizer) {
        *self.randomizer.lock() = randomizer;
    }

    /// Overrides the discovery resolution soft budget, for tests.
    pub fn set_resolve_budget(&self, budget: Duration) {
        *self.resolve_budget.lock() = budget;
    }

    /// The service with the family, so a kid profile's radio is clean.
    pub fn with_family(mut self, family: Arc<FamilyStore>) -> Self {
        self.family = Some(family);
        self
    }

    pub fn sources(&self) -> &Arc<RadioSourceSet> {
        &self.sources
    }

    pub fn enabled(&self) -> bool {
        self.settings.current().last_fm.enable_radio && !self.sources.available().is_empty()
    }

    /// `listener`: who the radio is for, named the way scrobbles name them (RequestIdentity), so
    /// what they play teaches their own weights; None for nobody. `client_order`: the caller
    /// mixes the radio itself (Octo's apps send `octoMix=client`) and wants the order of fit, so
    /// outside songs are not placed. `discovery_target`: optional 0..100 outside-song share target
    /// (`octoDiscovery` / `octoOutsideOnly`), honored independently of `client_order`.
    #[allow(clippy::too_many_arguments)]
    pub async fn build(
        &self,
        seed: &RadioSeed,
        count: i32,
        listener: Option<&str>,
        auth: &IndexMap<String, String>,
        bans: &IgnoreCaseKeys,
        resolver: &LastFmRadioTrackResolver,
        client_order: bool,
        discovery_target: Option<i32>,
    ) -> Vec<Song> {
        let discovery_target = discovery_target.map(|pct| pct.clamp(0, 100));
        let target_count = count.max(0) as usize;
        let ask_count = match discovery_target {
            Some(pct) if pct >= 50 => 150,
            _ => (count + 10).min(100),
        };
        let exclude_sounds_alike = |source: &dyn IRadioSource| source.provider() != SOUNDS_ALIKE;
        let source_filter: Option<&(dyn Fn(&dyn IRadioSource) -> bool + Sync)> =
            if discovery_target == Some(100) {
                Some(&exclude_sounds_alike)
            } else {
                None
            };

        // Strip collab/feature decoration so the catalogs find the canonical artist.
        let lookup = RadioSeed {
            artist: seed_normalizer::artist(&seed.artist),
            title: seed_normalizer::title(&seed.title),
            ..seed.clone()
        };
        // A few more than asked for: filler and the listener's one-star songs are left out.
        let mut answers = self
            .sources
            .ask_all(&lookup, ask_count, auth, source_filter)
            .await;

        // When no catalog has songs like this very song, the seed's own tags know its style
        // better than a guess from its artist's name, which for a YouTube upload is only the
        // channel's (#78).
        let library_led =
            seed.library_song.is_some() && !seed.is_artist() && radio_blend::library_led(&answers, count);
        let mut ran_tag_all = false;
        if library_led && let Some(library_song) = &seed.library_song {
            if discovery_target != Some(100) {
                answers.push(RadioAnswer::new(
                    LIBRARY,
                    RadioMatch::Song,
                    Vec::new(),
                    resolver.library_neighbours(library_song, count, auth).await,
                ));
            }
            if let Some(genre) = radio_blend::primary_genre(library_song.genre.as_deref()) {
                ran_tag_all = true;
                answers.extend(self.sources.tag_all(&genre, ask_count).await);
            }
        }

        // Cap purely local sources before blending when a discovery target is active so they cannot
        // crowd outside candidates out of the blended pool.
        if let Some(pct) = discovery_target {
            if pct == 100 {
                for answer in &mut answers {
                    answer.library_songs.clear();
                }
            } else {
                let outside_target =
                    ((target_count as f64) * f64::from(pct) / 100.0).ceil() as usize;
                let local_cap = target_count.saturating_sub(outside_target);
                for answer in &mut answers {
                    if answer.provider == SOUNDS_ALIKE {
                        answer.library_songs.truncate(local_cap.max(20));
                    } else if answer.provider == LIBRARY {
                        answer.library_songs.truncate(local_cap);
                    }
                }
            }
        }

        let answers: Vec<RadioAnswer> = answers
            .into_iter()
            .map(|answer| radio_blend::without_filler_or_bans(answer, bans))
            .collect();
        let weights = self.sources.weights(listener, library_led);
        let blend_cap = match discovery_target {
            Some(100) => (f64::from(count) * 4.0).ceil().clamp(200.0, 300.0) as usize,
            Some(pct) if pct >= 50 => (f64::from(count) * 2.5).ceil().clamp(150.0, 250.0) as usize,
            _ => (f64::from(count) * PICK_HEADROOM).ceil() as usize,
        };
        let seed_key = seed_normalizer::track_key(&seed.artist, &seed.title);
        let seed_id = seed.library_song.as_ref().map(|song| song.id.as_str());
        let picks = radio_blend::blend(&answers, &weights, blend_cap, &seed_key, seed_id, count);
        info!(
            "Radio for '{} - {}' (discovery={:?}): {}; weights {}; {} picked{}",
            seed.artist,
            seed.title,
            discovery_target,
            answers
                .iter()
                .map(|answer| format!("{} {} {}", answer.provider, answer.r#match, answer.count()))
                .collect::<Vec<_>>()
                .join(", "),
            weights
                .iter()
                .map(|(provider, weight)| format!("{provider} {weight:.2}"))
                .collect::<Vec<_>>()
                .join(", "),
            picks.len(),
            if library_led { ", led by the library" } else { "" }
        );

        let settings = self.settings.current();
        let filter = kid_filter::explicit_filter_for(&settings, self.family.as_deref(), listener);
        let skip_covers_and_instrumentals = settings.soulseek.skip_covers_and_instrumentals;
        let allowed = |song: &Song| {
            let explicit_ok = match filter {
                ExplicitFilter::CleanOnly => {
                    octo_core::models::domain::explicit_status::clean_only_allows(
                        song.explicit_content_lyrics,
                    )
                }
                ExplicitFilter::ExplicitOnly => song.explicit_content_lyrics != Some(3),
                ExplicitFilter::All => true,
            };
            explicit_ok && !skipped_takes::hides_song(song, skip_covers_and_instrumentals)
        };

        let mut seen = HashSet::new();
        let mut budget_capped = false;
        let mut quota_reached = false;
        let mut tag_expanded = false;

        let songs: Vec<Song> = match discovery_target {
            None => {
                // Default legacy path: resolve all picks in parallel, local first.
                let gate = Semaphore::new(10);
                let resolved: Vec<Option<Song>> = futures::future::join_all(picks.iter().map(|pick| {
                    let gate = &gate;
                    async move {
                        let _permit = gate.acquire().await.expect("the gate is never closed");
                        resolve(pick, auth, resolver, ResolveMode::PreferLocal).await
                    }
                }))
                .await;

                let mut scored: Vec<(Song, f64)> = picks
                    .iter()
                    .zip(resolved)
                    .filter_map(|(pick, song)| song.map(|song| (song, pick.score)))
                    .filter(|(song, _)| Some(song.id.as_str()) != seed_id)
                    .filter(|(song, _)| seen.insert(song.id.clone()))
                    .collect();
                self.apply_sonic_ranking(seed, &mut scored);
                scored
                    .into_iter()
                    .map(|(song, _)| song)
                    .filter(allowed)
                    .take(target_count)
                    .collect()
            }
            Some(0) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let headroom_target = (f64::from(count) * PICK_HEADROOM).ceil() as usize;
                let mut local_candidates: Vec<(Song, f64)> = Vec::new();
                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if local_candidates.len() >= headroom_target {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch = resolve_batch(
                        chunk,
                        auth,
                        resolver,
                        ResolveMode::LocalOnly,
                        remaining,
                    )
                    .await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if !song.is_local
                            || Some(song.id.as_str()) == seed_id
                            || !allowed(&song)
                            || !seen.insert(song.id.clone())
                        {
                            continue;
                        }
                        local_candidates.push((song, pick.score));
                    }
                }
                self.apply_sonic_ranking(seed, &mut local_candidates);
                local_candidates
                    .into_iter()
                    .map(|(song, _)| song)
                    .take(target_count)
                    .collect()
            }
            Some(100) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let mut outside_candidates: Vec<(Song, f64)> = Vec::new();
                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if outside_candidates.len() >= target_count {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch = resolve_batch(
                        chunk,
                        auth,
                        resolver,
                        ResolveMode::OutsideOnly,
                        remaining,
                    )
                    .await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if song.is_local
                            || Some(song.id.as_str()) == seed_id
                            || !allowed(&song)
                            || !seen.insert(song.id.clone())
                        {
                            continue;
                        }
                        outside_candidates.push((song, pick.score));
                    }
                }
                if outside_candidates.len() < target_count
                    && !ran_tag_all
                    && budget.checked_sub(started.elapsed()).is_some()
                    && let Some(genre) = seed
                        .library_song
                        .as_ref()
                        .and_then(|song| radio_blend::primary_genre(song.genre.as_deref()))
                {
                    tag_expanded = true;
                    let mut tag_answers: Vec<RadioAnswer> = self
                        .sources
                        .tag_all(&genre, ask_count)
                        .await
                        .into_iter()
                        .map(|mut answer| {
                            answer.library_songs.clear();
                            radio_blend::without_filler_or_bans(answer, bans)
                        })
                        .collect();
                    tag_answers.retain(|answer| !answer.tracks.is_empty());
                    let tag_picks = radio_blend::blend(
                        &tag_answers,
                        &weights,
                        blend_cap,
                        &seed_key,
                        seed_id,
                        count,
                    );
                    for chunk in tag_picks.chunks(DISCOVERY_BATCH_SIZE) {
                        if outside_candidates.len() >= target_count {
                            quota_reached = true;
                            break;
                        }
                        let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                            budget_capped = true;
                            break;
                        };
                        let batch = resolve_batch(
                            chunk,
                            auth,
                            resolver,
                            ResolveMode::OutsideOnly,
                            remaining,
                        )
                        .await;
                        for (pick, song) in chunk.iter().zip(batch) {
                            let Some(song) = song else { continue };
                            if song.is_local
                                || Some(song.id.as_str()) == seed_id
                                || !allowed(&song)
                                || !seen.insert(song.id.clone())
                            {
                                continue;
                            }
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }
                outside_candidates
                    .into_iter()
                    .map(|(song, _)| song)
                    .take(target_count)
                    .collect()
            }
            Some(pct) => {
                let budget = *self.resolve_budget.lock();
                let started = Instant::now();
                let outside_target =
                    ((target_count as f64) * f64::from(pct) / 100.0).ceil() as usize;
                let mut outside_candidates: Vec<(Song, f64)> = Vec::new();
                let mut local_candidates: Vec<(Song, f64)> = Vec::new();

                for chunk in picks.chunks(DISCOVERY_BATCH_SIZE) {
                    if outside_candidates.len() >= outside_target
                        && (outside_candidates.len() + local_candidates.len()) >= target_count
                    {
                        quota_reached = true;
                        break;
                    }
                    let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                        budget_capped = true;
                        break;
                    };
                    let batch = resolve_batch(
                        chunk,
                        auth,
                        resolver,
                        ResolveMode::PreferLocal,
                        remaining,
                    )
                    .await;
                    for (pick, song) in chunk.iter().zip(batch) {
                        let Some(song) = song else { continue };
                        if Some(song.id.as_str()) == seed_id
                            || !allowed(&song)
                            || !seen.insert(song.id.clone())
                        {
                            continue;
                        }
                        if song.is_local {
                            local_candidates.push((song, pick.score));
                        } else {
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }

                if pct >= 50
                    && outside_candidates.len() < outside_target
                    && !ran_tag_all
                    && budget.checked_sub(started.elapsed()).is_some()
                    && let Some(genre) = seed
                        .library_song
                        .as_ref()
                        .and_then(|song| radio_blend::primary_genre(song.genre.as_deref()))
                {
                    tag_expanded = true;
                    let mut tag_answers: Vec<RadioAnswer> = self
                        .sources
                        .tag_all(&genre, ask_count)
                        .await
                        .into_iter()
                        .map(|mut answer| {
                            answer.library_songs.clear();
                            radio_blend::without_filler_or_bans(answer, bans)
                        })
                        .collect();
                    tag_answers.retain(|answer| !answer.tracks.is_empty());
                    let tag_picks = radio_blend::blend(
                        &tag_answers,
                        &weights,
                        blend_cap,
                        &seed_key,
                        seed_id,
                        count,
                    );
                    for chunk in tag_picks.chunks(DISCOVERY_BATCH_SIZE) {
                        if outside_candidates.len() >= outside_target {
                            quota_reached = true;
                            break;
                        }
                        let Some(remaining) = budget.checked_sub(started.elapsed()) else {
                            budget_capped = true;
                            break;
                        };
                        let batch = resolve_batch(
                            chunk,
                            auth,
                            resolver,
                            ResolveMode::OutsideOnly,
                            remaining,
                        )
                        .await;
                        for (pick, song) in chunk.iter().zip(batch) {
                            let Some(song) = song else { continue };
                            if song.is_local
                                || Some(song.id.as_str()) == seed_id
                                || !allowed(&song)
                                || !seen.insert(song.id.clone())
                            {
                                continue;
                            }
                            outside_candidates.push((song, pick.score));
                        }
                    }
                }

                self.apply_sonic_ranking(seed, &mut local_candidates);
                let outside_take = outside_candidates
                    .len()
                    .min(outside_target.max(target_count.saturating_sub(local_candidates.len())));
                let local_take = local_candidates
                    .len()
                    .min(target_count.saturating_sub(outside_take));
                let mut combined: Vec<(Song, f64)> = Vec::with_capacity(outside_take + local_take);
                combined.extend(outside_candidates.into_iter().take(outside_take));
                combined.extend(local_candidates.into_iter().take(local_take));
                combined.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                combined.into_iter().map(|(song, _)| song).collect()
            }
        };

        if discovery_target.is_some() {
            let local_resolved = songs.iter().filter(|song| song.is_local).count();
            let outside_resolved = songs.len() - local_resolved;
            info!(
                "Radio discovery for '{} - {}': target={:?}, local={local_resolved}, outside={outside_resolved}, tag_expanded={tag_expanded}, budget_capped={budget_capped}, quota_reached={quota_reached}",
                seed.artist, seed.title, discovery_target
            );
        }

        if let Some(outcomes) = &self.outcomes {
            outcomes.served(
                listener,
                songs.iter().map(|song| {
                    (
                        song.id.as_str(),
                        radio_provider::from_display_name(song.suggested_by.as_deref()),
                    )
                }),
                None,
                true,
            );
        }

        // A library-led radio keeps its order: its neighbors often share the seed's artist (one
        // uploader for a whole playlist), and spacing by artist would push every one of them
        // back. Pure outside-only radio (100%) has no library neighbors, so keep artist spacing.
        if library_led && discovery_target != Some(100) {
            info!("Radio for '{} - {}': led by the library", seed.artist, seed.title);
            songs
        } else if client_order {
            // Octo's own apps mix the radio themselves and ask for the order of fit
            // (octoMix=client).
            info!("Radio for '{} - {}': client order", seed.artist, seed.title);
            last_fm_radio_spacing::spread(
                &songs,
                |song: &Song| Some(song.artist.clone()),
                Some(&seed.artist),
            )
        } else {
            // For every other app this order is the radio, so outside songs are placed at random
            // at the radio's own mix: the share of its songs from outside the library, not the
            // Discovery balance, which is Your Radio's (last_fm_radio_placement). Artists are
            // spaced as spread spaces them, with no title gap.
            let outside = songs.iter().filter(|song| !song.is_local).count();
            let share = if songs.is_empty() {
                0.0
            } else {
                outside as f64 / songs.len() as f64
            };
            info!(
                "Radio for '{} - {}': placed at share {share:.2}",
                seed.artist, seed.title
            );
            let randomizer = self.randomizer.lock().clone();
            let mut random = randomizer();
            last_fm_radio_placement::place(
                &songs,
                |song: &Song| !song.is_local,
                |song: &Song| Some(song.artist.clone()),
                Some(&seed.artist),
                Spacing::artists(last_fm_radio_spacing::GAP),
                share,
                &mut *random,
            )
        }
    }

    /// Sound check: a library pick that sounds far from the seed slips down, one that sounds
    /// close moves up. Only songs Octo has analyzed have a sound, so outside songs keep their score.
    fn apply_sonic_ranking(&self, seed: &RadioSeed, scored: &mut [(Song, f64)]) {
        if let Some(sonic) = &self.sonic
            && self.settings.current().radio_sources.sounds_alike
            && let Some(seed_song) = seed.library_song.as_ref().filter(|song| !song.id.is_empty())
        {
            let fit = sonic.fit_factors(
                &seed_song.id,
                scored
                    .iter()
                    .filter(|(song, _)| song.is_local)
                    .map(|(song, _)| song.id.as_str()),
            );
            if !fit.is_empty() {
                for (song, score) in scored.iter_mut() {
                    *score *= fit.get(&song.id).copied().unwrap_or(1.0);
                }
                // A stable sort, highest score first.
                scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ResolveMode {
    PreferLocal,
    LocalOnly,
    OutsideOnly,
}

async fn resolve_batch(
    chunk: &[RadioPick],
    auth: &IndexMap<String, String>,
    resolver: &LastFmRadioTrackResolver,
    mode: ResolveMode,
    remaining: Duration,
) -> Vec<Option<Song>> {
    let gate = Semaphore::new(10);
    futures::future::join_all(chunk.iter().map(|pick| {
        let gate = &gate;
        async move {
            let _permit = gate.acquire().await.expect("the gate is never closed");
            tokio::time::timeout(remaining, resolve(pick, auth, resolver, mode))
                .await
                .ok()
                .flatten()
        }
    }))
    .await
}

/// One pick as a song the listener can play, marked with its source.
async fn resolve(
    pick: &RadioPick,
    auth: &IndexMap<String, String>,
    resolver: &LastFmRadioTrackResolver,
    mode: ResolveMode,
) -> Option<Song> {
    let song = match (mode, &pick.library_song, &pick.track) {
        (ResolveMode::OutsideOnly, Some(_), _) => None,
        (_, Some(library), _) if pick.needs_reading => {
            resolver.read_library_song(&library.id, auth).await
        }
        (_, Some(library), _) => Some(library.clone()),
        (ResolveMode::LocalOnly, None, Some(track)) => {
            resolver
                .resolve_local_only(&track.artist, &track.title, auth)
                .await
        }
        (ResolveMode::OutsideOnly, None, Some(track)) => {
            resolver
                .resolve_outside_only(
                    &track.artist,
                    &track.title,
                    track.duration,
                    track.catalog_seconds.zip(track.catalog_from),
                    auth,
                    track
                        .you_tube_id
                        .as_deref()
                        .map(|video| (video, track.you_tube_seconds)),
                )
                .await
        }
        (ResolveMode::PreferLocal, None, Some(track)) => {
            resolver
                .resolve(
                    &track.artist,
                    &track.title,
                    track.duration,
                    track.catalog_seconds.zip(track.catalog_from),
                    auth,
                    track
                        .you_tube_id
                        .as_deref()
                        .map(|video| (video, track.you_tube_seconds)),
                )
                .await
        }
        (_, None, None) => {
            debug!("radio resolve failed for a {} pick", pick.provider);
            None
        }
    };
    song.map(|mut song| {
        song.suggested_by = radio_provider::display_name(Some(&pick.provider)).map(str::to_string);
        song
    })
}

#[cfg(test)]
#[path = "song_radio_service_tests.rs"]
mod tests;
