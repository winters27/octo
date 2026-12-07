//! Octo per-user listening state, playlists, smart playlists, queues, bookmarks, shares,
//! internet radio stations, per-player transcode caps, and ephemeral Now Playing tracking.

pub mod error;
pub mod now_playing;
pub mod smart;
pub mod store;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use octo_core::common::Clock;
use octo_store::Store;

pub use error::UserDataError;
pub use now_playing::{NowPlayingRegistry, NowPlayingSnapshot};
pub use smart::{
    DEFAULT_SMART_LIMIT, MAX_SMART_LIMIT, SmartPlaylistRules, SmartRule, evaluate_smart_playlist,
    validate_rules,
};
pub use store::{
    BindExternalOutcome, BookmarkRecord, ExternalTrackRecord, HybridProgress, InternetRadioRecord, ItemType,
    MigrationJobItemError, MigrationJobRecord, PendingFavoriteRecord, PlayQueueRecord, PlayerCapRecord,
    PlaylistRecord, ShareRecord, USERDATA_DB, USERDATA_SCHEMA, UpdatePlaylistPatch, UserAnnotation,
    UserDataStore, format_utc,
};

/// Coordinates `userdata.db` and the ephemeral in-memory [`NowPlayingRegistry`].
pub struct UserDataService {
    store: UserDataStore,
    now_playing: NowPlayingRegistry,
    clock: Clock,
}

impl UserDataService {
    /// Creates a `UserDataService` rooted at `<config_dir>/userdata.db`. Does not create the
    /// database file on disk until an operation opens or writes to it.
    pub fn new(config_dir: &Path, clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            store: UserDataStore::new(config_dir),
            now_playing: NowPlayingRegistry::new(),
            clock,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.store.db_path()
    }

    pub fn live_store(&self) -> Option<Store> {
        self.store.live_store()
    }

    pub fn now_playing(&self) -> &NowPlayingRegistry {
        &self.now_playing
    }

