//! The local library service trait.

use std::sync::Arc;

use async_trait::async_trait;
use octo_core::models::domain::Song;
use octo_core::models::subsonic::ScanStatus;

use super::LocalSongMapping;
use super::local_library_service::{KeptFile, KeptHeart, LoadState};
use super::scan_wait::ScanHold;
use crate::services::gate::{GateParts, PassSet, RootSignal, Unlocked, root_channel};
use crate::services::subsonic::navidrome_version::ServerInfo;

/// What [`ILocalLibraryService::parse_song_id`] answers: whether the id is external, its
/// provider and its external id.
pub type ParsedSongId = (bool, Option<String>, Option<String>);

/// What [`ILocalLibraryService::parse_external_id`] answers: whether the id is external, its
/// provider, its type ("song", "album" or "artist") and its external id.
pub type ParsedExternalId = (bool, Option<String>, Option<String>, Option<String>);

/// Interface for local music library management
#[async_trait]
pub trait ILocalLibraryService: Send + Sync {
    /// The open `library.db` store while Octo serves its own library; None otherwise.
    fn own_store(&self) -> Option<octo_store::Store> {
        None
    }

    /// The mappings of the songs whose names were looked up in their own language
    /// ([`LocalSongMapping::catalog_names`]), renamed or not. None while they are not read yet.
    fn mappings_in_their_own_language(&self) -> Vec<LocalSongMapping> {
        Vec::new()
    }

    /// The songs Octo filed under names of their own language that the catalog calls `title` by
    /// `artist`.
    fn filed_in_its_own_language(&self, artist: &str, title: &str) -> Vec<LocalSongMapping> {
        let song = octo_core::common::SongIdentity::match_key(artist, title);
        self.mappings_in_their_own_language()
            .into_iter()
            .filter(|filed| {
                filed.is_renamed()
                    && octo_core::common::SongIdentity::match_key(
                        filed.catalog_artist(),
                        filed.catalog_title(),
                    ) == song
            })
            .collect()
    }

