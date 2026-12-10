//! Album hearts in Navidrome mode where only the hearting person's own sign-in can say whether the
//! album is theirs (Octo's scan account sees more than one music folder, or there is none). The
//! star asks Navidrome as the person, at most two calls each within PERSON_WAIT; a heart with no
//! answer waits, parked, and the person's next signed-in call settles it. Only answers are kept,
//! never a sign-in.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use octo_core::common::song_identity::SongIdentity;
use octo_core::models::domain::{Album, Song};
use octo_subsonic::subsonic_request_parser::Parameters;
use parking_lot::Mutex;
use serde_json::Value;

use super::wanted::{Asked, PERSON_SEARCHES, PERSON_WAIT, PersonSearch};
use super::wanted_live::{RelaySearch, matching_album, music_folder_count, octo_mode, search3_album_query};
use crate::app::{AppInner, AppState};
use crate::services::common::HeartAcquisitionCoordinator;
use crate::services::common::heart_acquisition_coordinator::HeldStart;
use crate::services::library::OwnedCopy;
use crate::services::library::duplicate_scan_worker::is_lossless_file;
use crate::services::library::heart_ownership::{HeartOwnership, PersonAlbum, PersonAlbums};
use crate::services::subsonic::subsonic_proxy_service::SubsonicProxyService;

/// How long an answer waits for its heart's chain to take it.
pub const ANSWER_KEPT: Duration = Duration::from_secs(600);
/// How long a held album heart waits for the user's next signed-in call.
pub const HELD_TTL: Duration = Duration::from_secs(3600);
/// Global cap across all users for held album hearts awaiting a signed-in call.
pub const MAX_HELD_HEARTS: usize = 1_024;

type HeartKey = (String, String, String);

fn key(user: &str, provider: &str, album_id: &str) -> HeartKey {
    (
        user.trim().to_lowercase(),
        provider.to_string(),
        album_id.to_string(),
    )
}

type HeldEntry = (String, String, bool, Instant);

/// The live [`PersonAlbums`]: answers waiting for their chains, and each person's held hearts.
/// Holds the server weakly.
pub struct LiveHeartCheck {
    inner: Weak<AppInner>,
    answers: Mutex<HashMap<HeartKey, (Instant, PersonAlbum)>>,
    /// Held hearts by person, oldest first: (provider, album id, saved, held_at).
    held: Mutex<HashMap<String, Vec<HeldEntry>>>,
}

fn prune_held_locked(held: &mut HashMap<String, Vec<HeldEntry>>, now: Instant) -> Vec<String> {
    let mut emptied = Vec::new();
    held.retain(|user, list| {
        list.retain(|(_, _, _, at)| now.saturating_duration_since(*at) < HELD_TTL);
        if list.is_empty() {
            emptied.push(user.clone());
            false
        } else {
            true
        }
    });
    emptied
}

fn evict_oldest_held_locked(held: &mut HashMap<String, Vec<HeldEntry>>) -> Option<String> {
    let mut oldest: Option<(String, usize, Instant)> = None;
    for (user, list) in held.iter() {
        for (idx, (_, _, _, at)) in list.iter().enumerate() {
            if oldest.as_ref().is_none_or(|(_, _, best)| *at < *best) {
                oldest = Some((user.clone(), idx, *at));
            }
        }
    }
    if let Some((user, idx, _)) = oldest
        && let Some(list) = held.get_mut(&user)
    {
        list.remove(idx);
        if list.is_empty() {
            held.remove(&user);
            return Some(user);
        }
    }
    None
}

impl LiveHeartCheck {
    pub fn new(state: &AppState) -> Arc<LiveHeartCheck> {
        Arc::new(LiveHeartCheck {
            inner: Arc::downgrade(&state.inner),
            answers: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
        })
    }

    fn state(&self) -> Option<AppState> {
        self.inner.upgrade().map(|inner| AppState { inner })
    }

