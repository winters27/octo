//! The Octo Connect endpoints (`/rest/octoConnect*`): a device's event stream, the list of
//! the person's open devices and places, a device's playback reports, commands to another
//! device and their acknowledgements, moving playback, taking another install's music here,
//! and signing off. Every endpoint answers JSON only, needs `X-Octo-Device-Id`, and reaches
//! only the signed-in person's own devices.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::caller_checks::{SubsonicCall, check_caller, refuse_unless_signed_in, signed_in_user};
use crate::app::AppState;
use crate::http::error::AppResult;
use crate::http::routes::RouteSet;
use crate::services::accounts::{AccountAuthOutcome, extract_bearer_header};
use crate::services::connect::types::{
    AckRequest, CommandRequest, ReportRequest, ResumeRequest, TransferRequest,
};
use crate::services::connect::{AckOutcome, ConnectError, ConnectSession, ResumeOutcome};
use crate::services::family::Sighting;
use crate::services::family::device_registry::detected_device_id;

/// The endpoints, as the middleware lists name them (lowercase).
pub const ENDPOINTS: [&str; 8] = [
    "octoconnectevents",
    "octoconnectdevices",
    "octoconnectstate",
    "octoconnectcommand",
    "octoconnectack",
    "octoconnecttransfer",
    "octoconnectleave",
    "octoconnectresume",
];

/// The largest body a Connect request may carry.
pub const BODY_MAX: usize = 256 * 1024;
const DEVICE_ID_MAX: usize = 128;
const TAB_ID_MAX: usize = 64;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("octoConnectEvents", get(events))
        .subsonic("octoConnectDevices", get(devices).post(devices))
        .subsonic("octoConnectState", post(report_state))
        .subsonic("octoConnectCommand", post(command))
        .subsonic("octoConnectAck", post(ack))
        .subsonic("octoConnectTransfer", post(transfer))
        .subsonic("octoConnectLeave", post(leave))
        .subsonic("octoConnectResume", post(resume))
}

/// `GET /rest/octoConnectEvents`: the device's event stream. The sign-in is checked before
/// the stream opens, so a refused one gets a plain error and no stream.
pub async fn events(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let session = match connect_caller(&state, &call, true).await {
        Ok(session) => session,
        Err(response) => return Ok(response),
    };
    let name = crate::middleware::family_gate::sighting(call.headers(), &call.parameters)
        .name
        .unwrap_or_default();
    match state.connect.open_read(&session, &name).await {
        Ok(subscription) => Ok(event_stream(subscription)),
        Err(refusal) => Ok(failed(&state, 0, refusal.words())),
    }
}

fn event_stream(subscription: crate::services::connect::Subscription) -> Response {
    let mut response = Response::new(Body::from_stream(subscription.into_body_stream()));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    response
}

/// `octoConnectDevices`: every open device and every place of the caller, once.
pub async fn devices(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    drop(call);
    let mut view = state.connect.devices_read(&session.username).await;
    if let Some(map) = view.as_object_mut() {
        map.insert("selfDeviceId".into(), Value::String(session.device_id));
        map.insert("selfBaseDeviceId".into(), Value::String(session.base_device_id));
    }
    Ok(ok(&state, view))
}

