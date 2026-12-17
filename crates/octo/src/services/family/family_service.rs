//! What the Family page and the apps ask of Octo Family, in one place: members' lifecycle
//! (add, adopt, edit, suspend, remove, invite, repair), devices (add, pair, sign out),
//! turning Family on, and the answers the page and the `octoFamily` calls share.
//!
//! Work that belongs to other parts of Octo is reached through small traits gathered in
//! [`FamilyHooks`]: the members' folders and files, requests, storage use, the personal library,
//! saved songs, family playlists, live streams and the explicit marks. [`FamilyHooks::standard`]
//! puts each over the service that does the work ([`super::hooks`]); the state installs them
//! once it is built, and tests replace any of them with [`FamilyService::wire`].

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::common::dotnet::eq_ignore_case;
use octo_core::family::abilities::{Abilities, Preset, Role};
use octo_core::family::abilities::{AddToLibrary, RequestQuality};
use octo_core::family::codes::{hidden_password, token};
use octo_core::family::device::{DEVICE_NAME_LIMIT, Device, NetworkPlace};
use octo_core::family::quality::DeviceQualityMode;
use octo_core::family::request::{FamilyRequest, RequestKind, RequestState};
use octo_core::i18n::words::{self, Words};
use octo_core::i18n::{Key, Lang};
use octo_core::json::datetime;
use octo_core::key;
use octo_core::notifications::{NotificationEvent, NotificationEventType};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use super::device_registry::NewDevice;
use super::family_store::{Member, SharedLibraries};
use super::navidrome_admin::{AdminError, NavidromeAdmin, NdLibrary, NdUser};
use super::passwords;
use super::request_service::FamilyEvent;
use crate::app::AppState;
use crate::services::admin::SignInThrottle;
use crate::services::you_tube::ShimBusy;

// ------------------------------------------------------------------------------------------
// Errors
// ------------------------------------------------------------------------------------------

/// Why a family action did not happen, with the words the person reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilyError {
    /// Something in the request is missing or wrong.
    Invalid(Words),
    /// Nothing by that name or id.
    NotFound(Words),
    /// Not allowed for this person.
    Refused(Words),
    /// Clashes with how things stand (a name taken, Navidrome cannot see a folder).
    Conflict(Words),
    /// A part of Octo or Navidrome that is needed is not there right now.
    Unavailable(Words),
    /// Too many wrong tries; wait this long.
    Throttled(Words, TimeDelta),
}

impl FamilyError {
    /// The sentence the person reads, rendered in their language by whoever answers.
    pub fn words(&self) -> &Words {
        match self {
            FamilyError::Invalid(words)
            | FamilyError::NotFound(words)
            | FamilyError::Refused(words)
            | FamilyError::Conflict(words)
            | FamilyError::Unavailable(words)
            | FamilyError::Throttled(words, _) => words,
        }
    }

    /// The sentence in `lang`.
    pub fn say(&self, lang: Lang) -> String {
        self.words().render(lang)
    }

    /// Something missing or wrong, said by `key`.
    pub fn invalid(key: Key) -> FamilyError {
        FamilyError::Invalid(Words::new(key))
    }

    /// Not allowed, said by `key`.
    pub fn refused(key: Key) -> FamilyError {
        FamilyError::Refused(Words::new(key))
    }

    /// Needed and not there right now, said by `key`.
    pub fn unavailable(key: Key) -> FamilyError {
        FamilyError::Unavailable(Words::new(key))
    }

    /// The Subsonic error code for this error: 10 missing or wrong, 50 not allowed, 70 not
    /// found, 0 for the rest.
    pub fn subsonic_code(&self) -> i32 {
        match self {
            FamilyError::Invalid(_) => 10,
            FamilyError::Refused(_) | FamilyError::Conflict(_) => 50,
            FamilyError::NotFound(_) => 70,
            FamilyError::Unavailable(_) | FamilyError::Throttled(..) => 0,
        }
    }
}

impl std::fmt::Display for FamilyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.say(Lang::En))
    }
}

impl From<AdminError> for FamilyError {
    fn from(e: AdminError) -> Self {
        match e {
            AdminError::NoIdentity => {
                FamilyError::Unavailable(Words::new(key!("family.navidrome.no_identity")))
            }
            AdminError::NoServer => FamilyError::Unavailable(Words::new(key!("family.navidrome.no_server"))),
            other => {
                warn!("FAMILY Navidrome refused an admin call: {other}");
                FamilyError::Unavailable(Words::new(key!("family.navidrome.could_not")))
            }
        }
    }
}

pub type FamilyResult<T> = Result<T, FamilyError>;

// ------------------------------------------------------------------------------------------
// Hooks: what other parts of Octo do for the family
// ------------------------------------------------------------------------------------------

/// Navidrome's accounts and libraries, as Octo's admin identity changes them.
#[async_trait]
pub trait MemberAccounts: Send + Sync {
    async fn users(&self) -> Result<Vec<NdUser>, AdminError>;
    /// Makes a user who is not an admin; answers their id.
    async fn create_user(&self, user_name: &str, name: &str, password: &str) -> Result<String, AdminError>;
    async fn delete_user(&self, id: &str) -> Result<(), AdminError>;
    async fn set_password(&self, id: &str, password: &str) -> Result<(), AdminError>;
    async fn libraries(&self) -> Result<Vec<NdLibrary>, AdminError>;
    /// Makes a library over a folder Navidrome can see; answers its id.
    async fn create_library(&self, name: &str, path: &str) -> Result<i64, AdminError>;
    async fn delete_library(&self, id: i64) -> Result<(), AdminError>;
    async fn set_user_libraries(&self, user_id: &str, library_ids: &[i64]) -> Result<(), AdminError>;
}

#[async_trait]
impl MemberAccounts for NavidromeAdmin {
    async fn users(&self) -> Result<Vec<NdUser>, AdminError> {
        self.list_users().await
    }

    async fn create_user(&self, user_name: &str, name: &str, password: &str) -> Result<String, AdminError> {
        NavidromeAdmin::create_user(self, user_name, name, password).await
    }

    async fn delete_user(&self, id: &str) -> Result<(), AdminError> {
        NavidromeAdmin::delete_user(self, id).await
    }

    async fn set_password(&self, id: &str, password: &str) -> Result<(), AdminError> {
        NavidromeAdmin::set_password(self, id, password).await
    }

    async fn libraries(&self) -> Result<Vec<NdLibrary>, AdminError> {
        self.list_libraries().await
    }

    async fn create_library(&self, name: &str, path: &str) -> Result<i64, AdminError> {
        NavidromeAdmin::create_library(self, name, path).await
    }

    async fn delete_library(&self, id: i64) -> Result<(), AdminError> {
        NavidromeAdmin::delete_library(self, id).await
    }

    async fn set_user_libraries(&self, user_id: &str, library_ids: &[i64]) -> Result<(), AdminError> {
        NavidromeAdmin::set_user_libraries(self, user_id, library_ids).await
    }
}

pub use super::pool::{FilesChoice, LinkMode};

/// Members' folders on disk.
#[async_trait]
pub trait PersonalFolders: Send + Sync {
    /// Makes the member's folder (readable by Navidrome at the same path) and answers its full
    /// path. Making one that is already there is fine.
    async fn create(&self, username: &str) -> Result<String, Words>;
    /// Removes a member's folder when it holds nothing (after an add that did not finish).
    async fn remove_if_empty(&self, username: &str);
    /// Makes a link in the members folder, reads through it and removes it.
    async fn probe_links(&self) -> LinkMode;
    /// Writes the pool's marker file (making the pool folder first), as Family is turned on,
    /// unless the pool's records name files none of which is there (its disk may not be
    /// mounted): then what the owner reads about it.
    async fn mark_pool(&self) -> Result<(), Words> {
        Ok(())
    }
    /// How members' libraries get files now, when it can change after the probe (Navidrome
    /// never showing a linked song switches to copies).
    fn mode(&self) -> Option<LinkMode> {
        None
    }
}

/// A removed member's files.
#[async_trait]
pub trait MemberFiles: Send + Sync {
    /// Deletes the member's links and handles the files only they had, by `choice`.
    async fn release(&self, username: &str, choice: FilesChoice) -> Result<(), FamilyError>;
}

/// What a member asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRequest {
    pub username: String,
    /// An outside song or album id, or a library song id for a better copy.
    pub target: String,
    pub quality: RequestQuality,
    /// None works it out from the id.
    pub kind: Option<RequestKind>,
}

/// Requests for a copy: making, canceling and deciding them, and asking again for an MP3 when a
/// FLAC could not be found. Listing reads the request store.
#[async_trait]
pub trait RequestService: Send + Sync {
    async fn create(&self, ask: NewRequest) -> Result<FamilyRequest, FamilyError>;
    /// The requester's own pending request, canceled.
    async fn cancel(&self, id: &str, by: &str) -> Result<FamilyRequest, FamilyError>;
    /// Approves or declines a request, with a note for the member.
    async fn decide(
        &self,
        id: &str,
        approve: bool,
        by: &str,
        note: &str,
    ) -> Result<FamilyRequest, FamilyError>;
    /// The requester's own failed FLAC request, asked for again as an MP3.
    async fn retry_as_mp3(&self, id: &str, by: &str) -> Result<FamilyRequest, FamilyError>;
}

/// How much a member's own library holds.
pub trait StorageUsage: Send + Sync {
    fn used_bytes(&self, username: &str) -> u64;
}

/// One song in a member's own library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MySong {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub size: u64,
    /// When it was added, if known.
    pub added: Option<String>,
}

/// A page of a member's own library.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MyLibraryPage {
    pub songs: Vec<MySong>,
    pub total: usize,
}

/// A member's own library: what is in it, and taking a song out.
#[async_trait]
pub trait RemoveFromMyLibrary: Send + Sync {
    fn list(&self, username: &str, offset: usize, size: usize) -> MyLibraryPage;
    /// Takes one of the member's own songs out of their library. Refused for shared songs.
    async fn remove(&self, username: &str, song_id: &str) -> Result<(), FamilyError>;
}

/// What a member saved: outside songs and albums.
#[async_trait]
pub trait SavedItems: Send + Sync {
    /// `{songs: [...], albums: [...]}`.
    fn list(&self, username: &str) -> Value;
    /// Forgets one saved song or album. Answers whether it was saved.
    async fn remove(&self, username: &str, id: &str) -> bool;
}

