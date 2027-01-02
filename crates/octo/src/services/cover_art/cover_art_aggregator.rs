//! The cover art chain, with its cache.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use octo_core::common::dotnet;
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use tracing::{debug, info};

use super::i_cover_art_source::ICoverArtSource;
use crate::services::framework::MemoryCache;
use crate::services::framework::memory_cache::CacheStats;

// Bounded in BYTES, and on its own instance rather than shared with the metadata
// caches: these entries are 1000x1000 JPEGs at 150-400KB each, so an entry count
// that suits small metadata records would be a meaningless bound here.
const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

/// What a cached miss costs beyond its key: its map slot and its entry, rounded up from the
/// most measured as the map fills and doubles.
const MISS_OVERHEAD: u64 = 256;

const HIT_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// A miss can be caused by a source being throttled, so it must not be
/// remembered for long enough to blank a cover for the life of the process.
const MISS_TTL: Duration = Duration::from_secs(5 * 60);

/// Cover art chain: queries each registered [`ICoverArtSource`] in
/// order and returns the first hit. Caches the result per (kind, artist,
/// album|title) so a queue scroll doesn't trigger N external API calls per
/// visible song.
///
/// Order matters: put broad-catalog sources (Deezer) first so we don't pay
/// the iTunes round-trip for international tracks where iTunes whiffs anyway.
/// Last.fm last because its track image often points to the same iTunes
/// asset we'd have gotten one source earlier.
pub struct CoverArtAggregator {
    sources: Vec<Arc<dyn ICoverArtSource>>,
    /// `None` is a cached miss.
    cache: MemoryCache<Option<Bytes>>,
}

impl CoverArtAggregator {
    pub fn new(sources: Vec<Arc<dyn ICoverArtSource>>) -> Self {
        let names: Vec<&str> = sources.iter().map(|s| s.name()).collect();
        info!(
            "CoverArtAggregator: {} sources in order: {}",
            sources.len(),
            names.join(", ")
        );
        Self {
            sources,
            cache: MemoryCache::new(MAX_CACHE_BYTES),
        }
    }

    pub async fn get_cover(&self, routing: &SoulseekRouting, background: bool) -> Option<Bytes> {
        let cache_key = make_cache_key(routing);
        if let Some(cached) = self.cache.get(&cache_key) {
            return cached;
        }

        for source in &self.sources {
            if let Some(bytes) = source
                .try_fetch(routing, background)
                .await
                .filter(|b| !b.is_empty())
            {
                debug!(
                    "cover {} hit for {cache_key} ({} bytes)",
                    source.name(),
                    bytes.len()
                );
                self.cache
                    .set(cache_key, Some(bytes.clone()), bytes.len() as u64, HIT_TTL);
                return Some(bytes);
            }
        }

        debug!("cover all-miss for {cache_key}");
        let weight = cache_key.len() as u64 + MISS_OVERHEAD;
        self.cache.set(cache_key, None, weight, MISS_TTL);
        None
    }

    /// What the cache holds now, for the admin status.
    pub fn stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Drop every cached cover. Exposed so a run of throttled lookups can be
    /// cleared without restarting the container.
    pub fn clear_cache(&self) {
        self.cache.clear();
        info!("cover art cache cleared");
    }
}