    pub fn now_utc(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn now_utc_str(&self) -> String {
        format_utc(self.clock.now())
    }

    /// Eagerly opens `userdata.db` (called on startup when `Server:Mode` is `Octo`).
    pub async fn open_store(&self) -> Result<(), UserDataError> {
        self.store.ensure_open().await.map(|_| ())
    }

    /// Cleanly closes `userdata.db` during server shutdown.
    pub async fn close(&self) {
        self.store.close().await;
    }

    pub async fn set_starred(
        &self,
        username: &str,
        items: &[(ItemType, String)],
        starred: bool,
    ) -> Result<(), UserDataError> {
        let now = self.now_utc_str();
        self.store.set_starred(username, items, starred, &now).await
    }

    pub async fn set_rating(
        &self,
        username: &str,
        item_type: ItemType,
        item_id: &str,
        rating: i32,
    ) -> Result<(), UserDataError> {
        self.store.set_rating(username, item_type, item_id, rating).await
    }

    pub async fn record_scrobble(
        &self,
        username: &str,
        song_id: &str,
        album_id: Option<&str>,
        artist_id: Option<&str>,
        played_utc: Option<&str>,
    ) -> Result<(), UserDataError> {
        let ts = played_utc
            .map(str::to_string)
            .unwrap_or_else(|| self.now_utc_str());
        self.store
            .record_scrobble(username, song_id, album_id, artist_id, &ts)
            .await
    }

    pub async fn annotations_map(
        &self,
        username: &str,
        item_type: ItemType,
    ) -> Result<HashMap<String, UserAnnotation>, UserDataError> {
        self.store.annotations_map(username, item_type).await
    }

    pub async fn get_annotation(
        &self,
        username: &str,
        item_type: ItemType,
        item_id: &str,
    ) -> Result<Option<UserAnnotation>, UserDataError> {
        self.store.get_annotation(username, item_type, item_id).await
    }

    pub async fn starred_ids(
        &self,
        username: &str,
        item_type: ItemType,
    ) -> Result<Vec<UserAnnotation>, UserDataError> {
        self.store.starred_ids(username, item_type).await
    }

    pub async fn ranked_album_annotations(
        &self,
        username: &str,
        mode: &str,
    ) -> Result<Vec<UserAnnotation>, UserDataError> {
        self.store.ranked_album_annotations(username, mode).await
    }

    pub async fn carry_over_album_moved(&self, library_store: &Store) -> Result<usize, UserDataError> {
        self.store.carry_over_album_moved(library_store).await
    }

    pub async fn list_visible_playlists(
        &self,
        username: &str,
        filter_owner: Option<&str>,
    ) -> Result<Vec<PlaylistRecord>, UserDataError> {
        self.store.list_visible_playlists(username, filter_owner).await
    }

    pub async fn list_smart_playlists(&self) -> Result<Vec<PlaylistRecord>, UserDataError> {
        self.store.list_smart_playlists().await
    }

    pub async fn get_playlist(&self, id: &str) -> Result<Option<PlaylistRecord>, UserDataError> {
        self.store.get_playlist(id).await
    }

    pub async fn create_manual_playlist(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        song_ids: Vec<String>,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .create_manual_playlist(owner, name, comment, public, song_ids, &now)
            .await
    }

    pub async fn replace_manual_playlist_tracks(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        new_name: Option<String>,
        song_ids: Vec<String>,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .replace_manual_playlist_tracks(id, caller, is_admin, new_name, song_ids, &now)
            .await
    }

    pub async fn update_playlist(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        patch: UpdatePlaylistPatch,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_playlist(id, caller, is_admin, patch, &now)
            .await
    }

    pub async fn create_smart_playlist(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        rules: &SmartPlaylistRules,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .create_smart_playlist(owner, name, comment, public, rules, &now)
            .await
    }

    pub async fn update_smart_playlist(
        &self,
        id: &str,
        name: Option<String>,
        comment: Option<String>,
        public: Option<bool>,
        rules: Option<SmartPlaylistRules>,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_smart_playlist(id, name, comment, public, rules, &now)
            .await
    }

    pub async fn delete_playlist(&self, id: &str, caller: &str, is_admin: bool) -> Result<(), UserDataError> {
        self.store.delete_playlist(id, caller, is_admin).await
    }

    pub async fn get_play_queue(&self, username: &str) -> Result<Option<PlayQueueRecord>, UserDataError> {
        self.store.get_play_queue(username).await
    }

    pub async fn save_play_queue(&self, record: PlayQueueRecord) -> Result<(), UserDataError> {
        self.store.save_play_queue(record).await
    }

    pub async fn list_bookmarks(&self, username: &str) -> Result<Vec<BookmarkRecord>, UserDataError> {
        self.store.list_bookmarks(username).await
    }

    pub async fn upsert_bookmark(
        &self,
        username: &str,
        song_id: &str,
        position_ms: i64,
        comment: &str,
    ) -> Result<(), UserDataError> {
        let now = self.now_utc_str();
        self.store
            .upsert_bookmark(username, song_id, position_ms, comment, &now)
            .await
    }

    pub async fn delete_bookmark(&self, username: &str, song_id: &str) -> Result<(), UserDataError> {
        self.store.delete_bookmark(username, song_id).await
    }

    pub async fn list_shares(
        &self,
        username: &str,
        is_admin: bool,
    ) -> Result<Vec<ShareRecord>, UserDataError> {
        self.store.list_shares(username, is_admin).await
    }

    pub async fn get_share(&self, id: &str) -> Result<Option<ShareRecord>, UserDataError> {
        self.store.get_share(id).await
    }

    pub async fn create_share(
        &self,
        owner: &str,
        description: &str,
        entry_ids: Vec<String>,
        expires_utc: Option<String>,
        downloadable: bool,
    ) -> Result<ShareRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .create_share(owner, description, entry_ids, expires_utc, downloadable, &now)
            .await
    }

