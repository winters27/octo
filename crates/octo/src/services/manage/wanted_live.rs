//! Wanted over the running server: MusicBrainz through the shared client, ListenBrainz's fresh
//! releases, Deezer's album lists, the outside-id registry, album holds, Family requests, the
//! library database (or Navidrome's search) for "here", and the download and import lists. The
//! world holds the server weakly; once the server is gone every answer is "could not ask".

use std::net::IpAddr;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use octo_core::common::octo_user_agent;
use octo_core::common::song_identity::SongIdentity;
use octo_core::family::abilities::AddToLibrary;
use octo_core::family::request::{FamilyRequest, RequestKind, RequestOutcome, RequestState};
use octo_core::soulseek::soulseek_metadata_service::{RoutingKind, SoulseekRouting};
use octo_store::Store;
use octo_subsonic::subsonic_request_parser::Parameters;
use serde_json::Value;
use tracing::warn;

use super::release_worker::{ReleaseWake, ReleaseWorker, WORKER_NAME};
use super::wanted::*;
use crate::app::{AppInner, AppState};
use crate::services::accounts::{AuthUser, Principal};
use crate::services::common::AcquisitionTarget;
use crate::services::common::acquisition_tracker::{AcquisitionEnd, WantOutcome, key_of};
use crate::services::family::{LibraryScope as MemberScope, WriteDecision};
use crate::services::fingerprint::music_brainz_client::Lane;
use crate::services::fingerprint::music_brainz_client::wanted::{
    ArtistChoice, ArtistNow, GroupFact, MbAnswer,
};
use crate::services::framework::http::client_builder;
use crate::services::library_server::query::LibraryScope as GrantScope;
use crate::services::metadata::Searched;
use crate::services::soulseek::SoulseekMetadataService;
use crate::services::subsonic::subsonic_proxy_service::SubsonicProxyService;
use crate::services::user_data::wanted_store::Failure;

pub const FRESH_URL: &str =
    "https://api.listenbrainz.org/1/explore/fresh-releases/?days=30&future=true&sort=release_date";
const STOPPING: &str = "Octo is stopping. Try again in a moment.";
const GONE_WORDS: &str = "That download can't be tried again.";

pub struct LiveWorld {
    inner: Weak<AppInner>,
    wake: Arc<ReleaseWake>,
    /// The ListenBrainz client; only the worker has one.
    fresh: Option<reqwest::Client>,
    fresh_url: String,
}

impl LiveWorld {
    /// For a request handler: no ListenBrainz client.
    pub fn new(state: &AppState) -> Arc<LiveWorld> {
        Arc::new(LiveWorld {
            inner: Arc::downgrade(&state.inner),
            wake: Arc::clone(&state.wanted_wake),
            fresh: None,
            fresh_url: FRESH_URL.to_string(),
        })
    }

    /// For the release worker, with its ListenBrainz client.
    pub fn for_worker(state: &AppState) -> Arc<LiveWorld> {
        Arc::new(LiveWorld {
            inner: Arc::downgrade(&state.inner),
            wake: Arc::clone(&state.wanted_wake),
            fresh: Some(fresh_client()),
            fresh_url: FRESH_URL.to_string(),
        })
    }

    fn state(&self) -> Option<AppState> {
        self.inner.upgrade().map(|inner| AppState { inner })
    }
}

/// Wanted for one request handler.
pub fn wanted_for(state: &AppState) -> Arc<Wanted> {
    Wanted::new(LiveWorld::new(state))
}

/// Octo runs its own accounts and library (else it sits in front of Navidrome), as the server
/// started; a mode saved since applies after a restart.
pub fn octo_mode(state: &AppState) -> bool {
    state.settings.startup_mode().is_octo()
}

