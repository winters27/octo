//! In-process OpenSubsonic/Subsonic library server backed by Octo's own `library.db` and
//! `accounts.db`.
//!
//! Mounted as `LocalUpstream` inside `SubsonicProxyService`. When `Server:Mode` is
//! `ServerMode::Octo`, every Subsonic relay (`relay`, `relay_safe`, `relay_dated_image`,
//! `relay_raw`, `relay_stream`, `relay_download`, `relay_head`, `relay_cover_art`,
//! `open_audio_stream`, `relay_events`) routes here in-process with zero external Navidrome URL.

pub mod cover;
pub mod lyrics;
pub mod media;
pub mod query;
pub mod response;

#[cfg(test)]
mod tests;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use indexmap::IndexMap;
use octo_core::settings::SettingsStore;
use tracing::warn;

use crate::services::accounts::{
    AccountAuthOutcome, AccountService, CreateUserInput, Principal, UpdateUserInput, UserRoles,
    decode_subsonic_password, extract_bearer_header,
};
use crate::services::i_download_service::DirectStreamInfo;
use crate::services::own_library::service::{OwnLibraryService, Refusal};
use crate::services::subsonic::subsonic_proxy_service::{
    LocalUpstream, RawRelayResult, RelayError, RelayResponse,
};

use self::query::{
    AlbumListQuery, AlbumListSort, LibraryQuery, LibraryScope, QueryError, RandomSongsQuery, SearchQuery,
    format_ms_utc,
};
use self::response::{RenderedReply, WireFormat};

/// In-process OpenSubsonic server over Octo's own `library.db` and `accounts.db`.
pub struct LibraryServer {
    own_library: Arc<OwnLibraryService>,
    accounts: Arc<AccountService>,
    settings: Arc<SettingsStore>,
}

impl LibraryServer {
    pub fn new(
        own_library: Arc<OwnLibraryService>,
        accounts: Arc<AccountService>,
        settings: Arc<SettingsStore>,
    ) -> Arc<Self> {
        Arc::new(Self {
            own_library,
            accounts,
            settings,
        })
    }

    fn query_engine(&self) -> Option<LibraryQuery> {
        self.own_library.live_store().map(LibraryQuery::new)
    }

