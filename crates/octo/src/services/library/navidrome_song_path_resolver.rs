use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use octo_core::settings::SettingsStore;
use octo_subsonic::subsonic_request_parser::escape_data_string;
use serde_json::Value;
use tracing::{debug, warn};

use super::quality_upgrade_worker::LibrarySongRow;
use crate::services::common::MusicFolder;
use crate::services::gate::{GatedFsError, PassSet, RootMatch, UNROOTED, gated_fs};
use crate::services::local::ILocalLibraryService;
use crate::services::subsonic::NavidromeIdentityService;

/// How a path was obtained. Logged and surfaced in the dashboard, because the confidence of
/// anything done to the file depends entirely on which of these produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSource {
    NativeApi,
    SubsonicGetSong,
    LocalMappings,
    None,
}

/// A resolved, VERIFIED file.
///
/// Constructed only by the resolver, and only after the file exists, sits inside the music
/// root, and matches the size Navidrome reported. Anything that acts on a file takes one of
/// these rather than a raw string, so "I have a path" and "I have proof it is the right path"
/// cannot drift apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSongFile {
    pub navidrome_id: String,
    pub absolute_path: String,
    pub size_bytes: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub suffix: String,
    pub duration_seconds: Option<i32>,
    pub source: PathSource,
    pub album_artist: Option<String>,
    /// Navidrome's own path of the song, relative to its library, when the native answer proved
    /// the file (the Subsonic path is built from tags and is never kept here).
    pub raw_path: Option<String>,
    /// The Navidrome library the song is in, when the native answer said (Navidrome 0.55 and later).
    pub library_id: Option<i64>,
}

/// What a leg reported, before any of it is believed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub raw_path: Option<String>,
    pub library_path: Option<String>,
    pub size: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub suffix: String,
    pub duration: Option<i32>,
    pub source: PathSource,
    pub missing: bool,
    pub album_artist: Option<String>,
    /// The library the native answer put the song in.
    pub library_id: Option<i64>,
}

/// What the two Navidrome legs reported for one id, and the file one of them proved. The tags a
/// leg carried stay for the guess that comes after, when no file was proved.
#[derive(Debug, Clone, Default)]
pub struct Legs {
    pub found: Option<ResolvedSongFile>,
    native: Option<Candidate>,
    subsonic: Option<Candidate>,
}

impl Legs {
    /// Legs that carry only a proved file (or none), for a library with no legs to ask.
    pub fn proven(found: Option<ResolvedSongFile>) -> Legs {
        Legs {
            found,
            native: None,
            subsonic: None,
        }
    }
}

pub struct NavidromeSongPathResolver {
    identity: NavidromeIdentityService,
    library: Arc<dyn ILocalLibraryService>,
    http: reqwest::Client,
    // The Subsonic and library settings, read at the point of use.
    settings: Arc<SettingsStore>,
    music_folder: MusicFolder,
    scope: OnceLock<Arc<crate::services::family::ScopeResolver>>,
}

/// The library's folders as both modes see them: the music folder and, while personal libraries
/// exist, the Family members folder. Consumers hold this, never the resolver itself.
pub trait LibraryRoots: Send + Sync {
    /// The allowed library root (`music_root` or external `members_root`) that strictly contains
    /// `path`.
    fn root_for(&self, path: &str) -> Option<String>;
}

impl LibraryRoots for NavidromeSongPathResolver {
    fn root_for(&self, path: &str) -> Option<String> {
        NavidromeSongPathResolver::root_for(self, path)
    }
}

impl NavidromeSongPathResolver {
    pub fn new(
        identity: NavidromeIdentityService,
        library: Arc<dyn ILocalLibraryService>,
        http: reqwest::Client,
        settings: Arc<SettingsStore>,
    ) -> Self {
        let music_folder = MusicFolder::with_identity(&settings, identity.clone());
        NavidromeSongPathResolver {
            identity,
            library,
            http,
            settings,
            music_folder,
            scope: OnceLock::new(),
        }
    }

    /// Uses the app's shared music folder instead of the one constructed in [`Self::new`].
    pub fn with_music_folder(mut self, music_folder: MusicFolder) -> Self {
        self.music_folder = music_folder;
        self
    }

    /// Connects the Family scope resolver so external member folders (`Family:MembersPath`)
    /// stay allowed whenever personal libraries exist (even after Family is turned off).
    pub fn set_scope(&self, scope: Arc<crate::services::family::ScopeResolver>) {
        let _ = self.scope.set(scope);
    }

    /// Whether Family personal libraries exist on this server.
    pub fn keeps_shared(&self) -> bool {
        self.scope
            .get()
            .map_or_else(|| self.settings.current().family.enabled, |s| s.keeps_shared())
    }

    /// The resolved Family members folder when personal libraries exist.
    pub fn members_root(&self) -> Option<String> {
        if !self.keeps_shared() {
            return None;
        }
        let music = self.music_root();
        let members = crate::services::family::members_place::resolve_in(&self.settings.current(), &music);
        (!members.trim().is_empty()).then_some(members)
    }

