//! The Soulseek metadata service. The routing model is
//! `octo_core::soulseek::soulseek_metadata_service`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use futures::FutureExt;
use futures::StreamExt;
use futures::future::{BoxFuture, Shared};
use octo_core::common::{SongIdentity, dotnet};
use octo_core::metadata::apple_as_deezer::apple_id;
use octo_core::metadata::deezer_metadata_service::{
    AlbumAnswer, AlbumHit, ArtistHit, TrackMeta, titled_release_types,
};
use octo_core::models::domain::{Album, Artist, Song, explicit_status};
use octo_core::models::search::SearchResult;
use octo_core::models::subsonic::ExternalPlaylist;
use octo_core::soulseek::catalog_length::CatalogSource;
use octo_core::soulseek::{LengthSource, RoutingKind, SecondsFrom, SongLength, SoulseekRouting, StreamFacts};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use super::external_id_registry::{ExternalIdRegistry, SharedRouting, TakeOffer};
use crate::services::cover_art::CoverArtAggregator;
use crate::services::discovery_sources::{
    BANDCAMP_LABEL, DiscoveryAlbum, DiscoveryArtist, DiscoverySourcesClient, SOUNDCLOUD_LABEL,
    YOUTUBE_MUSIC_LABEL, is_extra_album_ref, is_extra_artist_ref,
};
use crate::services::framework::InFlight;
use crate::services::i_music_metadata_service::{
    ArtistPage, ArtistPageOf, CatalogHit, IMusicMetadataService,
};
use crate::services::metadata::deezer_metadata_service::{DeezerAsked, TrackAnswer, fold_editions};
use crate::services::metadata::{DeezerMetadataService, Raced, WholeList};
use crate::services::you_tube::you_tube_music_client::{RELEASE as YTM_RELEASE, YtmRow, song_and_routing};
use crate::services::you_tube::you_tube_resolver::Lookup;
use crate::services::you_tube::{StreamSizeWarmer, YouTubeHit, YouTubeResolver};

/// The two members of `LastFmService` the length lookup uses: whether it has an API key, and
/// the duration `track.getInfo` gives a song, in seconds. A seam rather than the service.
///
/// Implemented by `LastFmService`; tests substitute a fake.
#[async_trait]
pub trait LastFmTrackLengths: Send + Sync {
    /// Whether Last.fm has an API key.
    fn has_api_key(&self) -> bool;

    /// The duration of the song's `get_track_info` answer, if any.
    async fn track_duration(&self, artist: &str, title: &str) -> Option<i32>;
}

/// Music metadata service for the YouTube-first / Soulseek-on-star architecture.
///
/// Radio queue creation is YouTube-only and lightweight: one yt-dlp search per
/// Last.fm similar track. We do NOT query Soulseek here: Soulseek is reserved
/// for the explicit "user wants to keep this" action (star / permanent download)
/// in SoulseekDownloadService.
///
/// External IDs are kept short (~30-80 chars) so Subsonic clients accept them.
/// Format:  yt|{videoId}|{artist_b64}|{title_b64}|{durationSec}
///
/// Cheap to clone: the clones share their gates and walks.
#[derive(Clone)]
pub struct SoulseekMetadataService {
    inner: Arc<Inner>,
}

/// An artist's releases and the track counts shown beside them.
#[derive(Debug, Clone, Default)]
struct ArtistWalk {
    releases: Vec<AlbumHit>,
    counts: Vec<Option<i32>>,
    /// More of the artist's releases are still being looked up.
    more_coming: bool,
}

/// The catalog artist a page settled on, and the first page of their releases.
#[derive(Debug, Clone, Default)]
struct PickedArtist {
    catalog_id: String,
    releases: Vec<AlbumHit>,
}

impl PickedArtist {
    fn new(catalog_id: &str, releases: Vec<AlbumHit>) -> Self {
        Self {
            catalog_id: catalog_id.to_string(),
            releases,
        }
    }
}

struct Inner {
    youtube: Arc<YouTubeResolver>,
    id_registry: Arc<ExternalIdRegistry>,
    deezer: Arc<DeezerMetadataService>,
    cover_art: Arc<CoverArtAggregator>,
    last_fm: Option<Arc<dyn LastFmTrackLengths>>,

    /// Ids with a lookup queued or running, so several clients loading one station
    /// at once do not each look its songs up again.
    length_lookups: Mutex<HashSet<String>>,

    /// The most recent background lookup, so a test can wait for it.
    last_length_warm: Mutex<Option<Shared<BoxFuture<'static, ()>>>>,

    /// The most recent pass finishing a search's rows, so a test can wait for it.
    last_rows_finish: Mutex<Option<Shared<BoxFuture<'static, ()>>>>,

    // Shared across ALL invocations, not created per call. The shim runs 5
    // yt-dlp processes at a time; per-invocation semaphores let the three
    // prewarm triggers (radio, scrobble, external search) stack to 12
    // concurrent /search against it, and the old value of 6 here exceeded the
    // whole gate on its own. Sized to the shim's background capacity
    // (MAX_CONCURRENT_YTDLP - GATE_RESERVE_INTERACTIVE). This service is
    // registered as a singleton, so an instance field is already process-wide
    // without being static (which would make parallel test runs hostile).
    prewarm_gate: Semaphore,

    // Cover art never touches the shim: it hits Deezer/iTunes/Last.fm over HTTP, and
    // Deezer's own background lane (DeezerRateLimiter::BACKGROUND_PERMITS) already bounds
    // that traffic. It needs its own gate, not prewarm_gate above: sharing that one meant
    // 24 cover-art tasks and 12 YouTube tasks fought over 3 permits with a 2s bounded
    // wait, so most cover fetches timed out and the ones that won starved YouTube prewarm.
    cover_art_prewarm_gate: Semaphore,

    // The length pass that runs after a search has its own, smaller gate. On prewarm_gate its
    // eight lookups took every permit, and a getSong right after the search waited out its two
    // seconds and showed Deezer's length instead of the video's.
    background_duration_gate: Semaphore,

    /// The catalog artist each library artist's page settled on, by the page's artist
    /// and library titles. Never on the shared routing: see find_artist_releases.
    library_picks: Mutex<HashMap<String, String>>,

    /// Walks of an artist's catalog in progress: the releases alone, and the releases with
    /// their counts filled. Keyed by the artist's id and the library titles, since those decide
    /// which artist of a name is meant. A client opens an artist's page with two requests at
    /// once, and each used to walk the catalog on its own: twice the calls against a quota
    /// search and playback share. Everything a walk asks is cached once it is back, so a
    /// finished walk leaves this and the next visit reads the cache.
    release_walks: InFlight<PickedArtist>,
    count_walks: InFlight<ArtistWalk>,

    /// The background learner a length lookup hands a song to once no catalog knows it.
    warmer: std::sync::OnceLock<Arc<StreamSizeWarmer>>,

    /// SoundCloud and Bandcamp discovery through the shim.
    discovery: std::sync::OnceLock<Arc<DiscoverySourcesClient>>,
}

/// What the foreground durations pass settled before its answer went out: whether it went out,
/// and the length each row resolved in time shows, by its place in the answer.
#[derive(Default)]
struct DurationsAnswer {
    sent: bool,
    lengths: Vec<(usize, i32)>,
}

/// How long a single song's answer waits for its album year before going out without it.
const SONG_YEAR_WAIT: Duration = Duration::from_millis(1500);

/// A search row left for after the answer: one its single track search missed, or the
/// album whose year it skipped.
enum RowToFinish {
    Missed {
        id: String,
        artist: String,
        title: String,
    },
    Year(i64),
}

/// Marks the answer sent when dropped, however the wait for it ends.
struct SentOnDrop(Arc<Mutex<DurationsAnswer>>);

impl Drop for SentOnDrop {
    fn drop(&mut self) {
        self.0.lock().sent = true;
    }
}

/// Deezer's real ceiling is ~50 requests per 5 seconds, and this runs on search3's
/// critical path, so the set that blocks a response stays small. 60 rows at 8-way
/// concurrency was roughly 65 requests/second on its own, which is what exhausted the
/// quota and poisoned the metadata caches (issue #8). DeezerRateLimiter now holds that
/// budget centrally, so this figure is about how long a user waits, not about safety.
///
/// 12 is the same "first page" figure `prewarm_you_tube_ids` already uses. It must stay above
/// `TOP_DURATION_RESOLVE_LIMIT`, or the rows that get a YouTube length hint would be reading a
/// duration nobody resolved.
const SEARCH_ENRICH_LIMIT: usize = 12;

/// The whole slice a search can return. Everything between the first page and this is filled from
/// cache and warmed for next time, because a row with no enrichment goes out with no length at
/// all, and a page of approximate lengths is better than a page of none. Deezer's length is the
/// approximation (it is not always the recording that plays), and the exact value is resolved
/// when a row is opened or played, where getSong and the native detail endpoint both call
/// `resolve_top_durations`.
const BACKGROUND_ENRICH_LIMIT: usize = 60;

// ---- Lengths for rows that went out without one ---------------------------------
//
// About half of all outside songs would reach clients with no length: search rows past
// the first page, and every station row Last.fm gave no length for. The
// station path never looked a length up at all, and what the search warm fetched only
// reached Deezer's in-memory cache, so a song got its length back on a repeat search at
// best and lost it again on a restart.
//
// Nothing here holds up a response. The rows a response can complete for free
// (registry, Deezer's cache) are completed inline; the rest are looked up in the
// background and stored on the registry, so the NEXT response for the song carries the
// length. Sources are tried in order of how far their length can be trusted, and the
// first one to answer ends the chain.

/// Most rows one station response queues for a lookup. The next response
/// queues the next ones, since those done by then are no longer cold.
const STATION_LENGTH_WARM_LIMIT: usize = 20;

/// Ceiling on one song's lookup chain. Last.fm has no client timeout of its
/// own, and one hung call would otherwise stall every song queued behind it.
const LENGTH_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

// Resolve the ACTUAL YouTube video for the top of the list at search time and
// use its duration. Deezer's duration is a different recording (e.g. "Fade"
// is 3:13 on Deezer but the YouTube upload that plays is 3:45), so the scrub
// bar overran and the client's advance logic broke. Storing the videoId also
// means playback reuses this exact video (durations match) and it is prewarmed.
const TOP_DURATION_RESOLVE_LIMIT: usize = 8;

const PREWARM_QUEUE_WAIT: Duration = Duration::from_secs(2);

/// How long an artist's page waits for its albums' track counts.
const TRACK_COUNT_WAIT: Duration = Duration::from_secs(2);

/// How many unknown track counts one visit to an artist's page asks for, and how
/// many at once: gentle on the catalog's quota, which search and playback share.
const TRACK_COUNTS_PER_VISIT: usize = 20;
const TRACK_COUNTS_AT_ONCE: usize = 4;

/// How many catalog artists a name search weighs. The first hit is not reliably
/// the artist asked for: a name another artist shares, or a bigger act that contains it,
/// can come first.
const ARTIST_CANDIDATES: i32 = 5;

/// How many artists of one name a library artist's page compares against the
/// library. Each is one listing call, cached, and only made when a name is shared.
const ARTISTS_COMPARED: usize = 3;

/// How many library pages' choices are kept. Past it they start over: a choice
/// lost costs one comparison against listings the catalog cache still holds.
const LIBRARY_PICKS_KEPT: usize = 2048;

/// The songs-filed-under lookup's limit (`SongsFiledUnder`'s default).
const SONGS_FILED_UNDER_LIMIT: usize = 50;

/// A permit from `gate`, or none when it is not free within the bounded queue wait.
async fn bounded_wait(gate: &Semaphore) -> Option<tokio::sync::SemaphorePermit<'_>> {
    tokio::time::timeout(PREWARM_QUEUE_WAIT, gate.acquire())
        .await
        .ok()
        .and_then(Result::ok)
}

/// `string.Equals(a, "soulseek", OrdinalIgnoreCase)`.
fn is_ours(external_provider: &str) -> bool {
    dotnet::eq_ignore_case(external_provider, SoulseekMetadataService::PROVIDER_NAME)
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// A catalog record type as release types, a fresh list for each album.
fn release_type_list(record_type: Option<&str>, title: &str) -> Vec<String> {
    titled_release_types(record_type, title)
        .iter()
        .map(|t| t.to_string())
        .collect()
}

/// How many of an artist's releases the library holds, by the matcher's key.
fn shared_count(releases: &[AlbumHit], owned: &HashSet<String>) -> usize {
    releases
        .iter()
        .filter(|release| owned.contains(&SongIdentity::key(&release.title)))
        .count()
}

/// The artist more people follow; the catalog's own order on a tie.
fn most_followed<'a>(hits: impl IntoIterator<Item = &'a ArtistHit>) -> Option<&'a ArtistHit> {
    let mut best: Option<&ArtistHit> = None;
    for hit in hits {
        if best.is_none_or(|b| hit.fans > b.fans) {
            best = Some(hit);
        }
    }
    best
}

/// The catalog artists a name search answered that bear exactly this name.
fn same_name(hits: Vec<ArtistHit>, name: &str) -> Vec<ArtistHit> {
    hits.into_iter()
        .filter(|hit| SongIdentity::same_artist_name(&hit.name, name))
        .collect()
}

/// Standard base64 that accepts unused bits in the last character (the decoder strips
/// whitespace before it).
const DOTNET_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireCanonical),
);

