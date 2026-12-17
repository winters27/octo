//! octoImports v1, the import page for the Octo apps, the same lists and trickle the dashboard
//! shows, for whoever the app signed in as. Every call checks the caller's sign-in with Navidrome
//! first, as getUpgrades does, and answers JSON. Version 2 adds getImportServices (where to
//! export a library to a file), importFile and importText. Version 3 adds importAction
//! streamAll and fetchAll, getImports `totals`, getImport `songId`, and `listIds` and
//! `etaHours` in answers.

use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use octo_core::common::dotnet::{eq_ignore_case, is_blank, to_lower_invariant};
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use octo_subsonic::subsonic_response_builder::SubsonicReply;
use serde_json::{Value, json};
use tracing::info;

use super::caller_checks::{SubsonicCall, is_successful_subsonic_response, listener_name};
use crate::app::AppState;
use crate::controllers::admin::imports::app_error;
use crate::http::body_budget::{self, Unread};
use crate::http::error::{AppError, AppResult, SUBSONIC_VERSION};
use crate::http::routes::RouteSet;
use crate::middleware::language::{RequestLanguage, with_content_language};
use crate::services::imports::ImportActionResult;
use crate::services::imports::import_file_reader::ImportFileReader;

pub fn routes() -> RouteSet {
    RouteSet::new()
        .subsonic("getImports", get(get_imports).post(get_imports))
        .subsonic("getImport", get(get_import).post(get_import))
        .subsonic("importAction", get(import_action).post(import_action))
        .subsonic(
            "getImportServices",
            get(get_import_services).post(get_import_services),
        )
        .subsonic("importText", get(import_text).post(import_text))
        .subsonic(
            "importFile",
            post(import_file).layer(DefaultBodyLimit::max(IMPORT_FILE_BODY)),
        )
}

/// The largest `importFile` body: the file reader's own limit, and room for the form around it.
const IMPORT_FILE_BODY: usize = ImportFileReader::MAX_BYTES as usize + 64 * 1024;

/// `OctoAnswer`: an ok envelope of Octo's own, always JSON.
fn octo_answer(state: &AppState, key: &str, value: Value) -> SubsonicReply {
    state.subsonic_response_builder.create_json_response(json!({
        "status": "ok",
        "version": SUBSONIC_VERSION,
        "type": "octo",
        "openSubsonic": true,
        key: value,
    }))
}

/// [`octo_answer`] whose words are in `lang`: it says so in `Content-Language`.
fn octo_answer_in(state: &AppState, lang: Lang, key: &str, value: Value) -> Response {
    with_content_language(octo_answer(state, key, value).into_response(), lang)
}

fn error(state: &AppState, code: i32, message: &str) -> Response {
    state
        .subsonic_response_builder
        .create_error("json", code, message)
        .into_response()
}

/// An error whose message is Octo's own words, in `lang`.
fn refused(state: &AppState, lang: Lang, code: i32, words: Words) -> Response {
    with_content_language(error(state, code, &words.render(lang)), lang)
}

/// The language the app asked in.
fn lang_of(call: &SubsonicCall) -> Lang {
    call.language.lang
}

/// The caller's username once Navidrome accepts their sign-in, or the error to answer with.
#[allow(clippy::result_large_err)] // the error is the answer itself, sent at once
async fn caller(state: &AppState, call: &SubsonicCall) -> Result<String, Response> {
    let lang = lang_of(call);
    let mut auth = call.parameters.clone();
    auth.insert("f".into(), "json".into());
    let Some(check) = call.proxy.relay_safe("rest/ping", &auth).await else {
        return Err(refused(
            state,
            lang,
            0,
            Words::new(key!("imports.app.navidrome_unreachable")),
        ));
    };
    if !is_successful_subsonic_response(&check.body, "json") {
        return Err(error(state, 40, "Wrong username or password"));
    }
    // Lists belong to someone: `u`, else the API key's owner.
    let user = listener_name(state, call).await;
    if is_blank(&user) {
        return Err(refused(
            state,
            lang,
            0,
            Words::new(key!("imports.app.who_is_asking")),
        ));
    }
    Ok(user.trim().to_string())
}

