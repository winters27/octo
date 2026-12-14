//! Where imported likes are given: straight into Octo's own library, or into Navidrome signed in
//! as the person they belong to. Neither goes through the heart an app sends, so a like given
//! here never fetches anything.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use octo_core::common::dotnet::{eq_ignore_case, to_lower_invariant};
use octo_core::common::song_identity::SongIdentity;
use octo_subsonic::SubsonicCredential;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::Instant;

use super::import_likes::{CannotRead, FoundBeside, Gave, LikeKeeper, LikeKind, NewLike, SavedBeside};
use crate::services::accounts::AccountService;
use crate::services::family::MemberCredentials;
use crate::services::family::library_index::LibraryScope;
use crate::services::library::{AlbumOwnership, GeneratedPlaylistService};
use crate::services::local::{ILocalLibraryService, LocalSongMapping};
use crate::services::migration::model::AnnotationKind;
use crate::services::migration::universal::{allowed_libraries_for_user, match_item_stars};
use crate::services::own_library::service::OwnLibraryService;
use crate::services::subsonic::{NavidromeIdentityService, SubsonicProxyService};
use crate::services::user_data::{ItemType, UserDataService};

/// How long someone's own sign-in is used after they last used it.
const SIGN_IN_KEPT_FOR: Duration = Duration::from_secs(24 * 60 * 60);
const SIGN_INS_KEPT: usize = 64;
const LIBRARY_WAIT: Duration = Duration::from_secs(120);
/// Navidrome's answers to a sign-in it does not take.
const SIGN_IN_REFUSED: [i64; 2] = [40, 41];

/// [`LikeKeeper`] over Octo's own library.
pub struct OwnLikeKeeper {
    pub user_data: Arc<UserDataService>,
    pub own_library: Arc<OwnLibraryService>,
    pub accounts: Arc<AccountService>,
    pub playlists: Arc<GeneratedPlaylistService>,
    pub local_library: Option<Arc<dyn ILocalLibraryService>>,
}

fn item_type(kind: LikeKind) -> ItemType {
    match kind {
        LikeKind::Song => ItemType::Song,
        LikeKind::Album => ItemType::Album,
        LikeKind::Artist => ItemType::Artist,
    }
}

#[async_trait]
impl LikeKeeper for OwnLikeKeeper {
    fn can_sign_in(&self, _user: &str) -> bool {
        true
    }

    async fn favorites(&self, user: &str) -> Result<HashSet<(LikeKind, String)>, CannotRead> {
        let mut favorites = HashSet::new();
        for kind in [LikeKind::Song, LikeKind::Album, LikeKind::Artist] {
            let marks = self
                .user_data
                .annotations_map(user, item_type(kind))
                .await
                .map_err(|_| CannotRead::Unreachable)?;
            let starred = marks.into_iter().filter(|(_, mark)| mark.starred);
            favorites.extend(starred.map(|(id, _)| (kind, id)));
        }
        Ok(favorites)
    }

    async fn find(&self, user: &str, beside: &SavedBeside) -> Option<FoundBeside> {
        let store = self.own_library.live_store()?;
        let libraries = allowed_libraries_for_user(&self.accounts, user).await.ok()?;
        let albums = beside.albums.iter().map(|album| AnnotationKind::Album {
            title: album.title.clone(),
            album_artist: album.artist.clone(),
            year: None,
        });
        let artists = beside
            .artists
            .iter()
            .map(|name| AnnotationKind::Artist { name: name.clone() });
        let kinds: Vec<AnnotationKind> = albums.chain(artists).collect();
        let mut albums: Vec<Option<String>> = {
            let libs = libraries.clone();
            store
                .read(move |conn| match_item_stars(conn, &kinds, libs.as_deref()))
                .await
                .ok()?
                .into_iter()
                .map(|ids| ids.into_iter().next())
                .collect()
        };
        let mut artists = albums.split_off(beside.albums.len());
        if let Some(local) = &self.local_library
            && (albums.iter().any(Option::is_none) || artists.iter().any(Option::is_none))
        {
            let mappings = local.mappings_in_their_own_language();
            let missing_albums: Vec<bool> = albums.iter().map(Option::is_none).collect();
            let missing_artists: Vec<bool> = artists.iter().map(Option::is_none).collect();
            let (extra_kinds, album_slots, artist_offset, artist_slots) =
                own_language_annotation_kinds(beside, &mappings, &missing_albums, &missing_artists);
            if !extra_kinds.is_empty()
                && let Ok(matched) = store
                    .read(move |conn| match_item_stars(conn, &extra_kinds, libraries.as_deref()))
                    .await
            {
                for (slot, ids) in album_slots.into_iter().zip(&matched[..artist_offset]) {
                    if albums[slot].is_none() {
                        albums[slot] = ids.first().cloned();
                    }
                }
                for (slot, ids) in artist_slots.into_iter().zip(&matched[artist_offset..]) {
                    if artists[slot].is_none() {
                        artists[slot] = ids.first().cloned();
                    }
                }
            }
        }
        Some(FoundBeside { albums, artists })
    }

