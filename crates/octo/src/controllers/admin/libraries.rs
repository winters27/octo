//! The dashboard's Libraries section in Octo mode (`/api/admin/libraries`): every library Octo
//! serves with its counts, scan state and who can play it; adding a folder as a library, renaming
//! one, removing one (its files stay where they are) and checking one now. Navidrome 0.65 offers
//! the same through its native `/api/library` (`core/library.go`). Behind the same guard as the
//! rest of `/api/admin`; every write needs `X-Octo-Admin` and a real admin sign-in.

use std::path::{Path, PathBuf};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post, put};
use octo_core::common::Clock;
use octo_core::settings::ServerMode;
use octo_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use super::plumbing::{error_json, object_result, ok};
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::accounts::{UpdateUserInput, UserSummary};
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::family::FamilyService;
use crate::services::family::family_service::MemberAccounts;
use crate::services::family::members_place;
use crate::services::family::navidrome_admin::AdminError;
use crate::services::family::octo_accounts::OctoMemberAccounts;
use crate::services::own_library::libraries::{self, LibraryRecord};
use crate::services::own_library::state::{LibraryState, Mounted};

/// The library that is the music folder: never removed, as in Navidrome.
pub const MAIN_LIBRARY_ID: i64 = 1;

const NAVIDROME_MODE: &str =
    "Octo is using Navidrome as its music server, so libraries are added and removed in Navidrome.";
const STARTING: &str = "Octo's library is still starting. Try again in a moment.";
const NOT_FOUND: &str = "There is no such library. Reload the page to see the libraries now.";

pub fn routes() -> RouteSet {
    RouteSet::new()
        .route("/api/admin/libraries", get(list).post(add))
        .route("/api/admin/libraries/{id}", put(rename).delete(remove))
        .route("/api/admin/libraries/{id}/scan", post(scan))
}

/// What a library is to Octo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LibraryKind {
    /// The music folder.
    Main,
    /// A Family member's own library, managed on the Family page.
    Member,
    /// A folder an admin added.
    Added,
}

/// One library as the dashboard draws it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryView {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub kind: LibraryKind,
    pub owner: Option<String>,
    pub songs: i64,
    pub albums: i64,
    /// `ready`, `scanning`, `notMounted`, `waiting` (no scanner yet) or `notFound` (no folder).
    pub state: &'static str,
    /// Accounts that are not admins and can play it, by username.
    pub people: Vec<String>,
    /// Added for admins only: an account gets it only when an admin names it for them.
    pub admins_only: bool,
}

fn octo_mode(state: &AppState) -> bool {
    state.settings.startup_mode().mode() == ServerMode::Octo
}

/// A refusal one of these routes answers: its status and the words the dashboard shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    status: StatusCode,
    words: String,
}

impl Refused {
    fn new(status: StatusCode, words: impl Into<String>) -> Refused {
        Refused {
            status,
            words: words.into(),
        }
    }

    /// The JSON error reply the dashboard reads.
    pub fn reply(&self) -> Response {
        error_json(self.status, &self.words)
    }
}

async fn live_store(state: &AppState) -> Result<Store, Refused> {
    if !octo_mode(state) {
        return Err(Refused::new(StatusCode::CONFLICT, NAVIDROME_MODE));
    }
    state
        .own_library
        .request_store()
        .await
        .ok_or_else(|| Refused::new(StatusCode::SERVICE_UNAVAILABLE, STARTING))
}

fn refuse_recovery(caller: Option<&AdminCaller>) -> Option<Response> {
    caller.filter(|c| c.kind == AdminCallerKind::Recovery).map(|_| {
        error_json(
            StatusCode::FORBIDDEN,
            "Sign in with your admin account to change libraries.",
        )
    })
}

fn member_accounts(state: &AppState) -> OctoMemberAccounts {
    OctoMemberAccounts::new(
        state.accounts.clone(),
        state.own_library.clone(),
        state.music_folder.clone(),
        Clock::system(),
    )
    .with_user_data(state.user_data.clone())
}

