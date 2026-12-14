//! `lidarr-albums.json`: the hearts Octo handed to Lidarr while hearted albums are left to it
//! (`Lidarr:KeepsAlbums`), each from the moment it is handed over until its music is in the
//! library and it is a favorite of everyone who asked. A record is on disk before Lidarr is asked
//! for anything, so a restart goes on where it was and nobody's heart is lost or asked twice.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use octo_core::common::Clock;
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::json::datetime;
use octo_core::models::domain::{Album, Song};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::services::family::store_file;
use crate::services::state_file;

/// The words the store's messages name it by.
const AREA: &str = "Albums handed to Lidarr";

/// What was hearted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeptKind {
    #[default]
    Album,
    /// One song: Lidarr gets the album it is on.
    Song,
}

/// How far a handed heart is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeptStep {
    /// Lidarr has not been asked to search yet.
    #[default]
    Asking,
    /// Lidarr was asked, and the files are not there yet.
    Waiting,
    /// Lidarr has the files; the favorites are still owed.
    Landed,
    /// Nobody wants it any more: the monitoring Octo turned on is still to be turned off.
    Leaving,
}

/// One person a handed heart is for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptPerson {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub user: String,
    /// The music becomes a favorite of theirs once it is in the library.
    pub favorite: bool,
}

/// A song of the hearted album, or the hearted song itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptSong {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<i32>,
}

impl KeptSong {
    pub fn of(song: &Song, provider: &str) -> Option<KeptSong> {
        let external_id = song.external_id.clone().filter(|id| !id.is_empty())?;
        Some(KeptSong {
            provider: song
                .external_provider
                .clone()
                .filter(|known| !known.is_empty())
                .unwrap_or_else(|| provider.to_string()),
            external_id,
            artist: song.artist.clone(),
            title: song.title.clone(),
            track: song.track,
        })
    }
}

/// A file Lidarr brought, in Octo's paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptFile {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub path: String,
}

/// One heart handed to Lidarr.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct KeptAlbum {
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub provider: String,
    /// The hearted album's id, or the hearted song's.
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub external_id: String,
    pub kind: KeptKind,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub artist: String,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub songs: Vec<KeptSong>,
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub people: Vec<KeptPerson>,
    /// Nobody hearted it: a play asked for it, so it has no row of its own.
    pub quiet: bool,
    /// The album's MusicBrainz release group, once Octo knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreign_album_id: Option<String>,
    /// The album in Lidarr; 0 until Lidarr has it.
    pub lidarr_album_id: i32,
    /// Which Lidarr the id is of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lidarr_url: Option<String>,
    /// Octo turned the album's monitoring on.
    pub monitored_by_octo: bool,
    /// The track files the album had when it was handed over; None until they were read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_before: Option<Vec<i32>>,
    pub step: KeptStep,
    #[serde(with = "datetime::utc")]
    pub asked_at: DateTime<Utc>,
    /// When Lidarr was last asked to search, how often it was, and that search's command.
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    pub searched_at: Option<DateTime<Utc>>,
    pub searches: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_command: Option<i32>,
    /// How many times Lidarr had grabbed the album when it was last asked to search.
    pub grabs_before: i32,
    /// The files Lidarr brought, once it did, and when.
    #[serde(deserialize_with = "state_file::null_as_default")]
    pub files: Vec<KeptFile>,
    #[serde(with = "datetime::utc_option", skip_serializing_if = "Option::is_none")]
    pub landed_at: Option<DateTime<Utc>>,
    /// A landed song as the library knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_song: Option<String>,
}

impl KeptAlbum {
    pub fn key(&self) -> String {
        let kind = match self.kind {
            KeptKind::Album => "album",
            KeptKind::Song => "song",
        };
        format!(
            "{kind}:{}:{}",
            self.provider.trim().to_lowercase(),
            self.external_id
        )
    }

