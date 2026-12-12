use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use octo_core::fingerprint::name_check;
use octo_core::models::domain::{Album, Song};
use octo_core::settings::{LibraryAction, SettingsStore};

use super::library_action_policy::{LibraryActionPolicy, RunCaller};
use super::upgrade_queue::{UpgradeAsk, UpgradeQueue};
use super::upgrade_sources::UpgradeSources;
use super::{LibraryOwnership, OwnedCopy};
use crate::services::common::base_download_service::PersonOwned;
use crate::services::family::LibraryScope;
use crate::services::i_music_metadata_service::IMusicMetadataService;
use crate::services::outside_music::outside_saves;

/// What a person's own Navidrome sign-in said of an album they hearted.
pub enum PersonAlbum {
    /// Every song is in a library they can see, with the copy Navidrome listed for them.
    Whole(Album, Vec<(Song, OwnedCopy)>),
    /// Some songs are in a library they can see (by catalog external id, with each one's Navidrome
    /// id): the album chain fetches only the rest.
    Partly(PersonOwned),
    /// No song is there: the album chain fetches it all.
    Missing,
}

/// What an album heart's chain does before any source runs.
pub enum AlbumHeartCheck {
    /// Every song is already the person's: favorited, nothing downloads.
    Yours(Album, Vec<(Song, OwnedCopy)>),
    /// The chain fetches what is missing. When the person's own sign-in was asked, its walk leaves
    /// out exactly the songs it found (none for Missing) and skips nothing on the scan account's
    /// view; None is the walk as it always was.
    Fetch(Option<PersonOwned>),
    /// Only the person's own sign-in can say and it has not answered: nothing downloads, and the
    /// chain holds the heart for their next call when it is over.
    Held,
}

/// Album hearts where only the hearting person's own sign-in can say whether the album is theirs
/// (Navidrome mode with several music folders, or no scan sign-in). Without one, the library's own
/// check always stands.
#[async_trait]
pub trait PersonAlbums: Send + Sync {
    /// Whether only a person's own sign-in can say what is in their library now.
    async fn only_the_person_can_say(&self) -> bool;
    /// Keeps the answer `user`'s sign-in gave for their heart of the album, for its chain.
    fn note(&self, user: &str, provider: &str, album_id: &str, answer: PersonAlbum);
    /// The answer kept for the heart, taken once.
    fn take(&self, user: &str, provider: &str, album_id: &str) -> Option<PersonAlbum>;
    /// No answer: the heart waits for `user`'s next call, at the back of their line. `saved`: a
    /// saved heart's chain ran it. Called once that chain is over and its heart parked.
    fn hold(&self, user: &str, provider: &str, album_id: &str, saved: bool);
    /// `user`'s held hearts, oldest first: (provider, album id, saved).
    fn held_of(&self, user: &str) -> Vec<(String, String, bool)>;
    /// The heart is no longer held.
    fn release(&self, user: &str, provider: &str, album_id: &str);
    /// Clears all held hearts and cached answers for a deleted user.
    fn clear_user(&self, _user: &str) {}
}

/// Whether a hearted outside song, or every song of a hearted outside album, is already in the
/// library. Asked before a heart goes anywhere: a song you have is favorited, never downloaded
/// again, and never waits behind other downloads, a Soulseek outage, or a whole Lidarr album.
pub struct HeartOwnership {
    ownership: Arc<LibraryOwnership>,
    metadata: Arc<dyn IMusicMetadataService>,
    /// The Subsonic and library action settings, read at every use.
    settings: Arc<SettingsStore>,
    /// Optional: without them nothing is queued for Better quality.
    upgrades: Option<Arc<UpgradeQueue>>,
    sources: Option<Arc<UpgradeSources>>,
    /// Album hearts asked as their person; set once by Wanted's wiring.
    person: OnceLock<Arc<dyn PersonAlbums>>,
}

impl HeartOwnership {
    pub fn new(
        ownership: Arc<LibraryOwnership>,
        metadata: Arc<dyn IMusicMetadataService>,
        settings: Arc<SettingsStore>,
        upgrades: Option<Arc<UpgradeQueue>>,
        sources: Option<Arc<UpgradeSources>>,
    ) -> Self {
        HeartOwnership {
            ownership,
            metadata,
            settings,
            upgrades,
            sources,
            person: OnceLock::new(),
        }
    }

    /// Album hearts asked as their person, from now on.
    pub fn set_person_albums(&self, albums: Arc<dyn PersonAlbums>) {
        let _ = self.person.set(albums);
    }

    pub fn person_albums(&self) -> Option<&Arc<dyn PersonAlbums>> {
        self.person.get()
    }

    /// What an album heart's chain does first. Where only the person's own sign-in can say, the
    /// answer their call gave decides (every song there: theirs; else fetch); with none the chain
    /// holds the heart for their next call, never downloading blind. Elsewhere, or with nobody
    /// named, the library's own check stands ([`Self::find_whole_album`]).
    pub async fn check_album_heart(
        &self,
        provider: &str,
        album_id: &str,
        user: Option<&str>,
    ) -> AlbumHeartCheck {
        if !self.settings.current().subsonic.skip_owned_songs {
            return AlbumHeartCheck::Fetch(None);
        }
        if let (Some(person), Some(user)) = (self.person.get(), user.map(str::trim).filter(|u| !u.is_empty()))
            && person.only_the_person_can_say().await
        {
            return match person.take(user, provider, album_id) {
                Some(PersonAlbum::Whole(album, songs)) => AlbumHeartCheck::Yours(album, songs),
                Some(PersonAlbum::Partly(owned)) => AlbumHeartCheck::Fetch(Some(owned)),
                // Their own view stands for the walk too: nothing is skipped on the scan account's.
                Some(PersonAlbum::Missing) => AlbumHeartCheck::Fetch(Some(PersonOwned::default())),
                None => AlbumHeartCheck::Held,
            };
        }
        match self.find_whole_album(provider, album_id).await {
            Some((album, songs)) => AlbumHeartCheck::Yours(album, songs),
            None => AlbumHeartCheck::Fetch(None),
        }
    }