    /// Checks if an external song already exists locally
    async fn get_local_path_for_external_song(
        &self,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String>;

    /// Checks if an external song already exists locally, skipping any mapping whose path matches
    /// `exclude_path` (e.g. a Lidarr offered import at the same path). Filters in-place in the
    /// real service without cloning every mapping and checks files off the async runtime thread.
    async fn get_local_path_for_external_song_excluding(
        &self,
        external_provider: &str,
        external_id: &str,
        exclude_path: Option<&str>,
    ) -> Option<String> {
        let Some(exclude_path) = exclude_path.filter(|p| !p.trim().is_empty()) else {
            return self
                .get_local_path_for_external_song(external_provider, external_id)
                .await;
        };
        let mut candidates: Vec<LocalSongMapping> = self
            .get_mappings()
            .await
            .into_iter()
            .filter(|mapping| {
                mapping.is_song(external_provider, external_id)
                    && !mapping.local_path.is_empty()
                    && !crate::services::lidarr::lidarr_heart_acquisition_service::same_path(
                        &mapping.local_path,
                        exclude_path,
                    )
            })
            .collect();
        candidates.sort_by_key(|mapping| std::cmp::Reverse(mapping.downloaded_at));
        tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .find(|mapping| std::fs::metadata(&mapping.local_path).is_ok_and(|m| m.is_file()))
                .map(|mapping| mapping.local_path)
        })
        .await
        .ok()
        .flatten()
    }

    /// The local file of an outside song for one person: a version kept for them (their own gate
    /// passed it, or it is the very audio they heard), else one kept for nobody in particular.
    /// None when only other people's versions are here. With no person, the most recently landed
    /// version. (By default, the song's one file.)
    async fn get_local_path_for_external_song_as(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String> {
        let _ = user;
        self.get_local_path_for_external_song(external_provider, external_id)
            .await
    }

    /// Registers a downloaded song in the local library. `Err` when the mappings file could not
    /// be written.
    async fn register_downloaded_song(&self, song: &Song, local_path: &str) -> anyhow::Result<()>;

    /// [`Self::register_downloaded_song`] for the hearts and plays whose own gate passed the file,
    /// with what they heard, so each person finds their own version of the song. (By default, the
    /// plain registration.)
    async fn register_downloaded_song_as(
        &self,
        song: &Song,
        local_path: &str,
        heart: Option<KeptHeart>,
    ) -> anyhow::Result<()> {
        let _ = heart;
        self.register_downloaded_song(song, local_path).await
    }

    /// Gets the mapping between external ID and local ID
    async fn get_local_id_for_external_song(
        &self,
        external_provider: &str,
        external_id: &str,
    ) -> Option<String>;

    /// Parses a song ID to determine if it is external or local
    fn parse_song_id(&self, song_id: &str) -> ParsedSongId;

    /// Parses an external ID to extract the provider, type and ID
    /// Format: ext-{provider}-{type}-{id} (e.g., ext-deezer-artist-259, ext-deezer-album-96126, ext-deezer-song-12345)
    /// Also supports legacy format: ext-{provider}-{id} (assumes song type)
    fn parse_external_id(&self, id: &str) -> ParsedExternalId;

    /// Every download Octo has a record of. The genre backfill uses this to scope a run to
    /// files Octo itself created, which is the only scope where rewriting a tag is rewriting
    /// our own output rather than someone's hand-curated rip.
    async fn get_mappings(&self) -> Vec<LocalSongMapping>;

    /// The kept file a play of the song would take for `user`: their own version first (a heart
    /// kept for them, or the audio they heard), then one kept for nobody, then the newest. From
    /// the mappings in memory; the disk is looked at (files that are gone left out, the size read)
    /// only with `check_disk`.
    fn kept_version(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        check_disk: bool,
    ) -> Option<KeptFile>;

    /// Gives the service a hook told, after the mappings' lock is let go, with the local paths
    /// whose mapping was set, removed, moved (old and new) or found missing. Once only; a service
    /// with no mappings of its own keeps none.
    fn on_mapping_paths(&self, hook: Arc<dyn Fn(&[String]) + Send + Sync>) {
        let _ = hook;
    }

    /// Whether the mapping-paths hook was given.
    #[cfg(test)]
    fn has_mapping_paths(&self) -> bool {
        false
    }

    /// The mapping whose tags match, or `None` when there is no match OR more than one.
    /// Ambiguity is a failure, not a coin flip: this feeds a delete, and picking arbitrarily
    /// between two candidates is how you delete the wrong one.
    async fn find_mapping_by_tags(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
    ) -> Option<LocalSongMapping>;

    /// The mapping whose tags match after skipping any mapping at `exclude_path`, or `None` when
    /// there is no match OR more than one. Preserves [`Self::find_mapping_by_tags`]'s unambiguous
    /// single-file rule while filtering inside the read lock and checking files off-thread.
    async fn find_mapping_by_tags_excluding(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        exclude_path: Option<&str>,
    ) -> Option<LocalSongMapping> {
        let Some(exclude_path) = exclude_path.filter(|p| !p.trim().is_empty()) else {
            return self.find_mapping_by_tags(artist, title, album).await;
        };
        let artist = artist.filter(|a| !octo_core::common::dotnet::is_blank(a))?;
        let title = title.filter(|t| !octo_core::common::dotnet::is_blank(t))?;
        let wanted = octo_core::common::SongIdentity::match_key(artist, title);
        let album_key = album
            .filter(|a| !octo_core::common::dotnet::is_blank(a))
            .map(octo_core::common::SongIdentity::key);
        let candidates: Vec<LocalSongMapping> = self
            .get_mappings()
            .await
            .into_iter()
            .filter(|mapping| {
                !mapping.local_path.is_empty()
                    && !crate::services::lidarr::lidarr_heart_acquisition_service::same_path(
                        &mapping.local_path,
                        exclude_path,
                    )
                    && octo_core::common::SongIdentity::match_key(&mapping.artist, &mapping.title) == wanted
                    && (album_key.is_none()
                        || octo_core::common::dotnet::is_blank(&mapping.album)
                        || album_key.as_deref()
                            == Some(octo_core::common::SongIdentity::key(&mapping.album).as_str()))
            })
            .collect();
        tokio::task::spawn_blocking(move || {
            let matches: Vec<LocalSongMapping> = candidates
                .into_iter()
                .filter(|mapping| std::fs::metadata(&mapping.local_path).is_ok_and(|m| m.is_file()))
                .take(2)
                .collect();
            if matches.len() == 1 {
                matches.into_iter().next()
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Drop the mapping for a path Octo no longer owns, so a re-acquire is not short-circuited by
    /// a file that has just been moved out of the library. Answers the mappings it dropped, so a
    /// song put back can have them again. `Err` when the mappings file could not be written.
    async fn forget_mapping(&self, local_path: &str) -> anyhow::Result<Vec<LocalSongMapping>>;

    /// Drops the one mapping saved under `key` (a [`LocalSongMapping::key`]), leaving every other
    /// mapping at its path alone. Whether there was one. (A no-op by default, for the test fakes;
    /// the real service writes it.)
    async fn forget_mapping_keyed(&self, _key: &str) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Puts back mappings a removal dropped, pointing at the song's path again. A song mapped
    /// anew since keeps its newer mapping. (A no-op by default, for the test fakes; the real
    /// service writes them.)
    async fn restore_mappings(
        &self,
        _mappings: &[LocalSongMapping],
        _local_path: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Triggers a Subsonic library scan. `force` bypasses the debounce. Needed when a caller
    /// must guarantee the scan actually runs, e.g. after each track of an album download so the
    /// album fills in progressively and the final tracks are never left stranded by a
    /// swallowed trigger.
    async fn trigger_library_scan(&self, force: bool) -> bool;

    /// Starts a scan of one Navidrome library. A call is never dropped: one made while that
    /// library's last scan is still recent is folded into one more scan, which starts once the
    /// wait is over. (By default, a forced scan of everything.)
    async fn trigger_library_scan_of(&self, _library_id: i64) -> bool {
        self.trigger_library_scan(true).await
    }

    /// Gets the current scan status
    async fn get_scan_status(&self) -> Option<ScanStatus>;

    /// Point every mapping at or inside `old_path` at where it is now, after the library tidy
    /// moved it. Answers how many mappings followed.
    async fn update_local_path(&self, old_path: &str, new_path: &str) -> anyhow::Result<usize> {
        let _ = (old_path, new_path);
        Ok(0)
    }

    /// [`Self::update_local_path`] for each `(old, new)` in order, so `a` to `b` then `b` to `c`
    /// ends at `c`. Answers how many mappings followed, each move counted on its own. By default
    /// one move at a time; a service that saves its mappings saves them once for the batch.
    async fn update_local_paths(&self, moves: &[(String, String)]) -> anyhow::Result<usize> {
        let mut moved = 0;
        for (old_path, new_path) in moves {
            moved += self.update_local_path(old_path, new_path).await?;
        }
        Ok(moved)
    }

    /// Starts a scan now, past any hold on Octo's own triggers: the scan the holder itself needs.
    async fn start_scan(&self) -> bool {
        self.trigger_library_scan(true).await
    }

    /// The hold on Octo's own scan triggers, when this library has one.
    fn scan_hold(&self) -> Option<ScanHold> {
        None
    }

    /// Which server answers a ping: its type and version. None when nothing answered.
    async fn get_server_info(&self) -> Option<ServerInfo> {
        None
    }

    /// Cross-root signal reporting whether the mappings file is loading, loaded, or failed.
    /// Test fakes default to a born-`Loaded` signal so outer loops never stall on them.
    fn loaded_signal(&self) -> RootSignal<LoadState> {
        let (_send, signal) = root_channel(LoadState::Loaded);
        signal
    }

    /// Waits holding no gated locks until the mappings leave `LoadState::Loading`.
    /// When the load failed, triggers one single-flight background reload and returns
    /// `LoadState::Failed` immediately without waiting for that reload.
    async fn await_loaded(&self, unlocked: &mut Unlocked) -> LoadState {
        let signal = self.loaded_signal();
        let state = signal
            .wait_for(unlocked, |state| *state != LoadState::Loading)
            .await
            .unwrap_or_else(|_| signal.current());
        if state == LoadState::Failed {
            self.trigger_reload();
        }
        state
    }

    /// Attaches the placement gate bundle and starts the initial mappings load in its own outer
    /// loop. No-op for services without a mappings file.
    fn start_initial_load(&self, _gate: GateParts) {}

    /// Starts one background reload when the mappings are in `LoadState::Failed` and no reload is
    /// already running. No-op for services without a mappings file.
    fn trigger_reload(&self) {}

    /// [`Self::register_downloaded_song_as`] routing the mappings save through `passes`.
    async fn register_downloaded_song_with_pass(
        &self,
        song: &Song,
        local_path: &str,
        heart: Option<KeptHeart>,
        _passes: &PassSet,
    ) -> anyhow::Result<()> {
        self.register_downloaded_song_as(song, local_path, heart).await
    }

    /// [`Self::forget_mapping`] routing the mappings save through `passes`.
    async fn forget_mapping_with_pass(
        &self,
        local_path: &str,
        _passes: &PassSet,
    ) -> anyhow::Result<Vec<LocalSongMapping>> {
        self.forget_mapping(local_path).await
    }

    /// [`Self::forget_mapping_keyed`] routing the mappings save through `passes`.
    async fn forget_mapping_keyed_with_pass(&self, key: &str, _passes: &PassSet) -> anyhow::Result<bool> {
        self.forget_mapping_keyed(key).await
    }

    /// [`Self::restore_mappings`] routing existence stats and the mappings save through `passes`.
    async fn restore_mappings_with_pass(
        &self,
        mappings: &[LocalSongMapping],
        local_path: &str,
        _passes: &PassSet,
    ) -> anyhow::Result<()> {
        self.restore_mappings(mappings, local_path).await
    }

    /// [`Self::update_local_path`] routing the mappings save through `passes`.
    async fn update_local_path_with_pass(
        &self,
        old_path: &str,
        new_path: &str,
        passes: &PassSet,
    ) -> anyhow::Result<usize> {
        self.update_local_paths_with_pass(&[(old_path.to_string(), new_path.to_string())], passes)
            .await
    }

    /// [`Self::update_local_paths`] routing the mappings save through `passes`.
    async fn update_local_paths_with_pass(
        &self,
        moves: &[(String, String)],
        _passes: &PassSet,
    ) -> anyhow::Result<usize> {
        self.update_local_paths(moves).await
    }

    /// [`Self::find_mapping_by_tags`] routing candidate existence stats through `passes`.
    async fn find_mapping_by_tags_with_pass(
        &self,
        artist: Option<&str>,
        title: Option<&str>,
        album: Option<&str>,
        _passes: &PassSet,
    ) -> anyhow::Result<Option<LocalSongMapping>> {
        Ok(self.find_mapping_by_tags(artist, title, album).await)
    }

    /// [`Self::get_local_path_for_external_song_as`] routing file existence stats through `passes`.
    async fn get_local_path_for_external_song_with_pass(
        &self,
        user: Option<&str>,
        external_provider: &str,
        external_id: &str,
        _passes: &PassSet,
    ) -> anyhow::Result<Option<String>> {
        Ok(self
            .get_local_path_for_external_song_as(user, external_provider, external_id)
            .await)
    }
}