    /// Every distinct root allowed to hold songs: the music root, plus the Family members root
    /// when personal libraries exist and live outside the music root.
    pub fn allowed_roots(&self) -> Vec<String> {
        let music = self.music_root();
        let mut roots = vec![music.clone()];
        if let Some(members) = self.members_root()
            && !is_inside(&get_full_path(&members), &music)
            && get_full_path(&members) != get_full_path(&music)
        {
            roots.push(members);
        }
        roots
    }

    /// The allowed root (`music_root` or external `members_root`) that strictly contains `path`.
    pub fn root_for(&self, path: &str) -> Option<String> {
        let full = get_full_path(path);
        let music = self.music_root();
        if is_inside(&full, &music) {
            return Some(music);
        }
        if let Some(members) = self.members_root()
            && is_inside(&full, &members)
        {
            return Some(members);
        }
        None
    }

    /// Whether `path` lies strictly inside an allowed library root.
    pub fn is_allowed(&self, path: &str) -> bool {
        self.root_for(path).is_some()
    }

    /// Whether `path` sits inside FamilyPool's internal `.pool/` or `.kept/` storage folders.
    /// Songs must never resolve directly to internal pool or kept-aside paths, and pool-internal
    /// trash manifests must never appear as user songs in Recently removed.
    pub fn is_pool_internal(&self, path: &str) -> bool {
        let full = get_full_path(path);
        let music = self.music_root();
        let members = crate::services::family::members_place::resolve_in(&self.settings.current(), &music);
        if members.trim().is_empty() {
            return false;
        }
        let members_full = get_full_path(&members);
        let trimmed = members_full.trim_end_matches('/');
        let pool_dir = format!("{trimmed}/{}", crate::services::family::pool::POOL_FOLDER);
        let kept_dir = format!("{trimmed}/{}", crate::services::family::pool::KEPT_FOLDER);
        full == pool_dir || is_inside(&full, &pool_dir) || full == kept_dir || is_inside(&full, &kept_dir)
    }

    fn base_url(&self) -> Option<String> {
        self.settings
            .current()
            .subsonic
            .url
            .clone()
            .filter(|u| !u.trim().is_empty())
    }

    /// Resolve a Navidrome-local song id to a file on Octo's disk, or `None`.
    ///
    /// `None` is a first-class outcome, not an error: an unresolvable id has to make whatever
    /// asked for it a visible no-op. Never return a path that only looks right. Navidrome's
    /// Subsonic `path` is SYNTHESISED FROM TAGS unless the calling player has ReportRealPath set
    /// (it defaults off), so on a library whose filenames are not tag-derived it can name a file
    /// that exists and is a DIFFERENT recording.
    pub async fn resolve(&self, navidrome_id: &str) -> Option<ResolvedSongFile> {
        let legs = self.resolve_legs(navidrome_id).await;
        if let Some(found) = &legs.found {
            return Some(found.clone());
        }
        self.resolve_guess(navidrome_id, &legs).await
    }

    /// The file Navidrome's two answers prove, native first, with nothing guessed from tags.
    pub async fn resolve_legs(&self, navidrome_id: &str) -> Legs {
        if navidrome_id.trim().is_empty() {
            return Legs::default();
        }

        let root = self.music_root();

        let native = self.try_native(navidrome_id).await;
        if let Some(found) = native.as_ref().and_then(|c| self.verify(c, &root, false)) {
            return Legs {
                found: Some(found),
                native,
                subsonic: None,
            };
        }

        let subsonic = self.try_subsonic(navidrome_id).await;
        let found = subsonic.as_ref().and_then(|c| self.verify(c, &root, false));
        Legs {
            found,
            native,
            subsonic,
        }
    }

    /// What is left when [`Self::resolve_legs`] proved nothing: Octo's own record of where it put
    /// a file with the tags a leg carried (both legs carry them even when their path is wrong, so
    /// whichever answered is used). A guess from tags, never a proof.
    pub async fn resolve_guess(&self, navidrome_id: &str, legs: &Legs) -> Option<ResolvedSongFile> {
        if navidrome_id.trim().is_empty() {
            return None;
        }
        let root = self.music_root();
        if let Some(tags) = legs.native.as_ref().or(legs.subsonic.as_ref())
            && let Some(found) = self.try_local_mappings(tags, &root).await
        {
            return Some(found);
        }

        warn!(
            "Library: could not resolve Navidrome id {navidrome_id} to a file under {root} (native={}, subsonic={}). No action taken.",
            legs.native
                .as_ref()
                .and_then(|c| c.raw_path.as_deref())
                .unwrap_or("-"),
            legs.subsonic
                .as_ref()
                .and_then(|c| c.raw_path.as_deref())
                .unwrap_or("-"),
        );
        None
    }

