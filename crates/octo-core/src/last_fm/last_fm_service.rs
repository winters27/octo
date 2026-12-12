//! The Last.fm service's records ([`SimilarTrack`], [`SimilarArtist`] and [`TrackInfo`]).
//! The client is `octo::services::last_fm::last_fm_service`.

use crate::soulseek::catalog_length::CatalogSource;

/// One song Last.fm suggested or found.
///
/// `duration`: the length the source handed in, which the song's id is made from.
/// `listeners`: how many people Last.fm counts for the row, where the call says.
/// `you_tube_id`: the video a source already knows plays this song. `provider`: the
/// `services::radio::radio_provider` key of the source that suggested it. `catalog_seconds`:
/// the catalog's length for this very track, as the source `catalog_from` named it in its own row
/// of it. `you_tube_seconds`: the length of the `you_tube_id` video, as the source that named it
/// listed it.
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarTrack {
    pub artist: String,
    /// The names `artist` joins, when the source listed them apart; empty when it did not.
    pub artists: Vec<String>,
    pub title: String,
    pub r#match: f64,
    pub duration: Option<i32>,
    pub listeners: Option<i64>,
    pub you_tube_id: Option<String>,
    pub provider: Option<String>,
    pub catalog_seconds: Option<i32>,
    pub catalog_from: Option<CatalogSource>,
    pub you_tube_seconds: Option<i32>,
}

impl SimilarTrack {
    /// A track from its artist, title and match, with no duration and no listener count.
    pub fn new(artist: impl Into<String>, title: impl Into<String>, r#match: f64) -> Self {
        Self {
            artist: artist.into(),
            artists: Vec::new(),
            title: title.into(),
            r#match,
            duration: None,
            listeners: None,
            you_tube_id: None,
            provider: None,
            catalog_seconds: None,
            catalog_from: None,
            you_tube_seconds: None,
        }
    }

    /// The same track with its duration set.
    pub fn with_duration(mut self, duration: Option<i32>) -> Self {
        self.duration = duration;
        self
    }

    /// The same track with the names its artist joins, listed apart.
    pub fn with_artists(mut self, artists: Vec<String>) -> Self {
        self.artists = artists;
        self
    }

    /// The same track with its listener count set.
    pub fn with_listeners(mut self, listeners: Option<i64>) -> Self {
        self.listeners = listeners;
        self
    }

    /// The same track with its YouTube id set.
    pub fn with_you_tube_id(mut self, you_tube_id: Option<String>) -> Self {
        self.you_tube_id = you_tube_id;
        self
    }

    /// The same track with its provider set.
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider;
        self
    }

    /// The same track with the catalog's length for it, as `from` named it in its own row of the
    /// track. A length of nothing sets nothing.
    pub fn with_catalog(mut self, seconds: Option<i32>, from: CatalogSource) -> Self {
        if let Some(seconds) = seconds.filter(|seconds| *seconds > 0) {
            self.catalog_seconds = Some(seconds);
            self.catalog_from = Some(from);
        }
        self
    }

    /// The same track with the length of the video its `you_tube_id` names.
    pub fn with_you_tube_seconds(mut self, seconds: Option<i32>) -> Self {
        self.you_tube_seconds = seconds.filter(|seconds| *seconds > 0);
        self
    }
}

/// An artist `artist.getsimilar` named, with how alike Last.fm thinks they are.
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarArtist {
    pub name: String,
    pub r#match: f64,
}

/// `track.getInfo`, as far as the radio reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration: Option<i32>,
    pub tags: Vec<String>,
}
