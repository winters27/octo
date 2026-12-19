//! The music metadata service's interface.
//!
//! The methods take no cancellation token: a caller that gives up drops the future, which stops
//! the work at its next await.

use std::time::Duration;

use async_trait::async_trait;
use octo_core::metadata::deezer_metadata_service::DeezerRecording;
use octo_core::models::domain::{Album, Artist, Song};
use octo_core::models::search::SearchResult;
use octo_core::models::subsonic::ExternalPlaylist;
use octo_core::soulseek::catalog_length::CatalogSource;
use tokio::task::JoinHandle;

use crate::services::metadata::Raced;

/// One hit of the catalog's own track search: its artist, title and the catalog's length of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogHit {
    pub recording: Option<DeezerRecording>,
    pub artist: String,
    pub title: String,
    pub seconds: Option<i32>,
}

/// Whose page [`IMusicMetadataService::get_artist_page`] is for.
#[derive(Debug, Clone, Copy)]
pub enum ArtistPageOf<'a> {
    /// An outside artist's id. On a library artist's page the library's album titles say which
    /// artist of the name is meant, and `strict` refuses one that shares none of them.
    Named {
        provider: &'a str,
        id: &'a str,
        library_titles: Option<&'a [String]>,
        strict: bool,
    },
    /// The catalog's own artist id.
    Catalog { name: &'a str, catalog_id: &'a str },
}

/// An artist's albums as they are known now.
#[derive(Debug, Clone, Default)]
pub struct ArtistPage {
    pub albums: Vec<Album>,
    /// More of them are still being looked up: asking again in a moment lists them.
    pub more_coming: bool,
}

/// Interface for external music metadata search service
/// (Deezer API, Spotify API, MusicBrainz, etc.)
#[async_trait]
pub trait IMusicMetadataService: Send + Sync {
    /// Searches for songs on external providers. `limit` was 20 by default.
    async fn search_songs(&self, query: &str, limit: i32) -> Vec<Song>;

    /// Searches for songs given an already-split artist and title. Preferred when
    /// the caller has structured fields (e.g. Last.fm results) so providers don't
    /// have to reverse-parse a concatenated query: which corrupts multi-word
    /// artists like "The Beatles" into artist="The", title="Beatles ...".
    /// `duration_seconds` is the placeholder's mint length, part of its id and nothing else.
    /// `catalog` is the catalog's own length of this very track with where it came from, for a
    /// caller whose row is a catalog row of the track; it is the length rows show until the
    /// video that plays names its own. (`limit` was 1 by default.)
    async fn search_songs_by_artist_title(
        &self,
        artist: &str,
        title: &str,
        limit: i32,
        duration_seconds: Option<i32>,
        catalog: Option<(i32, CatalogSource)>,
    ) -> Vec<Song>;

    /// [`Self::search_songs_by_artist_title`] for a track whose source listed its artists apart:
    /// `artist` joins the names in `artists`, each of which a provider that keeps them serves on
    /// its own. Providers that do not keep them answer as the joined search does.
    async fn search_songs_by_artists(
        &self,
        artist: &str,
        _artists: &[String],
        title: &str,
        duration_seconds: Option<i32>,
        catalog: Option<(i32, CatalogSource)>,
    ) -> Vec<Song> {
        self.search_songs_by_artist_title(artist, title, 1, duration_seconds, catalog)
            .await
    }

    /// Fills in real duration/album/year on external placeholder songs (which
    /// otherwise go out with no length) from a metadata provider. Bounded, cached,
    /// best-effort; does not block or fail the search if the provider is down.
    async fn enrich_external_songs(&self, _songs: &mut [Song]) {}

    /// Keep the exact recording of the hit that survived search ranking and deduplication.
    fn remember_recording(&self, _id: &str, _recording: DeezerRecording) {}

