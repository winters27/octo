use axum::extract::{Request, State};
use axum::response::IntoResponse;
use axum::routing::get;

use super::caller_checks::{SubsonicCall, check_caller, is_true, listener_name};
use super::extensions::{is_caller_admin, verified_admin};
use crate::app::AppState;
use crate::http::error::AppResult;
use crate::http::routes::RouteSet;
use crate::services::family::{FamilyCaller, family_caller};
use crate::services::gate::Unlocked;
use crate::services::library::{
    FixIssue, SongFixAction, SongFixCaller, StartFixRequest, WrongVersionKind,
};

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic(
            "getSongFixOptions",
            get(get_song_fix_options).post(get_song_fix_options),
        )
        .subsonic("fixSong", get(fix_song).post(fix_song))
        .subsonic(
            "getSongFixStatus",
            get(get_song_fix_status).post(get_song_fix_status),
        )
}

async fn resolve_caller(
    state: &AppState,
    call: &SubsonicCall,
    family: Option<FamilyCaller>,
) -> SongFixCaller {
    let username = match family.as_ref().filter(|c| !c.user.trim().is_empty()) {
        Some(c) => c.user.clone(),
        None => listener_name(state, call).await,
    };
    let managed = family.as_ref().is_some_and(|c| c.managed);
    let (is_admin, octo_manage_offered) = if managed {
        (false, false)
    } else if state.settings.startup_mode().is_octo() {
        let admin = verified_admin(state, call).await;
        (admin, admin)
    } else {
        let admin = is_caller_admin(call, &username).await;
        (admin, false)
    };
    SongFixCaller {
        username,
        is_admin,
        family,
        octo_manage_offered,
    }
}

pub async fn get_song_fix_options(
    State(state): State<AppState>,
    mut unlocked: Unlocked,
    req: Request,
) -> AppResult {
    let family = family_caller(req.extensions()).cloned();
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    if let Some(refused) = check_caller(&state, &call).await {
        return Ok(refused);
    }
    let format = call.format();
    let builder = &state.subsonic_response_builder;
    let id = call.param("id").trim().to_string();
    if id.is_empty() {
        return Ok(builder
            .create_error(&format, 10, "Required parameter is missing: id")
            .into_response());
    }
    let caller = resolve_caller(&state, &call, family).await;
    let options = state
        .song_fix
        .get_options(&mut unlocked, &id, &caller)
        .await;
    Ok(builder
        .create_song_fix_options_response(&format, &options)
        .into_response())
}

pub async fn fix_song(
    State(state): State<AppState>,
    mut unlocked: Unlocked,
    req: Request,
) -> AppResult {
    let family = family_caller(req.extensions()).cloned();
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    if let Some(refused) = check_caller(&state, &call).await {
        return Ok(refused);
    }
    let format = call.format();
    let builder = &state.subsonic_response_builder;
    let id = call.param("id").trim().to_string();
    if id.is_empty() {
        return Ok(builder
            .create_error(&format, 10, "Required parameter is missing: id")
            .into_response());
    }
    let action_raw = call.param("action").trim();
    if action_raw.is_empty() {
        return Ok(builder
            .create_error(&format, 10, "Required parameter is missing: action")
            .into_response());
    }
    let Some(action) = SongFixAction::parse(action_raw) else {
        return Ok(builder
            .create_error(
                &format,
                10,
                "Unknown action. Choose putBack, replace, or requestFix.",
            )
            .into_response());
    };
    let issue = match call.param_opt("issue").map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match FixIssue::parse(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return Ok(builder
                    .create_error(
                        &format,
                        10,
                        "Unknown issue. Choose instrumental, wrongVersion, or qualityGlitch.",
                    )
                    .into_response());
            }
        },
        None => None,
    };
    let mismatch = match call
        .param_opt("mismatch")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match WrongVersionKind::parse(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return Ok(builder
                    .create_error(
                        &format,
                        10,
                        "Unknown mismatch. Choose clean, liveOrAcoustic, remixOrSpeed, or differentSong.",
                    )
                    .into_response());
            }
        },
        None => None,
    };
    let manual_pick = call.param_opt("manualPick").is_some_and(is_true);
    let note = call
        .param_opt("note")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let caller = resolve_caller(&state, &call, family).await;
    let request = StartFixRequest {
        song_id: id,
        action,
        issue,
        mismatch,
        manual_pick,
        note,
    };
    match state.song_fix.start_fix(&mut unlocked, request, &caller).await {
        Ok(snapshot) => Ok(builder
            .create_song_fix_response(&format, &snapshot)
            .into_response()),
        Err(err) => Ok(builder
            .create_error(&format, err.code, &err.message)
            .into_response()),
    }
}

pub async fn get_song_fix_status(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    if let Some(refused) = check_caller(&state, &call).await {
        return Ok(refused);
    }
    let format = call.format();
    let builder = &state.subsonic_response_builder;
    let fix_id = call
        .param_opt("fixId")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let song_id = call
        .param_opt("id")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if fix_id.is_none() && song_id.is_none() {
        return Ok(builder
            .create_error(&format, 10, "Required parameter is missing: fixId or id")
            .into_response());
    }
    match state.song_fix.status(fix_id, song_id) {
        Some(snapshot) => Ok(builder
            .create_song_fix_response(&format, &snapshot)
            .into_response()),
        None => Ok(builder
            .create_error(&format, 70, "Fix not found")
            .into_response()),
    }
}
