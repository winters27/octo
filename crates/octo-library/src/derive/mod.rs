//! Navidrome's derivation, v0.65.0: go-taglib's Go layer (`adapters/gotaglib`), the cleaning and
//! mapping of `model/metadata`, `ToMediaFile` and `MediaFiles.ToAlbum`, so a song's facts equal
//! the row Navidrome writes for the same read.

mod album;
mod clean;
mod go_layer;
mod mappings;
mod media_file;
mod participants;
mod text;

#[cfg(test)]
mod golden_tests;
#[cfg(test)]
mod t3_golden_tests;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use serde_json::{Map, Value, json};

use crate::facts::{AlbumFacts, SongFacts};
use crate::ids::new_hash;
use crate::read::{AlbumSong, DeriveInput, Deriver, RawRead, ReadError};
use crate::rules::{LibraryRules, NavidromeSettings};

pub use mappings::Mappings;

/// The derivation's version; a change to what it derives bumps it, and every row is derived again.
pub const DERIVE_VERSION: u32 = 1;

/// The derivation version with every setting and rule the derivation reads.
pub fn derive_key(settings: &NavidromeSettings, rules: &LibraryRules) -> String {
    let read = json!({
        "artist_joiner": settings.artist_joiner,
        "artist_split_exceptions": settings.artist_split_exceptions,
        "genre_separators": settings.genre_separators,
        "ignored_articles": settings.ignored_articles,
        "tags": settings.tags,
        "rules": {
            "album": rules.album,
            "track": rules.track,
            "group_album_releases": rules.group_album_releases,
        },
    });
    format!(
        "{DERIVE_VERSION}:{}",
        new_hash(&[canonical_json(&read).as_bytes()])
    )
}

/// JSON text with every object's keys in byte order.
pub(crate) fn canonical_json(value: &Value) -> String {
    serde_json::to_string(&sorted_keys(value)).expect("a JSON value serializes")
}

fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), sorted_keys(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        other => other.clone(),
    }
}

/// Subset of [`NavidromeSettings`] that affects compiled [`Mappings`]. Comparing only these
/// fields lets parallel workers reuse the same `Arc<Mappings>` even when unrelated settings
/// such as `artist_joiner` change, without re-serializing JSON per track.
#[derive(Debug, Clone, PartialEq)]
struct MappingsSettings {
    artist_split_exceptions: Vec<String>,
    genre_separators: String,
    tags: Value,
}

impl MappingsSettings {
    fn from_settings(settings: &NavidromeSettings) -> Self {
        Self {
            artist_split_exceptions: settings.artist_split_exceptions.clone(),
            genre_separators: settings.genre_separators.clone(),
            tags: settings.tags.clone(),
        }
    }

    fn matches(&self, settings: &NavidromeSettings) -> bool {
        self.artist_split_exceptions == settings.artist_split_exceptions
            && self.genre_separators == settings.genre_separators
            && self.tags == settings.tags
    }
}

/// Navidrome's derivation. The mappings built from the settings are kept under a read-heavy lock
/// so parallel scan workers never serialize on a mutex or re-hash settings JSON per track.
#[derive(Debug, Default)]
pub struct NavidromeDeriver {
    cache: RwLock<Option<(MappingsSettings, Arc<Mappings>)>>,
}

impl NavidromeDeriver {
    pub fn new() -> NavidromeDeriver {
        NavidromeDeriver::default()
    }

    /// Every tag a read maps to, by Navidrome's tag name, as cleaned before a song's facts are
    /// taken from it: what the file holds, with no stand-in title, album or artist. A song's
    /// facts keep only the album-level tags in their `tags`.
    pub fn mapped_tags(&self, raw: &RawRead, settings: &NavidromeSettings) -> BTreeMap<String, Vec<String>> {
        let mappings = self.mappings(settings);
        clean::clean(&go_layer::GoLayer::from_raw(raw).tags, &mappings)
    }

    fn mappings(&self, settings: &NavidromeSettings) -> Arc<Mappings> {
        {
            let guard = self.cache.read().unwrap_or_else(PoisonError::into_inner);
            if let Some((cached, built)) = guard.as_ref()
                && cached.matches(settings)
            {
                return Arc::clone(built);
            }
        }
        let built = Arc::new(Mappings::build(settings));
        let mut guard = self.cache.write().unwrap_or_else(PoisonError::into_inner);
        *guard = Some((MappingsSettings::from_settings(settings), Arc::clone(&built)));
        built
    }
}

impl Deriver for NavidromeDeriver {
    fn derive(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        rules: &LibraryRules,
    ) -> Result<SongFacts, ReadError> {
        let mappings = self.mappings(settings);
        Ok(media_file::song_facts(input, settings, rules, &mappings))
    }

    fn derive_key(&self, settings: &NavidromeSettings, rules: &LibraryRules) -> String {
        derive_key(settings, rules)
    }

    fn album_of(&self, songs: &[AlbumSong<'_>], settings: &NavidromeSettings) -> AlbumFacts {
        let mappings = self.mappings(settings);
        album::album_of(songs, &mappings)
    }

    fn album_ids(
        &self,
        input: &DeriveInput<'_>,
        settings: &NavidromeSettings,
        candidates: &[LibraryRules],
    ) -> Result<Vec<String>, ReadError> {
        let mappings = self.mappings(settings);
        Ok(media_file::album_ids(input, settings, candidates, &mappings))
    }
}
