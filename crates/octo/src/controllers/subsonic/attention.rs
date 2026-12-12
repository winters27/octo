//! `getAttention` and `attentionAction`: the Needs attention list and its fixes, for admins of a
//! server that runs its own library. JSON only; every refusal carries an `octoCode`.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use octo_subsonic::SubsonicReply;
use octo_subsonic::subsonic_response_builder::SUBSONIC_VERSION;
use serde_json::{Map, Value, json};

use super::accounts::{
    OCTO_SUBSONIC_SERVER_VERSION, OCTO_SUBSONIC_TYPE, authenticate_octo_call, subsonic_err, subsonic_ok,
};
use super::action_helpers::SubsonicCall;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::accounts::Principal;
use crate::services::manage::attention::app_host::AppHost;
use crate::services::manage::attention::host::{Caller, Done};
use crate::services::manage::attention::hub::{ActAsk, Page, TrashPage};
use crate::services::manage::attention::{PAGE_DEFAULT, Refusal, TRASH, canonical_kind, octo_codes, words};
use crate::services::own_library::service::REQUEST_OPEN_WAIT;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("getAttention", get(get_attention).post(get_attention))
        .subsonic("attentionAction", post(attention_action))
}

const NOT_OCTO: &str = "This needs Octo to run its own library";
const NOT_ADMIN: &str = "Only an admin can change the library.";
const JSON_ONLY: &str = "Ask for this with f=json.";
const MISSING: &str = "Required parameter is missing";

fn is_json(call: &SubsonicCall) -> bool {
    call.format.eq_ignore_ascii_case("json")
}

/// A refusal in the caller's format: JSON with `octoCode`, otherwise the plain Subsonic error.
fn fail(call: &SubsonicCall, refusal: &Refusal) -> Response {
    if !is_json(call) {
        return subsonic_err(call, i32::try_from(refusal.code).unwrap_or(0), &refusal.words);
    }
    SubsonicReply::json(&failed_json(refusal)).into_response()
}

pub(crate) fn failed_json(refusal: &Refusal) -> Value {
    json!({
        "subsonic-response": {
            "status": "failed",
            "version": SUBSONIC_VERSION,
            "type": OCTO_SUBSONIC_TYPE,
            "serverVersion": OCTO_SUBSONIC_SERVER_VERSION,
            "openSubsonic": true,
            "error": {
                "code": refusal.code,
                "message": refusal.words,
                "octoCode": refusal.octo_code,
            },
        }
    })
}

/// The call, once the server runs its own library, the caller asked for JSON, signed in and is
/// an admin; otherwise the refusal to send.
#[allow(
    clippy::result_large_err,
    reason = "the error is the answer itself, sent at once"
)]
async fn admin_call(state: &AppState, req: Request) -> Result<(SubsonicCall, Caller), Response> {
    let call = SubsonicCall::read(state, req).await?;
    if !state.settings.startup_mode().is_octo() {
        let refusal = Refusal {
            code: 0,
            octo_code: octo_codes::NOT_OCTO,
            words: NOT_OCTO.to_string(),
        };
        return Err(fail(&call, &refusal));
    }
    if !is_json(&call) {
        return Err(fail(&call, &Refusal::bad(JSON_ONLY)));
    }
    let principal = authenticate_octo_call(state, &call)
        .await
        .map_err(|reply| *reply)?;
    let username = match &principal {
        Principal::User(user) => {
            if !state.accounts.is_active_admin(&user.username).await {
                let refusal = Refusal {
                    code: 50,
                    octo_code: octo_codes::NOT_ADMIN,
                    words: NOT_ADMIN.to_string(),
                };
                return Err(fail(&call, &refusal));
            }
            user.username.clone()
        }
        Principal::System => "octo".to_string(),
    };
    state.own_library.wait_while_opening(REQUEST_OPEN_WAIT).await;
    Ok((call, Caller { username, principal }))
}

fn param<'a>(call: &'a SubsonicCall, name: &str) -> Option<&'a str> {
    call.param(name).map(str::trim).filter(|value| !value.is_empty())
}