/// `octoConnectResume`: takes the music of another of the caller's installs here, from its
/// live device or from where it last stopped.
pub async fn resume(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let request: ResumeRequest = match body_of(&state, &call) {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    Ok(match state.connect.resume(&session, &request).await {
        Ok(outcome) => ok(&state, resume_answer(outcome)),
        Err(error) => refused(&state, error),
    })
}

fn resume_answer(outcome: ResumeOutcome) -> Value {
    match outcome {
        ResumeOutcome::Moved(result) => {
            let mut answer = serde_json::to_value(result).unwrap_or_else(|_| json!({ "ok": false }));
            if let Some(map) = answer.as_object_mut() {
                map.insert("mode".into(), Value::String("moved".into()));
            }
            answer
        }
        ResumeOutcome::Local(action) => json!({ "ok": true, "mode": "local", "action": action }),
        ResumeOutcome::Refused(code) => json!({ "ok": false, "errorCode": code }),
    }
}

/// `octoConnectState`: the device reports its playback.
pub async fn report_state(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let report: ReportRequest = match body_of(&state, &call) {
        Ok(report) => report,
        Err(response) => return Ok(response),
    };
    Ok(match state.connect.publish(&session, report) {
        Ok(revision) => ok(&state, json!({ "ok": true, "revision": revision })),
        Err(error) => refused(&state, error),
    })
}

/// `octoConnectCommand`: an action for another of the caller's devices.
pub async fn command(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let request: CommandRequest = match body_of(&state, &call) {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    Ok(match state.connect.command(&session, &request) {
        Ok(reply) => ok(&state, serde_json::to_value(reply).unwrap_or(Value::Null)),
        Err(error) => refused(&state, error),
    })
}

/// `octoConnectAck`: the device a command went to says how it went, or that a move it was
/// sent is still starting.
pub async fn ack(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let request: AckRequest = match body_of(&state, &call) {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    if !request.progress && request.ok.is_none() {
        return Ok(failed(
            &state,
            10,
            "An answer says ok, or progress while a move is still starting.",
        ));
    }
    let outcome = state.connect.ack(&session, &request);
    Ok(ok(
        &state,
        json!({
            "ok": matches!(outcome, AckOutcome::Relayed | AckOutcome::Progressed),
            "errorCode": outcome.code(),
        }),
    ))
}

/// `octoConnectTransfer`: moves playback to another device, or here.
pub async fn transfer(State(state): State<AppState>, req: Request) -> AppResult {
    let (call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    let request: TransferRequest = match body_of(&state, &call) {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    Ok(match state.connect.transfer(&session, &request).await {
        Ok(result) => ok(&state, serde_json::to_value(result).unwrap_or(Value::Null)),
        Err(error) => refused(&state, error),
    })
}

/// `octoConnectLeave`: the device signs off at once.
pub async fn leave(State(state): State<AppState>, req: Request) -> AppResult {
    let (_call, session) = match signed_in(&state, req).await {
        Ok(found) => found,
        Err(response) => return Ok(response),
    };
    state.connect.leave(&session);
    Ok(ok(&state, json!({ "ok": true })))
}

#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn signed_in(state: &AppState, req: Request) -> Result<(SubsonicCall, ConnectSession), Response> {
    let call = SubsonicCall::read(state, req).await?;
    if call.incoming.body.len() > BODY_MAX {
        return Err(failed(state, 0, crate::http::rest_body::TOO_LARGE));
    }
    let session = connect_caller(state, &call, false).await?;
    Ok((call, session))
}

/// Who is asking, from which device. `fresh` checks the sign-in with Navidrome itself (the
/// event stream, once per connection); otherwise the cached check answers, as every request
/// during playback would otherwise ask Navidrome again.
#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
pub(crate) async fn connect_caller(
    state: &AppState,
    call: &SubsonicCall,
    fresh: bool,
) -> Result<ConnectSession, Response> {
    if !call.format().eq_ignore_ascii_case("json") {
        return Err(failed(
            state,
            10,
            "Octo Connect answers in JSON only: send f=json.",
        ));
    }
    let Some(install) = call
        .header("X-Octo-Device-Id")
        .map(|id| id.trim().to_string())
        .filter(|id| printable(id, DEVICE_ID_MAX))
    else {
        return Err(failed(state, 10, "Required header is missing: X-Octo-Device-Id"));
    };
    let tab = match call
        .header("X-Octo-Connect-Session")
        .map(|id| id.trim().to_string())
    {
        Some(tab) if printable(&tab, TAB_ID_MAX) => Some(tab),
        Some(_) => return Err(failed(state, 10, "X-Octo-Connect-Session is not a valid id.")),
        None => None,
    };
    let (username, api_key_id) = if state.settings.startup_mode().is_octo() {
        octo_account(state, call).await?
    } else {
        (navidrome_account(state, call, fresh).await?, None)
    };
    let username = username.trim().to_ascii_lowercase();
    if username.is_empty() {
        return Err(failed(state, 40, "Wrong username or password"));
    }
    let sighting = Sighting {
        octo_device_id: Some(install),
        ..Default::default()
    };
    let base_device_id = detected_device_id(&username, &sighting);
    let device_id = match tab {
        Some(tab) => tab_device_id(&base_device_id, &tab),
        None => base_device_id.clone(),
    };
    Ok(ConnectSession {
        username,
        device_id,
        base_device_id,
        api_key_id,
    })
}

#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn octo_account(state: &AppState, call: &SubsonicCall) -> Result<(String, Option<String>), Response> {
    let bearer = extract_bearer_header(call.headers());
    let ip = call
        .address
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
    match state
        .accounts
        .authenticate_params(&call.parameters, bearer.as_deref(), ip)
        .await
    {
        AccountAuthOutcome::Accepted(user) => Ok((user.username, user.api_key_id)),
        AccountAuthOutcome::MultipleAuthMechanisms => {
            Err(failed(state, 43, "Multiple authentication mechanisms provided"))
        }
        AccountAuthOutcome::RateLimited(wait) => {
            Err(failed(state, 0, &super::accounts::too_many_passwords(wait)))
        }
        _ => Err(failed(state, 40, "Wrong username or password")),
    }
}

#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn navidrome_account(state: &AppState, call: &SubsonicCall, fresh: bool) -> Result<String, Response> {
    let given = |key: &str| call.param_opt(key).is_some_and(|value| !value.trim().is_empty());
    if given("apiKey") && (given("u") || given("jwt")) {
        return Err(failed(state, 43, "Multiple authentication mechanisms provided"));
    }
    if fresh {
        if let Some(refused) = check_caller(state, call).await {
            return Err(refused);
        }
    } else {
        match refuse_unless_signed_in(state, call, "json").await {
            Ok(None) => {}
            Ok(Some(refused)) => return Err(refused),
            Err(error) => return Err(error.into_response()),
        }
    }
    let mut username = match signed_in_user(state, call).await {
        Ok(username) => username,
        Err(_) => {
            return Err(failed(
                state,
                0,
                "Octo can't reach Navidrome to check who is asking",
            ));
        }
    };
    if username.trim().is_empty()
        && let Some(jwt) = call.param_opt("jwt").filter(|jwt| !jwt.trim().is_empty())
    {
        username = crate::services::family::web_session::unverified_subject(jwt).unwrap_or_default();
    }
    Ok(username)
}

/// A browser tab's own device id: two tabs of one browser are two devices, and neither's
/// closing signs the other off.
pub fn tab_device_id(base_device_id: &str, tab: &str) -> String {
    let digest = Sha256::digest(format!("{base_device_id}\ntab\n{tab}").as_bytes());
    format!("c_{}", &hex::encode(digest)[..20])
}

fn printable(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && text.chars().all(|c| c == ' ' || c.is_ascii_graphic())
}

#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
fn body_of<T: DeserializeOwned>(state: &AppState, call: &SubsonicCall) -> Result<T, Response> {
    serde_json::from_slice(&call.incoming.body)
        .map_err(|error| failed(state, 10, &format!("Octo could not read this request: {error}")))
}

fn ok(state: &AppState, value: Value) -> Response {
    state
        .subsonic_response_builder
        .create_merged_response("json", "octoConnect", &value)
        .into_response()
}

fn failed(state: &AppState, code: i32, message: &str) -> Response {
    state
        .subsonic_response_builder
        .create_error("json", code, message)
        .into_response()
}

fn refused(state: &AppState, error: ConnectError) -> Response {
    match error {
        ConnectError::BadAction(_) | ConnectError::BadCommandId => failed(state, 10, error.words()),
        ConnectError::NotConnected | ConnectError::RateLimited => ok(
            state,
            json!({ "ok": false, "errorCode": error.code(), "message": error.words() }),
        ),
    }
}
