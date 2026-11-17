//! The one length a download of an outside song checks its files against, and each heart gate
//! its own verdicts against: from catalogs of this very track only, never a video's or a file's
//! length, and never the mint length an id was made from. In order: the catalog's length of the
//! track (Deezer, MusicBrainz, Lidarr, an import, ListenBrainz); the heart's resolved catalog
//! track's; the ISRC's catalog track's (title guarded); Last.fm's; a live catalog lookup guarded
//! by title and album; else none. A catalog that could not answer holds a download whose person
//! would hold for Deezer; every other download takes the bulk lane's own answer, and work nobody
//! waits on (an import, a replacement) asks the bulk lane first.

use async_trait::async_trait;
use octo_core::common::version_gap::{Against, other_version};
use octo_core::fingerprint::heart_gate::{AcquisitionOrigin, ExpectedSeconds, HeartGate, WaitingFor};
use octo_core::fingerprint::verification::core_title;
use octo_core::metadata::deezer_metadata_service::CatalogTrackAnswer;
use octo_core::soulseek::SoulseekRouting;
use octo_core::soulseek::catalog_length::CatalogSource;

use crate::services::common::heart_acquisition_coordinator::files_hold;
use crate::services::metadata::DeezerMetadataService;
use crate::services::metadata::deezer_metadata_service::TrackAnswer;

/// What the chain came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedOutcome {
    Value(u32),
    /// Nothing vouches for a length.
    None,
    /// A catalog could not answer: a download that holds for it waits.
    Wait,
}

impl ExpectedOutcome {
    pub fn seconds(self) -> Option<u32> {
        match self {
            ExpectedOutcome::Value(seconds) => Some(seconds),
            _ => None,
        }
    }

    /// As a download or a gate keeps it: a value, or computed none.
    pub fn stored(self) -> ExpectedSeconds {
        match self {
            ExpectedOutcome::Value(seconds) => ExpectedSeconds::Some(seconds),
            _ => ExpectedSeconds::None,
        }
    }
}

/// A kept expectation in whole seconds, for the readers that compare with `i32` lengths.
pub fn as_i32(expected: &ExpectedSeconds) -> Option<i32> {
    match expected {
        ExpectedSeconds::Some(seconds) if *seconds > 0 => i32::try_from(*seconds).ok(),
        _ => None,
    }
}

/// Whether a gate of `origin` holds its download while a catalog cannot answer: as it would hold
/// for Deezer. A play, a family request and an import never hold for it, and a replacement takes
/// the bulk lane's answer instead.
pub fn waits_for_catalog(origin: AcquisitionOrigin) -> bool {
    files_hold(origin, WaitingFor::Deezer) && origin != AcquisitionOrigin::Replacement
}

/// Whether `origin` is work nobody waits on, which asks the bulk lane first.
pub fn asks_bulk_first(origin: AcquisitionOrigin) -> bool {
    matches!(origin, AcquisitionOrigin::Import | AcquisitionOrigin::Replacement)
}

/// The one ISRC rule: the song's own, else its routing's.
pub fn isrc_of<'a>(song: Option<&'a str>, routing: &'a SoulseekRouting) -> Option<&'a str> {
    song.map(str::trim).filter(|isrc| !isrc.is_empty()).or_else(|| {
        routing
            .isrc
            .as_deref()
            .map(str::trim)
            .filter(|isrc| !isrc.is_empty())
    })
}

/// The catalog questions the chain asks: the ISRC's track, and a track by its names, each on the
/// interactive lane or the bulk one.
#[async_trait]
pub trait LengthCatalog: Send + Sync {
    async fn isrc_track(&self, isrc: &str, bulk: bool) -> CatalogTrackAnswer;
    async fn track(&self, artist: &str, title: &str, bulk: bool) -> TrackAnswer;
}

#[async_trait]
impl LengthCatalog for DeezerMetadataService {
    async fn isrc_track(&self, isrc: &str, bulk: bool) -> CatalogTrackAnswer {
        if bulk {
            self.track_by_isrc(isrc).await
        } else {
            self.track_by_isrc_now(isrc).await
        }
    }

    async fn track(&self, artist: &str, title: &str, bulk: bool) -> TrackAnswer {
        self.enrich_track_answered(artist, title, false, bulk).await
    }
}

/// What the chain reads: the song's routing, its ISRC, the heard catalog track's length, the
/// catalog to ask, whether a catalog that could not answer holds the download (`gated`), and
/// whether the bulk lane is asked first (`bulk_first`).
pub struct ExpectedContext<'a> {
    pub routing: &'a SoulseekRouting,
    pub isrc: Option<&'a str>,
    pub heard_catalog: Option<u32>,
    pub catalog: Option<&'a dyn LengthCatalog>,
    pub gated: bool,
    pub bulk_first: bool,
}

enum Step {
    Found(u32),
    Nothing,
    Busy,
}

fn positive(seconds: Option<i32>) -> Option<u32> {
    seconds.filter(|s| *s > 0).and_then(|s| u32::try_from(s).ok())
}