    /// The catalog's own track search for free text: each hit's artist, title and length, in the
    /// catalog's order, at most `limit`. Rows built from them need no lookup of their own. None
    /// when the catalog could not answer.
    async fn search_catalog_tracks(&self, _query: &str, _limit: i32) -> Option<Vec<CatalogHit>> {
        None
    }

    /// Whether another catalog answers this catalog's searches now (Apple's, for a server Deezer
    /// does not serve): one song search for a query then fills its rows cheaper than a lookup
    /// per row.
    fn catalog_searches_stand_in(&self) -> bool {
        false
    }

    /// The catalog albums the recordings with these ISRCs are on, each once, with their songs.
    async fn catalog_albums_by_isrc(&self, _isrcs: &[String]) -> Vec<Album> {
        Vec::new()
    }

    /// [`Self::enrich_external_songs`] for a search someone is waiting on: one track search
    /// per row, no year. The rest of each row (the other queries for a row that search missed,
    /// the year) is looked up after the answer, for the next answer that lists the row.
    async fn enrich_search_rows(&self, songs: &mut [Song]) {
        self.enrich_external_songs(songs).await;
    }

    /// Looks up, in the background, the catalog lengths of external songs outside a search
    /// (stations, radio, a song read by its id) that have none yet, so the next response has
    /// them. Never waits on the network and writes no row's length: the row writer reads what
    /// the registry knows.
    fn complete_song_lengths(&self, _songs: &mut [Song]) {}

    /// Remembers the length of a file downloaded for the outside song `external_id`, so rows
    /// that still name the song by that id carry the length it really runs.
    fn remember_file_length(&self, _external_id: &str, _seconds: i32) {}

    /// The video the outside song `external_id` plays for new work (a person's chosen version
    /// when one stands), when one is known. The default knows none.
    fn song_video(&self, _external_id: &str) -> Option<String> {
        None
    }

    /// Resolves the real YouTube video (and its duration) for the top of a search
    /// result so the shown length matches the audio that plays. Bounded + cached;
    /// also stores the videoId so playback reuses the same video. When `background`
    /// is true the songs are already sent: only the routing is written, a video a play already
    /// pinned is kept, and the shim's background lane is used.
    async fn resolve_top_durations(&self, _songs: &mut [Song], _background: bool) {}

    /// Starts, without waiting, the video lookups [`Self::resolve_top_durations`] will make for
    /// these songs, so they run while the songs are still being enriched.
    fn prefetch_top_videos(&self, _songs: &[Song]) {}

    /// [`Self::resolve_top_durations`] for a caller that waits at most `budget`: the rows
    /// resolved by then carry their video's length, and the others keep the length they have
    /// and are resolved in the background, as when `background` is true, without `songs` being
    /// touched again. Returns that background work while it still runs, for a caller whose next
    /// step must come after it. The default waits for the whole foreground pass at most
    /// `budget` and leaves nothing running.
    async fn resolve_top_durations_within(
        &self,
        songs: &mut [Song],
        budget: Duration,
    ) -> Option<JoinHandle<()>> {
        let _ = tokio::time::timeout(budget, self.resolve_top_durations(songs, false)).await;
        None
    }

    /// Gives outside rows from an earlier answer what has been found for them since: the album,
    /// explicit word and year a row went out without (its length is the row writer's). Reads
    /// what is known only; nothing is looked up.
    fn refresh_outside_songs(&self, _songs: &mut [Song]) {}

    /// Gives one outside song its album year when it has none, for a caller that answers with
    /// this one song (getSong, the native song detail): from what is already known, else one
    /// album lookup on the interactive lane, waited for a moment only. A lookup that takes
    /// longer goes on in the background, and the song is answered without a year.
    async fn complete_song_year(&self, _song: &mut Song) {}

