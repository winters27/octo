//! How long what a person heard of an outside song runs: the heard video's own length (its
//! record's, the length the song knows for that video, the shim's facts of it, the heard print's
//! when it reached the end, a whole-song print of it), or a heard file's own length. Never the
//! catalog's: a heard radio edit is the radio edit. Also the length the song's next play runs,
//! and the length a lyrics lookup is bound to.

use octo_core::fingerprint::heart_gate::{HeardRecord, HeardSource};
use octo_core::soulseek::SoulseekRouting;

use crate::services::gate::library_read::open_tags;
use crate::services::prefetch::heard_samples::{HeardSamples, WholePrint, sample_id_of};
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::you_tube::YouTubeResolver;
use crate::services::you_tube::you_tube_resolver::Lane;

/// What a heard length is read from: the registry, the shim (for a video's facts), the heard
/// samples (for prints and copies).
pub struct HeardLengthContext<'a> {
    pub registry: &'a ExternalIdRegistry,
    pub facts: Option<&'a YouTubeResolver>,
    pub samples: Option<&'a HeardSamples>,
}

fn positive(seconds: Option<i32>) -> Option<u32> {
    seconds.filter(|s| *s > 0).and_then(|s| u32::try_from(s).ok())
}

/// The length of what `source` (of the song `id`) played, as `record` heard it.
pub async fn heard_seconds(
    ctx: &HeardLengthContext<'_>,
    id: &str,
    source: &HeardSource,
    record: Option<&HeardRecord>,
) -> Option<u32> {
    match source {
        HeardSource::Video { id: video, .. } => {
            if let Some(seconds) = positive(record.and_then(|record| record.seconds)) {
                return Some(seconds);
            }
            if let Some(seconds) = positive(ctx.registry.video_seconds_of(id, video)) {
                return Some(seconds);
            }
            if let Some(resolver) = ctx.facts
                && let Some(seconds) = positive(
                    resolver
                        .facts_lookup(video, Lane::Background)
                        .await
                        .found()
                        .and_then(|facts| facts.seconds),
                )
            {
                return Some(seconds);
            }
            let (Some(samples), Some(record)) = (ctx.samples, record) else {
                return None;
            };
            let sample = record
                .sample_id
                .clone()
                .unwrap_or_else(|| sample_id_of(&record.source));
            if let Some(prints) = samples.prints(&sample).filter(|prints| prints.reaches_end)
                && let Some(seconds) = positive(Some(prints.seconds))
            {
                return Some(seconds);
            }
            match samples.whole_song_print(record).await {
                WholePrint::Ready(_, seconds) => positive(seconds),
                WholePrint::Busy | WholePrint::Gone | WholePrint::NotPrinted => None,
            }
        }
        HeardSource::Copy { .. } => ctx
            .samples
            .and_then(|samples| positive(samples.copy_seconds(source))),
        HeardSource::Library { path } | HeardSource::Acquired { path } => file_seconds(path),
    }
}

/// A file's own length.
pub fn file_seconds(path: &str) -> Option<u32> {
    positive(open_tags(path).ok().map(|file| file.duration_seconds()))
}

/// The heard audio's own length as a gate keeps it from a record alone: the record's, else the
/// length the song `id` knows for the heard video. Never the catalog's.
pub fn recorded_seconds(
    registry: Option<&ExternalIdRegistry>,
    id: &str,
    heard: Option<&HeardRecord>,
) -> Option<i32> {
    let heard = heard?;
    heard.seconds.filter(|seconds| *seconds > 0).or_else(|| {
        let video = heard.source.video_id()?;
        registry?
            .video_seconds_of(id, video)
            .filter(|seconds| *seconds > 0)
    })
}

/// The length a play's window runs: the served source's own. A served file's (a kept copy, a copy
/// fetched ahead, the lossless FLAC); else the served video's own (`video`, else the video the
/// song's next play starts on), which its FLAC stand-in runs too; the catalog's only when neither
/// is known.
pub fn served_seconds(
    registry: &ExternalIdRegistry,
    id: &str,
    file: Option<&str>,
    video: Option<&str>,
) -> Option<i32> {
    let raw = registry.row_facts_raw(id);
    let own = match file {
        Some(path) => file_seconds(path).and_then(|seconds| i32::try_from(seconds).ok()),
        None => video
            .map(str::to_string)
            .or_else(|| raw.as_ref().and_then(|raw| raw.video.clone()))
            .and_then(|video| registry.video_seconds_of(id, &video)),
    };
    own.filter(|seconds| *seconds > 0)
        .or_else(|| raw.and_then(|raw| raw.catalog).filter(|seconds| *seconds > 0))
}

/// The length the song's next play runs: the video it starts on, else the catalog's. Read by the
/// heart's listening wait.
pub fn playing_seconds(registry: &ExternalIdRegistry, id: &str) -> Option<i32> {
    let raw = registry.row_facts_raw(id)?;
    raw.seconds.filter(|s| *s > 0).or(raw.catalog)
}

/// The length a lyrics lookup of the song is bound to: the catalog's, else the pin's own length
/// when YouTube Music's song row named the pin (a release track), else none.
pub fn lyrics_seconds(routing: &SoulseekRouting) -> Option<i32> {
    ExternalIdRegistry::catalog_of(routing).or_else(|| {
        routing
            .song_row_video
            .then_some(routing.stream_seconds)
            .flatten()
            .filter(|s| *s > 0)
    })
}

#[cfg(test)]
#[path = "heard_length_tests.rs"]
mod tests;