fn b64_url_encode(s: &str) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(s.as_bytes())
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn b64_url_decode(s: &str) -> Option<String> {
    let mut s = s.replace('-', "+").replace('_', "/");
    match s.len() % 4 {
        2 => s.push_str("=="),
        3 => s.push('='),
        _ => {}
    }
    let compact: String = s
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n'))
        .collect();
    let bytes = DOTNET_BASE64.decode(compact).ok()?;
    // Whatever is not UTF-8 is replaced.
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// An integer with surrounding white space and a sign allowed.
fn parse_int(text: &str) -> Option<i32> {
    text.trim_matches(|c: char| matches!(c, '\u{9}'..='\u{D}' | ' '))
        .parse()
        .ok()
}

/// "artist title..." split at the first space; the title is None for a single word.
fn parse_query(query: &str) -> (String, Option<String>) {
    let trimmed = query.trim();
    match trimmed.find(' ') {
        Some(idx) if idx > 0 => (
            trimmed[..idx].to_string(),
            Some(trimmed[idx + 1..].trim().to_string()),
        ),
        _ => (trimmed.to_string(), None),
    }
}

impl SoulseekMetadataService {
    pub const PROVIDER_NAME: &'static str = "soulseek";

    /// Outside artist rows for catalog artists found by a search, each registered so it opens.
    /// Which artist of a name a row stands for is settled only with an id that may be (see
    /// `Inner::may_settle`): the rows of a search Apple's catalog answered during a Deezer blip
    /// leave the artist unsettled. With `settle` false (rows Apple gave in a race) nothing is
    /// settled at all.
    fn artists_from_hits(&self, hits: Vec<ArtistHit>, settle: bool) -> Vec<Artist> {
        let inner = &self.inner;

        // Two catalog artists of one name get one id, so they are one row: two rows opening
        // the same page would only confuse. The row is the artist Octo already settled on for
        // that name, else the one more people follow. (GroupBy keeps first-appearance order.)
        let mut groups: Vec<(String, Vec<ArtistHit>)> = Vec::new();
        for hit in hits {
            match groups.iter_mut().find(|(name, _)| *name == hit.name) {
                Some((_, group)) => group.push(hit),
                None => groups.push((hit.name.clone(), vec![hit])),
            }
        }

        let mut artists = Vec::with_capacity(groups.len());
        for (name, same) in groups {
            // Same registry id an album row mints for its artist, because the seed is the
            // artist name alone. So an artist found here and the same artist reached from
            // an album are one entity, and getArtist answers for both.
            let id = inner.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some(name),
                ..Default::default()
            });
            let routing = inner.lookup(&id);
            let settled = routing.as_ref().and_then(|r| r.lock().external_artist_id.clone());
            let hit = same
                .iter()
                .find(|h| settled.as_deref() == Some(h.deezer_id.as_str()))
                .or_else(|| most_followed(&same))
                .expect("a group is never empty")
                .clone();
            // Remembered only when nothing is yet: an earlier search or visit to the artist's
            // page already settled which artist of the name this is. An album never settles
            // it: the name's entry is everyone's, and the first album to show a little-known
            // namesake would have decided the name for all of them. An Apple artist settles
            // only while Apple's catalog answers the searches.
            if let Some(routing) = routing {
                let unsettled = {
                    let mut r = routing.lock();
                    let unsettled =
                        r.external_artist_id.is_none() && settle && inner.may_settle(&hit.deezer_id);
                    if unsettled {
                        r.external_artist_id = Some(hit.deezer_id.clone());
                    }
                    unsettled
                };
                if unsettled {
                    inner.id_registry.register(routing);
                }
            }

            artists.push(Artist {
                id: id.clone(),
                name: hit.name.clone(),
                image_url: hit.picture_url.clone(),
                album_count: Some(hit.album_count),
                is_local: false,
                external_provider: Some(Self::PROVIDER_NAME.to_string()),
                external_id: Some(id),
            });
        }

        artists
    }

    pub fn new(
        youtube: Arc<YouTubeResolver>,
        id_registry: Arc<ExternalIdRegistry>,
        deezer: Arc<DeezerMetadataService>,
        cover_art: Arc<CoverArtAggregator>,
        last_fm: Option<Arc<dyn LastFmTrackLengths>>,
    ) -> Self {
        SoulseekMetadataService {
            inner: Arc::new(Inner {
                youtube,
                id_registry,
                deezer,
                cover_art,
                last_fm,
                length_lookups: Mutex::new(HashSet::new()),
                last_length_warm: Mutex::new(None),
                last_rows_finish: Mutex::new(None),
                prewarm_gate: Semaphore::new(3),
                cover_art_prewarm_gate: Semaphore::new(6),
                background_duration_gate: Semaphore::new(2),
                library_picks: Mutex::new(HashMap::new()),
                release_walks: InFlight::new(),
                count_walks: InFlight::new(),
                warmer: std::sync::OnceLock::new(),
                discovery: std::sync::OnceLock::new(),
            }),
        }
    }

    /// Gives the service the background learner its length lookups hand songs to. Once only.
    pub fn use_warmer(&self, warmer: Arc<StreamSizeWarmer>) {
        let _ = self.inner.warmer.set(warmer);
    }

    /// Gives the service the discovery client Bandcamp album lookups use. Once only.
    pub fn use_discovery(&self, client: Arc<DiscoverySourcesClient>) {
        let _ = self.inner.discovery.set(client);
    }

    /// Whether the background learner was given.
    #[cfg(test)]
    pub(crate) fn has_warmer(&self) -> bool {
        self.inner.warmer.get().is_some()
    }

    /// The most recent pass finishing a search's rows, for a test to wait on.
    pub async fn last_rows_finish(&self) {
        let finish = self.inner.last_rows_finish.lock().clone();
        if let Some(finish) = finish {
            finish.await;
        }
    }

    /// The most recent background length lookup, for a test to wait on (`LastLengthWarm`).
    pub async fn last_length_warm(&self) {
        let warm = self.inner.last_length_warm.lock().clone();
        if let Some(warm) = warm {
            warm.await;
        }
    }

    // ====== Short opaque ID format ======
    // Pipe-delimited fields, base64url where needed.
    //   yt|{videoId}|{artistB64}|{titleB64}|{durationSec}
    // Total length ~30-80 chars depending on artist/title length.

    pub fn encode_external_id(r: &SoulseekRouting) -> String {
        let artist = r.artist.as_deref().unwrap_or("");
        let title = r.title.as_deref().unwrap_or("");
        let dur = r.duration.map(|d| d.to_string()).unwrap_or_default();
        format!(
            "yt|{}|{}|{}|{dur}",
            r.you_tube_id.as_deref().unwrap_or(""),
            b64_url_encode(artist),
            b64_url_encode(title)
        )
    }

    pub fn try_decode_external_id(external_id: Option<&str>) -> Option<SoulseekRouting> {
        let external_id = external_id.filter(|id| !dotnet::is_blank(id))?;
        let parts: Vec<&str> = external_id.split('|').collect();
        if parts.len() < 4 || parts[0] != "yt" {
            return None;
        }
        let duration = parts.get(4).and_then(|d| parse_int(d));
        Some(SoulseekRouting {
            you_tube_id: Some(parts[1].to_string()),
            artist: Some(b64_url_decode(parts[2])?),
            title: Some(b64_url_decode(parts[3])?),
            duration,
            ..Default::default()
        })
    }
}

/// A YouTube Music search row as an outside song: registered at once, with the video and the
/// length it arrived with — the registration pattern of
/// [`IMusicMetadataService::search_songs_by_artist_title`], but pinned from the start, so the
/// routing hashes to the id it keeps and the enrichment pipeline never overwrites its video or
/// length. A catalog row is the contrast: it mints with no video and resolves one lazily. The
/// song half of `row` gets its id and provider here.
pub fn register_discovery_row(
    registry: &ExternalIdRegistry,
    mut song: Song,
    routing: SoulseekRouting,
) -> Song {
    let media_ref = routing.pinned_stream().map(str::to_string);
    let (ext, bit_rate) = match media_ref.as_deref() {
        Some(stream_ref) if stream_ref.starts_with("sc:") => (Some("m4a".to_string()), Some(160)),
        Some(stream_ref) if stream_ref.starts_with("bc:t:") => (Some("mp3".to_string()), Some(128)),
        _ => (None, None),
    };
    let id = registry.register(routing);
    registry.remember_stream(
        &id,
        media_ref.as_deref().unwrap_or_default(),
        &StreamFacts {
            seconds: song.duration,
            seconds_from: song.duration.map(|_| SecondsFrom::Listed),
            ext,
            bit_rate,
            ..Default::default()
        },
    );
    song.id = id.clone();
    song.external_provider = Some(SoulseekMetadataService::PROVIDER_NAME.to_string());
    song.external_id = Some(id);
    song
}

pub fn register_you_tube_row(registry: &ExternalIdRegistry, row: (Song, SoulseekRouting)) -> Song {
    let (song, routing) = row;
    register_discovery_row(registry, song, routing)
}

/// Registers the album route a discovery row opens, under its album page ref.
pub fn register_discovery_album(
    registry: &ExternalIdRegistry,
    source: &str,
    artist: Option<&str>,
    artist_ref: Option<&str>,
    album: &str,
    album_ref: &str,
    artwork_url: Option<&str>,
) -> String {
    registry.register(SoulseekRouting {
        kind: RoutingKind::Album,
        artist: artist.map(str::to_string),
        artist_ref: artist_ref
            .map(str::trim)
            .filter(|reference| !reference.is_empty())
            .map(str::to_string),
        album: Some(album.to_string()),
        stream_ref: Some(album_ref.to_string()),
        discovery_source: Some(source.to_string()),
        artwork_url: artwork_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string),
        ..Default::default()
    })
}

/// Registers a discovery source artist, keyed by its source ref when one is known.
pub fn register_discovery_artist(
    registry: &ExternalIdRegistry,
    source: &str,
    name: &str,
    artist_ref: Option<&str>,
    image_url: Option<&str>,
) -> String {
    let reference = artist_ref
        .map(str::trim)
        .filter(|reference| is_extra_artist_ref(reference));
    registry.register(SoulseekRouting {
        kind: RoutingKind::Artist,
        artist: Some(name.to_string()),
        stream_ref: reference.map(str::to_string),
        discovery_source: Some(source.to_string()),
        artwork_url: image_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string),
        ..Default::default()
    })
}

fn discovery_artist_id(registry: &ExternalIdRegistry, routing: &SoulseekRouting) -> Option<String> {
    let source = routing.discovery_source.as_deref()?;
    let artist_ref = routing
        .artist_ref
        .as_deref()
        .map(str::trim)
        .filter(|reference| is_extra_artist_ref(reference));
    let artist = if artist_ref.is_some() {
        routing
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())?
    } else if let Some(first) = routing
        .artists
        .iter()
        .map(|name| name.trim())
        .find(|name| !name.is_empty())
    {
        first
    } else {
        let name = routing
            .artist
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())?;
        return Some(register_discovery_artist(
            registry,
            source,
            &SongIdentity::primary_artist(name),
            None,
            None,
        ));
    };
    Some(register_discovery_artist(
        registry, source, artist, artist_ref, None,
    ))
}

fn is_discovery_source_label(source: &str) -> bool {
    matches!(
        source,
        SOUNDCLOUD_LABEL
            | BANDCAMP_LABEL
            | YOUTUBE_MUSIC_LABEL
            | "YouTube Music (song)"
            | "YouTube Music (video)"
    )
}

fn is_discovery_artist_routing(routing: &SoulseekRouting) -> bool {
    routing.kind == RoutingKind::Artist
        && (routing
            .stream_ref
            .as_deref()
            .map(str::trim)
            .is_some_and(is_extra_artist_ref)
            || routing
                .discovery_source
                .as_deref()
                .is_some_and(is_discovery_source_label))
}

fn remember_routing_artwork(registry: &ExternalIdRegistry, id: &str, url: Option<&str>) {
    let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) else {
        return;
    };
    let Some(shared) = registry.lookup(id) else {
        return;
    };
    let changed = {
        let mut routing = shared.lock();
        if routing
            .artwork_url
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            routing.artwork_url = Some(url.to_string());
            true
        } else {
            false
        }
    };
    if changed {
        registry.register(shared);
    }
}

/// The album id a discovery row with no album page shows, so every response for it agrees.
pub fn discovery_placeholder_album_id(song_id: &str) -> String {
    format!("{song_id}-al")
}

/// The catalog ids of the clean copies in an album listing: a release that is not marked
/// explicit beside one of the same artist and title that is. The listing alone does not tell a
/// clean edit from an album that never had explicit words, but its explicit twin does.
pub(crate) fn clean_copies(hits: &[AlbumHit]) -> HashSet<String> {
    let key = |hit: &AlbumHit| (SongIdentity::key(&hit.artist), SongIdentity::key(&hit.title));
    let explicit: HashSet<(String, String)> = hits
        .iter()
        .filter(|hit| hit.explicit_lyrics == Some(true))
        .map(key)
        .collect();
    hits.iter()
        .filter(|hit| hit.explicit_lyrics == Some(false) && explicit.contains(&key(hit)))
        .map(|hit| hit.deezer_id.clone())
        .collect()
}

