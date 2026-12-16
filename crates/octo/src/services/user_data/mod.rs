//! Octo per-user listening state, playlists, smart playlists, queues, bookmarks, shares,
//! internet radio stations, per-player transcode caps, and ephemeral Now Playing tracking.

pub mod error;
pub mod now_playing;
pub mod rule_fns;
pub mod smart;
pub mod store;
pub mod utc;
pub mod wanted_store;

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
pub use store::{AnnColumn, AnnGroup, AnnValue, AnnotationVersion, PlaylistSummary, PlaylistVersion};
pub use store::{
    BindExternalOutcome, BookmarkRecord, ExternalTrackRecord, HybridProgress, InternetRadioRecord, ItemType,
    MigrationJobItemError, MigrationJobRecord, PendingFavoriteRecord, PendingSourceAliasRecord,
    PlayQueueRecord, PlaySet, PlayerCapRecord, PlaylistRecord, RekeyOutcome, ShareRecord, StagedSourceDates,
    USERDATA_DB, USERDATA_SCHEMA, UpdatePlaylistPatch, UserAnnotation, UserDataStore, format_utc,
};

/// Leaves the album holds a removed person's release requests kept, as
/// `(username, [(provider, external id)])`.
pub type LeaveHolds = Arc<dyn Fn(&str, &[(String, String)]) + Send + Sync>;

/// Invoked whenever an account is purged so in-memory caches drop entries for that username.
pub type OnUserPurge = Arc<dyn Fn(&str) + Send + Sync>;

/// Coordinates `userdata.db` and the ephemeral in-memory [`NowPlayingRegistry`].
pub struct UserDataService {
    store: UserDataStore,
    now_playing: NowPlayingRegistry,
    clock: Clock,
    /// One snapshot per person, kept while that person's annotation version holds.
    ann_caches: parking_lot::Mutex<HashMap<String, (AnnotationVersion, Arc<rule_fns::AnnCache>)>>,
    leave_holds: std::sync::OnceLock<LeaveHolds>,
    on_user_purge: std::sync::OnceLock<OnUserPurge>,
    on_places_purge: std::sync::OnceLock<OnUserPurge>,
}

impl UserDataService {
    /// Creates a `UserDataService` rooted at `<config_dir>/userdata.db`. Does not create the
    /// database file on disk until an operation opens or writes to it.
    pub fn new(config_dir: &Path, clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            store: UserDataStore::new(config_dir),
            now_playing: NowPlayingRegistry::new(),
            clock,
            ann_caches: parking_lot::Mutex::new(HashMap::new()),
            leave_holds: std::sync::OnceLock::new(),
            on_user_purge: std::sync::OnceLock::new(),
            on_places_purge: std::sync::OnceLock::new(),
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.store.db_path()
    }

    pub fn live_store(&self) -> Option<Store> {
        self.store.live_store()
    }

    pub fn exists_or_open(&self) -> bool {
        self.store.exists_or_open()
    }

    pub fn now_playing(&self) -> &NowPlayingRegistry {
        &self.now_playing
    }

    /// The store itself, for Octo's own workers (the carry worker, `OwnLibraryApi`).
    pub fn store(&self) -> &UserDataStore {
        &self.store
    }

    pub fn annotation_version(&self, username: &str) -> AnnotationVersion {
        self.store.annotation_version(username)
    }

    /// Number of usernames currently tracked in the in-memory annotation version table.
    pub fn tracked_annotation_users_len(&self) -> usize {
        self.store.tracked_annotation_users_len()
    }

    pub fn playlist_version(&self) -> PlaylistVersion {
        self.store.playlist_version()
    }

    /// Moves `username`'s annotation version on after a write that went around the service
    /// (the carry worker writes through the raw store).
    pub fn annotation_changed(&self, username: &str) {
        self.store.annotation_changed(username);
    }

    /// Moves the playlist version on after a write that went around the service.
    pub fn playlists_changed(&self) {
        self.store.playlists_changed();
    }

    /// `username`'s annotations as one snapshot for `octo_ann`, read again only after one of
    /// that person's annotation rows changed. Another person's writes never evict it.
    pub async fn ann_cache(&self, username: &str) -> Result<Arc<rule_fns::AnnCache>, UserDataError> {
        Ok(self.ann_snapshot(username).await?.1)
    }