    async fn give(&self, user: &str, like: &NewLike) -> Gave {
        let items = [(item_type(like.kind), like.id.clone())];
        let given = self
            .user_data
            .store()
            .set_starred(user, &items, true, &like.liked_utc)
            .await;
        if given.is_ok() {
            Gave::Done
        } else {
            Gave::Unreachable
        }
    }

    fn signed_in(&self, _user: &str, _credential: &SubsonicCredential) {}

    fn changed(&self, user: &str) {
        self.playlists.forget_marks(user);
    }
}

/// [`LikeKeeper`] over Navidrome, which dates a favorite by the moment it is given and takes one
/// only from the person it is for.
pub struct NavidromeLikeKeeper {
    proxy: SubsonicProxyService,
    identity: NavidromeIdentityService,
    members: Arc<MemberCredentials>,
    albums: Arc<AlbumOwnership>,
    playlists: Arc<GeneratedPlaylistService>,
    filed: Option<Arc<dyn ILocalLibraryService>>,
    /// The sign-ins of people who are not in the family, by lowercase name, with when they used
    /// them. Never written anywhere.
    held: Mutex<HashMap<String, (SubsonicCredential, Instant)>>,
}

/// What a call to Navidrome came to.
enum Answer {
    Ok(Value),
    /// Navidrome answered no.
    Failed,
    SignInRefused,
    NoSignIn,
    Unreachable,
}

impl NavidromeLikeKeeper {
    pub fn new(
        proxy: SubsonicProxyService,
        identity: NavidromeIdentityService,
        members: Arc<MemberCredentials>,
        albums: Arc<AlbumOwnership>,
        playlists: Arc<GeneratedPlaylistService>,
    ) -> Self {
        NavidromeLikeKeeper {
            proxy,
            identity,
            members,
            albums,
            playlists,
            filed: None,
            held: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_filed_names(mut self, library: Arc<dyn ILocalLibraryService>) -> Self {
        self.filed = Some(library);
        self
    }

    fn credential(&self, user: &str) -> Option<SubsonicCredential> {
        if let Some(fresh) = self.members.fresh(user) {
            return Some(fresh);
        }
        if let Some((name, token, salt)) = self.identity.get_scan_auth()
            && eq_ignore_case(name.trim(), user.trim())
        {
            let values = [("u", name), ("t", token), ("s", salt)].map(|(k, v)| (k.to_string(), v));
            return SubsonicCredential::from(values.iter().map(|(k, v)| (k, v)));
        }
        let mut held = self.held.lock();
        held.retain(|_, (_, used)| used.elapsed() < SIGN_IN_KEPT_FOR);
        held.get(&to_lower_invariant(user))
            .map(|(credential, _)| credential.clone())
    }

    async fn call(&self, user: &str, endpoint: &str, extra: &[(&str, &str)]) -> Answer {
        let Some(credential) = self.credential(user) else {
            return Answer::NoSignIn;
        };
        let Ok(reply) = self.proxy.relay(endpoint, credential.parameters(extra)).await else {
            return Answer::Unreachable;
        };
        let Some(envelope) = serde_json::from_slice::<Value>(&reply.body)
            .ok()
            .and_then(|mut body| body.get_mut("subsonic-response").map(Value::take))
        else {
            return Answer::Unreachable;
        };
        if envelope.get("status").and_then(Value::as_str) == Some("ok") {
            return Answer::Ok(envelope);
        }
        let code = envelope.pointer("/error/code").and_then(Value::as_i64);
        if code.is_some_and(|code| SIGN_IN_REFUSED.contains(&code)) {
            self.held.lock().remove(&to_lower_invariant(user));
            return Answer::SignInRefused;
        }
        Answer::Failed
    }
}

fn ids<'a>(envelope: &'a Value, list: &str) -> impl Iterator<Item = String> + use<'a> {
    envelope
        .pointer(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| Some(row.get("id")?.as_str()?.to_string()))
}