async fn get_attention(State(state): State<AppState>, req: Request) -> Response {
    let (call, _caller) = match admin_call(&state, req).await {
        Ok(admitted) => admitted,
        Err(refused) => return refused,
    };
    let size = param(&call, "size")
        .and_then(|size| size.parse::<usize>().ok())
        .unwrap_or(PAGE_DEFAULT);
    let cursor = param(&call, "cursor");
    let host = AppHost::new(state.clone());
    let answer = match param(&call, "kind") {
        Some(TRASH) => state
            .attention
            .trash_page(&host, cursor, size)
            .await
            .map(|page| trash_json(&page)),
        Some(name) => match canonical_kind(name) {
            Some(kind) => state
                .attention
                .list(&host, Some(kind), cursor, size)
                .await
                .map(|page| page_json(&page)),
            None => Err(Refusal::bad(words::UNKNOWN_KIND)),
        },
        None => state
            .attention
            .list(&host, None, cursor, size)
            .await
            .map(|page| page_json(&page)),
    };
    match answer {
        Ok(value) => subsonic_ok(&call, Some(("attention", value)), None),
        Err(refusal) => fail(&call, &refusal),
    }
}

async fn attention_action(State(state): State<AppState>, req: Request) -> Response {
    let (call, caller) = match admin_call(&state, req).await {
        Ok(admitted) => admitted,
        Err(refused) => return refused,
    };
    let (Some(kind), Some(key), Some(action)) =
        (param(&call, "kind"), param(&call, "key"), param(&call, "action"))
    else {
        return fail(&call, &Refusal::bad(MISSING));
    };
    let ask = ActAsk {
        kind: kind.to_string(),
        key: key.to_string(),
        action: action.to_string(),
        check: param(&call, "check").unwrap_or_default().to_string(),
        keep: param(&call, "keep").unwrap_or_default().to_string(),
        count: param(&call, "count").and_then(|count| count.parse::<usize>().ok()),
        ids: call
            .incoming
            .parameter_values("ids")
            .into_iter()
            .map(|id| id.trim().to_string())
            .collect(),
    };
    // Spawned so a closed tab never stops a fix half way.
    let worker = state.clone();
    let done = tokio::spawn(async move {
        let host = AppHost::new(worker.clone());
        worker.attention.act(&host, ask, caller).await
    })
    .await;
    match done {
        Ok(Ok(done)) => subsonic_ok(&call, Some(("attentionAction", done_json(&done))), None),
        Ok(Err(refusal)) => fail(&call, &refusal),
        Err(_) => fail(&call, &Refusal::failed(words::TRY_AGAIN)),
    }
}

/// How a fix went: `state` says whether it is finished; a Find lyrics batch adds its counts.
pub(crate) fn done_json(done: &Done) -> Value {
    let mut value = json!({
        "done": true,
        "runId": done.run_id,
        "words": done.words,
        "state": done.state,
    });
    if let (Some((found, looked)), Some(map)) = (done.counts, value.as_object_mut()) {
        map.insert("found".to_string(), json!(found));
        map.insert("looked".to_string(), json!(looked));
    }
    value
}

fn counts_json(counts: &[(&'static str, usize)], trash: usize) -> Value {
    let mut map = Map::new();
    for (kind, count) in counts {
        map.insert((*kind).to_string(), json!(count));
    }
    map.insert(TRASH.to_string(), json!(trash));
    Value::Object(map)
}

pub(crate) fn page_json(page: &Page) -> Value {
    json!({
        "counts": counts_json(&page.counts, page.trash),
        "total": page.total,
        "items": page.items,
        "next": page.next,
        "capped": page.capped,
    })
}

pub(crate) fn trash_json(page: &TrashPage) -> Value {
    json!({
        "counts": counts_json(&page.counts, page.run_count + page.app_count + page.pool_count),
        "total": page.total,
        "trash": {
            "rows": page.rows,
            "next": page.next,
            "runCount": page.run_count,
            "appCount": page.app_count,
            "poolCount": page.pool_count,
        },
    })
}

#[cfg(test)]
#[path = "attention_tests.rs"]
mod tests;