    async fn authenticate(
        &self,
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        fmt: &WireFormat,
    ) -> Result<Principal, Box<RenderedReply>> {
        let bearer = extract_bearer_header(headers);
        let ip = client_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        match self
            .accounts
            .authenticate_params(params, bearer.as_deref(), ip)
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
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> RenderedReply {
        let _ = &self.settings;
        let fmt = wire_format(params);
        let action = normalize_endpoint(endpoint);

        // `getOpenSubsonicExtensions` is unauthenticated per OpenSubsonic spec.
        if action.eq_ignore_ascii_case("getOpenSubsonicExtensions") {
            return response::open_subsonic_extensions(&fmt);
        }

        // `tokenInfo` authenticates strictly via `apiKey`.
        if action.eq_ignore_ascii_case("tokenInfo") {
            return self.handle_token_info(params, &fmt).await;
        }

        let principal = match self.authenticate(params, headers, client_ip, &fmt).await {
            Ok(p) => p,
            Err(reply) => return *reply,
        };

        let music_folder_id = parse_i64(params, "musicFolderId");
        let scope = LibraryScope::for_principal(&principal, music_folder_id);

        match action.to_ascii_lowercase().as_str() {
            "ping" => response::ok_empty(&fmt),
            "getlicense" => response::license(&fmt),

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

            // Browsing & catalog endpoints.
            "getmusicfolders" => self.handle_music_folders(&scope, &fmt).await,
            "getindexes" => self.handle_indexes(&scope, params, &fmt).await,
            "getmusicdirectory" => self.handle_music_directory(&scope, params, &fmt).await,
            "getgenres" => self.handle_genres(&scope, &fmt).await,
            "getartists" => self.handle_artists(&scope, &fmt).await,
            "getartist" => self.handle_artist(&scope, params, &fmt).await,
            "getalbum" => self.handle_album(&scope, params, &fmt).await,
            "getsong" => self.handle_song(&scope, params, &fmt).await,
            "getalbumlist" => self.handle_album_list(&scope, params, false, &fmt).await,
            "getalbumlist2" => self.handle_album_list(&scope, params, true, &fmt).await,
            "getrandomsongs" => self.handle_random_songs(&scope, params, &fmt).await,
            "getsongsbygenre" => self.handle_songs_by_genre(&scope, params, &fmt).await,

            // Search endpoints.
            "search" => self.handle_search(&scope, params, 1, &fmt).await,
            "search2" => self.handle_search(&scope, params, 2, &fmt).await,
            "search3" => self.handle_search(&scope, params, 3, &fmt).await,

            // Local lyrics endpoints.
            "getlyricsbysongid" => self.handle_lyrics_by_song_id(&scope, params, &fmt).await,
            "getlyrics" => self.handle_legacy_lyrics(&scope, params, &fmt).await,

            // Videos (music-only server).
            "getvideos" => response::ok_empty_element(&fmt, "videos"),
            "getvideoinfo" => response::error(&fmt, 70, "Video not found"),

            // User-state and external metadata endpoints: clean empty Subsonic envelopes.
            "getartistinfo" => response::ok_empty_element(&fmt, "artistInfo"),
            "getartistinfo2" => response::ok_empty_element(&fmt, "artistInfo2"),
            "getalbuminfo" => response::ok_empty_element(&fmt, "albumInfo"),
            "getalbuminfo2" => response::ok_empty_element(&fmt, "albumInfo"),
            "getsimilarsongs" => response::ok_empty_element(&fmt, "similarSongs"),
            "getsimilarsongs2" => response::ok_empty_element(&fmt, "similarSongs2"),
            "gettopsongs" => response::ok_empty_element(&fmt, "topSongs"),
            "getnowplaying" => response::ok_empty_element(&fmt, "nowPlaying"),
            "getstarred" => response::ok_empty_element(&fmt, "starred"),
            "getstarred2" => response::ok_empty_element(&fmt, "starred2"),
            "getplaylists" => response::ok_empty_element(&fmt, "playlists"),
            "getbookmarks" => response::ok_empty_element(&fmt, "bookmarks"),
            "getplayqueue" => response::ok_empty_element(&fmt, "playQueue"),
            "getplayqueuebyindex" => response::ok_empty_element(&fmt, "playQueueByIndex"),
            "getshares" => response::ok_empty_element(&fmt, "shares"),
            "getinternetradiostations" => response::ok_empty_element(&fmt, "internetRadioStations"),
            "scrobble" | "star" | "unstar" | "setrating" | "saveplayqueue" | "saveplayqueuebyindex" => {
                response::ok_empty(&fmt)
            }

            _ => response::error(&fmt, 0, &format!("Endpoint not supported: {action}")),
        }
    }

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
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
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
            Ok(indexes) => {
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
                response::indexes(fmt, &indexes)
            }
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_music_directory(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Directory not found");
        };
        match query.get_music_directory(id.to_string(), scope.clone()).await {
            Ok(Some(dir)) => response::music_directory(fmt, &dir),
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

    async fn handle_artists(&self, scope: &LibraryScope, fmt: &WireFormat) -> RenderedReply {
        let Some(query) = self.query_engine() else {
            return response::artists(fmt, &query::ArtistsResult { buckets: Vec::new() });
        };
        match query.get_artists(scope.clone()).await {
            Ok(res) => response::artists(fmt, &res),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_artist(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Artist not found");
        };
        match query.get_artist(id.to_string(), scope.clone()).await {
            Ok(Some(detail)) => response::artist_detail(fmt, &detail),
            Ok(None) => response::error(fmt, 70, "Artist not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_album(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Album not found");
        };
        match query.get_album(id.to_string(), scope.clone()).await {
            Ok(Some(detail)) => response::album_detail(fmt, &detail),
            Ok(None) => response::error(fmt, 70, "Album not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_song(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let Some(query) = self.query_engine() else {
            return response::error(fmt, 70, "Song not found");
        };
        match query.get_song(id.to_string(), scope.clone()).await {
            Ok(Some(song)) => response::song_detail(fmt, &song),
            Ok(None) => response::error(fmt, 70, "Song not found"),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_album_list(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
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
        let req = AlbumListQuery {
            sort,
            size,
            offset,
            from_year,
            to_year,
            genre,
        };
        match query.get_album_list(req, scope.clone()).await {
            Ok(albums) => response::album_list(fmt, v2, &albums),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_random_songs(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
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
            Ok(songs) => response::song_list(fmt, "randomSongs", &songs),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_songs_by_genre(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(genre) = param_non_empty(params, "genre") else {
            return response::error(fmt, 10, "Required parameter 'genre' is missing");
        };
        let count = parse_usize(params, "count", 10, 500);
        let offset = parse_usize(params, "offset", 0, 100_000);
        let Some(query) = self.query_engine() else {
            return response::song_list(fmt, "songsByGenre", &[]);
        };
        match query
            .get_songs_by_genre(genre.to_string(), count, offset, scope.clone())
            .await
        {
            Ok(songs) => response::song_list(fmt, "songsByGenre", &songs),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_search(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        version: u8,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let raw_query = if version == 1 {
            params
                .get("query")
                .or_else(|| params.get("any"))
                .or_else(|| params.get("title"))
                .or_else(|| params.get("artist"))
                .or_else(|| params.get("album"))
                .cloned()
                .unwrap_or_default()
        } else {
            params.get("query").cloned().unwrap_or_default()
        };

        let req = if version == 1 {
            SearchQuery {
                query: raw_query,
                artist_count: 0,
                artist_offset: 0,
                album_count: 0,
                album_offset: 0,
                song_count: parse_usize(params, "count", 20, 500),
                song_offset: parse_usize(params, "offset", 0, 100_000),
            }
        } else {
            SearchQuery {
                query: raw_query,
                artist_count: parse_usize(params, "artistCount", 20, 500),
                artist_offset: parse_usize(params, "artistOffset", 0, 100_000),
                album_count: parse_usize(params, "albumCount", 20, 500),
                album_offset: parse_usize(params, "albumOffset", 0, 100_000),
                song_count: parse_usize(params, "songCount", 20, 500),
                song_offset: parse_usize(params, "songOffset", 0, 100_000),
            }
        };

        let Some(query) = self.query_engine() else {
            return response::search_results(fmt, version, &query::SearchResults::default());
        };
        match query.search(req, scope.clone()).await {
            Ok(results) => response::search_results(fmt, version, &results),
            Err(e) => map_query_error(fmt, e),
        }
    }

    async fn handle_scan_status(&self, scope: &LibraryScope, fmt: &WireFormat) -> RenderedReply {
        let state = self.own_library.state().get();
        let scanning = state.pass.is_some();
        let count = state.counts.present;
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
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let full = parse_bool(params, "fullScan").unwrap_or(false);
        match self.own_library.scan(full) {
            Ok(()) | Err(Refusal::Busy) => self.handle_scan_status(scope, fmt).await,
            Err(other) => response::error(fmt, 0, &other.words()),
        }
    }

    async fn handle_lyrics_by_song_id(
        &self,
        scope: &LibraryScope,
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let enhanced = parse_bool(params, "enhanced").unwrap_or(false);
        let Some(query) = self.query_engine() else {
            return response::lyrics_list(fmt, None, "", "", enhanced);
        };
        let resolved = match query.resolve_song_file(id.to_string(), scope.clone()).await {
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
        params: &IndexMap<String, String>,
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

    async fn handle_token_info(&self, params: &IndexMap<String, String>, fmt: &WireFormat) -> RenderedReply {
        let api_key = param_non_empty(params, "apiKey");
        let has_user = param_non_empty(params, "u").is_some();
        if api_key.is_some() && has_user {
            return response::error(fmt, 43, "Multiple authentication mechanisms provided");
        }
        let Some(api_key) = api_key else {
            return response::error(fmt, 10, "Required parameter 'apiKey' is missing");
        };
        match self.accounts.resolve_api_key_username(api_key).await {
            Some(username) => response::token_info(fmt, &username),
            None => response::error(fmt, 44, "Invalid API key"),
        }
    }

    async fn handle_get_user(
        &self,
        principal: &Principal,
        params: &IndexMap<String, String>,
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
        params: &IndexMap<String, String>,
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
        params: &IndexMap<String, String>,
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
        params: &IndexMap<String, String>,
        fmt: &WireFormat,
    ) -> RenderedReply {
        if !principal.is_admin() {
            return response::error(fmt, 50, "User is not authorized for the given operation");
        }
        let Some(username) = param_non_empty(params, "username") else {
            return response::error(fmt, 10, "Required parameter 'username' is missing");
        };
        match self.accounts.delete_user_by_username(username).await {
            Ok(_) => response::ok_empty(fmt),
            Err(e) => response::error(fmt, 0, &e.to_string()),
        }
    }

    async fn handle_change_password(
        &self,
        principal: &Principal,
        params: &IndexMap<String, String>,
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

    async fn extract_cover_art(
        &self,
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Result<Option<cover::CoverArtBytes>, Box<RenderedReply>> {
        let fmt = wire_format(params);
        let principal = self.authenticate(params, headers, client_ip, &fmt).await?;
        let Some(id) = param_non_empty(params, "id") else {
            return Ok(None);
        };
        let scope = LibraryScope::for_principal(&principal, None);
        let Some(query) = self.query_engine() else {
            return Ok(None);
        };
        let target = match query.resolve_cover_target(id.to_string(), scope.clone()).await {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(None),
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
        params: &IndexMap<String, String>,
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
        let resolved = match query.resolve_song_file(id.to_string(), scope.clone()).await {
            Ok(Some(r)) => r,
            Ok(None) => return response::error(&fmt, 70, "Song not found").into_response(),
            Err(e) => return map_query_error(&fmt, e).into_response(),
        };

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
}

#[async_trait]
impl LocalUpstream for LibraryServer {
    async fn handle_rest(
        &self,
        endpoint: &str,
        params: &IndexMap<String, String>,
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
        let reply = self.dispatch_rest(endpoint, params, headers, client_ip).await;
        Ok(reply.into_relay_response())
    }

    async fn handle_dated_image(
        &self,
        endpoint: &str,
        params: &IndexMap<String, String>,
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
        _method: &Method,
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        _body: Option<&Bytes>,
        client_ip: Option<IpAddr>,
    ) -> Result<RawRelayResult, RelayError> {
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
        let reply = self.dispatch_rest(endpoint, params, headers, client_ip).await;
        Ok(reply.into_raw_relay())
    }

    async fn handle_stream(
        &self,
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
        is_head: bool,
        is_download: bool,
    ) -> Response {
        self.serve_media_endpoint(params, headers, client_ip, is_head, is_download)
            .await
    }

    async fn handle_cover_art(
        &self,
        params: &IndexMap<String, String>,
        headers: &HeaderMap,
        client_ip: Option<IpAddr>,
    ) -> Option<Response> {
        let art = match self.extract_cover_art(params, headers, client_ip).await {
            Ok(Some(art)) => art,
            Ok(None) => return None,
            Err(reply) => return Some(reply.into_response()),
        };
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
        params: &IndexMap<String, String>,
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
        let resolved = match query.resolve_song_file(id.to_string(), scope.clone()).await {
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

    async fn handle_events(
        &self,
        _endpoint: &str,
        _params: &IndexMap<String, String>,
        _headers: &HeaderMap,
        _client_ip: Option<IpAddr>,
    ) -> Response {
        // Minimal SSE keepalive stream for clients subscribing to `api/events` in Octo mode.
        let stream = futures::stream::unfold(0u64, |tick| async move {
            if tick > 0 {
                tokio::time::sleep(Duration::from_secs(25)).await;
            }
            let event = format!("event: keepAlive\ndata: {{\"ts\":{tick}}}\n\n");
            Some((Ok::<Bytes, std::io::Error>(Bytes::from(event)), tick + 1))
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

fn wire_format(params: &IndexMap<String, String>) -> WireFormat {
    WireFormat::from_params(
        params.get("f").map(String::as_str),
        params.get("callback").map(String::as_str),
    )
}

fn param_non_empty<'a>(params: &'a IndexMap<String, String>, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .or_else(|| {
            params
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        })
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

fn parse_i64(params: &IndexMap<String, String>, key: &str) -> Option<i64> {
    param_non_empty(params, key)?.parse::<i64>().ok()
}

fn parse_usize(params: &IndexMap<String, String>, key: &str, default: usize, max: usize) -> usize {
    param_non_empty(params, key)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
        .min(max)
}

fn parse_bool(params: &IndexMap<String, String>, key: &str) -> Option<bool> {
    let raw = param_non_empty(params, key)?;
    if raw.eq_ignore_ascii_case("true") || raw == "1" {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" {
        Some(false)
    } else {
        None
    }
}

fn parse_library_ids(params: &IndexMap<String, String>) -> Option<Vec<i64>> {
    let raw = param_non_empty(params, "musicFolderId")?;
    let mut ids = Vec::new();
    for part in raw.split(',') {
        if let Ok(id) = part.trim().parse::<i64>()
            && id > 0
        {
            ids.push(id);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

fn roles_from_params(params: &IndexMap<String, String>, mut roles: UserRoles) -> UserRoles {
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