pub(super) fn fresh_client() -> reqwest::Client {
    client_builder()
        .timeout(Duration::from_secs(10))
        .user_agent(octo_user_agent::value())
        .build()
        .expect("the ListenBrainz HTTP client builds")
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// ListenBrainz's fresh releases, read from its answer.
pub fn read_fresh(doc: &Value) -> Vec<FreshRelease> {
    let Some(releases) = doc.pointer("/payload/releases").and_then(Value::as_array) else {
        return Vec::new();
    };
    releases
        .iter()
        .filter_map(|release| {
            let rg_mbid = text(release, "release_group_mbid");
            let artist_mbids: Vec<String> = release
                .get("artist_mbids")
                .and_then(Value::as_array)
                .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            if rg_mbid.is_empty() || artist_mbids.is_empty() {
                return None;
            }
            let secondary = text(release, "release_group_secondary_type");
            Some(FreshRelease {
                rg_mbid,
                title: text(release, "release_name"),
                artist_credit: text(release, "artist_credit_name"),
                artist_mbids,
                date: text(release, "release_date"),
                primary_type: text(release, "release_group_primary_type"),
                secondary_type: (!secondary.is_empty()).then_some(secondary),
            })
        })
        .collect()
}

/// Asks ListenBrainz once; None when it could not be asked or answered something unreadable.
pub async fn fetch_fresh(client: &reqwest::Client, url: &str) -> Option<Vec<FreshRelease>> {
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    let doc = serde_json::from_slice::<Value>(&bytes).ok()?;
    doc.pointer("/payload/releases")?;
    Some(read_fresh(&doc))
}

/// One person's outcome of a download's end, as Wanted reads it.
pub fn want_of(outcome: &WantOutcome) -> EndWant {
    match outcome {
        WantOutcome::Open | WantOutcome::Later(_) => EndWant::Open,
        WantOutcome::Landed { .. } => EndWant::Landed,
        WantOutcome::Failed(why) => EndWant::Failed(why.clone()),
        WantOutcome::Left => EndWant::Left,
    }
}

pub fn end_note(end: &AcquisitionEnd) -> EndNote {
    EndNote {
        key: end.key.clone(),
        title: end.title.clone().unwrap_or_default(),
        artist: end.artist.clone().unwrap_or_default(),
        album: String::new(),
        album_keys: end.album_keys.clone(),
        wants: end
            .wants
            .iter()
            .map(|want| (want.person.clone(), want_of(&want.outcome)))
            .collect(),
    }
}

fn family_answer(request: &FamilyRequest) -> FamilyAnswer {
    let state = if matches!(request.outcome, Some(RequestOutcome::AlreadyShared)) {
        FamilyState::AlreadyShared
    } else {
        match request.state {
            RequestState::Pending => FamilyState::Pending,
            RequestState::Approved => FamilyState::Approved,
            RequestState::Declined => FamilyState::Declined,
            RequestState::Cancelled => FamilyState::Cancelled,
            RequestState::Done => FamilyState::Done,
            RequestState::Failed => FamilyState::Failed,
        }
    };
    let why = request
        .failure
        .clone()
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| request.note.clone());
    FamilyAnswer {
        id: request.id.clone(),
        state,
        why,
    }
}

/// The Family target of an outside song: a Soulseek id is itself; others are `ext-` ids.
fn song_target(provider: &str, external_id: &str) -> String {
    if provider.eq_ignore_ascii_case(SoulseekMetadataService::PROVIDER_NAME) {
        external_id.to_string()
    } else {
        format!("ext-{provider}-song-{external_id}")
    }
}

/// The `search3` parameters that ask for albums titled `title`, twenty at most.
pub fn search3_album_query(title: &str) -> [(&'static str, String); 4] {
    [
        ("query", title.to_string()),
        ("songCount", "0".to_string()),
        ("artistCount", "0".to_string()),
        ("albumCount", "20".to_string()),
    ]
}

/// The album a `search3` answer lists as `title` by `artist` (any year when `year` is 0 or the
/// entry names none): its entry, which carries its `id` and `songCount`. The one matcher behind the
/// scan account's "here", a person's "here" and the album-heart check (7.58).
pub fn matching_album<'a>(doc: &'a Value, artist: &str, title: &str, year: i32) -> Option<&'a Value> {
    let (wanted_title, wanted_artist) = (SongIdentity::key(title), SongIdentity::key(artist));
    doc.pointer("/subsonic-response/searchResult3/album")
        .and_then(Value::as_array)?
        .iter()
        .find(|album| {
            SongIdentity::key(&text(album, "name")) == wanted_title
                && SongIdentity::key(&text(album, "artist")) == wanted_artist
                && (year == 0
                    || album
                        .get("year")
                        .and_then(Value::as_i64)
                        .is_none_or(|y| y == i64::from(year)))
        })
}