    /// [`UserDataService::ann_cache`] with the annotation version the snapshot was read at. The
    /// version is read before the rows, so the snapshot is never older than the version it
    /// carries; a write during the load moves the live version past it.
    pub async fn ann_snapshot(
        &self,
        username: &str,
    ) -> Result<(AnnotationVersion, Arc<rule_fns::AnnCache>), UserDataError> {
        const KEPT: usize = 16;
        let key = username.trim().to_ascii_lowercase();
        let version = self.store.annotation_version(username);
        if let Some((held, cache)) = self.ann_caches.lock().get(&key)
            && *held == version
        {
            return Ok((version, Arc::clone(cache)));
        }
        let mut cache = rule_fns::AnnCache::default();
        for (kind, row) in self.store.annotations_for_user(username).await? {
            let item = rule_fns::AnnRow {
                starred: row.starred,
                starred_utc: row.starred_utc,
                rating: i64::from(row.rating),
                play_count: row.play_count,
                last_played_utc: row.last_played_utc,
            };
            let items = match kind {
                ItemType::Song => &mut cache.songs,
                ItemType::Album => &mut cache.albums,
                ItemType::Artist => &mut cache.artists,
            };
            items.insert(row.item_id, item);
        }
        for (kind, item_id, rated_utc) in self.store.rated_times_for_user(username).await? {
            let times = match kind {
                ItemType::Song => &mut cache.rated_songs,
                ItemType::Album => &mut cache.rated_albums,
                ItemType::Artist => &mut cache.rated_artists,
            };
            times.insert(item_id, rated_utc);
        }
        let cache = Arc::new(cache);
        let mut caches = self.ann_caches.lock();
        if caches.len() >= KEPT && !caches.contains_key(&key) {
            caches.clear();
        }
        // Kept under the version read before the load: a write during the load moves the
        // version on, so the next call reads again.
        caches.insert(key, (version, Arc::clone(&cache)));
        Ok((version, cache))
    }

