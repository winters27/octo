//! One interface over the library Octo serves from: Navidrome's (its native API and the song path
//! resolver) or Octo's own (`library.db`, `userdata.db`, `accounts.db`). The method names, inputs
//! and answers are those of `NavidromePlaylistApi` and `NavidromeSongPathResolver`, so a caller
//! reads the same either way.
//!
//! Playlist positions are text, counted from 1, as Navidrome numbers them.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use octo_subsonic::SubsonicCredential;
use parking_lot::RwLock;

use super::library_action_playlist_worker::{PlaylistRow, PlaylistTrackRow};
use super::navidrome_playlist_api::{
    NavidromePlaylistApi, PlaylistInfo, PlaylistKind, SongFacts, SongMarks, TrackFacts,
};
use super::navidrome_song_path_resolver::{Legs, NavidromeSongPathResolver, ResolvedSongFile};
use super::navidrome_song_walk::{FailureKind, PageSink, SongSort, WalkEnd, WalkFailure};
use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::gate::{GatedFsError, PassSet};

/// What a library that is not open yet answers in words.
pub const NOT_OPEN: &str = "Octo's library is not open yet.";

/// The walk failure of a library that is not open yet: nothing was read.
pub fn not_open() -> (WalkFailure, bool) {
    (
        WalkFailure {
            kind: FailureKind::Unreadable(NOT_OPEN.to_string()),
            sort: SongSort::Id,
        },
        false,
    )
}

/// Which library answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryKind {
    Navidrome,
    Octo,
}

#[async_trait]
pub trait LibraryApi: Send + Sync {
    fn kind(&self) -> LibraryKind;

    /// Every playlist of every owner.
    async fn list_playlists(&self) -> Vec<PlaylistRow>;
    /// Every playlist of every owner with whether its tracks may be edited; None when the
    /// library could not be read (never an empty list for a failure).
    async fn list_playlist_kinds(&self) -> Option<Vec<PlaylistKind>>;
    async fn list_tracks(&self, playlist_id: &str) -> Vec<PlaylistTrackRow>;
    /// Every entry in order, or None when the playlist could not be read.
    async fn read_all_tracks(&self, playlist_id: &str) -> Result<Option<Vec<PlaylistTrackRow>>, String>;
    /// Every entry with its song's facts; an entry whose song is missing is listed as missing.
    async fn read_track_facts(&self, playlist_id: &str) -> Result<Option<Vec<TrackFacts>>, String>;
    async fn playlist_info(&self, playlist_id: &str) -> Result<Option<PlaylistInfo>, String>;
    async fn playlist_exists(&self, playlist_id: &str) -> Result<Option<bool>, String>;
    /// A new empty private playlist owned by the admin (Navidrome) or the keeper (Octo).
    async fn create_playlist(&self, name: &str, comment: Option<&str>) -> Result<Option<String>, String>;
    /// Makes an account the playlist's owner. True when it is theirs afterwards.
    async fn give_to(&self, playlist_id: &str, username: &str) -> bool;
    async fn add_tracks(&self, playlist_id: &str, media_file_ids: &[String]) -> Result<bool, String>;
    /// Removes the entries at `positions` (from 1) in one change.
    async fn remove_positions(&self, playlist_id: &str, positions: &[String]) -> Result<bool, String>;
    /// Moves the entry at `position` so it ends at `insert_before` (both from 1), every entry
    /// between shifting by one.
    async fn move_track(
        &self,
        playlist_id: &str,
        position: usize,
        insert_before: usize,
    ) -> Result<bool, String>;
    async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, String>;
    async fn set_comment(&self, playlist_id: &str, comment: &str) -> bool;

    /// Hands `visit` every present song, a page at a time.
    async fn walk_songs(&self, visit: PageSink) -> Result<WalkEnd, (WalkFailure, bool)>;
    async fn list_all_songs(&self) -> Result<Vec<LibrarySongRow>, (WalkFailure, bool)>;
    async fn song_facts(&self, song_id: &str) -> Result<Option<SongFacts>, String>;

    /// The marks of the admin (Navidrome) or the keeper (Octo) on one song.
    async fn song_marks(&self, song_id: &str) -> Option<SongMarks>;
    async fn set_admin_rating(&self, song_id: &str, rating: i32) -> bool;
    async fn set_admin_starred(&self, song_id: &str, starred: bool) -> bool;
    /// Sets the rating of whoever `credential` names.
    async fn set_rating_as(&self, credential: &SubsonicCredential, song_id: &str, rating: i32) -> bool;