#[async_trait]
impl LikeKeeper for NavidromeLikeKeeper {
    fn can_sign_in(&self, user: &str) -> bool {
        self.credential(user).is_some()
    }

    async fn favorites(&self, user: &str) -> Result<HashSet<(LikeKind, String)>, CannotRead> {
        match self.call(user, "rest/getStarred2", &[]).await {
            Answer::Ok(envelope) => {
                let songs = ids(&envelope, "/starred2/song").map(|id| (LikeKind::Song, id));
                let albums = ids(&envelope, "/starred2/album").map(|id| (LikeKind::Album, id));
                let artists = ids(&envelope, "/starred2/artist").map(|id| (LikeKind::Artist, id));
                Ok(songs.chain(albums).chain(artists).collect())
            }
            Answer::NoSignIn => Err(CannotRead::NoSignIn),
            Answer::SignInRefused if self.credential(user).is_none() => Err(CannotRead::NoSignIn),
            Answer::SignInRefused | Answer::Failed | Answer::Unreachable => Err(CannotRead::Unreachable),
        }
    }

    async fn find(&self, user: &str, beside: &SavedBeside) -> Option<FoundBeside> {
        let albums = if beside.albums.is_empty() {
            Vec::new()
        } else {
            let scope = LibraryScope::Viewer(user.to_string());
            let library = self.albums.library_in(LIBRARY_WAIT, scope).await?;
            beside
                .albums
                .iter()
                .map(|album| {
                    library
                        .same_album_or_own_language(Some(&album.title), Some(&album.artist))
                        .first()
                        .map(|album| album.id.clone())
                })
                .collect()
        };
        let artists = if beside.artists.is_empty() {
            Vec::new()
        } else {
            let Answer::Ok(envelope) = self.call(user, "rest/getArtists", &[]).await else {
                return None;
            };
            let mut by_name: HashMap<String, String> = HashMap::new();
            let letters = envelope.pointer("/artists/index").and_then(Value::as_array);
            for letter in letters.into_iter().flatten() {
                for artist in letter
                    .get("artist")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let text = |key: &str| artist.get(key).and_then(Value::as_str);
                    if let (Some(id), Some(name)) = (text("id"), text("name")) {
                        by_name
                            .entry(SongIdentity::key(name))
                            .or_insert_with(|| id.to_string());
                    }
                }
            }
            let own_mappings = self
                .filed
                .as_ref()
                .map(|library| library.mappings_in_their_own_language())
                .unwrap_or_default();
            beside
                .artists
                .iter()
                .map(|name| {
                    let target_key = SongIdentity::key(name);
                    by_name.get(&target_key).cloned().or_else(|| {
                        own_mappings.iter().find_map(|mapping| {
                            let names = mapping.catalog_names.as_ref()?;
                            if SongIdentity::key(mapping.catalog_artist()) == target_key {
                                return by_name.get(&SongIdentity::key(&mapping.artist)).cloned();
                            }
                            if !names.album_artist.is_empty()
                                && SongIdentity::key(&names.album_artist) == target_key
                                && let Some(own_aa) = mapping
                                    .layout
                                    .as_ref()
                                    .and_then(|layout| layout.album_artist.as_deref())
                                    .filter(|value| !value.trim().is_empty())
                            {
                                return by_name.get(&SongIdentity::key(own_aa)).cloned();
                            }
                            None
                        })
                    })
                })
                .collect()
        };
        Some(FoundBeside { albums, artists })
    }

    async fn give(&self, user: &str, like: &NewLike) -> Gave {
        let parameter = match like.kind {
            LikeKind::Song => "id",
            LikeKind::Album => "albumId",
            LikeKind::Artist => "artistId",
        };
        match self.call(user, "rest/star", &[(parameter, &like.id)]).await {
            Answer::Ok(_) => Gave::Done,
            Answer::Failed => Gave::Refused,
            Answer::SignInRefused | Answer::NoSignIn | Answer::Unreachable => Gave::Unreachable,
        }
    }

    fn signed_in(&self, user: &str, credential: &SubsonicCredential) {
        let mut held = self.held.lock();
        held.insert(to_lower_invariant(user), (credential.clone(), Instant::now()));
        while held.len() > SIGN_INS_KEPT {
            let Some(oldest) = held
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(user, _)| user.clone())
            else {
                break;
            };
            held.remove(&oldest);
        }
    }

    fn changed(&self, user: &str) {
        self.playlists.forget_marks(user);
    }
}