impl Inner {
    /// Album search rows, each registered so it opens, plays and stars like any outside
    /// album. With `fold`, repeat editions of one record are one row (see `fold_editions`).
    async fn album_search(&self, query: &str, limit: i32, fold: bool) -> Vec<Album> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Vec::new();
        }
        let hits = self.deezer.search_albums(query, limit, false).await;
        let hits = if fold { fold_editions(hits, true) } else { hits };
        self.album_rows(hits)
    }

    /// [`Self::album_search`] for a search a person is waiting on: when Deezer goes quiet
    /// mid-search, the albums Apple's catalog lists go through the same folding and registration,
    /// and the answer says they came from Apple (they are for this one answer only).
    async fn album_search_raced(&self, query: &str, limit: i32, fold: bool) -> Raced<Vec<Album>> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Raced::deezer(Vec::new());
        }
        let raced = self.deezer.search_albums_raced(query, limit).await;
        let hits = if fold {
            fold_editions(raced.rows, true)
        } else {
            raced.rows
        };
        Raced {
            rows: self.album_rows(hits),
            from_apple: raced.from_apple,
        }
    }

    /// Catalog albums as outside album rows, each registered so it opens, plays and stars.
    fn album_rows(&self, hits: Vec<AlbumHit>) -> Vec<Album> {
        let mut albums = Vec::with_capacity(hits.len());
        let clean_copies = clean_copies(&hits);

        for hit in hits {
            // The registry id is the external id everywhere: getAlbum, getCoverArt and
            // star all round-trip through it. The Deezer id rides along on the routing
            // so album detail can fetch the exact tracklist without a name lookup. A clean copy
            // listed beside its explicit original gets an id of its own, or the two rows would
            // open the same album.
            let words = if clean_copies.contains(hit.deezer_id.as_str()) {
                Some(explicit_status::CLEAN)
            } else {
                (hit.explicit_lyrics == Some(true)).then_some(explicit_status::EXPLICIT)
            };
            let album_id = self.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Album,
                artist: Some(hit.artist.clone()),
                album: Some(hit.title.clone()),
                external_album_id: Some(hit.deezer_id.clone()),
                explicit_content: words,
                version: explicit_status::version_of(words),
                ..Default::default()
            });
            let artist_id = self.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some(hit.artist.clone()),
                ..Default::default()
            });

            albums.push(Album {
                id: album_id.clone(),
                title: hit.title.clone(),
                artist: hit.artist.clone(),
                artist_id: Some(artist_id),
                year: hit.year,
                song_count: Some(hit.track_count),
                cover_art_url: hit.cover_url.clone(),
                release_types: release_type_list(hit.record_type.as_deref(), &hit.title),
                explicit_content_lyrics: words,
                is_local: false,
                external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
                external_id: Some(album_id),
                ..Default::default()
            });
        }

        albums
    }

    fn lookup(&self, id: &str) -> Option<SharedRouting> {
        self.id_registry.lookup(id)
    }

    /// Whether the song under `id` was minted with a video (a YouTube Music search row): such a
    /// row keeps the video and the length it arrived with, and no catalog answer or durations
    /// pass replaces them.
    fn pins_a_stream(&self, id: &str) -> bool {
        self.lookup(id)
            .is_some_and(|r| r.lock().pinned_stream().is_some())
    }

    /// Reflect a catalog answer onto the song and its shared routing, so getSong stays
    /// consistent, and remember its length. The catalog's album only fills a blank one: the
    /// track it matched can sit on a compilation, and the album the song already names is the
    /// one it came from. A row minted with a video keeps the length it arrived with.
    fn apply_track_meta(&self, song: &mut Song, meta: &TrackMeta) {
        if !self.pins_a_stream(&song.id)
            && let Some(d) = meta.duration.filter(|&d| d > 0)
        {
            song.duration = Some(d);
        }
        if dotnet::is_blank(&song.album)
            && let Some(album) = meta.album_title.as_deref().filter(|a| !dotnet::is_blank(a))
        {
            song.album = album.to_string();
        }
        if let Some(words) = meta.explicit_content {
            song.explicit_content_lyrics = Some(words);
        }
    }

    fn reflect_on_routing(&self, id: &str, meta: &TrackMeta) {
        // Reflect onto the shared routing so getSong stays consistent. A row minted with a
        // video keeps the length it arrived with: the catalog length is remembered below
        // only, and a catalog length never outranks a video's.
        if let Some(routing) = self.lookup(id) {
            {
                let mut r = routing.lock();
                if r.album.as_deref().is_none_or(dotnet::is_blank)
                    && let Some(album) = meta.album_title.as_deref().filter(|a| !dotnet::is_blank(a))
                {
                    r.album = Some(album.to_string());
                }
                if let Some(said) = meta.explicit_content {
                    r.explicit_content = Some(said);
                }
            }
            self.id_registry.mark_changed(id);
        }
        self.id_registry
            .remember_length(id, meta.duration, LengthSource::Deezer);
    }

    /// One song's video and its length from the shim's quick lookup: the video is pinned on
    /// the routing for playback and its length remembered as the video's. `background`: the
    /// song is already with the client, so only the routing is written and a video a play
    /// pinned meanwhile is kept.
    async fn resolve_video_length(&self, song: &mut Song, background: bool) {
        let refused = self
            .lookup(&song.id)
            .map(|r| r.lock().refused_videos.clone())
            .unwrap_or_default();
        let Some(hit) = self
            .find_video(&song.artist, &song.title, song.duration, &refused, background)
            .await
        else {
            return;
        };
        if let Some(shown) = self.keep_video(&song.id, &hit, background) {
            song.duration = Some(shown);
        }
    }

    /// The video for `artist - title` and its length, without its stream: YouTube Music's row
    /// for the song first, else the shim's metadata-only yt-dlp lookup (a flat search, no URL
    /// solve). `length` is the length known for the song: YouTube Music keeps to rows within a
    /// few seconds of it, and yt-dlp takes it as a hint for the closest-length video rather
    /// than a long-form or compilation upload. A video in `refused` is never the answer.
    async fn find_video(
        &self,
        artist: &str,
        title: &str,
        length: Option<i32>,
        refused: &[String],
        background: bool,
    ) -> Option<YouTubeHit> {
        if let Some(hit) = self
            .youtube
            .music_song(artist, title, length, background)
            .await
            .filter(|h| !refused.contains(&h.video_id))
        {
            debug!("'{artist} - {title}': video {} from YouTube Music", hit.video_id);
            return Some(hit);
        }
        let hit = self
            .youtube
            .meta(&format!("{artist} {title}"), length, background)
            .await
            .filter(|h| !h.video_id.is_empty() && !refused.contains(&h.video_id))?;
        debug!("'{artist} - {title}': video {} from yt-dlp", hit.video_id);
        Some(hit)
    }

    /// Offers `hit` as the song under `song_id`'s video: pinned with its stream facts and listed
    /// length in one write when the song has no pin (or one it refuses), else the pin stays (a
    /// pin a play or a person made is never replaced) and a stale-ranked one it disagrees with
    /// is left to the recheck. Returns, in the foreground only, the length of the video the song
    /// now plays, for the row this answer carries. Nothing is kept for a video the song refuses.
    fn keep_video(&self, song_id: &str, hit: &YouTubeHit, background: bool) -> Option<i32> {
        let routing = self.lookup(song_id)?;
        let snapshot = routing.snapshot();
        // A song whose version a person chose keeps its video and the length it has.
        if self.id_registry.pin_guarded(&snapshot) || snapshot.refuses_video(&hit.video_id) {
            return None;
        }
        match self.id_registry.offer_background_hit(song_id, hit) {
            TakeOffer::AsBefore => {
                if self.id_registry.remember_hit_from(song_id, hit) {
                    self.id_registry.remember_pick(song_id, &hit.video_id, hit.pick);
                } else if snapshot.video_pick < SoulseekRouting::VIDEO_PICK
                    && snapshot
                        .you_tube_id
                        .as_deref()
                        .is_some_and(|pinned| !pinned.is_empty() && pinned != hit.video_id)
                {
                    self.id_registry.queue_recheck(song_id);
                }
            }
            // The song's takes have marks: only its row or the take's proven video landed, through
            // the one writer over a marked pin.
            TakeOffer::Offered(_) | TakeOffer::Kept => {}
        }
        if background {
            return None;
        }
        let plays = routing.lock().you_tube_id.clone().filter(|v| !v.is_empty())?;
        self.id_registry.video_seconds_of(song_id, &plays)
    }

    /// Picks the video for the song under `id` and pins it for playback, unless a play pinned
    /// one meanwhile: YouTube Music's row for the song first, its stream then resolved through
    /// the shim's facts, else the shim's yt-dlp search, which resolves the stream in the same
    /// run. Either way a play of the video starts from the shim's cache. Background work.
    async fn pick_and_warm_video(&self, id: &str, routing: &SharedRouting) {
        let (artist, title, length, refused) = {
            let r = routing.lock();
            (
                r.artist.clone().unwrap_or_default(),
                r.title.clone().unwrap_or_default(),
                ExternalIdRegistry::catalog_of(&r),
                r.refused_videos.clone(),
            )
        };
        match self
            .youtube
            .music_song_lookup(&artist, &title, length, true)
            .await
        {
            Lookup::Found(hit) if !refused.contains(&hit.video_id) => {
                debug!("'{artist} - {title}': video {} from YouTube Music", hit.video_id);
                if !self.keep_prewarmed_video(id, routing, &hit) {
                    return;
                }
                if let Some(facts) = self.youtube.facts(&hit.video_id, true).await {
                    self.id_registry.remember_stream(id, &hit.video_id, &facts);
                }
                return;
            }
            // YouTube Music could not answer: the song stays unpinned until a play or a later
            // prewarm picks it, rather than taking a video the play would not.
            Lookup::Failed(_) => return,
            _ => {}
        }
        let Some(hit) = self
            .youtube
            .search_skipping(&format!("{artist} {title}"), length, true, &refused)
            .await
            .filter(|h| !h.video_id.is_empty())
        else {
            return;
        };
        debug!("'{artist} - {title}': video {} from yt-dlp", hit.video_id);
        self.keep_prewarmed_video(id, routing, &hit);
    }

    /// Offers a prewarmed video as the song's pick, its facts and listed length in the same
    /// write. False when the song plays another video, which keeps it (a stale-ranked one is
    /// left to the recheck). A song whose takes have marks takes only its row or the take's proven
    /// video ([`ExternalIdRegistry::offer_background_hit`]).
    fn keep_prewarmed_video(&self, id: &str, routing: &SharedRouting, hit: &YouTubeHit) -> bool {
        let snapshot = routing.snapshot();
        if snapshot.refuses_video(&hit.video_id) {
            return false;
        }
        match self.id_registry.offer_background_hit(id, hit) {
            TakeOffer::AsBefore => {}
            // The song's takes have marks: only its row or the take's proven video lands, through
            // the one writer over a marked pin; anything else lands nothing.
            TakeOffer::Offered(plays) => return plays,
            TakeOffer::Kept => return false,
        }
        if !self.id_registry.remember_hit_from(id, hit) {
            if snapshot.video_pick < SoulseekRouting::VIDEO_PICK
                && snapshot
                    .you_tube_id
                    .as_deref()
                    .is_some_and(|pinned| !pinned.is_empty() && pinned != hit.video_id)
            {
                self.id_registry.queue_recheck(id);
            }
            return false;
        }
        self.id_registry.remember_pick(id, &hit.video_id, hit.pick);
        true
    }

    /// After a search answered: every other query for the rows its one track search missed,
    /// and the album years it skipped, one at a time on the catalog's background lane. What
    /// is found goes on the routing and in the catalog's cache, where the next answer for the
    /// rows reads it. Rows still without a length then join the length lookup.
    fn finish_rows(self: &Arc<Self>, rows: Vec<RowToFinish>) {
        if rows.is_empty() {
            return;
        }
        let this = Arc::clone(self);
        let task = tokio::spawn(async move {
            let mut still_missing = Vec::new();
            for row in rows {
                match row {
                    RowToFinish::Missed { id, artist, title } => {
                        let meta = tokio::time::timeout(
                            LENGTH_LOOKUP_TIMEOUT,
                            this.deezer.enrich_track(&artist, &title, true, true),
                        )
                        .await
                        .ok()
                        .flatten();
                        if let Some(meta) = &meta {
                            this.reflect_on_routing(&id, meta);
                        }
                        if !meta.and_then(|m| m.duration).is_some_and(|d| d > 0) {
                            still_missing.push((id, artist, title));
                        }
                    }
                    RowToFinish::Year(album_id) => {
                        let _ = tokio::time::timeout(
                            LENGTH_LOOKUP_TIMEOUT,
                            this.deezer.warm_album_year(album_id),
                        )
                        .await;
                    }
                }
            }
            this.warm_lengths(still_missing);
        });
        *self.last_rows_finish.lock() = Some(task.map(|_| ()).boxed().shared());
    }

    /// The album year of one outside song without one: the year its track lookup found, else
    /// the album's year already known, else one album lookup on the interactive lane waited for
    /// at most `wait`. A lookup still going by then is left to finish on the background lane,
    /// where it fills the cache for the next answer, and the song keeps no year.
    async fn complete_song_year(&self, song: &mut Song, wait: Duration) {
        if song.is_local || song.year.is_some_and(|y| y > 0) {
            return;
        }
        let Some(meta) = self.deezer.cached_track(&song.artist, &song.title) else {
            return;
        };
        if let Some(year) = meta.year {
            song.year = Some(year);
            return;
        }
        let Some(album_id) = meta.album_id.filter(|&id| id > 0) else {
            return;
        };
        if let Some(known) = self.deezer.cached_album_year(album_id) {
            song.year = known;
            return;
        }
        match tokio::time::timeout(wait, self.deezer.album_year_now(album_id)).await {
            Ok(year) => song.year = year,
            Err(_) => {
                let deezer = Arc::clone(&self.deezer);
                tokio::spawn(async move {
                    deezer.warm_album_year(album_id).await;
                });
            }
        }
    }

    /// Complete the rows below the first page from what is already known, then fetch the
    /// rest off the critical path so the next search for this query can complete them too.
    ///
    /// Reading the cache is free, so it happens inline and the rows it answers are real in
    /// THIS response. The fetch is not free, and awaiting it was worse than the bug it
    /// fixed: a 4s budget added 4s to every search to fill about ten rows, and a page only
    /// converged after five searches. Off the critical path the same work costs nothing and
    /// the second search answers all of it from cache.
    ///
    /// The warm still writes nothing back to a Song: what it finds goes on the routing
    /// instead, where the next response for the song reads it.
    ///
    /// Returns the rows the cache could not answer, for the caller to hand to that warm.
    fn enrich_remaining(&self, songs: Vec<&mut Song>) -> Vec<(String, String, String)> {
        let mut cold = Vec::new();
        for song in songs {
            let Some(meta) = self.deezer.cached_track(&song.artist, &song.title) else {
                cold.push(key_of(song));
                continue;
            };
            self.apply_track_meta(song, &meta);
            self.reflect_on_routing(&song.id, &meta);
        }
        cold
    }

    /// Look lengths up off the request, one song at a time, and store what is found on the
    /// registry. Order: Deezer, then Last.fm's track.getInfo; a song neither knows goes to the
    /// background learner. Songs that already have a metadata length are skipped.
    fn warm_lengths(self: &Arc<Self>, songs: impl IntoIterator<Item = (String, String, String)>) {
        let mut queued = Vec::new();
        for (id, artist, title) in songs {
            if id.is_empty() || dotnet::is_blank(&title) {
                continue;
            }
            match self.lookup(&id) {
                Some(routing) if !SongLength::has_metadata_length(&routing.lock()) => {}
                _ => continue,
            }
            if !self.length_lookups.lock().insert(id.clone()) {
                continue;
            }
            queued.push((id, artist, title));
        }
        if queued.is_empty() {
            return;
        }

        let this = Arc::clone(self);
        let task = tokio::spawn(async move {
            // Sequential on purpose: this has no deadline, and fanning out here is what
            // would eat the Deezer quota a live search needs. The year is skipped because
            // it costs a second request per album and no row shows it.
            for (id, artist, title) in queued {
                // Best-effort; the song keeps the placeholder until next time.
                let _ =
                    tokio::time::timeout(LENGTH_LOOKUP_TIMEOUT, this.look_up_length(&id, &artist, &title))
                        .await;
                this.length_lookups.lock().remove(&id);
            }
        });
        *self.last_length_warm.lock() = Some(task.map(|_| ()).boxed().shared());
    }

    async fn look_up_length(&self, id: &str, artist: &str, title: &str) {
        let meta = self.deezer.enrich_track(artist, title, false, true).await;
        if self
            .id_registry
            .remember_length(id, meta.and_then(|m| m.duration), LengthSource::Deezer)
        {
            return;
        }

        if let Some(last_fm) = self.last_fm.as_ref().filter(|l| l.has_api_key()) {
            let duration = last_fm.track_duration(artist, title).await;
            if self
                .id_registry
                .remember_length(id, duration, LengthSource::LastFm)
            {
                return;
            }
        }

        // Neither catalog knows it: the length rows show is the length of the video that plays,
        // which the background learner finds with the same pick a play makes.
        if let Some(warmer) = self.warmer.get() {
            warmer.want(id, true);
        }
    }

    /// The releases of the catalog artist an outside artist's name stands for, or none when no
    /// catalog artist has that name. The catalog id Octo already holds wins over a name search:
    /// it is the artist the user tapped in search, or the one an earlier visit settled on. On a
    /// library artist's page it must also share an album with the library, because two artists
    /// can share a name and the library says which one is meant. Without an id, only artists
    /// with this exact name count; of several, the one sharing the most albums with the
    /// library, else the one more people follow.
    ///
    /// The choice is kept for the next visit, and where depends on the page. The artist's
    /// routing is shared by everyone who reaches that name, from search, an album or a song,
    /// so an outside page keeps its choice there. A library artist's page keeps its own apart,
    /// under `page_key`: written onto the routing, the library's namesake
    /// became every listener's search row and outside page for the name.
    async fn find_artist_releases(
        &self,
        routing: SharedRouting,
        name: String,
        owned: HashSet<String>,
        page_key: String,
        require_match: bool,
    ) -> PickedArtist {
        let library_page = !owned.is_empty();
        let picked = if library_page {
            self.library_picks.lock().get(&page_key).cloned()
        } else {
            None
        };
        let known_id = picked.or_else(|| routing.lock().external_artist_id.clone());

        let mut known_releases: Option<PickedArtist> = None;
        if let Some(known) = known_id.filter(|k| !k.is_empty()) {
            let releases = self.deezer.get_artist_albums(&known, &name).await;
            let settled = PickedArtist::new(&known, releases);
            if !library_page {
                return settled;
            }
            if shared_count(&settled.releases, &owned) > 0 {
                self.keep_library_pick(&page_key, &known);
                return settled;
            }
            known_releases = Some(settled);
        }

        let raced = self.deezer.search_artists_raced(&name, ARTIST_CANDIDATES).await;
        let from_apple = raced.from_apple;
        let candidates = same_name(raced.rows, &name);
        let Some(mut pick) = most_followed(&candidates).cloned() else {
            return if require_match {
                PickedArtist::default()
            } else {
                known_releases.unwrap_or_default()
            };
        };
        let mut releases: Option<Vec<AlbumHit>> = None;
        if candidates.len() > 1 && !owned.is_empty() {
            let mut best = 0;
            // OrderByDescending(Fans): a stable sort, ties in the catalog's order.
            let mut by_fans: Vec<&ArtistHit> = candidates.iter().collect();
            by_fans.sort_by_key(|hit| std::cmp::Reverse(hit.fans));
            for candidate in by_fans.into_iter().take(ARTISTS_COMPARED) {
                let theirs = self.deezer.get_artist_albums(&candidate.deezer_id, &name).await;
                let shared = shared_count(&theirs, &owned);
                if shared <= best {
                    continue;
                }
                best = shared;
                pick = candidate.clone();
                releases = Some(theirs);
            }
            if require_match && best == 0 {
                return PickedArtist::default();
            }
        }
        let releases = match releases {
            Some(releases) => releases,
            None => self.deezer.get_artist_albums(&pick.deezer_id, &name).await,
        };
        if require_match && !owned.is_empty() && shared_count(&releases, &owned) == 0 {
            return PickedArtist::default();
        }

        if from_apple {
            // Apple's rows were for this one answer: the choice is kept nowhere.
        } else if library_page {
            self.keep_library_pick(&page_key, &pick.deezer_id);
        } else {
            let changed = {
                let mut r = routing.lock();
                if self.may_settle(&pick.deezer_id)
                    && r.external_artist_id.as_deref() != Some(pick.deezer_id.as_str())
                {
                    r.external_artist_id = Some(pick.deezer_id.clone());
                    true
                } else {
                    false
                }
            };
            if changed {
                self.id_registry.register(routing.clone());
            }
        }
        PickedArtist::new(&pick.deezer_id, releases)
    }

    /// The page of the artist `picked`, with their whole list when it is known. When it is not,
    /// it is put together behind the page: the page waits for its first track counts as ever, and
    /// takes the whole list only if that is ready by then.
    async fn walk_whole_list(&self, picked: PickedArtist, name: &str) -> ArtistWalk {
        let coming = match self
            .deezer
            .whole_artist_list(&picked.catalog_id, name, picked.releases.clone())
        {
            WholeList::Known(releases) => {
                let counts = self.fill_track_counts(&releases, true).await;
                return ArtistWalk {
                    releases,
                    counts,
                    more_coming: false,
                };
            }
            WholeList::Coming(coming) => coming,
        };
        let counts = self.fill_track_counts(&picked.releases, true).await;
        match coming.now_or_never() {
            Some(releases) => {
                let counts = self.fill_track_counts(&releases, false).await;
                ArtistWalk {
                    releases,
                    counts,
                    more_coming: false,
                }
            }
            None => ArtistWalk {
                releases: picked.releases,
                counts,
                more_coming: true,
            },
        }
    }

    /// Whether a catalog artist id may be remembered as an artist's choice: an Apple id only
    /// while Apple's catalog answers the searches (Closed or Unreachable), so an id handed out in
    /// a Deezer blip never outlives it. Every place that settles or keeps an artist id asks.
    fn may_settle(&self, deezer_artist_id: &str) -> bool {
        apple_id(deezer_artist_id).is_none() || self.deezer.searches_stand_in()
    }

    fn keep_library_pick(&self, page_key: &str, deezer_artist_id: &str) {
        if !self.may_settle(deezer_artist_id) {
            return;
        }
        let mut picks = self.library_picks.lock();
        if picks.len() >= LIBRARY_PICKS_KEPT && !picks.contains_key(page_key) {
            picks.clear();
        }
        picks.insert(page_key.to_string(), deezer_artist_id.to_string());
    }

    /// The catalog artist of this exact name an outside artist stands for: the one
    /// Octo already settled on, else the one more people follow. None when none has the name.
    /// The search is the one the album listing makes, so it costs nothing more.
    async fn find_catalog_artist(&self, routing: &SoulseekRouting) -> Option<ArtistHit> {
        let name = non_empty(routing.artist.as_deref())?;
        let candidates = same_name(self.deezer.search_artists(name, ARTIST_CANDIDATES).await, name);
        candidates
            .iter()
            .find(|hit| routing.external_artist_id.as_deref() == Some(hit.deezer_id.as_str()))
            .or_else(|| most_followed(&candidates))
            .cloned()
    }

    /// The listing carries no track counts. Each album's own record has one. Counts already
    /// known cost nothing; of the rest, the first few on the page are asked a few at a time, and
    /// the page waits a moment for them. What arrives in time is shown and the rest are kept for
    /// the next visit, so a long career fills in over a visit or two without flooding the
    /// catalog's quota. Without `fill`, only the counts already known.
    async fn fill_track_counts(&self, releases: &[AlbumHit], fill: bool) -> Vec<Option<i32>> {
        let counts = Arc::new(Mutex::new(vec![None; releases.len()]));
        let mut lookups = Vec::new();
        // Lookups still waiting when the page answers keep using it.
        let gate = Arc::new(Semaphore::new(TRACK_COUNTS_AT_ONCE));
        for (i, release) in releases.iter().enumerate() {
            if release.track_count > 0 {
                counts.lock()[i] = Some(release.track_count);
            } else if let Some(known) = self.deezer.try_known_track_count(&release.deezer_id) {
                counts.lock()[i] = known;
            } else if fill && lookups.len() < TRACK_COUNTS_PER_VISIT {
                let (deezer, gate, counts, id) = (
                    Arc::clone(&self.deezer),
                    Arc::clone(&gate),
                    Arc::clone(&counts),
                    release.deezer_id.clone(),
                );
                lookups.push(tokio::spawn(async move {
                    let Ok(_permit) = gate.acquire().await else { return };
                    let count = deezer.album_track_count(&id).await;
                    counts.lock()[i] = count;
                }));
            }
        }
        if !lookups.is_empty() {
            let _ = tokio::time::timeout(TRACK_COUNT_WAIT, futures::future::join_all(lookups)).await;
        }
        counts.lock().clone()
    }

    fn to_albums(&self, name: &str, walk: &ArtistWalk) -> Vec<Album> {
        walk.releases
            .iter()
            .zip(&walk.counts)
            .map(|(release, count)| {
                let words = (release.explicit_lyrics == Some(true)).then_some(explicit_status::EXPLICIT);
                let album_id = self.id_registry.register(SoulseekRouting {
                    kind: RoutingKind::Album,
                    artist: Some(name.to_string()),
                    album: Some(release.title.clone()),
                    external_album_id: Some(release.deezer_id.clone()),
                    explicit_content: words,
                    ..Default::default()
                });
                Album {
                    id: album_id.clone(),
                    title: release.title.clone(),
                    year: release.year,
                    song_count: Some(count.unwrap_or(release.track_count)),
                    cover_art_url: release.cover_url.clone(),
                    release_types: release_type_list(release.record_type.as_deref(), &release.title),
                    explicit_content_lyrics: words,
                    is_local: false,
                    external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
                    external_id: Some(album_id),
                    ..Default::default()
                }
            })
            .collect()
    }

    async fn artist_albums(
        self: &Arc<Self>,
        external_provider: &str,
        external_id: &str,
        library_album_titles: Option<&[String]>,
        fill_counts: bool,
        require_match: bool,
    ) -> ArtistPage {
        if !is_ours(external_provider) {
            return ArtistPage::default();
        }
        let Some(routing) = self.lookup(external_id) else {
            return ArtistPage::default();
        };
        let (discovery_ref, discovery_artist) = {
            let r = routing.lock();
            (
                r.stream_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|reference| is_extra_artist_ref(reference))
                    .map(str::to_string),
                is_discovery_artist_routing(&r),
            )
        };
        if let Some(artist_ref) = discovery_ref {
            return self.discovery_artist_page(external_id, &artist_ref).await;
        }
        if discovery_artist {
            return ArtistPage::default();
        }
        let Some(name) = non_empty(routing.lock().artist.as_deref()).map(str::to_string) else {
            return ArtistPage::default();
        };

        let owned: HashSet<String> = library_album_titles
            .unwrap_or_default()
            .iter()
            .map(|title| SongIdentity::key(title))
            .filter(|key| !key.is_empty())
            .collect();
        let mut sorted: Vec<&String> = owned.iter().collect();
        sorted.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        let key = format!(
            "{external_id}|{}|{}",
            if require_match { "strict" } else { "any" },
            sorted
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\u{1f}")
        );

        let releases = {
            let (this, routing, name, owned, key) = (
                Arc::clone(self),
                routing.clone(),
                name.clone(),
                owned.clone(),
                key.clone(),
            );
            move || {
                let walk = this.clone();
                this.release_walks.run(&key.clone(), async move {
                    walk.find_artist_releases(routing, name, owned, key, require_match)
                        .await
                })
            }
        };

        let walk = if fill_counts {
            let (this, name) = (Arc::clone(self), name.clone());
            self.count_walks
                .run(&key, async move {
                    this.walk_whole_list(releases().await, &name).await
                })
                .await
        } else {
            let found = releases().await;
            let releases = self
                .deezer
                .known_whole_list(&found.catalog_id)
                .unwrap_or(found.releases);
            let counts = self.fill_track_counts(&releases, false).await;
            ArtistWalk {
                releases,
                counts,
                more_coming: false,
            }
        };

        // Each caller gets albums of its own: a library artist's page relinks them to itself.
        self.to_page(&name, &walk)
    }

    fn to_page(&self, name: &str, walk: &ArtistWalk) -> ArtistPage {
        ArtistPage {
            albums: self.to_albums(name, walk),
            more_coming: walk.more_coming,
        }
    }

    async fn artist_albums_for_catalog_id(
        self: &Arc<Self>,
        artist_name: &str,
        catalog_artist_id: &str,
    ) -> ArtistPage {
        let id = catalog_artist_id.trim();
        if id.is_empty() {
            return ArtistPage::default();
        }
        let key = format!("catalog-artist|{id}");
        let this = Arc::clone(self);
        let name = artist_name.to_string();
        let id_owned = id.to_string();
        let walk = self
            .count_walks
            .run(&key, async move {
                let found = this.deezer.get_artist_albums(&id_owned, &name).await;
                this.walk_whole_list(PickedArtist::new(&id_owned, found), &name)
                    .await
            })
            .await;
        self.to_page(artist_name, &walk)
    }

    async fn discovery_album(
        &self,
        external_id: &str,
        album_ref: &str,
        routing: &SoulseekRouting,
    ) -> Option<Album> {
        let client = self.discovery.get()?;
        let data = if album_ref.starts_with("bc:a:") {
            client.bandcamp_album(album_ref).await.ok().flatten()?
        } else if album_ref.starts_with("sc:p:") || album_ref.starts_with("sc:ua:") {
            client.soundcloud_album(album_ref).await.ok().flatten()?
        } else if album_ref.starts_with("ytm:album:") || album_ref.starts_with("ytm:top:") {
            client.youtube_music_album(album_ref).await.ok().flatten()?
        } else {
            return None;
        };
        self.build_discovery_album(external_id, album_ref, routing, data)
    }

    fn build_discovery_album(
        &self,
        external_id: &str,
        album_ref: &str,
        routing: &SoulseekRouting,
        data: DiscoveryAlbum,
    ) -> Option<Album> {
        let artist = data.artist();
        if artist.trim().is_empty() || data.title.trim().is_empty() {
            return None;
        }
        let source = data.source;
        remember_routing_artwork(&self.id_registry, external_id, data.cover_art_url.as_deref());
        let album_artist_id = register_discovery_artist(
            &self.id_registry,
            source,
            &artist,
            data.artist_ref.as_deref(),
            None,
        );
        let mut album = Album {
            id: external_id.to_string(),
            title: data.title.clone(),
            artist: artist.clone(),
            artist_id: Some(album_artist_id.clone()),
            year: data.year,
            cover_art_url: data.cover_art_url.clone(),
            release_types: data
                .release_type
                .as_deref()
                .map(|kind| vec![kind.to_string()])
                .unwrap_or_default(),
            explicit_content_lyrics: routing.explicit_content,
            is_local: false,
            external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
            external_id: Some(external_id.to_string()),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for track in data.tracks.clone() {
            let key = track
                .media_ref
                .clone()
                .or_else(|| track.you_tube_id.clone())
                .unwrap_or_default();
            if key.trim().is_empty() || !seen.insert(key) {
                continue;
            }
            if track.title.trim().is_empty() {
                continue;
            }
            unique.push(track);
        }
        let track_cap = if source == SOUNDCLOUD_LABEL || source == YOUTUBE_MUSIC_LABEL {
            100
        } else {
            usize::MAX
        };
        let unique: Vec<_> = unique.into_iter().take(track_cap).collect();
        let total_tracks = i32::try_from(unique.len()).ok();
        for (index, track) in unique.into_iter().enumerate() {
            let track_number = track.track_number.or_else(|| i32::try_from(index + 1).ok());
            let track_art = track.artwork_url.clone().or_else(|| data.cover_art_url.clone());
            let track_artists = if track.artists.is_empty() {
                data.artists.clone()
            } else {
                track.artists.clone()
            };
            let track_artist = track_artists.join(", ");
            if track_artist.trim().is_empty() {
                continue;
            }
            let track_ref = track.artist_ref.clone().or_else(|| data.artist_ref.clone());
            let registered_ref = track_ref
                .as_deref()
                .filter(|reference| is_extra_artist_ref(reference));
            let track_artist_name = if registered_ref.is_some() {
                track_artist.as_str()
            } else {
                track_artists
                    .iter()
                    .map(|name| name.trim())
                    .find(|name| !name.is_empty())
                    .unwrap_or(track_artist.as_str())
            };
            let track_artist_id =
                register_discovery_artist(&self.id_registry, source, track_artist_name, registered_ref, None);
            let song = if source == YOUTUBE_MUSIC_LABEL {
                let Some(video_id) = track.you_tube_id.clone() else {
                    continue;
                };
                let video_type = track.video_type.clone().or_else(|| Some(YTM_RELEASE.to_string()));
                let label = if video_type.is_none() || video_type.as_deref() == Some(YTM_RELEASE) {
                    "YouTube Music (song)"
                } else {
                    "YouTube Music (video)"
                };
                let row = YtmRow {
                    video_id,
                    title: track.title.clone(),
                    artists: track_artists.clone(),
                    album: Some(data.title.clone()),
                    duration_seconds: track.duration_seconds,
                    video_type,
                    artwork_url: track_art.clone(),
                    artist_ref: registered_ref.map(str::to_string),
                };
                let (base_song, mut track_routing) = song_and_routing(&row);
                track_routing.album_stream_ref = Some(album_ref.to_string());
                track_routing.album_external_id = Some(external_id.to_string());
                track_routing.discovery_source = Some(label.to_string());
                track_routing.artist_ref = registered_ref.map(str::to_string);
                track_routing.artwork_url = track_art.clone();
                track_routing.track = track_number;
                track_routing.total_tracks = total_tracks;
                let mut registered = register_discovery_row(&self.id_registry, base_song, track_routing);
                registered.suggested_by = Some(label.to_string());
                registered.album_id = Some(external_id.to_string());
                registered.album = data.title.clone();
                registered.album_artist = Some(artist.clone());
                registered.track = track_number;
                registered.total_tracks = total_tracks;
                registered.year = data.year;
                registered.cover_art_url = track_art.clone();
                registered.cover_art_url_large = track_art;
                registered.catalog_seconds = track.duration_seconds.filter(|seconds| *seconds > 0);
                registered.artist_id = Some(track_artist_id);
                registered
            } else {
                let Some(media_ref) = track.media_ref.clone() else {
                    continue;
                };
                let track_routing = SoulseekRouting {
                    kind: RoutingKind::Song,
                    stream_ref: Some(media_ref),
                    album_stream_ref: Some(album_ref.to_string()),
                    album_external_id: Some(external_id.to_string()),
                    discovery_source: Some(source.to_string()),
                    artwork_url: track_art.clone(),
                    artist_ref: registered_ref.map(str::to_string),
                    artist: Some(track_artist.clone()),
                    artists: track_artists,
                    title: Some(track.title.clone()),
                    album: Some(data.title.clone()),
                    duration: track.duration_seconds,
                    track: track_number,
                    total_tracks,
                    video_pick: SoulseekRouting::VIDEO_NAMED,
                    ..Default::default()
                };
                let base_song = Song {
                    artist: track_artist,
                    artist_id: Some(track_artist_id),
                    title: track.title.clone(),
                    album: data.title.clone(),
                    duration: track.duration_seconds,
                    cover_art_url: track_art.clone(),
                    cover_art_url_large: track_art,
                    album_artist: Some(artist.clone()),
                    is_local: false,
                    ..Default::default()
                };
                let mut registered = register_discovery_row(&self.id_registry, base_song, track_routing);
                registered.suggested_by = Some(source.to_string());
                registered.album_id = Some(external_id.to_string());
                registered.track = track_number;
                registered.total_tracks = total_tracks;
                registered.year = data.year;
                registered.catalog_seconds = track.duration_seconds.filter(|seconds| *seconds > 0);
                registered
            };
            album.songs.push(song);
        }
        if album.songs.is_empty() {
            return None;
        }
        album.song_count = Some(album.songs.len() as i32);
        Some(album)
    }

    async fn discovery_artist(&self, artist_ref: &str) -> Option<DiscoveryArtist> {
        let client = self.discovery.get()?;
        if artist_ref.starts_with("sc:u:") {
            client.soundcloud_artist(artist_ref).await.ok().flatten()
        } else if artist_ref.starts_with("bc:b:") {
            client.bandcamp_artist(artist_ref).await.ok().flatten()
        } else if artist_ref.starts_with("ytm:artist:") {
            client.youtube_music_artist(artist_ref).await.ok().flatten()
        } else {
            None
        }
    }

    async fn discovery_artist_page(&self, external_id: &str, artist_ref: &str) -> ArtistPage {
        let Some(data) = self.discovery_artist(artist_ref).await else {
            return ArtistPage::default();
        };
        let artist_name = data.name.clone();
        let album_cap = if artist_ref.starts_with("sc:u:") { 20 } else { 50 };
        let mut seen = HashSet::new();
        let mut albums = Vec::new();
        for row in data.albums {
            if albums.len() >= album_cap || !seen.insert(row.album_ref.clone()) {
                continue;
            }
            let artist = if row.artists.is_empty() {
                artist_name.clone()
            } else {
                row.artists.join(", ")
            };
            if artist.trim().is_empty() || row.title.trim().is_empty() {
                continue;
            }
            let id = register_discovery_album(
                &self.id_registry,
                row.source,
                Some(&artist),
                row.artist_ref.as_deref(),
                &row.title,
                &row.album_ref,
                row.cover_art_url.as_deref(),
            );
            albums.push(Album {
                id: id.clone(),
                title: row.title,
                artist,
                artist_id: Some(external_id.to_string()),
                year: row.year,
                song_count: row.track_count,
                cover_art_url: row.cover_art_url,
                release_types: row.release_type.into_iter().collect(),
                is_local: false,
                external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
                external_id: Some(id),
                ..Default::default()
            });
        }
        ArtistPage {
            albums,
            more_coming: false,
        }
    }

    /// An album the catalog cannot list still has the songs Octo showed under it: at least the
    /// one whose row named it. Listing those instead of nothing is what keeps a client that
    /// opens the album of the song it is playing (Tempo, #59) from finding it empty.
    fn list_songs_filed_under(
        &self,
        album: &mut Album,
        routing: &SoulseekRouting,
        placeholder: &str,
        artist_id: &str,
    ) {
        let mut filed: Vec<(String, SoulseekRouting)> = self
            .id_registry
            .songs_filed_under(
                routing.artist.as_deref(),
                Some(placeholder),
                SONGS_FILED_UNDER_LIMIT,
            )
            .into_iter()
            .map(|(id, shared)| (id, shared.snapshot()))
            .collect();
        // OrderBy(disc ?? 1).ThenBy(track ?? int.MaxValue), stable.
        filed.sort_by_key(|(_, song)| (song.disc_number.unwrap_or(1), song.track.unwrap_or(i32::MAX)));
        for (id, song) in filed {
            album.songs.push(Song {
                id: id.clone(),
                title: song.title.clone().unwrap_or_default(),
                artist: song.artist.clone().unwrap_or_default(),
                artist_id: Some(artist_id.to_string()),
                album: album.title.clone(),
                album_id: Some(album.id.clone()),
                duration: ExternalIdRegistry::catalog_of(&song),
                catalog_seconds: ExternalIdRegistry::catalog_of(&song),
                track: song.track,
                disc_number: song.disc_number,
                isrc: song.isrc.clone(),
                year: album.year,
                cover_art_url: album.cover_art_url.clone(),
                is_local: false,
                external_provider: Some(SoulseekMetadataService::PROVIDER_NAME.to_string()),
                external_id: Some(id),
                ..Default::default()
            });
        }
        if !album.songs.is_empty() {
            album.song_count = Some(album.songs.len() as i32);
        }
    }
}