    /// Reads `(title, artist, album)` from Navidrome without touching any filesystem path.
    pub async fn song_tags(&self, navidrome_id: &str) -> Option<(String, String, String)> {
        if navidrome_id.trim().is_empty() {
            return None;
        }
        let candidate = match self.try_native(navidrome_id).await {
            Some(c) => Some(c),
            None => self.try_subsonic(navidrome_id).await,
        }?;
        Some((candidate.title, candidate.artist, candidate.album))
    }

    /// Pass-gated [`Self::resolve`]: routes every filesystem check through `passes`.
    pub async fn resolve_with_pass(
        &self,
        passes: &PassSet,
        navidrome_id: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        let legs = self.resolve_legs_with_pass(passes, navidrome_id).await?;
        if let Some(found) = legs.found {
            return Ok(Some(found));
        }
        self.resolve_guess_with_pass(passes, navidrome_id, &legs).await
    }

    /// Pass-gated [`Self::resolve_legs`].
    pub async fn resolve_legs_with_pass(
        &self,
        passes: &PassSet,
        navidrome_id: &str,
    ) -> Result<Legs, GatedFsError> {
        if navidrome_id.trim().is_empty() {
            return Ok(Legs::default());
        }
        let root = self.music_root();

        let native = self.try_native(navidrome_id).await;
        if let Some(c) = native.as_ref()
            && let Some(found) = self.verify_with_pass(passes, c, &root, false).await?
        {
            return Ok(Legs {
                found: Some(found),
                native,
                subsonic: None,
            });
        }

        let subsonic = self.try_subsonic(navidrome_id).await;
        let found = match subsonic.as_ref() {
            Some(c) => self.verify_with_pass(passes, c, &root, false).await?,
            None => None,
        };
        Ok(Legs {
            found,
            native,
            subsonic,
        })
    }

    /// Pass-gated [`Self::resolve_guess`].
    pub async fn resolve_guess_with_pass(
        &self,
        passes: &PassSet,
        navidrome_id: &str,
        legs: &Legs,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        if navidrome_id.trim().is_empty() {
            return Ok(None);
        }
        let root = self.music_root();
        if let Some(tags) = legs.native.as_ref().or(legs.subsonic.as_ref())
            && let Some(found) = self.try_local_mappings_with_pass(passes, tags, &root).await?
        {
            return Ok(Some(found));
        }

        warn!(
            "Library: could not resolve Navidrome id {navidrome_id} to a file under {root} (native={}, subsonic={}). No action taken.",
            legs.native
                .as_ref()
                .and_then(|c| c.raw_path.as_deref())
                .unwrap_or("-"),
            legs.subsonic
                .as_ref()
                .and_then(|c| c.raw_path.as_deref())
                .unwrap_or("-"),
        );
        Ok(None)
    }

    /// Navidrome's own view: `mf.Path`, which is library-relative, plus `libraryPath`. This is
    /// the real path and never a fakePath. Uses the admin JWT because that is the only standing
    /// native credential Octo has; the endpoint itself is not admin-only today.
    async fn try_native(&self, id: &str) -> Option<Candidate> {
        self.native_answer(id).await.flatten()
    }

    /// [`Self::try_native`], telling no readable answer (None: no Navidrome address, no admin
    /// sign-in, a request that failed, a status other than success or 404, a body that does not
    /// parse) from an answer (Some): the song, or None for a 404.
    async fn native_answer(&self, id: &str) -> Option<Option<Candidate>> {
        let base_url = self.base_url()?;
        let jwt = self.identity.ensure_admin_jwt().await.filter(|j| !j.is_empty())?;

        let url = format!(
            "{}/api/song/{}",
            base_url.trim_end_matches('/'),
            escape_data_string(id)
        );
        let result: Result<Option<Option<Candidate>>, String> = async {
            let mut response = self.get_native(&url, &jwt).await?;
            if response.status() == StatusCode::UNAUTHORIZED {
                // An expired admin token: log in again once, rather than treating every song as
                // unresolvable until someone happens to open the dashboard.
                self.identity.invalidate_admin_jwt(&jwt);
                let Some(fresh) = self
                    .identity
                    .ensure_admin_jwt()
                    .await
                    .filter(|f| !f.is_empty() && *f != jwt)
                else {
                    return Ok(None);
                };
                response = self.get_native(&url, &fresh).await?;
            }
            if response.status() == StatusCode::NOT_FOUND {
                return Ok(Some(None));
            }
            if !response.status().is_success() {
                return Ok(None);
            }
            let body = response.bytes().await.map_err(|e| e.to_string())?;
            let document: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            Self::from_json(&document, id, PathSource::NativeApi, Some("libraryPath")).map(Some)
        }
        .await;
        match result {
            Ok(answer) => answer,
            Err(message) => {
                debug!("native song lookup failed for {id}: {message}");
                None
            }
        }
    }

    async fn get_native(&self, url: &str, jwt: &str) -> Result<reqwest::Response, String> {
        self.http
            .get(url)
            .header("X-Nd-Authorization", format!("Bearer {jwt}"))
            .send()
            .await
            .map_err(|e| e.to_string())
    }

