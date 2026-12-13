//! The likes an import brings: the songs of someone's own Liked Songs, and the albums and artists
//! saved beside them, become favorites once the library has them.
//!
//! A like only ever goes on music that is in the library. It never asks for a download: that
//! stays the list's own "Get missing songs". Each like is given once and remembered in
//! `imports-likes.json`, so one taken back in Octo stays taken back however often the list is
//! imported, and music that was a favorite already keeps its day.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Read};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::dotnet::to_lower_invariant;
use octo_core::common::song_identity::SongIdentity;
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use super::import_file_reader::ImportFileReader;
use super::{ImportList, ImportTrack};
use crate::services::state_file::null_as_default;
use crate::services::user_data::format_utc;
use crate::services::user_data::utc::utc_moment;

/// What the file holding a Spotify library is called, alone or in the zip.
const SPOTIFY_LIBRARY: &str = "yourlibrary.json";
/// Saved albums and artists one person may have waiting.
const MOST_WAITING: usize = 20_000;
/// How many likes are given between two writes of the file.
const SAVED_EVERY: usize = 100;
/// How soon to look again after the library or its server could not answer.
const LOOK_AGAIN_SOON: TimeDelta = TimeDelta::minutes(5);
/// How often to look for music that came in some other way than through Octo.
const LOOK_AGAIN: TimeDelta = TimeDelta::days(1);

/// An album someone saved, as its service names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SavedAlbum {
    #[serde(deserialize_with = "null_as_default")]
    pub title: String,
    #[serde(deserialize_with = "null_as_default")]
    pub artist: String,
}

/// The albums and artists someone saved beside their liked songs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedBeside {
    pub albums: Vec<SavedAlbum>,
    pub artists: Vec<String>,
}

impl SavedBeside {
    pub fn is_empty(&self) -> bool {
        self.albums.is_empty() && self.artists.is_empty()
    }

    /// The saved albums and followed artists in Spotify's own export; nothing in any other file.
    pub fn read(file_name: &str, content: &[u8]) -> Self {
        let name = to_lower_invariant(file_name.rsplit(['/', '\\']).next().unwrap_or(file_name));
        if name == SPOTIFY_LIBRARY {
            return Self::of_library(content);
        }
        if !content.starts_with(b"PK") {
            return Self::default();
        }
        let Ok(mut zip) = zip::ZipArchive::new(Cursor::new(content)) else {
            return Self::default();
        };
        let library = (0..zip.len().min(ImportFileReader::MAX_ZIP_ENTRIES)).find(|&at| {
            zip.by_index_raw(at).is_ok_and(|entry| {
                let path = String::from_utf8_lossy(entry.name_raw()).into_owned();
                to_lower_invariant(path.rsplit('/').next().unwrap_or(&path)) == SPOTIFY_LIBRARY
            })
        });
        let Some(Ok(entry)) = library.map(|at| zip.by_index(at)) else {
            return Self::default();
        };
        let mut library = Vec::new();
        match entry.take(ImportFileReader::MAX_BYTES).read_to_end(&mut library) {
            Ok(_) => Self::of_library(&library),
            Err(_) => Self::default(),
        }
    }

    fn of_library(content: &[u8]) -> Self {
        let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
        let Ok(root) = serde_json::from_slice::<Value>(content) else {
            return Self::default();
        };
        let rows = |key: &str| {
            root.get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(MOST_WAITING)
        };
        let text = |row: &Value, key: &str| {
            let text = row.get(key).and_then(Value::as_str).unwrap_or("").trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        SavedBeside {
            albums: rows("albums")
                .filter_map(|row| {
                    Some(SavedAlbum {
                        title: text(row, "album")?,
                        artist: text(row, "artist")?,
                    })
                })
                .collect(),
            artists: rows("artists").filter_map(|row| text(row, "name")).collect(),
        }
    }
}

/// What kind of thing a like is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LikeKind {
    Song,
    Album,
    Artist,
}

/// One like to give: the library's id, and when it was given where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLike {
    pub kind: LikeKind,
    pub id: String,
    pub liked_utc: String,
}

/// How giving a like went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gave {
    Done,
    /// The library would not take this one.
    Refused,
    /// The library could not be asked, so the rest wait.
    Unreachable,
}

/// Why a person's favorites cannot be read now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CannotRead {
    /// Nobody can sign in as them until they use an app.
    NoSignIn,
    Unreachable,
}