/// What the length warm needs of a song: its id, artist and title.
fn key_of(song: &Song) -> (String, String, String) {
    (song.id.clone(), song.artist.clone(), song.title.clone())
}

#[async_trait]
impl IMusicMetadataService for SoulseekMetadataService {
    async fn search_songs(&self, query: &str, _limit: i32) -> Vec<Song> {
        if dotnet::is_blank(query) {
            return Vec::new();
        }
        let (query_artist, query_title) = parse_query(query);
        self.search_songs_by_artist_title(
            &query_artist,
            query_title.as_deref().unwrap_or(query),
            1,
            None,
            None,
        )
        .await
    }

    async fn search_songs_by_artist_title(
        &self,
        artist: &str,
        title: &str,
        _limit: i32,
        duration_seconds: Option<i32>,
        catalog: Option<(i32, CatalogSource)>,
    ) -> Vec<Song> {
        self.search_songs_by_artists(artist, &[], title, duration_seconds, catalog)
            .await
    }

    async fn search_songs_by_artists(
        &self,
        artist: &str,
        artists: &[String],
        title: &str,
        duration_seconds: Option<i32>,
        catalog: Option<(i32, CatalogSource)>,
    ) -> Vec<Song> {
        if dotnet::is_blank(artist) && dotnet::is_blank(title) {
            return Vec::new();
        }
        // Only several names are kept: one name is the joined artist.
        let split: Vec<String> = if artists.len() > 1 {
            artists.to_vec()
        } else {
            Vec::new()
        };

        // INSTANT placeholder. We do NOT call YouTube here: at queue-build time we'd
        // rate-limit ourselves into oblivion (Arpeggio fans out 5-10 search3 calls
        // per radio session). YouTube resolution is deferred to /rest/stream where
        // it happens once per actual playback, sequentially as the user advances.
        let registry = &self.inner.id_registry;
        let external_id = registry.register(SoulseekRouting {
            // YouTubeId intentionally null: resolved lazily on play.
            artist: Some(artist.to_string()),
            artists: split,
            title: Some(title.to_string()),
            duration: duration_seconds,
            ..Default::default()
        });

        debug!(
            "Placeholder song registered for '{artist} - {title}' (dur={duration_seconds:?}) -> id {external_id}"
        );

        // The catalog's own length of this track, when the caller's row is a catalog row of it,
        // ranked by its source. The mint length above is the id's input and nothing else.
        if let Some((seconds, from)) = catalog {
            registry.remember_catalog(&external_id, Some(seconds), from);
        }
        // No length is known: the song goes out without one rather than with a guess. A
        // made-up length misleads a player planning a crossfade, while a missing one only
        // waits for the stream to report the real length.
        let (catalog_seconds, explicit, credited) = registry
            .lookup(&external_id)
            .map(|routing| {
                let r = routing.lock();
                // The merged routing's names, so a mint without them serves an earlier mint's.
                let credited = if r.artists.len() > 1 {
                    r.artists.clone()
                } else {
                    Vec::new()
                };
                (ExternalIdRegistry::catalog_of(&r), r.explicit_content, credited)
            })
            .unwrap_or((None, None, Vec::new()));

        vec![Song {
            id: external_id.clone(),
            title: title.to_string(),
            artist: artist.to_string(),
            credited_artists: credited,
            album: String::new(),
            duration: catalog_seconds,
            catalog_seconds,
            explicit_content_lyrics: explicit,
            is_local: false,
            external_provider: Some(Self::PROVIDER_NAME.to_string()),
            external_id: Some(external_id),
            ..Default::default()
        }]
    }