    pub fn hold_at(&self, user: &str, provider: &str, album_id: &str, saved: bool, now: Instant) {
        let name = user.trim().to_lowercase();
        let mut emptied = {
            let mut held = self.held.lock();
            let mut emptied = prune_held_locked(&mut held, now);
            let existing = held
                .get_mut(&name)
                .and_then(|list| list.iter_mut().find(|(p, a, _, _)| p == provider && a == album_id));
            if let Some(entry) = existing {
                entry.2 = saved;
                entry.3 = now;
            } else {
                let mut total: usize = held.values().map(Vec::len).sum();
                while total >= MAX_HELD_HEARTS {
                    if let Some(evicted) = evict_oldest_held_locked(&mut held) {
                        emptied.push(evicted);
                    }
                    total = held.values().map(Vec::len).sum();
                }
                held.entry(name.clone())
                    .or_default()
                    .push((provider.to_string(), album_id.to_string(), saved, now));
            }
            emptied
        };
        emptied.retain(|u| u != &name);
        if let Some(state) = self.state() {
            for u in emptied {
                state.wanted_wake.person_asks.set_hearts(&u, false);
            }
            state.wanted_wake.person_asks.set_hearts(user, true);
        }
    }

    pub fn held_of_at(&self, user: &str, now: Instant) -> Vec<(String, String, bool)> {
        let name = user.trim().to_lowercase();
        let (list, emptied) = {
            let mut held = self.held.lock();
            let emptied = prune_held_locked(&mut held, now);
            let list = held
                .get(&name)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|(p, a, s, _)| (p.clone(), a.clone(), *s))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            (list, emptied)
        };
        if let Some(state) = self.state() {
            for u in emptied {
                state.wanted_wake.person_asks.set_hearts(&u, false);
            }
            if list.is_empty() {
                state.wanted_wake.person_asks.set_hearts(user, false);
            }
        }
        list
    }

    /// Total number of held album hearts currently tracked across all users.
    pub fn held_total_len(&self) -> usize {
        self.held.lock().values().map(Vec::len).sum()
    }

    /// Removes all held hearts, cached answers, and person-ask state for a deleted user.
    pub fn purge_user(&self, user: &str) {
        let name = user.trim().to_lowercase();
        self.held.lock().remove(&name);
        self.answers.lock().retain(|(u, _, _), _| *u != name);
        if let Some(state) = self.state() {
            state.wanted_wake.person_asks.clear_user(user);
        }
    }
}

#[async_trait]
impl PersonAlbums for LiveHeartCheck {
    async fn only_the_person_can_say(&self) -> bool {
        match self.state() {
            Some(state) => only_the_person_can_say(&state).await,
            None => false,
        }
    }

    fn note(&self, user: &str, provider: &str, album_id: &str, answer: PersonAlbum) {
        let mut answers = self.answers.lock();
        answers.retain(|_, (at, _)| at.elapsed() < ANSWER_KEPT);
        answers.insert(key(user, provider, album_id), (Instant::now(), answer));
    }

    /// A fresh answer taken settles the heart: it is no longer held.
    fn take(&self, user: &str, provider: &str, album_id: &str) -> Option<PersonAlbum> {
        let (at, answer) = self.answers.lock().remove(&key(user, provider, album_id))?;
        if at.elapsed() >= ANSWER_KEPT {
            return None;
        }
        self.release(user, provider, album_id);
        Some(answer)
    }

    fn hold(&self, user: &str, provider: &str, album_id: &str, saved: bool) {
        self.hold_at(user, provider, album_id, saved, Instant::now());
    }

    fn held_of(&self, user: &str) -> Vec<(String, String, bool)> {
        self.held_of_at(user, Instant::now())
    }

