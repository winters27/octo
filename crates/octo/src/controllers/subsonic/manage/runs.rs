//! The run actions: `manageEdit`, `manageRemove`, `getManageRun`, `getManageRuns`, `manageUndo`,
//! `manageFinish`, `manageCancel` and `manageKeep`. All are for admins in Octo mode.

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::common::ManageCall;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::manage::errors::{ManageError, octo_code};
use crate::services::manage::runs::words;
use crate::services::manage::selection::{Params, Selection};

pub(crate) fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("manageEdit", post(manage_edit))
        .subsonic("manageRemove", post(manage_remove))
        .subsonic("getManageRun", get(get_manage_run).post(get_manage_run))
        .subsonic("getManageRuns", get(get_manage_runs).post(get_manage_runs))
        .subsonic("manageUndo", post(manage_undo))
        .subsonic("manageFinish", post(manage_finish))
        .subsonic("manageCancel", post(manage_cancel))
        .subsonic("manageKeep", post(manage_keep))
}

fn required(call: &ManageCall, name: &str) -> Result<String, ManageError> {
    call.one(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(ManageError::missing)
}

/// Every `item` the call names, as `edit_file` keys; None when it names none.
fn items(call: &ManageCall) -> Result<Option<Vec<i64>>, ManageError> {
    let values: Vec<String> = call
        .many("item")
        .into_iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    if values.is_empty() {
        return Ok(None);
    }
    values
        .iter()
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|_| ManageError::new(10, octo_code::BAD_PARAM, words::ITEM_NUMBER))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn run_answer(call: &ManageCall, answer: Result<Value, ManageError>) -> Response {
    match answer {
        Ok(value) => call.ok("manageRun", value),
        Err(error) => call.err(&error),
    }
}

pub async fn manage_edit(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let viewer = call.viewer()?;
        let selection = Selection::read(&call)?;
        let text = required(&call, "set")?;
        let set: Value = serde_json::from_str(&text)
            .map_err(|_| ManageError::new(10, octo_code::SET_INVALID, words::SET_UNREADABLE))?;
        let run = call
            .service
            .start_edit(&viewer, &call.username, selection, &set)
            .await?;
        Ok(json!({ "runId": run }))
    }
    .await;
    run_answer(&call, answer)
}

pub async fn manage_remove(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let viewer = call.viewer()?;
        let selection = Selection::read(&call)?;
        let run = call
            .service
            .start_remove(&viewer, &call.username, selection)
            .await?;
        Ok(json!({ "runId": run }))
    }
    .await;
    run_answer(&call, answer)
}

pub async fn get_manage_run(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let run = required(&call, "runId")?;
        let view = call.service.engine.view(&run).await?;
        Ok(serde_json::to_value(view).unwrap_or_default())
    }
    .await;
    run_answer(&call, answer)
}

pub async fn get_manage_runs(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    match call.service.engine.list().await {
        Ok(list) => call.ok("manageRuns", serde_json::to_value(list).unwrap_or_default()),
        Err(error) => call.err(&error),
    }
}

pub async fn manage_undo(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let target = required(&call, "runId")?;
        let only = items(&call)?;
        let put_back = if call.service.is_art_run(&target).await? {
            crate::services::manage::runs::PutBack {
                run: call.service.undo_art(&call.username, &target).await?,
                words: None,
            }
        } else {
            call.service
                .engine
                .undo_counted(&target, only, &call.username)
                .await?
        };
        Ok(put_back_answer(put_back))
    }
    .await;
    run_answer(&call, answer)
}

/// `{runId}`, plus `words` naming how many items could not be put back because their saved copy
/// is gone, when any could not.
fn put_back_answer(put_back: crate::services::manage::runs::PutBack) -> Value {
    let mut answer = json!({ "runId": put_back.run });
    if let Some(words) = put_back.words {
        answer["words"] = json!(words);
    }
    answer
}

pub async fn manage_finish(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let run = required(&call, "runId")?;
        if call.service.is_art_run(&run).await? {
            call.service.finish_art(&run).await?;
        } else {
            call.service.engine.finish(&run).await?;
        }
        Ok(json!({ "runId": run }))
    }
    .await;
    run_answer(&call, answer)
}

pub async fn manage_cancel(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let run = required(&call, "runId")?;
        let unchanged = call.service.engine.cancel(&run).await?;
        Ok(json!({ "runId": run, "unchanged": unchanged }))
    }
    .await;
    run_answer(&call, answer)
}

pub async fn manage_keep(State(state): State<AppState>, req: Request) -> Response {
    let call = match ManageCall::admin(&state, req).await {
        Ok(call) => call,
        Err(refused) => return refused,
    };
    let answer: Result<Value, ManageError> = async {
        let run = required(&call, "runId")?;
        call.service.engine.keep(&run).await?;
        Ok(json!({ "runId": run, "state": "partial" }))
    }
    .await;
    run_answer(&call, answer)
}

#[cfg(test)]
mod put_back_answer_tests {
    use serde_json::json;

    use super::put_back_answer;
    use crate::services::manage::runs::{PutBack, words};

    #[test]
    fn a_partial_put_back_answers_its_run_and_the_gone_line() {
        let partial = PutBack {
            run: "w-run-7".into(),
            words: Some(words::not_put_back(2)),
        };
        assert_eq!(
            put_back_answer(partial),
            json!({ "runId": "w-run-7", "words": "2 could not be put back because their saved copy is gone." })
        );
        let whole = PutBack {
            run: "w-run-8".into(),
            words: None,
        };
        assert_eq!(
            put_back_answer(whole),
            json!({ "runId": "w-run-8" }),
            "no words when every item came back"
        );
    }
}