/// What a `search3` answer says about the album: Here or NotHere, Refused when Navidrome refused
/// the sign-in, or Unknown for a failed or unreadable answer.
pub fn album_in_search(asked: &Asked, artist: &str, title: &str, year: i32) -> HereAnswer {
    match asked {
        Asked::Answer(doc) if matching_album(doc, artist, title, year).is_some() => HereAnswer::Here,
        Asked::Answer(_) => HereAnswer::NotHere,
        Asked::Refused => HereAnswer::Refused,
        Asked::NoAnswer => HereAnswer::Unknown,
    }
}

/// One Subsonic call to Navidrome as Octo's scan account; the body of an HTTP 200, or None.
pub(crate) async fn ask_as_scan(
    state: &AppState,
    base: &str,
    action: &str,
    extra: &[(&str, String)],
) -> Option<Vec<u8>> {
    let (user, token, salt) = state.navidrome_identity.get_scan_auth()?;
    let mut query: Vec<(&str, String)> = vec![
        ("u", user),
        ("t", token),
        ("s", salt),
        ("c", "octo".to_string()),
        ("v", "1.16.1".to_string()),
        ("f", "json".to_string()),
    ];
    query.extend(extra.iter().cloned());
    let url = format!("{}/rest/{action}", base.trim_end_matches('/'));
    let response = state.http.get(&url).query(&query).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.bytes().await.ok().map(|bytes| bytes.to_vec())
}

/// How many music folders a `getMusicFolders` answer lists, or None for a failed answer.
pub fn folder_count(body: &[u8]) -> Option<usize> {
    let doc = serde_json::from_slice::<Value>(body).ok()?;
    if doc.pointer("/subsonic-response/status").and_then(Value::as_str) != Some("ok") {
        return None;
    }
    Some(
        doc.pointer("/subsonic-response/musicFolders/musicFolder")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
    )
}

/// Navidrome mode without a follower database: is the album in Navidrome's own search, as Octo's
/// scan account sees it. That account sees every music folder, so its answer stands only when
/// Navidrome has exactly one; with more (or with no scan account at all) only the person's own
/// sign-in can say, and the answer is AskAsPerson. The folder count is read at most once a minute
/// ([`music_folder_count`]). The address carries the album title MusicBrainz gave and the scan
/// account Octo already uses for Navidrome, nothing of the person's.
pub async fn navidrome_album_here(state: &AppState, artist: &str, title: &str, year: i32) -> HereAnswer {
    let base = state.settings.current().subsonic.url.clone().unwrap_or_default();
    if base.trim().is_empty() {
        return HereAnswer::Unknown;
    }
    if state.navidrome_identity.get_scan_auth().is_none() {
        return HereAnswer::AskAsPerson;
    }
    let Some(count) = music_folder_count(state, &base).await else {
        return HereAnswer::Unknown;
    };
    if count != 1 {
        return HereAnswer::AskAsPerson;
    }
    match ask_as_scan(state, &base, "search3", &search3_album_query(title)).await {
        // The scan account's own refusal says nothing about the person's library.
        Some(body) => match album_in_search(&Asked::of_body(&body), artist, title, year) {
            HereAnswer::Refused => HereAnswer::Unknown,
            answer => answer,
        },
        None => HereAnswer::Unknown,
    }
}

/// How long a count read by [`music_folder_count`] stands.
pub const FOLDERS_KEPT: Duration = Duration::from_secs(60);

/// How many music folders Octo's scan account sees in Navidrome at `base`: `getMusicFolders`
/// within [`PERSON_WAIT`], kept for [`FOLDERS_KEPT`] in `ReleaseWake::folders`, which the worker
/// and the album-heart check share. None when it could not be read; nothing is kept then.
pub async fn music_folder_count(state: &AppState, base: &str) -> Option<usize> {
    if let Some((at, count)) = *state.wanted_wake.folders.lock()
        && at.elapsed() < FOLDERS_KEPT
    {
        return Some(count);
    }
    let asked = ask_as_scan(state, base, "getMusicFolders", &[]);
    let count = tokio::time::timeout(PERSON_WAIT, asked)
        .await
        .ok()
        .flatten()
        .and_then(|body| folder_count(&body))?;
    *state.wanted_wake.folders.lock() = Some((Instant::now(), count));
    Some(count)
}

