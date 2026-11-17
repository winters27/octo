//! Where a catalog's length for an outside track came from, so a weaker source never replaces a
//! stronger one.

use serde::{Deserialize, Serialize};

/// The catalog that named a track's own length in its own row of that track: Deezer (its track
/// rows, and the Apple stand-in for Deezer's search), MusicBrainz, Lidarr, an import's source
/// row, ListenBrainz, or Last.fm. Written by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CatalogSource {
    Deezer,
    MusicBrainz,
    Lidarr,
    Import,
    ListenBrainz,
    LastFm,
}

impl CatalogSource {
    /// How far a source's length is trusted: Last.fm, whose lengths are found by name, lowest;
    /// every catalog that names the very track alike above it.
    pub fn rank(self) -> u8 {
        match self {
            Self::LastFm => 0,
            Self::Deezer | Self::MusicBrainz | Self::Lidarr | Self::Import | Self::ListenBrainz => 1,
        }
    }

    /// Whether a length from this source replaces one already known from `known`: only a source
    /// of a higher rank does, so of two equal ones the first stays. A known length whose source
    /// is not named counts as the lowest.
    pub fn replaces(self, known: Option<CatalogSource>) -> bool {
        self.rank() > known.map_or(CatalogSource::LastFm.rank(), CatalogSource::rank)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_written_by_name_and_last_fm_ranks_lowest() {
        for (source, word) in [
            (CatalogSource::Deezer, "Deezer"),
            (CatalogSource::MusicBrainz, "MusicBrainz"),
            (CatalogSource::Lidarr, "Lidarr"),
            (CatalogSource::Import, "Import"),
            (CatalogSource::ListenBrainz, "ListenBrainz"),
            (CatalogSource::LastFm, "LastFm"),
        ] {
            assert_eq!(serde_json::to_string(&source).unwrap(), format!("\"{word}\""));
            assert_eq!(
                serde_json::from_str::<CatalogSource>(&format!("\"{word}\"")).unwrap(),
                source
            );
        }
        assert!(CatalogSource::Deezer.replaces(Some(CatalogSource::LastFm)));
        assert!(!CatalogSource::LastFm.replaces(Some(CatalogSource::Deezer)));
        assert!(
            !CatalogSource::Lidarr.replaces(Some(CatalogSource::Deezer)),
            "of two equal ranks the first stays"
        );
        assert!(
            CatalogSource::Deezer.replaces(None),
            "a length with no source named counts as the lowest"
        );
        assert!(!CatalogSource::LastFm.replaces(None));
    }
}
