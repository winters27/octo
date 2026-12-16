//! In-process OpenSubsonic/Subsonic library server backed by Octo's own `library.db`,
//! `accounts.db`, and `userdata.db`.
//!
//! Mounted as `LocalUpstream` inside `SubsonicProxyService`. When `Server:Mode` is
//! `ServerMode::Octo`, every Subsonic relay (`relay`, `relay_safe`, `relay_dated_image`,
//! `relay_raw`, `relay_stream`, `relay_download`, `relay_transcode_stream`, `relay_head`,
//! `relay_cover_art`, `open_audio_stream`, `relay_events`) routes here in-process with zero
//! external Navidrome URL.

pub mod artist_info;
mod conversions;
pub mod cover;
pub mod folder_scope;
mod from_library;
mod idle_cutoff;
pub mod in_process;
pub mod lyrics;
pub mod media;
mod native_api;
pub mod os_fields;
pub mod query;
pub mod response;
mod shuffles;
mod smart_changes;
mod song_length;
pub mod transcode;
mod zip_download;

#[cfg(test)]
mod conversions_tests;
#[cfg(test)]
mod folder_scope_tests;
#[cfg(test)]
mod in_process_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod zip_download_tests;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt, TryStreamExt};
use indexmap::IndexMap;
use octo_core::settings::SettingsStore;
use tracing::warn;

use crate::controllers::admin::libraries::MAIN_LIBRARY_ID;
use crate::services::accounts::{
    AccountAuthOutcome, AccountService, CreateUserInput, Principal, UpdateUserInput, UserRoles,
    decode_subsonic_password, extract_bearer_header,
};
use crate::services::common::StarOnArrival;
use crate::services::family::public_address::normalize_address;
use crate::services::i_download_service::DirectStreamInfo;
use crate::services::manage::item_pictures::{self, PictureOf, Shown};
use crate::services::manage::service::{ManageClock, SystemClock};
use crate::services::manage::smart::{SmartRead, duration_of, matching};
use crate::services::outside_music::OUTSIDE_OFF;
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::service::OwnLibraryService;
use crate::services::playlist_files;
use crate::services::prefetch::converted_copies::ConvertedCopies;
use crate::services::soulseek::ExternalIdRegistry;
use crate::services::subsonic::subsonic_proxy_service::{
    LocalUpstream, RawRelayResult, RelayError, RelayResponse,
};
use crate::services::user_data::{
    ExternalTrackRecord, ItemType, NowPlayingSnapshot, PlayQueueRecord, PlaylistRecord, UpdatePlaylistPatch,
    UserDataError, UserDataService, format_utc,
};

use self::conversions::{ConversionAsk, Conversions};
use self::query::{
    AlbumItem, AlbumListQuery, AlbumListSort, ArtistItem, LibraryQuery, LibraryScope, QueryError,
    RandomSongsQuery, ReplayGainItem, ResolvedSongFile, SearchQuery, SongItem, format_ms_utc,
};
use self::response::{PlayQueueView, PlaylistView, RenderedReply, ShareView, WireFormat};
use self::transcode::{StreamPlan, TranscodeClientInfo};

/// How long a share lasts when the app that makes it names no end, as in Navidrome. Octo's own
/// apps ask, and name none for "Never".
const SHARE_LASTS: chrono::Duration = chrono::Duration::days(365);

/// The deepest `songOffset` a search reads, so a walk of a whole library reaches its last page.
pub const MAX_SONG_OFFSET: usize = 1_000_000;

fn scope_union(a: &LibraryScope, b: &LibraryScope) -> LibraryScope {
    match (a, b) {
        (LibraryScope::All, _) | (_, LibraryScope::All) => LibraryScope::All,
        (LibraryScope::Only(left), LibraryScope::Only(right)) => {
            let mut combined = left.clone();
            for id in right {
                if !combined.contains(id) {
                    combined.push(*id);
                }
            }
            LibraryScope::Only(combined)
        }
    }
}

fn scope_contains(scope: &LibraryScope, lib: i64) -> bool {
    match scope {
        LibraryScope::All => true,
        LibraryScope::Only(ids) => ids.contains(&lib),
    }
}

/// Whether a song someone started has played to its end, with Navidrome's five seconds to spare.
fn has_ended(seconds: i64, playing: &NowPlayingSnapshot) -> bool {
    seconds > 0 && playing.minutes_ago.saturating_mul(60) > seconds + 5
}

/// Whether `principal` cannot change a playlist's songs: its rules pick them, a file in the music
/// folder does, or it is someone else's.
fn is_readonly(pl: &PlaylistRecord, from_file: bool, principal: &Principal) -> bool {
    pl.is_smart()
        || from_file
        || !principal
            .username()
            .is_some_and(|name| name.eq_ignore_ascii_case(&pl.owner))
}

/// A smart playlist's rules for `octoRules`: the stored rules in the widened form, or the stored
/// JSON as it is when it can't be read as rules. None for a manual playlist.
fn smart_rules_of(pl: &PlaylistRecord) -> Option<serde_json::Value> {
    match pl.rules()? {
        Ok(rules) => Some(rules.to_value()),
        Err(_) => pl
            .rules_json
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok()),
    }
}

/// Canonical `SoulseekRouting` builder for durable migrated `external_track` rows so
/// registration during migration, playlist hydration, and post-restart stream recovery
/// always produces the exact same `ExternalIdRegistry` short ID.
pub fn routing_for_external_track(ext: &ExternalTrackRecord) -> octo_core::soulseek::SoulseekRouting {
    octo_core::soulseek::SoulseekRouting {
        kind: octo_core::soulseek::RoutingKind::Song,
        you_tube_id: ext.youtube_video_id.clone(),
        artist: Some(ext.artist.clone()),
        title: Some(ext.title.clone()),
        album: if ext.album.is_empty() {
            None
        } else {
            Some(ext.album.clone())
        },
        duration: ext.duration_secs,
        isrc: ext.isrc.clone(),
        ..Default::default()
    }
}

/// In-process OpenSubsonic server over Octo's own `library.db`, `accounts.db`, and `userdata.db`.
pub struct LibraryServer {
    own_library: Arc<OwnLibraryService>,
    accounts: Arc<AccountService>,
    user_data: Arc<UserDataService>,
    settings: Arc<SettingsStore>,
    external_ids: Option<Arc<ExternalIdRegistry>>,
    artist_images: std::sync::OnceLock<std::path::PathBuf>,
    family_store: std::sync::OnceLock<Arc<crate::services::family::family_store::FamilyStore>>,
    zip_slots: zip_download::ZipSlots,
    artist_info: std::sync::OnceLock<Arc<artist_info::ArtistInfoService>>,
    shuffles: shuffles::Shuffles,
    conversions: Conversions,
}