fn own_language_annotation_kinds(
    beside: &SavedBeside,
    mappings: &[LocalSongMapping],
    missing_albums: &[bool],
    missing_artists: &[bool],
) -> (Vec<AnnotationKind>, Vec<usize>, usize, Vec<usize>) {
    let mut extra_kinds: Vec<AnnotationKind> = Vec::new();
    let mut album_slots: Vec<usize> = Vec::new();
    let mut seen_albums: HashSet<(usize, String, String)> = HashSet::new();
    for (idx, album) in beside.albums.iter().enumerate() {
        if !missing_albums.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let album_key = SongIdentity::key(&album.title);
        let artist_key = SongIdentity::key(&album.artist);
        for mapping in mappings {
            let Some(names) = &mapping.catalog_names else {
                continue;
            };
            let cat_album = if names.album.is_empty() {
                &mapping.album
            } else {
                &names.album
            };
            let cat_aa = if names.album_artist.is_empty() {
                mapping.catalog_artist()
            } else {
                &names.album_artist
            };
            if SongIdentity::key(cat_album) == album_key
                && (SongIdentity::key(cat_aa) == artist_key
                    || SongIdentity::key(mapping.catalog_artist()) == artist_key)
            {
                let own_aa = mapping
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.album_artist.as_deref())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(&mapping.artist);
                if seen_albums.insert((idx, SongIdentity::key(&mapping.album), SongIdentity::key(own_aa))) {
                    extra_kinds.push(AnnotationKind::Album {
                        title: mapping.album.clone(),
                        album_artist: own_aa.to_string(),
                        year: None,
                    });
                    album_slots.push(idx);
                }
            }
        }
    }
    let artist_offset = extra_kinds.len();
    let mut artist_slots: Vec<usize> = Vec::new();
    let mut seen_artists: HashSet<(usize, String)> = HashSet::new();
    let mut push_artist = |idx: usize, own_name: &str| {
        let key = SongIdentity::key(own_name);
        if !key.is_empty() && seen_artists.insert((idx, key)) {
            extra_kinds.push(AnnotationKind::Artist {
                name: own_name.to_string(),
            });
            artist_slots.push(idx);
        }
    };
    for (idx, name) in beside.artists.iter().enumerate() {
        if !missing_artists.get(idx).copied().unwrap_or(false) {
            continue;
        }
        let target_key = SongIdentity::key(name);
        for mapping in mappings {
            let Some(names) = &mapping.catalog_names else {
                continue;
            };
            if SongIdentity::key(mapping.catalog_artist()) == target_key {
                push_artist(idx, &mapping.artist);
            } else if !names.album_artist.is_empty()
                && SongIdentity::key(&names.album_artist) == target_key
                && let Some(own_aa) = mapping
                    .layout
                    .as_ref()
                    .and_then(|layout| layout.album_artist.as_deref())
                    .filter(|value| !value.trim().is_empty())
            {
                push_artist(idx, own_aa);
            }
        }
    }
    (extra_kinds, album_slots, artist_offset, artist_slots)
}

#[cfg(test)]
#[path = "like_keeper_tests.rs"]
mod tests;