/// The sign-in parameters a call carried, the only ones a question asked as its person passes on.
const SIGN_IN: [&str; 8] = ["u", "p", "t", "s", "apiKey", "jwt", "v", "c"];
/// At least one of these makes a call signed in (a bare `u` is not).
const SECRETS: [&str; 4] = ["t", "p", "apiKey", "jwt"];

/// Navidrome asked as one person through the relay every Navidrome-mode action uses, with only the
/// sign-in their own call carried. It lives only as long as that call's work: nothing of it is
/// stored, logged (no Debug) or sent anywhere but that relay.
pub struct RelaySearch {
    user: String,
    proxy: SubsonicProxyService,
    sign_in: Parameters,
}

impl RelaySearch {
    /// The call's sign-in, for `user`; None when it carried no secret of its own.
    pub fn of_call(user: &str, proxy: SubsonicProxyService, parameters: &Parameters) -> Option<RelaySearch> {
        let sign_in: Parameters = parameters
            .iter()
            .filter(|(key, _)| SIGN_IN.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let signed = SECRETS
            .iter()
            .any(|key| sign_in.get(*key).is_some_and(|value| !value.is_empty()));
        (signed && !user.trim().is_empty()).then(|| RelaySearch {
            user: user.trim().to_string(),
            proxy,
            sign_in,
        })
    }
}

#[async_trait]
impl PersonSearch for RelaySearch {
    fn user(&self) -> &str {
        &self.user
    }

    async fn album_here(&self, artist: &str, title: &str, year: i32) -> HereAnswer {
        album_in_search(
            &self.ask("search3", &search3_album_query(title)).await,
            artist,
            title,
            year,
        )
    }

    /// The call with the person's sign-in and `query`, in JSON; NoAnswer when the relay failed.
    async fn ask(&self, endpoint: &str, query: &[(&str, String)]) -> Asked {
        let mut ask = self.sign_in.clone();
        ask.insert("f".into(), "json".into());
        for (key, value) in query {
            ask.insert((*key).into(), value.clone());
        }
        match self.proxy.relay_safe(&format!("rest/{endpoint}"), &ask).await {
            Some(relay) => Asked::of_body(&relay.body),
            None => Asked::NoAnswer,
        }
    }
}

/// Runs after every signed-in `/rest` call (`serve_context`): in Navidrome mode, when the caller
/// has held "here" questions and was not settled in the last [`PERSON_SETTLE_GAP_MS`], they are
/// settled in a background task with this call's sign-in, never on the call's own path. One map
/// lookup when there is nothing to do (Octo mode never holds a question, so it always is). A
/// settle Navidrome refused (a wrong or forged sign-in) gives its turn back, so it cannot keep the
/// person's real calls from settling; it costs one relayed `search3`. A timeout keeps the turn
/// ([`PersonAsks::end_settle`]).
pub fn settle_after_call(state: &AppState, user: &str, parameters: &Parameters, client: Option<IpAddr>) {
    let asks = &state.wanted_wake.person_asks;
    let Some(previous) = asks.take_due(user, chrono::Utc::now().timestamp_millis()) else {
        return;
    };
    let search = (!octo_mode(state))
        .then(|| RelaySearch::of_call(user, state.subsonic_proxy.for_client(client), parameters))
        .flatten();
    let Some(search) = search else {
        asks.give_back(user, previous);
        return;
    };
    let (state, user) = (state.clone(), user.to_string());
    tokio::spawn(async move {
        let search = Arc::new(search);
        let settled = wanted_for(&state)
            .settle_as_person(Arc::clone(&search) as Arc<dyn PersonSearch>)
            .await;
        let mut refused = matches!(settled, Ok(PersonSettle { refused: true, .. }));
        // The same sign-in, refused for Wanted, is not tried again for the hearts.
        if !refused {
            refused = super::wanted_hearts::settle_hearts(&state, search.as_ref(), &user).await.refused;
        }
        state.wanted_wake.person_asks.end_settle(&user, previous, refused);
        if let Err(error) = settled {
            warn!("Wanted could not settle held questions as the person: {error}");
        }
    });
}

/// Which libraries a "here" question looks in: `only` (None: every library; empty: none), less
/// `not`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibFilter {
    pub only: Option<Vec<i64>>,
    pub not: Vec<i64>,
}

