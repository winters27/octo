//! Reads of Octo's own library for Octo's own jobs: the library server's queries run in this
//! process, as the server itself (every library, no sign-in), never over HTTP.

use octo_store::Store;

use super::cover::{CoverArtBytes, extract_cover};
use super::query::{LibraryQuery, LibraryScope, QueryError, SearchQuery, SongItem};

/// The library server's queries over one open `library.db`.
pub struct InProcessLibrary {
    query: LibraryQuery,
}

impl InProcessLibrary {
    pub fn new(store: Store) -> Self {
        Self {
            query: LibraryQuery::new(store),
        }
    }

    /// The present songs a search finds, best first.
    pub async fn search_songs(&self, text: &str, count: usize) -> Result<Vec<SongItem>, QueryError> {
        let request = SearchQuery {
            query: text.to_string(),
            artist_count: 0,
            artist_offset: 0,
            album_count: 0,
            album_offset: 0,
            song_count: count,
            song_offset: 0,
        };
        Ok(self.query.search(request, LibraryScope::All).await?.songs)
    }

    /// One present song by id (an id kept from Navidrome resolves through its alias).
    pub async fn song(&self, id: &str) -> Result<Option<SongItem>, QueryError> {
        self.query.get_song(id.to_string(), LibraryScope::All).await
    }

    /// The picture of a song (`mf-` or a plain id), album (`al-`) or artist (`ar-`) id, at `size`
    /// pixels when given; None when no picture can be read.
    pub async fn cover(&self, id: &str, size: Option<i32>) -> Option<CoverArtBytes> {
        let target = self
            .query
            .resolve_cover_target(id.to_string(), LibraryScope::All)
            .await
            .ok()
            .flatten()?;
        extract_cover(target, size).await
    }
}
