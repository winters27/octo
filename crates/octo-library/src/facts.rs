//! The facts a song, album or artist row holds, as Navidrome derives them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::path::LibPath;

/// One artist credited on a song or album: Navidrome's participant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistCredit {
    /// Navidrome's role name: `artist`, `albumartist`, `composer` and so on.
    pub role: String,
    /// The role's detail, such as the instrument of a `performer`.
    pub sub_role: String,
    pub artist_id: String,
    pub name: String,
    pub sort_name: String,
    pub order_name: String,
    pub mbz_artist_id: String,
}

/// A song's derived facts, in the order of the store's fact columns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SongFacts {
    pub title: String,
    pub album: String,
    pub artist: String,
    pub artist_id: String,
    pub album_artist: String,
    pub album_artist_id: String,
    pub has_cover_art: bool,
    pub track_number: i64,
    pub disc_number: i64,
    pub disc_subtitle: String,
    pub year: i64,
    pub date: String,
    pub original_year: i64,
    pub original_date: String,
    pub release_year: i64,
    pub release_date: String,
    pub suffix: String,
    /// Seconds, as Navidrome's 32-bit float.
    pub duration: f32,
    pub bit_rate: i64,
    pub sample_rate: i64,
    pub bit_depth: Option<i64>,
    pub channels: i64,
    pub codec: String,
    pub genre: String,
    pub sort_title: String,
    pub sort_album_name: String,
    pub sort_artist_name: String,
    pub sort_album_artist_name: String,
    pub order_title: String,
    pub order_album_name: String,
    pub order_artist_name: String,
    pub order_album_artist_name: String,
    pub compilation: bool,
    pub comment: String,
    /// Navidrome's lyrics list as JSON text.
    pub lyrics: String,
    pub bpm: Option<i64>,
    pub explicit_status: String,
    pub catalog_num: String,
    pub mbz_recording_id: String,
    pub mbz_release_track_id: String,
    pub mbz_album_id: String,
    pub mbz_release_group_id: String,
    pub mbz_artist_id: String,
    pub mbz_album_artist_id: String,
    pub mbz_album_type: String,
    pub mbz_album_comment: String,
    pub rg_album_gain: Option<f64>,
    pub rg_album_peak: Option<f64>,
    pub rg_track_gain: Option<f64>,
    pub rg_track_peak: Option<f64>,
    /// Every mapped tag, by Navidrome's tag name.
    pub tags: BTreeMap<String, Vec<String>>,
    pub track_pid: String,
    /// The album id the library's album rule gives; the row links to that album.
    pub album_id: String,
    /// Genre names in Navidrome's order; the row links to them.
    pub genres: Vec<String>,
    /// Participants in Navidrome's order; the row links to them.
    pub credits: Vec<ArtistCredit>,
}

/// An album's derived facts, in the order of the store's fact columns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AlbumFacts {
    pub name: String,
    /// The song whose embedded picture is the album's, when it has one.
    pub embed_art_path: Option<LibPath>,
    pub album_artist_id: String,
    pub album_artist: String,
    pub max_year: i64,
    pub min_year: i64,
    pub date: String,
    pub max_original_year: i64,
    pub min_original_year: i64,
    pub original_date: String,
    pub release_date: String,
    pub compilation: bool,
    pub comment: String,
    pub song_count: i64,
    pub duration: f32,
    pub size: i64,
    /// Disc subtitles by disc number.
    pub discs: BTreeMap<i64, String>,
    pub sort_album_name: String,
    pub sort_album_artist_name: String,
    pub order_album_name: String,
    pub order_album_artist_name: String,
    pub catalog_num: String,
    pub mbz_album_id: String,
    pub mbz_album_artist_id: String,
    pub mbz_album_type: String,
    pub mbz_album_comment: String,
    pub mbz_release_group_id: String,
    pub folder_ids: Vec<String>,
    pub explicit_status: String,
    pub rg_album_gain: Option<f64>,
    pub rg_album_peak: Option<f64>,
    pub genre: String,
    pub tags: BTreeMap<String, Vec<String>>,
    pub credits: Vec<ArtistCredit>,
    /// Genre names in Navidrome's order; the row links to them.
    pub genres: Vec<String>,
}

/// An artist's derived facts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistFacts {
    pub name: String,
    pub sort_artist_name: String,
    pub order_artist_name: String,
    pub mbz_artist_id: String,
}
