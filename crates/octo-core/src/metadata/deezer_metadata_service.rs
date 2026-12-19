//! The data half of the Deezer metadata service: the records it answers with and the record-type
//! words. The service itself (HTTP, caches, matching) is
//! `octo::services::metadata::deezer_metadata_service`.

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::common::{SongIdentity, dotnet};
use crate::metadata::apple_as_deezer;

/// The catalog record a listing named. Its ISRC is a hint for credits, not proof of the audio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct DeezerRecording {
    pub id: Option<i64>,
    pub isrc: Option<String>,
}

impl DeezerRecording {
    pub fn new(id: Option<i64>, isrc: Option<&str>) -> Option<Self> {
        if id.is_some_and(apple_as_deezer::is_apple_number) {
            return None;
        }
        let id = id.filter(|n| *n > 0);
        let isrc = isrc.and_then(SongIdentity::normalize_isrc);
        (id.is_some() || isrc.is_some()).then_some(Self { id, isrc })
    }
}

/// What a track search tells about one song.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackMeta {
    pub recording: Option<DeezerRecording>,
    /// This hit's own rating. The song can be explicit even when this hit is its clean edit.
    pub recording_explicit_content: Option<i32>,
    /// The catalog id of the album the track was found on, when it said.
    pub album_id: Option<i64>,
    pub album_title: Option<String>,
    pub album_cover_url: Option<String>,
    pub year: Option<i32>,
    pub duration: Option<i32>,
    pub artist_name: Option<String>,
    pub artist_image_url: Option<String>,
    /// Whether the song's words are explicit (1), the clean edit (3) or neither (0), None when
    /// the catalog does not say. See `models::domain::explicit_status`.
    pub explicit_content: Option<i32>,
    /// The found track's own title, as the catalog spells it, so a lookup by name can tell
    /// whether the hit is another version of the song.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArtistMeta {
    pub name: Option<String>,
    pub image_url: Option<String>,
}

/// Everything Deezer knows about a track, for writing rich file tags. Contributors is every
/// Main and Featured artist, in order; the search hit only names the main one, so it comes
/// from the track's own record. AlbumArtistName and RecordType come from the album, and are
/// what tell a compilation apart: Deezer usually reports one as record_type "album", so the
/// album artist "Various Artists" is the signal that holds.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FullTrackMeta {
    pub album_title: Option<String>,
    pub album_cover_url: Option<String>,
    pub year: Option<i32>,
    pub duration: Option<i32>,
    pub artist_name: Option<String>,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub isrc: Option<String>,
    pub total_tracks: Option<i32>,
    pub genre: Option<String>,
    pub label: Option<String>,
    pub release_date: Option<String>,
    pub contributors: Option<Vec<String>>,
    pub album_artist_name: Option<String>,
    pub record_type: Option<String>,

    /// The track's own title and ids in the catalog, the album's barcode, and what
    /// the catalog says about the words and the loudness, for the chooser and its report.
    pub title: Option<String>,
    pub track_id: Option<String>,
    pub album_id: Option<String>,
    pub barcode: Option<String>,
    pub explicit_lyrics: Option<bool>,
    /// The catalog's word for this version's lyrics: 0 not explicit, 1 explicit, 3 the clean
    /// edit; any other value says it does not know.
    pub explicit_content: Option<i32>,
    pub catalog_gain: Option<f64>,
    /// The track's tempo in beats per minute, from its own record; None when the catalog has
    /// none (it sends 0). Right less often than measuring the sound, so it only ever helps
    /// choose between half and double time.
    pub bpm: Option<f64>,
}

/// The catalog's ranked answers for one song, or the fact that it did not answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatalogCandidates {
    pub hits: Vec<FullTrackMeta>,
    pub did_not_answer: bool,
}

/// One album from a catalog search. Year is not on the search payload;
/// the detail call fills it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AlbumHit {
    pub deezer_id: String,
    pub title: String,
    pub artist: String,
    pub cover_url: Option<String>,
    pub year: Option<i32>,
    pub track_count: i32,
    pub record_type: Option<String>,
    /// The release date (yyyy-MM-dd), filled by an artist's album list, which New Releases sorts
    /// and filters by.
    pub release_date: Option<String>,
    /// The listing's explicit flag. False is not "clean": a listing does not tell a clean edit
    /// from an album that never had explicit words.
    pub explicit_lyrics: Option<bool>,
}

/// One track of an album, with the real length and position. Rank is the catalog's popularity
/// score, which picks an album's best songs for New Releases.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AlbumTrack {
    pub deezer_id: Option<i64>,
    pub title: String,
    pub artist: String,
    pub duration: Option<i32>,
    pub track_position: Option<i32>,
    pub disc_number: Option<i32>,
    pub isrc: Option<String>,
    pub rank: Option<i32>,
    /// 1 explicit, 3 the clean edit, 0 neither, None not said.
    pub explicit_content: Option<i32>,
}

/// An album plus its full tracklist. RecordType is the catalog's own word for it:
/// album, ep, single or compile.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AlbumDetail {
    pub deezer_id: String,
    pub title: String,
    pub artist: String,
    pub cover_url: Option<String>,
    pub year: Option<i32>,
    pub genre: Option<String>,
    pub label: Option<String>,
    pub tracks: Vec<AlbumTrack>,
    pub record_type: Option<String>,
    /// The album's own word: 1 explicit (or partly), 3 the clean edit, 0 neither.
    pub explicit_content: Option<i32>,
}