/// The library's favorites, read and given as the person they belong to.
#[async_trait]
pub trait LikeKeeper: Send + Sync {
    /// Whether the person's favorites can be reached without waiting for them to sign in.
    fn can_sign_in(&self, user: &str) -> bool;
    /// The ids the person already has as favorites.
    async fn favorites(&self, user: &str) -> Result<HashSet<(LikeKind, String)>, CannotRead>;
    /// The library's album for each of `albums` and its artist for each of `artists`, or None
    /// where it has none; None altogether when the library could not be asked.
    async fn find(&self, user: &str, beside: &SavedBeside) -> Option<FoundBeside>;
    async fn give(&self, user: &str, like: &NewLike) -> Gave;
    /// Keeps the sign-in the person just used, in memory only.
    fn signed_in(&self, user: &str, credential: &SubsonicCredential);
    /// Their favorites changed.
    fn changed(&self, user: &str);
}

/// The library's ids for a [`SavedBeside`], in its order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoundBeside {
    pub albums: Vec<Option<String>>,
    pub artists: Vec<Option<String>>,
}

/// One person's likes, as the file keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Person {
    /// Their username as they have it.
    #[serde(deserialize_with = "null_as_default")]
    user: String,
    /// Every like given, by what its list calls it and by the library's id.
    #[serde(deserialize_with = "null_as_default")]
    given: BTreeSet<String>,
    /// Saved albums and artists the library did not have yet.
    #[serde(deserialize_with = "null_as_default")]
    albums: BTreeSet<SavedAlbum>,
    #[serde(deserialize_with = "null_as_default")]
    artists: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct LikesFile {
    #[serde(deserialize_with = "null_as_default")]
    people: BTreeMap<String, Person>,
}

/// A song of a Liked Songs list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LikedSong {
    pub key: String,
    pub library_id: Option<String>,
    pub liked_utc: String,
}

/// What a pass may do for someone now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// Their lists were just matched, or they just signed in.
    Give,
    /// A while went by: the library may have more of their music now.
    LookInLibrary,
    Later,
}

/// What a like came from.
enum Origin {
    Song(String),
    Album(SavedAlbum),
    Artist(String),
}

impl Origin {
    fn key(&self) -> String {
        match self {
            Origin::Song(key) => key.clone(),
            Origin::Album(album) => album_key(album),
            Origin::Artist(name) => artist_key(name),
        }
    }
}

/// Gives the likes imports bring. One pass runs at a time.
pub struct ImportLikes {
    path: Option<PathBuf>,
    file: Mutex<LikesFile>,
    keeper: OnceLock<Arc<dyn LikeKeeper>>,
    /// People whose likes wait for them to sign in, by lowercase name.
    waiting: Mutex<HashSet<String>>,
    /// When to look in the library again for each person, by lowercase name; one who is absent
    /// has their turn now.
    next_look: Mutex<HashMap<String, DateTime<Utc>>>,
    pass: tokio::sync::Mutex<()>,
}

impl ImportLikes {
    /// No path keeps them in memory only.
    pub fn new(path: Option<PathBuf>) -> Arc<Self> {
        let file = path
            .as_deref()
            .map(|path| super::load_or_default(path, "the imported likes"))
            .unwrap_or_default();
        Arc::new(ImportLikes {
            path,
            file: Mutex::new(file),
            keeper: OnceLock::new(),
            waiting: Mutex::new(HashSet::new()),
            next_look: Mutex::new(HashMap::new()),
            pass: tokio::sync::Mutex::new(()),
        })
    }

    pub fn use_keeper(&self, keeper: Arc<dyn LikeKeeper>) {
        let _ = self.keeper.set(keeper);
    }

    fn save(&self) {
        if let Some(path) = &self.path {
            let file = self.file.lock().clone();
            super::save(path, &file, "the imported likes");
        }
    }