/// The routing's catalog length of this track: a non-Last.fm catalog's (`last_fm` false) or
/// Last.fm's (`last_fm` true).
fn catalog_step(routing: &SoulseekRouting, last_fm: bool) -> Option<u32> {
    let from = routing.catalog_seconds_from?;
    if matches!(from, CatalogSource::LastFm) != last_fm {
        return None;
    }
    positive(routing.catalog_seconds)
}

/// The routing's own catalog lengths (a catalog's, else Last.fm's), with no lookup: for the
/// stream path.
pub fn stored_expected(routing: &SoulseekRouting) -> Option<u32> {
    catalog_step(routing, false).or_else(|| catalog_step(routing, true))
}

async fn isrc_step(ctx: &ExpectedContext<'_>, bulk: bool) -> Step {
    let (Some(isrc), Some(catalog)) = (ctx.isrc.filter(|isrc| !isrc.trim().is_empty()), ctx.catalog) else {
        return Step::Nothing;
    };
    let answer = catalog.isrc_track(isrc, bulk).await;
    if answer.did_not_answer {
        return Step::Busy;
    }
    let asked = ctx.routing.title.as_deref().unwrap_or("");
    answer
        .tracks
        .iter()
        .find_map(|track| {
            positive(track.duration).filter(|_| !other_version(asked, &track.title, Against::Title))
        })
        .map_or(Step::Nothing, Step::Found)
}

async fn live_step(ctx: &ExpectedContext<'_>, bulk: bool) -> Step {
    let Some(catalog) = ctx.catalog else {
        return Step::Nothing;
    };
    let artist = ctx.routing.artist.as_deref().unwrap_or("").trim();
    let title = ctx.routing.title.as_deref().unwrap_or("").trim();
    if artist.is_empty() || title.is_empty() {
        return Step::Nothing;
    }
    match catalog.track(artist, title, bulk).await {
        TrackAnswer::Found(meta) => {
            let Some(seconds) = positive(meta.duration) else {
                return Step::Nothing;
            };
            let found = meta.title.as_deref().unwrap_or("").trim();
            if found.is_empty() || other_version(title, found, Against::Title) {
                return Step::Nothing;
            }
            let asked_album = ctx
                .routing
                .album
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty());
            let found_album = meta
                .album_title
                .as_deref()
                .map(str::trim)
                .filter(|a| !a.is_empty());
            if let (Some(asked_album), Some(found_album)) = (asked_album, found_album)
                && core_title(asked_album) != core_title(found_album)
                && (other_version(asked_album, found_album, Against::Title)
                    || other_version(found_album, asked_album, Against::Title))
            {
                return Step::Nothing;
            }
            Step::Found(seconds)
        }
        TrackAnswer::Missing => Step::Nothing,
        TrackAnswer::NoAnswer => Step::Busy,
    }
}

/// What one step came to on the lanes `ctx` asks: no answer holds a gated download, and is none
/// for every other.
fn lane_answer(step: Step, gated: bool) -> Result<Option<u32>, ()> {
    match step {
        Step::Found(seconds) => Ok(Some(seconds)),
        Step::Nothing => Ok(None),
        Step::Busy if gated => Err(()),
        Step::Busy => Ok(None),
    }
}

/// The ISRC's catalog track: the interactive lane, and on no answer the bulk lane's own answer
/// for a download that does not hold; a bulk-first download asks the bulk lane alone.
async fn by_isrc(ctx: &ExpectedContext<'_>) -> Result<Option<u32>, ()> {
    let step = match isrc_step(ctx, ctx.bulk_first).await {
        Step::Busy if !ctx.gated && !ctx.bulk_first => isrc_step(ctx, true).await,
        step => step,
    };
    lane_answer(step, ctx.gated)
}

/// The guarded live lookup by name, on the lanes [`by_isrc`] asks.
async fn by_lookup(ctx: &ExpectedContext<'_>) -> Result<Option<u32>, ()> {
    let step = match live_step(ctx, ctx.bulk_first).await {
        Step::Busy if !ctx.gated && !ctx.bulk_first => live_step(ctx, true).await,
        step => step,
    };
    lane_answer(step, ctx.gated)
}

/// The chain without the heart's resolved track (the catalog's length, the ISRC's track,
/// Last.fm's length, the guarded lookup): what the heart's catalog search is asked with, so
/// nothing loops through R.
pub async fn pre_r_expected(ctx: &ExpectedContext<'_>) -> ExpectedOutcome {
    if let Some(seconds) = catalog_step(ctx.routing, false) {
        return ExpectedOutcome::Value(seconds);
    }
    match by_isrc(ctx).await {
        Ok(Some(seconds)) => return ExpectedOutcome::Value(seconds),
        Ok(None) => {}
        Err(()) => return ExpectedOutcome::Wait,
    }
    if let Some(seconds) = catalog_step(ctx.routing, true) {
        return ExpectedOutcome::Value(seconds);
    }
    match by_lookup(ctx).await {
        Ok(Some(seconds)) => ExpectedOutcome::Value(seconds),
        Ok(None) => ExpectedOutcome::None,
        Err(()) => ExpectedOutcome::Wait,
    }
}