    async fn enrich_external_songs(&self, songs: &mut [Song]) {
        let inner = &self.inner;
        let mut external: Vec<&mut Song> = songs.iter_mut().filter(|s| !s.is_local).collect();
        let rest = external.split_off(external.len().min(SEARCH_ENRICH_LIMIT));
        let first_keys: Vec<(String, String, String)> = external.iter().map(|s| key_of(s)).collect();

        // First-page rows Deezer gave no length for. They join the background lookup below
        // rather than going out with no length for good.
        let missed: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
        futures::stream::iter(external)
            .for_each_concurrent(8, |song| {
                let missed = &missed;
                async move {
                    let answer = inner
                        .deezer
                        .enrich_track_answered(&song.artist, &song.title, true, false)
                        .await;
                    if answer == TrackAnswer::NoAnswer && song.explicit_content_lyrics.is_none() {
                        song.explicit_content_lyrics = Some(explicit_status::UNANSWERED);
                    }
                    let meta = answer.found();
                    if !meta.as_ref().and_then(|m| m.duration).is_some_and(|d| d > 0) {
                        missed.lock().insert(song.id.clone());
                    }
                    let Some(meta) = meta else { return };
                    inner.apply_track_meta(song, &meta);
                    if let Some(y) = meta.year {
                        song.year = Some(y);
                    }
                    inner.reflect_on_routing(&song.id, &meta);
                }
            })
            .await;

        let rest: Vec<&mut Song> = rest
            .into_iter()
            .take(BACKGROUND_ENRICH_LIMIT - SEARCH_ENRICH_LIMIT)
            .collect();
        let cold = inner.enrich_remaining(rest);
        let missed = missed.into_inner();
        let first_missed = first_keys.into_iter().filter(|(id, _, _)| missed.contains(id));
        inner.warm_lengths(first_missed.chain(cold));
    }