    async fn resolve(&self, id: &str) -> Option<ResolvedSongFile>;
    async fn resolve_legs(&self, id: &str) -> Legs;
    async fn resolve_guess(&self, id: &str, legs: &Legs) -> Option<ResolvedSongFile>;
    async fn song_tags(&self, id: &str) -> Option<(String, String, String)>;
    async fn resolve_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError>;
    async fn resolve_legs_with_pass(&self, passes: &PassSet, id: &str) -> Result<Legs, GatedFsError>;
    async fn resolve_guess_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        legs: &Legs,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError>;
    /// The id of the file at `absolute_path` once the library has read it as it is now.
    async fn find_id_by_path(&self, artist: &str, title: &str, absolute_path: &str) -> Option<String>;
    /// Whether the library has `id` as a present song read from exactly this file as it is now.
    async fn shows_at(&self, id: &str, absolute_path: &str) -> bool;
    /// [`LibraryApi::shows_at`] in three answers; None when no answer could be had.
    async fn answers_at(&self, id: &str, absolute_path: &str) -> Option<bool>;
    async fn shows_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<bool, GatedFsError>;
    async fn answers_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<Option<bool>, GatedFsError>;
    fn verify_row(&self, row: &LibrarySongRow) -> Option<ResolvedSongFile>;
    /// Verifies a library row against a separate, read-only analysis root.
    fn verify_row_at_root(&self, _row: &LibrarySongRow, _root: &Path) -> Option<ResolvedSongFile> {
        None
    }
    fn row_path(&self, row: &LibrarySongRow) -> Option<String>;
    fn music_root(&self) -> String;
}

/// `$part` is an `Option` of the part that answers; `$empty` is the answer without one.
macro_rules! through {
    ($part:expr, $empty:expr, $api:ident => $call:expr) => {
        match $part {
            Some($api) => $call,
            None => $empty,
        }
    };
}

/// Navidrome's library: the native playlist API and the song path resolver. Either part may be
/// absent (tests that need one); a call to an absent part answers as an unreadable library.
pub struct NavidromeLibraryApi {
    playlists: Option<Arc<NavidromePlaylistApi>>,
    resolver: Option<Arc<NavidromeSongPathResolver>>,
}

impl NavidromeLibraryApi {
    /// Both parts: the native playlist API and the song path resolver.
    pub fn both(
        playlists: Arc<NavidromePlaylistApi>,
        resolver: Arc<NavidromeSongPathResolver>,
    ) -> Arc<dyn LibraryApi> {
        Arc::new(NavidromeLibraryApi {
            playlists: Some(playlists),
            resolver: Some(resolver),
        })
    }

    pub fn playlists_only(playlists: Arc<NavidromePlaylistApi>) -> Arc<dyn LibraryApi> {
        Arc::new(NavidromeLibraryApi {
            playlists: Some(playlists),
            resolver: None,
        })
    }

    pub fn resolver_only(resolver: Arc<NavidromeSongPathResolver>) -> Arc<dyn LibraryApi> {
        Arc::new(NavidromeLibraryApi {
            playlists: None,
            resolver: Some(resolver),
        })
    }
}

const NO_PART: &str = "Navidrome's library is not set up here.";

#[async_trait]
impl LibraryApi for NavidromeLibraryApi {
    fn kind(&self) -> LibraryKind {
        LibraryKind::Navidrome
    }

    async fn list_playlists(&self) -> Vec<PlaylistRow> {
        through!(&self.playlists, Vec::new(), api => api.list_playlists().await)
    }

    async fn list_playlist_kinds(&self) -> Option<Vec<PlaylistKind>> {
        through!(&self.playlists, None, api => api.list_playlist_kinds().await)
    }

    async fn list_tracks(&self, playlist_id: &str) -> Vec<PlaylistTrackRow> {
        through!(&self.playlists, Vec::new(), api => api.list_tracks(playlist_id).await)
    }