impl LibraryServer {
    pub fn new(
        own_library: Arc<OwnLibraryService>,
        accounts: Arc<AccountService>,
        user_data: Arc<UserDataService>,
        settings: Arc<SettingsStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            own_library,
            accounts,
            user_data,
            settings,
            external_ids: None,
            artist_images: std::sync::OnceLock::new(),
            family_store: std::sync::OnceLock::new(),
            zip_slots: zip_download::ZipSlots::default(),
            artist_info: std::sync::OnceLock::new(),
            shuffles: shuffles::Shuffles::default(),
            conversions: Conversions::default(),
        })
    }

    /// Attaches Octo's `ExternalIdRegistry` so hybrid migrated playlists and pending favorites
    /// stream seamlessly via Octo's external preview layer while awaiting local acquisition.
    pub fn new_with_external_ids(
        own_library: Arc<OwnLibraryService>,
        accounts: Arc<AccountService>,
        user_data: Arc<UserDataService>,
        settings: Arc<SettingsStore>,
        external_ids: Arc<ExternalIdRegistry>,
    ) -> Arc<Self> {
        Arc::new(Self {
            own_library,
            accounts,
            user_data,
            settings,
            external_ids: Some(external_ids),
            artist_images: std::sync::OnceLock::new(),
            family_store: std::sync::OnceLock::new(),
            zip_slots: zip_download::ZipSlots::default(),
            artist_info: std::sync::OnceLock::new(),
            shuffles: shuffles::Shuffles::default(),
            conversions: Conversions::default(),
        })
    }

    /// Where conversions of library songs are kept, so a second play, a seek by bytes and a cast
    /// read a whole file. Set once at start-up; without it every conversion is made as it plays.
    pub fn set_converted_copies(&self, copies: Arc<ConvertedCopies>) {
        self.conversions.keep_in(copies);
    }

    /// Where Octo keeps uploaded artist pictures (`<data>/artist-images`): `ar-` covers serve
    /// them first, and `getArtistInfo` links them. Set once at start-up.
    pub fn set_artist_images(&self, dir: std::path::PathBuf) {
        let _ = self.artist_images.set(dir);
    }

    /// Attaches the Family store so manual public playlists only extend cross-library access
    /// to an active Family member's own personal library (never to `admins_only` libraries).
    pub fn set_family_store(&self, family: Arc<crate::services::family::family_store::FamilyStore>) {
        let _ = self.family_store.set(family);
    }

    /// The live id of artist `artist` (a live id or an alias a merge left), when it has a row in
    /// a library `scope` sees. Pictures are kept under the live id.
    async fn artist_in_scope(&self, artist: &str, scope: &LibraryScope) -> Option<String> {
        let query = self.query_engine()?;
        let found = query
            .get_artists_by_ids(vec![artist.to_string()], scope.clone())
            .await
            .ok()?;
        found.into_iter().next().map(|artist| artist.id)
    }

    /// The uploaded picture behind cover id `ar-<id>` or `ar-<id>_<version>`, when the artist is
    /// in a library `scope` sees; otherwise none, as for an id with no picture. An alias id finds
    /// the picture of the artist it was merged into.
    async fn uploaded_artist_image(
        &self,
        id: &str,
        size: Option<i32>,
        scope: &LibraryScope,
    ) -> Option<cover::CoverArtBytes> {
        use crate::services::manage::artist_images;
        let dir = self.artist_images.get()?;
        let artist = id.strip_prefix("ar-")?;
        let base = artist.rsplit_once('_').map_or(artist, |(base, _)| base);
        let query_engine = self.query_engine()?;
        let has = |id: &str| tokio::fs::try_exists(dir.join(format!("{id}.jpg")));
        for candidate in [artist, base] {
            if !artist_images::valid_id(candidate) {
                continue;
            }
            // The picture under the id asked for, else under the live id an alias resolves to.
            let live = if has(candidate).await.unwrap_or(false) {
                candidate.to_string()
            } else {
                let resolved = query_engine
                    .resolve_entity_id(candidate.to_string(), Some(ItemType::Artist))
                    .await;
                let Ok(Some((ItemType::Artist, live))) = resolved else {
                    continue;
                };
                if live == candidate || !artist_images::valid_id(&live) || !has(&live).await.unwrap_or(false)
                {
                    continue;
                }
                live
            };
            self.artist_in_scope(&live, scope).await.as_ref()?;
            let target = query::CoverTarget::image(dir.join(format!("{live}.jpg")));
            return cover::extract_cover(target, size).await;
        }
        None
    }

    fn external_track_to_song_item(
        &self,
        ext: &ExternalTrackRecord,
        starred: Option<String>,
        rating: i32,
    ) -> SongItem {
        let live_id = if let Some(reg) = &self.external_ids {
            reg.register(routing_for_external_track(ext))
        } else {
            ext.ext_id.clone()
        };
        SongItem {
            id: live_id.clone(),
            parent: String::new(),
            title: ext.title.clone(),
            album: ext.album.clone(),
            artist: ext.artist.clone(),
            album_artist: ext.artist.clone(),
            track: 0,
            disc_number: 1,
            year: 0,
            genre: String::new(),
            genres: Vec::new(),
            cover_art: live_id,
            size: 0,
            content_type: "audio/ogg".to_string(),
            suffix: "opus".to_string(),
            duration: i64::from(ext.duration_secs.unwrap_or(0).max(0)),
            bit_rate: 128,
            bit_depth: None,
            sampling_rate: 48_000,
            channel_count: 2,
            path: String::new(),
            created: ext.created_utc.clone(),
            album_id: String::new(),
            artist_id: String::new(),
            explicit_status: String::new(),
            mbz_recording_id: String::new(),
            replay_gain: ReplayGainItem::default(),
            bpm: None,
            comment: "Streaming from YouTube while awaiting local copy".to_string(),
            sort_name: ext.title.clone(),
            compilation: false,
            starred,
            user_rating: rating,
            play_count: 0,
            played: None,
            os: Default::default(),
        }
    }

    fn query_engine(&self) -> Option<LibraryQuery> {
        self.own_library.live_store().map(LibraryQuery::new)
    }

    fn shows_outside(&self) -> bool {
        self.settings.current().subsonic.outside_music.shows_outside()
    }

    /// Signs the caller in for a call that reads the library, so it waits for one still opening.
    async fn authenticate(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        fmt: &WireFormat,
    ) -> Result<Principal, Box<RenderedReply>> {
        let principal = self.sign_in(params, headers, client_ip, fmt).await?;
        Ok(folder_scope::with_admin_libraries(principal, self.own_library.request_store().await).await)
    }

    /// Signs the caller in alone: an app's check that the server answers never waits.
    async fn sign_in(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        fmt: &WireFormat,
    ) -> Result<Principal, Box<RenderedReply>> {
        let map = pairs_to_map(params);
        let bearer = extract_bearer_header(headers);
        let ip = client_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        match self
            .accounts
            .authenticate_params(&map, bearer.as_deref(), ip)
            .await
        {
            AccountAuthOutcome::Accepted(user) => Ok(Principal::User(user)),
            AccountAuthOutcome::MissingCredentials => Err(Box::new(response::error(
                fmt,
                10,
                "Required parameter is missing",
            ))),
            AccountAuthOutcome::MultipleAuthMechanisms => Err(Box::new(response::error(
                fmt,
                43,
                "Multiple authentication mechanisms provided",
            ))),
            AccountAuthOutcome::InvalidCredentials | AccountAuthOutcome::Disabled => {
                Err(Box::new(response::error(fmt, 40, "Wrong username or password")))
            }
            AccountAuthOutcome::RateLimited(_) => Err(Box::new(response::error(
                fmt,
                40,
                "Too many failed authentication attempts, try again later",
            ))),
        }
    }

    async fn dispatch_rest(
        &self,
        endpoint: &str,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> RenderedReply {
        let _ = &self.settings;
        let fmt = wire_format(params);
        let action = normalize_endpoint(endpoint);

        // `getOpenSubsonicExtensions` is unauthenticated per OpenSubsonic spec.
        if action.eq_ignore_ascii_case("getOpenSubsonicExtensions") {
            return response::open_subsonic_extensions(&fmt);
        }

        // `tokenInfo` authenticates strictly via `apiKey` (throttled through AccountService).
        if action.eq_ignore_ascii_case("tokenInfo") {
            return self.handle_token_info(params, client_ip, &fmt).await;
        }

        if action.eq_ignore_ascii_case("ping") || action.eq_ignore_ascii_case("getLicense") {
            return match self.sign_in(params, headers, client_ip, &fmt).await {
                Ok(_) if action.eq_ignore_ascii_case("ping") => response::ok_empty(&fmt),
                Ok(_) => response::license(&fmt),
                Err(reply) => *reply,
            };
        }

        let principal = match self.authenticate(params, headers, client_ip, &fmt).await {
            Ok(p) => p,
            Err(reply) => return *reply,
        };

        let scope = match folder_scope::scope_for(action, &principal, params) {
            Ok(scope) => scope,
            Err(id) => return response::error(&fmt, 70, &folder_scope::refusal_words(id)),
        };

        match action.to_ascii_lowercase().as_str() {
            // User management endpoints when invoked via proxy relay.
            "getuser" => self.handle_get_user(&principal, params, &fmt).await,
            "getusers" => self.handle_get_users(&principal, &fmt).await,
            "createuser" => self.handle_create_user(&principal, params, &fmt).await,
            "updateuser" => self.handle_update_user(&principal, params, &fmt).await,
            "deleteuser" => self.handle_delete_user(&principal, params, &fmt).await,
            "changepassword" => self.handle_change_password(&principal, params, &fmt).await,

            // Scan status and scan trigger.
            "getscanstatus" => self.handle_scan_status(&scope, &fmt).await,
            "startscan" => self.handle_start_scan(&principal, &scope, params, &fmt).await,

            // Browsing & catalog endpoints (enriched with caller's live user annotations).
            "getmusicfolders" => self.handle_music_folders(&scope, &fmt).await,
            "getindexes" => self.handle_indexes(&principal, &scope, params, &fmt).await,
            "getmusicdirectory" => {
                self.handle_music_directory(&principal, &scope, params, &fmt)
                    .await
            }
            "getgenres" => self.handle_genres(&scope, &fmt).await,
            "getartists" => self.handle_artists(&principal, &scope, &fmt).await,
            "getartist" => self.handle_artist(&principal, &scope, params, &fmt).await,
            "getalbum" => self.handle_album(&principal, &scope, params, &fmt).await,
            "getsong" => self.handle_song(&principal, &scope, params, &fmt).await,
            "getalbumlist" => {
                self.handle_album_list(&principal, &scope, params, false, &fmt)
                    .await
            }
            "getalbumlist2" => {
                self.handle_album_list(&principal, &scope, params, true, &fmt)
                    .await
            }
            "getrandomsongs" => self.handle_random_songs(&principal, &scope, params, &fmt).await,
            "getsongsbygenre" => self.handle_songs_by_genre(&principal, &scope, params, &fmt).await,

            // Search endpoints.
            "search" => self.handle_search(&principal, &scope, params, 1, &fmt).await,
            "search2" => self.handle_search(&principal, &scope, params, 2, &fmt).await,
            "search3" => self.handle_search(&principal, &scope, params, 3, &fmt).await,

            // Local lyrics endpoints.
            "getlyricsbysongid" => self.handle_lyrics_by_song_id(&scope, params, &fmt).await,
            "getlyrics" => self.handle_legacy_lyrics(&scope, params, &fmt).await,

            // User-state endpoints: stars, ratings, scrobbles, Now Playing.
            "star" => self.handle_star(&principal, params, true, &fmt).await,
            "unstar" => self.handle_star(&principal, params, false, &fmt).await,
            "setrating" => self.handle_set_rating(&principal, params, &fmt).await,
            "getstarred" => self.handle_get_starred(&principal, &scope, false, &fmt).await,
            "getstarred2" => self.handle_get_starred(&principal, &scope, true, &fmt).await,
            "scrobble" => self.handle_scrobble(&principal, &scope, params, &fmt).await,
            "reportplayback" => {
                self.handle_report_playback(&principal, &scope, params, &fmt)
                    .await
            }
            "getnowplaying" => self.handle_get_now_playing(&principal, &scope, &fmt).await,

            // Playlists (manual and smart).
            "getplaylists" => self.handle_get_playlists(&principal, &scope, params, &fmt).await,
            "getplaylist" => self.handle_get_playlist(&principal, &scope, params, &fmt).await,
            "createplaylist" => {
                self.handle_create_playlist(&principal, &scope, params, &fmt)
                    .await
            }
            "updateplaylist" => {
                self.handle_update_playlist(&principal, &scope, params, &fmt)
                    .await
            }
            "deleteplaylist" => self.handle_delete_playlist(&principal, params, &fmt).await,

            // Play queues.
            "getplayqueue" => self.handle_get_play_queue(&principal, &scope, false, &fmt).await,
            "getplayqueuebyindex" => self.handle_get_play_queue(&principal, &scope, true, &fmt).await,
            "saveplayqueue" => {
                self.handle_save_play_queue(&principal, params, headers, false, &fmt)
                    .await
            }
            "saveplayqueuebyindex" => {
                self.handle_save_play_queue(&principal, params, headers, true, &fmt)
                    .await
            }

            // Bookmarks.
            "getbookmarks" => self.handle_get_bookmarks(&principal, &scope, &fmt).await,
            "createbookmark" => self.handle_create_bookmark(&principal, params, &fmt).await,
            "deletebookmark" => self.handle_delete_bookmark(&principal, params, &fmt).await,

            // Shares.
            "getshares" => self.handle_get_shares(&principal, &scope, headers, &fmt).await,
            "createshare" => {
                self.handle_create_share(&principal, &scope, params, headers, &fmt)
                    .await
            }
            "updateshare" => self.handle_update_share(&principal, params, &fmt).await,
            "deleteshare" => self.handle_delete_share(&principal, params, &fmt).await,

            // Internet radio stations.
            "getinternetradiostations" => self.handle_get_internet_radio_stations(&fmt).await,
            "createinternetradiostation" => {
                self.handle_create_internet_radio_station(&principal, params, &fmt)
                    .await
            }
            "updateinternetradiostation" => {
                self.handle_update_internet_radio_station(&principal, params, &fmt)
                    .await
            }
            "deleteinternetradiostation" => {
                self.handle_delete_internet_radio_station(&principal, params, &fmt)
                    .await
            }

            // OpenSubsonic transcoding decision.
            "gettranscodedecision" => {
                self.handle_transcode_decision(&principal, &scope, params, body, &fmt)
                    .await
            }

            // Videos (music-only server).
            "getvideos" => response::ok_empty_element(&fmt, "videos"),
            "getvideoinfo" => response::error(&fmt, 70, "Video not found"),

            // External metadata endpoints: clean empty Subsonic envelopes.
            "getartistinfo" => {
                self.artist_info_reply(&principal, &scope, params, headers, &fmt, "artistInfo")
                    .await
            }
            "getartistinfo2" => {
                self.artist_info_reply(&principal, &scope, params, headers, &fmt, "artistInfo2")
                    .await
            }
            "getalbuminfo" => response::ok_empty_element(&fmt, "albumInfo"),
            "getalbuminfo2" => response::ok_empty_element(&fmt, "albumInfo"),
            "getsimilarsongs" => {
                self.library_similar_songs(&principal, &scope, params, "similarSongs", &fmt)
                    .await
            }
            "getsimilarsongs2" => {
                self.library_similar_songs(&principal, &scope, params, "similarSongs2", &fmt)
                    .await
            }
            "gettopsongs" => self.library_top_songs(&principal, &scope, params, &fmt).await,

            _ => response::error(&fmt, 0, &format!("Endpoint not supported: {action}")),
        }
    }

    // -------------------------------------------------------------------------
    // Live user-annotation enrichment helpers
    // -------------------------------------------------------------------------

    async fn enrich_songs(&self, principal: &Principal, songs: &mut [SongItem]) {
        let Some(username) = principal.username() else {
            return;
        };
        if songs.is_empty() {
            return;
        }
        let map = self
            .user_data
            .annotations_map(username, ItemType::Song)
            .await
            .unwrap_or_default();
        let averages = self
            .average_ratings(ItemType::Song, songs.iter().map(|song| song.id.as_str()))
            .await;
        let places: HashMap<String, i64> = self
            .user_data
            .list_bookmarks(username)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|bookmark| (bookmark.song_id, bookmark.position_ms))
            .collect();
        for song in songs {
            if let Some(ann) = map.get(&song.id) {
                song.apply_annotation(ann);
            }
            song.os.average_rating = averages.get(&song.id).copied();
            song.os.bookmark_ms = places.get(&song.id).copied().unwrap_or(0);
        }
    }

    /// What everyone here rated these items on average, to a hundredth. One nobody rated has none.
    async fn average_ratings(&self, kind: ItemType, ids: impl Iterator<Item = &str>) -> HashMap<String, f64> {
        let ids = serde_json::to_string(&ids.collect::<Vec<_>>()).unwrap_or_else(|_| "[]".to_string());
        if !self.user_data.exists_or_open() {
            return HashMap::new();
        }
        let Some(store) = self.user_data.live_store() else {
            return HashMap::new();
        };
        store
            .read(move |conn| {
                conn.prepare_cached(
                    "SELECT a.item_id, ROUND(AVG(a.rating), 2) FROM json_each(?2) j
                     CROSS JOIN annotation a ON a.item_type = ?1 AND a.item_id = j.value
                     WHERE a.rating > 0 GROUP BY a.item_id",
                )?
                .query_map([kind.as_str(), &ids], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
            })
            .await
            .unwrap_or_default()
    }

    async fn enrich_song(&self, principal: &Principal, song: &mut SongItem) {
        let Some(username) = principal.username() else {
            return;
        };
        if let Ok(Some(ann)) = self
            .user_data
            .get_annotation(username, ItemType::Song, &song.id)
            .await
        {
            song.apply_annotation(&ann);
        }
        song.os.average_rating = self
            .average_ratings(ItemType::Song, std::iter::once(song.id.as_str()))
            .await
            .get(&song.id)
            .copied();
        song.os.bookmark_ms = self
            .user_data
            .list_bookmarks(username)
            .await
            .unwrap_or_default()
            .iter()
            .find(|bookmark| bookmark.song_id == song.id)
            .map_or(0, |bookmark| bookmark.position_ms);
    }

    async fn enrich_albums(&self, principal: &Principal, albums: &mut [AlbumItem]) {
        let Some(username) = principal.username() else {
            return;
        };
        if albums.is_empty() {
            return;
        }
        let map = self
            .user_data
            .annotations_map(username, ItemType::Album)
            .await
            .unwrap_or_default();
        let averages = self
            .average_ratings(ItemType::Album, albums.iter().map(|album| album.id.as_str()))
            .await;
        for album in albums {
            if let Some(ann) = map.get(&album.id) {
                album.apply_annotation(ann);
            }
            album.os.average_rating = averages.get(&album.id).copied();
        }
    }

    async fn enrich_album(&self, principal: &Principal, album: &mut AlbumItem) {
        let Some(username) = principal.username() else {
            return;
        };
        if let Ok(Some(ann)) = self
            .user_data
            .get_annotation(username, ItemType::Album, &album.id)
            .await
        {
            album.apply_annotation(&ann);
        }
        album.os.average_rating = self
            .average_ratings(ItemType::Album, std::iter::once(album.id.as_str()))
            .await
            .get(&album.id)
            .copied();
    }

    async fn enrich_artists(&self, principal: &Principal, artists: Vec<&mut ArtistItem>) {
        let Some(username) = principal.username() else {
            return;
        };
        if artists.is_empty() {
            return;
        }
        let map = self
            .user_data
            .annotations_map(username, ItemType::Artist)
            .await
            .unwrap_or_default();
        let averages = self
            .average_ratings(ItemType::Artist, artists.iter().map(|artist| artist.id.as_str()))
            .await;
        for artist in artists {
            if let Some(ann) = map.get(&artist.id) {
                artist.apply_annotation(ann);
            }
            artist.average_rating = averages.get(&artist.id).copied();
        }
    }

    async fn enrich_artist(&self, principal: &Principal, artist: &mut ArtistItem) {
        let Some(username) = principal.username() else {
            return;
        };
        if let Ok(Some(ann)) = self
            .user_data
            .get_annotation(username, ItemType::Artist, &artist.id)
            .await
        {
            artist.apply_annotation(&ann);
        }
        artist.average_rating = self
            .average_ratings(ItemType::Artist, std::iter::once(artist.id.as_str()))
            .await
            .get(&artist.id)
            .copied();
    }

    // -------------------------------------------------------------------------
    // Browsing & catalog handlers
    // -------------------------------------------------------------------------

    async fn handle_music_folders(&self, scope: &LibraryScope, fmt: &WireFormat) -> RenderedReply {
        let Some(query) = self.query_engine() else {
            return response::music_folders(fmt, &[]);
        };
        match query.list_music_folders(scope.clone()).await {
            Ok(folders) => response::music_folders(fmt, &folders),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_indexes(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(query) = self.query_engine() else {
            return response::indexes(
                fmt,
                &query::IndexesResult {
                    last_modified_ms: 0,
                    buckets: Vec::new(),
                    root_songs: Vec::new(),
                },
            );
        };
        match query.get_indexes(scope.clone()).await {
            Ok(mut indexes) => {
                if let Some(since) = parse_i64(params, "ifModifiedSince")
                    && indexes.last_modified_ms <= since
                {
                    return response::indexes(
                        fmt,
                        &query::IndexesResult {
                            last_modified_ms: indexes.last_modified_ms,
                            buckets: Vec::new(),
                            root_songs: Vec::new(),
                        },
                    );
                }
                self.enrich_songs(principal, &mut indexes.root_songs).await;
                response::indexes(fmt, &indexes)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_music_directory(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Directory not found");
        };
        match query.get_music_directory(id.to_string(), scope.clone()).await {
            Ok(Some(mut dir)) => {
                self.enrich_songs(principal, &mut dir.child_songs).await;
                response::music_directory(fmt, &dir)
            }
            Ok(None) => response::error(fmt, 70, "Directory not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_genres(&self, scope: &LibraryScope, fmt: &WireFormat) -> RenderedReply {
        let Some(query) = self.query_engine() else {
            return response::genres(fmt, &[]);
        };
        match query.get_genres(scope.clone()).await {
            Ok(list) => response::genres(fmt, &list),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_artists(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(query) = self.query_engine() else {
            return response::artists(fmt, &query::ArtistsResult::default());
        };
        match query.get_artists(scope.clone()).await {
            Ok(mut res) => {
                let every = res.buckets.iter_mut().flat_map(|(_, bucket)| bucket);
                self.enrich_artists(principal, every.collect()).await;
                response::artists(fmt, &res)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_artist(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Artist not found");
        };
        match query.get_artist(id.to_string(), scope.clone()).await {
            Ok(Some(mut detail)) => {
                self.enrich_artist(principal, &mut detail.artist).await;
                self.enrich_albums(principal, &mut detail.albums).await;
                response::artist_detail(fmt, &detail)
            }
            Ok(None) => response::error(fmt, 70, "Artist not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_album(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Album not found");
        };
        match query.get_album(id.to_string(), scope.clone()).await {
            Ok(Some(mut detail)) => {
                self.enrich_album(principal, &mut detail.album).await;
                self.enrich_songs(principal, &mut detail.songs).await;
                response::album_detail(fmt, &detail)
            }
            Ok(None) => response::error(fmt, 70, "Album not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_song(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        if let Some(query) = self.query_engine() {
            match self.get_song_for(&query, id, scope).await {
                Ok(Some(mut song)) => {
                    self.enrich_song(principal, &mut song).await;
                    return response::song_detail(fmt, &song);
                }
                Ok(None) => {}
                Err(e) => return map_query_error(fmt, e),
            }
        }
        // Fallback to durable migrated hybrid streaming tracks (`external_track`) so `getSong`
        // works seamlessly on Day 1 with 0 local files and on unbound playlist entries.
        if let Ok(Some(ext)) = self.user_data.get_external_track(id).await {
            if let Some(bound_id) = ext.bound_song_id.as_deref()
                && let Some(query) = self.query_engine()
                && let Ok(Some(mut song)) = self.get_song_for(&query, bound_id, scope).await
            {
                self.enrich_song(principal, &mut song).await;
                return response::song_detail(fmt, &song);
            }
            let (starred, rating) = match principal.username() {
                Some(u) => self
                    .user_data
                    .list_pending_favorite_states(u)
                    .await
                    .unwrap_or_default()
                    .remove(&ext.ext_id)
                    .unwrap_or((None, 0)),
                None => (None, 0),
            };
            let item = self.external_track_to_song_item(&ext, starred, rating);
            return response::song_detail(fmt, &item);
        }
        response::error(fmt, 70, "Song not found")
    }

    async fn handle_album_list(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        v2: bool,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(raw_type) = param_non_empty(params, "type") else {
            return response::error(fmt, 10, "Required parameter 'type' is missing");
        };
        let Some(sort) = AlbumListSort::parse(raw_type) else {
            return response::error(fmt, 10, &format!("Invalid list type: {raw_type}"));
        };
        let size = parse_usize(params, "size", 10, 500);
        let offset = parse_usize(params, "offset", 0, 100_000);
        let from_year = parse_i64(params, "fromYear");
        let to_year = parse_i64(params, "toYear");
        let genre = param_non_empty(params, "genre").map(str::to_string);

        if sort == AlbumListSort::ByYear && (from_year.is_none() || to_year.is_none()) {
            return response::error(fmt, 10, "Required parameters 'fromYear' and 'toYear' are missing");
        }
        if sort == AlbumListSort::ByGenre && genre.is_none() {
            return response::error(fmt, 10, "Required parameter 'genre' is missing");
        }

        let Some(query) = self.query_engine() else {
            return response::album_list(fmt, v2, &[]);
        };

        // User-data backed album list sort modes (`starred`, `frequent`, `recent`, `highest`).
        let user_sort_mode = match sort {
            AlbumListSort::Starred => Some("starred"),
            AlbumListSort::Frequent => Some("frequent"),
            AlbumListSort::Recent => Some("recent"),
            AlbumListSort::Highest => Some("highest"),
            _ => None,
        };
        if let Some(mode) = user_sort_mode {
            let Some(username) = principal.username() else {
                return response::album_list(fmt, v2, &[]);
            };
            let ranked = match self.user_data.ranked_album_annotations(username, mode).await {
                Ok(r) => r,
                Err(e) => return map_user_data_error(fmt, e),
            };
            let ids: Vec<String> = ranked.iter().map(|a| a.item_id.clone()).collect();
            let page = match query.album_page(ids, offset, size, scope.clone()).await {
                Ok(page) => page,
                Err(e) => return map_query_error(fmt, e),
            };
            let averages = self
                .average_ratings(ItemType::Album, page.iter().map(|(_, album)| album.id.as_str()))
                .await;
            let albums: Vec<AlbumItem> = page
                .into_iter()
                .map(|(place, mut album)| {
                    album.apply_annotation(&ranked[place]);
                    album.os.average_rating = averages.get(&album.id).copied();
                    album
                })
                .collect();
            return response::album_list(fmt, v2, &albums);
        }

        let req = AlbumListQuery {
            sort,
            size,
            offset,
            from_year,
            to_year,
            genre,
            seed: match sort {
                AlbumListSort::Random => self.shuffles.seed(
                    principal.username(),
                    param_non_empty(params, "c").unwrap_or_default(),
                    offset == 0,
                ),
                _ => 0,
            },
        };
        match query.get_album_list(req, scope.clone()).await {
            Ok(mut albums) => {
                self.enrich_albums(principal, &mut albums).await;
                response::album_list(fmt, v2, &albums)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_random_songs(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let req = RandomSongsQuery {
            size: parse_usize(params, "size", 10, 500),
            genre: param_non_empty(params, "genre").map(str::to_string),
            from_year: parse_i64(params, "fromYear"),
            to_year: parse_i64(params, "toYear"),
        };
        let Some(query) = self.query_engine() else {
            return response::song_list(fmt, "randomSongs", &[]);
        };
        match query.get_random_songs(req, scope.clone()).await {
            Ok(mut songs) => {
                self.enrich_songs(principal, &mut songs).await;
                response::song_list(fmt, "randomSongs", &songs)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_songs_by_genre(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(genre) = param_non_empty(params, "genre") else {
            return response::error(fmt, 10, "Required parameter 'genre' is missing");
        };
        let count = parse_usize(params, "count", 10, 500);
        let offset = parse_usize(params, "offset", 0, MAX_SONG_OFFSET);
        let Some(query) = self.query_engine() else {
            return response::song_list(fmt, "songsByGenre", &[]);
        };
        match query
            .get_songs_by_genre(genre.to_string(), count, offset, scope.clone())
            .await
        {
            Ok(mut songs) => {
                self.enrich_songs(principal, &mut songs).await;
                response::song_list(fmt, "songsByGenre", &songs)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_search(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        version: u8,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let req = search_query(params, version);
        let Some(query) = self.query_engine() else {
            return response::search_results(fmt, version, &query::SearchResults::default());
        };
        match query.search(req, scope.clone()).await {
            Ok(mut results) => {
                self.enrich_artists(principal, results.artists.iter_mut().collect())
                    .await;
                self.enrich_albums(principal, &mut results.albums).await;
                self.enrich_songs(principal, &mut results.songs).await;
                response::search_results(fmt, version, &results)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    // -------------------------------------------------------------------------
    // User-state handlers: stars, ratings, scrobbles, Now Playing
    // -------------------------------------------------------------------------

    async fn handle_star(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        starred: bool,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let song_ids = param_id_list(params, "id");
        let album_ids = param_id_list(params, "albumId");
        let artist_ids = param_id_list(params, "artistId");
        let query = self.query_engine();
        let shows_outside = self.shows_outside();

        let mut items: Vec<(ItemType, String)> = Vec::new();
        for raw_id in song_ids {
            if let Ok(Some(ext)) = self.user_data.get_external_track(&raw_id).await {
                if let Some(bound_id) = ext.bound_song_id {
                    items.push((ItemType::Song, bound_id));
                } else if starred && !shows_outside {
                    return response::error(fmt, 70, OUTSIDE_OFF);
                } else if starred {
                    if let Err(e) = self
                        .user_data
                        .upsert_pending_favorite(username, &raw_id, 0, None)
                        .await
                    {
                        return map_user_data_error(fmt, e);
                    }
                } else if let Err(e) = self.user_data.unstar_pending_favorite(username, &raw_id).await {
                    return map_user_data_error(fmt, e);
                }
                continue;
            }
            let resolved = match &query {
                Some(q) => q
                    .resolve_entity_id(raw_id.clone(), Some(ItemType::Song))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            items.push(resolved.unwrap_or((ItemType::Song, raw_id)));
        }
        for raw_id in album_ids {
            let resolved = match &query {
                Some(q) => q
                    .resolve_entity_id(raw_id.clone(), Some(ItemType::Album))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            items.push(resolved.unwrap_or((ItemType::Album, raw_id)));
        }
        for raw_id in artist_ids {
            let resolved = match &query {
                Some(q) => q
                    .resolve_entity_id(raw_id.clone(), Some(ItemType::Artist))
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            items.push(resolved.unwrap_or((ItemType::Artist, raw_id)));
        }

        match self.user_data.set_starred(username, &items, starred).await {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_set_rating(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let Some(raw_id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(rating) = parse_i64(params, "rating").and_then(|v| i32::try_from(v).ok()) else {
            return response::error(fmt, 10, "Required parameter 'rating' is missing or invalid");
        };
        if !(0..=5).contains(&rating) {
            return response::error(fmt, 10, "Rating must be between 0 and 5");
        }
        if let Ok(Some(ext)) = self.user_data.get_external_track(raw_id).await {
            if let Some(bound_id) = ext.bound_song_id {
                return match self
                    .user_data
                    .set_rating(username, ItemType::Song, &bound_id, rating)
                    .await
                {
                    Ok(()) => response::ok_empty(fmt),
                    Err(e) => map_user_data_error(fmt, e),
                };
            }
            if !self.shows_outside() {
                return response::error(fmt, 70, OUTSIDE_OFF);
            }
            return match self
                .user_data
                .set_pending_favorite_rating(username, raw_id, rating)
                .await
            {
                Ok(()) => response::ok_empty(fmt),
                Err(e) => map_user_data_error(fmt, e),
            };
        }
        let resolved = match self.query_engine() {
            Some(q) => q.resolve_entity_id(raw_id.to_string(), None).await.ok().flatten(),
            None => None,
        };
        let (kind, live_id) = resolved.unwrap_or_else(|| (ItemType::Song, raw_id.to_string()));
        match self.user_data.set_rating(username, kind, &live_id, rating).await {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_get_starred(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        v2: bool,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::starred(fmt, v2, &[], &[], &[]);
        };
        let mut artists = Vec::new();
        let mut albums = Vec::new();
        let mut songs = Vec::new();

        if let Some(query) = self.query_engine() {
            let starred_artists = match self.user_data.starred_ids(username, ItemType::Artist).await {
                Ok(v) => v,
                Err(e) => return map_user_data_error(fmt, e),
            };
            let starred_albums = match self.user_data.starred_ids(username, ItemType::Album).await {
                Ok(v) => v,
                Err(e) => return map_user_data_error(fmt, e),
            };
            let starred_songs = match self.user_data.starred_ids(username, ItemType::Song).await {
                Ok(v) => v,
                Err(e) => return map_user_data_error(fmt, e),
            };

            artists = match query
                .get_artists_by_ids(
                    starred_artists.iter().map(|a| a.item_id.clone()).collect(),
                    scope.clone(),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => return map_query_error(fmt, e),
            };
            albums = match query
                .get_albums_by_ids(
                    starred_albums.iter().map(|a| a.item_id.clone()).collect(),
                    scope.clone(),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => return map_query_error(fmt, e),
            };
            songs = match query
                .get_songs_by_ids(
                    starred_songs.iter().map(|a| a.item_id.clone()).collect(),
                    scope.clone(),
                )
                .await
            {
                Ok(v) => v,
                Err(e) => return map_query_error(fmt, e),
            };

            self.enrich_artists(principal, artists.iter_mut().collect()).await;
            self.enrich_albums(principal, &mut albums).await;
            self.enrich_songs(principal, &mut songs).await;
        }
        // Include durable pending favorites on migrated streaming tracks so Streaming Refugees
        // with 0 local files see 100% of their Liked Songs in Favorites on Day 1.
        if let Ok(pending) = self.user_data.list_pending_favorites(username).await {
            let mut existing_ids: HashSet<String> = songs.iter().map(|s| s.id.clone()).collect();
            for p in pending {
                if existing_ids.insert(p.track.ext_id.clone()) {
                    songs.push(self.external_track_to_song_item(&p.track, Some(p.starred_utc), p.rating));
                }
            }
        }
        response::starred(fmt, v2, &artists, &albums, &songs)
    }

    async fn handle_scrobble(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        if let Principal::User(user) = principal
            && !user.roles.scrobbling_enabled
        {
            return response::error(fmt, 50, "User is not authorized to scrobble");
        }
        let ids = param_values(params, "id");
        if ids.is_empty() {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        }
        let submissions = param_values(params, "submission");
        let times = param_values(params, "time");
        let player = param_non_empty(params, "c").unwrap_or("default");
        let query = self.query_engine();

        for (idx, raw_id) in ids.iter().enumerate() {
            let is_submission = if submissions.len() == 1 {
                parse_bool_str(&submissions[0]).unwrap_or(true)
            } else if let Some(s) = submissions.get(idx) {
                parse_bool_str(s).unwrap_or(true)
            } else {
                true
            };

            let song = match &query {
                Some(q) => self.get_song_for(q, raw_id, scope).await.ok().flatten(),
                None => None,
            };
            let canonical_id = song.as_ref().map(|s| s.id.as_str()).unwrap_or(raw_id.as_str());

            if !is_submission {
                self.user_data
                    .now_playing()
                    .set_playing(username, player, player, canonical_id);
                continue;
            }

            let played_utc = times
                .get(idx)
                .and_then(|t| t.trim().parse::<i64>().ok())
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(format_utc);
            let album_id = song.as_ref().map(|s| s.album_id.as_str());
            let singers = song.as_ref().map(os_fields::singer_ids).unwrap_or_default();

            if let Err(e) = self
                .user_data
                .record_scrobble(username, canonical_id, album_id, &singers, played_utc.as_deref())
                .await
            {
                return map_user_data_error(fmt, e);
            }
        }

        response::ok_empty(fmt)
    }

    async fn handle_report_playback(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::ok_empty(fmt);
        };
        let raw_id = param_non_empty(params, "mediaId").or_else(|| param_non_empty(params, "id"));
        let player = param_non_empty(params, "c").unwrap_or("default");
        let state = param_non_empty(params, "state").unwrap_or("playing");

        if state.eq_ignore_ascii_case("stopped") || state.eq_ignore_ascii_case("paused") {
            self.user_data
                .now_playing()
                .clear_playing(username, player, raw_id);
            return response::ok_empty(fmt);
        }

        if let Some(id) = raw_id {
            let canonical = match self.query_engine() {
                Some(q) => self
                    .get_song_for(&q, id, scope)
                    .await
                    .ok()
                    .flatten()
                    .map(|s| s.id)
                    .unwrap_or_else(|| id.to_string()),
                None => id.to_string(),
            };
            self.user_data
                .now_playing()
                .set_playing(username, player, player, &canonical);
        }
        response::ok_empty(fmt)
    }

    async fn handle_get_now_playing(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let active = self.user_data.now_playing().list_active();
        if active.is_empty() {
            return response::now_playing(fmt, &[]);
        }
        let Some(query) = self.query_engine() else {
            return response::now_playing(fmt, &[]);
        };
        let ids: Vec<String> = active.iter().map(|s| s.song_id.clone()).collect();
        let mut songs = match self.get_songs_by_ids_for_play_queue(&query, &ids, scope).await {
            Ok(s) => s,
            Err(e) => return map_query_error(fmt, e),
        };
        self.enrich_songs(principal, &mut songs).await;
        let by_id: HashMap<String, SongItem> = songs.into_iter().map(|s| (s.id.clone(), s)).collect();
        let mut entries = Vec::new();
        for snap in active {
            if let Some(song) = by_id.get(&snap.song_id)
                && !has_ended(song.duration, &snap)
            {
                entries.push((song.clone(), snap));
            }
        }
        response::now_playing(fmt, &entries)
    }

    // -------------------------------------------------------------------------
    // Public-playlist cross-library authorization
    // -------------------------------------------------------------------------

    /// Libraries that `owner`'s manual public playlists may share across library boundaries.
    ///
    /// Only an active Family member's own personal library (`personal_library_id`) is eligible,
    /// and never any `admins_only = 1` restricted library. Disabled/suspended accounts and admins
    /// without a personal library grant no cross-library access, preserving strict isolation of
    /// admin-only extra libraries.
    async fn owner_public_playlist_scope(&self, owner: &str) -> LibraryScope {
        let Ok(Some(user)) = self.accounts.get_user_by_username(owner).await else {
            return LibraryScope::Only(Vec::new());
        };
        if user.disabled {
            return LibraryScope::Only(Vec::new());
        }
        let allowed_libs: Vec<i64> = if let Some(family) = self.family_store.get() {
            match family.member(owner) {
                Some(member) if !member.suspended => match member.personal_library_id {
                    Some(personal_lib) if user.is_admin || user.library_ids.contains(&personal_lib) => {
                        vec![personal_lib]
                    }
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            }
        } else if !user.is_admin {
            user.library_ids.clone()
        } else {
            Vec::new()
        };
        if allowed_libs.is_empty() {
            return LibraryScope::Only(Vec::new());
        }
        let Some(store) = self.own_library.live_store() else {
            return LibraryScope::Only(Vec::new());
        };
        let filtered = store
            .read(move |conn| {
                let mut stmt = conn.prepare_cached("SELECT lib FROM library WHERE admins_only = 1")?;
                let restricted: HashSet<i64> = stmt
                    .query_map([], |row| row.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                Ok(allowed_libs
                    .into_iter()
                    .filter(|id| !restricted.contains(id))
                    .collect::<Vec<_>>())
            })
            .await
            .unwrap_or_default();
        LibraryScope::Only(filtered)
    }

    /// Read scope for a playlist: manual public playlists union the caller's scope with the
    /// playlist owner's shareable personal-library scope; private and smart playlists stay
    /// caller-scoped.
    async fn manual_public_scope(&self, pl: &PlaylistRecord, scope: &LibraryScope) -> LibraryScope {
        if !pl.is_smart() && pl.public {
            if matches!(scope, LibraryScope::All) {
                return LibraryScope::All;
            }
            let owner_scope = self.owner_public_playlist_scope(&pl.owner).await;
            scope_union(scope, &owner_scope)
        } else {
            scope.clone()
        }
    }

    /// Resolves raw song IDs submitted to playlist creation/update/add endpoints. Local library
    /// IDs (and bound external tracks) are accepted only if `scope` can read them; unbound
    /// external track IDs pass through unchanged.
    async fn resolve_writable_playlist_song_ids(
        &self,
        raw_ids: Vec<String>,
        scope: &LibraryScope,
    ) -> Vec<String> {
        let query = self.query_engine();
        let mut out = Vec::with_capacity(raw_ids.len());
        for sid in raw_ids {
            let Some(q) = &query else {
                out.push(sid);
                continue;
            };
            if let Ok(Some((_, live))) = q.resolve_entity_id(sid.clone(), Some(ItemType::Song)).await {
                if matches!(scope, LibraryScope::All)
                    || q.get_song(live.clone(), scope.clone())
                        .await
                        .ok()
                        .flatten()
                        .is_some()
                {
                    out.push(live);
                }
                continue;
            }
            if !matches!(scope, LibraryScope::All)
                && let Ok(Some(ext)) = self.user_data.get_external_track(&sid).await
                && let Some(bound_id) = ext.bound_song_id.as_deref()
                && q.get_song(bound_id.to_string(), scope.clone())
                    .await
                    .ok()
                    .flatten()
                    .is_none()
            {
                continue;
            }
            out.push(sid);
        }
        out
    }

    /// Whether `raw_id` (optionally carrying `mf-` and/or a `_<tag>` cache suffix) names a song
    /// present on at least one manual public playlist (`public = 1 AND rules_json IS NULL`) whose
    /// active owner's library scope actually includes the song's library.
    async fn song_readable_via_public_playlist(&self, raw_id: &str) -> bool {
        let trimmed = raw_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let body = trimmed.strip_prefix("mf-").unwrap_or(trimmed);
        let mut initial = vec![body.to_string()];
        if let Some((base, _)) = body.rsplit_once('_')
            && !base.is_empty()
        {
            initial.push(base.to_string());
        }
        let Some(store) = self.own_library.live_store() else {
            return false;
        };
        let lookup = initial.clone();
        let resolved = store
            .read(move |conn| {
                for cand in &lookup {
                    if let Some(resolved) = id_authority::resolve(conn, IdKind::Song, cand)? {
                        let Ok(lib) = conn.query_row(
                            "SELECT lib FROM song
                             WHERE sk = ?1 AND missing_since IS NULL AND outside_root = 0",
                            [resolved.key],
                            |row| row.get::<_, i64>(0),
                        ) else {
                            return Ok(None);
                        };
                        let mut out = vec![resolved.live_id];
                        let mut stmt = conn.prepare_cached("SELECT id FROM song_alias WHERE sk = ?1")?;
                        let aliases = stmt
                            .query_map([resolved.key], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        out.extend(aliases);
                        return Ok(Some((lib, out)));
                    }
                }
                Ok(None)
            })
            .await
            .ok()
            .flatten();
        let Some((song_lib, resolved_ids)) = resolved else {
            return false;
        };
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let mut push_unique = |id: String| {
            if !id.is_empty() && seen.insert(id.clone()) {
                candidates.push(id);
            }
        };
        push_unique(trimmed.to_string());
        for cand in &initial {
            push_unique(cand.clone());
        }
        for id in resolved_ids {
            push_unique(id);
        }
        let owners = self
            .user_data
            .store()
            .public_playlist_owners_for_songs(&candidates)
            .await
            .unwrap_or_default();
        for owner in owners {
            if scope_contains(&self.owner_public_playlist_scope(&owner).await, song_lib) {
                return true;
            }
        }
        false
    }

    /// Whether any present song in the album named by `raw_album_id` (optionally carrying `al-` or
    /// `dc-` and/or `_<tag>` / `:<disc>`) appears on a manual public playlist whose active owner's
    /// library scope includes the album's library.
    async fn album_readable_via_public_playlist(&self, raw_album_id: &str) -> bool {
        let trimmed = raw_album_id.trim();
        if trimmed.is_empty() {
            return false;
        }
        let (is_disc, body) = if let Some(rest) = trimmed.strip_prefix("al-") {
            (false, rest)
        } else if let Some(rest) = trimmed.strip_prefix("dc-") {
            (true, rest)
        } else {
            (false, trimmed)
        };
        let mut raw_candidates = vec![body.to_string()];
        if let Some((base, _)) = body.rsplit_once('_')
            && !base.is_empty()
        {
            raw_candidates.push(base.to_string());
        }
        let mut album_candidates = Vec::new();
        for cand in raw_candidates {
            if is_disc
                && let Some((alb, _)) = cand.split_once(':')
                && !alb.is_empty()
            {
                album_candidates.push(alb.to_string());
            } else {
                album_candidates.push(cand);
            }
        }
        let Some(store) = self.own_library.live_store() else {
            return false;
        };
        let resolved = store
            .read(move |conn| {
                for cand in &album_candidates {
                    if let Some(resolved) = id_authority::resolve(conn, IdKind::Album, cand)? {
                        let Ok(album_lib) = conn.query_row(
                            "SELECT lib FROM album WHERE ak = ?1 AND missing_since IS NULL",
                            [resolved.key],
                            |row| row.get::<_, i64>(0),
                        ) else {
                            return Ok(None);
                        };
                        let mut stmt = conn.prepare_cached(
                            "SELECT s.id FROM song s
                             WHERE s.album_fk = ?1 AND s.missing_since IS NULL AND s.outside_root = 0
                             UNION
                             SELECT sa.id FROM song_alias sa
                             JOIN song s ON s.sk = sa.sk
                             WHERE s.album_fk = ?1 AND s.missing_since IS NULL AND s.outside_root = 0",
                        )?;
                        let ids = stmt
                            .query_map([resolved.key], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        return Ok(Some((album_lib, ids)));
                    }
                }
                Ok(None)
            })
            .await
            .ok()
            .flatten();
        let Some((album_lib, song_ids)) = resolved else {
            return false;
        };
        if song_ids.is_empty() {
            return false;
        }
        let owners = self
            .user_data
            .store()
            .public_playlist_owners_for_songs(&song_ids)
            .await
            .unwrap_or_default();
        for owner in owners {
            if scope_contains(&self.owner_public_playlist_scope(&owner).await, album_lib) {
                return true;
            }
        }
        false
    }

    async fn cover_readable_via_public_playlist(&self, raw_id: &str) -> bool {
        let trimmed = raw_id.trim();
        if trimmed.starts_with("mf-") {
            self.song_readable_via_public_playlist(trimmed).await
        } else if trimmed.starts_with("al-") || trimmed.starts_with("dc-") {
            self.album_readable_via_public_playlist(trimmed).await
        } else if trimmed.starts_with("ar-") || trimmed.starts_with("pl-") {
            false
        } else {
            self.song_readable_via_public_playlist(trimmed).await
                || self.album_readable_via_public_playlist(trimmed).await
        }
    }

    async fn playlist_cover_target(
        &self,
        query: &LibraryQuery,
        raw_id: &str,
        principal: &Principal,
        scope: &LibraryScope,
    ) -> Option<query::CoverTarget> {
        let rest = raw_id.trim().strip_prefix("pl-")?;
        let mut candidates = vec![rest.to_string()];
        if let Some((base, _)) = rest.rsplit_once('_')
            && !base.is_empty()
        {
            candidates.push(base.to_string());
        }
        let mut found = None;
        for cand in candidates {
            if let Ok(Some(pl)) = self.user_data.get_playlist(&cand).await {
                found = Some(pl);
                break;
            }
        }
        let pl = found?;
        if !sees_playlist(principal, &pl.owner, pl.public) {
            return None;
        }
        let (_, songs) = self.hydrate_playlist(&pl, principal, scope).await.ok()?;
        let first_cover = songs.first()?.cover_art.clone();
        if first_cover.starts_with("pl-") {
            return None;
        }
        let read_scope = self.manual_public_scope(&pl, scope).await;
        query
            .resolve_cover_target(first_cover, read_scope)
            .await
            .ok()
            .flatten()
    }

    async fn resolve_song_file_for(
        &self,
        query: &LibraryQuery,
        raw_id: &str,
        scope: &LibraryScope,
    ) -> Result<Option<ResolvedSongFile>, QueryError> {
        if let Some(found) = query.resolve_song_file(raw_id.to_string(), scope.clone()).await? {
            return Ok(Some(found));
        }
        if !matches!(scope, LibraryScope::All) && self.song_readable_via_public_playlist(raw_id).await {
            return query
                .resolve_song_file(raw_id.to_string(), LibraryScope::All)
                .await;
        }
        Ok(None)
    }

    async fn get_song_for(
        &self,
        query: &LibraryQuery,
        raw_id: &str,
        scope: &LibraryScope,
    ) -> Result<Option<SongItem>, QueryError> {
        if let Some(found) = query.get_song(raw_id.to_string(), scope.clone()).await? {
            return Ok(Some(found));
        }
        if !matches!(scope, LibraryScope::All) && self.song_readable_via_public_playlist(raw_id).await {
            return query.get_song(raw_id.to_string(), LibraryScope::All).await;
        }
        Ok(None)
    }

    async fn get_songs_by_ids_for_play_queue(
        &self,
        query: &LibraryQuery,
        ids: &[String],
        scope: &LibraryScope,
    ) -> Result<Vec<SongItem>, QueryError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if matches!(scope, LibraryScope::All) {
            return query.get_songs_by_ids(ids.to_vec(), LibraryScope::All).await;
        }
        let mut by_asked = query.songs_by_asked_id(ids.to_vec(), scope.clone()).await?;
        let mut missing_seen = HashSet::new();
        let mut allowed_missing = Vec::new();
        for id in ids {
            if !by_asked.contains_key(id)
                && missing_seen.insert(id.clone())
                && self.song_readable_via_public_playlist(id).await
            {
                allowed_missing.push(id.clone());
            }
        }
        if !allowed_missing.is_empty() {
            let extra = query
                .songs_by_asked_id(allowed_missing, LibraryScope::All)
                .await?;
            by_asked.extend(extra);
        }
        Ok(ids.iter().filter_map(|id| by_asked.get(id).cloned()).collect())
    }

    // -------------------------------------------------------------------------
    // Playlists (manual & smart)
    // -------------------------------------------------------------------------

    /// Whether a playlist changes only when its file in the music folder does.
    async fn is_from_file(&self, pl: &PlaylistRecord) -> bool {
        matches!(
            playlist_files::store::file_of(self.user_data.store(), &pl.id).await,
            Ok(Some((_, true)))
        )
    }

    async fn hydrate_playlist(
        &self,
        pl: &PlaylistRecord,
        principal: &Principal,
        scope: &LibraryScope,
    ) -> Result<(PlaylistView, Vec<SongItem>), QueryError> {
        self.hydrate_playlist_inner(pl, principal, scope, true).await
    }

    async fn hydrate_playlist_inner(
        &self,
        pl: &PlaylistRecord,
        principal: &Principal,
        scope: &LibraryScope,
        allow_public_cross_library: bool,
    ) -> Result<(PlaylistView, Vec<SongItem>), QueryError> {
        let shows_outside = self.shows_outside();
        let mut changed = pl.updated_utc.clone();
        let songs = match self.query_engine() {
            Some(query) => {
                if pl.is_smart() {
                    let ids = self.smart_playlist_ids(pl, scope).await;
                    changed = self.smart_changed(pl, scope, &ids).await;
                    let mut songs = query.get_songs_by_ids(ids, scope.clone()).await?;
                    self.enrich_songs(principal, &mut songs).await;
                    songs
                } else {
                    let read_scope = if allow_public_cross_library {
                        self.manual_public_scope(pl, scope).await
                    } else {
                        scope.clone()
                    };
                    let ext_map = self
                        .user_data
                        .get_external_tracks_by_ids(&pl.song_ids)
                        .await
                        .unwrap_or_default();
                    let local_lookup_ids: Vec<String> = pl
                        .song_ids
                        .iter()
                        .filter_map(|id| match ext_map.get(id) {
                            Some(ext) => ext.bound_song_id.clone(),
                            None => Some(id.clone()),
                        })
                        .collect();
                    let (asked, mut local_songs): (Vec<String>, Vec<SongItem>) = query
                        .songs_by_asked_id(local_lookup_ids, read_scope)
                        .await?
                        .into_iter()
                        .unzip();
                    self.enrich_songs(principal, &mut local_songs).await;
                    let local_by_id: HashMap<String, SongItem> = asked.into_iter().zip(local_songs).collect();

                    let pending_map: HashMap<String, (Option<String>, i32)> = match principal.username() {
                        Some(u) => self
                            .user_data
                            .list_pending_favorite_states(u)
                            .await
                            .unwrap_or_default(),
                        None => HashMap::new(),
                    };

                    let mut ordered = Vec::with_capacity(pl.song_ids.len());
                    for raw_id in &pl.song_ids {
                        if let Some(ext) = ext_map.get(raw_id) {
                            if let Some(bound_id) = &ext.bound_song_id
                                && let Some(local) = local_by_id.get(bound_id)
                            {
                                ordered.push(local.clone());
                                continue;
                            }
                            if !shows_outside {
                                continue;
                            }
                            let (starred, rating) =
                                pending_map.get(&ext.ext_id).cloned().unwrap_or((None, 0));
                            ordered.push(self.external_track_to_song_item(ext, starred, rating));
                        } else if let Some(local) = local_by_id.get(raw_id) {
                            ordered.push(local.clone());
                        }
                    }
                    ordered
                }
            }
            None => {
                // Even if library.db is empty/not scanned yet (0 local files), still serve
                // migrated streaming tracks in playlists immediately with their star/rating badges!
                if pl.is_smart() {
                    Vec::new()
                } else {
                    let ext_map = self
                        .user_data
                        .get_external_tracks_by_ids(&pl.song_ids)
                        .await
                        .unwrap_or_default();
                    let pending_map: HashMap<String, (Option<String>, i32)> = match principal.username() {
                        Some(u) => self
                            .user_data
                            .list_pending_favorite_states(u)
                            .await
                            .unwrap_or_default(),
                        None => HashMap::new(),
                    };
                    let mut ordered = Vec::new();
                    for raw_id in &pl.song_ids {
                        if let Some(ext) = ext_map.get(raw_id).filter(|_| shows_outside) {
                            let (starred, rating) =
                                pending_map.get(&ext.ext_id).cloned().unwrap_or((None, 0));
                            ordered.push(self.external_track_to_song_item(ext, starred, rating));
                        }
                    }
                    ordered
                }
            }
        };
        let duration: i64 = songs.iter().map(|s| s.duration.max(0)).sum();
        let cover_art = songs
            .first()
            .map(|s| s.cover_art.clone())
            .unwrap_or_else(|| format!("pl-{}", pl.id));
        let from_file = self.is_from_file(pl).await;
        let view = PlaylistView {
            id: pl.id.clone(),
            name: pl.name.clone(),
            comment: pl.comment.clone(),
            owner: pl.owner.clone(),
            public: pl.public,
            readonly: is_readonly(pl, from_file, principal),
            from_file,
            song_count: songs.len(),
            duration,
            created: pl.created_utc.clone(),
            changed,
            cover_art: self.playlist_cover(&pl.id, cover_art).await,
            smart_rules: smart_rules_of(pl),
        };
        Ok((view, songs))
    }

    async fn smart_playlist_matches(&self, pl: &PlaylistRecord, scope: &LibraryScope) -> Vec<(i64, String)> {
        let Some(store) = self.own_library.live_store() else {
            return Vec::new();
        };
        let rules = match pl.rules() {
            Some(Ok(rules)) => rules,
            Some(Err(error)) => {
                warn!(
                    "smart playlist {} has rules Octo can't read: {}",
                    pl.id, error.message
                );
                return Vec::new();
            }
            None => return Vec::new(),
        };
        let viewer_libs = match scope {
            LibraryScope::All => None,
            LibraryScope::Only(ids) => Some(ids.as_slice()),
        };
        let read = SmartRead {
            library: &store,
            user_data: &self.user_data,
            accounts: &self.accounts,
            owner: &pl.owner,
            viewer_libs,
            clean_only: false,
            unrated_is_explicit: false,
            now_ms: SystemClock.now_ms(),
        };
        match matching(&read, &rules, Some(&pl.id)).await {
            Ok(pairs) => pairs,
            Err(error) => {
                warn!("smart playlist {} could not be read: {}", pl.id, error.message);
                Vec::new()
            }
        }
    }

    async fn smart_playlist_ids(&self, pl: &PlaylistRecord, scope: &LibraryScope) -> Vec<String> {
        self.smart_playlist_matches(pl, scope)
            .await
            .into_iter()
            .map(|(_, id)| id)
            .collect()
    }

    async fn summarize_smart_playlist(
        &self,
        pl: &PlaylistRecord,
        principal: &Principal,
        scope: &LibraryScope,
    ) -> Result<PlaylistView, QueryError> {
        let mut changed = pl.updated_utc.clone();
        let (song_count, duration, cover_art) =
            if let (Some(query), Some(store)) = (self.query_engine(), self.own_library.live_store()) {
                let pairs = self.smart_playlist_matches(pl, scope).await;
                let ids: Vec<String> = pairs.iter().map(|(_, id)| id.clone()).collect();
                changed = self.smart_changed(pl, scope, &ids).await;
                let song_count = pairs.len();
                let duration = if pairs.is_empty() {
                    0
                } else {
                    let keys: Vec<i64> = pairs.iter().map(|(sk, _)| *sk).collect();
                    match duration_of(&store, keys).await {
                        Ok(total) => total,
                        Err(error) => {
                            warn!(
                                "smart playlist {} duration could not be read: {}",
                                pl.id, error.message
                            );
                            0
                        }
                    }
                };
                let cover_art = if let Some((_, first_id)) = pairs.first() {
                    let songs = query
                        .get_songs_by_ids(vec![first_id.clone()], scope.clone())
                        .await?;
                    songs
                        .first()
                        .map(|s| s.cover_art.clone())
                        .unwrap_or_else(|| format!("pl-{}", pl.id))
                } else {
                    format!("pl-{}", pl.id)
                };
                (song_count, duration, cover_art)
            } else {
                (0, 0, format!("pl-{}", pl.id))
            };
        let from_file = self.is_from_file(pl).await;
        Ok(PlaylistView {
            id: pl.id.clone(),
            name: pl.name.clone(),
            comment: pl.comment.clone(),
            owner: pl.owner.clone(),
            public: pl.public,
            readonly: is_readonly(pl, from_file, principal),
            from_file,
            song_count,
            duration,
            created: pl.created_utc.clone(),
            changed,
            cover_art: self.playlist_cover(&pl.id, cover_art).await,
            smart_rules: smart_rules_of(pl),
        })
    }

    /// The picture kept for playlist `id`.
    async fn playlist_picture(&self, id: &str) -> Option<Shown> {
        let (data, id) = (self.user_data.store().data_dir(), id.to_string());
        tokio::task::spawn_blocking(move || PictureOf::Playlist.shown(&data, &id))
            .await
            .ok()
            .flatten()
    }

    /// The cover id of playlist `id`: its own picture's, else `songs`, its first song's.
    async fn playlist_cover(&self, id: &str, songs: String) -> String {
        match self.playlist_picture(id).await {
            Some(picture) => PictureOf::Playlist.cover_id(id, &picture.version),
            None => songs,
        }
    }

    /// The picture kept for the playlist or station cover id `id` names. A playlist's is only for
    /// whoever may open the playlist.
    async fn item_picture(
        &self,
        id: &str,
        size: Option<i32>,
        principal: &Principal,
    ) -> Option<cover::CoverArtBytes> {
        let (data, cover_id) = (self.user_data.store().data_dir(), id.to_string());
        let (kind, id, path) = tokio::task::spawn_blocking(move || {
            let (kind, id) = item_pictures::find(&data, &cover_id)?;
            let path = kind.path(&data, &id);
            Some((kind, id, path))
        })
        .await
        .ok()??;
        if kind == PictureOf::Playlist {
            let (owner, public) = self.user_data.store().playlist_owner(&id).await.ok()??;
            if !sees_playlist(principal, &owner, public) {
                return None;
            }
        }
        cover::extract_cover(query::CoverTarget::image(path), size).await
    }

    fn external_track_cover_art(&self, ext: &ExternalTrackRecord) -> String {
        if let Some(reg) = &self.external_ids {
            reg.register(routing_for_external_track(ext))
        } else {
            ext.ext_id.clone()
        }
    }

    async fn summarize_manual_playlist(
        &self,
        pl: &PlaylistRecord,
        principal: &Principal,
        scope: &LibraryScope,
    ) -> Result<PlaylistView, QueryError> {
        let fallback_cover = || format!("pl-{}", pl.id);
        let shows_outside = self.shows_outside();
        let read_scope = self.manual_public_scope(pl, scope).await;
        let (song_count, duration, cover_art) = if pl.song_ids.is_empty() {
            (0, 0, fallback_cover())
        } else {
            let ext_map = self
                .user_data
                .get_external_tracks_by_ids(&pl.song_ids)
                .await
                .unwrap_or_default();
            if ext_map.is_empty() {
                if let Some(query) = self.query_engine() {
                    let summary = query
                        .summarize_local_playlist_tracks(&pl.song_ids, read_scope)
                        .await?;
                    (
                        summary.song_count,
                        summary.duration,
                        summary.first_cover_art.unwrap_or_else(fallback_cover),
                    )
                } else {
                    (0, 0, fallback_cover())
                }
            } else {
                let local_map = if let Some(query) = self.query_engine() {
                    let local_lookup_ids: Vec<String> = pl
                        .song_ids
                        .iter()
                        .filter_map(|id| match ext_map.get(id) {
                            Some(ext) => ext.bound_song_id.clone(),
                            None => Some(id.clone()),
                        })
                        .collect();
                    query.summarize_songs_by_ids(local_lookup_ids, read_scope).await?
                } else {
                    HashMap::new()
                };
                let mut count: usize = 0;
                let mut total_dur: i64 = 0;
                let mut first_cover: Option<String> = None;
                for raw_id in &pl.song_ids {
                    if let Some(ext) = ext_map.get(raw_id) {
                        if let Some(bound_id) = &ext.bound_song_id
                            && let Some(local) = local_map.get(bound_id)
                        {
                            count += 1;
                            total_dur += local.duration.max(0);
                            if first_cover.is_none() {
                                first_cover = Some(local.cover_art.clone());
                            }
                            continue;
                        }
                        if !shows_outside {
                            continue;
                        }
                        count += 1;
                        total_dur += i64::from(ext.duration_secs.unwrap_or(0).max(0));
                        if first_cover.is_none() {
                            first_cover = Some(self.external_track_cover_art(ext));
                        }
                    } else if let Some(local) = local_map.get(raw_id) {
                        count += 1;
                        total_dur += local.duration.max(0);
                        if first_cover.is_none() {
                            first_cover = Some(local.cover_art.clone());
                        }
                    }
                }
                (count, total_dur, first_cover.unwrap_or_else(fallback_cover))
            }
        };
        let from_file = self.is_from_file(pl).await;
        Ok(PlaylistView {
            id: pl.id.clone(),
            name: pl.name.clone(),
            comment: pl.comment.clone(),
            owner: pl.owner.clone(),
            public: pl.public,
            readonly: is_readonly(pl, from_file, principal),
            from_file,
            song_count,
            duration,
            created: pl.created_utc.clone(),
            changed: pl.updated_utc.clone(),
            cover_art: self.playlist_cover(&pl.id, cover_art).await,
            smart_rules: smart_rules_of(pl),
        })
    }

    async fn handle_get_playlists(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::playlists(fmt, &[]);
        };
        let filter_owner = param_non_empty(params, "username").filter(|_| principal.is_admin());
        let records = match self
            .user_data
            .list_visible_playlists(username, filter_owner)
            .await
        {
            Ok(list) => list,
            Err(e) => return map_user_data_error(fmt, e),
        };
        let views = match stream::iter(records)
            .map(|pl| async move {
                if pl.is_smart() {
                    self.summarize_smart_playlist(&pl, principal, scope).await
                } else {
                    self.summarize_manual_playlist(&pl, principal, scope).await
                }
            })
            .buffered(8)
            .try_collect::<Vec<_>>()
            .await
        {
            Ok(views) => views,
            Err(e) => return map_query_error(fmt, e),
        };
        response::playlists(fmt, &views)
    }

    async fn handle_get_playlist(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let pl = match self.user_data.get_playlist(id).await {
            Ok(Some(p)) => p,
            Ok(None) => return response::error(fmt, 70, "Playlist not found"),
            Err(e) => return map_user_data_error(fmt, e),
        };
        if !sees_playlist(principal, &pl.owner, pl.public) {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        match self.hydrate_playlist(&pl, principal, scope).await {
            Ok((view, songs)) => response::playlist_detail(fmt, &view, &songs),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_create_playlist(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        if let Principal::User(u) = principal
            && !u.roles.playlist_role
        {
            return response::error(fmt, 50, "User is not authorized to manage playlists");
        }
        let raw_song_ids = param_values(params, "songId");
        let song_ids = self.resolve_writable_playlist_song_ids(raw_song_ids, scope).await;

        let record = if let Some(playlist_id) = param_non_empty(params, "playlistId") {
            let new_name = param_non_empty(params, "name").map(str::to_string);
            match self
                .user_data
                .replace_manual_playlist_tracks(
                    playlist_id,
                    username,
                    principal.is_admin(),
                    new_name,
                    song_ids,
                )
                .await
            {
                Ok(pl) => pl,
                Err(e) => return map_user_data_error(fmt, e),
            }
        } else {
            let Some(name) = param_non_empty(params, "name") else {
                return response::error(fmt, 10, "Required parameter 'name' is missing");
            };
            let comment = param_non_empty(params, "comment").unwrap_or("");
            let public = parse_bool(params, "public").unwrap_or(false);
            match self
                .user_data
                .create_manual_playlist(username, name, comment, public, song_ids)
                .await
            {
                Ok(pl) => pl,
                Err(e) => return map_user_data_error(fmt, e),
            }
        };

        match self.hydrate_playlist(&record, principal, scope).await {
            Ok((view, songs)) => response::playlist_detail(fmt, &view, &songs),
            Err(e) => map_query_error(fmt, e),
        }
    }

    /// Where each song a person sees in a playlist is in the saved one: songs that are gone, held
    /// back or outside their libraries keep their saved place and are not shown.
    async fn shown_places(
        &self,
        playlist_id: &str,
        scope: &LibraryScope,
        fmt: &WireFormat,
    ) -> Result<Vec<usize>, Box<RenderedReply>> {
        let found = self.user_data.get_playlist(playlist_id).await;
        let Some(pl) = found.map_err(|error| Box::new(map_user_data_error(fmt, error)))? else {
            return Ok(Vec::new());
        };
        let shows_outside = self.shows_outside();
        let ext_map = self
            .user_data
            .get_external_tracks_by_ids(&pl.song_ids)
            .await
            .unwrap_or_default();
        let wanted: Vec<String> = pl
            .song_ids
            .iter()
            .filter_map(|id| match ext_map.get(id) {
                Some(ext) => ext.bound_song_id.clone(),
                None => Some(id.clone()),
            })
            .collect();
        let read_scope = self.manual_public_scope(&pl, scope).await;
        let local = match self.query_engine() {
            Some(query) => query
                .summarize_songs_by_ids(wanted, read_scope)
                .await
                .map_err(|error| Box::new(map_query_error(fmt, error)))?,
            None => HashMap::new(),
        };
        Ok(pl
            .song_ids
            .iter()
            .enumerate()
            .filter(|(_, id)| match ext_map.get(*id) {
                Some(ext) => {
                    shows_outside
                        || ext
                            .bound_song_id
                            .as_ref()
                            .is_some_and(|id| local.contains_key(id))
                }
                None => local.contains_key(*id),
            })
            .map(|(place, _)| place)
            .collect())
    }

    async fn handle_update_playlist(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        if let Principal::User(u) = principal
            && !u.roles.playlist_role
        {
            return response::error(fmt, 50, "User is not authorized to manage playlists");
        }
        let Some(playlist_id) = param_non_empty(params, "playlistId") else {
            return response::error(fmt, 10, "Required parameter 'playlistId' is missing");
        };
        let raw_adds = param_values(params, "songIdToAdd");
        let add_song_ids = self.resolve_writable_playlist_song_ids(raw_adds, scope).await;
        let places: Vec<usize> = param_values(params, "songIndexToRemove")
            .into_iter()
            .filter_map(|v| v.parse::<usize>().ok())
            .collect();
        let remove_indexes = if places.is_empty() {
            places
        } else {
            let shown = match self.shown_places(playlist_id, scope, fmt).await {
                Ok(shown) => shown,
                Err(reply) => return *reply,
            };
            places
                .into_iter()
                .filter_map(|place| shown.get(place).copied())
                .collect()
        };

        let patch = UpdatePlaylistPatch {
            name: param_non_empty(params, "name").map(str::to_string),
            comment: param_raw(params, "comment").map(str::to_string),
            public: parse_bool(params, "public"),
            add_song_ids,
            remove_indexes,
        };
        match self
            .user_data
            .update_playlist(playlist_id, username, principal.is_admin(), patch)
            .await
        {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_delete_playlist(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        if let Principal::User(user) = principal
            && !user.is_admin
            && !user.roles.playlist_role
        {
            return response::error(fmt, 50, "User is not authorized to manage playlists");
        }
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        match self
            .user_data
            .delete_playlist(id, username, principal.is_admin())
            .await
        {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    // -------------------------------------------------------------------------
    // Play queues
    // -------------------------------------------------------------------------

    async fn handle_get_play_queue(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        by_index: bool,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::play_queue(fmt, by_index, None);
        };
        let rec = match self.user_data.get_play_queue(username).await {
            Ok(Some(r)) => r,
            Ok(None) => return response::play_queue(fmt, by_index, None),
            Err(e) => return map_user_data_error(fmt, e),
        };
        let Some(query) = self.query_engine() else {
            return response::play_queue(fmt, by_index, None);
        };
        let mut entries = match self
            .get_songs_by_ids_for_play_queue(&query, &rec.song_ids, scope)
            .await
        {
            Ok(s) => s,
            Err(e) => return map_query_error(fmt, e),
        };
        self.enrich_songs(principal, &mut entries).await;
        // Remap `current_index` and `current_id` against surviving entries so deleted or
        // out-of-scope songs never produce out-of-bounds indices.
        let resolved_current_id = if let Some(ref cid) = rec.current_id {
            if entries.iter().any(|s| s.id == *cid) {
                Some(cid.clone())
            } else {
                self.get_song_for(&query, cid, scope)
                    .await
                    .ok()
                    .flatten()
                    .map(|s| s.id)
                    .filter(|live_id| entries.iter().any(|s| s.id == *live_id))
            }
        } else {
            None
        };
        let remapped_index = if entries.is_empty() {
            None
        } else if let Some(ref live_cid) = resolved_current_id {
            entries.iter().position(|s| s.id == *live_cid).map(|i| i as i64)
        } else if let Some(index) = rec.current_index.and_then(|index| usize::try_from(index).ok()) {
            let before = &rec.song_ids[..index.min(rec.song_ids.len())];
            match self.get_songs_by_ids_for_play_queue(&query, before, scope).await {
                Ok(kept) => Some(kept.len().min(entries.len() - 1) as i64),
                Err(e) => return map_query_error(fmt, e),
            }
        } else {
            None
        };
        // The saved place is inside the current song; without that song the next one starts over.
        let position_ms = if rec.current_id.is_some() && resolved_current_id.is_none() {
            0
        } else {
            rec.position_ms
        };
        let final_current_id = resolved_current_id.or_else(|| {
            remapped_index
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| entries.get(i))
                .map(|s| s.id.clone())
        });
        let view = PlayQueueView {
            current_id: final_current_id,
            current_index: remapped_index,
            position_ms,
            username: rec.username,
            changed: rec.changed_utc,
            changed_by: rec.changed_by,
            entries,
        };
        response::play_queue(fmt, by_index, Some(&view))
    }

    async fn handle_save_play_queue(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        headers: &HeaderMap,
        by_index: bool,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let song_ids = param_values(params, "id");
        let position_ms = parse_i64(params, "position").unwrap_or(0).max(0);
        let changed_by = queue_saver_name(headers)
            .unwrap_or_else(|| param_non_empty(params, "c").unwrap_or("Octo").to_string());
        let changed_utc = self.user_data.now_utc_str();

        let (current_id, current_index) = if by_index {
            let idx = parse_i64(params, "currentIndex").filter(|&i| i >= 0 && (i as usize) < song_ids.len());
            let cid = idx
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| song_ids.get(i).cloned());
            (cid, idx)
        } else {
            let cid = param_non_empty(params, "current").map(str::to_string);
            let idx = cid
                .as_deref()
                .and_then(|cur| song_ids.iter().position(|id| id == cur))
                .map(|i| i as i64);
            (cid, idx)
        };

        let record = PlayQueueRecord {
            username: username.to_string(),
            current_id,
            current_index,
            position_ms,
            changed_by,
            changed_utc: changed_utc.clone(),
            song_ids,
        };
        match self.user_data.save_play_queue(record).await {
            Ok(()) => with_octo_changed(response::ok_empty(fmt), fmt, &changed_utc),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    // -------------------------------------------------------------------------
    // Bookmarks
    // -------------------------------------------------------------------------

    async fn handle_get_bookmarks(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::bookmarks(fmt, &[]);
        };
        let list = match self.user_data.list_bookmarks(username).await {
            Ok(v) => v,
            Err(e) => return map_user_data_error(fmt, e),
        };
        if list.is_empty() {
            return response::bookmarks(fmt, &[]);
        }
        let Some(query) = self.query_engine() else {
            return response::bookmarks(fmt, &[]);
        };
        let ids: Vec<String> = list.iter().map(|b| b.song_id.clone()).collect();
        let mut songs = match self.get_songs_by_ids_for_play_queue(&query, &ids, scope).await {
            Ok(s) => s,
            Err(e) => return map_query_error(fmt, e),
        };
        self.enrich_songs(principal, &mut songs).await;
        let by_id: HashMap<String, SongItem> = songs.into_iter().map(|s| (s.id.clone(), s)).collect();
        let mut paired = Vec::new();
        for bm in list {
            if let Some(song) = by_id.get(&bm.song_id) {
                paired.push((bm, song.clone()));
            }
        }
        response::bookmarks(fmt, &paired)
    }

    async fn handle_create_bookmark(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let Some(raw_id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(position) = parse_i64(params, "position") else {
            return response::error(fmt, 10, "Required parameter 'position' is missing");
        };
        let comment = param_raw(params, "comment").unwrap_or("");
        let canonical_id = match self.query_engine() {
            Some(q) => q
                .resolve_entity_id(raw_id.to_string(), Some(ItemType::Song))
                .await
                .ok()
                .flatten()
                .map(|(_, live)| live)
                .unwrap_or_else(|| raw_id.to_string()),
            None => raw_id.to_string(),
        };
        match self
            .user_data
            .upsert_bookmark(username, &canonical_id, position, comment)
            .await
        {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_delete_bookmark(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let Some(raw_id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let canonical_id = match self.query_engine() {
            Some(q) => q
                .resolve_entity_id(raw_id.to_string(), Some(ItemType::Song))
                .await
                .ok()
                .flatten()
                .map(|(_, live)| live)
                .unwrap_or_else(|| raw_id.to_string()),
            None => raw_id.to_string(),
        };
        if let Err(e) = self.user_data.delete_bookmark(username, &canonical_id).await {
            return map_user_data_error(fmt, e);
        }
        if canonical_id != raw_id {
            let _ = self.user_data.delete_bookmark(username, raw_id).await;
        }
        response::ok_empty(fmt)
    }

    // -------------------------------------------------------------------------
    // Shares
    // -------------------------------------------------------------------------

    async fn hydrate_share_view(
        &self,
        share: &crate::services::user_data::ShareRecord,
        principal: &Principal,
        scope: &LibraryScope,
        base_url: &str,
    ) -> Result<ShareView, QueryError> {
        let mut entries = match self.query_engine() {
            Some(q) => q.get_songs_by_ids(share.entry_ids.clone(), scope.clone()).await?,
            None => Vec::new(),
        };
        self.enrich_songs(principal, &mut entries).await;
        Ok(ShareView {
            id: share.id.clone(),
            url: format!("{base_url}/share/{}", share.id),
            description: share.description.clone(),
            username: share.owner.clone(),
            created: share.created_utc.clone(),
            expires: share.expires_utc.clone(),
            visit_count: share.visit_count,
            last_visited: share.last_visited_utc.clone(),
            downloadable: share.downloadable,
            entries,
        })
    }

    async fn handle_get_shares(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        headers: &HeaderMap,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::shares(fmt, &[]);
        };
        let records = match self.user_data.list_shares(username, principal.is_admin()).await {
            Ok(v) => v,
            Err(e) => return map_user_data_error(fmt, e),
        };
        let base_url = share_base_url(&self.settings.current().server.public_url, headers);
        let mut views = Vec::with_capacity(records.len());
        for sh in &records {
            match self.hydrate_share_view(sh, principal, scope, &base_url).await {
                Ok(v) => views.push(v),
                Err(e) => return map_query_error(fmt, e),
            }
        }
        response::shares(fmt, &views)
    }

    async fn handle_create_share(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        headers: &HeaderMap,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        if let Principal::User(u) = principal
            && !u.roles.share_role
        {
            return response::error(fmt, 50, "User is not authorized to create shares");
        }
        let raw_ids = param_id_list(params, "id");
        if raw_ids.is_empty() {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        }

        let query = self.query_engine();
        let mut song_ids: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for raw_id in raw_ids {
            // Check playlist ID first (manual or smart). Shares stay strictly within the caller's
            // own library scope so another member's private-library tracks can never be snapshotted
            // into an unauthenticated `/share/` link.
            if let Ok(Some(pl)) = self.user_data.get_playlist(&raw_id).await {
                let allowed = sees_playlist(principal, &pl.owner, pl.public);
                if allowed
                    && let Ok((_, songs)) = self.hydrate_playlist_inner(&pl, principal, scope, false).await
                {
                    for s in songs {
                        if seen.insert(s.id.clone()) {
                            song_ids.push(s.id);
                        }
                    }
                    continue;
                }
            }
            if let Some(q) = &query {
                // Check album ID (expands to album's tracks).
                if let Ok(album_songs) = q.get_album_song_ids(raw_id.clone(), scope.clone()).await
                    && !album_songs.is_empty()
                {
                    for sid in album_songs {
                        if seen.insert(sid.clone()) {
                            song_ids.push(sid);
                        }
                    }
                    continue;
                }
                // Check song ID (resolving aliases).
                if let Ok(Some(song)) = q.get_song(raw_id.clone(), scope.clone()).await {
                    if seen.insert(song.id.clone()) {
                        song_ids.push(song.id);
                    }
                    continue;
                }
            }
        }

        if song_ids.is_empty() {
            return response::error(fmt, 70, "Shared item not found");
        }

        let description = param_raw(params, "description").unwrap_or("");
        let expires_utc = match parse_i64(params, "expires") {
            Some(ms) => DateTime::<Utc>::from_timestamp_millis(ms).filter(|_| ms > 0),
            None if StarOnArrival::is_octo_app(param_raw(params, "c")) => None,
            None => Some(self.user_data.now_utc() + SHARE_LASTS),
        }
        .map(format_utc);
        let downloadable = parse_bool(params, "downloadable").unwrap_or(false);

        let created = match self
            .user_data
            .create_share(username, description, song_ids, expires_utc, downloadable)
            .await
        {
            Ok(s) => s,
            Err(e) => return map_user_data_error(fmt, e),
        };
        let base_url = share_base_url(&self.settings.current().server.public_url, headers);
        match self
            .hydrate_share_view(&created, principal, scope, &base_url)
            .await
        {
            Ok(view) => response::shares(fmt, &[view]),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_update_share(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let description = param_raw(params, "description").map(str::to_string);
        let expires_utc = param_raw(params, "expires").map(|raw| {
            raw.trim()
                .parse::<i64>()
                .ok()
                .filter(|&ms| ms > 0)
                .and_then(DateTime::<Utc>::from_timestamp_millis)
                .map(format_utc)
        });
        let downloadable = parse_bool(params, "downloadable");
        match self
            .user_data
            .update_share(
                id,
                username,
                principal.is_admin(),
                description,
                expires_utc,
                downloadable,
            )
            .await
        {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_delete_share(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = principal.username() else {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        };
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        match self
            .user_data
            .delete_share(id, username, principal.is_admin())
            .await
        {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    // -------------------------------------------------------------------------
    // Internet radio stations
    // -------------------------------------------------------------------------

    async fn handle_get_internet_radio_stations(&self, fmt: &WireFormat) -> RenderedReply {
        match self.user_data.list_internet_radios().await {
            Ok(stations) => response::internet_radio_stations(fmt, &stations),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_create_internet_radio_station(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(stream_url) = param_non_empty(params, "streamUrl") else {
            return response::error(fmt, 10, "Required parameter 'streamUrl' is missing");
        };
        let Some(name) = param_non_empty(params, "name") else {
            return response::error(fmt, 10, "Required parameter 'name' is missing");
        };
        let homepage = param_non_empty(params, "homepageUrl")
            .or_else(|| param_non_empty(params, "homePageUrl"))
            .unwrap_or("");
        match self
            .user_data
            .create_internet_radio(name, stream_url, homepage)
            .await
        {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_update_internet_radio_station(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(stream_url) = param_non_empty(params, "streamUrl") else {
            return response::error(fmt, 10, "Required parameter 'streamUrl' is missing");
        };
        let Some(name) = param_non_empty(params, "name") else {
            return response::error(fmt, 10, "Required parameter 'name' is missing");
        };
        let homepage = param_non_empty(params, "homepageUrl")
            .or_else(|| param_non_empty(params, "homePageUrl"))
            .unwrap_or("");
        match self
            .user_data
            .update_internet_radio(id, name, stream_url, homepage)
            .await
        {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    async fn handle_delete_internet_radio_station(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        match self.user_data.delete_internet_radio(id).await {
            Ok(()) => response::ok_empty(fmt),
            Err(e) => map_user_data_error(fmt, e),
        }
    }

    // -------------------------------------------------------------------------
    // Transcoding decision
    // -------------------------------------------------------------------------

    async fn handle_transcode_decision(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        body: Option<&Bytes>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(media_id) = param_non_empty(params, "mediaId").or_else(|| param_non_empty(params, "id"))
        else {
            return response::error(fmt, 10, "Required parameter 'mediaId' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Song not found");
        };
        let song = match self.get_song_for(&query, media_id, scope).await {
            Ok(Some(s)) => s,
            Ok(None) => return response::error(fmt, 70, "Song not found"),
            Err(e) => return map_query_error(fmt, e),
        };
        let client_info: Option<TranscodeClientInfo> = body
            .filter(|b| !b.is_empty())
            .and_then(|b| serde_json::from_slice::<TranscodeClientInfo>(b).ok());

        let user_max_bit_rate = principal.as_user().map_or(0, |u| u.roles.max_bit_rate);
        let client_name = param_non_empty(params, "c")
            .or_else(|| {
                client_info
                    .as_ref()
                    .map(|c| c.name.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("");
        let player_cap = match principal.username() {
            Some(u) if !client_name.is_empty() => {
                self.user_data.get_player_cap(u, client_name).await.ok().flatten()
            }
            _ => None,
        };
        let req_format = param_non_empty(params, "format");
        let req_max_bit_rate = parse_i64(params, "maxBitRate").and_then(|v| i32::try_from(v).ok());

        let decision = transcode::build_transcode_decision(
            &song,
            client_info.as_ref(),
            req_format,
            req_max_bit_rate,
            user_max_bit_rate,
            player_cap.as_ref(),
        );
        response::transcode_decision(fmt, decision)
    }

    // -------------------------------------------------------------------------
    // Scan, lyrics, and account handlers
    // -------------------------------------------------------------------------

    async fn handle_scan_status(&self, scope: &LibraryScope, fmt: &WireFormat) -> RenderedReply {
        let state = self.own_library.state().get();
        let scanning = state.pass.is_some();
        let elsewhere = match self.own_library.live_store() {
            Some(store) => crate::services::own_library::libraries::songs_outside(&store, MAIN_LIBRARY_ID)
                .await
                .unwrap_or(0),
            None => 0,
        };
        let count = state.live_present_count() + elsewhere;
        let last_scan = state.last_pass.as_ref().map(|p| format_ms_utc(p.ended_ms));
        let folder_count = match self.query_engine() {
            Some(q) => q
                .library_counts(scope.clone())
                .await
                .map(|(folders, _)| u64::try_from(folders).unwrap_or(0))
                .unwrap_or(0),
            None => 0,
        };
        response::scan_status(fmt, scanning, count, folder_count, last_scan.as_deref())
    }

    async fn handle_start_scan(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let full = parse_bool(params, "fullScan").unwrap_or(false);
        match self.own_library.scan(full) {
            Ok(()) => self.handle_scan_status(scope, fmt).await,
            Err(other) => response::error(fmt, 0, &other.words()),
        }
    }

    async fn handle_lyrics_by_song_id(
        &self,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let enhanced = parse_bool(params, "enhanced").unwrap_or(false);
        let Some(query) = self.query_engine() else {
            return response::lyrics_list(fmt, None, "", "", enhanced);
        };
        let resolved = match self.resolve_song_file_for(&query, id, scope).await {
            Ok(Some(r)) => r,
            Ok(None) => return response::lyrics_list(fmt, None, "", "", enhanced),
            Err(e) => return map_query_error(fmt, e),
        };
        let artist = resolved.song.artist.clone();
        let title = resolved.song.title.clone();
        let found = lyrics::read_local_lyrics(resolved).await;
        response::lyrics_list(fmt, found.as_ref(), &artist, &title, enhanced)
    }

    async fn handle_legacy_lyrics(
        &self,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let artist = param_non_empty(params, "artist").unwrap_or("");
        let title = param_non_empty(params, "title").unwrap_or("");
        if artist.is_empty() && title.is_empty() {
            return response::legacy_lyrics(fmt, None, artist, title);
        }
        let Some(query) = self.query_engine() else {
            return response::legacy_lyrics(fmt, None, artist, title);
        };
        let resolved = match query
            .find_song_file_by_artist_title(artist.to_string(), title.to_string(), scope.clone())
            .await
        {
            Ok(Some(r)) => r,
            Ok(None) => return response::legacy_lyrics(fmt, None, artist, title),
            Err(e) => return map_query_error(fmt, e),
        };
        let song_artist = resolved.song.artist.clone();
        let song_title = resolved.song.title.clone();
        let found = lyrics::read_local_lyrics(resolved).await;
        response::legacy_lyrics(fmt, found.as_ref(), &song_artist, &song_title)
    }

    async fn handle_token_info(
        &self,
        params: &[(String, String)],
        client_ip: Option<IpAddr>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let api_key = param_non_empty(params, "apiKey");
        let has_other = param_non_empty(params, "u").is_some()
            || param_non_empty(params, "p").is_some()
            || param_non_empty(params, "t").is_some()
            || param_non_empty(params, "jwt").is_some();
        if api_key.is_some() && has_other {
            return response::error(fmt, 43, "Multiple authentication mechanisms provided");
        }
        if api_key.is_none() {
            return response::error(fmt, 10, "Required parameter 'apiKey' is missing");
        }
        let map = pairs_to_map(params);
        let ip = client_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        match self.accounts.authenticate_params(&map, None, ip).await {
            AccountAuthOutcome::Accepted(user) => response::token_info(fmt, &user.username),
            AccountAuthOutcome::MultipleAuthMechanisms => {
                response::error(fmt, 43, "Multiple authentication mechanisms provided")
            }
            AccountAuthOutcome::RateLimited(_) => {
                response::error(fmt, 40, "Too many failed sign-in attempts; try again later")
            }
            _ => response::error(fmt, 44, "Invalid API key"),
        }
    }

    async fn handle_get_user(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let target = param_non_empty(params, "username")
            .or_else(|| principal.username())
            .unwrap_or("");
        if target.is_empty() {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        }
        let same_user = principal
            .username()
            .is_some_and(|u| u.eq_ignore_ascii_case(target));
        if !principal.is_admin() && !same_user {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        match self.accounts.get_user_by_username(target).await {
            Ok(Some(user)) => response::user_detail(fmt, &user),
            Ok(None) => response::error(fmt, 70, "User not found"),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_get_users(&self, principal: &Principal, fmt: &WireFormat) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        match self.accounts.list_users().await {
            Ok(users) => response::users_list(fmt, &users),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_create_user(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(username) = param_non_empty(params, "username") else {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        };
        let Some(raw_password) = param_non_empty(params, "password") else {
            return response::error(fmt, 10, "Required parameter 'password' is missing");
        };
        let Some(password) = decode_subsonic_password(raw_password) else {
            return response::error(fmt, 10, "Invalid encoded password");
        };
        let email = param_non_empty(params, "email").unwrap_or("").to_string();
        let is_admin = parse_bool(params, "adminRole").unwrap_or(false);
        let roles = roles_from_params(params, UserRoles::default());
        let library_ids = parse_library_ids(params).unwrap_or_else(|| vec![1]);

        let input = CreateUserInput {
            username: username.to_string(),
            password,
            display_name: username.to_string(),
            email,
            is_admin,
            roles,
            library_ids,
        };
        match self.accounts.create_user(input).await {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_update_user(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(username) = param_non_empty(params, "username") else {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        };
        let existing = match self.accounts.get_user_by_username(username).await {
            Ok(Some(u)) => u,
            Ok(None) => return response::error(fmt, 70, "User not found"),
            Err(e) => return response::error(fmt, 0, &e.to_string()),
        };
        let password = match param_non_empty(params, "password") {
            Some(raw) => match decode_subsonic_password(raw) {
                Some(pw) => Some(pw),
                None => return response::error(fmt, 10, "Invalid encoded password"),
            },
            None => None,
        };
        let roles = roles_from_params(params, existing.roles.clone());
        let input = UpdateUserInput {
            display_name: None,
            email: param_non_empty(params, "email").map(str::to_string),
            is_admin: parse_bool(params, "adminRole"),
            disabled: None,
            password,
            roles: Some(roles),
            library_ids: parse_library_ids(params),
        };
        match self.accounts.update_user_by_username(username, input).await {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_delete_user(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(username) = param_non_empty(params, "username") else {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        };
        match self.accounts.delete_user_by_username(username).await {
            Ok(deleted) => {
                let _ = self.user_data.purge_user(&deleted).await;
                response::ok_empty(fmt)
            }
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_change_password(
        &self,
        principal: &Principal,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(username) = param_non_empty(params, "username") else {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        };
        let Some(raw_password) = param_non_empty(params, "password") else {
            return response::error(fmt, 10, "Required parameter 'password' is missing");
        };
        let Some(password) = decode_subsonic_password(raw_password) else {
            return response::error(fmt, 10, "Invalid encoded password");
        };
        let same_user = principal
            .username()
            .is_some_and(|u| u.eq_ignore_ascii_case(username));
        if !principal.is_admin() && !same_user {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        match self
            .accounts
            .change_password_by_username(username, &password)
            .await
        {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    // -------------------------------------------------------------------------
    // Cover art & media streaming / transcoding
    // -------------------------------------------------------------------------

    async fn extract_cover_art(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<cover::CoverArtBytes>, Box<RenderedReply>> {
        let fmt = wire_format(params);
        let principal = self.authenticate(params, headers, client_ip, &fmt).await?;
        if let Principal::User(user) = &principal
            && !user.is_admin
            && !user.roles.cover_art_role
        {
            return Err(Box::new(response::error(
                &fmt,
                50,
                "User is not authorized to fetch cover art",
            )));
        }
        let Some(id) = param_non_empty(params, "id") else {
            return Ok(None);
        };
        let scope = LibraryScope::for_principal(&principal, None);
        let uploaded_size = parse_i64(params, "size").and_then(|v| i32::try_from(v).ok());
        if let Some(found) = self.item_picture(id, uploaded_size, &principal).await {
            return Ok(Some(found));
        }
        if let Some(found) = self.artist_picture(id, uploaded_size, &scope).await {
            return Ok(Some(found));
        }
        let Some(query) = self.query_engine() else {
            return Ok(None);
        };
        let target = match query.resolve_cover_target(id.to_string(), scope.clone()).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                let fallback = if id.trim().starts_with("pl-") {
                    self.playlist_cover_target(&query, id, &principal, &scope).await
                } else if !matches!(scope, LibraryScope::All)
                    && self.cover_readable_via_public_playlist(id).await
                {
                    query
                        .resolve_cover_target(id.to_string(), LibraryScope::All)
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };
                match fallback {
                    Some(t) => t,
                    None => return Ok(None),
                }
            }
            Err(e) => {
                warn!("library_server cover target lookup failed for {id}: {e}");
                return Ok(None);
            }
        };
        let size = parse_i64(params, "size").and_then(|v| i32::try_from(v).ok());
        Ok(cover::extract_cover(target, size).await)
    }

    async fn serve_media_endpoint(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        is_head: bool,
        is_download: bool,
    ) -> Response {
        let fmt = wire_format(params);
        let principal = match self.authenticate(params, headers, client_ip, &fmt).await {
            Ok(p) => p,
            Err(reply) => return reply.into_response(),
        };

        // Enforce per-user streamRole / downloadRole capability flags.
        if let Principal::User(user) = &principal {
            if is_download && !user.roles.download_role {
                return response::error(&fmt, 50, "User is not authorized to download files").into_response();
            }
            if !is_download && !user.roles.stream_role {
                return response::error(&fmt, 50, "User is not authorized to stream media").into_response();
            }
        }

        let Some(id) = param_non_empty(params, "id") else {
            return response::error(&fmt, 10, "Required parameter 'id' is missing").into_response();
        };
        let scope = LibraryScope::for_principal(&principal, None);
        let Some(query) = self.query_engine() else {
            return response::error(&fmt, 70, "Song not found").into_response();
        };
        let resolved = match self.resolve_song_file_for(&query, id, &scope).await {
            Ok(Some(r)) => r,
            Ok(None) if is_download => {
                return self
                    .serve_zip_download(&principal, &scope, params, id, is_head, &fmt)
                    .await;
            }
            Ok(None) => return response::error(&fmt, 70, "Song not found").into_response(),
            Err(e) => return map_query_error(&fmt, e).into_response(),
        };

        if !is_download {
            let req_format = param_non_empty(params, "format");
            let req_max_bit_rate = parse_i64(params, "maxBitRate").and_then(|v| i32::try_from(v).ok());
            let time_offset = start_seconds(params, "timeOffset").unwrap_or(0);
            let user_max_bit_rate = principal.as_user().map_or(0, |u| u.roles.max_bit_rate);
            let client_name = param_non_empty(params, "c").unwrap_or("");
            let player_cap = match principal.username() {
                Some(u) if !client_name.is_empty() => {
                    self.user_data.get_player_cap(u, client_name).await.ok().flatten()
                }
                _ => None,
            };

            if let StreamPlan::Transcode {
                format,
                bit_rate,
                time_offset,
            } = transcode::decide_stream_plan(
                &resolved.song,
                req_format,
                req_max_bit_rate,
                time_offset,
                user_max_bit_rate,
                player_cap.as_ref(),
            ) {
                let ask = ConversionAsk {
                    path: &resolved.path,
                    format,
                    bit_rate,
                    time_offset,
                    headers,
                    is_head,
                };
                return match self.conversions.serve(ask).await {
                    Ok(resp) => resp,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        response::error(&fmt, 70, "Media file or transcoder not found").into_response()
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        (StatusCode::SERVICE_UNAVAILABLE, "Server transcode queue is busy").into_response()
                    }
                    Err(e) => {
                        warn!(
                            "library_server transcode failed for '{}': {e}",
                            resolved.path.display()
                        );
                        response::error(&fmt, 0, "Failed to transcode media file").into_response()
                    }
                };
            }
        }

        let download_name = if is_download {
            let fallback = format!("{}.{}", resolved.song.title, resolved.song.suffix);
            let name = resolved
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or(fallback);
            Some(name)
        } else {
            None
        };

        match media::serve_library_file(&resolved.path, headers, is_head, download_name.as_deref()).await {
            Ok(resp) => resp,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                response::error(&fmt, 70, "Media file not found on disk").into_response()
            }
            Err(e) => {
                warn!(
                    "library_server failed to stream '{}': {e}",
                    resolved.path.display()
                );
                response::error(&fmt, 0, "Failed to read media file").into_response()
            }
        }
    }

    async fn serve_transcode_stream_endpoint(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Response {
        let fmt = wire_format(params);
        let principal = match self.authenticate(params, headers, client_ip, &fmt).await {
            Ok(p) => p,
            Err(reply) => return reply.into_response(),
        };
        if let Principal::User(user) = &principal
            && !user.roles.stream_role
        {
            return response::error(&fmt, 50, "User is not authorized to stream media").into_response();
        }
        let Some(media_id) = param_non_empty(params, "mediaId").or_else(|| param_non_empty(params, "id"))
        else {
            return response::error(&fmt, 10, "Required parameter 'mediaId' is missing").into_response();
        };
        let Some(raw_tp) = param_non_empty(params, "transcodeParams") else {
            return response::error(&fmt, 10, "Required parameter 'transcodeParams' is missing")
                .into_response();
        };
        let Some(parsed) = transcode::parse_transcode_params(raw_tp) else {
            return response::error(&fmt, 10, "Invalid transcodeParams").into_response();
        };

        let scope = LibraryScope::for_principal(&principal, None);
        let Some(query) = self.query_engine() else {
            return response::error(&fmt, 70, "Song not found").into_response();
        };
        let resolved = match self.resolve_song_file_for(&query, media_id, &scope).await {
            Ok(Some(r)) => r,
            Ok(None) => return response::error(&fmt, 70, "Song not found").into_response(),
            Err(e) => return map_query_error(&fmt, e).into_response(),
        };

        let user_max_bit_rate = principal.as_user().map_or(0, |u| u.roles.max_bit_rate);
        let client_name = param_non_empty(params, "c").unwrap_or("");
        let player_cap = match principal.username() {
            Some(u) if !client_name.is_empty() => {
                self.user_data.get_player_cap(u, client_name).await.ok().flatten()
            }
            _ => None,
        };
        let effective = transcode::effective_bit_rate_cap(
            (parsed.max_bit_rate > 0).then_some(parsed.max_bit_rate),
            user_max_bit_rate,
            player_cap.as_ref(),
        );
        let enforced = transcode::effective_bit_rate_cap(None, user_max_bit_rate, player_cap.as_ref());
        let player_target = player_cap
            .as_ref()
            .and_then(|c| transcode::TranscodeFormat::parse(&c.format));
        let mut chosen_format = parsed.format;
        if enforced > 0 && chosen_format == transcode::TranscodeFormat::Flac {
            chosen_format = player_target
                .filter(|&f| f != transcode::TranscodeFormat::Flac)
                .unwrap_or(transcode::TranscodeFormat::Mp3);
        }
        let bit_rate = if chosen_format == transcode::TranscodeFormat::Flac {
            0
        } else if effective > 0 {
            effective.clamp(32, 320)
        } else {
            chosen_format.default_kbps()
        };
        let time_offset = start_seconds(params, "offset")
            .or_else(|| start_seconds(params, "timeOffset"))
            .unwrap_or(0);

        let ask = ConversionAsk {
            path: &resolved.path,
            format: chosen_format,
            bit_rate,
            time_offset,
            headers,
            is_head: false,
        };
        match self.conversions.serve(ask).await {
            Ok(resp) => resp,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                response::error(&fmt, 70, "Media file or transcoder not found").into_response()
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                (StatusCode::SERVICE_UNAVAILABLE, "Server transcode queue is busy").into_response()
            }
            Err(e) => {
                warn!(
                    "library_server getTranscodeStream failed for '{}': {e}",
                    resolved.path.display()
                );
                response::error(&fmt, 0, "Failed to transcode media file").into_response()
            }
        }
    }
}

#[async_trait]
impl LocalUpstream for LibraryServer {
    async fn handle_rest(
        &self,
        endpoint: &str,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Result<RelayResponse, RelayError> {
        let action = normalize_endpoint(endpoint);
        if action.eq_ignore_ascii_case("getCoverArt") {
            return match self.extract_cover_art(params, headers, client_ip).await {
                Ok(Some(art)) => Ok(RelayResponse {
                    body: art.bytes,
                    content_type: Some(art.content_type),
                }),
                Ok(None) => Err(RelayError::Http("Cover art not found".to_string())),
                Err(reply) => Ok(reply.into_relay_response()),
            };
        }
        let reply = self
            .dispatch_rest(endpoint, params, headers, None, client_ip)
            .await;
        Ok(reply.into_relay_response())
    }

    async fn handle_dated_image(
        &self,
        endpoint: &str,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<Bytes>, RelayError> {
        let action = normalize_endpoint(endpoint);
        if !action.eq_ignore_ascii_case("getCoverArt") {
            return Ok(None);
        }
        match self.extract_cover_art(params, headers, client_ip).await {
            Ok(Some(art)) if !art.last_modified.is_empty() => Ok(Some(art.bytes)),
            _ => Ok(None),
        }
    }

    async fn handle_raw(
        &self,
        endpoint: &str,
        method: &Method,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Result<RawRelayResult, RelayError> {
        if let Some(native) = self
            .answer_native(endpoint, method, params, headers, body, client_ip)
            .await
        {
            return Ok(native);
        }
        let action = normalize_endpoint(endpoint);
        if action.eq_ignore_ascii_case("getCoverArt") {
            return match self.extract_cover_art(params, headers, client_ip).await {
                Ok(Some(art)) => Ok(RawRelayResult {
                    status: 200,
                    body: art.bytes,
                    content_type: Some(art.content_type),
                    response_headers: vec![
                        ("Last-Modified".to_string(), art.last_modified),
                        ("ETag".to_string(), art.etag),
                        ("Cache-Control".to_string(), "public, max-age=86400".to_string()),
                    ],
                }),
                Ok(None) => Ok(RawRelayResult {
                    status: 404,
                    body: Bytes::new(),
                    content_type: None,
                    response_headers: Vec::new(),
                }),
                Err(reply) => Ok(reply.into_raw_relay()),
            };
        }
        let reply = self
            .dispatch_rest(endpoint, params, headers, body, client_ip)
            .await;
        Ok(reply.into_raw_relay())
    }

    async fn handle_stream(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        is_head: bool,
        is_download: bool,
    ) -> Response {
        self.serve_media_endpoint(params, headers, client_ip, is_head, is_download)
            .await
    }

    async fn handle_transcode_stream(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Response {
        self.serve_transcode_stream_endpoint(params, headers, client_ip)
            .await
    }

    async fn handle_cover_art(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        let art = match self.extract_cover_art(params, headers, client_ip).await {
            Ok(Some(art)) => art,
            Ok(None) => return None,
            Err(reply) => return Some(reply.into_response()),
        };
        if etag_matches_if_none_match(headers, &art.etag) {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::NOT_MODIFIED;
            let out = resp.headers_mut();
            if let Ok(val) = HeaderValue::from_str(&art.last_modified) {
                out.insert(header::LAST_MODIFIED, val);
            }
            if let Ok(val) = HeaderValue::from_str(&art.etag) {
                out.insert(header::ETAG, val);
            }
            out.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            );
            return Some(resp);
        }
        let mut resp = Response::new(Body::from(art.bytes));
        *resp.status_mut() = StatusCode::OK;
        let out = resp.headers_mut();
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&art.content_type).unwrap_or(HeaderValue::from_static("image/jpeg")),
        );
        if let Ok(val) = HeaderValue::from_str(&art.last_modified) {
            out.insert(header::LAST_MODIFIED, val);
        }
        if let Ok(val) = HeaderValue::from_str(&art.etag) {
            out.insert(header::ETAG, val);
        }
        out.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=86400"),
        );
        Some(resp)
    }

    async fn open_audio_stream(
        &self,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<DirectStreamInfo>, RelayError> {
        let fmt = wire_format(params);
        let principal = match self.authenticate(params, headers, client_ip, &fmt).await {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let Some(id) = param_non_empty(params, "id") else {
            return Ok(None);
        };
        let scope = LibraryScope::for_principal(&principal, None);
        let Some(query) = self.query_engine() else {
            return Ok(None);
        };
        let resolved = match self.resolve_song_file_for(&query, id, &scope).await {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(None),
            Err(e) => {
                warn!("library_server open_audio_stream lookup failed for {id}: {e}");
                return Ok(None);
            }
        };
        match media::open_library_audio_stream(&resolved).await {
            Ok(stream) => Ok(Some(stream)),
            Err(e) => {
                warn!(
                    "library_server open_audio_stream failed for '{}': {e}",
                    resolved.path.display()
                );
                Ok(None)
            }
        }
    }

    async fn handle_native(
        self: Arc<Self>,
        endpoint: &str,
        method: &Method,
        params: &[(String, String)],
        headers: &HeaderMap,
        body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        self.respond_native(endpoint, method, params, headers, body, client_ip)
            .await
    }

    async fn handle_events(
        &self,
        _endpoint: &str,
        params: &[(String, String)],
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Response {
        static SSE_SEMAPHORE: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
            std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(64)));

        let fmt = wire_format(params);
        if let Err(reply) = self.sign_in(params, headers, client_ip, &fmt).await {
            return reply.into_response();
        }
        let Ok(permit) = Arc::clone(&*SSE_SEMAPHORE).try_acquire_owned() else {
            return (StatusCode::SERVICE_UNAVAILABLE, "Too many active event streams").into_response();
        };
        // Authenticated, concurrency-bounded SSE keepalive stream for `api/events` in Octo mode.
        let stream = futures::stream::unfold((0u64, permit), |(tick, permit)| async move {
            if tick > 0 {
                tokio::time::sleep(Duration::from_secs(25)).await;
            }
            let event = format!("event: keepAlive\ndata: {{\"ts\":{tick}}}\n\n");
            Some((
                Ok::<Bytes, std::io::Error>(Bytes::from(event)),
                (tick + 1, permit),
            ))
        });
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::OK;
        let out = resp.headers_mut();
        out.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        out.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        out.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
        resp
    }
}

fn normalize_endpoint(endpoint: &str) -> &str {
    let trimmed = endpoint.trim().trim_start_matches('/');
    let without_rest = if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("rest/") {
        &trimmed[5..]
    } else {
        trimmed
    };
    let without_query = without_rest.split('?').next().unwrap_or(without_rest);
    if without_query.len() >= 5 && without_query[without_query.len() - 5..].eq_ignore_ascii_case(".view") {
        &without_query[..without_query.len() - 5]
    } else {
        without_query
    }
}

fn pairs_to_map(params: &[(String, String)]) -> IndexMap<String, String> {
    let mut map = IndexMap::with_capacity(params.len());
    for (k, v) in params {
        // Canonicalize standard Subsonic/OpenSubsonic auth keys case-insensitively so clients
        // sending `apikey=` or `U=` authenticate cleanly.
        let canonical = match k.to_ascii_lowercase().as_str() {
            "u" => "u".to_string(),
            "p" => "p".to_string(),
            "t" => "t".to_string(),
            "s" => "s".to_string(),
            "apikey" => "apiKey".to_string(),
            "jwt" => "jwt".to_string(),
            _ => k.clone(),
        };
        map.insert(canonical, v.clone());
    }
    map
}

fn wire_format(params: &[(String, String)]) -> WireFormat {
    WireFormat::from_params(param_non_empty(params, "f"), param_non_empty(params, "callback"))
}

fn param_raw<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn param_non_empty<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    param_raw(params, key).map(str::trim).filter(|v| !v.is_empty())
}

/// The device saving a play queue, by the name it sends in `X-Octo-Device-Name`, read as the
/// Family gate reads it and shown as Octo Connect shows device names.
fn queue_saver_name(headers: &HeaderMap) -> Option<String> {
    let raw = String::from_utf8_lossy(headers.get("x-octo-device-name")?.as_bytes()).into_owned();
    let name =
        crate::services::connect::hub::clean_name(&octo_core::family::device::decode_device_name(raw.trim()));
    (!name.is_empty()).then_some(name)
}

/// A savePlayQueue answer that also says when the queue was saved (`octoChanged`): a field in
/// JSON, an attribute of `subsonic-response` in XML.
fn with_octo_changed(reply: RenderedReply, fmt: &WireFormat, changed_utc: &str) -> RenderedReply {
    let text = String::from_utf8_lossy(&reply.body).into_owned();
    let body = match fmt {
        WireFormat::Xml => {
            let escaped = changed_utc
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('"', "&quot;");
            text.replacen(
                "<subsonic-response",
                &format!("<subsonic-response octoChanged=\"{escaped}\""),
                1,
            )
        }
        WireFormat::Json | WireFormat::Jsonp(_) => {
            let (head, json, tail) = match fmt {
                WireFormat::Jsonp(callback) => {
                    let inner = text
                        .strip_prefix(&format!("{callback}("))
                        .and_then(|rest| rest.strip_suffix(");"))
                        .unwrap_or(&text);
                    (format!("{callback}("), inner.to_string(), ");".to_string())
                }
                _ => (String::new(), text.clone(), String::new()),
            };
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&json) else {
                return reply;
            };
            if let Some(root) = value
                .get_mut("subsonic-response")
                .and_then(serde_json::Value::as_object_mut)
            {
                root.insert(
                    "octoChanged".into(),
                    serde_json::Value::String(changed_utc.to_string()),
                );
            }
            format!("{head}{value}{tail}")
        }
    };
    RenderedReply {
        body: Bytes::from(body),
        content_type: reply.content_type,
    }
}

fn param_values(params: &[(String, String)], key: &str) -> Vec<String> {
    params
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

fn param_id_list(params: &[(String, String)], key: &str) -> Vec<String> {
    params
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(key))
        .flat_map(|(_, v)| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_i64(params: &[(String, String)], key: &str) -> Option<i64> {
    param_non_empty(params, key)?.parse::<i64>().ok()
}

/// The place in a song an answer starts from, in whole seconds; None when it is the beginning. A
/// client may send a fraction.
fn start_seconds(params: &[(String, String)], key: &str) -> Option<u64> {
    let seconds = param_non_empty(params, key)?.trim().parse::<f64>().ok()?;
    (seconds.is_finite() && seconds >= 1.0).then_some(seconds as u64)
}

/// What a `search` (version 1) or `search3` asks for.
fn search_query(params: &[(String, String)], version: u8) -> SearchQuery {
    if version == 1 {
        SearchQuery {
            query: param_non_empty(params, "query")
                .or_else(|| param_non_empty(params, "any"))
                .or_else(|| param_non_empty(params, "title"))
                .or_else(|| param_non_empty(params, "artist"))
                .or_else(|| param_non_empty(params, "album"))
                .unwrap_or("")
                .to_string(),
            artist_count: 0,
            artist_offset: 0,
            album_count: 0,
            album_offset: 0,
            song_count: parse_usize(params, "count", 20, 500),
            song_offset: parse_usize(params, "offset", 0, MAX_SONG_OFFSET),
        }
    } else {
        SearchQuery {
            query: param_raw(params, "query").unwrap_or("").to_string(),
            artist_count: parse_usize(params, "artistCount", 20, 500),
            artist_offset: parse_usize(params, "artistOffset", 0, 100_000),
            album_count: parse_usize(params, "albumCount", 20, 500),
            album_offset: parse_usize(params, "albumOffset", 0, 100_000),
            song_count: parse_usize(params, "songCount", 20, 500),
            song_offset: parse_usize(params, "songOffset", 0, MAX_SONG_OFFSET),
        }
    }
}

fn parse_usize(params: &[(String, String)], key: &str, default: usize, max: usize) -> usize {
    param_non_empty(params, key)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
        .min(max)
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("true") || trimmed == "1" {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case("false") || trimmed == "0" {
        Some(false)
    } else {
        None
    }
}

fn parse_bool(params: &[(String, String)], key: &str) -> Option<bool> {
    parse_bool_str(param_non_empty(params, key)?)
}

fn parse_library_ids(params: &[(String, String)]) -> Option<Vec<i64>> {
    let raw_list = param_id_list(params, "musicFolderId");
    let mut ids = Vec::new();
    for part in raw_list {
        if let Ok(id) = part.parse::<i64>()
            && id > 0
        {
            ids.push(id);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

/// Where a share link points: the public address the owner set, else the address asked.
fn share_base_url(public_url: &str, headers: &HeaderMap) -> String {
    let set = normalize_address(public_url);
    if set.is_empty() {
        base_url_from_headers(headers)
    } else {
        set
    }
}

fn base_url_from_headers(headers: &HeaderMap) -> String {
    // Never trust unvalidated X-Forwarded-* headers from arbitrary clients (prevents host header
    // injection into share links); validate `Host` strictly and fall back to localhost.
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|h| {
            !h.is_empty()
                && h.len() <= 253
                && !h.bytes().any(|b| {
                    b.is_ascii_control()
                        || b.is_ascii_whitespace()
                        || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#')
                })
        })
        .unwrap_or("localhost");
    format!("http://{host}")
}

fn roles_from_params(params: &[(String, String)], mut roles: UserRoles) -> UserRoles {
    if let Some(v) = parse_bool(params, "downloadRole") {
        roles.download_role = v;
    }
    if let Some(v) = parse_bool(params, "uploadRole") {
        roles.upload_role = v;
    }
    if let Some(v) = parse_bool(params, "playlistRole") {
        roles.playlist_role = v;
    }
    if let Some(v) = parse_bool(params, "coverArtRole") {
        roles.cover_art_role = v;
    }
    if let Some(v) = parse_bool(params, "commentRole") {
        roles.comment_role = v;
    }
    if let Some(v) = parse_bool(params, "podcastRole") {
        roles.podcast_role = v;
    }
    if let Some(v) = parse_bool(params, "streamRole") {
        roles.stream_role = v;
    }
    if let Some(v) = parse_bool(params, "jukeboxRole") {
        roles.jukebox_role = v;
    }
    if let Some(v) = parse_bool(params, "shareRole") {
        roles.share_role = v;
    }
    if let Some(v) = parse_bool(params, "videoConversionRole") {
        roles.video_conversion_role = v;
    }
    if let Some(v) = parse_bool(params, "scrobblingEnabled") {
        roles.scrobbling_enabled = v;
    }
    if let Some(v) = parse_i64(params, "maxBitRate")
        && let Ok(rate) = i32::try_from(v.max(0))
    {
        roles.max_bit_rate = rate;
    }
    roles
}

fn map_query_error(fmt: &WireFormat, err: QueryError) -> RenderedReply {
    warn!("library_server query error: {err}");
    response::error(fmt, 0, &err.to_string())
}

fn map_user_data_error(fmt: &WireFormat, err: UserDataError) -> RenderedReply {
    let code = err.subsonic_code();
    if code == 0 {
        warn!("library_server user_data error: {err}");
    }
    response::error(fmt, code, &err.to_string())
}

/// Evaluates an HTTP `If-None-Match` header against a strong entity tag per RFC 9110 §13.1.2
/// (weak comparison: strips optional `W/` prefixes and accepts `*` or comma-separated lists).
pub(crate) fn etag_matches_if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    let target = etag.trim().strip_prefix("W/").unwrap_or(etag.trim());
    if target.is_empty() {
        return false;
    }
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == target)
}

/// Whether `principal` may open a playlist of `owner`'s.
fn sees_playlist(principal: &Principal, owner: &str, public: bool) -> bool {
    public
        || principal.is_admin()
        || principal
            .username()
            .is_some_and(|user| user.eq_ignore_ascii_case(owner))
}