fn id_list(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// Whether `library.db` has the album in a library `filter` lets through: by release-group MBID,
/// or by album artist, title and year (0: any year).
pub fn album_in_libraries(
    conn: &rusqlite::Connection,
    filter: &LibFilter,
    rg_mbid: &str,
    artist: &str,
    title: &str,
    year: i32,
) -> rusqlite::Result<bool> {
    let mut scope = String::new();
    if let Some(only) = &filter.only {
        if only.is_empty() {
            return Ok(false);
        }
        scope.push_str(&format!(" AND lib IN ({})", id_list(only)));
    }
    if !filter.not.is_empty() {
        scope.push_str(&format!(" AND lib NOT IN ({})", id_list(&filter.not)));
    }
    let found: i64 = conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM album WHERE missing_since IS NULL{scope} AND (
                 (?1 <> '' AND mbz_release_group_id = ?1)
                 OR (lower(name) = lower(?2) AND lower(album_artist) = lower(?3)
                     AND (?4 = 0 OR max_year = ?4))))"
        ),
        rusqlite::params![rg_mbid, title, artist, year],
        |row| row.get(0),
    )?;
    Ok(found == 1)
}

/// The libraries `user` can see in `library.db`. Octo mode reads the account's grants through
/// `LibraryScope::for_principal`, the rule every library read applies; a follower database in
/// Navidrome mode starts from every library. Either way another member's own library is left out
/// (`ScopeResolver::allows_library`). None when the account could not be read.
async fn visible_libs(state: &AppState, user: &str) -> Option<LibFilter> {
    let only = if octo_mode(state) {
        match state.accounts.get_user_by_username(user).await {
            Ok(Some(account)) => {
                let principal = Principal::User(AuthUser {
                    id: account.id,
                    username: account.username,
                    display_name: account.display_name,
                    email: account.email,
                    is_admin: account.is_admin,
                    roles: account.roles,
                    library_ids: account.library_ids,
                });
                match GrantScope::for_principal(&principal, None) {
                    GrantScope::All => None,
                    GrantScope::Only(ids) => Some(ids),
                }
            }
            Ok(None) => Some(Vec::new()),
            Err(error) => {
                warn!("Wanted could not read an account's libraries: {error}");
                return None;
            }
        }
    } else {
        None
    };
    let viewer = MemberScope::Viewer(user.to_string());
    let not = state
        .library_scope
        .personal_library_ids()
        .into_iter()
        .filter(|lib| !state.library_scope.allows_library(&viewer, *lib))
        .collect();
    Some(LibFilter { only, not })
}

#[async_trait]
impl WantedWorld for LiveWorld {
    async fn store(&self) -> Result<Store, WantedError> {
        let state = self.state().ok_or(WantedError::Store)?;
        if let Some(store) = state.user_data.live_store() {
            return Ok(store);
        }
        state.user_data.open_store().await.map_err(|error| {
            warn!("Wanted could not open userdata.db: {error}");
            WantedError::Store
        })?;
        state.user_data.live_store().ok_or(WantedError::Store)
    }

    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    fn wake(&self) {
        self.wake.wake();
    }

    fn failures_changed(&self) {
        self.wake.mark_failures();
    }

    fn person_asks(&self) -> &PersonAsks {
        &self.wake.person_asks
    }

    async fn find_artists(&self, name: &str) -> MbAnswer<Vec<ArtistChoice>> {
        let Some(state) = self.state() else {
            return MbAnswer::Busy;
        };
        state.music_brainz.wanted_find_artists(name).await
    }

