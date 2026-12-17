//! A member's own imports on the Family page: where to export a library to a file, a file to
//! upload, a list to paste, and the lists already there. Members with the import ability only;
//! the owner imports from the dashboard.

use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use octo_core::i18n::Lang;
use octo_core::i18n::words::Words;
use octo_core::key;
use serde::Deserialize;
use serde_json::json;

use super::{Web, answer_in};
use crate::app::AppState;
use crate::services::family::Member;
use crate::services::family::family_service::Actor;
use crate::services::imports::ImportActionResult;
use crate::services::imports::import_file_reader::ImportFileReader;

/// The largest upload: the file reader's own limit, and room for the form around it.
pub const FILE_BODY: usize = ImportFileReader::MAX_BYTES as usize + 64 * 1024;

/// The member signed in, when they may import.
async fn importer(state: &AppState, web: &Web) -> Result<(Actor, Member), Response> {
    let (signed, member) = web.member(state).await?;
    if !member.abilities().import_playlists {
        return Err(web.refuse(StatusCode::FORBIDDEN, Words::new(key!("imports.off_for_account"))));
    }
    Ok((signed.actor, member))
}

/// An import's result in `lang`: 200 when it worked, 400 with its words when it did not.
fn result(lang: Lang, result: &ImportActionResult) -> Response {
    let status = if result.ok {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    answer_in(lang, status, &result.json(lang))
}

/// `GET /api/family/me/imports`: the export services, whether downloads wait for approval,
/// the member's lists, their trickle and their totals.
pub async fn my_imports(State(state): State<AppState>, web: Web) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let overview = state.imports.overview(&actor.user, web.lang);
    let services = state.imports.services(web.lang);
    web.ok(&json!({
        "services": services.services,
        "approval": overview.approval,
        "lists": overview.lists,
        "libraryProblem": overview.library_problem,
        "trickle": overview.trickle,
        "totals": overview.totals,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TextBody {
    pub name: Option<String>,
    pub text: String,
}

/// `POST /api/family/me/imports/text {name, text}`: a pasted list.
pub async fn import_text(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: TextBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    let lang = web.lang;
    if request.text.trim().is_empty() {
        return result(
            lang,
            &ImportActionResult::failed(Words::new(key!("imports.web.paste_first"))),
        );
    }
    let imports = state.imports.clone();
    let user = actor.user;
    // Not tied to the request: a closed tab must not leave a list half matched.
    match tokio::spawn(async move {
        imports
            .add_text(&user, request.name.as_deref(), &request.text, lang)
            .await
    })
    .await
    {
        Ok(done) => result(lang, &done),
        Err(_) => web.refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            Words::new(key!("imports.web.list_unreadable")),
        ),
    }
}

/// `POST /api/family/me/imports/file`: a multipart form with the file in `file`.
pub async fn import_file(State(state): State<AppState>, web: Web, request: Request) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let lang = web.lang;
    let choose = || {
        result(
            lang,
            &ImportActionResult::failed(Words::new(key!("imports.web.choose_file"))),
        )
    };
    let broken = || {
        web.refuse(
            StatusCode::BAD_REQUEST,
            Words::new(key!("imports.web.file_broken")),
        )
    };
    let multipart = request
        .headers()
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
        return choose();
    }
    let Ok(mut form) = axum::extract::Multipart::from_request(request, &state).await else {
        return choose();
    };
    let mut found: Option<(String, Vec<u8>)> = None;
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => return broken(),
        };
        if found.is_some() || !field.name().is_some_and(|n| n.eq_ignore_ascii_case("file")) {
            continue;
        }
        let name = field
            .file_name()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map_or_else(
                || Words::new(key!("imports.web.imported_list")).render(lang),
                str::to_string,
            );
        let Ok(bytes) = field.bytes().await else {
            return broken();
        };
        found = Some((name, bytes.to_vec()));
    }
    let Some((name, bytes)) = found.filter(|(_, bytes)| !bytes.is_empty()) else {
        return choose();
    };
    let imports = state.imports.clone();
    let user = actor.user;
    match tokio::spawn(async move { imports.add_file(&user, &name, &bytes, lang).await }).await {
        Ok(done) => result(lang, &done),
        Err(_) => web.refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            Words::new(key!("imports.file.unreadable")),
        ),
    }
}

/// What a switch sends: `on`, true when left out.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct OnBody {
    pub on: bool,
}

impl Default for OnBody {
    fn default() -> Self {
        OnBody { on: true }
    }
}

/// What Pause and Resume send: `paused`, true when left out.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct PausedBody {
    pub paused: bool,
}

impl Default for PausedBody {
    fn default() -> Self {
        PausedBody { paused: true }
    }
}

/// `POST /api/family/me/imports/get-missing {on}`: keep copies of the songs not on this server
/// in every list of theirs (one ask when an approver says yes first), or stop keeping any.
pub async fn keep_all(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: OnBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    result(
        web.lang,
        &state.imports.set_get_missing_all(&actor.user, request.on),
    )
}

/// `POST /api/family/me/imports/pause {paused}`: pause or resume keeping their copies.
pub async fn pause(State(state): State<AppState>, web: Web, body: Bytes) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: PausedBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    result(web.lang, &state.imports.pause(&actor.user, request.paused))
}

/// `POST /api/family/me/imports/stream`: every list of theirs plays its songs not on this
/// server from the web.
pub async fn stream_all(State(state): State<AppState>, web: Web) -> Response {
    match importer(&state, &web).await {
        Ok((actor, _)) => result(web.lang, &state.imports.stream_all(&actor.user)),
        Err(res) => res,
    }
}

/// `POST /api/family/me/imports/{id}/stream {on}`: one list plays from the web, or stops.
pub async fn stream_list(
    State(state): State<AppState>,
    web: Web,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: OnBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    result(
        web.lang,
        &state.imports.set_streaming(&actor.user, &id, request.on),
    )
}

/// `POST /api/family/me/imports/{id}/get-missing {on}`: keep copies of one list's songs not on
/// this server (an approver says yes first when they must), or stop.
pub async fn keep_list(
    State(state): State<AppState>,
    web: Web,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let (actor, _) = match importer(&state, &web).await {
        Ok(found) => found,
        Err(res) => return res,
    };
    let request: OnBody = match web.body(&body) {
        Ok(request) => request,
        Err(res) => return res,
    };
    result(
        web.lang,
        &state.imports.set_get_missing(&actor.user, &id, request.on),
    )
}