    pub async fn update_share(
        &self,
        id: &str,
        caller: &str,
        is_admin: bool,
        description: Option<String>,
        expires_utc: Option<Option<String>>,
    ) -> Result<ShareRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_share(id, caller, is_admin, description, expires_utc, &now)
            .await
    }

    pub async fn delete_share(&self, id: &str, caller: &str, is_admin: bool) -> Result<(), UserDataError> {
        self.store.delete_share(id, caller, is_admin).await
    }

    /// Permanently removes all private records in `userdata.db` belonging to a deleted username.
    pub async fn purge_user(&self, username: &str) -> Result<(), UserDataError> {
        self.now_playing.clear_user(username);
        self.store.purge_user(username).await
    }

    pub async fn increment_share_visit(&self, id: &str) -> Result<(), UserDataError> {
        self.store.increment_share_visit(id).await
    }

    pub async fn list_internet_radios(&self) -> Result<Vec<InternetRadioRecord>, UserDataError> {
        self.store.list_internet_radios().await
    }

    pub async fn create_internet_radio(
        &self,
        name: &str,
        stream_url: &str,
        homepage_url: &str,
    ) -> Result<InternetRadioRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .create_internet_radio(name, stream_url, homepage_url, &now)
            .await
    }

    pub async fn update_internet_radio(
        &self,
        id: &str,
        name: &str,
        stream_url: &str,
        homepage_url: &str,
    ) -> Result<(), UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_internet_radio(id, name, stream_url, homepage_url, &now)
            .await
    }

    pub async fn delete_internet_radio(&self, id: &str) -> Result<(), UserDataError> {
        self.store.delete_internet_radio(id).await
    }

    pub async fn list_player_caps(&self) -> Result<Vec<PlayerCapRecord>, UserDataError> {
        self.store.list_player_caps().await
    }

    pub async fn get_player_cap(
        &self,
        username: &str,
        client_name: &str,
    ) -> Result<Option<PlayerCapRecord>, UserDataError> {
        self.store.get_player_cap(username, client_name).await
    }

    pub async fn upsert_player_cap(
        &self,
        username: &str,
        client_name: &str,
        max_bit_rate: i32,
        format: &str,
    ) -> Result<PlayerCapRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .upsert_player_cap(username, client_name, max_bit_rate, format, &now)
            .await
    }

    pub async fn delete_player_cap(&self, username: &str, client_name: &str) -> Result<bool, UserDataError> {
        self.store.delete_player_cap(username, client_name).await
    }

    pub async fn upsert_external_tracks(
        &self,
        tracks: &[ExternalTrackRecord],
    ) -> Result<usize, UserDataError> {
        self.store.upsert_external_tracks(tracks).await
    }

    pub async fn get_external_tracks_by_ids(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, ExternalTrackRecord>, UserDataError> {
        self.store.get_external_tracks_by_ids(ids).await
    }

    pub async fn upsert_annotations_batch(
        &self,
        username: &str,
        item_type: ItemType,
        annotations: &[UserAnnotation],
    ) -> Result<usize, UserDataError> {
        self.store
            .upsert_annotations_batch(username, item_type, annotations)
            .await
    }

    pub async fn upsert_annotation(
        &self,
        username: &str,
        item_type: ItemType,
        annotation: &UserAnnotation,
    ) -> Result<(), UserDataError> {
        self.store
            .upsert_annotations_batch(username, item_type, std::slice::from_ref(annotation))
            .await?;
        Ok(())
    }

    pub async fn get_external_track(
        &self,
        ext_id: &str,
    ) -> Result<Option<ExternalTrackRecord>, UserDataError> {
        self.store.get_external_track(ext_id).await
    }

    pub async fn list_unbound_external_tracks(&self) -> Result<Vec<ExternalTrackRecord>, UserDataError> {
        self.store.list_unbound_external_tracks().await
    }

    pub async fn upsert_pending_favorite(
        &self,
        username: &str,
        ext_id: &str,
        rating: i32,
        starred_utc: Option<&str>,
    ) -> Result<(), UserDataError> {
        let ts = starred_utc
            .map(str::to_string)
            .unwrap_or_else(|| self.now_utc_str());
        self.store
            .upsert_pending_favorite(username, ext_id, rating, &ts)
            .await
    }

    pub async fn unstar_pending_favorite(&self, username: &str, ext_id: &str) -> Result<bool, UserDataError> {
        self.store.unstar_pending_favorite(username, ext_id).await
    }

    pub async fn delete_pending_favorite(&self, username: &str, ext_id: &str) -> Result<bool, UserDataError> {
        self.store.delete_pending_favorite(username, ext_id).await
    }

    pub async fn set_pending_favorite_rating(
        &self,
        username: &str,
        ext_id: &str,
        rating: i32,
    ) -> Result<(), UserDataError> {
        let now = self.now_utc_str();
        self.store
            .set_pending_favorite_rating(username, ext_id, rating, &now)
            .await
    }

    pub async fn list_pending_favorites(
        &self,
        username: &str,
    ) -> Result<Vec<PendingFavoriteRecord>, UserDataError> {
        self.store.list_pending_favorites(username).await
    }

    pub async fn list_pending_favorite_states(
        &self,
        username: &str,
    ) -> Result<HashMap<String, (Option<String>, i32)>, UserDataError> {
        self.store.list_pending_favorite_states(username).await
    }

    pub async fn bind_external_track(
        &self,
        ext_id: &str,
        song_id: &str,
    ) -> Result<BindExternalOutcome, UserDataError> {
        let now = self.now_utc_str();
        self.store.bind_external_track(ext_id, song_id, &now).await
    }

    pub async fn bind_external_track_for_users(
        &self,
        ext_id: &str,
        song_id: &str,
        allowed_users: &[String],
        mark_globally_bound: bool,
    ) -> Result<BindExternalOutcome, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .bind_external_track_scoped(ext_id, song_id, Some(allowed_users), mark_globally_bound, &now)
            .await
    }

    pub async fn hybrid_progress(&self) -> Result<HybridProgress, UserDataError> {
        self.store.hybrid_progress().await
    }

    pub async fn record_migration_job(
        &self,
        job: MigrationJobRecord,
        errors: &[MigrationJobItemError],
    ) -> Result<(), UserDataError> {
        self.store.record_migration_job(job, errors).await
    }

    pub async fn list_migration_jobs(&self, limit: usize) -> Result<Vec<MigrationJobRecord>, UserDataError> {
        self.store.list_migration_jobs(limit).await
    }

    pub async fn insert_scrobble_history_dedup(
        &self,
        username: &str,
        events: &[(String, String)],
    ) -> Result<usize, UserDataError> {
        self.store.insert_scrobble_history_dedup(username, events).await
    }
}