    async fn artist_now(&self, mbid: &str, person_waits: bool) -> MbAnswer<ArtistNow> {
        let Some(state) = self.state() else {
            return MbAnswer::Busy;
        };
        let lane = if person_waits {
            Lane::Foreground
        } else {
            Lane::Background
        };
        state.music_brainz.wanted_artist_now(mbid, lane).await
    }

    async fn release_groups(&self, artist_mbid: &str) -> MbAnswer<Vec<GroupFact>> {
        let Some(state) = self.state() else {
            return MbAnswer::Busy;
        };
        state
            .music_brainz
            .wanted_release_groups(artist_mbid, Lane::Background)
            .await
    }

    async fn release_group(&self, rg_mbid: &str, person_waits: bool) -> MbAnswer<GroupFact> {
        let Some(state) = self.state() else {
            return MbAnswer::Busy;
        };
        let lane = if person_waits {
            Lane::Foreground
        } else {
            Lane::Background
        };
        state.music_brainz.wanted_release_group(rg_mbid, lane).await
    }

    async fn track_counts(&self, rg_mbid: &str) -> MbAnswer<Vec<i32>> {
        let Some(state) = self.state() else {
            return MbAnswer::Busy;
        };
        state
            .music_brainz
            .wanted_group_track_counts(rg_mbid, Lane::Background)
            .await
    }

    async fn fresh_releases(&self) -> Option<Vec<FreshRelease>> {
        fetch_fresh(self.fresh.as_ref()?, &self.fresh_url).await
    }

    async fn provider_albums(&self, artist: &str) -> Option<Vec<ProviderAlbum>> {
        let state = self.state()?;
        let hits = match state
            .deezer_metadata
            .search_artists_checked(artist, 5, true)
            .await
        {
            Searched::Answered(hits) => hits,
            Searched::CouldNotAsk => return None,
        };
        let wanted = SongIdentity::key(artist);
        let Some(hit) = hits.iter().find(|hit| SongIdentity::key(&hit.name) == wanted) else {
            return Some(Vec::new());
        };
        let albums = state
            .deezer_metadata
            .get_artist_albums_on(&hit.deezer_id, &hit.name, true, 3)
            .await;
        Some(
            albums
                .into_iter()
                .map(|album| ProviderAlbum {
                    id: album.deezer_id,
                    title: album.title,
                    artist: album.artist,
                    release_date: album.release_date,
                    track_count: album.track_count,
                    explicit: album.explicit_lyrics,
                })
                .collect(),
        )
    }

    fn album_target(&self, album: &ProviderAlbum) -> (String, String) {
        let Some(state) = self.state() else {
            return (String::new(), String::new());
        };
        let id = state.external_id_registry.register(SoulseekRouting {
            kind: RoutingKind::Album,
            artist: Some(album.artist.clone()),
            album: Some(album.title.clone()),
            external_album_id: Some(album.id.clone()),
            total_tracks: (album.track_count > 0).then_some(album.track_count),
            ..Default::default()
        });
        (SoulseekMetadataService::PROVIDER_NAME.to_string(), id)
    }

    fn route_of(&self, user: &str) -> Route {
        let Some(state) = self.state() else {
            return Route::Hold;
        };
        if !state.family_write_gate.is_member(Some(user)) {
            return Route::Hold;
        }
        let Some(member) = state.family_store.member(user) else {
            return Route::Hold;
        };
        let abilities = member.abilities();
        Route::Family {
            save_only: abilities.add_to_library == AddToLibrary::SaveOnly,
            clean_only: abilities.clean_only,
            weekly_limit: abilities.weekly_request_limit,
            used: state.family_request_service.quota_used(user),
        }
    }

    fn may_auto_get(&self, user: &str) -> Result<(), String> {
        let state = self.state().ok_or_else(|| STOPPING.to_string())?;
        match state.family_write_gate.decide(Some(user)) {
            WriteDecision::Refuse { message, .. } => Err(message),
            WriteDecision::Shared | WriteDecision::Member(_) | WriteDecision::Request { .. } => Ok(()),
        }
    }

