//! Files a new library song under its names in its own language, when the setting asks for it and
//! those names are known (`crate::services::metadata::own_names`).
//!
//! One album is one album: how its songs are named is settled once, by the first of them, and the
//! rest follow. An album the library already holds under the catalog's names keeps them, and so
//! does an artist, so a new song never starts a second artist beside the one that is there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use octo_core::common::own_names::{CatalogNames, KnownArtist, in_another_script, renamed_credit};
use octo_core::common::{SongIdentity, dotnet};
use octo_core::models::domain::Song;
use octo_core::models::domain::song::PinnedFrom;
use octo_core::tagging::AlbumTagContext;
use octo_media::audio::Loudness;
use parking_lot::Mutex;
use tokio::time::Instant;
use tracing::info;

use super::tagging::{join_album, pin_to_sibling, take_disc_count};
use super::{BaseDownloadService, RequestedIdentity};
use crate::services::common::acquisition_tracker::acquisition_event_kinds;
use crate::services::library::album_ownership::LibraryAlbumIndex;
use crate::services::local::LocalSongMapping;
use crate::services::metadata::own_names::{LookedUp, NamesAsk, OwnNames};

/// How the songs of one album are named.
#[derive(Debug, Clone, PartialEq)]
enum AlbumNaming {
    /// As the catalog names them.
    Catalog,
    /// In their own language: the album's name there when it has another, and who it is by.
    Own {
        album: Option<String>,
        artists: Vec<KnownArtist>,
    },
}

/// How the albums being fetched now are named, until their first song is in the mappings.
#[derive(Default)]
pub(super) struct AlbumNamings {
    settled: Mutex<HashMap<String, (Instant, AlbumNaming)>>,
}

impl AlbumNamings {
    const KEPT_FOR: Duration = Duration::from_secs(60 * 60);
    const KEPT: usize = 512;

    fn of(&self, album: &str) -> Option<AlbumNaming> {
        self.settled
            .lock()
            .get(album)
            .filter(|(at, _)| at.elapsed() < Self::KEPT_FOR)
            .map(|(_, naming)| naming.clone())
    }

    /// The naming the album has: the first one settled for it.
    fn settle(&self, album: String, naming: AlbumNaming) -> AlbumNaming {
        let mut settled = self.settled.lock();
        settled.retain(|_, (at, _)| at.elapsed() < Self::KEPT_FOR);
        if settled.len() >= Self::KEPT
            && !settled.contains_key(&album)
            && let Some(oldest) = settled
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(album, _)| album.clone())
        {
            settled.remove(&oldest);
        }
        settled
            .entry(album)
            .or_insert_with(|| (Instant::now(), naming))
            .1
            .clone()
    }
}

/// What is known of how artists are named: by the music database, by the songs Octo filed before,
/// and by the library.
struct ArtistNames<'a> {
    known: Vec<KnownArtist>,
    filed: &'a [LocalSongMapping],
    library: Option<Arc<LibraryAlbumIndex>>,
}

impl ArtistNames<'_> {
    fn known(&self, name: &str) -> Option<&KnownArtist> {
        self.known.iter().find(|artist| artist.goes_by(name))
    }

    /// The name an artist's new songs go under when it is not the catalog's `name`: the one in
    /// their own script the library or an earlier download has, else none while the library files
    /// them as `name`, else their own.
    fn own_name(&self, name: &str) -> Option<String> {
        let known = self.known(name);
        let files = |name: &str| {
            self.library
                .as_ref()
                .is_some_and(|index| index.files_artist(name))
        };
        if let Some(artist) = known
            && let Some(own) = artist.own_name()
            && let Some(theirs) = std::iter::once(own)
                .chain(artist.own_spellings())
                .find(|spelling| files(spelling))
        {
            return Some(theirs.to_string());
        }
        if let Some(earlier) = self.filed_as(name)
            && known.is_none_or(|artist| {
                artist.goes_by(&earlier) || artist.home().is_some_and(|home| home.writes(&earlier))
            })
        {
            return Some(earlier);
        }
        if files(name) {
            return None;
        }
        known.and_then(KnownArtist::own_name).map(str::to_string)
    }

    fn filed_as(&self, name: &str) -> Option<String> {
        let key = SongIdentity::key(name);
        self.filed.iter().find_map(|song| {
            let names = song.catalog_names.as_ref()?;
            if !names.artist.is_empty() && SongIdentity::key(&names.artist) == key {
                return Some(song.artist.clone());
            }
            if !names.album_artist.is_empty() && SongIdentity::key(&names.album_artist) == key {
                return song.layout.as_ref()?.album_artist.clone();
            }
            None
        })
    }

    fn credit(&self, credit: &str) -> Option<String> {
        renamed_credit(credit, |name| self.own_name(name))
    }

    /// What the credit is sorted by: one artist's name in Latin letters, else the catalog's.
    fn sort_name(&self, credit: &str) -> String {
        self.known(credit)
            .map(|artist| artist.sort_name.clone())
            .filter(|name| !name.is_empty() && !in_another_script(name))
            .unwrap_or_else(|| credit.to_string())
    }
}