/// One catalog track as the explicit lookup weighs it: who, what, how long, its code, and what
/// the catalog says of its words (see `models::domain::explicit_status`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogTrackFacts {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<i32>,
    pub isrc: Option<String>,
    pub explicit_content: Option<i32>,
}

/// A catalog answer: the tracks, or that the catalog did not answer this time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CatalogTrackAnswer {
    pub tracks: Vec<CatalogTrackFacts>,
    pub did_not_answer: bool,
}

impl CatalogTrackAnswer {
    pub fn found(tracks: Vec<CatalogTrackFacts>) -> Self {
        Self {
            tracks,
            did_not_answer: false,
        }
    }

    /// The catalog did not answer this time.
    pub fn busy() -> Self {
        Self {
            tracks: Vec::new(),
            did_not_answer: true,
        }
    }
}

/// What the catalog said when asked for an album's detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumAnswer {
    /// The album and its tracklist.
    Found,
    /// Deezer answered, and it has no such album.
    NoSuchAlbum,
    /// Deezer knows the album, but its tracklist came back empty.
    NoTracks,
    /// Deezer did not answer this time: throttled, unreachable or unreadable.
    Unavailable,
}

/// An album's detail, when there is one, and what the catalog said.
#[derive(Debug, Clone, PartialEq)]
pub struct AlbumLookup {
    pub detail: Option<AlbumDetail>,
    pub answer: AlbumAnswer,
}

/// No answer: what a shared lookup that failed outright stands for.
impl Default for AlbumLookup {
    fn default() -> Self {
        Self {
            detail: None,
            answer: AlbumAnswer::Unavailable,
        }
    }
}

/// One artist from a catalog search. Fans is how many follow them, which is what
/// tells two artists of one name apart when nothing better is known.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArtistHit {
    pub deezer_id: String,
    pub name: String,
    pub picture_url: Option<String>,
    pub album_count: i32,
    pub fans: i32,
}

/// A catalog record type as release types, in the lowercase words Navidrome relays from the
/// tags (MusicBrainz's): "album", "ep", "single". An outside album sits beside library
/// albums on one artist's page, and the two used to disagree on case. The catalog says
/// "compile" for a compilation, which MusicBrainz files as an album that is a compilation.
/// None for a type with no such word.
pub fn release_types(record_type: Option<&str>) -> &'static [&'static str] {
    match normalized_record_type(record_type).as_deref() {
        Some("album") => &["album"],
        Some("ep") => &["ep"],
        Some("single") => &["single"],
        Some("compile") => &["album", "compilation"],
        _ => &[],
    }
}

/// [`release_types`], with "live" added for a record whose title says it is a concert: the catalog
/// files one as an album.
pub fn titled_release_types(record_type: Option<&str>, title: &str) -> Vec<&'static str> {
    let mut types = release_types(record_type).to_vec();
    if !types.is_empty() && types != ["single"] && LIVE_TITLE.is_match(title) {
        types.push("live");
    }
    types
}

static LIVE_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[(\[][^()\[\]]*\blive\b[^()\[\]]*[)\]]|\blive\s+at\b").expect("a valid pattern")
});

/// The catalog's record type in one spelling: lowercase, "compile" for either
/// word for a compilation.
pub fn normalized_record_type(record_type: Option<&str>) -> Option<String> {
    let kind = dotnet::to_lower_invariant(record_type?.trim());
    Some(if kind == "compilation" {
        "compile".to_string()
    } else {
        kind
    })
}

/// Where a record type sits on an artist's page: albums, EPs, singles, compilations,
/// then anything the catalog did not name.
pub fn release_rank(record_type: Option<&str>) -> i32 {
    match normalized_record_type(record_type).as_deref() {
        Some("album") => 0,
        Some("ep") => 1,
        Some("single") => 2,
        Some("compile") => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_concert_is_a_live_release_and_a_title_that_only_says_live_is_not() {
        let types = |kind: &str, title: &str| titled_release_types(Some(kind), title).join(",");
        assert_eq!(types("album", "At San Quentin (Live)"), "album,live");
        assert_eq!(
            types("album", "Faces From the Masquerade (Live at Brooklyn Steel)"),
            "album,live"
        );
        assert_eq!(types("album", "Live at the Paramount"), "album,live");
        assert_eq!(types("ep", "Sessions [Live in London]"), "ep,live");
        assert_eq!(types("album", "Live Through This"), "album");
        assert_eq!(types("album", "Live from the Underground"), "album");
        assert_eq!(types("album", "Alive at Last"), "album");
        assert_eq!(types("single", "Creep (Live)"), "single");
        assert_eq!(types("mixtape", "Odd One (Live)"), "");
    }

    #[test]
    fn release_types_are_navidromes_lowercase_words() {
        let cases: &[(Option<&str>, &str)] = &[
            (Some("album"), "album"),
            (Some("ep"), "ep"),
            (Some("single"), "single"),
            (Some("compile"), "album,compilation"),
            (Some("compilation"), "album,compilation"),
            (Some("ALBUM"), "album"),
            (Some("mixtape"), ""),
            (None, ""),
        ];
        for &(record_type, expected) in cases {
            assert_eq!(release_types(record_type).join(","), expected, "{record_type:?}");
        }
    }
}
