//! octoWanted v1: each person's Wanted list (hearts on their way, what failed, release requests and
//! watched artists), watching artists through MusicBrainz, "Get it when it's out", Cancel and Retry,
//! and an admin giving a former name's rows to a current account. Every action checks the caller's
//! sign-in, answers JSON, and answers the caller's Wanted as it is after the change. Admins may ask
//! for everyone's with `everyone=true`.

use std::future::Future;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use octo_core::common::dotnet::{eq_ignore_case, is_blank};
use serde_json::{Value, json};

use super::caller_checks::{SubsonicCall, check_caller, listener_name};
use crate::app::AppState;
use crate::http::error::SUBSONIC_VERSION;
use crate::http::routes::RouteSet;
use crate::services::manage::wanted::{Wanted, WantedError};
use crate::services::manage::wanted_live::{RelaySearch, octo_mode, wanted_for};
use crate::services::outside_music::outside_saves;

pub const ACTIONS: [&str; 8] = [
    "getWanted",
    "findArtistForWatch",
    "watchArtist",
    "unwatchArtist",
    "requestRelease",
    "cancelRequest",
    "retryWanted",
    "moveWanted",
];
pub const EVERYONE_REFUSED: &str = "Only an admin can see everyone's Wanted items.";
pub const OTHERS_REFUSED: &str = "Only an admin can retry someone else's item.";
pub const MOVE_REFUSED: &str = "Only an admin can give someone's Wanted items to another account.";
pub const UNKNOWN_CALLER: &str =
    "Octo could not tell who is asking; sign in with a username or a valid API key.";

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("getWanted", get(get_wanted).post(get_wanted))
        .subsonic(
            "findArtistForWatch",
            get(find_artist_for_watch).post(find_artist_for_watch),
        )
        .subsonic("watchArtist", get(watch_artist).post(watch_artist))
        .subsonic("unwatchArtist", get(unwatch_artist).post(unwatch_artist))
        .subsonic("requestRelease", get(request_release).post(request_release))
        .subsonic("cancelRequest", get(cancel_request).post(cancel_request))
        .subsonic("retryWanted", get(retry_wanted).post(retry_wanted))
        .subsonic("moveWanted", post(move_wanted))
}

fn error(state: &AppState, code: i32, message: &str) -> Response {
    state
        .subsonic_response_builder
        .create_error("json", code, message)
        .into_response()
}

fn wanted_error(state: &AppState, failure: &WantedError) -> Response {
    error(state, failure.code(), &failure.to_string())
}

fn answer(state: &AppState, key: &str, value: Value) -> Response {
    state
        .subsonic_response_builder
        .create_json_response(json!({
            "status": "ok",
            "version": SUBSONIC_VERSION,
            "type": "octo",
            "openSubsonic": true,
            key: value,
        }))
        .into_response()
}

fn missing(state: &AppState, name: &str) -> Response {
    error(state, 10, &format!("Required parameter is missing: {name}"))
}

/// Error 50 with the outside music words while this server does not save songs found online:
/// asking for a release, Get it automatically and Retry would only wait for a save that never
/// comes.
fn saves_refused(state: &AppState) -> Option<Response> {
    outside_saves(&state.settings.current())
        .err()
        .map(|refused| error(state, 50, refused.words()))
}

/// `true` only for the word true, any case.
pub fn flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| eq_ignore_case(v.trim(), "true"))
}