/// What an album being fetched is told from every other by: its artist and its name.
fn album_key(song: &Song) -> Option<String> {
    let album = SongIdentity::key(&song.album);
    (!album.is_empty()).then(|| format!("{}|{album}", SongIdentity::key(album_artist_of(song))))
}

fn album_artist_of(song: &Song) -> &str {
    song.album_artist
        .as_deref()
        .filter(|name| !dotnet::is_blank(name))
        .unwrap_or(&song.artist)
}

/// How an earlier download of this album was named, when its names were looked up then.
fn filed_naming(album: &str, filed: &[LocalSongMapping]) -> Option<AlbumNaming> {
    let of_this_album = |song: &&LocalSongMapping| {
        let by = song
            .catalog_names
            .as_ref()
            .map(|names| names.album_artist.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| song.layout.as_ref()?.album_artist.as_deref())
            .filter(|name| !dotnet::is_blank(name))
            .unwrap_or_else(|| song.catalog_artist());
        format!(
            "{}|{}",
            SongIdentity::key(by),
            SongIdentity::key(song.catalog_album())
        ) == album
    };
    let song = filed.iter().find(of_this_album)?;
    let renamed = song
        .catalog_names
        .as_ref()
        .is_some_and(|names| !names.album.is_empty());
    Some(AlbumNaming::Own {
        album: renamed.then(|| song.album.clone()),
        artists: Vec::new(),
    })
}

impl BaseDownloadService {
    /// How long a landed song waits for its names.
    pub(super) const NAMES_WAIT: Duration = Duration::from_secs(12);

    /// Asks for the song's names while its file is still on the way.
    pub(super) fn start_own_names(&self, song: &Song) {
        if !self.settings.current().metadata.own_language_names {
            return;
        }
        let has_lookup_hint = song.isrc.is_some()
            || song.music_brainz_recording_id.is_some()
            || (in_another_script(&song.title) && !in_another_script(&song.artist));
        if !has_lookup_hint {
            return;
        }
        if let Some(lookup) = self.services.own_names.clone() {
            let ask = self.names_ask(song);
            tokio::spawn(async move {
                lookup.look_up(ask).await;
            });
        }
    }