    /// Best-effort pre-resolve of upstream identifiers (e.g. YouTube videoIds) for
    /// the first N songs of a freshly-built search result. Called fire-and-forget
    /// so search3 still returns instantly. Provider-specific (a Deezer/Qobuz
    /// implementation would no-op); default no-op preserves source compatibility
    /// for any provider that doesn't need it.
    async fn prewarm_you_tube_ids(&self, _songs: &[Song], _top_n: usize) {}

    /// Same as [`IMusicMetadataService::prewarm_you_tube_ids`] but accepts raw song ids: the
    /// implementation looks each id up in its own routing registry to find the
    /// artist/title to resolve. Used by the scrobble-driven sliding-window
    /// prewarm where the controller only has the scrobbled song id and the
    /// upcoming-songs list it stored at search time.
    async fn prewarm_you_tube_ids_for_song_ids(&self, _song_ids: &[String], _top_n: usize) {}

    /// Readies the first `count` outside songs of `song_ids`, in order, to start playing at
    /// once: a song with no video gets one, and a video whose stream was never resolved has
    /// it resolved, so the shim holds its stream URL when the play arrives. For the songs that
    /// play next in a queue. Returns the ids of the songs it took on, so a wider prewarm can
    /// leave them out.
    async fn prewarm_next_streams(&self, _song_ids: &[String], _count: usize) -> Vec<String> {
        Vec::new()
    }

    /// Best-effort pre-fetch of cover art for the first N songs of a freshly-built
    /// search result, so a client that renders them a moment later finds the image
    /// already cached instead of triggering the fetch itself. Fire-and-forget, on
    /// each source's background rate-limit lane so it never queues behind a live
    /// search or cover request. Default no-op preserves source compatibility for
    /// any provider that doesn't need it.
    async fn prewarm_cover_art(&self, _songs: &[Song], _top_n: usize) {}

    /// Artists the catalog relates to an outside artist, as outside artists, at most `limit`.
    async fn get_related_artists(
        &self,
        _external_provider: &str,
        _external_id: &str,
        _limit: i32,
    ) -> Vec<Artist> {
        Vec::new()
    }

    /// Searches for albums on external providers. `limit` was 20 by default.
    async fn search_albums(&self, query: &str, limit: i32) -> Vec<Album>;

    /// The album rows a search lists: [`Self::search_albums`] with repeat editions of one record
    /// (deluxe, remastered, explicit and clean copies) as one row. Other album lookups, such as
    /// finding the catalog album that holds a library album's songs, see every edition.
    async fn search_album_rows(&self, query: &str, limit: i32) -> Vec<Album> {
        self.search_albums(query, limit).await
    }

    /// [`Self::search_album_rows`] for a search a person is waiting on: when the catalog goes
    /// quiet mid-search, Apple's catalog lists the albums instead, and the rows say so (they are
    /// for that one answer and are never kept). A provider with no second catalog answers as
    /// [`Self::search_album_rows`] does.
    async fn search_album_rows_raced(&self, query: &str, limit: i32) -> Raced<Vec<Album>> {
        Raced::deezer(self.search_album_rows(query, limit).await)
    }

    /// Searches for artists on external providers. `limit` was 20 by default.
    async fn search_artists(&self, query: &str, limit: i32) -> Vec<Artist>;

    /// [`Self::search_artists`] for a search a person is waiting on: when the catalog goes quiet
    /// mid-search, Apple's catalog lists the artists instead (for that one answer only). A
    /// provider with no second catalog answers as [`Self::search_artists`] does.
    async fn search_artists_raced(&self, query: &str, limit: i32) -> Vec<Artist> {
        self.search_artists(query, limit).await
    }

    /// Combined search (songs, albums, artists). The limits were 20 each by default.
    async fn search_all(
        &self,
        query: &str,
        song_limit: i32,
        album_limit: i32,
        artist_limit: i32,
    ) -> SearchResult;

    /// Gets details of an external song
    async fn get_song(&self, external_provider: &str, external_id: &str) -> Option<Song>;