fn to_value(value: &impl serde::Serialize) -> AppResult<Value> {
    serde_json::to_value(value).map_err(|e| AppError::Internal(e.into()))
}

pub async fn get_imports(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let user = match caller(&state, &call).await {
        Ok(user) => user,
        Err(refused) => return Ok(refused),
    };
    let lang = lang_of(&call);
    let overview = to_value(&state.imports.overview(&user, lang))?;
    Ok(octo_answer_in(&state, lang, "imports", overview))
}

pub async fn get_import(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let user = match caller(&state, &call).await {
        Ok(user) => user,
        Err(refused) => return Ok(refused),
    };
    let id = call.param("id").trim().to_string();
    if id.is_empty() {
        return Ok(error(&state, 10, "Required parameter is missing: id"));
    }
    let lang = lang_of(&call);
    Ok(match state.imports.detail(&user, &id, lang) {
        Some(detail) => octo_answer_in(&state, lang, "import", to_value(&detail)?),
        None => refused(&state, lang, 70, Words::new(key!("imports.no_such_list"))),
    })
}

/// Where the caller can bring their music from (octoImports 2).
pub async fn get_import_services(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    if let Err(refused) = caller(&state, &call).await {
        return Ok(refused);
    }
    let lang = lang_of(&call);
    let services = to_value(&state.imports.services(lang))?;
    Ok(octo_answer_in(&state, lang, "importServices", services))
}

/// A pasted list, one song a line (octoImports 2): `text`, and `name`, "Pasted list" when not
/// given.
pub async fn import_text(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let user = match caller(&state, &call).await {
        Ok(user) => user,
        Err(refused) => return Ok(refused),
    };
    let Some(text) = call.param_opt("text").map(str::to_string) else {
        return Ok(error(&state, 10, "Required parameter is missing: text"));
    };
    let name = call.param_opt("name").map(str::to_string);
    let lang = lang_of(&call);
    let imports = state.imports.clone();
    // Not tied to the request: an app that gives up must not leave a list half matched.
    let result = tokio::spawn(async move { imports.add_text(&user, name.as_deref(), &text, lang).await })
        .await
        .map_err(|e| AppError::Internal(e.into()))?;
    answer_action(&state, lang, "importText", &result)
}

/// An exported file (octoImports 2): a multipart form with the file in `file`, up to 64 MB,
/// read as the dashboard's file import reads it. `name` names it when the part has no file
/// name.
pub async fn import_file(State(state): State<AppState>, req: Request) -> AppResult {
    let (parts, body) = req.into_parts();
    let lang = RequestLanguage::of(&parts.extensions).lang;
    let body = match body_budget::read(body, IMPORT_FILE_BODY).await {
        Ok(body) => body,
        Err(Unread::TooLarge) => {
            return Ok(refused(
                &state,
                lang,
                0,
                Words::new(key!("imports.app.file_too_large")),
            ));
        }
        Err(Unread::Busy) => return Ok(error(&state, 0, crate::http::rest_body::BUSY)),
    };
    let call = SubsonicCall::from_parts(&state, &parts, body.clone());
    let user = match caller(&state, &call).await {
        Ok(user) => user,
        Err(refused) => return Ok(refused),
    };
    let given_name = call
        .param_opt("name")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let choose = |state: &AppState| {
        answer_action(
            state,
            lang,
            "importFile",
            &ImportActionResult::failed(Words::new(key!("imports.web.choose_file"))),
        )
    };
    let multipart = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("multipart/form-data")
        });
    if !multipart {
        return choose(&state);
    }
    let request = Request::from_parts(parts, axum::body::Body::from(body));
    let Ok(mut form) = axum::extract::Multipart::from_request(request, &state).await else {
        return choose(&state);
    };
    let mut found: Option<(Option<String>, Vec<u8>)> = None;
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => return choose(&state),
        };
        let wanted = found.is_none() && field.name().is_some_and(|n| n.eq_ignore_ascii_case("file"));
        if !wanted {
            continue;
        }
        let file_name = field
            .file_name()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string);
        let Ok(bytes) = field.bytes().await else {
            return choose(&state);
        };
        found = Some((file_name, bytes.to_vec()));
    }
    let Some((file_name, bytes)) = found.filter(|(_, bytes)| !bytes.is_empty()) else {
        return choose(&state);
    };
    let name = file_name
        .or(given_name)
        .unwrap_or_else(|| Words::new(key!("imports.web.imported_list")).render(lang));
    let imports = state.imports.clone();
    let result = tokio::spawn(async move { imports.add_file(&user, &name, &bytes, lang).await })
        .await
        .map_err(|e| AppError::Internal(e.into()))?;
    answer_action(&state, lang, "importFile", &result)
}