/// The `key` values as sent (repeated), trimmed, blanks and repeats left out.
pub fn keys_of(values: Vec<String>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for key in values.into_iter().map(|k| k.trim().to_string()) {
        if !key.is_empty() && !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Whether the answer lists everyone's items: only when asked, and only for an admin.
pub fn scope(asked: bool, admin: bool) -> Result<bool, (i32, &'static str)> {
    match (asked, admin) {
        (true, false) => Err((50, EVERYONE_REFUSED)),
        (asked, _) => Ok(asked),
    }
}

/// The signed-in caller.
struct Caller {
    user: String,
    admin: bool,
    everyone: bool,
}

#[allow(clippy::result_large_err)] // the error is the answer itself, sent at once
async fn caller(state: &AppState, call: &SubsonicCall) -> Result<Caller, Response> {
    if let Some(refused) = check_caller(state, call).await {
        return Err(refused);
    }
    let user = listener_name(state, call).await.trim().to_string();
    if is_blank(&user) {
        return Err(error(state, 0, UNKNOWN_CALLER));
    }
    let admin = if octo_mode(state) {
        state.accounts.is_active_admin(&user).await
    } else {
        let role = super::extensions::caller_admin(call, &user).await;
        role.known && role.admin
    };
    let everyone =
        scope(flag(call.param_opt("everyone")), admin).map_err(|(code, words)| error(state, code, words))?;
    Ok(Caller {
        user,
        admin,
        everyone,
    })
}

/// Runs a change in its own task, so a caller that goes away never stops it half way.
async fn detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, WantedError>> + Send + 'static,
) -> Result<T, WantedError> {
    tokio::spawn(work).await.unwrap_or(Err(WantedError::Store))
}

/// The caller's Wanted after `done`, or `done`'s refusal.
async fn respond<T>(state: &AppState, who: &Caller, done: Result<T, WantedError>) -> Response {
    if let Err(failure) = done {
        return wanted_error(state, &failure);
    }
    match wanted_for(state).view(&who.user, who.everyone, who.admin).await {
        Ok(doc) => answer(state, "wanted", doc),
        Err(failure) => wanted_error(state, &failure),
    }
}

macro_rules! signed_in {
    ($state:expr, $req:expr) => {{
        let call = match SubsonicCall::read(&$state, $req).await {
            Ok(call) => call,
            Err(response) => return response,
        };
        match caller(&$state, &call).await {
            Ok(who) => (call, who),
            Err(refused) => return refused,
        }
    }};
}

/// Wanted for a change the caller asked for themselves. In Navidrome mode, when only the person's
/// own sign-in can say whether an album is here, their own requests are asked once with this
/// call's sign-in (within `PERSON_WAIT`): found settles "here" with nothing downloaded, not found
/// downloads at once, no answer holds the request for their next call.
fn wanted_as_caller(state: &AppState, call: &SubsonicCall, who: &Caller) -> Arc<Wanted> {
    let wanted = wanted_for(state);
    if octo_mode(state) {
        return wanted;
    }
    match RelaySearch::of_call(&who.user, call.proxy.clone(), &call.parameters) {
        Some(search) => wanted.as_person(Arc::new(search)),
        None => wanted,
    }
}

/// octoWanted v1: the caller's Wanted, or everyone's (`everyone=true`, admins). Requests held for
/// the person's own sign-in settle after any of their signed-in calls (`serve_context`), never
/// inside this one.
pub async fn get_wanted(State(state): State<AppState>, req: Request) -> Response {
    let (_call, who) = signed_in!(state, req);
    respond(&state, &who, Ok(())).await
}

/// octoWanted v1 (POST, admins): gives every Wanted row of `from`, a name that is no longer an
/// account, to the current account `to`; a request both have becomes one with the older since.
pub async fn move_wanted(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    if !who.admin {
        return error(&state, 50, MOVE_REFUSED);
    }
    let from = call.param("from").trim().to_string();
    if from.is_empty() {
        return missing(&state, "from");
    }
    let to = call.param("to").trim().to_string();
    if to.is_empty() {
        return missing(&state, "to");
    }
    let wanted = wanted_for(&state);
    let done = detached(async move { wanted.move_user(&from, &to).await }).await;
    respond(&state, &who, done).await
}

/// octoWanted v1: MusicBrainz artists named like `query`, for the watch picker.
pub async fn find_artist_for_watch(State(state): State<AppState>, req: Request) -> Response {
    let (call, _who) = signed_in!(state, req);
    let query = call.param("query").trim().to_string();
    if query.is_empty() {
        return missing(&state, "query");
    }
    match wanted_for(&state).find_artists(&query).await {
        Ok(found) => answer(&state, "wantedArtists", found),
        Err(failure) => wanted_error(&state, &failure),
    }
}

/// octoWanted v1: watches an artist (`mbid`), or changes its name or Get it automatically.
pub async fn watch_artist(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    let mbid = call.param("mbid").trim().to_string();
    if mbid.is_empty() {
        return missing(&state, "mbid");
    }
    let name = call.param_opt("name").map(str::to_string);
    let auto_get = flag(call.param_opt("autoGet"));
    if auto_get && let Some(refused) = saves_refused(&state) {
        return refused;
    }
    let (wanted, user) = (wanted_as_caller(&state, &call, &who), who.user.clone());
    let done = detached(async move { wanted.watch(&user, &mbid, name.as_deref(), auto_get).await }).await;
    respond(&state, &who, done).await
}

/// octoWanted v1: stops watching `mbid`; automatic requests that have not started go too.
pub async fn unwatch_artist(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    let mbid = call.param("mbid").trim().to_string();
    if mbid.is_empty() {
        return missing(&state, "mbid");
    }
    let (wanted, user) = (wanted_for(&state), who.user.clone());
    let done = detached(async move { wanted.unwatch(&user, &mbid).await }).await;
    respond(&state, &who, done).await
}

/// octoWanted v1: "Get it when it's out" for the release group `rgMbid`.
pub async fn request_release(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    let rg = call.param("rgMbid").trim().to_string();
    if rg.is_empty() {
        return missing(&state, "rgMbid");
    }
    if let Some(refused) = saves_refused(&state) {
        return refused;
    }
    let (wanted, user) = (wanted_as_caller(&state, &call, &who), who.user.clone());
    let done = detached(async move { wanted.request_release(&user, &rg).await }).await;
    respond(&state, &who, done).await
}

/// octoWanted v1: removes the caller's request for `rgMbid`, withdrawing only its own download
/// or Family request.
pub async fn cancel_request(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    let rg = call.param("rgMbid").trim().to_string();
    if rg.is_empty() {
        return missing(&state, "rgMbid");
    }
    let (wanted, user) = (wanted_for(&state), who.user.clone());
    let done = detached(async move { wanted.cancel(&user, &rg).await }).await;
    respond(&state, &who, done).await
}

/// octoWanted v1: Retry for each `key` (`acq:`, `imp:` or `rel:`), as the caller, or as `user`
/// for an admin.
pub async fn retry_wanted(State(state): State<AppState>, req: Request) -> Response {
    let (call, who) = signed_in!(state, req);
    let keys = keys_of(call.incoming.parameter_values("key"));
    if keys.is_empty() {
        return missing(&state, "key");
    }
    let owner = call
        .param_opt("user")
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(who.user.as_str())
        .to_string();
    if !owner.eq_ignore_ascii_case(&who.user) && !who.admin {
        return error(&state, 50, OTHERS_REFUSED);
    }
    if let Some(refused) = saves_refused(&state) {
        return refused;
    }
    // The caller's sign-in only ever answers for the caller's own requests (`here_answer`).
    let wanted = wanted_as_caller(&state, &call, &who);
    let done = detached(async move { wanted.retry(&owner, &keys).await }).await;
    respond(&state, &who, done).await
}