    async fn ask_family(&self, user: &str, target: &str) -> Result<FamilyAnswer, String> {
        let state = self.state().ok_or_else(|| STOPPING.to_string())?;
        let member = state
            .family_store
            .member(user)
            .ok_or_else(|| crate::services::family::request_service::NO_REQUESTS_MESSAGE.to_string())?;
        state
            .family_request_service
            .create(
                user,
                target,
                member.abilities().request_quality,
                Some(RequestKind::Album),
            )
            .await
            .map(|request| family_answer(&request))
            .map_err(|refused| refused.message)
    }

    fn family_request(&self, id: &str) -> Option<FamilyAnswer> {
        let state = self.state()?;
        state
            .family_request_service
            .get(id)
            .map(|request| family_answer(&request))
    }

    fn cancel_family(&self, id: &str, user: &str) {
        if let Some(state) = self.state()
            && let Err(refused) = state.family_request_service.cancel(id, user)
        {
            warn!("Wanted could not withdraw a Family request: {}", refused.message);
        }
    }

    fn hold(&self, user: &str, provider: &str, external_id: &str) {
        if let Some(state) = self.state() {
            state
                .acquisition_tracker
                .begin_album(provider, external_id, Some(user));
            // Wanted already found the album missing for them: the chain fetches it rather than
            // holding the heart for their own sign-in.
            state.heart_acquisition_coordinator.queue_missing_album_for(
                provider,
                external_id,
                user,
                AcquisitionTarget::Shared,
            );
        }
    }

    fn leave(&self, user: &str, provider: &str, external_id: &str) {
        if let Some(state) = self.state() {
            state
                .heart_acquisition_coordinator
                .leave_album_holds(provider, external_id, user);
        }
    }

    fn album_running(&self, user: &str, provider: &str, external_id: &str) -> bool {
        let Some(state) = self.state() else {
            return false;
        };
        let tracker = &state.acquisition_tracker;
        if !tracker.claims_album(provider, external_id, user) {
            return false;
        }
        let tally = tracker.album_tally(provider, external_id);
        tally.running || (tally.listed == 0 && tracker.is_running(&key_of(provider, external_id)))
    }

    async fn album_here(
        &self,
        user: &str,
        rg_mbid: &str,
        artist: &str,
        title: &str,
        year: i32,
    ) -> HereAnswer {
        let Some(state) = self.state() else {
            return HereAnswer::Unknown;
        };
        if let Some(library) = state.own_library.live_store() {
            let Some(filter) = visible_libs(&state, user).await else {
                return HereAnswer::Unknown;
            };
            let (rg, artist, title) = (rg_mbid.to_string(), artist.to_string(), title.to_string());
            let found = library
                .read(move |conn| album_in_libraries(conn, &filter, &rg, &artist, &title, year))
                .await;
            return match found {
                Ok(true) => HereAnswer::Here,
                Ok(false) => HereAnswer::NotHere,
                Err(error) => {
                    warn!("Wanted could not look in the library: {error}");
                    HereAnswer::Unknown
                }
            };
        }
        if octo_mode(&state) {
            return HereAnswer::Unknown;
        }
        navidrome_album_here(&state, artist, title, year).await
    }

    async fn known_users(&self) -> Option<Vec<String>> {
        let state = self.state()?;
        if octo_mode(&state) {
            return match state.accounts.list_users().await {
                // An empty list means the accounts could not be read, never "nobody".
                Ok(users) if !users.is_empty() => Some(users.into_iter().map(|user| user.username).collect()),
                Ok(_) => None,
                Err(error) => {
                    warn!("Wanted could not read Octo's accounts: {error}");
                    None
                }
            };
        }
        match state.navidrome_admin.list_users().await {
            Ok(users) if !users.is_empty() => Some(users.iter().map(|u| u.user_name().to_string()).collect()),
            Ok(_) => None,
            Err(error) => {
                warn!("Wanted could not read Navidrome's users: {error}");
                None
            }
        }
    }