    async fn read_all_tracks(&self, playlist_id: &str) -> Result<Option<Vec<PlaylistTrackRow>>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.read_all_tracks(playlist_id).await)
    }

    async fn read_track_facts(&self, playlist_id: &str) -> Result<Option<Vec<TrackFacts>>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.read_track_facts(playlist_id).await)
    }

    async fn playlist_info(&self, playlist_id: &str) -> Result<Option<PlaylistInfo>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.playlist_info(playlist_id).await)
    }

    async fn playlist_exists(&self, playlist_id: &str) -> Result<Option<bool>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.playlist_exists(playlist_id).await)
    }

    async fn create_playlist(&self, name: &str, comment: Option<&str>) -> Result<Option<String>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.create_playlist(name, comment).await)
    }

    async fn give_to(&self, playlist_id: &str, username: &str) -> bool {
        through!(&self.playlists, false, api => api.give_to(playlist_id, username).await)
    }

    async fn add_tracks(&self, playlist_id: &str, media_file_ids: &[String]) -> Result<bool, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.add_tracks(playlist_id, media_file_ids).await)
    }

    async fn remove_positions(&self, playlist_id: &str, positions: &[String]) -> Result<bool, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.remove_positions(playlist_id, positions).await)
    }

    async fn move_track(
        &self,
        playlist_id: &str,
        position: usize,
        insert_before: usize,
    ) -> Result<bool, String> {
        through!(
            &self.playlists,
            Err(NO_PART.to_string()),
            api => api.move_track(playlist_id, position, insert_before).await
        )
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.delete_playlist(playlist_id).await)
    }

    async fn set_comment(&self, playlist_id: &str, comment: &str) -> bool {
        through!(&self.playlists, false, api => api.set_comment(playlist_id, comment).await)
    }

    async fn walk_songs(&self, visit: PageSink) -> Result<WalkEnd, (WalkFailure, bool)> {
        through!(&self.playlists, Err(not_open()), api => api.walk_songs(visit).await)
    }

    async fn list_all_songs(&self) -> Result<Vec<LibrarySongRow>, (WalkFailure, bool)> {
        through!(&self.playlists, Err(not_open()), api => api.list_all_songs().await)
    }

    async fn song_facts(&self, song_id: &str) -> Result<Option<SongFacts>, String> {
        through!(&self.playlists, Err(NO_PART.to_string()), api => api.song_facts(song_id).await)
    }

    async fn song_marks(&self, song_id: &str) -> Option<SongMarks> {
        through!(&self.playlists, None, api => api.song_marks(song_id).await)
    }

    async fn set_admin_rating(&self, song_id: &str, rating: i32) -> bool {
        through!(&self.playlists, false, api => api.set_admin_rating(song_id, rating).await)
    }

    async fn set_admin_starred(&self, song_id: &str, starred: bool) -> bool {
        through!(&self.playlists, false, api => api.set_admin_starred(song_id, starred).await)
    }

    async fn set_rating_as(&self, credential: &SubsonicCredential, song_id: &str, rating: i32) -> bool {
        through!(&self.playlists, false, api => api.set_rating_as(credential, song_id, rating).await)
    }

    async fn resolve(&self, id: &str) -> Option<ResolvedSongFile> {
        through!(&self.resolver, None, r => r.resolve(id).await)
    }

    async fn resolve_legs(&self, id: &str) -> Legs {
        through!(&self.resolver, Legs::default(), r => r.resolve_legs(id).await)
    }

    async fn resolve_guess(&self, id: &str, legs: &Legs) -> Option<ResolvedSongFile> {
        through!(&self.resolver, None, r => r.resolve_guess(id, legs).await)
    }

    async fn song_tags(&self, id: &str) -> Option<(String, String, String)> {
        through!(&self.resolver, None, r => r.song_tags(id).await)
    }

    async fn resolve_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        through!(&self.resolver, Ok(None), r => r.resolve_with_pass(passes, id).await)
    }

    async fn resolve_legs_with_pass(&self, passes: &PassSet, id: &str) -> Result<Legs, GatedFsError> {
        through!(&self.resolver, Ok(Legs::default()), r => r.resolve_legs_with_pass(passes, id).await)
    }

    async fn resolve_guess_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        legs: &Legs,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        through!(&self.resolver, Ok(None), r => r.resolve_guess_with_pass(passes, id, legs).await)
    }

    async fn find_id_by_path(&self, artist: &str, title: &str, absolute_path: &str) -> Option<String> {
        through!(&self.resolver, None, r => r.find_id_by_path(artist, title, absolute_path).await)
    }

    async fn shows_at(&self, id: &str, absolute_path: &str) -> bool {
        through!(&self.resolver, false, r => r.shows_at(id, absolute_path).await)
    }

    async fn answers_at(&self, id: &str, absolute_path: &str) -> Option<bool> {
        through!(&self.resolver, None, r => r.answers_at(id, absolute_path).await)
    }

    async fn shows_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<bool, GatedFsError> {
        through!(&self.resolver, Ok(false), r => r.shows_at_with_pass(passes, id, absolute_path).await)
    }

    async fn answers_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<Option<bool>, GatedFsError> {
        through!(&self.resolver, Ok(None), r => r.answers_at_with_pass(passes, id, absolute_path).await)
    }

    fn verify_row(&self, row: &LibrarySongRow) -> Option<ResolvedSongFile> {
        through!(&self.resolver, None, r => r.verify_row(row))
    }

    fn verify_row_at_root(&self, row: &LibrarySongRow, root: &Path) -> Option<ResolvedSongFile> {
        through!(&self.resolver, None, r => r.verify_row_at_root(row, root))
    }

    fn row_path(&self, row: &LibrarySongRow) -> Option<String> {
        through!(&self.resolver, None, r => r.row_path(row))
    }

    fn music_root(&self) -> String {
        through!(&self.resolver, String::new(), r => r.music_root())
    }
}