    async fn search_catalog_tracks(&self, query: &str, limit: i32) -> Option<Vec<CatalogHit>> {
        self.inner.deezer.search_tracks(query, limit).await
    }

    fn catalog_searches_stand_in(&self) -> bool {
        self.inner.deezer.searches_stand_in()
    }

    async fn catalog_albums_by_isrc(&self, isrcs: &[String]) -> Vec<Album> {
        let mut hits: Vec<AlbumHit> = Vec::new();
        for isrc in isrcs {
            if let DeezerAsked::Answer(hit) = self.inner.deezer.album_by_isrc(isrc).await
                && !hits.iter().any(|known| known.deezer_id == hit.deezer_id)
            {
                hits.push(hit);
            }
        }
        let mut albums = Vec::new();
        for row in self.inner.album_rows(hits) {
            if let Some(album) = self
                .get_album(
                    Self::PROVIDER_NAME,
                    row.external_id.as_deref().unwrap_or_default(),
                )
                .await
            {
                albums.push(album);
            }
        }
        albums
    }

    async fn enrich_search_rows(&self, songs: &mut [Song]) {
        let inner = &self.inner;
        let mut external: Vec<&mut Song> = songs.iter_mut().filter(|s| !s.is_local).collect();
        let rest = external.split_off(external.len().min(SEARCH_ENRICH_LIMIT));

        // One track search per row while the search waits; the year and every other query for
        // a row it missed run after the answer, on the background lane.
        let finish: Mutex<Vec<RowToFinish>> = Mutex::new(Vec::new());
        futures::stream::iter(external)
            .for_each_concurrent(8, |song| {
                let finish = &finish;
                async move {
                    let answer = inner
                        .deezer
                        .enrich_track_quick_answered(&song.artist, &song.title)
                        .await;
                    if answer == TrackAnswer::NoAnswer && song.explicit_content_lyrics.is_none() {
                        song.explicit_content_lyrics = Some(explicit_status::UNANSWERED);
                    }
                    let meta = answer.found();
                    let (id, artist, title) = key_of(song);
                    let Some(meta) = meta else {
                        finish.lock().push(RowToFinish::Missed { id, artist, title });
                        return;
                    };
                    inner.apply_track_meta(song, &meta);
                    if let Some(y) = meta.year {
                        song.year = Some(y);
                    }
                    inner.reflect_on_routing(&song.id, &meta);
                    if !meta.duration.is_some_and(|d| d > 0) {
                        finish.lock().push(RowToFinish::Missed { id, artist, title });
                    } else if meta.year.is_none()
                        && let Some(album_id) = meta.album_id
                    {
                        finish.lock().push(RowToFinish::Year(album_id));
                    }
                }
            })
            .await;

        let rest: Vec<&mut Song> = rest
            .into_iter()
            .take(BACKGROUND_ENRICH_LIMIT - SEARCH_ENRICH_LIMIT)
            .collect();
        let cold = inner.enrich_remaining(rest);
        inner.warm_lengths(cold);
        inner.finish_rows(finish.into_inner());
    }

    fn remember_file_length(&self, external_id: &str, seconds: i32) {
        self.inner
            .id_registry
            .remember_length(external_id, Some(seconds), LengthSource::File);
    }

    fn song_video(&self, external_id: &str) -> Option<String> {
        let routing = self.inner.id_registry.resolve_song(external_id, false)?;
        self.inner.id_registry.song_video(&routing.snapshot())
    }

    fn complete_song_lengths(&self, songs: &mut [Song]) {
        let inner = &self.inner;
        let mut cold = Vec::new();
        for song in songs.iter_mut() {
            if song.is_local || song.id.is_empty() {
                continue;
            }
            let Some(routing) = inner.lookup(&song.id) else {
                continue;
            };
            {
                let r = routing.lock();
                if r.kind != RoutingKind::Song || !r.has_artist_title() {
                    continue;
                }
                if SongLength::has_metadata_length(&r) || r.catalog_seconds.is_some() {
                    continue;
                }
            }

            // Free: a search for the same song may have asked Deezer already.
            if let Some(d) = inner
                .deezer
                .cached_track(&song.artist, &song.title)
                .and_then(|m| m.duration)
                .filter(|&d| d > 0)
            {
                inner
                    .id_registry
                    .remember_length(&song.id, Some(d), LengthSource::Deezer);
                continue;
            }
            cold.push(key_of(song));
        }
        inner.warm_lengths(cold.into_iter().take(STATION_LENGTH_WARM_LIMIT));
    }

    async fn resolve_top_durations(&self, songs: &mut [Song], background: bool) {
        let inner = &self.inner;
        let tasks = songs
            .iter_mut()
            .filter(|s| !s.is_local)
            // A row minted with its video (a YouTube Music search row) keeps that video and
            // its length in every pass, foreground or background.
            .filter(|s| !inner.pins_a_stream(&s.id))
            .take(TOP_DURATION_RESOLVE_LIMIT)
            .map(|song| async move {
                // The background pass runs after the client has the results, so a play may already
                // have pinned a video for this song. It keeps it, and the shim is spared the lookup.
                if background
                    && inner
                        .lookup(&song.id)
                        .is_some_and(|r| r.lock().you_tube_id.as_deref().is_some_and(|y| !y.is_empty()))
                {
                    return;
                }
                let gate = if background {
                    &inner.background_duration_gate
                } else {
                    &inner.prewarm_gate
                };
                let Some(_permit) = bounded_wait(gate).await else {
                    return;
                };
                inner.resolve_video_length(song, background).await;
            });
        futures::future::join_all(tasks).await;
    }

    fn prefetch_top_videos(&self, songs: &[Song]) {
        for song in songs
            .iter()
            .filter(|s| !s.is_local && !self.inner.pins_a_stream(&s.id))
            .take(TOP_DURATION_RESOLVE_LIMIT)
        {
            self.inner.youtube.prefetch_music_song(&song.artist, &song.title);
        }
    }