    /// Whether the heart is on this very song or album.
    pub fn is_heart(&self, provider: &str, external_id: &str) -> bool {
        eq_ignore_case(&self.provider, provider.trim()) && self.external_id == external_id
    }

    /// Whether the music is here and still to become a favorite of `user`'s.
    pub fn owes(&self, user: &str) -> bool {
        self.step == KeptStep::Landed
            && self
                .people
                .iter()
                .any(|person| person.favorite && eq_ignore_case(&person.user, user.trim()))
    }

    pub fn users(&self) -> Vec<String> {
        self.people.iter().map(|person| person.user.clone()).collect()
    }

    pub fn is_for(&self, user: &str) -> bool {
        self.people
            .iter()
            .any(|person| eq_ignore_case(&person.user, user.trim()))
    }

    /// The heart still waits for Lidarr's files.
    pub fn open(&self) -> bool {
        matches!(self.step, KeptStep::Asking | KeptStep::Waiting)
    }

    /// The hearted music's song `external_id` of `provider`.
    pub fn song(&self, provider: &str, external_id: &str) -> Option<&KeptSong> {
        self.songs
            .iter()
            .find(|song| eq_ignore_case(&song.provider, provider) && song.external_id == external_id)
    }

    /// The hearted music as the album Lidarr's tracks are matched against.
    pub fn album(&self) -> Album {
        Album {
            title: self.title.clone(),
            artist: self.artist.clone(),
            year: self.year,
            songs: self
                .songs
                .iter()
                .map(|song| Song {
                    title: song.title.clone(),
                    artist: song.artist.clone(),
                    album: self.title.clone(),
                    track: song.track,
                    external_provider: Some(song.provider.clone()),
                    external_id: Some(song.external_id.clone()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// Another heart of the same music: its people join, and one who wanted it a favorite before
    /// still does.
    fn join(&mut self, other: KeptAlbum) {
        for person in other.people {
            match self
                .people
                .iter_mut()
                .find(|known| eq_ignore_case(&known.user, &person.user))
            {
                Some(known) => known.favorite |= person.favorite,
                None => self.people.push(person),
            }
        }
        self.quiet &= other.quiet;
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct KeptFileOnDisk {
    #[serde(deserialize_with = "state_file::null_as_default")]
    albums: Vec<KeptAlbum>,
    /// Lidarr's artist folders in Octo's paths, each with its artist, as last read.
    #[serde(deserialize_with = "state_file::null_as_default")]
    folders: BTreeMap<String, i32>,
}

/// The hearts handed to Lidarr.
pub struct LidarrKeptAlbums {
    path: Option<PathBuf>,
    state: Mutex<KeptFileOnDisk>,
    /// Held by a write of the file, so writes go out in order.
    saving: Mutex<()>,
    clock: Clock,
}

impl LidarrKeptAlbums {
    /// The store kept at `path` (loaded now), or in memory only without one.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_clock(path, Clock::system())
    }

    pub fn with_clock(path: Option<PathBuf>, clock: Clock) -> Self {
        let path = path.filter(|path| !path.as_os_str().is_empty());
        let (mut file, _) = store_file::load_in::<KeptFileOnDisk>(path.as_deref(), AREA);
        file.albums.retain(|album| !album.external_id.is_empty());
        LidarrKeptAlbums {
            path,
            state: Mutex::new(file),
            saving: Mutex::new(()),
            clock,
        }
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// Lidarr's artist folders as last saved.
    pub fn folders(&self) -> HashMap<String, i32> {
        self.state.lock().folders.clone().into_iter().collect()
    }

    /// Saves Lidarr's artist folders when they changed.
    pub fn set_folders(&self, folders: &HashMap<String, i32>) {
        let folders: BTreeMap<String, i32> = folders.iter().map(|(k, v)| (k.clone(), *v)).collect();
        {
            let mut state = self.state.lock();
            if state.folders == folders {
                return;
            }
            state.folders = folders;
        }
        let _ = self.save();
    }

    /// Every handed heart, oldest first.
    pub fn all(&self) -> Vec<KeptAlbum> {
        self.state.lock().albums.clone()
    }

    pub fn get(&self, key: &str) -> Option<KeptAlbum> {
        self.state.lock().albums.iter().find(|a| a.key() == key).cloned()
    }

    /// Whether any handed heart passes `check`.
    pub fn any(&self, check: impl Fn(&KeptAlbum) -> bool) -> bool {
        self.state.lock().albums.iter().any(check)
    }

    /// Keeps `album`, or adds its people to the heart of the same music that still waits. Err when
    /// it could not be saved: nothing is kept then.
    pub fn hand_over(&self, mut album: KeptAlbum) -> Result<KeptAlbum, String> {
        let key = album.key();
        let before;
        let kept = {
            let mut state = self.state.lock();
            before = state.albums.iter().find(|known| known.key() == key).cloned();
            album.asked_at = self.clock.now();
            match state
                .albums
                .iter_mut()
                .find(|known| known.key() == key && known.open())
            {
                Some(known) => {
                    known.join(album);
                    known.clone()
                }
                None => {
                    album.monitored_by_octo = before.as_ref().is_some_and(|left| left.monitored_by_octo);
                    state.albums.retain(|known| known.key() != key);
                    state.albums.push(album.clone());
                    album
                }
            }
        };
        if let Err(e) = self.save() {
            self.put_back(&key, before);
            return Err(e);
        }
        Ok(kept)
    }

    fn put_back(&self, key: &str, before: Option<KeptAlbum>) {
        let mut state = self.state.lock();
        match (state.albums.iter().position(|known| known.key() == key), before) {
            (Some(at), Some(before)) => state.albums[at] = before,
            (Some(at), None) => {
                state.albums.remove(at);
            }
            (None, _) => {}
        }
    }

    /// Changes the heart `key` and saves it. None when it is gone; Err when it could not be saved,
    /// and the heart is as it was.
    pub fn change(
        &self,
        key: &str,
        change: impl FnOnce(&mut KeptAlbum),
    ) -> Result<Option<KeptAlbum>, String> {
        let (before, changed) = {
            let mut state = self.state.lock();
            let Some(album) = state.albums.iter_mut().find(|album| album.key() == key) else {
                return Ok(None);
            };
            let before = album.clone();
            change(album);
            if *album == before {
                return Ok(Some(before));
            }
            (before, album.clone())
        };
        if let Err(e) = self.save() {
            self.put_back(key, Some(before));
            return Err(e);
        }
        Ok(Some(changed))
    }

    pub fn remove(&self, key: &str) {
        let removed = {
            let mut state = self.state.lock();
            let before = state.albums.len();
            state.albums.retain(|album| album.key() != key);
            before != state.albums.len()
        };
        if removed {
            let _ = self.save();
        }
    }

    /// Takes `user` off their heart of this song or album. The heart as it stands then, None when
    /// they had none. With the last person on it gone the record goes too, or stays as
    /// [`KeptStep::Leaving`] while Octo still has the album's monitoring to turn off.
    pub fn leave(&self, provider: &str, external_id: &str, user: &str) -> Option<KeptAlbum> {
        let left = {
            let mut state = self.state.lock();
            let at = state
                .albums
                .iter()
                .position(|album| album.is_heart(provider, external_id) && album.is_for(user))?;
            let album = &mut state.albums[at];
            album
                .people
                .retain(|person| !eq_ignore_case(&person.user, user.trim()));
            let left = album.clone();
            if left.people.is_empty() {
                if left.open() && left.monitored_by_octo {
                    album.step = KeptStep::Leaving;
                } else {
                    state.albums.remove(at);
                }
            }
            left
        };
        let _ = self.save();
        Some(left)
    }

    fn save(&self) -> Result<(), String> {
        store_file::try_save_with(self.path.as_deref(), &self.saving, AREA, || {
            self.state.lock().clone()
        })
        .map_err(|e| e.to_string())
    }
}