/// The library, filled once the library that answers is built. Until then every call answers
/// as a library that is not open yet; it never waits.
pub struct LibraryApiSlot {
    kind: LibraryKind,
    inner: RwLock<Option<Arc<dyn LibraryApi>>>,
}

impl LibraryApiSlot {
    pub fn new(kind: LibraryKind) -> Arc<LibraryApiSlot> {
        Arc::new(LibraryApiSlot {
            kind,
            inner: RwLock::new(None),
        })
    }

    /// Fills the slot. The first fill stays; a later one is ignored and answers false.
    pub fn fill(&self, api: Arc<dyn LibraryApi>) -> bool {
        let mut inner = self.inner.write();
        if inner.is_some() {
            return false;
        }
        *inner = Some(api);
        true
    }

    pub fn is_filled(&self) -> bool {
        self.inner.read().is_some()
    }

    fn get(&self) -> Option<Arc<dyn LibraryApi>> {
        self.inner.read().clone()
    }
}

#[async_trait]
impl LibraryApi for LibraryApiSlot {
    fn kind(&self) -> LibraryKind {
        self.kind
    }

    async fn list_playlists(&self) -> Vec<PlaylistRow> {
        through!(self.get(), Vec::new(), api => api.list_playlists().await)
    }

    async fn list_playlist_kinds(&self) -> Option<Vec<PlaylistKind>> {
        through!(self.get(), None, api => api.list_playlist_kinds().await)
    }

    async fn list_tracks(&self, playlist_id: &str) -> Vec<PlaylistTrackRow> {
        through!(self.get(), Vec::new(), api => api.list_tracks(playlist_id).await)
    }