/// One family playlist as the page lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FamilyPlaylistSummary {
    pub id: String,
    pub name: String,
    pub song_count: usize,
    pub approve_additions: bool,
    pub created_by: String,
    pub created: String,
}

/// Playlists every member can add to. Each change is checked for the person making it.
#[async_trait]
pub trait FamilyPlaylists: Send + Sync {
    /// The playlists `viewer` sees, each with the count of songs they are shown.
    fn list(&self, viewer: &str) -> Vec<FamilyPlaylistSummary>;
    fn get(&self, id: &str, viewer: &str) -> Option<FamilyPlaylistSummary>;
    async fn create(
        &self,
        name: &str,
        by: &str,
        approve_additions: bool,
    ) -> Result<FamilyPlaylistSummary, FamilyError>;
    async fn update(
        &self,
        id: &str,
        by: &str,
        name: Option<&str>,
        approve_additions: Option<bool>,
    ) -> Result<FamilyPlaylistSummary, FamilyError>;
    async fn delete(&self, id: &str, by: &str) -> Result<(), FamilyError>;
}

/// What a device is playing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Playing {
    pub song_id: String,
    pub title: String,
    pub artist: String,
}

/// One live stream on the load panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadStream {
    pub username: String,
    pub device: String,
    pub song_title: String,
    pub kbps: u32,
    pub place: NetworkPlace,
}

/// The outside-song helper's slots, from its health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ShimLoad {
    /// Outside songs streaming now.
    pub active: u32,
    /// How many yt-dlp lookups may run at once.
    pub limit: u32,
    /// yt-dlp lookups running now.
    pub ytdlp_running: u32,
}

impl From<ShimBusy> for ShimLoad {
    fn from(busy: ShimBusy) -> Self {
        ShimLoad {
            active: busy.active_streams,
            limit: busy.ytdlp_limit,
            ytdlp_running: busy.ytdlp_running,
        }
    }
}

/// Downloads waiting, per member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueLoad {
    pub username: String,
    pub waiting: u32,
}

/// The load panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LoadReport {
    pub streams: Vec<LoadStream>,
    /// None when the helper did not answer.
    pub shim: Option<ShimLoad>,
    pub queue: Vec<QueueLoad>,
    pub upload_kbps: u32,
}

/// What is playing right now.
pub trait LiveStreams: Send + Sync {
    fn playing(&self, device_id: &str) -> Option<Playing>;
    /// Whether anything of this member's is playing.
    fn user_playing(&self, username: &str) -> bool;
    /// How many streams are live.
    fn count(&self) -> usize;
    fn load(&self) -> LoadReport;
}

/// Shared songs that carry no explicit mark, which kid profiles cannot judge.
#[async_trait]
pub trait UnratedCount: Send + Sync {
    /// How many shared songs have no explicit mark; None while it is not known.
    fn unrated(&self) -> Option<u64>;
    /// Starts marking them; answers what happens next, in plain words.
    async fn mark_now(&self, by: &str) -> Result<Words, FamilyError>;
}

/// Every hook, as installed.
#[derive(Clone)]
pub struct FamilyHooks {
    pub accounts: Arc<dyn MemberAccounts>,
    pub folders: Arc<dyn PersonalFolders>,
    pub files: Arc<dyn MemberFiles>,
    pub requests: Arc<dyn RequestService>,
    pub storage: Arc<dyn StorageUsage>,
    pub my_library: Arc<dyn RemoveFromMyLibrary>,
    pub saved: Arc<dyn SavedItems>,
    pub playlists: Arc<dyn FamilyPlaylists>,
    pub streams: Arc<dyn LiveStreams>,
    pub unrated: Arc<dyn UnratedCount>,
}

impl FamilyHooks {
    /// The hooks Octo runs with: each over the service on `state` that does the work.
    pub fn standard(state: &AppState) -> Self {
        use super::hooks::{
            IndexUnrated, LiveRequests, PersonalSongs, PersonalStorage, PoolFiles, PoolFolders,
            RulePlaylists, TrackerStreams,
        };
        let octo_accounts = Arc::new(
            super::octo_accounts::OctoMemberAccounts::new(
                state.accounts.clone(),
                state.own_library.clone(),
                state.music_folder.clone(),
                octo_core::common::Clock::system(),
            )
            .with_user_data(state.user_data.clone()),
        );
        let mode_accounts: Arc<dyn MemberAccounts> = Arc::new(super::octo_accounts::ModeMemberAccounts::new(
            state.settings.clone(),
            state.navidrome_admin.clone(),
            octo_accounts,
        ));
        FamilyHooks {
            accounts: mode_accounts,
            folders: Arc::new(PoolFolders {
                personal: state.personal_library.clone(),
            }),
            files: Arc::new(PoolFiles {
                pool: state.family_pool_service.clone(),
            }),
            requests: Arc::new(LiveRequests {
                service: state.family_request_service.clone(),
            }),
            storage: Arc::new(PersonalStorage {
                personal: state.personal_library.clone(),
            }),
            my_library: Arc::new(PersonalSongs {
                personal: state.personal_library.clone(),
            }),
            saved: Arc::new(StoreSaved {
                saved: state.family_saved.clone(),
            }),
            playlists: Arc::new(RulePlaylists {
                store: state.family_playlists.clone(),
                family: state.family_store.clone(),
            }),
            streams: Arc::new(TrackerStreams {
                tracker: state.family_audio.tracker().clone(),
                index: state.library_index.clone(),
                registry: state.external_id_registry.clone(),
                acquisitions: state.acquisition_tracker.clone(),
            }),
            unrated: Arc::new(IndexUnrated {
                index: state.library_index.clone(),
                scope: state.library_scope.clone(),
                backfill: state.explicit_backfill.clone(),
            }),
        }
    }
}

/// Saved songs and albums, from `family-saved.json`.
pub struct StoreSaved {
    saved: Arc<super::SavedStore>,
}

#[async_trait]
impl SavedItems for StoreSaved {
    fn list(&self, username: &str) -> Value {
        let songs: Vec<Value> = self
            .saved
            .list(username)
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "artist": s.artist,
                    "album": s.album,
                    "coverArt": s.cover_art,
                    "duration": s.duration,
                    "explicit": s.explicit == 1,
                    "saved": datetime::format_utc(&s.saved),
                })
            })
            .collect();
        let albums: Vec<Value> = self
            .saved
            .albums(username)
            .iter()
            .map(|a| {
                json!({
                    "id": a.id,
                    "name": a.name,
                    "artist": a.artist,
                    "coverArt": a.cover_art,
                    "songCount": a.song_count,
                    "year": a.year,
                    "saved": datetime::format_utc(&a.saved),
                })
            })
            .collect();
        json!({ "songs": songs, "albums": albums })
    }

    async fn remove(&self, username: &str, id: &str) -> bool {
        self.saved.remove(username, id)
    }
}

// ------------------------------------------------------------------------------------------
// Throttles
// ------------------------------------------------------------------------------------------

// ------------------------------------------------------------------------------------------
// The service
// ------------------------------------------------------------------------------------------

/// Who is acting: the person signed in, as the family sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub user: String,
    pub role: Role,
}

impl Actor {
    pub fn is_owner(&self) -> bool {
        self.role == Role::Owner
    }
}

/// A new member as the manager describes them.
#[derive(Debug, Clone, Default)]
pub struct AddMember {
    pub username: String,
    pub display_name: String,
    pub preset: Option<Preset>,
    pub shared_libraries: Option<SharedLibraries>,
    /// Bring an existing Navidrome account into the family (its old sign-ins stop).
    pub adopt: bool,
    /// Whether they may listen away from home; `Some(false)` turns the preset's `away` off.
    pub away: Option<bool>,
}

/// Changes to a member.
#[derive(Debug, Clone, Default)]
pub struct EditMember {
    pub display_name: Option<String>,
    pub preset: Option<Preset>,
    pub edits: Option<Map<String, Value>>,
    pub shared_libraries: Option<SharedLibraries>,
    pub suspended: Option<bool>,
}

/// Turning Family on or off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnableReport {
    pub enabled: bool,
    pub members_path: String,
    pub links: LinkMode,
    pub message: String,
    /// Where members' music lives.
    pub members_place: super::members_place::MembersPlace,
    /// Navidrome's `Scanner.IgnoreDotFolders`: `true`, `false` or `"unknown"`.
    pub navidrome_skips_dot_folders: Value,
}

/// The refusal when `family.key` is missing.
fn key_missing() -> FamilyError {
    FamilyError::Unavailable(Words::new(key!("family.members.key_missing")).arg("file", "family.key"))
}

/// A wait in whole minutes, rounded up, at least 1: the count a "try again in" sentence agrees
/// with ([`SignInThrottle::minutes`] in numbers).
pub fn wait_minutes(wait: TimeDelta) -> u64 {
    let seconds = wait.num_milliseconds().max(0) as f64 / 1000.0;
    ((seconds / 60.0).ceil() as u64).max(1)
}

/// A device nobody can see.
fn no_such_device() -> FamilyError {
    FamilyError::NotFound(Words::new(key!("family.devices.no_such")))
}

/// A member nobody by `name` matches.
fn not_in_family(name: &str) -> FamilyError {
    FamilyError::NotFound(Words::new(key!("family.members.not_in_family")).arg("name", name))
}

/// The words when Navidrome cannot see a member's folder.
pub fn cannot_see_members_folder(members_path: &str) -> Words {
    Words::new(key!("family.members.navidrome_cannot_see")).arg("path", members_path)
}

/// The words for copy mode, named for the storage that holds the members folder, in `lang`.
pub fn copy_mode_message(members_path: &str, lang: Lang) -> String {
    super::members_place::link_hint(members_path).message(lang)
}

/// The service behind the Family page and the `octoFamily` calls.
pub struct FamilyService {
    hooks: RwLock<Option<FamilyHooks>>,
    /// Wrong sign-ins on the Family page, per address.
    pub sign_in_throttle: SignInThrottle,
    /// Wrong invite links, per address.
    pub join_throttle: SignInThrottle,
    /// Signing in on another device with a QR code: the short-lived hand-over records.
    pub handover: super::handover::Handover,
    /// What the last link probe found.
    links: RwLock<Option<LinkMode>>,
    /// The library ids each member was last given, so a change is sent only once.
    applied_libraries: Mutex<HashMap<String, Vec<i64>>>,
    /// This running Octo's id, which `/family/hello` answers so a reachability check can tell
    /// this server from another.
    instance: String,
    /// The last public address a trusted reverse proxy named, offered to the owner.
    seen_public: RwLock<Option<String>>,
    /// The last home address a request came in on.
    seen_home: RwLock<Option<String>>,
    /// Dashboard-to-Family-page sign-in handoffs: token hash to (user, expiry).
    handoffs: Mutex<HashMap<String, (String, DateTime<Utc>)>>,
    removals: Mutex<HashMap<String, RemovalState>>,
    removal_wait: RwLock<std::time::Duration>,
}