/// The whole chain: the catalog's length, R's catalog track's, then the rest as
/// [`pre_r_expected`], else none.
pub async fn expected_seconds(ctx: &ExpectedContext<'_>) -> ExpectedOutcome {
    if let Some(seconds) = catalog_step(ctx.routing, false) {
        return ExpectedOutcome::Value(seconds);
    }
    if let Some(seconds) = ctx.heard_catalog.filter(|s| *s > 0) {
        return ExpectedOutcome::Value(seconds);
    }
    pre_r_expected(ctx).await
}

/// The whole chain once `pre_r` (the chain without R's track) is known and R's catalog track
/// named `heard_catalog`: no lookup is asked twice.
pub fn after_r(
    routing: &SoulseekRouting,
    pre_r: ExpectedOutcome,
    heard_catalog: Option<u32>,
) -> ExpectedOutcome {
    if let Some(seconds) = catalog_step(routing, false) {
        return ExpectedOutcome::Value(seconds);
    }
    match heard_catalog.filter(|s| *s > 0) {
        Some(seconds) => ExpectedOutcome::Value(seconds),
        None => pre_r,
    }
}

/// What a download's expectation is asked with beyond its gates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadAsk {
    /// The length its queuer stated (a replacement's own).
    pub carried: Option<u32>,
    /// Work nobody waits on (a download ahead, a cache fill, a replacement, an import): the bulk
    /// lane first.
    pub bulk_first: bool,
    /// Whether a catalog that cannot answer may hold the download at all (never a keep, nor a
    /// download of files already held or landed).
    pub may_wait: bool,
    /// Whether the first gate's expectation was worked out just now over this same routing.
    pub first_settled: bool,
}

/// A download's one expectation: the length its queuer carried (a replacement's own), else the
/// first gate's worked-out length (a none worked out just now stands: the chain would answer the
/// same), else the chain over the song's routing with the first gate's R, held on a catalog that
/// could not answer only when the download may wait and one of the gates' people would hold for
/// it. A download of an id the registry does not hold gets none: no catalog named a length of
/// its track.
pub async fn expected_for(
    ask: DownloadAsk,
    gates: &[HeartGate],
    routing: Option<&SoulseekRouting>,
    catalog: Option<&dyn LengthCatalog>,
) -> ExpectedOutcome {
    if let Some(seconds) = ask.carried.filter(|seconds| *seconds > 0) {
        return ExpectedOutcome::Value(seconds);
    }
    if let Some(first) = gates.first() {
        if let Some(seconds) = first.expected_seconds.value() {
            return ExpectedOutcome::Value(seconds);
        }
        if ask.first_settled && first.expected_seconds.is_computed() {
            return ExpectedOutcome::None;
        }
    }
    let Some(routing) = routing else {
        return ExpectedOutcome::None;
    };
    expected_seconds(&ExpectedContext {
        routing,
        isrc: isrc_of(None, routing),
        heard_catalog: gates
            .first()
            .and_then(|gate| gate.r.as_ref())
            .and_then(|r| r.catalog_seconds),
        catalog,
        gated: ask.may_wait && gates.iter().any(|gate| waits_for_catalog(gate.origin)),
        bulk_first: ask.bulk_first,
    })
    .await
}

/// Works out, before any file is judged, the expectation of each gate built or saved without
/// one: the chain over the song's routing with that gate's resolved catalog track, held on a
/// catalog that could not answer by that gate's own rule ([`waits_for_catalog`]) while `may_wait`.
/// The places in `gates` it worked out; None when it held (the download holds on Deezer). A song
/// with no routing gets none.
pub async fn settle_gates(
    gates: &mut [HeartGate],
    routing: Option<&SoulseekRouting>,
    catalog: Option<&dyn LengthCatalog>,
    may_wait: bool,
) -> Option<Vec<usize>> {
    let mut settled = Vec::new();
    for (index, gate) in gates.iter_mut().enumerate() {
        if gate.expected_seconds.is_computed() {
            continue;
        }
        settled.push(index);
        let Some(routing) = routing else {
            gate.expected_seconds = ExpectedSeconds::None;
            continue;
        };
        let outcome = expected_seconds(&ExpectedContext {
            routing,
            isrc: isrc_of(None, routing),
            heard_catalog: gate.r.as_ref().and_then(|r| r.catalog_seconds),
            catalog,
            gated: may_wait && waits_for_catalog(gate.origin),
            bulk_first: asks_bulk_first(gate.origin),
        })
        .await;
        if outcome == ExpectedOutcome::Wait {
            return None;
        }
        gate.expected_seconds = outcome.stored();
    }
    Some(settled)
}

#[cfg(test)]
#[path = "expected_length_tests.rs"]
mod tests;