    /// The Navidrome id of a file Octo just placed: search3 for its artist and title, keep the
    /// hits of exactly this file's size, and take the one whose VERIFIED path is this file.
    /// `None` until Navidrome has scanned it. The size filter is what keeps a common title from
    /// costing a native lookup per hit.
    pub async fn find_id_by_path(&self, artist: &str, title: &str, absolute_path: &str) -> Option<String> {
        let base_url = self.base_url()?;
        let metadata = std::fs::metadata(absolute_path).ok().filter(|m| m.is_file())?;
        let (user, token, salt) = self.identity.get_scan_auth()?;

        let size = metadata.len() as i64;
        let target = get_full_path(absolute_path);
        let result: Result<Option<String>, String> = async {
            let url = format!(
                "{}/rest/search3?f=json&c=octo&v=1.16.1&query={}&songCount=20&albumCount=0&artistCount=0&u={}&t={token}&s={salt}",
                base_url.trim_end_matches('/'),
                escape_data_string(format!("{artist} {title}").trim()),
                escape_data_string(&user),
            );
            let response = self.http.get(&url).send().await.map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Ok(None);
            }
            let body = response.bytes().await.map_err(|e| e.to_string())?;
            let document: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            let Some(Value::Array(songs)) = document
                .get("subsonic-response")
                .and_then(|e| e.get("searchResult3"))
                .and_then(|r| r.get("song"))
            else {
                return Ok(None);
            };

            let mut candidates = Vec::new();
            for song in songs {
                let same_size = match song.get("size") {
                    Some(Value::Number(n)) => n.as_i64().ok_or("a size too large for Int64")? == size,
                    _ => true,
                };
                if !same_size {
                    continue;
                }
                match song.get("id") {
                    Some(Value::String(id)) if !id.is_empty() => candidates.push(id.clone()),
                    Some(Value::String(_)) | Some(Value::Null) | None => {}
                    Some(_) => return Err("an id that is not a string".to_string()),
                }
            }

            for id in candidates {
                if let Some(resolved) = self.resolve(&id).await
                    && get_full_path(&resolved.absolute_path) == target
                {
                    return Ok(Some(id));
                }
            }
            Ok(None)
        }
        .await;
        result.unwrap_or_else(|message| {
            debug!("could not find the Navidrome id of {absolute_path}: {message}");
            None
        })
    }

    /// Whether Navidrome has this id as a present song at exactly this file: not missing,
    /// at this path, at this size. The size proves it read the file after it moved in, since a
    /// replacement at the original's own path is still the old row until the scan.
    pub async fn shows_at(&self, navidrome_id: &str, absolute_path: &str) -> bool {
        self.answers_at(navidrome_id, absolute_path).await == Some(true)
    }

    /// [`Self::shows_at`] in three answers: Some(true) when Navidrome shows the id at this file,
    /// Some(false) when it answered and does not (a 404, missing, another file or another size),
    /// None when no readable answer came.
    pub async fn answers_at(&self, navidrome_id: &str, absolute_path: &str) -> Option<bool> {
        let song = self.native_answer(navidrome_id).await?;
        Some(self.shows(song.as_ref(), &self.music_root(), absolute_path))
    }

    pub(crate) fn shows(&self, song: Option<&Candidate>, root: &str, absolute_path: &str) -> bool {
        song.filter(|s| !s.missing)
            .and_then(|s| self.verify(s, root, true))
            .is_some_and(|resolved| get_full_path(&resolved.absolute_path) == get_full_path(absolute_path))
    }

    /// Pass-gated [`Self::shows_at`].
    pub async fn shows_at_with_pass(
        &self,
        passes: &PassSet,
        navidrome_id: &str,
        absolute_path: &str,
    ) -> Result<bool, GatedFsError> {
        Ok(self
            .answers_at_with_pass(passes, navidrome_id, absolute_path)
            .await?
            == Some(true))
    }

    /// Pass-gated [`Self::answers_at`].
    pub async fn answers_at_with_pass(
        &self,
        passes: &PassSet,
        navidrome_id: &str,
        absolute_path: &str,
    ) -> Result<Option<bool>, GatedFsError> {
        let Some(song) = self.native_answer(navidrome_id).await else {
            return Ok(None);
        };
        let Some(song) = song.filter(|s| !s.missing) else {
            return Ok(Some(false));
        };
        let root = self.music_root();
        let matched = self
            .verify_with_pass(passes, &song, &root, true)
            .await?
            .is_some_and(|resolved| get_full_path(&resolved.absolute_path) == get_full_path(absolute_path));
        Ok(Some(matched))
    }

    /// Subsonic getSong with Octo's admin triplet.
    ///
    /// The `path` here is `fakePath(mf)`, synthesised from TAGS as Artist/Album/NN - Title.ext,
    /// unless the calling player has ReportRealPath set, which defaults off. It is therefore a
    /// HINT, and it is only ever accepted after `verify` matches the byte size.
    async fn try_subsonic(&self, id: &str) -> Option<Candidate> {
        let base_url = self.base_url()?;
        let (user, token, salt) = self.identity.get_scan_auth()?;

        let result: Result<Option<Candidate>, String> = async {
            let url = format!(
                "{}/rest/getSong?f=json&c=octo&v=1.16.1&id={}&u={}&t={token}&s={salt}",
                base_url.trim_end_matches('/'),
                escape_data_string(id),
                escape_data_string(&user),
            );
            let response = self.http.get(&url).send().await.map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Ok(None);
            }
            let body = response.bytes().await.map_err(|e| e.to_string())?;
            let document: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
            let Some(song) = document.get("subsonic-response").and_then(|e| e.get("song")) else {
                return Ok(None);
            };
            Self::from_json(song, id, PathSource::SubsonicGetSong, None)
        }
        .await;
        result.unwrap_or_else(|message| {
            debug!("subsonic song lookup failed for {id}: {message}");
            None
        })
    }

    /// Last resort: Octo's own record of where it put a file, matched on artist, title and
    /// album. Only covers downloads Octo made, which is the common case for the mistakes this
    /// exists to fix.
    async fn try_local_mappings(&self, tags: &Candidate, root: &str) -> Option<ResolvedSongFile> {
        let mapping = self
            .library
            .find_mapping_by_tags(Some(&tags.artist), Some(&tags.title), Some(&tags.album))
            .await?;
        if mapping.local_path.is_empty() {
            return None;
        }

        let full = get_full_path(&mapping.local_path);
        if (!is_inside(&full, root) && !self.is_allowed(&full)) || self.is_pool_internal(&full) {
            return None;
        }
        let metadata = std::fs::metadata(&full).ok().filter(|m| m.is_file())?;
        Some(ResolvedSongFile {
            navidrome_id: tags.id.clone(),
            suffix: extension(&full),
            absolute_path: full,
            size_bytes: metadata.len() as i64,
            title: tags.title.clone(),
            artist: tags.artist.clone(),
            album: tags.album.clone(),
            duration_seconds: tags.duration,
            source: PathSource::LocalMappings,
            album_artist: None,
            raw_path: None,
            library_id: None,
        })
    }

    async fn try_local_mappings_with_pass(
        &self,
        passes: &PassSet,
        tags: &Candidate,
        root: &str,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        let Some(mapping) = self
            .library
            .find_mapping_by_tags_with_pass(Some(&tags.artist), Some(&tags.title), Some(&tags.album), passes)
            .await
            .map_err(|err| match err.downcast::<GatedFsError>() {
                Ok(gated) => gated,
                Err(other) => GatedFsError::UnrootedIo {
                    op: "find_mapping_by_tags",
                    path: PathBuf::from(root),
                    source: std::io::Error::other(other),
                },
            })?
        else {
            return Ok(None);
        };
        if mapping.local_path.is_empty() {
            return Ok(None);
        }

        let full = get_full_path(&mapping.local_path);
        if !is_inside(&full, root) {
            return Ok(None);
        }
        let child = passes.for_child();
        let probe = full.clone();
        let stat = match gated_fs::run_blocking(move || gated_fs::stat(&child, &probe)).await {
            Ok(stat) if stat.is_file() => stat,
            Ok(_) => return Ok(None),
            Err(err) if err.is_not_found() => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(ResolvedSongFile {
            navidrome_id: tags.id.clone(),
            suffix: extension(&full),
            absolute_path: full,
            size_bytes: stat.len() as i64,
            title: tags.title.clone(),
            artist: tags.artist.clone(),
            album: tags.album.clone(),
            duration_seconds: tags.duration,
            source: PathSource::LocalMappings,
            album_artist: None,
            raw_path: None,
            library_id: None,
        }))
    }

    /// Turn a candidate into a `ResolvedSongFile`, or `None`. Four checks, all required:
    ///
    ///   1. The path resolves INSIDE the music root, which blocks "../" and an absolute path
    ///      from a differently-mounted Navidrome pointing at Octo's own config directory.
    ///   2. The file exists.
    ///   3. Its byte size equals the size Navidrome reported.
    ///   4. Its extension equals the suffix Navidrome reported.
    ///
    /// (3) is the one that matters. Navidrome's fakePath is built from tags, so on a library
    /// whose filenames do NOT come from its tags it can name a real, DIFFERENT file. Two
    /// distinct audio files agreeing byte-for-byte on length is not a thing that happens by
    /// accident.
    pub(crate) fn verify(&self, candidate: &Candidate, root: &str, quiet: bool) -> Option<ResolvedSongFile> {
        for attempt in Self::candidate_paths(candidate, root) {
            let full = get_full_path(&attempt);

            if (!is_inside(&full, root) && !self.is_allowed(&full)) || self.is_pool_internal(&full) {
                continue;
            }

            let Some(metadata) = std::fs::metadata(&full).ok().filter(|m| m.is_file()) else {
                continue;
            };
            let length = metadata.len() as i64;

            if candidate.size > 0 && length != candidate.size {
                if !quiet {
                    warn!(
                        "Library: {full} exists but is {length} bytes and Navidrome reports {}. Refusing it, because a path built from tags can name a different file.",
                        candidate.size
                    );
                }
                continue;
            }

            if !candidate.suffix.is_empty() && !extension(&full).eq_ignore_ascii_case(&candidate.suffix) {
                continue;
            }

            return Some(ResolvedSongFile {
                navidrome_id: candidate.id.clone(),
                absolute_path: full,
                size_bytes: length,
                title: candidate.title.clone(),
                artist: candidate.artist.clone(),
                album: candidate.album.clone(),
                suffix: candidate.suffix.clone(),
                duration_seconds: candidate.duration,
                source: candidate.source,
                album_artist: candidate.album_artist.clone(),
                // Only the native answer carries Navidrome's real path; the Subsonic one is built from tags.
                raw_path: candidate
                    .raw_path
                    .clone()
                    .filter(|_| candidate.source == PathSource::NativeApi),
                library_id: candidate.library_id,
            });
        }
        None
    }

    /// The file a row of Navidrome's song list is, proved the way a native answer is: its path
    /// joined onto its library and the music folder, inside the music folder, present, as large as
    /// the row says and with its suffix. Asks nobody.
    pub fn verify_row(&self, row: &LibrarySongRow) -> Option<ResolvedSongFile> {
        self.verify(&row_candidate(row), &self.music_root(), true)
    }

    /// A row verified strictly under a caller-provided read-only absolute root, such as Octo's
    /// isolated Sonic analysis mount (`OCTO_SONIC_LIBRARY_ROOT`). The normal download/library root
    /// remains unchanged.
    pub fn verify_row_at_root(&self, row: &LibrarySongRow, root: &Path) -> Option<ResolvedSongFile> {
        verify_row_in_root(row, root, |path| self.is_pool_internal(path))
    }

    /// Where a row's file is on disk, whatever size it has now: the same proof as
    /// [`Self::verify_row`] without the size, for a file that was written since the row was read.
    /// Only the row's own folder is tried (a shorter tail of its path is not, since the size is
    /// what makes a tail safe). Asks nobody.
    pub fn row_path(&self, row: &LibrarySongRow) -> Option<String> {
        let candidate = Candidate {
            size: 0,
            ..row_candidate(row)
        };
        self.verify(&candidate, &self.music_root(), true)
            .map(|file| file.absolute_path)
    }

    /// Every way the reported path can be joined onto a real directory, in confidence order.
    /// libraryPath first because it is Navidrome's own root and is correct when the two
    /// containers share a mount; then Octo's effective root, which is what the shipped compose
    /// file produces since both mount the same directory at /music; then a rooted path as given;
    /// then the path's shorter tails under the music root.
    pub(crate) fn candidate_paths(candidate: &Candidate, root: &str) -> Vec<String> {
        let mut paths = Vec::new();
        let Some(raw_path) = candidate.raw_path.as_deref().filter(|p| !p.trim().is_empty()) else {
            return paths;
        };

        // Navidrome reports '/' separators regardless of host. Convert to the platform's own
        // before combining, so a yielded path is not a mix of both and a log line is readable.
        let normalized = raw_path.replace('\\', "/");
        let segments: Vec<&str> = normalized
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return paths;
        }

        let relative = segments.join("/");

        if let Some(library_path) = candidate.library_path.as_deref().filter(|l| !l.is_empty())
            && Path::new(library_path).is_dir()
        {
            paths.push(combine(library_path, &relative));
        }

        paths.push(combine(root, &relative));

        if raw_path.starts_with('/') {
            paths.push(raw_path.to_string()); // same mount point
        }
        // A different mount, or a Navidrome library root above the music root
        // (`trending/octo/Artist/x.flac` for a file at `<root>/Artist/x.flac`): every tail of the
        // path under the music root, longest first, so a file at any depth (a flat
        // `Artist - Title`, an `Artist/Album/Disc 2/` one) is found whatever the other side's own
        // folders were. Only with a reported size, since a shorter tail can name a different song
        // of the same file name and the size check is what refuses it.
        if candidate.size > 0 {
            for start in 1..segments.len() {
                let tail = combine(root, &segments[start..].join("/"));
                if !paths.contains(&tail) {
                    paths.push(tail);
                }
            }
        }
        paths
    }

    /// Pass-gated [`Self::verify`]: checks candidate paths and file metadata through `passes`.
    pub(crate) async fn verify_with_pass(
        &self,
        passes: &PassSet,
        candidate: &Candidate,
        root: &str,
        quiet: bool,
    ) -> Result<Option<ResolvedSongFile>, GatedFsError> {
        for attempt in Self::candidate_paths_with_pass(passes, candidate, root).await? {
            let full = get_full_path(&attempt);

            if !is_inside(&full, root) {
                continue;
            }

            let child = passes.for_child();
            let probe = full.clone();
            let stat = match gated_fs::run_blocking(move || gated_fs::stat(&child, &probe)).await {
                Ok(stat) if stat.is_file() => stat,
                Ok(_) => continue,
                Err(err) if err.is_not_found() => continue,
                Err(err) => return Err(err),
            };
            let length = stat.len() as i64;

            if candidate.size > 0 && length != candidate.size {
                if !quiet {
                    warn!(
                        "Library: {full} exists but is {length} bytes and Navidrome reports {}. Refusing it, because a path built from tags can name a different file.",
                        candidate.size
                    );
                }
                continue;
            }

            if !candidate.suffix.is_empty() && !extension(&full).eq_ignore_ascii_case(&candidate.suffix) {
                continue;
            }

            return Ok(Some(ResolvedSongFile {
                navidrome_id: candidate.id.clone(),
                absolute_path: full,
                size_bytes: length,
                title: candidate.title.clone(),
                artist: candidate.artist.clone(),
                album: candidate.album.clone(),
                suffix: candidate.suffix.clone(),
                duration_seconds: candidate.duration,
                source: candidate.source,
                album_artist: candidate.album_artist.clone(),
                raw_path: candidate
                    .raw_path
                    .clone()
                    .filter(|_| candidate.source == PathSource::NativeApi),
                library_id: candidate.library_id,
            }));
        }
        Ok(None)
    }

    /// Pass-gated [`Self::candidate_paths`]: routes Navidrome's reported `libraryPath` check by
    /// whether it lies under a gated root (`gated_fs::is_dir` on a blocking thread) or outside
    /// every gated root (`gated_fs::unrooted_with_roots` on a blocking thread under a scoped
    /// `UNROOTED` allowlist guard).
    pub(crate) async fn candidate_paths_with_pass(
        passes: &PassSet,
        candidate: &Candidate,
        root: &str,
    ) -> Result<Vec<String>, GatedFsError> {
        let mut paths = Vec::new();
        let Some(raw_path) = candidate.raw_path.as_deref().filter(|p| !p.trim().is_empty()) else {
            return Ok(paths);
        };

        let normalized = raw_path.replace('\\', "/");
        let segments: Vec<&str> = normalized
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segments.is_empty() {
            return Ok(paths);
        }

        let relative = segments.join("/");

        if let Some(library_path) = candidate.library_path.as_deref().filter(|l| !l.is_empty()) {
            let is_dir = match passes.roots().match_path(Path::new(library_path)) {
                RootMatch::Under { .. } => {
                    let child = passes.for_child();
                    let lp = PathBuf::from(library_path);
                    gated_fs::run_blocking(move || gated_fs::is_dir(&child, &lp)).await?
                }
                RootMatch::Outside { normalized } => {
                    let _guard = UNROOTED.allow(&normalized);
                    gated_fs::unrooted_with_roots(passes.roots(), &normalized, None, |p| Ok(p.is_dir()))
                        .await?
                }
                RootMatch::Escaped { .. } => false,
            };
            if is_dir {
                paths.push(combine(library_path, &relative));
            }
        }

        paths.push(combine(root, &relative));

        if raw_path.starts_with('/') {
            paths.push(raw_path.to_string());
        }
        if candidate.size > 0 {
            for start in 1..segments.len() {
                let tail = combine(root, &segments[start..].join("/"));
                if !paths.contains(&tail) {
                    paths.push(tail);
                }
            }
        }
        Ok(paths)
    }

    /// The music root, read through the shared [`MusicFolder`] the downloader uses so the
    /// resolver and writers never disagree about where the library lives.
    pub fn music_root(&self) -> String {
        self.music_folder.current_string()
    }

    /// A candidate from a song object. `Err` for a size or duration that is not a number, which
    /// its callers take as a failed lookup.
    pub(crate) fn from_json(
        element: &Value,
        id: &str,
        source: PathSource,
        library_path_property: Option<&str>,
    ) -> Result<Option<Candidate>, String> {
        if !element.is_object() {
            return Ok(None);
        }
        let number = |name: &str| -> Result<Option<&serde_json::Number>, String> {
            match element.get(name) {
                None => Ok(None),
                Some(Value::Number(n)) => Ok(Some(n)),
                Some(_) => Err(format!(
                    "The requested operation requires an element of type 'Number' ({name})."
                )),
            }
        };
        Ok(Some(Candidate {
            id: id.to_string(),
            raw_path: text(element, "path"),
            library_path: library_path_property.and_then(|p| text(element, p)),
            size: number("size")?.and_then(serde_json::Number::as_i64).unwrap_or(0),
            title: text(element, "title").unwrap_or_default(),
            artist: text(element, "artist").unwrap_or_default(),
            album: text(element, "album").unwrap_or_default(),
            suffix: text(element, "suffix").unwrap_or_default(),
            // Navidrome's native API sends seconds with a fraction (301.37); Subsonic's getSong
            // whole ones.
            duration: number("duration")?
                .and_then(serde_json::Number::as_f64)
                .filter(|secs| *secs > 0.0)
                .and_then(|secs| i32::try_from(secs.round() as i64).ok()),
            source,
            missing: element.get("missing") == Some(&Value::Bool(true)),
            album_artist: text(element, "albumArtist"),
            // Only the native answer (the one with a library path) says which library.
            library_id: library_path_property.and(library_id_of(element)),
        }))
    }
}