/// How long a dashboard-to-Family-page handoff token works.
pub const HANDOFF_TTL: TimeDelta = TimeDelta::seconds(60);

/// How long a removal or a leave is waited for before the answer says it goes on.
pub const REMOVAL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn removal_stopped() -> FamilyError {
    FamilyError::Unavailable(Words::new(key!("family.removal.stopped")))
}

/// Where a removal or a leave stands when its answer is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    /// It finished.
    Done,
    /// It goes on in the background; the members list says `removing` until it ends.
    Working,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemovalState {
    Running,
    Stopped(Words),
}

enum Departure {
    RemovedBy(String),
    Left,
}

/// What a handoff token is kept as.
fn handoff_hash(token: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(token.as_bytes()))
}

impl Default for FamilyService {
    fn default() -> Self {
        Self::new(Clock::system())
    }
}

/// Usernames a member can have: 2 to 32 of `a-z`, `0-9`, `.`, `_` and `-`, starting with a
/// letter or a digit. The name is a member's own folder under the members folder, so it must be
/// one plain folder name: never `.` or `..`, and never a hidden name like the pool's `.pool`.
pub fn valid_username(name: &str) -> bool {
    (2..=32).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

/// A device name as given, without surrounding spaces, cut to [`DEVICE_NAME_LIMIT`] characters.
pub fn clean_device_name(name: &str) -> String {
    name.trim().chars().take(DEVICE_NAME_LIMIT).collect()
}

/// Edit keys as `family.json` keeps them: the ability's name starting with a capital.
fn stored_edit_key(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// Whether a library sits in the members folder.
fn under_members(path: &str, members_path: &str) -> bool {
    let path = path.trim_end_matches('/');
    let root = members_path.trim_end_matches('/');
    path == root || path.starts_with(&format!("{root}/"))
}

impl FamilyService {
    pub fn new(clock: Clock) -> Self {
        FamilyService {
            hooks: RwLock::new(None),
            sign_in_throttle: SignInThrottle::new().with_clock(clock.clone()),
            join_throttle: SignInThrottle::new().with_clock(clock.clone()),
            handover: super::handover::Handover::new(clock),
            links: RwLock::new(None),
            applied_libraries: Mutex::new(HashMap::new()),
            instance: hex::encode(rand::random::<[u8; 12]>()),
            seen_public: RwLock::new(None),
            seen_home: RwLock::new(None),
            handoffs: Mutex::new(HashMap::new()),
            removals: Mutex::new(HashMap::new()),
            removal_wait: RwLock::new(REMOVAL_WAIT),
        }
    }

    /// How long removals and leaves are waited for before answering that they go on (tests).
    #[cfg(test)]
    pub(crate) fn set_removal_wait(&self, wait: std::time::Duration) {
        *self.removal_wait.write() = wait;
    }

    /// An account was deleted outside the family: the words a removal of that name stopped with
    /// go with it, so nobody given that name later is shown them. A removal still running keeps
    /// its place.
    pub fn forget_stopped_removal(&self, username: &str) {
        let key = username.to_lowercase();
        let mut removals = self.removals.lock();
        if matches!(removals.get(&key), Some(RemovalState::Stopped(_))) {
            removals.remove(&key);
        }
    }

    /// Records that the last removal of `username` stopped with `words` (tests).
    #[cfg(test)]
    pub(crate) fn set_removal_stopped(&self, username: &str, words: Words) {
        self.removals
            .lock()
            .insert(username.to_lowercase(), RemovalState::Stopped(words));
    }

    /// The words the last removal of `username` stopped with, in English, while they are kept
    /// (tests).
    #[cfg(test)]
    pub(crate) fn removal_problem(&self, username: &str) -> Option<String> {
        match self.removals.lock().get(&username.to_lowercase()) {
            Some(RemovalState::Stopped(words)) => Some(words.render(Lang::En)),
            _ => None,
        }
    }

    /// This running Octo's id.
    pub fn instance(&self) -> &str {
        &self.instance
    }

    /// Keeps where a request came in: its own origin when that is a home address, and the
    /// public origin a trusted proxy named (from [`super::public_address::forwarded_origin`]).
    pub fn note_origin(&self, origin: &str, forwarded: Option<String>) {
        let origin = origin.trim_end_matches('/');
        if super::public_address::is_home_only(origin) && self.seen_home.read().as_deref() != Some(origin) {
            *self.seen_home.write() = Some(origin.to_string());
        }
        if let Some(public) = forwarded
            && self.seen_public.read().as_deref() != Some(public.as_str())
        {
            *self.seen_public.write() = Some(public);
        }
    }

    /// The public address a trusted proxy last named, to offer the owner.
    pub fn suggested_public_url(&self) -> Option<String> {
        self.seen_public.read().clone()
    }

    /// The home address requests last came in on.
    pub fn home_seen(&self) -> Option<String> {
        self.seen_home.read().clone()
    }

    /// A single-use token that signs `user` in on the Family page for `ttl`. Only its hash is
    /// kept, and it is never logged.
    pub fn mint_handoff(&self, user: &str, ttl: TimeDelta) -> String {
        let token = token();
        let now = Utc::now();
        let mut handoffs = self.handoffs.lock();
        handoffs.retain(|_, (_, expires)| *expires > now);
        handoffs.insert(handoff_hash(&token), (user.to_string(), now + ttl));
        token
    }

    /// The user a handoff token signs in, once, while it works.
    pub fn take_handoff(&self, token: &str) -> Option<String> {
        let (user, expires) = self.handoffs.lock().remove(&handoff_hash(token.trim()))?;
        (expires > Utc::now()).then_some(user)
    }

    /// The hooks in use: the ones installed, or the standard ones for `state`.
    pub fn hooks(&self, state: &AppState) -> FamilyHooks {
        if let Some(hooks) = self.hooks.read().as_ref() {
            return hooks.clone();
        }
        let mut slot = self.hooks.write();
        slot.get_or_insert_with(|| FamilyHooks::standard(state)).clone()
    }

    /// Installs hooks: `change` gets the hooks in use and replaces the ones it owns.
    pub fn wire(&self, state: &AppState, change: impl FnOnce(&mut FamilyHooks)) {
        let mut hooks = self.hooks(state);
        change(&mut hooks);
        *self.hooks.write() = Some(hooks);
    }

    /// How members' libraries get files, once a link probe has run: what the probe found, or
    /// copies when Navidrome has since shown it cannot follow links.
    pub fn links(&self, state: &AppState) -> Option<LinkMode> {
        let probed = (*self.links.read())?;
        Some(self.hooks(state).folders.mode().unwrap_or(probed))
    }

    /// The link mode with what the Family page and the dashboard say about it, in `lang`:
    /// `{links, message, fix}`, or None before the first probe.
    pub fn link_status(&self, state: &AppState, lang: Lang) -> Option<super::LinkStatus> {
        let mut status = super::LinkStatus::of(self.links(state)?);
        if status.message.is_some() {
            let hint = super::members_place::link_hint(&super::members_place::members_path(state));
            status.message = Some(hint.message(lang));
            status.fix = Some(hint.fix.render(lang));
        }
        Some(status)
    }

    /// Probes the members folder for links and keeps the answer.
    pub async fn probe_links(&self, state: &AppState) -> LinkMode {
        let mode = self.hooks(state).folders.probe_links().await;
        *self.links.write() = Some(mode);
        mode
    }

    /// The address members' apps and links use: `Server:PublicUrl` (normalized as the
    /// dashboard shows it), else `origin`.
    pub fn public_base(state: &AppState, origin: &str) -> String {
        super::public_address::public_url(state).unwrap_or_else(|| origin.trim_end_matches('/').to_string())
    }

    // --- who is who ----------------------------------------------------------------------

    /// The role of a username: a member's preset, the owner, or an account outside the family.
    pub fn role_of(state: &AppState, user: &str) -> Role {
        match state.family_store.member(user) {
            Some(member) => member.preset.into(),
            None if state.family_store.is_owner(user) => Role::Owner,
            None => Role::Unmanaged,
        }
    }

    /// The abilities that apply to a username: a member's, or the owner's for anyone else.
    pub fn abilities_of(state: &AppState, user: &str) -> Abilities {
        state
            .family_store
            .member(user)
            .map(|m| m.abilities())
            .unwrap_or_else(|| Abilities::preset(Preset::Owner))
    }

    /// Whether `actor` may manage the family.
    pub fn may_manage(state: &AppState, actor: &Actor) -> bool {
        actor.is_owner()
            || state
                .family_store
                .member(&actor.user)
                .is_some_and(|m| !m.suspended && m.abilities().manage_family)
    }

    /// Whether `actor` may approve requests.
    pub fn may_approve(state: &AppState, actor: &Actor) -> bool {
        actor.is_owner()
            || state
                .family_store
                .member(&actor.user)
                .is_some_and(|m| !m.suspended && m.abilities().approve_requests)
    }

    // --- answers ---------------------------------------------------------------------------

    /// The `family.me` object for a username.
    pub fn me_json(
        &self,
        state: &AppState,
        user: &str,
        device_id: Option<&str>,
        place: NetworkPlace,
    ) -> Value {
        let hooks = self.hooks(state);
        let member = state.family_store.member(user);
        let role = Self::role_of(state, user);
        let abilities = Self::abilities_of(state, user);
        let preference = state.family_store.preference(user);
        let now = Utc::now();
        // The apps draw their library meter from the storage limit, which does not apply while
        // the member's music goes to the shared library: they read no limit then.
        let mut shown = json!(abilities);
        if abilities.storage_limit_bytes().is_none() {
            shown["storageLimitGb"] = json!(0);
        }
        let outside_music = state.settings.current().subsonic.outside_music;
        if !outside_music.saves_outside() {
            shown["addToLibrary"] = json!(AddToLibrary::SaveOnly);
        }
        let may_leave = member
            .as_ref()
            .is_some_and(|m| !m.suspended && m.preset != Preset::Owner && !m.abilities().clean_only);
        let owner = state.family_store.owner();
        let mut me = json!({
            "username": member.as_ref().map_or(user.to_string(), |m| m.username.clone()),
            "displayName": member.as_ref().map_or(user.to_string(), |m| m.shown_name().to_string()),
            "role": role,
            "managed": member.is_some(),
            "abilities": shown,
            "requestsThisWeek": state.family_requests.quota_used(user, now),
            "storageUsedBytes": if member.is_some() { hooks.storage.used_bytes(user) } else { 0 },
            "place": place,
            "deviceId": if member.is_some() { device_id } else { None },
            "quality": quality_json(&preference, &abilities),
            "outsideMusic": outside_music,
            "mayLeave": may_leave,
            "listsImported": state.imports.list_count(user),
            "songsWaiting": state.imports.songs_waiting(user),
        });
        if !owner.is_empty() {
            me["ownerName"] = json!(owner);
        }
        me
    }

    /// The `family.manager` object, its words in `lang`, or None when `user` does not manage the
    /// family.
    pub fn manager_json(&self, state: &AppState, actor: &Actor, lang: Lang) -> Option<Value> {
        if !Self::may_manage(state, actor) {
            return None;
        }
        let hooks = self.hooks(state);
        let pending = state.family_requests.pending();
        let members: Vec<Value> = state
            .family_store
            .members()
            .iter()
            .map(|m| self.member_summary(state, &hooks, m, &pending, lang))
            .collect();
        Some(json!({
            "members": members,
            "pendingRequests": pending.len(),
            "liveStreams": hooks.streams.count(),
        }))
    }

    fn member_summary(
        &self,
        state: &AppState,
        hooks: &FamilyHooks,
        m: &Member,
        pending: &[FamilyRequest],
        lang: Lang,
    ) -> Value {
        let abilities = m.abilities();
        let removal = self.removals.lock().get(&m.username.to_lowercase()).cloned();
        let mut summary = json!({
            "username": m.username,
            "displayName": m.shown_name(),
            "role": Role::from(m.preset),
            "suspended": m.suspended,
            "devices": state.family_store.devices_of(&m.username).len(),
            "playingNow": hooks.streams.user_playing(&m.username),
            "pendingRequests": pending.iter().filter(|r| eq_ignore_case(&r.username, &m.username)).count(),
            "storageUsedBytes": hooks.storage.used_bytes(&m.username),
            // 0, no limit, while their music goes to the shared library.
            "storageLimitGb": abilities.storage_limit_bytes().map_or(0, |_| abilities.storage_limit_gb),
            "musicGoesTo": abilities.music_goes_to,
            "removing": removal == Some(RemovalState::Running),
        });
        if let Some(RemovalState::Stopped(words)) = removal {
            summary["removeProblem"] = json!(words.render(lang));
        }
        summary
    }

    /// A member as the manager's list shows them, its words in `lang`: the summary plus
    /// abilities, edits and shared libraries.
    pub fn member_full_json(&self, state: &AppState, m: &Member, lang: Lang) -> Value {
        let hooks = self.hooks(state);
        let pending = state.family_requests.pending();
        let mut value = self.member_summary(state, &hooks, m, &pending, lang);
        if let Value::Object(map) = &mut value {
            map.insert("preset".into(), json!(m.preset));
            map.insert("abilities".into(), json!(m.abilities()));
            map.insert("edits".into(), Value::Object(api_edits(&m.edits)));
            map.insert(
                "sharedLibraries".into(),
                match &m.shared_libraries {
                    SharedLibraries::All => json!("All"),
                    SharedLibraries::Ids(ids) => json!(ids),
                },
            );
            map.insert("personalLibraryId".into(), json!(m.personal_library_id));
            map.insert("joined".into(), json!(m.signed_up()));
            // Signed up before one login: no password kept the sealed way until a reset.
            map.insert("needsPassword".into(), json!(m.signed_up() && !m.has_password()));
            map.insert("created".into(), json!(datetime::format_utc(&m.created)));
        }
        value
    }

    /// A device as the API shows it.
    pub fn device_json(&self, state: &AppState, device: &Device, current: Option<&str>) -> Value {
        let hooks = self.hooks(state);
        json!({
            "id": device.id,
            "username": device.username,
            "name": device.name,
            "app": device.app,
            "firstSeen": datetime::format_utc(&device.created),
            "lastSeen": device.last_seen.as_ref().map(datetime::format_utc),
            "place": device.place,
            "playing": hooks.streams.playing(&device.id),
            "current": current.is_some_and(|id| id == device.id),
            "quality": device.quality,
        })
    }

    /// The devices of `user`: a member's signed-in devices, or the devices seen for anyone else.
    pub fn devices_of(state: &AppState, user: &str) -> Vec<Device> {
        if state.family_store.member(user).is_some() {
            state.family_store.devices_of(user)
        } else {
            state
                .family_store
                .detected()
                .into_iter()
                .filter(|d| eq_ignore_case(&d.username, user))
                .collect()
        }
    }

    /// Every device: members' and the ones seen for everyone else.
    pub fn all_devices(state: &AppState) -> Vec<Device> {
        let mut devices = state.family_store.devices();
        devices.extend(state.family_store.detected());
        devices
    }

    /// A request as the API shows it.
    pub fn request_json(state: &AppState, request: &FamilyRequest, lang: Lang) -> Value {
        let display = state
            .family_store
            .member(&request.username)
            .map(|m| m.shown_name().to_string())
            .unwrap_or_else(|| request.username.clone());
        request.api_json(&display, lang)
    }

    /// Requests, newest first: `user`'s own, or everyone's when `user` is None; optionally
    /// only those in `state_filter`.
    pub fn requests(
        state: &AppState,
        user: Option<&str>,
        state_filter: Option<RequestState>,
    ) -> Vec<FamilyRequest> {
        let mut list = match user {
            Some(user) => state.family_requests.for_user(user),
            None => state.family_requests.all(),
        };
        if let Some(wanted) = state_filter {
            list.retain(|r| r.state == wanted);
        }
        list.sort_by_key(|a| std::cmp::Reverse(a.created));
        list
    }

    /// Navidrome's libraries for the page: `[{id, name, path, personal, owner}]`.
    pub async fn libraries_json(&self, state: &AppState) -> FamilyResult<Value> {
        let libraries = self.hooks(state).accounts.libraries().await?;
        let members = state.family_store.members();
        let members_path = super::members_place::members_path(state);
        Ok(Value::Array(
            libraries
                .iter()
                .map(|library| {
                    let owner = members
                        .iter()
                        .find(|m| m.personal_library_id == Some(library.id))
                        .map(|m| m.username.clone());
                    json!({
                        "id": library.id,
                        "name": library.name,
                        "path": library.path,
                        "personal": owner.is_some() || under_members(&library.path, &members_path),
                        "owner": owner,
                        "adminsOnly": library.admins_only,
                    })
                })
                .collect(),
        ))
    }

    // --- members ---------------------------------------------------------------------------

    /// The shared (non-personal) libraries out of `libraries`.
    fn shared_of(state: &AppState, libraries: &[NdLibrary]) -> Vec<NdLibrary> {
        let personal: Vec<i64> = state
            .family_store
            .members()
            .iter()
            .filter_map(|m| m.personal_library_id)
            .collect();
        let members_path = super::members_place::members_path(state);
        libraries
            .iter()
            .filter(|l| !personal.contains(&l.id) && !under_members(&l.path, &members_path))
            .cloned()
            .collect()
    }

    /// The libraries a member sees: their shared choice plus their own.
    fn member_library_ids(shared: &[NdLibrary], member: &Member) -> Vec<i64> {
        let mut ids = member.shared_libraries.resolve(shared);
        if let Some(own) = member.personal_library_id
            && !ids.contains(&own)
        {
            ids.push(own);
        }
        ids
    }

    fn check_preset_change(actor: &Actor, preset: Preset) -> FamilyResult<()> {
        match preset {
            Preset::Owner => Err(FamilyError::invalid(key!("family.members.not_an_owner"))),
            Preset::CoAdmin if !actor.is_owner() => {
                Err(FamilyError::refused(key!("family.members.co_admin_owner_only")))
            }
            _ => Ok(()),
        }
    }

    /// The accounts the music server has that could join the family as they are, with the likes,
    /// ratings and playlists already on them: their usernames and names.
    pub async fn accounts_to_bring_in(&self, state: &AppState) -> FamilyResult<Vec<(String, String)>> {
        let users = self.hooks(state).accounts.users().await?;
        let mut accounts: Vec<(String, String)> = users
            .iter()
            .filter(|user| !user.is_admin())
            .map(|user| {
                (
                    user.user_name().trim().to_lowercase(),
                    user.name().trim().to_string(),
                )
            })
            .filter(|(username, _)| {
                valid_username(username)
                    && state.family_store.member(username).is_none()
                    && !state.family_store.is_owner(username)
            })
            .collect();
        accounts.sort();
        Ok(accounts)
    }

    /// Adds a member: their Navidrome account with a hidden password, their folder and their
    /// own library, and the libraries they see. Answers the member and their invite link.
    pub async fn add_member(
        &self,
        state: &AppState,
        actor: &Actor,
        add: AddMember,
        base: &str,
    ) -> FamilyResult<(Member, String)> {
        let username = add.username.trim().to_lowercase();
        if !valid_username(&username) {
            return Err(FamilyError::invalid(key!("family.members.bad_username")));
        }
        let preset = add.preset.unwrap_or(Preset::Listener);
        Self::check_preset_change(actor, preset)?;
        if state.family_store.member(&username).is_some() {
            return Err(FamilyError::Conflict(
                Words::new(key!("family.members.already_in")).arg("name", username.as_str()),
            ));
        }
        if state.family_store.is_owner(&username) {
            return Err(FamilyError::Conflict(
                Words::new(key!("family.members.is_owner")).arg("name", username.as_str()),
            ));
        }
        if !state.family_vault.has_key() {
            return Err(FamilyError::Unavailable(
                Words::new(key!("family.members.no_key_secrets")).arg("file", "family.key"),
            ));
        }
        let hooks = self.hooks(state);
        let users = hooks.accounts.users().await?;
        let existing = users.iter().find(|u| eq_ignore_case(u.user_name(), &username));
        if let Some(user) = existing {
            if user.is_admin() {
                return Err(FamilyError::Conflict(
                    Words::new(key!("family.members.is_admin")).arg("name", username.as_str()),
                ));
            }
            if !add.adopt {
                return Err(FamilyError::Conflict(
                    Words::new(key!("family.members.has_account")).arg("name", username.as_str()),
                ));
            }
        }
        let display_name = match add.display_name.trim() {
            "" => existing
                .map(|u| u.name().to_string())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| username.clone()),
            name => name.to_string(),
        };
        let hidden = hidden_password();
        let sealed = state.family_vault.seal(&hidden).ok_or_else(key_missing)?;

        // The account.
        let (user_id, created_user) = match existing {
            Some(user) => {
                hooks.accounts.set_password(user.id(), &hidden).await?;
                (user.id().to_string(), false)
            }
            None => (
                hooks
                    .accounts
                    .create_user(&username, &display_name, &hidden)
                    .await?,
                true,
            ),
        };
        let undo_user = |accounts: Arc<dyn MemberAccounts>, id: String| async move {
            if created_user && let Err(e) = accounts.delete_user(&id).await {
                warn!("FAMILY the half-made Navidrome user {id} could not be removed: {e}");
            }
        };

        // The folder and the library.
        let folder = match hooks.folders.create(&username).await {
            Ok(folder) => folder,
            Err(e) => {
                undo_user(hooks.accounts.clone(), user_id).await;
                return Err(FamilyError::Unavailable(e));
            }
        };
        let libraries = match hooks.accounts.libraries().await {
            Ok(libraries) => libraries,
            Err(e) => {
                undo_user(hooks.accounts.clone(), user_id).await;
                return Err(e.into());
            }
        };
        let members_path = super::members_place::members_path(state);
        let library_id = match libraries.iter().find(|l| l.path.trim_end_matches('/') == folder) {
            Some(library) => library.id,
            None => {
                let mut name = format!("{display_name}'s library");
                let mut n = 2;
                while libraries.iter().any(|l| eq_ignore_case(&l.name, &name)) {
                    name = format!("{display_name}'s library ({n})");
                    n += 1;
                }
                match hooks.accounts.create_library(&name, &folder).await {
                    Ok(id) => id,
                    Err(e) => {
                        undo_user(hooks.accounts.clone(), user_id).await;
                        hooks.folders.remove_if_empty(&username).await;
                        let words = e.body().unwrap_or("").to_ascii_lowercase();
                        return Err(match &e {
                            limit if crate::services::own_library::libraries::is_limit_refusal(limit) => {
                                FamilyError::Conflict(
                                    Words::new(key!("family.members.library_limit"))
                                        .arg("limit", crate::services::own_library::libraries::MAX_LIBRARIES)
                                        .arg("name", display_name.as_str()),
                                )
                            }
                            AdminError::Status { status, .. }
                                if (400..500).contains(status)
                                    && ["exist", "directory", "path", "not found", "no such"]
                                        .iter()
                                        .any(|w| words.contains(w)) =>
                            {
                                FamilyError::Conflict(cannot_see_members_folder(&members_path))
                            }
                            _ => e.into(),
                        });
                    }
                }
            }
        };

        let mut member = Member {
            username: existing.map_or(username.clone(), |u| u.user_name().to_string()),
            display_name,
            preset,
            edits: match add.away {
                Some(false) => Map::from_iter([(stored_edit_key("away"), Value::Bool(false))]),
                _ => Map::new(),
            },
            navidrome_user_id: user_id.clone(),
            navidrome_password: sealed,
            personal_library_id: Some(library_id),
            shared_libraries: add.shared_libraries.unwrap_or_default(),
            account_password: String::new(),
            created: Utc::now(),
            suspended: false,
            ntfy_topic: String::new(),
        };
        let shared = Self::shared_of(state, &libraries)
            .into_iter()
            .filter(|library| library.id != library_id)
            .collect::<Vec<_>>();
        let ids = Self::member_library_ids(&shared, &member);
        if let Err(e) = hooks.accounts.set_user_libraries(&user_id, &ids).await {
            let _ = hooks.accounts.delete_library(library_id).await;
            undo_user(hooks.accounts.clone(), user_id).await;
            hooks.folders.remove_if_empty(&username).await;
            return Err(e.into());
        }
        self.applied_libraries
            .lock()
            .insert(member.username.to_lowercase(), ids);
        if existing.is_some() {
            // The account's old sign-ins on the Family page stop too.
            state.browse_sessions.revoke_user(&member.username);
            state.connect.revoke_user(&member.username);
        }
        member.username = member.username.trim().to_string();
        state.family_store.upsert_member(member.clone());
        let link = self.invite(state, &member.username, base)?;
        info!(
            "FAMILY member {} {} ({:?}) by {}",
            if existing.is_some() { "adopted" } else { "added" },
            member.username,
            member.preset,
            actor.user
        );
        Ok((member, link))
    }

    /// Changes a member.
    pub async fn edit_member(
        &self,
        state: &AppState,
        actor: &Actor,
        name: &str,
        edit: EditMember,
    ) -> FamilyResult<Member> {
        let mut member = state
            .family_store
            .member(name)
            .ok_or_else(|| not_in_family(name))?;
        if member.preset == Preset::CoAdmin && !actor.is_owner() {
            return Err(FamilyError::refused(key!("family.members.co_admin_edit")));
        }
        if eq_ignore_case(&member.username, &actor.user)
            && (edit.preset.is_some() || edit.edits.is_some() || edit.suspended == Some(true))
        {
            return Err(FamilyError::refused(key!("family.members.own_abilities")));
        }
        if let Some(display) = edit.display_name.as_deref().map(str::trim) {
            if display.is_empty() {
                return Err(FamilyError::invalid(key!("family.members.empty_name")));
            }
            member.display_name = display.chars().take(64).collect();
        }
        if let Some(preset) = edit.preset {
            Self::check_preset_change(actor, preset)?;
            member.preset = preset;
        }
        if let Some(edits) = edit.edits {
            let base = Abilities::preset(member.preset);
            let (applied, warnings) = base.clone().with_edits(&edits);
            if !warnings.is_empty() {
                return Err(FamilyError::Invalid(
                    Words::new(key!("family.members.edits_invalid")).arg("details", warnings.join("; ")),
                ));
            }
            if !actor.is_owner() && (applied.manage_family || applied.approve_requests) && !base.manage_family
            {
                return Err(FamilyError::refused(key!("family.members.managers_owner_only")));
            }
            member.edits = edits
                .into_iter()
                .map(|(key, value)| (stored_edit_key(&key), value))
                .collect();
        }
        let libraries_changed = edit.shared_libraries.is_some();
        if let Some(shared) = edit.shared_libraries {
            member.shared_libraries = shared;
        }
        if let Some(suspended) = edit.suspended {
            member.suspended = suspended;
        }
        if libraries_changed {
            let hooks = self.hooks(state);
            let libraries = hooks.accounts.libraries().await?;
            let shared = Self::shared_of(state, &libraries);
            let ids = Self::member_library_ids(&shared, &member);
            if ids.is_empty() {
                return Err(FamilyError::invalid(key!("family.members.needs_library")));
            }
            hooks
                .accounts
                .set_user_libraries(&member.navidrome_user_id, &ids)
                .await?;
            self.applied_libraries
                .lock()
                .insert(member.username.to_lowercase(), ids);
        }
        if member.suspended {
            state.browse_sessions.revoke_user(&member.username);
            state.connect.revoke_user(&member.username);
            state.last_fm_radio_stream_sessions.revoke_user(&member.username);
            self.handover.end_user(&member.username);
        }
        state.family_store.upsert_member(member.clone());
        // What they may add may have changed: the holds they wait in are tried again.
        state
            .heart_acquisition_coordinator
            .member_changed(&member.username);
        info!("FAMILY member {} changed by {}", member.username, actor.user);
        Ok(member)
    }

    /// Removes a member: their files by `files`, their own library, their devices and sign-ins,
    /// and their Navidrome account unless `keep_account`. A kept account signs in with the
    /// password they chose and sees the shared libraries they saw; only their Family page
    /// sign-ins end. `confirm` must be the member's username.
    pub async fn remove_member(
        &self,
        state: &AppState,
        actor: &Actor,
        name: &str,
        confirm: &str,
        files: FilesChoice,
        keep_account: bool,
    ) -> FamilyResult<Removal> {
        let member = state
            .family_store
            .member(name)
            .ok_or_else(|| not_in_family(name))?;
        if !eq_ignore_case(confirm.trim(), &member.username) {
            return Err(FamilyError::Invalid(
                Words::new(key!("family.members.confirm_remove")).arg("name", member.username.as_str()),
            ));
        }
        if member.preset == Preset::CoAdmin && !actor.is_owner() {
            return Err(FamilyError::refused(key!("family.members.co_admin_remove")));
        }
        if eq_ignore_case(&member.username, &actor.user) {
            return Err(FamilyError::refused(key!("family.members.remove_self")));
        }
        self.release_in_background(
            state,
            member,
            files,
            keep_account,
            Departure::RemovedBy(actor.user.clone()),
        )
        .await
    }

    /// A member leaves the family on their own, as a manager removing them without keeping their
    /// account would: the files only they had are kept aside for the owner, and their account,
    /// own library, devices, sign-ins, lists and likes go. `confirm` must be their username. A
    /// kid (a member set to clean songs only) asks the owner instead. The owner's channels hear
    /// of it once it is done.
    pub async fn leave_family(
        &self,
        state: &AppState,
        actor: &Actor,
        confirm: &str,
    ) -> FamilyResult<Removal> {
        let member = state
            .family_store
            .member(&actor.user)
            .filter(|_| !actor.is_owner())
            .ok_or_else(|| FamilyError::Refused(Words::new(key!("family.members.leave_members_only"))))?;
        if member.abilities().clean_only {
            let owner = state.family_store.owner();
            return Err(FamilyError::Refused(if owner.is_empty() {
                Words::new(key!("family.members.kid_ask_owner"))
            } else {
                Words::new(key!("family.members.kid_ask_named")).arg("owner", owner.as_str())
            }));
        }
        if !eq_ignore_case(confirm.trim(), &member.username) {
            return Err(FamilyError::Invalid(
                Words::new(key!("family.members.confirm_leave")).arg("name", member.username.as_str()),
            ));
        }
        self.release_in_background(state, member, FilesChoice::Keep, false, Departure::Left)
            .await
    }

    async fn release_in_background(
        &self,
        state: &AppState,
        member: Member,
        files: FilesChoice,
        keep_account: bool,
        departure: Departure,
    ) -> FamilyResult<Removal> {
        let key = member.username.to_lowercase();
        if state.family.removals.lock().get(&key) == Some(&RemovalState::Running) {
            return Ok(Removal::Working);
        }
        let hooks = self.hooks(state);
        // Navidrome must be reachable as an admin before anything is changed.
        hooks.accounts.users().await?;
        // A kept account needs the password they chose (a member's Navidrome password is a
        // hidden one Octo set) and a shared library to stay in, since Navidrome gives every
        // account at least one. Both are known before anything changes.
        let kept = if keep_account {
            let password = passwords::open(&state.family_vault, &member.account_password)
                .filter(|_| !member.navidrome_user_id.trim().is_empty())
                .ok_or_else(|| {
                    FamilyError::Conflict(
                        Words::new(key!("family.members.keep_no_password"))
                            .arg("name", member.username.as_str()),
                    )
                })?;
            let libraries = hooks.accounts.libraries().await?;
            let ids = member
                .shared_libraries
                .resolve(&Self::shared_of(state, &libraries));
            if ids.is_empty() {
                return Err(FamilyError::Conflict(
                    Words::new(key!("family.members.keep_no_library")).arg("name", member.username.as_str()),
                ));
            }
            Some((password, ids))
        } else {
            None
        };
        {
            let mut removals = state.family.removals.lock();
            if removals.get(&key) == Some(&RemovalState::Running) {
                return Ok(Removal::Working);
            }
            removals.insert(key.clone(), RemovalState::Running);
        }
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            let family = &task_state.family;
            let released = futures::FutureExt::catch_unwind(AssertUnwindSafe(family.release_member(
                &task_state,
                &member,
                files,
                kept,
            )))
            .await
            .unwrap_or_else(|_| Err(removal_stopped()));
            match &released {
                Ok(()) => family.departed(&task_state, &member, files, keep_account, departure),
                Err(e) => {
                    family
                        .removals
                        .lock()
                        .insert(key, RemovalState::Stopped(e.words().clone()));
                }
            }
            released
        });
        let wait = *self.removal_wait.read();
        match tokio::time::timeout(wait, task).await {
            Ok(Ok(released)) => released.map(|()| Removal::Done),
            Ok(Err(_)) => Err(removal_stopped()),
            Err(_) => Ok(Removal::Working),
        }
    }

    fn departed(
        &self,
        state: &AppState,
        member: &Member,
        files: FilesChoice,
        keep_account: bool,
        departure: Departure,
    ) {
        self.removals.lock().remove(&member.username.to_lowercase());
        match departure {
            Departure::RemovedBy(by) => info!(
                "FAMILY member {} removed by {by} (files {files:?}, account {})",
                member.username,
                if keep_account { "kept" } else { "deleted" }
            ),
            Departure::Left => {
                state.notifications.notify(NotificationEvent {
                    family_member: Some(member.shown_name().to_string()),
                    lang: Self::owner_language(state),
                    ..NotificationEvent::new(NotificationEventType::FamilyMemberLeft)
                });
                info!(
                    "FAMILY member {} left the family (files kept aside, account deleted)",
                    member.username
                );
            }
        }
    }

    async fn release_member(
        &self,
        state: &AppState,
        member: &Member,
        files: FilesChoice,
        kept: Option<(String, Vec<i64>)>,
    ) -> FamilyResult<()> {
        let hooks = self.hooks(state);
        if kept.is_none() {
            state.imports.stop_fetching_for(&member.username);
        }
        hooks.files.release(&member.username, files).await?;
        // A kept account sees the shared libraries before their own library goes.
        if let Some((_, ids)) = &kept {
            hooks
                .accounts
                .set_user_libraries(&member.navidrome_user_id, ids)
                .await?;
        }
        if let Some(library) = member.personal_library_id {
            match hooks.accounts.delete_library(library).await {
                Ok(()) | Err(AdminError::Status { status: 404, .. }) => {
                    state.library_index.forget_library(library);
                }
                Err(e) => return Err(e.into()),
            }
        }
        // Their password is set and they leave the family under one hold of the repairs of their
        // hidden password: a sign-in of theirs meanwhile finds them gone and repairs nothing.
        let repairs = match &kept {
            Some((password, _)) => {
                let hold = state.family_bridge.hold_repairs(&member.username).await;
                hooks
                    .accounts
                    .set_password(&member.navidrome_user_id, password)
                    .await?;
                Some(hold)
            }
            None => {
                if !member.navidrome_user_id.trim().is_empty() {
                    match hooks.accounts.delete_user(&member.navidrome_user_id).await {
                        Ok(()) | Err(AdminError::Status { status: 404, .. }) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                None
            }
        };
        state.family_store.remove_member(&member.username);
        // Their album hearts go with them; the places they left in holds stay.
        state
            .heart_acquisition_coordinator
            .forget_member_hearts(&member.username);
        drop(repairs);
        state.family_request_service.close_member(&member.username).await;
        state.family_saved.remove_user(&member.username);
        self.handover.end_user(&member.username);
        if kept.is_some() {
            // Only Family page sign-ins belong to the family; any other of theirs stays.
            state.browse_sessions.revoke_family_user(&member.username);
        } else {
            state.browse_sessions.revoke_user(&member.username);
            state.connect.revoke_user(&member.username);
            state.last_fm_radio_stream_sessions.revoke_user(&member.username);
            state.generated_playlists.forget_person(&member.username);
            state.imports.forget_person(&member.username).await;
            state.listen_brainz.clear_trouble(&member.username);
            if let Err(err) = crate::controllers::family::account::save_member_listen_brainz_token(
                state,
                &member.username,
                None,
            )
            .await
            {
                warn!(
                    "FAMILY could not remove ListenBrainz token for deleted member {}: {err}",
                    member.username
                );
            }
        }
        self.applied_libraries
            .lock()
            .remove(&member.username.to_lowercase());
        Ok(())
    }

    /// A new sign-up link for a member: the join page, where they choose their account
    /// password. Single use, working for `Family:InviteDays`.
    pub fn invite(&self, state: &AppState, name: &str, base: &str) -> FamilyResult<String> {
        let member = state
            .family_store
            .member(name)
            .ok_or_else(|| not_in_family(name))?;
        let invite = token();
        let days = i64::from(state.settings.current().family.invite_days.max(1));
        state
            .family_store
            .add_invite(&invite, &member.username, Utc::now() + TimeDelta::days(days));
        Ok(format!("{base}/family/join#invite={invite}"))
    }

    /// Resets a member's password: the one they have stops working at once, every web player
    /// and Family page session of theirs ends, and they get a new single-use sign-up link to
    /// choose another. Answers the link.
    pub fn reset_password(
        &self,
        state: &AppState,
        actor: &Actor,
        name: &str,
        base: &str,
    ) -> FamilyResult<String> {
        let mut member = state
            .family_store
            .member(name)
            .ok_or_else(|| not_in_family(name))?;
        if member.signed_up() {
            // Kept non-empty, so the member still reads as having signed up while the link waits.
            member.account_password = RESET_MARK.to_string();
            state.family_store.upsert_member(member.clone());
        }
        // Every link sent before goes too: only the one made now sets the next password.
        self.sign_out_everywhere(state, &member.username);
        let link = self.invite(state, &member.username, base)?;
        info!("FAMILY password of {} reset by {}", member.username, actor.user);
        Ok(link)
    }

    /// Sets a new hidden Navidrome password for a member and gives them their libraries again.
    pub async fn repair(&self, state: &AppState, actor: &Actor, name: &str) -> FamilyResult<()> {
        let mut member = state
            .family_store
            .member(name)
            .ok_or_else(|| not_in_family(name))?;
        if member.navidrome_user_id.trim().is_empty() {
            return Err(FamilyError::Conflict(
                Words::new(key!("family.members.no_navidrome_account")).arg("name", member.username.as_str()),
            ));
        }
        let hooks = self.hooks(state);
        let hidden = hidden_password();
        let sealed = state.family_vault.seal(&hidden).ok_or_else(key_missing)?;
        hooks
            .accounts
            .set_password(&member.navidrome_user_id, &hidden)
            .await?;
        member.navidrome_password = sealed;
        state.family_store.upsert_member(member.clone());
        if let Ok(libraries) = hooks.accounts.libraries().await {
            let shared = Self::shared_of(state, &libraries);
            let ids = Self::member_library_ids(&shared, &member);
            if !ids.is_empty() {
                hooks
                    .accounts
                    .set_user_libraries(&member.navidrome_user_id, &ids)
                    .await?;
                self.applied_libraries
                    .lock()
                    .insert(member.username.to_lowercase(), ids);
            }
        }
        info!("FAMILY member {} repaired by {}", member.username, actor.user);
        Ok(())
    }

    /// Gives every member the libraries they should see when the shared libraries changed
    /// (one added or removed in Navidrome) since they were last given them.
    pub async fn sync_libraries(&self, state: &AppState) -> FamilyResult<usize> {
        let hooks = self.hooks(state);
        let libraries = hooks.accounts.libraries().await?;
        let shared = Self::shared_of(state, &libraries);
        let mut changed = 0;
        for member in state.family_store.members() {
            if member.navidrome_user_id.trim().is_empty() {
                continue;
            }
            let ids = Self::member_library_ids(&shared, &member);
            let key = member.username.to_lowercase();
            if ids.is_empty() || self.applied_libraries.lock().get(&key) == Some(&ids) {
                continue;
            }
            match hooks
                .accounts
                .set_user_libraries(&member.navidrome_user_id, &ids)
                .await
            {
                Ok(()) => {
                    self.applied_libraries.lock().insert(key, ids);
                    changed += 1;
                }
                Err(e) => warn!("FAMILY {}'s libraries could not be set: {e}", member.username),
            }
        }
        Ok(changed)
    }

    /// Has the next sync set every member's libraries again, whatever they were last given.
    pub fn forget_applied_libraries(&self) {
        self.applied_libraries.lock().clear();
    }

    /// Brings every member's libraries up to date after library `id` was added, for `everyone`
    /// or for admins only. One for everyone is also named for the members whose shared libraries
    /// are picked one by one, as the dashboard promises.
    pub async fn library_added(&self, state: &AppState, id: i64, everyone: bool) -> FamilyResult<usize> {
        if everyone {
            self.edit_named_libraries(state, |ids| {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            });
        }
        self.forget_applied_libraries();
        self.sync_libraries(state).await
    }

    /// Takes removed library `id` out of every member's picks, so a later library with the same
    /// id is not theirs, and brings their libraries up to date.
    pub async fn library_removed(&self, state: &AppState, id: i64) -> FamilyResult<usize> {
        self.edit_named_libraries(state, |ids| ids.retain(|named| *named != id));
        self.forget_applied_libraries();
        self.sync_libraries(state).await
    }

    /// Every shared library id a member's picks name, there now or not.
    pub fn named_library_ids(state: &AppState) -> Vec<i64> {
        state
            .family_store
            .members()
            .into_iter()
            .flat_map(|member| match member.shared_libraries {
                SharedLibraries::All => Vec::new(),
                SharedLibraries::Ids(ids) => ids,
            })
            .collect()
    }

    fn edit_named_libraries(&self, state: &AppState, edit: impl Fn(&mut Vec<i64>)) {
        for mut member in state.family_store.members() {
            if let SharedLibraries::Ids(ids) = &mut member.shared_libraries {
                let before = ids.clone();
                edit(ids);
                if *ids != before {
                    state.family_store.upsert_member(member);
                }
            }
        }
    }

    // --- joining and signing in ------------------------------------------------------------

    /// Uses an invite: sets the member's account password (and name). Answers the username.
    pub async fn join(
        &self,
        state: &AppState,
        address: &str,
        invite: &str,
        password: &str,
        display_name: Option<&str>,
    ) -> FamilyResult<String> {
        if let Some(wait) = self.join_throttle.retry_after(address) {
            return Err(FamilyError::Throttled(
                Words::plural(key!("family.join.too_many_links"), wait_minutes(wait)),
                wait,
            ));
        }
        passwords::acceptable(password).map_err(FamilyError::Invalid)?;
        let Some(user) = state.family_store.take_invite(invite.trim(), Utc::now()) else {
            self.join_throttle.failed(address);
            return Err(FamilyError::Refused(Words::new(key!("family.join.link_used"))));
        };
        let mut member = state
            .family_store
            .member(&user)
            .ok_or_else(|| FamilyError::NotFound(Words::new(key!("family.join.no_longer_member"))))?;
        if member.suspended {
            return Err(FamilyError::Refused(Words::new(key!("family.join.paused"))));
        }
        self.join_throttle.succeeded(address);
        member.account_password = sealed(state, password)?;
        if let Some(name) = display_name.map(str::trim).filter(|n| !n.is_empty()) {
            member.display_name = name.chars().take(64).collect();
        }
        state.family_store.upsert_member(member.clone());
        self.sign_out_everywhere(state, &member.username);
        info!("FAMILY {} joined", member.username);
        Ok(member.username)
    }

    /// Ends everything a member is signed in with apart from the password itself, at once:
    /// every web player and Family page session, every radio stream they started, every
    /// sign-in hand-over under way, and every sign-up link not used yet. A new password (chosen,
    /// changed or reset) comes with this.
    fn sign_out_everywhere(&self, state: &AppState, username: &str) {
        state.family_store.drop_web_sessions(username);
        state.browse_sessions.revoke_user(username);
        state.connect.revoke_user(username);
        state.last_fm_radio_stream_sessions.revoke_user(username);
        self.handover.end_user(username);
        state.family_store.drop_invites(username);
    }

    /// Whether `password` is the member's account password.
    pub fn check_member_password(state: &AppState, member: &Member, password: &str) -> bool {
        passwords::matches(&state.family_vault, &member.account_password, password)
    }

    /// Changes a member's account password after checking the current one: "sign out
    /// everywhere". Every app needs the new password, and everything else they were signed in
    /// with ends ([`FamilyService::sign_out_everywhere`]). The current password is a sign-in
    /// like any other: a wrong one counts under `keys` (the address, peer and account it came
    /// from), and once they are used up the change waits.
    pub async fn change_password(
        &self,
        state: &AppState,
        user: &str,
        current: &str,
        next: &str,
        keys: &super::member_bridge::TryKeys,
    ) -> FamilyResult<()> {
        let mut member = state
            .family_store
            .member(user)
            .ok_or_else(|| FamilyError::NotFound(Words::new(key!("family.password.not_a_member"))))?;
        let throttle = &state.family_bridge.throttle;
        if !throttle.attempt_by(keys) {
            return Err(FamilyError::Throttled(
                Words::plural(
                    key!("family.password.too_many_tries"),
                    wait_minutes(super::member_bridge::FAILURE_WINDOW),
                ),
                super::member_bridge::FAILURE_WINDOW,
            ));
        }
        if !Self::check_member_password(state, &member, current) {
            return Err(FamilyError::refused(key!("family.password.current_wrong")));
        }
        throttle.forgive_by(keys);
        passwords::acceptable(next).map_err(FamilyError::Invalid)?;
        member.account_password = sealed(state, next)?;
        state.family_store.upsert_member(member.clone());
        self.sign_out_everywhere(state, &member.username);
        info!("FAMILY {} changed their password", member.username);
        Ok(())
    }

    /// What `user` signs in with: their username and the server addresses for apps (no
    /// password: it is the one they chose).
    pub fn login_json(state: &AppState, user: &str, bases: &super::public_address::LinkBases) -> Value {
        let username = state
            .family_store
            .member(user)
            .map_or_else(|| user.to_string(), |m| m.username);
        json!({
            "username": username,
            "servers": {
                "anywhere": bases.anywhere.as_ref().filter(|_| bases.anywhere_available),
                "home": bases.home,
            },
            "anywhereAvailable": bases.anywhere_available,
            "awayAllowed": bases.away_allowed,
        })
    }

    // --- devices ---------------------------------------------------------------------------

    /// Takes a device off the list ("Remove from list"). It is recorded again if it signs in
    /// again: only a new password keeps it out. Anyone removes their own; managers any member's.
    pub fn forget_device(
        &self,
        state: &AppState,
        actor: &Actor,
        id: &str,
        as_manager: bool,
    ) -> FamilyResult<()> {
        let device = state
            .family_store
            .device(id)
            .or_else(|| state.family_store.detected().into_iter().find(|d| d.id == id))
            .ok_or_else(no_such_device)?;
        let own = eq_ignore_case(&device.username, &actor.user);
        let a_members = state.family_store.member(&device.username).is_some();
        if !own && !(as_manager && a_members) {
            return Err(no_such_device());
        }
        if !state.family_store.remove_device(&device.id) {
            state.family_store.forget_detected(&device.id);
        }
        state.connect.revoke_device(&device.username, &device.id);
        info!(
            "FAMILY device taken off the list {} {:?} by {}",
            device.username, device.name, actor.user
        );
        Ok(())
    }

    /// Changes how one of `user`'s devices picks its quality, and its name.
    pub fn set_device(
        &self,
        state: &AppState,
        user: &str,
        id: &str,
        mode: Option<DeviceQualityMode>,
        name: Option<&str>,
    ) -> FamilyResult<Device> {
        let mut device = Self::devices_of(state, user)
            .into_iter()
            .find(|d| d.id == id)
            .ok_or_else(no_such_device)?;
        if let Some(name) = name.map(clean_device_name).filter(|n| !n.is_empty()) {
            if state.family_store.device(id).is_none() {
                return Err(FamilyError::invalid(key!("family.devices.named_by_app")));
            }
            device.name = name;
            state.family_store.add_device(device.clone());
        }
        if let Some(mode) = mode {
            state.family_store.set_device_quality(id, mode);
            device.quality = mode;
        }
        Ok(device)
    }

    // --- turning Family on -----------------------------------------------------------------

    /// Turns Family on or off for `by` (a Navidrome admin). On: settles where members' music
    /// lives (`place`: the enable body's `membersPath`) and checks Octo can write there, probes
    /// links, makes `family.key`, makes `by` the owner when there is none, saves
    /// `Family:Enabled` and starts Family's work. The report's words are in `lang`.
    pub async fn enable(
        &self,
        state: &AppState,
        by: &str,
        on: bool,
        place: Option<&str>,
        lang: Lang,
    ) -> FamilyResult<EnableReport> {
        let owner = state.family_store.owner();
        if !owner.is_empty() && !eq_ignore_case(&owner, by) {
            return Err(FamilyError::Refused(
                Words::new(key!("family.enable.owner_only")).arg("owner", owner.as_str()),
            ));
        }
        let choice = super::members_place::parse_choice(place)?;
        if !on {
            save_enabled(state, false)?;
            info!("FAMILY turned off by {by}");
            return Ok(EnableReport {
                enabled: false,
                members_path: super::members_place::members_path(state),
                links: self.links(state).unwrap_or(LinkMode::Symlink),
                message: Words::new(key!("family.enable.off")).render(lang),
                members_place: super::members_place::place(state, None, lang),
                navidrome_skips_dot_folders: super::members_place::dot_folders_json(None),
            });
        }
        let members_path = super::members_place::settle(state, choice).await?;
        self.hooks(state)
            .folders
            .mark_pool()
            .await
            .map_err(FamilyError::Conflict)?;
        let links = self.probe_links(state).await;
        match state.family_vault.create_key_if_missing() {
            Ok(true) => {}
            Ok(false) => {
                return Err(FamilyError::Conflict(
                    Words::new(key!("family.enable.key_unreadable")).arg("file", "family.key"),
                ));
            }
            Err(e) => {
                warn!("FAMILY family.key could not be made: {e}");
                return Err(FamilyError::Unavailable(
                    Words::new(key!("family.enable.key_not_made")).arg("file", "family.key"),
                ));
            }
        }
        if owner.is_empty() {
            state.family_store.set_owner(by);
        }
        save_enabled(state, true)?;
        state.start_family();
        info!("FAMILY turned on by {by} ({links:?})");
        let mut message = match links {
            LinkMode::Symlink => Words::new(key!("family.enable.on_links")).render(lang),
            LinkMode::Copy => copy_mode_message(&members_path, lang),
        };
        let skips = super::members_place::navidrome_skips_dot_folders(state).await;
        let members_place = super::members_place::place(state, skips, lang);
        if let Some(note) = super::members_place::turn_on_note(&members_place, skips) {
            message = format!("{message} {}", note.render(lang));
        }
        Ok(EnableReport {
            enabled: true,
            members_path,
            links,
            message,
            members_place,
            navidrome_skips_dot_folders: super::members_place::dot_folders_json(skips),
        })
    }

    // --- notifications ---------------------------------------------------------------------

    /// A request's event in `lang`, the language of whoever reads it.
    fn request_event(
        state: &AppState,
        request: &FamilyRequest,
        kind: NotificationEventType,
        lang: Lang,
    ) -> NotificationEvent {
        let member = state
            .family_store
            .member(&request.username)
            .map(|m| m.shown_name().to_string())
            .unwrap_or_else(|| request.username.clone());
        NotificationEvent {
            title: Some(request.title.clone()).filter(|t| !t.is_empty()),
            artist: Some(request.artist.clone()).filter(|a| !a.is_empty()),
            album: Some(request.album.clone()).filter(|a| !a.is_empty()),
            format: Some(match request.quality {
                RequestQuality::Best => words::t(lang, key!("family.push.best_quality"), &[]),
                other => other.label().to_string(),
            }),
            failure: request.failure.clone(),
            family_member: Some(member),
            family_note: Some(request.note.clone()).filter(|n| !n.trim().is_empty()),
            lang,
            ..NotificationEvent::new(kind)
        }
    }

    /// The owner's language, for the owner's channels.
    fn owner_language(state: &AppState) -> Lang {
        state.family_store.language(&state.family_store.owner())
    }

    fn push_member(state: &AppState, request: &FamilyRequest, kind: NotificationEventType) {
        let Some(member) = state.family_store.member(&request.username) else {
            return;
        };
        if member.ntfy_topic.trim().is_empty() {
            return;
        }
        let lang = state.family_store.language(&member.username);
        state.notifications.notify_member(
            &member.ntfy_topic,
            Self::request_event(state, request, kind, lang),
        );
    }

    /// Tells people about one change to a request, whatever made it (the Family page, an app,
    /// a heart, an action playlist, an import, a Find songs pick or a playlist addition). Each
    /// change is raised once on [`super::FamilyEvents`], so each is told once:
    ///
    /// - a request that waits: the owner's channels;
    /// - approved (by an approver or at once by the member's abilities) or declined: the member;
    /// - in the member's library: the member;
    /// - failed: the owner's channels and the member.
    pub fn announce(state: &AppState, event: &FamilyEvent) {
        match event {
            FamilyEvent::RequestCreated(request) => state.notifications.notify(Self::request_event(
                state,
                request,
                NotificationEventType::FamilyRequestNew,
                Self::owner_language(state),
            )),
            FamilyEvent::RequestDecided(request) => match request.state {
                RequestState::Approved => {
                    Self::push_member(state, request, NotificationEventType::FamilyRequestApproved)
                }
                RequestState::Declined => {
                    Self::push_member(state, request, NotificationEventType::FamilyRequestDeclined)
                }
                _ => {}
            },
            FamilyEvent::RequestDone(request) => {
                Self::push_member(state, request, NotificationEventType::FamilyRequestAdded)
            }
            FamilyEvent::RequestFailed(request) => {
                state.notifications.notify(Self::request_event(
                    state,
                    request,
                    NotificationEventType::FamilyRequestFailed,
                    Self::owner_language(state),
                ));
                Self::push_member(state, request, NotificationEventType::FamilyRequestFailed);
            }
        }
    }

    /// A device was seen for the first time: the owner's channels hear of it.
    pub fn device_seen(state: &AppState, device: &NewDevice) {
        let who = state
            .family_store
            .member(&device.username)
            .map(|m| m.shown_name().to_string())
            .unwrap_or_else(|| device.username.clone());
        let lang = Self::owner_language(state);
        let app = match (device.app.trim(), device.name.trim()) {
            ("", "") => None,
            (app, "") => Some(app.to_string()),
            ("", name) => Some(name.to_string()),
            (app, name) => Some(words::t(
                lang,
                key!("family.push.app_on_device"),
                &[("app", app.into()), ("device", name.into())],
            )),
        };
        state.notifications.notify(NotificationEvent {
            family_member: Some(who),
            source: app,
            lang,
            ..NotificationEvent::new(NotificationEventType::FamilyDeviceNew)
        });
    }
}

/// How often members' libraries are checked against Navidrome's list of libraries.
pub const LIBRARY_SYNC_EVERY: std::time::Duration = std::time::Duration::from_secs(600);

/// Family's own background work while Family is on: probes the members folder for links,
/// starts again approved requests a restart left unfinished, tells people about requests
/// ([`FamilyService::announce`]) and the owner's channels about new devices, and keeps
/// members' libraries in step with the shared libraries Navidrome has.
/// Holds the state weakly, so a dropped state ends it.
pub async fn run_family_work(
    state: crate::app::WeakAppState,
    token: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let Some(first) = state.upgrade() else {
        return Ok(());
    };
    let mut devices = first.family_devices.subscribe();
    let mut requests = first.family_events.subscribe();
    super::members_place::pin_at_start(&first).await;
    first.family.probe_links(&first).await;
    // Approved requests a restart left unfinished start again, now that the pool knows how
    // members' libraries get files.
    first.family_request_service.resume_approved();
    // The members' album hearts a restart interrupted start now that the pool knows how
    // members' libraries get files.
    first
        .heart_acquisition_coordinator
        .start_album_hearts(crate::services::common::heart_acquisition_coordinator::StartPhase::Members);
    drop(first);
    let mut sync = tokio::time::interval(LIBRARY_SYNC_EVERY);
    loop {
        #[allow(
            clippy::disallowed_methods,
            reason = "an event feed to the apps; a request's own wait is its Completion"
        )]
        {
            tokio::select! {
                () = token.cancelled() => return Ok(()),
                changed = requests.recv() => match changed {
                    Ok(event) => {
                        let Some(state) = state.upgrade() else { return Ok(()) };
                        if state.settings.current().family.enabled {
                            FamilyService::announce(&state, &event);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        tracing::warn!("FAMILY {missed} request notices were not sent: too many at once");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                },
                seen = devices.recv() => match seen {
                    Ok(device) => {
                        let Some(state) = state.upgrade() else { return Ok(()) };
                        if state.settings.current().family.enabled {
                            FamilyService::device_seen(&state, &device);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                },
                _ = sync.tick() => {
                    let Some(state) = state.upgrade() else { return Ok(()) };
                    if state.settings.current().family.enabled
                        && state.navidrome_identity.has_admin_identity()
                        && let Err(e) = state.family.sync_libraries(&state).await
                    {
                        tracing::debug!("FAMILY members' libraries were not checked: {e}");
                    }
                }
            }
        }
    }
}

/// The `quality` object: the account's choice and the family limits.
pub fn quality_json(
    preference: &octo_core::family::quality::QualityPreference,
    abilities: &Abilities,
) -> Value {
    json!({
        "home": preference.home.label(),
        "away": preference.away.label(),
        "familyLimitKbps": abilities.stream_cap.kbps().unwrap_or(0),
        "familyAwayLimitKbps": abilities.away_cap,
    })
}

/// Edits as the API writes them: camelCase keys.
fn api_edits(edits: &Map<String, Value>) -> Map<String, Value> {
    edits
        .iter()
        .map(|(key, value)| {
            let mut chars = key.chars();
            let key = match chars.next() {
                Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                None => String::new(),
            };
            (key, value.clone())
        })
        .collect()
}

/// What a reset password is kept as until the member chooses a new one: not empty (they
/// signed up once) and opening to nothing, so no password works.
pub const RESET_MARK: &str = "reset";

/// A new account password, sealed with the family key.
fn sealed(state: &AppState, password: &str) -> FamilyResult<String> {
    passwords::seal(&state.family_vault, password).ok_or_else(key_missing)
}

/// Saves `Family:Enabled` in settings.json and makes it the running value.
fn save_enabled(state: &AppState, on: bool) -> FamilyResult<()> {
    use indexmap::IndexMap;
    use octo_core::json::dom::Node;
    if state.settings.settings_path().is_some() {
        let mut section = IndexMap::new();
        section.insert("Enabled".to_string(), Node::Bool(on));
        let mut patch = IndexMap::new();
        patch.insert("Family".to_string(), Node::Object(section));
        state.settings_writer.merge(&patch, &[]).map_err(|e| {
            warn!("FAMILY Family:Enabled could not be saved: {e}");
            FamilyError::Unavailable(Words::new(key!("family.enable.setting_not_saved")))
        })?;
        if let Err(e) = state.settings.reload_now() {
            warn!("FAMILY settings could not be read again: {e}");
        }
    }
    if state.settings.current().family.enabled != on {
        // A test store, or a value the environment sets over the file.
        if state.settings.settings_path().is_some() && state.settings.raw("Family:Enabled").is_some() {
            let current = state.settings.current();
            if current.family.enabled != on {
                return Err(FamilyError::Conflict(
                    Words::new(key!("family.enable.set_in_environment"))
                        .arg("setting", "Family:Enabled")
                        .arg("value", current.family.enabled.to_string())
                        .arg("variable", "FAMILY_ENABLED"),
                ));
            }
        }
        let mut settings = (*state.settings.current()).clone();
        settings.family.enabled = on;
        state.settings.set(settings);
    }
    Ok(())
}

#[cfg(test)]
mod words_tests {
    use octo_core::i18n::{brands, latin_left};

    use super::*;

    #[test]
    fn member_refusals_read_in_english_as_before_and_in_russian_with_no_english() {
        assert_eq!(not_in_family("alex").to_string(), "alex is not in the family.");
        assert_eq!(no_such_device().to_string(), "There is no such device.");
        assert_eq!(key_missing().to_string(), "family.key is missing.");
        let mut allowed = brands();
        allowed.extend([
            "alex".to_string(),
            "family.key".to_string(),
            "/members".to_string(),
        ]);
        for refusal in [
            not_in_family("alex"),
            no_such_device(),
            key_missing(),
            FamilyError::Conflict(cannot_see_members_folder("/members")),
            FamilyError::Throttled(
                Words::plural(
                    key!("family.join.too_many_links"),
                    wait_minutes(TimeDelta::seconds(61)),
                ),
                TimeDelta::seconds(61),
            ),
        ] {
            let russian = refusal.say(Lang::Ru);
            assert_eq!(latin_left(&russian, &allowed), None, "{russian}");
        }
    }

    #[test]
    fn a_wait_counts_whole_minutes_rounded_up() {
        assert_eq!(wait_minutes(TimeDelta::seconds(5)), 1);
        assert_eq!(wait_minutes(TimeDelta::seconds(61)), 2);
        assert_eq!(wait_minutes(TimeDelta::minutes(15)), 15);
        let words = Words::plural(
            key!("family.join.too_many_links"),
            wait_minutes(TimeDelta::seconds(61)),
        );
        assert_eq!(
            words.render(Lang::En),
            "Too many wrong links. Try again in 2 minutes."
        );
        let words = Words::plural(key!("family.join.too_many_links"), 1);
        assert_eq!(
            words.render(Lang::En),
            "Too many wrong links. Try again in 1 minute."
        );
    }
}