    /// The library's copy of the hearted song, or `None` when it is not there, the check is
    /// off, or the song cannot be told (then the heart downloads, as before).
    pub async fn find_song(&self, provider: &str, external_id: &str) -> Option<(Song, OwnedCopy)> {
        self.find_song_in(&LibraryScope::Shared, provider, external_id)
            .await
    }

    /// [`Self::find_song`] in one scope: the shared library (the owner's hearts), or the shared
    /// library and one member's own (that member's hearts). Another member's own songs never
    /// count, so a heart is never skipped for a song only they have.
    pub async fn find_song_in(
        &self,
        scope: &LibraryScope,
        provider: &str,
        external_id: &str,
    ) -> Option<(Song, OwnedCopy)> {
        if !self.settings.current().subsonic.skip_owned_songs {
            return None;
        }
        let song = self.metadata.get_song(provider, external_id).await?;
        let owned = self.ownership.find_song_in(scope, &song).await?;
        Some((song, owned))
    }

    /// The library's copy of the song found by R's ids (`recordings`, `isrcs`), searched by those
    /// of R's artist `names` written in another script than the song's own artist: a search by the
    /// song's own words never finds it. None when the check is off, no name is in another script,
    /// or none finds it.
    pub async fn find_by_ids_in(
        &self,
        scope: &LibraryScope,
        provider: &str,
        external_id: &str,
        names: &[String],
        recordings: &[String],
        isrcs: &[String],
    ) -> Option<(Song, OwnedCopy)> {
        if !self.settings.current().subsonic.skip_owned_songs {
            return None;
        }
        let song = self.metadata.get_song(provider, external_id).await?;
        let names = other_script_names(names, &song.artist);
        if names.is_empty() {
            return None;
        }
        let owned = self
            .ownership
            .find_by_ids_in(scope, &names, recordings, isrcs)
            .await?;
        Some((song, owned))
    }

    /// Forgets every library answer held, so the next question reads the library again.
    pub fn forget(&self) {
        self.ownership.forget();
    }

    /// The catalog this asks for songs and albums.
    pub fn metadata(&self) -> &Arc<dyn IMusicMetadataService> {
        &self.metadata
    }

    /// The hearted album and the library's copy of each of its songs, but only when every
    /// song is there; `None` otherwise, and the album heart goes on to fetch what is missing.
    pub async fn find_whole_album(
        &self,
        provider: &str,
        album_id: &str,
    ) -> Option<(Album, Vec<(Song, OwnedCopy)>)> {
        if !self.settings.current().subsonic.skip_owned_songs {
            return None;
        }
        let album = self.metadata.get_album(provider, album_id).await?;
        if album.songs.is_empty() {
            return None;
        }
        let mut found = Vec::with_capacity(album.songs.len());
        for song in &album.songs {
            // `song.Album ?? album.Title`: the song's own album, which is never null here.
            let owned = self.ownership.find_song_in(&LibraryScope::Shared, song).await?;
            found.push((song.clone(), owned));
        }
        Some((album, found))
    }

    /// Queue an owned lossy copy for Better quality, when a lossless source is set up and every
    /// gate of the action is open for the person who hearted it. True when it was queued.
    pub fn queue_upgrade_if_wanted(
        &self,
        owned: &OwnedCopy,
        song: &Song,
        requested_by: Option<&str>,
    ) -> bool {
        let (Some(navidrome_id), Some(upgrades)) = (&owned.navidrome_id, &self.upgrades) else {
            return false;
        };
        if owned.lossless || outside_saves(&self.settings.current()).is_err() {
            return false;
        }
        if self.sources.as_ref().is_some_and(|sources| !sources.ready()) {
            return false;
        }
        let policy = LibraryActionPolicy::for_run(
            &RunCaller::App {
                user: requested_by.map(str::to_string),
            },
            &self.settings.current().library_actions,
        );
        if !policy.acts_for_real(LibraryAction::BetterQuality) {
            return false;
        }
        upgrades.add(
            vec![UpgradeAsk {
                navidrome_id: navidrome_id.clone(),
                title: Some(song.title.clone()),
                artist: Some(song.artist.clone()),
                album: Some(song.album.clone()),
                suffix: Some(owned.suffix.clone()),
                attempt_key: None,
                pick: None,
            }],
            requested_by.unwrap_or_default(),
            "heart",
            None,
        );
        true
    }
}

/// Those of `names` written in other scripts than `artist`, each once.
pub(crate) fn other_script_names(names: &[String], artist: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for name in names {
        if !name_check::comparable(name, artist) && !found.contains(name) {
            found.push(name.clone());
        }
    }
    found
}

#[cfg(test)]
#[path = "heart_ownership_tests.rs"]
mod tests;