    async fn resolve_top_durations_within(
        &self,
        songs: &mut [Song],
        budget: Duration,
    ) -> Option<JoinHandle<()>> {
        let targets: Vec<(usize, Song)> = songs
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.is_local)
            // A row minted with its video is left alone: the video it arrived with is the one
            // it plays, and its length is the video's own.
            .filter(|(_, s)| !self.inner.pins_a_stream(&s.id))
            .take(TOP_DURATION_RESOLVE_LIMIT)
            .map(|(index, song)| (index, song.clone()))
            .collect();
        if targets.is_empty() {
            return None;
        }
        // Each row is settled under this lock: either before the answer goes out, and then its
        // length goes with the answer, or after, and then only the routing is written, as the
        // background pass does.
        let answer = Arc::new(Mutex::new(DurationsAnswer::default()));
        // A caller that stops waiting (its search was superseded) leaves the rest to run as
        // background lookups.
        let _sent_when_dropped = SentOnDrop(answer.clone());
        let this = self.clone();
        let shared = answer.clone();
        let mut pass = tokio::spawn(async move {
            let inner = &this.inner;
            let tasks = targets.into_iter().map(|(index, song)| {
                let answer = shared.clone();
                async move {
                    let Some(_permit) = bounded_wait(&inner.prewarm_gate).await else {
                        return;
                    };
                    // A row that starts its lookup after the answer went out is a background
                    // lookup: a video a play pinned meanwhile is kept, and the shim's background
                    // lane is used.
                    let late = answer.lock().sent;
                    if late
                        && inner
                            .lookup(&song.id)
                            .is_some_and(|r| r.lock().you_tube_id.as_deref().is_some_and(|y| !y.is_empty()))
                    {
                        return;
                    }
                    let refused = inner
                        .lookup(&song.id)
                        .map(|r| r.lock().refused_videos.clone())
                        .unwrap_or_default();
                    let Some(hit) = inner
                        .find_video(&song.artist, &song.title, song.duration, &refused, late)
                        .await
                    else {
                        return;
                    };
                    let mut answer = answer.lock();
                    let background = answer.sent;
                    if let Some(shown) = inner.keep_video(&song.id, &hit, background) {
                        answer.lengths.push((index, shown));
                    }
                }
            });
            futures::future::join_all(tasks).await;
        });
        let finished = tokio::time::timeout(budget, &mut pass).await.is_ok();
        {
            let mut answer = answer.lock();
            answer.sent = true;
            for &(index, shown) in &answer.lengths {
                songs[index].duration = Some(shown);
            }
        }
        (!finished).then_some(pass)
    }

    async fn complete_song_year(&self, song: &mut Song) {
        self.inner.complete_song_year(song, SONG_YEAR_WAIT).await;
    }

    fn refresh_outside_songs(&self, songs: &mut [Song]) {
        for song in songs.iter_mut() {
            if song.is_local || song.id.is_empty() {
                continue;
            }
            let Some(routing) = self.inner.lookup(&song.id) else {
                continue;
            };
            let r = routing.lock();
            if r.kind != RoutingKind::Song {
                continue;
            }
            // What the background found for a row the search sent without it: the album and
            // the explicit word on the routing, the year from the catalog's cache.
            if dotnet::is_blank(&song.album)
                && let Some(album) = r.album.as_deref().filter(|a| !dotnet::is_blank(a))
            {
                song.album = album.to_string();
            }
            if explicit_status::is_missing(song.explicit_content_lyrics) && r.explicit_content.is_some() {
                song.explicit_content_lyrics = r.explicit_content;
            }
            if song.year.is_none() {
                song.year = self
                    .inner
                    .deezer
                    .cached_track(&song.artist, &song.title)
                    .and_then(|meta| {
                        meta.year.or_else(|| {
                            meta.album_id
                                .and_then(|id| self.inner.deezer.cached_album_year(id))
                                .flatten()
                        })
                    });
            }
            if song.catalog_seconds.is_none() {
                song.catalog_seconds = ExternalIdRegistry::catalog_of(&r);
            }
        }
    }

    /// Fire-and-forget background prewarm: resolve the YouTube videoId (and via
    /// shim's automatic prefetch, the stream URL) for the first `top_n`
    /// placeholder songs from a search. Without this, Arpeggi's ~10s HTTP timeout
    /// fires while the cold yt-dlp ytsearch1: + yt-dlp -g chain is still running,
    /// the client cancels, and external songs never play.
    ///
    /// Only the top hits matter: search clients render in order and users almost
    /// never click past the first screen of results. Resolving 150 placeholders
    /// would saturate the shim's yt-dlp gate and waste work.
    async fn prewarm_you_tube_ids(&self, songs: &[Song], top_n: usize) {
        let ids: Vec<String> = songs
            .iter()
            .filter(|s| !s.id.is_empty())
            .map(|s| s.id.clone())
            .collect();
        self.prewarm_you_tube_ids_for_song_ids(&ids, top_n).await;
    }

    async fn prewarm_you_tube_ids_for_song_ids(&self, song_ids: &[String], top_n: usize) {
        let inner = &self.inner;
        // Skip ids whose YouTube resolution is already cached on the routing:
        // those are already warm and don't need a yt-dlp roundtrip. This is the
        // path used by the scrobble-driven sliding window: as the user advances
        // through a queue most upcoming items will still be cold, but if they
        // jump back to one we resolved earlier we don't burn shim cycles re-doing it.
        let targets: Vec<(String, SharedRouting)> = song_ids
            .iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| inner.lookup(id).map(|routing| (id.clone(), routing)))
            .filter(|(_, routing)| {
                let r = routing.lock();
                r.stream_ref.as_deref().is_none_or(str::is_empty)
                    && r.you_tube_id.as_deref().is_none_or(str::is_empty)
                    && r.has_artist_title()
            })
            .take(top_n)
            .collect();
        if targets.is_empty() {
            return;
        }

        let tasks = targets.into_iter().map(|(id, routing)| async move {
            // Bounded wait, then drop. With a shared limiter an unbounded wait
            // lets a skip-happy user pile up prewarm tasks for songs they left
            // behind five tracks ago. Prewarm is best-effort by design, so its
            // queueing is best-effort too.
            let Some(_permit) = bounded_wait(&inner.prewarm_gate).await else {
                return;
            };
            if routing
                .lock()
                .you_tube_id
                .as_deref()
                .is_some_and(|y| !y.is_empty())
            {
                return;
            }
            inner.pick_and_warm_video(&id, &routing).await;
        });
        futures::future::join_all(tasks).await;
    }

    async fn prewarm_next_streams(&self, song_ids: &[String], count: usize) -> Vec<String> {
        let inner = &self.inner;
        let next: Vec<(String, SharedRouting)> = song_ids
            .iter()
            .filter(|id| !id.is_empty())
            .filter_map(|id| inner.lookup(id).map(|routing| (id.clone(), routing)))
            .filter(|(_, routing)| {
                let r = routing.lock();
                r.kind == RoutingKind::Song && r.has_artist_title() && !r.has_stream_ref()
            })
            .take(count)
            .collect();
        let readied: Vec<String> = next.iter().map(|(id, _)| id.clone()).collect();
        let lengths_listed = inner.youtube.features().has("seconds");
        let tasks = next.into_iter().map(|(id, routing)| async move {
            // What the next play starts on: a waiting switch's chosen video, else the pin.
            let Some(raw) = inner.id_registry.row_facts_raw(&id) else {
                return;
            };
            let resolved = raw.facts.size.is_some() && (raw.seconds.is_some() || !lengths_listed);
            if raw.video.is_some() && raw.video == raw.pinned && resolved {
                return;
            }
            let Some(_permit) = bounded_wait(&inner.prewarm_gate).await else {
                return;
            };
            match raw.video {
                // The pin, its stream or its length not known yet: its facts resolve the stream
                // as a play would and name its length.
                Some(video) if raw.pinned.as_deref() == Some(video.as_str()) => {
                    if let Some(facts) = inner.youtube.facts(&video, true).await {
                        inner.id_registry.remember_stream(&id, &video, &facts);
                    }
                }
                // A chosen video the song switches to at its next play: warmed in the shim, and
                // its length kept on the choice when the choice names none.
                Some(video) => {
                    if let Some(facts) = inner.youtube.facts(&video, true).await {
                        inner.id_registry.fill_choice_seconds(&id, &video, facts.seconds);
                    }
                }
                None => inner.pick_and_warm_video(&id, &routing).await,
            }
        });
        futures::future::join_all(tasks).await;
        readied
    }

    /// Fire-and-forget background prewarm of cover art for the first `top_n`
    /// songs of a search, so a client that renders them a moment later finds the image
    /// already in [`CoverArtAggregator`]'s cache. Uses its own gate, separate from the
    /// shim-bound YouTube prewarm gate, and passes background: true through to the cover
    /// sources so this can never queue behind a live search or getCoverArt request.
    async fn prewarm_cover_art(&self, songs: &[Song], top_n: usize) {
        let inner = &self.inner;
        let targets: Vec<&Song> = songs.iter().filter(|s| !s.is_local).take(top_n).collect();
        if targets.is_empty() {
            return;
        }
        let tasks = targets.into_iter().map(|song| async move {
            let Some(_permit) = bounded_wait(&inner.cover_art_prewarm_gate).await else {
                return;
            };
            let routing = match inner.lookup(&song.id) {
                Some(routing) => routing.snapshot(),
                None => SoulseekRouting {
                    kind: RoutingKind::Song,
                    artist: Some(song.artist.clone()),
                    title: Some(song.title.clone()),
                    ..Default::default()
                },
            };
            inner.cover_art.get_cover(&routing, true).await;
        });
        futures::future::join_all(tasks).await;
    }

    async fn search_albums(&self, query: &str, limit: i32) -> Vec<Album> {
        self.inner.album_search(query, limit, false).await
    }

    async fn search_album_rows(&self, query: &str, limit: i32) -> Vec<Album> {
        self.inner.album_search(query, limit, true).await
    }

    async fn search_album_rows_raced(&self, query: &str, limit: i32) -> Raced<Vec<Album>> {
        self.inner.album_search_raced(query, limit, true).await
    }

    async fn search_artists(&self, query: &str, limit: i32) -> Vec<Artist> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Vec::new();
        }
        let hits = self.inner.deezer.search_artists(query, limit).await;
        self.artists_from_hits(hits, true)
    }

    async fn search_artists_raced(&self, query: &str, limit: i32) -> Vec<Artist> {
        if dotnet::is_blank(query) || limit <= 0 {
            return Vec::new();
        }
        let raced = self.inner.deezer.search_artists_raced(query, limit).await;
        // Rows Apple gave while Deezer was quiet settle no artist, whatever the reach says.
        self.artists_from_hits(raced.rows, !raced.from_apple)
    }

    async fn search_all(
        &self,
        query: &str,
        song_limit: i32,
        _album_limit: i32,
        _artist_limit: i32,
    ) -> SearchResult {
        let songs = self.search_songs(query, song_limit).await;
        SearchResult {
            songs,
            albums: Vec::new(),
            artists: Vec::new(),
        }
    }

    async fn get_song(&self, external_provider: &str, external_id: &str) -> Option<Song> {
        if !is_ours(external_provider) {
            return None;
        }

        // Never registers: ids a client sends must not fill the registry.
        let routing = self
            .inner
            .id_registry
            .resolve_song(external_id, false)?
            .snapshot();
        let album_ref = routing.album_stream_ref.clone().or_else(|| {
            routing
                .stream_ref
                .as_deref()
                .map(str::trim)
                .filter(|stream_ref| stream_ref.starts_with("bc:a:"))
                .map(str::to_string)
        });
        let album_id = routing
            .album_external_id
            .clone()
            .or_else(|| {
                album_ref.map(|album_ref| {
                    let album_name = routing
                        .album
                        .clone()
                        .filter(|album| !dotnet::is_blank(album))
                        .or_else(|| routing.title.clone())
                        .unwrap_or_default();
                    register_discovery_album(
                        &self.inner.id_registry,
                        routing.discovery_source.as_deref().unwrap_or(BANDCAMP_LABEL),
                        routing.artist.as_deref(),
                        routing.artist_ref.as_deref(),
                        &album_name,
                        &album_ref,
                        routing.artwork_url.as_deref(),
                    )
                })
            })
            .or_else(|| Some(discovery_placeholder_album_id(external_id)));
        let display_album = routing
            .album
            .clone()
            .filter(|album| !dotnet::is_blank(album))
            .or_else(|| routing.title.clone())
            .unwrap_or_default();
        let artwork = routing.artwork_url.clone();
        let artist_id = discovery_artist_id(&self.inner.id_registry, &routing);

        Some(Song {
            id: external_id.to_string(),
            title: routing.title.clone().unwrap_or_default(),
            artist: routing.artist.clone().unwrap_or_default(),
            artist_id,
            credited_artists: routing.artists.clone(),
            // Carried from the routing so an album download tags the album the user
            // actually hearted rather than whatever Deezer guesses from artist+title,
            // and keeps its position so the album stays in order.
            album: display_album,
            album_id,
            track: routing.track,
            disc_number: routing.disc_number,
            total_tracks: routing.total_tracks,
            // The mint length, which a re-mint of the song reads; rows read `catalog_seconds`.
            duration: routing.duration,
            catalog_seconds: ExternalIdRegistry::catalog_of(&routing),
            isrc: routing.isrc.clone(),
            explicit_content_lyrics: routing.explicit_content,
            cover_art_url: artwork.clone(),
            cover_art_url_large: artwork,
            is_local: false,
            external_provider: Some(Self::PROVIDER_NAME.to_string()),
            external_id: Some(external_id.to_string()),
            ..Default::default()
        })
    }

    async fn get_album(&self, external_provider: &str, external_id: &str) -> Option<Album> {
        if !is_ours(external_provider) {
            return None;
        }
        let inner = &self.inner;
        if let Some(song_id) = external_id.strip_suffix("-al")
            && let Some(shared) = inner.id_registry.resolve_song(song_id, false)
        {
            let song_routing = shared.snapshot();
            if song_routing.kind == RoutingKind::Song {
                let song = self.get_song(external_provider, song_id).await?;
                let title = song_routing
                    .album
                    .clone()
                    .filter(|album| !dotnet::is_blank(album))
                    .or_else(|| song_routing.title.clone())
                    .unwrap_or_else(|| song.title.clone());
                let artist_id = song.artist_id.clone().unwrap_or_else(|| {
                    let artist_name = song_routing
                        .artists
                        .first()
                        .map(String::as_str)
                        .or(song_routing.artist.as_deref())
                        .unwrap_or_default();
                    register_discovery_artist(
                        &inner.id_registry,
                        song_routing.discovery_source.as_deref().unwrap_or(BANDCAMP_LABEL),
                        artist_name,
                        song_routing.artist_ref.as_deref(),
                        None,
                    )
                });
                return Some(Album {
                    id: external_id.to_string(),
                    title,
                    artist: song_routing.artist.clone().unwrap_or_default(),
                    artist_id: Some(artist_id),
                    song_count: Some(1),
                    cover_art_url: song.cover_art_url.clone(),
                    is_local: false,
                    external_provider: Some(Self::PROVIDER_NAME.to_string()),
                    external_id: Some(external_id.to_string()),
                    songs: vec![song],
                    ..Default::default()
                });
            }
        }
        let routing = inner.lookup(external_id)?.snapshot();
        if let Some(album_ref) = routing.stream_ref.as_deref().map(str::trim).filter(|stream_ref| {
            is_extra_album_ref(stream_ref)
                && (stream_ref.starts_with("bc:a:")
                    || stream_ref.starts_with("sc:p:")
                    || stream_ref.starts_with("sc:ua:")
                    || stream_ref.starts_with("ytm:album:")
                    || stream_ref.starts_with("ytm:top:"))
        }) {
            return inner.discovery_album(external_id, album_ref, &routing).await;
        }
        if matches!(
            routing.discovery_source.as_deref(),
            Some(BANDCAMP_LABEL) | Some(SOUNDCLOUD_LABEL) | Some(YOUTUBE_MUSIC_LABEL)
        ) {
            return None;
        }

        let placeholder = routing
            .album
            .clone()
            .or_else(|| routing.title.clone())
            .unwrap_or_default();
        // Enrich by the track title (the placeholder "album" is the song title) so
        // Deezer returns the REAL album (e.g. "Creep" -> "Pablo Honey"). Degrades
        // to the placeholder name if Deezer misses or is unreachable.
        let artist_id = inner.id_registry.register(SoulseekRouting {
            kind: RoutingKind::Artist,
            artist: routing.artist.clone(),
            ..Default::default()
        });
        let artist = routing.artist.as_deref().unwrap_or("");

        // Resolve the Deezer album two ways. A search-derived routing already knows the
        // exact id. One minted from a song row does not, so recover the REAL album name
        // first (the placeholder is the song title, e.g. "Creep" -> "Pablo Honey") and
        // look the id up by name.
        let mut meta: Option<TrackMeta> = None;
        let mut deezer_album_id = routing.external_album_id.clone();
        if deezer_album_id.as_deref().is_none_or(str::is_empty) {
            let track = routing
                .album
                .as_deref()
                .or(routing.title.as_deref())
                .unwrap_or("");
            meta = inner.deezer.enrich_track(artist, track, true, false).await;
            let album_name = meta
                .as_ref()
                .and_then(|m| m.album_title.clone())
                .unwrap_or_else(|| placeholder.clone());
            deezer_album_id = inner.deezer.find_album_id(artist, &album_name).await;
            // Kept on the album, so a listing of it names the catalog's album as its songs'
            // context.
            if let Some(found) = deezer_album_id.as_deref().filter(|id| !id.is_empty())
                && let Some(shared) = inner.lookup(external_id)
            {
                let mut album = shared.lock();
                if album.external_album_id.as_deref().is_none_or(str::is_empty) {
                    album.external_album_id = Some(found.to_string());
                }
            }
        }

        let mut album = Album {
            id: external_id.to_string(),
            title: meta
                .as_ref()
                .and_then(|m| m.album_title.clone())
                .unwrap_or_else(|| placeholder.clone()),
            artist: artist.to_string(),
            artist_id: Some(artist_id.clone()),
            year: meta.as_ref().and_then(|m| m.year),
            cover_art_url: meta.as_ref().and_then(|m| m.album_cover_url.clone()),
            is_local: false,
            external_provider: Some(Self::PROVIDER_NAME.to_string()),
            external_id: Some(external_id.to_string()),
            ..Default::default()
        };

        let Some(deezer_album_id) = deezer_album_id.filter(|id| !id.is_empty()) else {
            // Logged rather than silent: this is what a user sees as an album that opens
            // with no tracks, and without a line here there is nothing to diagnose from.
            inner.list_songs_filed_under(&mut album, &routing, &placeholder, &artist_id);
            warn!(
                "getAlbum '{artist} - {placeholder}' ({external_id}): no Deezer album id resolved; listing the {} song(s) filed under it",
                album.songs.len()
            );
            return Some(album);
        };

        let lookup = inner.deezer.look_up_album_detail(&deezer_album_id).await;
        // An album with no resolvable tracklist must still render, so fall through with
        // whatever we already have rather than failing the request.
        let Some(detail) = lookup.detail else {
            // Deezer only failed to answer this time: no songs are filed in, because a
            // partial list would be taken for the whole album by a client that caches what
            // it syncs. When Deezer answered that it has no such album, or no tracks for it,
            // the songs filed under it are all there is to list.
            let stand_in = lookup.answer != AlbumAnswer::Unavailable;
            if stand_in {
                inner.list_songs_filed_under(&mut album, &routing, &placeholder, &artist_id);
            }
            let outcome = if stand_in {
                format!("listing the {} song(s) filed under it", album.songs.len())
            } else {
                "returning album without a tracklist".to_string()
            };
            warn!(
                "getAlbum '{artist} - {placeholder}' ({external_id}): Deezer album {deezer_album_id} returned no usable detail ({:?}; see the deezer warning above for why); {outcome}",
                lookup.answer
            );
            return Some(album);
        };

        album.title = detail.title.clone();
        album.year = detail.year.or(album.year);
        album.genre = detail.genre.clone();
        album.cover_art_url = detail.cover_url.clone().or(album.cover_art_url);
        album.release_types = release_type_list(detail.record_type.as_deref(), &detail.title);
        album.explicit_content_lyrics = detail.explicit_content.or(routing.explicit_content);
        // Defence in depth: the Deezer layer no longer returns a tracklist-less album,
        // but if one ever gets through, reporting zero is worse than saying nothing.
        if !detail.tracks.is_empty() {
            album.song_count = Some(detail.tracks.len() as i32);
        }
        if !dotnet::is_blank(&detail.artist) {
            album.artist = detail.artist.clone();
        }
        // Deezer says the album has no tracks at all: the songs filed under it stand in.
        if detail.tracks.is_empty() {
            inner.list_songs_filed_under(&mut album, &routing, &placeholder, &artist_id);
        }

        for track in &detail.tracks {
            // Album is carried on the ROUTING as well as the Song. The download path re-resolves
            // each track by id through `get_song`, and without this the tagger re-derives the
            // album from artist+title alone, which for a well known single often lands on a
            // greatest-hits record instead of this one.
            let track_id = inner.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some(track.artist.clone()),
                title: Some(track.title.clone()),
                album: Some(detail.title.clone()),
                duration: track.duration,
                track: track.track_position,
                disc_number: track.disc_number,
                total_tracks: Some(detail.tracks.len() as i32),
                isrc: track.isrc.clone(),
                // A clean edit's track has an id of its own, apart from the explicit album's.
                explicit_content: track.explicit_content,
                version: explicit_status::version_of(track.explicit_content),
                ..Default::default()
            });
            // The listing's own length of this very track.
            inner
                .id_registry
                .remember_catalog(&track_id, track.duration, CatalogSource::Deezer);

            album.songs.push(Song {
                id: track_id.clone(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                artist_id: Some(artist_id.clone()),
                album: detail.title.clone(),
                album_id: Some(external_id.to_string()),
                duration: track.duration,
                catalog_seconds: track.duration.filter(|seconds| *seconds > 0),
                track: track.track_position,
                disc_number: track.disc_number,
                isrc: track.isrc.clone(),
                explicit_content_lyrics: track.explicit_content,
                year: detail.year,
                genre: detail.genre.clone(),
                cover_art_url: detail.cover_url.clone(),
                cover_art_url_large: detail.cover_url.clone(),
                album_artist: Some(detail.artist.clone()),
                label: detail.label.clone(),
                is_local: false,
                external_provider: Some(Self::PROVIDER_NAME.to_string()),
                external_id: Some(track_id),
                ..Default::default()
            });
        }

        Some(album)
    }

    async fn get_artist(&self, external_provider: &str, external_id: &str) -> Option<Artist> {
        if !is_ours(external_provider) {
            return None;
        }
        let inner = &self.inner;
        let routing = inner.lookup(external_id)?.snapshot();
        if is_discovery_artist_routing(&routing) {
            let artist_ref = routing
                .stream_ref
                .as_deref()
                .map(str::trim)
                .filter(|reference| is_extra_artist_ref(reference));
            let data = match artist_ref {
                Some(artist_ref) => inner.discovery_artist(artist_ref).await,
                None => None,
            };
            let name = data
                .as_ref()
                .map(|artist| artist.name.clone())
                .or_else(|| routing.artist.clone())
                .unwrap_or_default();
            let image_url = data
                .as_ref()
                .and_then(|artist| artist.image_url.clone())
                .or_else(|| routing.artwork_url.clone());
            remember_routing_artwork(&inner.id_registry, external_id, image_url.as_deref());
            return Some(Artist {
                id: external_id.to_string(),
                name,
                image_url,
                album_count: data.as_ref().map(|artist| artist.albums.len() as i32),
                is_local: false,
                external_provider: Some(Self::PROVIDER_NAME.to_string()),
                external_id: Some(external_id.to_string()),
            });
        }

        // The name and picture of the catalog artist this page lists, as the album listing
        // settles it: the id already held, else the one of this exact name more people
        // follow. The first search hit can be a bigger act whose name contains this one.
        let hit = inner.find_catalog_artist(&routing).await;
        let meta = match hit {
            None => {
                inner
                    .deezer
                    .enrich_artist(routing.artist.as_deref().unwrap_or(""))
                    .await
            }
            Some(_) => None,
        };
        Some(Artist {
            id: external_id.to_string(),
            name: hit
                .as_ref()
                .map(|h| h.name.clone())
                .or_else(|| meta.as_ref().and_then(|m| m.name.clone()))
                .or_else(|| routing.artist.clone())
                .unwrap_or_default(),
            image_url: hit
                .as_ref()
                .and_then(|h| h.picture_url.clone())
                .or_else(|| meta.as_ref().and_then(|m| m.image_url.clone())),
            is_local: false,
            external_provider: Some(Self::PROVIDER_NAME.to_string()),
            external_id: Some(external_id.to_string()),
            ..Default::default()
        })
    }

    async fn get_related_artists(
        &self,
        external_provider: &str,
        external_id: &str,
        limit: i32,
    ) -> Vec<Artist> {
        if !is_ours(external_provider) || limit <= 0 {
            return Vec::new();
        }
        let inner = &self.inner;
        let Some(routing) = inner.lookup(external_id).map(|r| r.snapshot()) else {
            return Vec::new();
        };
        if routing.kind != RoutingKind::Artist || is_discovery_artist_routing(&routing) {
            return Vec::new();
        }
        let Some(hit) = inner.find_catalog_artist(&routing).await else {
            return Vec::new();
        };
        let mut related = Vec::new();
        for other in inner.deezer.related_artists(&hit.deezer_id, limit).await {
            // The same id the artist's search row has, so the row opens that artist's page.
            let id = inner.id_registry.register(SoulseekRouting {
                kind: RoutingKind::Artist,
                artist: Some(other.name.clone()),
                ..Default::default()
            });
            if let Some(shared) = inner.lookup(&id) {
                let unsettled = {
                    let mut r = shared.lock();
                    let unsettled = r.external_artist_id.is_none();
                    if unsettled {
                        r.external_artist_id = Some(other.deezer_id.clone());
                    }
                    unsettled
                };
                if unsettled {
                    inner.id_registry.register(shared);
                }
            }
            related.push(Artist {
                id: id.clone(),
                name: other.name,
                image_url: other.picture_url,
                album_count: Some(other.album_count),
                is_local: false,
                external_provider: Some(Self::PROVIDER_NAME.to_string()),
                external_id: Some(id),
            });
        }
        related
    }

    /// An outside artist's releases, for their page and for filling out a library artist's
    /// page. Each album is registered the way album search registers one, so it opens, plays
    /// and stars like any other outside album. The artist name and id are left for the caller:
    /// a library artist's page links its albums back to the library artist.
    async fn get_artist_albums(&self, external_provider: &str, external_id: &str) -> Vec<Album> {
        self.get_artist_albums_for_library(external_provider, external_id, None)
            .await
    }

    /// The same, for a library artist's page: the library's album titles say which of two
    /// artists of one name the page is about.
    async fn get_artist_albums_for_library(
        &self,
        external_provider: &str,
        external_id: &str,
        library_album_titles: Option<&[String]>,
    ) -> Vec<Album> {
        self.inner
            .artist_albums(external_provider, external_id, library_album_titles, true, false)
            .await
            .albums
    }

    async fn get_artist_albums_for_library_strict(
        &self,
        external_provider: &str,
        external_id: &str,
        library_album_titles: &[String],
    ) -> Vec<Album> {
        self.inner
            .artist_albums(
                external_provider,
                external_id,
                Some(library_album_titles),
                true,
                true,
            )
            .await
            .albums
    }

    async fn get_artist_albums_by_catalog_id(
        &self,
        artist_name: &str,
        catalog_artist_id: &str,
    ) -> Vec<Album> {
        self.inner
            .artist_albums_for_catalog_id(artist_name, catalog_artist_id)
            .await
            .albums
    }

    /// The same list with only the track counts already known, for the counts an artist's own
    /// record shows. The page asks for its album list at the same moment, and that request
    /// asks the catalog for the missing counts; asking again here doubled the traffic.
    async fn get_artist_albums_known_counts(&self, external_provider: &str, external_id: &str) -> Vec<Album> {
        self.inner
            .artist_albums(external_provider, external_id, None, false, false)
            .await
            .albums
    }

    async fn get_artist_page(&self, of: ArtistPageOf<'_>) -> ArtistPage {
        match of {
            ArtistPageOf::Named {
                provider,
                id,
                library_titles,
                strict,
            } => {
                self.inner
                    .artist_albums(provider, id, library_titles, true, strict)
                    .await
            }
            ArtistPageOf::Catalog { name, catalog_id } => {
                self.inner.artist_albums_for_catalog_id(name, catalog_id).await
            }
        }
    }

    fn link_catalog_artists(&self, deezer_artist_id: &str, apple_artist_id: u64) {
        self.inner.deezer.link_artists(deezer_artist_id, apple_artist_id);
    }

    async fn search_playlists(&self, _query: &str, _limit: i32) -> Vec<ExternalPlaylist> {
        Vec::new()
    }

    async fn get_playlist(&self, _external_provider: &str, _external_id: &str) -> Option<ExternalPlaylist> {
        None
    }

    async fn get_playlist_tracks(&self, _external_provider: &str, _external_id: &str) -> Vec<Song> {
        Vec::new()
    }
}

#[cfg(test)]
#[path = "soulseek_metadata_service_race_tests.rs"]
mod race_tests;
#[cfg(test)]
#[path = "soulseek_metadata_service_tests.rs"]
mod tests;