    /// Gets details of an external album with its songs
    async fn get_album(&self, external_provider: &str, external_id: &str) -> Option<Album>;

    /// Gets details of an external artist
    async fn get_artist(&self, external_provider: &str, external_id: &str) -> Option<Artist>;

    /// Gets an artist's albums
    async fn get_artist_albums(&self, external_provider: &str, external_id: &str) -> Vec<Album>;

    /// Gets an artist's albums for a library artist's page. The library's album titles say
    /// which of two artists of one name is meant; a provider that cannot use them ignores them.
    async fn get_artist_albums_for_library(
        &self,
        external_provider: &str,
        external_id: &str,
        _library_album_titles: Option<&[String]>,
    ) -> Vec<Album> {
        self.get_artist_albums(external_provider, external_id).await
    }

    /// Gets an artist's albums for a library artist's page when an authoritative identity
    /// (such as a MusicBrainz id) supplied known album titles: if multiple same-name catalog
    /// artists exist and none shares a title, returns empty rather than falling back to a
    /// namesake.
    async fn get_artist_albums_for_library_strict(
        &self,
        external_provider: &str,
        external_id: &str,
        library_album_titles: &[String],
    ) -> Vec<Album> {
        self.get_artist_albums_for_library(external_provider, external_id, Some(library_album_titles))
            .await
    }

    /// Gets an artist's albums directly by their upstream catalog artist id (e.g. a Deezer
    /// artist id resolved from a MusicBrainz URL relation), skipping name-based search.
    async fn get_artist_albums_by_catalog_id(
        &self,
        _artist_name: &str,
        _catalog_artist_id: &str,
    ) -> Vec<Album> {
        Vec::new()
    }

    /// Gets an artist's albums with only the track counts already known, asking the catalog
    /// for none: for counts shown beside an artist's page, whose own album list asks for the
    /// missing ones at the same moment. A provider with no such lookup answers the plain list.
    async fn get_artist_albums_known_counts(&self, external_provider: &str, external_id: &str) -> Vec<Album> {
        self.get_artist_albums(external_provider, external_id).await
    }

    /// An artist's albums for their page, with whether more of them are still being looked up. A
    /// provider that looks up nothing more answers its plain list.
    async fn get_artist_page(&self, of: ArtistPageOf<'_>) -> ArtistPage {
        let albums = match of {
            ArtistPageOf::Named {
                provider,
                id,
                library_titles: Some(titles),
                strict: true,
            } => {
                self.get_artist_albums_for_library_strict(provider, id, titles)
                    .await
            }
            ArtistPageOf::Named {
                provider,
                id,
                library_titles: Some(titles),
                ..
            } => {
                self.get_artist_albums_for_library(provider, id, Some(titles))
                    .await
            }
            ArtistPageOf::Named { provider, id, .. } => self.get_artist_albums(provider, id).await,
            ArtistPageOf::Catalog { name, catalog_id } => {
                self.get_artist_albums_by_catalog_id(name, catalog_id).await
            }
        };
        ArtistPage {
            albums,
            more_coming: false,
        }
    }

    /// Remembers that a Deezer artist and an Apple artist are one, as MusicBrainz links them.
    fn link_catalog_artists(&self, _deezer_artist_id: &str, _apple_artist_id: u64) {}

    /// Searches for playlists on external providers. `limit` was 20 by default.
    async fn search_playlists(&self, query: &str, limit: i32) -> Vec<ExternalPlaylist>;

    /// Gets details of an external playlist (metadata only, not tracks).
    /// `external_provider` is the provider name (e.g., "deezer", "qobuz"), `external_id` the
    /// playlist ID from the provider. None if not found.
    async fn get_playlist(&self, external_provider: &str, external_id: &str) -> Option<ExternalPlaylist>;

    /// Gets all tracks from an external playlist.
    async fn get_playlist_tracks(&self, external_provider: &str, external_id: &str) -> Vec<Song>;
}
