//! `manageStage`: one part of a large selection, held until the action that uses it.

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use serde_json::json;

use super::common::ManageCall;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::manage::errors::ManageError;
use crate::services::manage::selection::{Params, read_number, read_stamps};
use crate::services::manage::stage::{MAX_PARTS, StagePart};

pub(super) fn routes() -> RouteSet {
    RouteSet::new().subsonic("manageStage", get(manage_stage).post(manage_stage))
}

fn read_part(call: &ManageCall) -> Result<StagePart, ManageError> {
    let run_id = call.one("runId").ok_or_else(ManageError::missing)?;
    let part = read_number(call, "part", 1, u64::from(MAX_PARTS))?.ok_or_else(ManageError::missing)?;
    let parts = read_number(call, "parts", 1, u64::from(MAX_PARTS))?.ok_or_else(ManageError::missing)?;
    let stamps = call
        .one("stamps")
        .as_deref()
        .map(read_stamps)
        .transpose()?
        .unwrap_or_default();
    Ok(StagePart {
        run_id,
        part: u32::try_from(part).unwrap_or(u32::MAX),
        parts: u32::try_from(parts).unwrap_or(u32::MAX),
        ids: call.many("ids"),
        exclude: call.many("excludeIds"),
        stamps,
        rules: call.one("rules"),
    })
}

pub async fn manage_stage(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::open(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let staged = match read_part(&call) {
        Ok(part) => call.service.stage_part(&call.username, part).await,
        Err(error) => Err(error),
    };
    match staged {
        Ok(ack) => call.ok(
            "manageStage",
            json!({ "runId": ack.run_id, "have": ack.have, "parts": ack.parts }),
        ),
        Err(error) => call.err(&error),
    }
}