    pub fn now_utc(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    pub fn now_utc_str(&self) -> String {
        format_utc(self.clock.now())
    }

    /// Eagerly opens `userdata.db` (called on startup in both modes).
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

    /// Counts one play of a song, its album and each artist credited on it.
    pub async fn record_scrobble(
        &self,
        username: &str,
        song_id: &str,
        album_id: Option<&str>,
        artist_ids: &[String],
        played_utc: Option<&str>,
    ) -> Result<(), UserDataError> {
        let ts = played_utc
            .map(str::to_string)
            .unwrap_or_else(|| self.now_utc_str());
        self.store
            .record_scrobble(username, song_id, album_id, artist_ids, &ts)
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

    /// Creates a smart playlist from widened rules.
    pub async fn create_smart_playlist_rules(
        &self,
        owner: &str,
        name: &str,
        comment: &str,
        public: bool,
        rules: &crate::services::manage::rules::Rules,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .create_smart_playlist_rules(owner, name, comment, public, rules, &now)
            .await
    }

    /// Updates a smart playlist; `rules` replaces its widened rules when given.
    pub async fn update_smart_playlist_rules(
        &self,
        id: &str,
        name: Option<String>,
        comment: Option<String>,
        public: Option<bool>,
        rules: Option<&crate::services::manage::rules::Rules>,
    ) -> Result<PlaylistRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_smart_playlist_rules(id, name, comment, public, rules, &now)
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

    /// Applies one change to a person's Connect places (see [`UserDataStore::apply_place`]).
    pub async fn apply_place(
        &self,
        op: &crate::services::connect::PlaceOp,
        follow_play_queue: bool,
    ) -> Result<(), UserDataError> {
        self.store.apply_place(op, follow_play_queue).await
    }

    /// A person's stored Connect places.
    pub async fn places(
        &self,
        username: &str,
    ) -> Result<Vec<crate::services::connect::StoredPlace>, UserDataError> {
        self.store.places(username).await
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
        downloadable: Option<bool>,
    ) -> Result<ShareRecord, UserDataError> {
        let now = self.now_utc_str();
        self.store
            .update_share(id, caller, is_admin, description, expires_utc, downloadable, &now)
            .await
    }

    pub async fn delete_share(&self, id: &str, caller: &str, is_admin: bool) -> Result<(), UserDataError> {
        self.store.delete_share(id, caller, is_admin).await
    }

    /// Permanently removes all private records in `userdata.db` belonging to a deleted username.
    pub async fn purge_user(&self, username: &str) -> Result<(), UserDataError> {
        self.now_playing.clear_user(username);
        self.ann_caches
            .lock()
            .remove(&username.trim().to_ascii_lowercase());
        let held = self.wanted_holds_of(username).await?;
        if let Some(hook) = self.on_places_purge.get() {
            hook(username.trim());
        }
        self.store.purge_user(username).await?;
        if !held.is_empty()
            && let Some(leave) = self.leave_holds.get()
        {
            leave(username.trim(), &held);
        }
        if let Some(hook) = self.on_user_purge.get() {
            hook(username.trim());
        }
        Ok(())
    }

    /// Sets what leaves a removed person's album holds (once; later calls are ignored).
    pub fn set_leave_holds(&self, hook: LeaveHolds) {
        let _ = self.leave_holds.set(hook);
    }

    /// Sets a hook notified whenever an account is purged (once; later calls are ignored).
    pub fn set_on_user_purge(&self, hook: OnUserPurge) {
        let _ = self.on_user_purge.set(hook);
    }

    /// Sets what forgets a purged account's Connect places before its rows go (once; later
    /// calls are ignored).
    pub fn set_on_places_purge(&self, hook: OnUserPurge) {
        let _ = self.on_places_purge.set(hook);
    }

    /// The albums `username`'s release requests hold, read before their rows go. Only an open store
    /// is read: `userdata.db` opens at start in both modes, and a store never opened holds nothing.
    async fn wanted_holds_of(&self, username: &str) -> Result<Vec<(String, String)>, UserDataError> {
        let username = username.trim().to_string();
        let Some(store) = self.store.live_store() else {
            return Ok(Vec::new());
        };
        if username.is_empty() {
            return Ok(Vec::new());
        }
        Ok(store
            .read(move |conn| wanted_store::held_keys(conn, &username))
            .await?)
    }

    pub async fn increment_share_visit(&self, id: &str) -> Result<(), UserDataError> {
        self.store.increment_share_visit(id, &self.now_utc_str()).await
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

    pub async fn upsert_pending_annotation(
        &self,
        username: &str,
        ext_id: &str,
        starred: bool,
        rating: i32,
        play_count: i64,
        starred_utc: Option<&str>,
        last_played_utc: Option<&str>,
    ) -> Result<(), UserDataError> {
        let fallback_ts;
        let resolved_starred_utc = match starred_utc.map(str::trim).filter(|s| !s.is_empty()) {
            Some(ts) => Some(ts),
            None if starred => {
                fallback_ts = self.now_utc_str();
                Some(fallback_ts.as_str())
            }
            None => None,
        };
        self.store
            .upsert_pending_annotation(
                username,
                ext_id,
                starred,
                rating,
                play_count,
                resolved_starred_utc,
                last_played_utc,
            )
            .await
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

    pub async fn upsert_pending_source_aliases(
        &self,
        aliases: &[PendingSourceAliasRecord],
    ) -> Result<usize, UserDataError> {
        self.store.upsert_pending_source_aliases(aliases).await
    }

    pub async fn stage_source_dates(&self, dates: &[StagedSourceDates]) -> Result<usize, UserDataError> {
        self.store.stage_source_dates(dates).await
    }

    pub async fn list_bound_source_dates(&self) -> Result<Vec<(StagedSourceDates, String)>, UserDataError> {
        self.store.list_bound_source_dates().await
    }

    pub async fn clear_source_dates(&self, dates: &[StagedSourceDates]) -> Result<(), UserDataError> {
        self.store.clear_source_dates(dates).await
    }

    pub async fn list_unbound_source_aliases(&self) -> Result<Vec<PendingSourceAliasRecord>, UserDataError> {
        self.store.list_unbound_source_aliases().await
    }

    pub async fn rekey_migrated_entities(
        &self,
        bindings: &[(String, ItemType, String, String)],
        bound_utc: &str,
    ) -> Result<RekeyOutcome, UserDataError> {
        self.store.rekey_migrated_entities(bindings, bound_utc).await
    }
}
