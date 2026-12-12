use serde::{Deserialize, Serialize};

use super::song::Song;

/// Represents an album
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Album {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub artist_id: Option<String>,
    pub year: Option<i32>,
    pub song_count: Option<i32>,
    pub cover_art_url: Option<String>,
    pub genre: Option<String>,

    /// OpenSubsonic's release types, such as "album", "ep" or "single": lowercase, as
    /// Navidrome relays them for library albums. What lets a client group an artist's page
    /// the way the catalog does, without guessing from a track count.
    pub release_types: Vec<String>,
    pub is_local: bool,

    /// For an outside album: how many of its songs the library already holds, whatever album it
    /// filed them under, sent as `ownedCount` beside `songCount`. None when its songs were not
    /// looked at, which a client reads as it always has.
    pub owned_count: Option<i32>,

    /// Whether the album's words are explicit (1), the clean edit (3) or neither (0), as the
    /// catalog says; None when it does not. See [`super::explicit_status`].
    pub explicit_content_lyrics: Option<i32>,
    pub external_provider: Option<String>,
    pub external_id: Option<String>,
    pub songs: Vec<Song>,
}

impl Album {
    /// Whether the album is a compilation: the catalog says so by a release type, or its album
    /// artist is Various Artists as the download tagger reads it
    /// ([`crate::tagging::candidate_sources::is_various_artists`]), so an album row and its
    /// downloaded copy always agree.
    pub fn is_compilation(&self) -> bool {
        self.release_types
            .iter()
            .any(|kind| kind.trim().eq_ignore_ascii_case("compilation"))
            || crate::tagging::candidate_sources::is_various_artists(Some(&self.artist))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(artist: &str, types: &[&str]) -> Album {
        Album {
            artist: artist.to_string(),
            release_types: types.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn album_is_compilation_by_type_or_various_artists() {
        assert!(album("Someone", &["album", "compilation"]).is_compilation());
        assert!(album("Someone", &["Compilation"]).is_compilation());
        assert!(album("Various Artists", &["album"]).is_compilation());
        assert!(album("various artists ", &[]).is_compilation());
        assert!(album("VA", &["album"]).is_compilation());
        assert!(album("Various", &["album"]).is_compilation());
        assert!(album("Various Artists", &["single"]).is_compilation());
        assert!(!album("Massive Attack", &["album"]).is_compilation());
        assert!(!album("Massive Attack", &[]).is_compilation());
        assert!(!album("Vash", &["album"]).is_compilation());
    }
}