    fn hearts(&self, user: Option<&str>) -> Vec<HeartView> {
        let Some(state) = self.state() else {
            return Vec::new();
        };
        let rows = match user {
            Some(user) => state.acquisition_tracker.for_user(user),
            None => state.acquisition_tracker.all(),
        };
        rows.into_iter()
            .filter(|row| !matches!(row.state.wire_name(), "done" | "failed"))
            .map(|row| HeartView {
                state: row.state.wire_name().to_string(),
                key: row.key,
                title: row.title.unwrap_or_default(),
                artist: row.artist.unwrap_or_default(),
                album: row.album.unwrap_or_default(),
                progress: row.progress,
                users: row.requested_by,
            })
            .collect()
    }

    fn not_found_imports(&self, user: Option<&str>) -> Vec<ImportView> {
        let Some(state) = self.state() else {
            return Vec::new();
        };
        state
            .imports
            .not_found_all()
            .into_iter()
            .filter(|job| user.is_none_or(|u| job.owner.eq_ignore_ascii_case(u)))
            .map(|job| ImportView {
                key: job.key,
                owner: job.owner,
                title: job.title,
                artist: job.artist,
                album: job.album.unwrap_or_default(),
                why: job.detail.unwrap_or_default(),
                at_ms: job.updated_utc.timestamp_millis(),
            })
            .collect()
    }

    fn retry_imports(&self, user: &str, keys: &[String]) -> usize {
        let Some(state) = self.state() else {
            return 0;
        };
        let result = state.imports.retry(user, Some(keys));
        if result.ok {
            usize::try_from(result.count).unwrap_or(0)
        } else {
            0
        }
    }

    async fn reheart(&self, user: &str, failure: &Failure) -> Result<(), String> {
        let state = self.state().ok_or_else(|| STOPPING.to_string())?;
        let Some((provider, external_id)) = failure.key.split_once(':') else {
            return Err(GONE_WORDS.to_string());
        };
        let target = match state.family_write_gate.decide(Some(user)) {
            WriteDecision::Shared => AcquisitionTarget::Shared,
            WriteDecision::Member(owner) => AcquisitionTarget::Member(owner),
            WriteDecision::Request { .. } => {
                let member = state.family_store.member(user).ok_or_else(|| {
                    crate::services::family::request_service::NO_REQUESTS_MESSAGE.to_string()
                })?;
                return state
                    .family_request_service
                    .create(
                        user,
                        &song_target(provider, external_id),
                        member.abilities().request_quality,
                        Some(RequestKind::Song),
                    )
                    .await
                    .map(|_| ())
                    .map_err(|refused| refused.message);
            }
            WriteDecision::Refuse { message, .. } => return Err(message),
        };
        let given = |value: &str| (!value.trim().is_empty()).then(|| value.to_string());
        state.acquisition_tracker.begin(
            provider,
            external_id,
            None,
            Some(user),
            given(&failure.artist).as_deref(),
            given(&failure.title).as_deref(),
            given(&failure.album).as_deref(),
        );
        state
            .heart_acquisition_coordinator
            .queue_heart(provider, external_id, Some(user), target, None);
        Ok(())
    }
}

/// Connects Wanted to the running server. The test builder passes `with_worker: false` and wires
/// nothing, so its `Arc::get_mut` set-ups keep working; tests wire what they need.
pub fn wire(state: &AppState, with_worker: bool) {
    if !with_worker {
        return;
    }
    super::wanted_hearts::wire(state);
    let coordinator = Arc::clone(&state.heart_acquisition_coordinator);
    state
        .user_data
        .set_leave_holds(Arc::new(move |user: &str, held: &[(String, String)]| {
            for (provider, external_id) in held {
                coordinator.leave_album_holds(provider, external_id, user);
            }
        }));
    let wake = Arc::clone(&state.wanted_wake);
    state
        .acquisition_tracker
        .subscribe_ended(Arc::new(move |end: &AcquisitionEnd| wake.push_end(end_note(end))));
    let weak = Arc::downgrade(&state.inner);
    state.workers.register(WORKER_NAME, move |token| {
        let weak = weak.clone();
        async move {
            let Some(inner) = weak.upgrade() else {
                return Ok(());
            };
            let state = AppState { inner };
            let world = LiveWorld::for_worker(&state);
            let wake = Arc::clone(&state.wanted_wake);
            drop(state);
            ReleaseWorker::new(Wanted::new(world), wake).run(token).await
        }
    });
}