    fn release(&self, user: &str, provider: &str, album_id: &str) {
        let name = user.trim().to_lowercase();
        let became_empty = {
            let mut held = self.held.lock();
            if let Some(list) = held.get_mut(&name) {
                list.retain(|(p, a, _, _)| !(p == provider && a == album_id));
                if list.is_empty() {
                    held.remove(&name);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if became_empty
            && let Some(state) = self.state()
        {
            state.wanted_wake.person_asks.set_hearts(user, false);
        }
    }

    fn clear_user(&self, user: &str) {
        self.purge_user(user);
    }
}

/// Whether only a person's own sign-in can say what is in their library: Navidrome mode with a
/// Subsonic address, and no scan sign-in or a music folder count other than one (a count that
/// could not be read is not one). The count is the one the worker reads, kept a minute.
pub async fn only_the_person_can_say(state: &AppState) -> bool {
    if octo_mode(state) {
        return false;
    }
    let base = state.settings.current().subsonic.url.clone().unwrap_or_default();
    if base.trim().is_empty() {
        return false;
    }
    if state.navidrome_identity.get_scan_auth().is_none() {
        return true;
    }
    music_folder_count(state, &base).await != Some(1)
}

/// What the person's own sign-in said of a hearted album.
pub enum AlbumAnswer {
    /// Navidrome answered.
    Answer(PersonAlbum),
    /// Navidrome refused the sign-in.
    Refused,
    /// No answer within [`PERSON_WAIT`], or the catalog did not list the album.
    NoAnswer,
}

/// One call as the person, within [`PERSON_WAIT`]; a timeout is no answer.
async fn asked(search: &dyn PersonSearch, endpoint: &str, query: &[(&str, String)]) -> Asked {
    tokio::time::timeout(PERSON_WAIT, search.ask(endpoint, query))
        .await
        .unwrap_or(Asked::NoAnswer)
}

fn text_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The album as the person's own sign-in sees it, in at most two calls: one `search3` for the
/// catalog title, read by [`matching_album`] (no match: Missing), then one `getAlbum` on the
/// matched id, whose songs are compared with the catalog's ([`person_album`]).
pub async fn ask_album(
    hearts: &HeartOwnership,
    search: &dyn PersonSearch,
    provider: &str,
    album_id: &str,
) -> AlbumAnswer {
    let Ok(Some(album)) =
        tokio::time::timeout(PERSON_WAIT, hearts.metadata().get_album(provider, album_id)).await
    else {
        return AlbumAnswer::NoAnswer;
    };
    let year = album.year.unwrap_or(0);
    let found = match asked(search, "search3", &search3_album_query(&album.title)).await {
        Asked::Answer(doc) => matching_album(&doc, &album.artist, &album.title, year).cloned(),
        Asked::Refused => return AlbumAnswer::Refused,
        Asked::NoAnswer => return AlbumAnswer::NoAnswer,
    };
    let Some(found) = found else {
        return AlbumAnswer::Answer(PersonAlbum::Missing);
    };
    let song_count = found.get("songCount").and_then(Value::as_i64);
    let listed = match asked(search, "getAlbum", &[("id", text_of(&found, "id"))]).await {
        Asked::Answer(doc) => doc
            .pointer("/subsonic-response/album/song")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Asked::Refused => return AlbumAnswer::Refused,
        Asked::NoAnswer => return AlbumAnswer::NoAnswer,
    };
    AlbumAnswer::Answer(person_album(album, &listed, song_count))
}

/// The catalog's album against the songs the person's `getAlbum` listed. Each catalog song takes
/// one listed song of the same [`SongIdentity::title_key`], in catalog order, so two catalog songs
/// of one title take one listed copy each: all found is Whole, with the copy Navidrome listed (its
/// id, suffix and bit rate; no path); some found is Partly, each found catalog song's external id
/// with its copy's Navidrome id, which the album walk leaves out; none is Missing. A catalog album
/// with no tracklist is Whole when the matched `songCount` is at least the catalog's `song_count`,
/// with the listed songs as they are, so the album can still be favorited.
pub fn person_album(album: Album, listed: &[Value], song_count: Option<i64>) -> PersonAlbum {
    let mut copies: Vec<(String, Song, OwnedCopy)> = listed
        .iter()
        .filter_map(|song| {
            let id = text_of(song, "id");
            if id.is_empty() {
                return None;
            }
            let title = text_of(song, "title");
            let suffix = text_of(song, "suffix");
            let bit_rate = song
                .get("bitRate")
                .and_then(Value::as_i64)
                .and_then(|rate| i32::try_from(rate).ok())
                .unwrap_or(0);
            let copy = OwnedCopy {
                navidrome_id: Some(id),
                absolute_path: String::new(),
                lossless: is_lossless_file(&suffix, bit_rate),
                suffix,
                bit_rate,
            };
            let as_listed = Song {
                title: title.clone(),
                artist: album.artist.clone(),
                album: album.title.clone(),
                ..Default::default()
            };
            Some((SongIdentity::title_key(&title), as_listed, copy))
        })
        .collect();
    if album.songs.is_empty() {
        let enough = album
            .song_count
            .is_some_and(|want| want > 0 && song_count.is_some_and(|got| got >= i64::from(want)));
        if !enough || copies.is_empty() {
            return PersonAlbum::Missing;
        }
        let songs = copies.into_iter().map(|(_, song, copy)| (song, copy)).collect();
        return PersonAlbum::Whole(album, songs);
    }
    let mut found = Vec::with_capacity(album.songs.len());
    let mut theirs = HashMap::new();
    for song in &album.songs {
        let key = SongIdentity::title_key(&song.title);
        let Some(at) = copies.iter().position(|(listed, ..)| *listed == key) else {
            continue;
        };
        let (_, _, copy) = copies.swap_remove(at);
        if let (Some(external_id), Some(id)) = (
            song.external_id.as_deref().filter(|id| !id.is_empty()),
            &copy.navidrome_id,
        ) {
            theirs.insert(external_id.to_string(), id.clone());
        }
        found.push((song.clone(), copy));
    }
    if found.len() == album.songs.len() {
        PersonAlbum::Whole(album, found)
    } else if found.is_empty() {
        PersonAlbum::Missing
    } else {
        PersonAlbum::Partly(Arc::new(theirs))
    }
}

/// On an album star for the shared library: where only the person's own sign-in can say, asks
/// with this call's sign-in and keeps the answer for the heart's chain. Nothing kept means the
/// chain holds the heart.
pub async fn ask_album_heart_as_person(
    state: &AppState,
    proxy: SubsonicProxyService,
    parameters: &Parameters,
    who: &str,
    provider: &str,
    album_id: &str,
) {
    if !state.settings.current().subsonic.skip_owned_songs {
        return;
    }
    let Some(albums) = state.heart_ownership.person_albums() else {
        return;
    };
    if !albums.only_the_person_can_say().await {
        return;
    }
    let Some(search) = RelaySearch::of_call(who, proxy, parameters) else {
        return;
    };
    if let AlbumAnswer::Answer(answer) = ask_album(&state.heart_ownership, &search, provider, album_id).await
    {
        albums.note(who, provider, album_id, answer);
    }
}

/// What one settle of a person's held album hearts did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeartSettle {
    /// Hearts whose chain started again with an answer.
    pub started: usize,
    /// Navidrome refused the person's sign-in; the settle stopped there.
    pub refused: bool,
}

/// After `user`'s signed-in call: their held hearts are settled with that call's sign-in
/// ([`settle_held`]), and the in-memory check learns whether any are left.
pub async fn settle_hearts(state: &AppState, search: &dyn PersonSearch, user: &str) -> HeartSettle {
    let Some(albums) = state.heart_ownership.person_albums() else {
        return HeartSettle::default();
    };
    let done = settle_held(
        &state.heart_ownership,
        &state.heart_acquisition_coordinator,
        albums.as_ref(),
        search,
        user,
    )
    .await;
    state
        .wanted_wake
        .person_asks
        .set_hearts(user, !albums.held_of(user).is_empty());
    done
}

/// Up to [`PERSON_SEARCHES`] of `user`'s held hearts are asked through `search`, oldest first. An
/// answered heart runs again and takes its answer; only a chain that started releases it
/// ([`HeldStart`]). A heart with no answer moves to the back of the line and ends the settle; a
/// refusal ends it as it stands.
pub async fn settle_held(
    hearts: &HeartOwnership,
    coordinator: &Arc<HeartAcquisitionCoordinator>,
    albums: &dyn PersonAlbums,
    search: &dyn PersonSearch,
    user: &str,
) -> HeartSettle {
    let mut done = HeartSettle::default();
    for (provider, album_id, saved) in albums.held_of(user).into_iter().take(PERSON_SEARCHES as usize) {
        match ask_album(hearts, search, &provider, &album_id).await {
            AlbumAnswer::Refused => {
                done.refused = true;
                break;
            }
            AlbumAnswer::NoAnswer => {
                albums.release(user, &provider, &album_id);
                albums.hold(user, &provider, &album_id, saved);
                break;
            }
            AlbumAnswer::Answer(answer) => {
                albums.note(user, &provider, &album_id, answer);
                match coordinator.start_held_album(user, &provider, &album_id, saved) {
                    HeldStart::Started => {
                        done.started += 1;
                        albums.release(user, &provider, &album_id);
                    }
                    // Its chain still runs: the heart stays held, and a later call asks again.
                    HeldStart::NotYet => {}
                    HeldStart::Gone => {
                        albums.release(user, &provider, &album_id);
                        albums.take(user, &provider, &album_id);
                    }
                }
            }
        }
    }
    done
}

/// Album hearts ask as their person from now on.
pub fn wire(state: &AppState) {
    let check = LiveHeartCheck::new(state);
    let check_for_purge = Arc::clone(&check);
    state.user_data.set_on_user_purge(Arc::new(move |user| {
        check_for_purge.purge_user(user);
    }));
    state.heart_ownership.set_person_albums(check);
}