fn make_cache_key(r: &SoulseekRouting) -> String {
    let artist = dotnet::to_lower_invariant(r.artist.as_deref().unwrap_or("").trim());
    let album_or_title = if r.kind == RoutingKind::Album {
        r.album.as_deref().or(r.title.as_deref())
    } else {
        r.title.as_deref().or(r.album.as_deref())
    };
    let album_or_title = dotnet::to_lower_invariant(album_or_title.unwrap_or("").trim());
    let kind = match r.kind {
        RoutingKind::Song => "Song",
        RoutingKind::Album => "Album",
        RoutingKind::Artist => "Artist",
    };
    match r
        .artwork_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        Some(url) => format!("{kind}|{artist}|{album_or_title}|src:{url}"),
        None => format!("{kind}|{artist}|{album_or_title}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;

    struct Fake {
        name: &'static str,
        answer: Option<&'static [u8]>,
        asked: AtomicUsize,
    }

    #[async_trait]
    impl ICoverArtSource for Fake {
        fn name(&self) -> &str {
            self.name
        }

        async fn try_fetch(&self, _routing: &SoulseekRouting, _background: bool) -> Option<Bytes> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.answer.map(Bytes::from_static)
        }
    }

    static ONE_MIB: [u8; 1024 * 1024] = [7; 1024 * 1024];

    fn fake(name: &'static str, answer: Option<&'static [u8]>) -> Arc<Fake> {
        Arc::new(Fake {
            name,
            answer,
            asked: AtomicUsize::new(0),
        })
    }

    /// The chain stops at the first source with bytes (an empty answer is a miss), and both a hit
    /// and an all-miss are remembered.
    #[tokio::test]
    async fn the_first_hit_wins_and_is_remembered() {
        let empty = fake("deezer", Some(b""));
        let hit = fake("itunes", Some(b"jpeg"));
        let never = fake("lastfm", Some(b"other"));
        let aggregator = CoverArtAggregator::new(vec![empty.clone(), hit.clone(), never.clone()]);
        let routing = SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some(" Air ".into()),
            album: Some("Moon Safari".into()),
            ..Default::default()
        };

        assert_eq!(
            aggregator.get_cover(&routing, false).await.as_deref(),
            Some(&b"jpeg"[..])
        );
        assert_eq!(
            aggregator.get_cover(&routing, false).await.as_deref(),
            Some(&b"jpeg"[..])
        );
        assert_eq!(hit.asked.load(Ordering::SeqCst), 1);
        assert_eq!(never.asked.load(Ordering::SeqCst), 0);
        assert_eq!(make_cache_key(&routing), "Album|air|moon safari");
        let with_source = SoulseekRouting {
            artwork_url: Some("https://f4.bcbits.com/img/a_10.jpg".into()),
            ..routing.clone()
        };
        assert_eq!(
            make_cache_key(&with_source),
            "Album|air|moon safari|src:https://f4.bcbits.com/img/a_10.jpg"
        );
        assert_ne!(make_cache_key(&with_source), make_cache_key(&routing));

        let miss = fake("deezer", None);
        let aggregator = CoverArtAggregator::new(vec![miss.clone()]);
        assert!(aggregator.get_cover(&routing, false).await.is_none());
        assert!(aggregator.get_cover(&routing, false).await.is_none());
        assert_eq!(miss.asked.load(Ordering::SeqCst), 1);
        aggregator.clear_cache();
        aggregator.get_cover(&routing, false).await;
        assert_eq!(miss.asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_cache_keeps_at_most_128_mib_of_covers() {
        let aggregator = CoverArtAggregator::new(vec![fake("big", Some(&ONE_MIB[..]))]);
        for n in 0..140 {
            let routing = SoulseekRouting {
                kind: RoutingKind::Song,
                artist: Some("Air".into()),
                title: Some(format!("song {n}")),
                ..Default::default()
            };
            assert!(aggregator.get_cover(&routing, false).await.is_some());
        }
        let stats = aggregator.stats();
        assert_eq!(stats.limit, 134_217_728);
        assert!(stats.size <= 134_217_728, "{stats:?}");
    }

    #[tokio::test]
    async fn a_cached_miss_weighs_its_key_and_its_slot() {
        let aggregator = CoverArtAggregator::new(vec![fake("deezer", None)]);
        let routing = SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some("Air".into()),
            album: Some("Moon Safari".into()),
            ..Default::default()
        };
        assert!(aggregator.get_cover(&routing, false).await.is_none());
        let key = "Album|air|moon safari";
        assert_eq!(
            aggregator.stats(),
            CacheStats {
                entries: 1,
                size: key.len() as u64 + 256,
                limit: 134_217_728
            }
        );
    }
}