    /// The songs of the Liked Songs lists among `lists`, each with the day it was liked: the
    /// file's own, else its place in the list, which every service writes newest first.
    pub fn songs_of(lists: &[ImportList]) -> Vec<LikedSong> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut songs = Vec::new();
        for list in lists.iter().filter(|list| list.likes) {
            let first = list
                .tracks
                .iter()
                .filter_map(day_of)
                .min()
                .map_or(list.read_utc, |day| {
                    list.read_utc.min(day - TimeDelta::seconds(1))
                });
            for (at, track) in (0i64..).zip(&list.tracks) {
                if seen.insert(track.key.as_str()) {
                    let day = day_of(track).unwrap_or_else(|| first - TimeDelta::seconds(at));
                    songs.push(LikedSong {
                        key: track.key.clone(),
                        library_id: track.library_id.clone(),
                        liked_utc: format_utc(day),
                    });
                }
            }
        }
        songs
    }

    /// Keeps the albums and artists a file brought until the library has them.
    pub fn keep(&self, user: &str, beside: &SavedBeside) {
        if beside.is_empty() {
            return;
        }
        {
            let mut file = self.file.lock();
            let person = file.people.entry(to_lower_invariant(user)).or_default();
            person.user = user.to_string();
            for album in &beside.albums {
                if person.albums.len() < MOST_WAITING && !person.given.contains(&album_key(album)) {
                    person.albums.insert(album.clone());
                }
            }
            for artist in &beside.artists {
                if person.artists.len() < MOST_WAITING && !person.given.contains(&artist_key(artist)) {
                    person.artists.insert(artist.clone());
                }
            }
        }
        self.save();
    }

    /// Stops looking for the albums and artists that still wait: the person removed the import
    /// that brought them. What was given stays.
    pub fn stop_waiting(&self, user: &str) {
        let dropped = {
            let mut file = self.file.lock();
            file.people
                .get_mut(&to_lower_invariant(user))
                .is_some_and(|person| {
                    let waited = !person.albums.is_empty() || !person.artists.is_empty();
                    person.albums.clear();
                    person.artists.clear();
                    waited
                })
        };
        if dropped {
            self.save();
        }
    }

    /// People with saved albums or artists the library did not have yet.
    pub fn people_waiting_for_music(&self) -> Vec<String> {
        self.file
            .lock()
            .people
            .values()
            .filter(|person| !person.albums.is_empty() || !person.artists.is_empty())
            .map(|person| person.user.clone())
            .collect()
    }

    /// What a pass may do for this person now.
    pub fn turn(&self, user: &str, now: DateTime<Utc>) -> Turn {
        let user = to_lower_invariant(user);
        if self.waiting.lock().contains(&user) {
            return Turn::Later;
        }
        match self.next_look.lock().get(&user) {
            None => Turn::Give,
            Some(at) if *at <= now => Turn::LookInLibrary,
            Some(_) => Turn::Later,
        }
    }

    /// Their lists were matched against the library just now.
    pub fn matched(&self, user: &str) {
        self.next_look.lock().remove(&to_lower_invariant(user));
    }

    /// The library could not be read for this person: their likes are looked at again soon.
    pub fn look_again_soon(&self, user: &str, now: DateTime<Utc>) {
        self.next_look
            .lock()
            .insert(to_lower_invariant(user), now + LOOK_AGAIN_SOON);
    }

    /// Whether anyone's likes wait for their sign-in.
    pub fn want_sign_ins(&self) -> bool {
        !self.waiting.lock().is_empty()
    }

    pub fn wants_sign_in(&self, user: &str) -> bool {
        let waiting = self.waiting.lock();
        !waiting.is_empty() && waiting.contains(&to_lower_invariant(user.trim()))
    }

    /// Whether this person's likes can be given without waiting for them to use an app.
    pub fn can_give(&self, user: &str) -> bool {
        self.keeper.get().is_some_and(|keeper| keeper.can_sign_in(user))
    }

    /// The person just used an app with a sign-in the library accepted: their waiting likes are
    /// given on the next pass.
    pub fn signed_in(&self, user: &str, credential: &SubsonicCredential) {
        let Some(keeper) = self.keeper.get() else {
            return;
        };
        keeper.signed_in(user, credential);
        let user = to_lower_invariant(user);
        self.next_look.lock().remove(&user);
        self.waiting.lock().remove(&user);
    }

    /// Gives the person every like whose music the library has and that was never given before,
    /// oldest first, so the newest ends on top wherever favorites are dated by when they came.
    /// `songs` reads their lists once the pass began, so lists matched while it runs get a pass
    /// of their own.
    pub async fn follow(&self, user: &str, songs: impl FnOnce() -> Vec<LikedSong>, now: DateTime<Utc>) {
        let Some(keeper) = self.keeper.get() else {
            return;
        };
        let _one_at_a_time = self.pass.lock().await;
        let name = to_lower_invariant(user);
        self.look_again_soon(user, now);
        let songs = songs();
        let person = self.file.lock().people.get(&name).cloned().unwrap_or_default();
        let beside = SavedBeside {
            albums: person.albums.into_iter().collect(),
            artists: person.artists.into_iter().collect(),
        };
        let mut given = person.given;
        let missing = songs
            .iter()
            .any(|song| song.library_id.is_none() && !given.contains(&song.key));
        let ready = songs
            .iter()
            .any(|song| song.library_id.is_some() && !given.contains(&song.key));
        if !ready && beside.is_empty() {
            self.look_again_when(&name, missing, now);
            return;
        }
        let favorites = match keeper.favorites(user).await {
            Ok(favorites) => favorites,
            Err(CannotRead::NoSignIn) => {
                self.waiting.lock().insert(name);
                return;
            }
            Err(CannotRead::Unreachable) => return,
        };
        let found = if beside.is_empty() {
            FoundBeside::default()
        } else {
            match keeper.find(user, &beside).await {
                Some(found) => found,
                None => return,
            }
        };

        let today = format_utc(now);
        let on = |kind: LikeKind, id: Option<String>, liked_utc: String| {
            id.map(|id| NewLike { kind, id, liked_utc })
        };
        let mut due: Vec<(Origin, NewLike)> = Vec::new();
        for song in songs {
            let like = on(LikeKind::Song, song.library_id, song.liked_utc);
            due.extend(like.map(|like| (Origin::Song(song.key), like)));
        }
        for (album, id) in beside.albums.into_iter().zip(found.albums) {
            let like = on(LikeKind::Album, id, today.clone());
            due.extend(like.map(|like| (Origin::Album(album), like)));
        }
        for (artist, id) in beside.artists.into_iter().zip(found.artists) {
            let like = on(LikeKind::Artist, id, today.clone());
            due.extend(like.map(|like| (Origin::Artist(artist), like)));
        }
        due.sort_by(|(_, a), (_, b)| a.liked_utc.cmp(&b.liked_utc));

        let (mut gave, mut unsaved) = (0usize, 0usize);
        let mut stopped = false;
        for (origin, like) in due {
            let (key, place) = (origin.key(), format!("{}:{}", kind_word(like.kind), like.id));
            let (known, placed) = (given.contains(&key), given.contains(&place));
            if known && matches!(origin, Origin::Song(_)) {
                continue;
            }
            if !known && !placed && !favorites.contains(&(like.kind, like.id.clone())) {
                match keeper.give(user, &like).await {
                    Gave::Done => gave += 1,
                    Gave::Refused => {
                        warn!("The library would not make {place} a favorite for {user}");
                        continue;
                    }
                    Gave::Unreachable => {
                        stopped = true;
                        break;
                    }
                }
            }
            given.insert(key.clone());
            given.insert(place.clone());
            self.note(user, &origin, key, place);
            unsaved += 1;
            if unsaved >= SAVED_EVERY {
                unsaved = 0;
                self.save();
            }
        }
        if unsaved > 0 {
            self.save();
        }
        if gave > 0 {
            info!("Made {gave} imported likes favorites for {user}");
            keeper.changed(user);
        }
        if !stopped {
            self.look_again_when(&name, missing, now);
        }
    }

    /// Sets the next look at the end of a pass: a day on while any music is still missing, else
    /// never. Lists matched meanwhile keep the turn that gave them.
    fn look_again_when(&self, name: &str, songs_missing: bool, now: DateTime<Utc>) {
        let waits = songs_missing
            || self
                .file
                .lock()
                .people
                .get(name)
                .is_some_and(|person| !person.albums.is_empty() || !person.artists.is_empty());
        let next = if waits {
            now + LOOK_AGAIN
        } else {
            DateTime::<Utc>::MAX_UTC
        };
        if let Some(at) = self.next_look.lock().get_mut(name) {
            *at = next;
        }
    }

    /// Writes down a given like; an album or artist that was waiting no longer is.
    fn note(&self, user: &str, origin: &Origin, key: String, place: String) {
        let mut file = self.file.lock();
        let person = file.people.entry(to_lower_invariant(user)).or_default();
        person.user = user.to_string();
        match origin {
            Origin::Song(_) => {}
            Origin::Album(album) => {
                person.albums.remove(album);
            }
            Origin::Artist(artist) => {
                person.artists.remove(artist);
            }
        }
        person.given.insert(key);
        person.given.insert(place);
    }

    /// Forgets a person who has no account here any more, so the next one of that name starts
    /// with likes of their own.
    pub fn forget_person(&self, user: &str) {
        let name = to_lower_invariant(user);
        self.waiting.lock().remove(&name);
        self.next_look.lock().remove(&name);
        let known = self.file.lock().people.remove(&name).is_some();
        if known {
            self.save();
        }
    }
}

fn day_of(track: &ImportTrack) -> Option<DateTime<Utc>> {
    utc_moment(track.added_utc.as_deref()?)
}

fn kind_word(kind: LikeKind) -> &'static str {
    match kind {
        LikeKind::Song => "song",
        LikeKind::Album => "album",
        LikeKind::Artist => "artist",
    }
}

fn album_key(album: &SavedAlbum) -> String {
    format!(
        "saved album:{}",
        SongIdentity::match_key(&album.artist, &album.title)
    )
}

fn artist_key(artist: &str) -> String {
    format!("saved artist:{}", SongIdentity::key(artist))
}

#[cfg(test)]
#[path = "import_likes_tests.rs"]
mod tests;