    fn names_ask(&self, song: &Song) -> NamesAsk {
        let album_ids = song
            .external_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| self.backend.listed_album_ids(id, &song.album))
            .unwrap_or_default();
        NamesAsk {
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            isrc: song.isrc.clone().filter(|isrc| !dotnet::is_blank(isrc)),
            seconds: song.duration.filter(|seconds| *seconds > 0),
            recording_id: song
                .music_brainz_recording_id
                .clone()
                .filter(|id| !dotnet::is_blank(id)),
            album_ids,
        }
    }

    async fn names_of(&self, song: &Song) -> LookedUp {
        let Some(lookup) = &self.services.own_names else {
            return LookedUp::NoAnswer;
        };
        let wait = *self.names_wait.lock();
        tokio::time::timeout(wait, lookup.look_up(self.names_ask(song)))
            .await
            .unwrap_or(LookedUp::NoAnswer)
    }

    /// Gives a new library song its names in its own language, and joins it to the album the
    /// library has under them. `joined` says it already joined one under the catalog's names,
    /// which then keeps those. Called last of identifying: everything before it asks catalogs.
    pub(super) async fn name_in_its_own_language(
        &self,
        song: &mut Song,
        requested: &RequestedIdentity,
        file_path: &str,
        walk: Option<&AlbumTagContext<Loudness>>,
        joined: bool,
    ) {
        let settings = self.settings.current().metadata.clone();
        let on = settings.own_language_names;
        let Some(placing) = requested.placing.get().filter(|placing| placing.library_route) else {
            return;
        };
        if settings.tag_rehearsal {
            return;
        }
        let filed = self.local_library.mappings_in_their_own_language();
        let album = album_key(song);
        let before = album.as_deref().and_then(|album| {
            self.album_namings
                .of(album)
                .filter(|naming| on || *naming != AlbumNaming::Catalog)
                .or_else(|| filed_naming(album, &filed))
        });
        let wanted = match &before {
            Some(naming) => *naming != AlbumNaming::Catalog,
            None => on,
        };
        if !wanted {
            return;
        }
        if before.is_none() && joined {
            if let Some(album) = album {
                self.album_namings.settle(album, AlbumNaming::Catalog);
            }
            return;
        }

        let (names, answered) = match self.names_of(song).await {
            LookedUp::Answered(names) => (names, true),
            LookedUp::NoAnswer => (OwnNames::default(), false),
        };
        if !answered {
            self.log_song_step(
                song,
                acquisition_event_kinds::TAGS,
                "Kept the names it was found under",
                Some("What it is called in its own language could not be looked up in time"),
            );
        }
        let from_elsewhere = names.artists.iter().any(|artist| artist.home().is_some());
        let naming = match before {
            Some(naming) => naming,
            None if answered && from_elsewhere => AlbumNaming::Own {
                album: names.album.clone(),
                artists: names.artists.clone(),
            },
            None => AlbumNaming::Catalog,
        };
        let naming = match album {
            Some(album) => self.album_namings.settle(album, naming),
            None => naming,
        };
        let AlbumNaming::Own {
            album: own_album,
            artists,
        } = naming
        else {
            return;
        };
        let artists = ArtistNames {
            known: names.artists.into_iter().chain(artists).collect(),
            filed: &filed,
            library: self.library_now(&placing.scope),
        };
        let was = rename(song, names.title, own_album, &artists);
        if !was.changed_any() {
            return;
        }
        let listed = song.as_the_catalog_names_it();
        let detail = format!("It was found as {} by {}", listed.title, listed.artist);
        info!(
            "Filed as '{} - {}' ({}): {detail}",
            song.artist, song.title, song.album
        );
        self.log_song_step(
            song,
            acquisition_event_kinds::TAGS,
            "Named in its own language",
            Some(&detail),
        );
        if was.album.is_empty() && was.artist.is_empty() && was.album_artist.is_empty() {
            return;
        }
        self.join_under_its_own_name(song, requested, file_path, walk);
    }

    /// Joins the song to the album the library holds under its names in its own language.
    fn join_under_its_own_name(
        &self,
        song: &mut Song,
        requested: &RequestedIdentity,
        file_path: &str,
        walk: Option<&AlbumTagContext<Loudness>>,
    ) {
        let (sibling, from_library) = match self.album_sibling(song, requested, file_path) {
            Some(folder) => (folder, false),
            None => match self.library_sibling(song, requested, walk) {
                Some(library) => (library, true),
                None => return,
            },
        };
        let notes_before = song.tag_plan.as_deref().map_or(0, |plan| plan.notes.len());
        if from_library && song.library_pin.is_none() {
            song.library_pin = Some(Box::new(PinnedFrom::of(song)));
        }
        join_album(song, &sibling);
        take_disc_count(song, &sibling);
        if walk.is_none() && song.tag_plan.is_some() {
            pin_to_sibling(song, &sibling);
        }
        let notes = song
            .tag_plan
            .as_deref()
            .and_then(|plan| plan.notes.get(notes_before..))
            .unwrap_or_default()
            .to_vec();
        if from_library && let Some(pin) = song.library_pin.as_deref_mut() {
            pin.notes.extend(notes);
        }
    }
}

/// Puts the names on the song and keeps the catalog's beside them. Answers what they were; the
/// names that stay as they are are blank in it.
fn rename(
    song: &mut Song,
    title: Option<String>,
    album: Option<String>,
    artists: &ArtistNames<'_>,
) -> CatalogNames {
    let mut was = CatalogNames::default();
    if let Some(title) = title.filter(|title| *title != song.title) {
        was.title = std::mem::replace(&mut song.title, title);
    }
    if let Some(album) = album.filter(|album| *album != song.album) {
        was.album = std::mem::replace(&mut song.album, album);
    }
    if let Some(artist) = artists.credit(&song.artist) {
        was.artist_sort = artists.sort_name(&song.artist);
        was.artist = std::mem::replace(&mut song.artist, artist);
    }
    if let Some(album_artist) = &song.album_artist
        && let Some(own) = artists.credit(album_artist)
    {
        was.album_artist_sort = artists.sort_name(album_artist);
        was.album_artist = album_artist.clone();
        song.album_artist = Some(own);
    }
    if let Some(primary) = &song.primary_artist
        && let Some(own) = artists.credit(primary)
    {
        song.primary_artist = Some(own);
    }
    for artist in &mut song.artists {
        if let Some(own) = artists.credit(artist) {
            *artist = own;
        }
    }
    if let Some(pin) = song.library_pin.as_deref_mut() {
        if !was.album.is_empty() {
            pin.album = song.album.clone();
        }
        if !was.album_artist.is_empty() {
            pin.album_artist = song.album_artist.clone();
        }
    }
    if was.changed_any() {
        song.catalog_names = Some(Box::new(was.clone()));
    }
    was
}

#[cfg(test)]
#[path = "own_language_tests.rs"]
mod tests;