/// The Family member whose own library `record` is, or `Some(None)` for a library in the members
/// folder that no member holds now; `None` when it is not a member library.
fn member_owner(state: &AppState, record: &LibraryRecord) -> Option<Option<String>> {
    if let Some((_, username)) = state
        .family_store
        .personal_libraries()
        .into_iter()
        .find(|(id, _)| *id == record.id)
    {
        return Some(Some(username));
    }
    let members = members_place::members_path(state);
    let members = members.trim();
    if members.is_empty() {
        return None;
    }
    Path::new(record.path.trim())
        .starts_with(Path::new(members))
        .then_some(None)
}

fn kind_of(state: &AppState, record: &LibraryRecord) -> (LibraryKind, Option<String>) {
    if record.id == MAIN_LIBRARY_ID {
        return (LibraryKind::Main, None);
    }
    match member_owner(state, record) {
        Some(owner) => (LibraryKind::Member, owner),
        None => (LibraryKind::Added, None),
    }
}

/// The ids of the libraries everyone gets: every library but members' own and the ones added for
/// admins only.
pub fn shared_ids(state: &AppState, records: &[LibraryRecord]) -> Vec<i64> {
    records
        .iter()
        .filter(|record| !record.admins_only && kind_of(state, record).0 != LibraryKind::Member)
        .map(|record| record.id)
        .collect()
}

/// The accounts a Family member signs in with.
pub fn family_user_ids(state: &AppState) -> Vec<String> {
    state
        .family_store
        .members()
        .into_iter()
        .map(|member| member.navidrome_user_id)
        .filter(|id| !id.trim().is_empty())
        .collect()
}

/// The libraries a new account gets when none are named: [`shared_ids`] (library 1 when Octo's
/// library is not open).
pub async fn default_library_ids(state: &AppState) -> Vec<i64> {
    let Some(store) = live_store(state).await.ok() else {
        return vec![MAIN_LIBRARY_ID];
    };
    match libraries::records(&store).await {
        Ok(records) if !records.is_empty() => shared_ids(state, &records),
        _ => vec![MAIN_LIBRARY_ID],
    }
}

/// `ids` as the libraries of an account (`user`, or a new one), when they all exist and a person
/// who is not an admin keeps at least one, as Navidrome's `SetUserLibraries` requires. A Family
/// member's libraries are refused here: the Family page sets them. Unchecked while Octo's library
/// is not open.
pub async fn checked_library_ids(
    state: &AppState,
    user: Option<&UserSummary>,
    is_admin: bool,
    ids: Vec<i64>,
) -> Result<Vec<i64>, Refused> {
    if let Some(user) = user
        && family_user_ids(state).contains(&user.id)
    {
        let mut asked = ids.clone();
        asked.sort_unstable();
        let mut held = user.library_ids.clone();
        held.sort_unstable();
        if asked != held {
            return Err(Refused::new(
                StatusCode::CONFLICT,
                format!(
                    "{} is in your Family, so their libraries are set on the Family page.",
                    user.username
                ),
            ));
        }
    }
    let Some(store) = live_store(state).await.ok() else {
        return Ok(ids);
    };
    let Ok(known) = libraries::ids(&store).await else {
        return Ok(ids);
    };
    if let Some(unknown) = ids.iter().find(|id| !known.contains(id)) {
        return Err(Refused::new(
            StatusCode::BAD_REQUEST,
            format!("There is no library {unknown}. Reload the page to see the libraries now."),
        ));
    }
    if !is_admin && ids.is_empty() {
        return Err(Refused::new(
            StatusCode::BAD_REQUEST,
            "Pick at least one library this person can play.",
        ));
    }
    Ok(ids)
}

fn scan_word(found: bool, running: Option<LibraryState>) -> &'static str {
    match running {
        Some(now) if now.pass.is_some() => "scanning",
        Some(now) if now.mounted == Mounted::Unproven => "notMounted",
        Some(_) => "ready",
        None if found => "waiting",
        None => "notFound",
    }
}