/// An import's result under `importAction`, as every import call answers, its words in `lang`.
fn answer_action(state: &AppState, lang: Lang, call: &str, result: &ImportActionResult) -> AppResult {
    if !result.ok {
        info!("{call}: {}", result.message(Lang::En));
    }
    Ok(octo_answer_in(state, lang, "importAction", result.json(lang)))
}

/// One thing to do: addLink (url), playlist/stream/autoRefresh/fetch (id, on), streamAll (every
/// matched list plays from the web), fetchAll (on: keep every matched list's songs not on this
/// server, or stop), songs (id, key...), refresh (id), remove (id), pause, resume, retry (key...
/// or none for every song not found), skip (key...), clear.
pub async fn import_action(State(state): State<AppState>, req: Request) -> AppResult {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return Ok(response),
    };
    let user = match caller(&state, &call).await {
        Ok(user) => user,
        Err(refused) => return Ok(refused),
    };
    let action = call.param("action").trim().to_string();
    let id = call.param("id").trim().to_string();
    let on = !eq_ignore_case(call.param_opt("on").unwrap_or("true"), "false");
    let keys = call.incoming.parameter_values("key");
    let imports = state.imports.clone();
    // Slow work is not tied to the request: an app that gives up must not leave a list half done.
    let url = call.param("url").to_string();
    let (who, what) = (user.clone(), action.clone());
    let result: ImportActionResult = tokio::spawn(async move {
        let user = who;
        anyhow::Ok(match to_lower_invariant(&what).as_str() {
            "addlink" => imports.add_link(&user, &url).await?,
            "playlist" => imports.set_playlist(&user, &id, on).await,
            "stream" => imports.set_streaming(&user, &id, on),
            "streamall" => imports.stream_all(&user),
            "autorefresh" => imports.set_auto_refresh(&user, &id, on),
            "fetch" => imports.set_get_missing(&user, &id, on),
            "fetchall" => imports.set_get_missing_all(&user, on),
            "songs" => imports.get_songs(&user, &id, &keys),
            "refresh" => imports.refresh(&user, &id).await?,
            "remove" => imports.remove(&user, &id),
            "pause" => imports.pause(&user, true),
            "resume" => imports.pause(&user, false),
            "retry" => imports.retry(&user, Some(&keys)),
            "skip" => imports.skip(&user, &keys),
            "clear" => imports.clear_finished(&user),
            _ => {
                ImportActionResult::failed(Words::new(key!("imports.app.unknown_action")).arg("action", what))
            }
        })
    })
    .await
    .map_err(|e| AppError::Internal(e.into()))?
    .map_err(app_error)?;
    if !result.ok {
        info!("Import action {action} for {user}: {}", result.message(Lang::En));
    }
    let lang = lang_of(&call);
    Ok(octo_answer_in(&state, lang, "importAction", result.json(lang)))
}