/// The library a song is in: the number Navidrome sends, or its text.
fn library_id_of(element: &Value) -> Option<i64> {
    match element.get("libraryId")? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A row of the song list as the candidate its own fields make.
fn row_candidate(row: &LibrarySongRow) -> Candidate {
    Candidate {
        id: row.id.clone(),
        raw_path: Some(row.path.clone()),
        library_path: row.library_path.clone(),
        size: row.size,
        title: row.title.clone(),
        artist: row.artist.clone(),
        album: row.album.clone().unwrap_or_default(),
        suffix: row.suffix.clone(),
        duration: row.duration,
        source: PathSource::NativeApi,
        missing: false,
        album_artist: row.album_artist.clone(),
        library_id: row.library_id,
    }
}

fn text(element: &Value, name: &str) -> Option<String> {
    match element.get(name)? {
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// A relative `b` joined onto `a` with one separator.
fn combine(a: &str, b: &str) -> String {
    if a.is_empty() {
        b.to_string()
    } else if a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// The full path: rooted against the working directory, `.` and `..` resolved lexically
/// (no symbolic links followed), repeated separators collapsed. A trailing separator is kept.
pub(crate) fn get_full_path(path: &str) -> String {
    let joined = if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut parts: Vec<String> = Vec::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut full = format!("/{}", parts.join("/"));
    if path.ends_with('/') && full != "/" {
        full.push('/');
    }
    full
}

/// Whether the full path is strictly under the root (the root itself is not inside it).
pub(crate) fn is_inside(full: &str, root: &str) -> bool {
    let normalized = format!("{}/", get_full_path(root).trim_end_matches('/'));
    full.starts_with(&normalized)
}

/// The extension without its dot: the text after the file name's last dot, empty when there is
/// none or the name ends with it.
fn extension(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(dot) if dot + 1 < name.len() => name[dot + 1..].trim_start_matches('.').to_string(),
        _ => String::new(),
    }
}

/// Verifies `row` strictly inside the caller-provided absolute directory `root`.
///
/// Candidates are built exclusively under `root` (never probing `row.library_path` or a bare
/// absolute `row.path`), canonicalized directly on `Path` to reject symlink escapes and `..`
/// traversals on both Unix and Windows, and returned with `root` as the prefix so container mount
/// paths (including symlinked mount roots) stay aligned with sidecars like `octo-sonic`.
pub(crate) fn verify_row_in_root(
    row: &LibrarySongRow,
    root: &Path,
    is_pool_internal: impl Fn(&str) -> bool,
) -> Option<ResolvedSongFile> {
    if !root.is_absolute() {
        return None;
    }
    let canonical_root = root.canonicalize().ok()?;
    if !canonical_root.is_dir() {
        return None;
    }
    let candidate = row_candidate(row);
    let raw_path = candidate.raw_path.as_deref().filter(|p| !p.trim().is_empty())?;
    let normalized = raw_path.replace('\\', "/");
    let segments: Vec<&str> = normalized
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() || segments.contains(&"..") {
        return None;
    }

    let mut attempts = Vec::new();
    attempts.push(root.join(segments.join("/")));
    if candidate.size > 0 {
        for start in 1..segments.len() {
            let tail = root.join(segments[start..].join("/"));
            if !attempts.contains(&tail) {
                attempts.push(tail);
            }
        }
    }

    for attempt in attempts {
        let Ok(canonical) = attempt.canonicalize() else {
            continue;
        };
        let Ok(relative) = canonical.strip_prefix(&canonical_root) else {
            continue;
        };
        if relative.as_os_str().is_empty() {
            continue;
        }
        let Some(resolved_path) = root.join(relative).into_os_string().into_string().ok() else {
            continue;
        };
        if is_pool_internal(&resolved_path) {
            continue;
        }
        let Some(metadata) = std::fs::metadata(&canonical).ok().filter(|m| m.is_file()) else {
            continue;
        };
        let length = metadata.len() as i64;
        if candidate.size > 0 && length != candidate.size {
            continue;
        }
        if !candidate.suffix.is_empty() && !extension(&resolved_path).eq_ignore_ascii_case(&candidate.suffix)
        {
            continue;
        }
        return Some(ResolvedSongFile {
            navidrome_id: candidate.id.clone(),
            absolute_path: resolved_path,
            size_bytes: length,
            title: candidate.title.clone(),
            artist: candidate.artist.clone(),
            album: candidate.album.clone(),
            suffix: candidate.suffix.clone(),
            duration_seconds: candidate.duration,
            source: candidate.source,
            album_artist: candidate.album_artist.clone(),
            raw_path: candidate
                .raw_path
                .clone()
                .filter(|_| candidate.source == PathSource::NativeApi),
            library_id: candidate.library_id,
        });
    }
    None
}

#[cfg(test)]
#[path = "navidrome_song_path_resolver_tests.rs"]
mod tests;