fn view_of(state: &AppState, record: &LibraryRecord, users: &[UserSummary]) -> LibraryView {
    let (kind, owner) = kind_of(state, record);
    let found = Path::new(record.path.trim()).is_dir();
    LibraryView {
        id: record.id,
        name: record.name.clone(),
        path: record.path.clone(),
        kind,
        owner,
        songs: record.songs,
        albums: record.albums,
        state: scan_word(found, state.own_library.library_state(record.id)),
        people: users
            .iter()
            .filter(|user| !user.is_admin && !user.disabled && user.library_ids.contains(&record.id))
            .map(|user| user.username.clone())
            .collect(),
        admins_only: record.admins_only,
    }
}

async fn users_of(state: &AppState) -> Vec<UserSummary> {
    match state.accounts.list_users().await {
        Ok(users) => users,
        Err(error) => {
            warn!("Octo could not list accounts for the libraries page: {error}");
            Vec::new()
        }
    }
}

async fn records_of(store: &Store) -> Result<Vec<LibraryRecord>, Refused> {
    libraries::records(store).await.map_err(|error| {
        Refused::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("The library database did not answer: {error}."),
        )
    })
}

/// `GET /api/admin/libraries`: every library with its counts, state and people. In Navidrome
/// mode the list is empty and `octoMode` is false.
async fn list(State(state): State<AppState>) -> Response {
    if !octo_mode(&state) {
        return ok(&json!({ "octoMode": false, "libraries": [], "words": NAVIDROME_MODE }));
    }
    let Some(store) = state.own_library.request_store().await else {
        return ok(&json!({ "octoMode": true, "libraries": [], "words": STARTING }));
    };
    let records = match records_of(&store).await {
        Ok(records) => records,
        Err(refused) => return refused.reply(),
    };
    let users = users_of(&state).await;
    let views: Vec<LibraryView> = records
        .iter()
        .map(|record| view_of(&state, record, &users))
        .collect();
    ok(&json!({
        "octoMode": true,
        "libraries": views,
        "sharedIds": shared_ids(&state, &records),
        "familyUserIds": family_user_ids(&state),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default = "everyone_by_default")]
    everyone: bool,
}

fn everyone_by_default() -> bool {
    true
}

/// A refusal of what was typed in `field` (`name` or `path`), so the dialog puts the keyboard
/// back there.
fn refused_field(field: &str, words: &str) -> Response {
    object_result(
        StatusCode::BAD_REQUEST,
        &json!({ "error": words, "field": field }),
    )
}

/// Octo's own folders a library may not hold: its settings folder.
fn reserved_folders(state: &AppState) -> Vec<PathBuf> {
    state
        .own_library
        .db_path()
        .parent()
        .map(Path::to_path_buf)
        .into_iter()
        .collect()
}

/// Adds library `id` to every account that is not an admin or a Family member; answers how many.
async fn give_everyone(state: &AppState, id: i64) -> usize {
    let family = family_user_ids(state);
    let mut given = 0;
    for user in users_of(state).await {
        if user.is_admin || family.contains(&user.id) || user.library_ids.contains(&id) {
            continue;
        }
        let mut ids = user.library_ids.clone();
        ids.push(id);
        let input = UpdateUserInput {
            library_ids: Some(ids),
            ..Default::default()
        };
        match state.accounts.update_user_by_id(&user.id, input).await {
            Ok(_) => given += 1,
            Err(error) => warn!("Octo could not give {} the new library: {error}", user.username),
        }
    }
    given
}

/// `POST /api/admin/libraries` `{"name", "path", "everyone": true}`: checks the folder and the
/// name, adds the library, starts its scan and watcher, and with `everyone` gives it to every
/// account that is not an admin, Family members included (admins have every library). Without
/// `everyone` the library is marked for admins only before anyone is looked at, so a step that
/// fails later gives it to nobody.
async fn add(State(state): State<AppState>, caller: Option<Extension<AdminCaller>>, body: Bytes) -> Response {
    if let Some(refused) = refuse_recovery(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let Ok(asked) = serde_json::from_slice::<AddBody>(&body) else {
        return error_json(
            StatusCode::BAD_REQUEST,
            r#"Send {"name": "…", "path": "/folder"}."#,
        );
    };
    let store = match live_store(&state).await {
        Ok(store) => store,
        Err(refused) => return refused.reply(),
    };
    let records = match records_of(&store).await {
        Ok(records) => records,
        Err(refused) => return refused.reply(),
    };
    if let Some(words) = libraries::no_room(records.len()) {
        return error_json(StatusCode::CONFLICT, &words);
    }
    let name = match libraries::check_name(&asked.name, &records, None) {
        Ok(name) => name,
        Err(refusal) => return refused_field("name", &refusal.words()),
    };
    let folder = match libraries::check_folder(&asked.path, &records, &reserved_folders(&state)) {
        Ok(folder) => folder,
        Err(refusal) => return refused_field("path", &refusal.words(&asked.path)),
    };
    let folder_text = folder.to_string_lossy().into_owned();
    let named = FamilyService::named_library_ids(&state);
    let made = member_accounts(&state)
        .add_library(&name, &folder_text, !asked.everyone, &named)
        .await;
    let id = match made {
        Ok(id) => id,
        Err(error) => {
            return error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("Octo could not add the library: {error}"),
            );
        }
    };
    let given = if asked.everyone {
        give_everyone(&state, id).await
    } else {
        0
    };
    if !state.family_store.members().is_empty()
        && let Err(error) = state.family.library_added(&state, id, asked.everyone).await
    {
        warn!("FAMILY members' libraries were not set after library {id} was added: {error:?}");
    }
    info!(
        "{} added library {id} ({name}) at {folder_text}, given to {given} accounts",
        AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
    );
    let records = libraries::records(&store).await.unwrap_or_default();
    let users = users_of(&state).await;
    let view = records
        .iter()
        .find(|record| record.id == id)
        .map(|record| view_of(&state, record, &users));
    ok(&json!({ "library": view, "given": given }))
}

#[derive(Debug, Deserialize)]
struct RenameBody {
    #[serde(default)]
    name: String,
}

/// `PUT /api/admin/libraries/{id}` `{"name"}`: a new name, shown to apps as the music folder's
/// name.
async fn rename(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    caller: Option<Extension<AdminCaller>>,
    body: Bytes,
) -> Response {
    if let Some(refused) = refuse_recovery(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let Ok(asked) = serde_json::from_slice::<RenameBody>(&body) else {
        return error_json(StatusCode::BAD_REQUEST, r#"Send {"name": "…"}."#);
    };
    let store = match live_store(&state).await {
        Ok(store) => store,
        Err(refused) => return refused.reply(),
    };
    let records = match records_of(&store).await {
        Ok(records) => records,
        Err(refused) => return refused.reply(),
    };
    if !records.iter().any(|record| record.id == id) {
        return error_json(StatusCode::NOT_FOUND, NOT_FOUND);
    }
    let name = match libraries::check_name(&asked.name, &records, Some(id)) {
        Ok(name) => name,
        Err(refusal) => return refused_field("name", &refusal.words()),
    };
    match libraries::rename(&store, id, name.clone()).await {
        Ok(true) => {}
        Ok(false) => return error_json(StatusCode::NOT_FOUND, NOT_FOUND),
        Err(error) => {
            return error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("The library database did not answer: {error}."),
            );
        }
    }
    info!(
        "{} renamed library {id} to {name}",
        AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
    );
    let records = libraries::records(&store).await.unwrap_or_default();
    let users = users_of(&state).await;
    let view = records
        .iter()
        .find(|record| record.id == id)
        .map(|record| view_of(&state, record, &users));
    ok(&json!({ "library": view }))
}

/// `DELETE /api/admin/libraries/{id}`: takes the library and its songs out of Octo and out of
/// everyone's access. Files in its folder are never touched. Stars, ratings and play counts on
/// its songs stay saved in each person's data but show nowhere while the songs are in no library;
/// playlists keep their other songs. The music folder and Family members' own libraries are
/// refused.
async fn remove(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<i64>,
    caller: Option<Extension<AdminCaller>>,
) -> Response {
    if let Some(refused) = refuse_recovery(caller.as_ref().map(|Extension(c)| c)) {
        return refused;
    }
    let store = match live_store(&state).await {
        Ok(store) => store,
        Err(refused) => return refused.reply(),
    };
    let records = match records_of(&store).await {
        Ok(records) => records,
        Err(refused) => return refused.reply(),
    };
    let Some(record) = records.iter().find(|record| record.id == id) else {
        return error_json(StatusCode::NOT_FOUND, NOT_FOUND);
    };
    match kind_of(&state, record) {
        (LibraryKind::Main, _) => {
            return error_json(
                StatusCode::CONFLICT,
                "This library is your music folder, so it stays. You can rename it.",
            );
        }
        (LibraryKind::Member, owner) => {
            let who = owner.unwrap_or_else(|| "a Family member".to_string());
            return error_json(
                StatusCode::CONFLICT,
                &format!(
                    "This is {who}'s own library in Family. It goes when {who} is removed on the Family page."
                ),
            );
        }
        (LibraryKind::Added, _) => {}
    }
    let users = users_of(&state).await;
    let people: Vec<String> = users
        .iter()
        .filter(|user| !user.is_admin && user.library_ids.contains(&id))
        .map(|user| user.username.clone())
        .collect();
    if let Err(error) = member_accounts(&state).delete_library(id).await {
        return match error {
            AdminError::Status { status, body } => error_json(
                StatusCode::from_u16(status).unwrap_or(StatusCode::CONFLICT),
                &body,
            ),
            other => error_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("Octo could not remove the library: {other}"),
            ),
        };
    }
    if !state.family_store.members().is_empty()
        && let Err(error) = state.family.library_removed(&state, id).await
    {
        warn!("FAMILY members' libraries were not set after library {id} was removed: {error:?}");
    }
    info!(
        "{} removed library {id} ({}) with {} songs; files left in {}",
        AdminCaller::describe(caller.as_ref().map(|Extension(c)| c)),
        record.name,
        record.songs,
        record.path,
    );
    ok(&json!({
        "removed": { "id": id, "name": record.name, "path": record.path, "songs": record.songs },
        "people": people,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct ScanBody {
    #[serde(default)]
    full: bool,
}

/// `POST /api/admin/libraries/{id}/scan` `{"full": false}`: a whole check of this library now;
/// `full` reads every file again.
async fn scan(State(state): State<AppState>, UrlPath(id): UrlPath<i64>, body: Bytes) -> Response {
    let asked = if body.is_empty() {
        ScanBody::default()
    } else {
        match serde_json::from_slice::<ScanBody>(&body) {
            Ok(asked) => asked,
            Err(_) => {
                return error_json(
                    StatusCode::BAD_REQUEST,
                    r#"Send {"full": false} or {"full": true}."#,
                );
            }
        }
    };
    if let Err(refused) = live_store(&state).await {
        return refused.reply();
    }
    match state.own_library.scan_library(id, asked.full) {
        Ok(true) => return ok(&json!({ "asked": true })),
        Ok(false) => {}
        Err(refusal) => return error_json(refusal.status_code(), &refusal.words()),
    }
    state.own_library.sync_secondary_libraries().await;
    match state.own_library.scan_library(id, asked.full) {
        Ok(true) => ok(&json!({ "asked": true })),
        Ok(false) => error_json(
            StatusCode::CONFLICT,
            "Octo can't read this library's folder right now. Check that the folder is there and mounted, then try again.",
        ),
        Err(refusal) => error_json(refusal.status_code(), &refusal.words()),
    }
}