    async fn read_all_tracks(&self, playlist_id: &str) -> Result<Option<Vec<PlaylistTrackRow>>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.read_all_tracks(playlist_id).await)
    }

    async fn read_track_facts(&self, playlist_id: &str) -> Result<Option<Vec<TrackFacts>>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.read_track_facts(playlist_id).await)
    }

    async fn playlist_info(&self, playlist_id: &str) -> Result<Option<PlaylistInfo>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.playlist_info(playlist_id).await)
    }

    async fn playlist_exists(&self, playlist_id: &str) -> Result<Option<bool>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.playlist_exists(playlist_id).await)
    }

    async fn create_playlist(&self, name: &str, comment: Option<&str>) -> Result<Option<String>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.create_playlist(name, comment).await)
    }

    async fn give_to(&self, playlist_id: &str, username: &str) -> bool {
        through!(self.get(), false, api => api.give_to(playlist_id, username).await)
    }

    async fn add_tracks(&self, playlist_id: &str, media_file_ids: &[String]) -> Result<bool, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.add_tracks(playlist_id, media_file_ids).await)
    }

    async fn remove_positions(&self, playlist_id: &str, positions: &[String]) -> Result<bool, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.remove_positions(playlist_id, positions).await)
    }

    async fn move_track(
        &self,
        playlist_id: &str,
        position: usize,
        insert_before: usize,
    ) -> Result<bool, String> {
        through!(
            self.get(),
            Err(NOT_OPEN.to_string()),
            api => api.move_track(playlist_id, position, insert_before).await
        )
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<bool, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.delete_playlist(playlist_id).await)
    }

    async fn set_comment(&self, playlist_id: &str, comment: &str) -> bool {
        through!(self.get(), false, api => api.set_comment(playlist_id, comment).await)
    }

    async fn walk_songs(&self, visit: PageSink) -> Result<WalkEnd, (WalkFailure, bool)> {
        through!(self.get(), Err(not_open()), api => api.walk_songs(visit).await)
    }

    async fn list_all_songs(&self) -> Result<Vec<LibrarySongRow>, (WalkFailure, bool)> {
        through!(self.get(), Err(not_open()), api => api.list_all_songs().await)
    }

    async fn song_facts(&self, song_id: &str) -> Result<Option<SongFacts>, String> {
        through!(self.get(), Err(NOT_OPEN.to_string()), api => api.song_facts(song_id).await)
    }

    async fn song_marks(&self, song_id: &str) -> Option<SongMarks> {
        through!(self.get(), None, api => api.song_marks(song_id).await)
    }

    async fn set_admin_rating(&self, song_id: &str, rating: i32) -> bool {
        through!(self.get(), false, api => api.set_admin_rating(song_id, rating).await)
    }

    async fn set_admin_starred(&self, song_id: &str, starred: bool) -> bool {
        through!(self.get(), false, api => api.set_admin_starred(song_id, starred).await)
    }

    async fn set_rating_as(&self, credential: &SubsonicCredential, song_id: &str, rating: i32) -> bool {
        through!(self.get(), false, api => api.set_rating_as(credential, song_id, rating).await)
    }

    async fn resolve(&self, id: &str) -> Option<ResolvedSongFile> {
        through!(self.get(), None, api => api.resolve(id).await)
    }

    async fn resolve_legs(&self, id: &str) -> Legs {
        through!(self.get(), Legs::default(), api => api.resolve_legs(id).await)
    }

    async fn resolve_guess(&self, id: &str, legs: &Legs) -> Option<ResolvedSongFile> {
        through!(self.get(), None, api => api.resolve_guess(id, legs).await)
    }

    async fn song_tags(&self, id: &str) -> Option<(String, String, String)> {
        through!(self.get(), None, api => api.song_tags(id).await)
    }

    async fn resolve_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        through!(self.get(), Ok(None), api => api.resolve_with_pass(passes, id).await)
    }

    async fn resolve_legs_with_pass(&self, passes: &PassSet, id: &str) -> Result<Legs, GatedFsError> {
        through!(self.get(), Ok(Legs::default()), api => api.resolve_legs_with_pass(passes, id).await)
    }

    async fn resolve_guess_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        legs: &Legs,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        through!(self.get(), Ok(None), api => api.resolve_guess_with_pass(passes, id, legs).await)
    }

    async fn find_id_by_path(&self, artist: &str, title: &str, absolute_path: &str) -> Option<String> {
        through!(self.get(), None, api => api.find_id_by_path(artist, title, absolute_path).await)
    }

    async fn shows_at(&self, id: &str, absolute_path: &str) -> bool {
        through!(self.get(), false, api => api.shows_at(id, absolute_path).await)
    }

    async fn answers_at(&self, id: &str, absolute_path: &str) -> Option<bool> {
        through!(self.get(), None, api => api.answers_at(id, absolute_path).await)
    }

    async fn shows_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<bool, GatedFsError> {
        through!(self.get(), Ok(false), api => api.shows_at_with_pass(passes, id, absolute_path).await)
    }

    async fn answers_at_with_pass(
        &self,
        passes: &PassSet,
        id: &str,
        absolute_path: &str,
    ) -> Result<Option<bool>, GatedFsError> {
        through!(self.get(), Ok(None), api => api.answers_at_with_pass(passes, id, absolute_path).await)
    }

    fn verify_row(&self, row: &LibrarySongRow) -> Option<ResolvedSongFile> {
        through!(self.get(), None, api => api.verify_row(row))
    }

    fn verify_row_at_root(&self, row: &LibrarySongRow, root: &Path) -> Option<ResolvedSongFile> {
        through!(self.get(), None, api => api.verify_row_at_root(row, root))
    }

    fn row_path(&self, row: &LibrarySongRow) -> Option<String> {
        through!(self.get(), None, api => api.row_path(row))
    }

    fn music_root(&self) -> String {
        through!(self.get(), String::new(), api => api.music_root())
    }
}
