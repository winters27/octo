//! `getDashboardAddress`: where the server dashboard answers, for the people who may open it.
//! With `Admin:Port` set the dashboard listens only on that port, so a link to `/admin` from a
//! page on Octo's main port lands on a refusal. The web player asks here and builds its links
//! from the port with the host it was opened on; the Family page reads the same port from its
//! session answer. Only an admin is told, so the dashboard's port is never handed to a listener.

use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use octo_subsonic::subsonic_response_builder::SUBSONIC_NAMESPACE;
use octo_subsonic::xml::XElement;
use serde_json::{Value, json};

use super::accounts::{authenticate_octo_call, subsonic_err, subsonic_ok};
use super::action_helpers::SubsonicCall;
use super::caller_checks::listener_name_of;
use super::extensions::CallerAdmin;
use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::services::accounts::Principal;

const NOT_ADMIN: &str = "Only an admin can open the server dashboard.";

pub fn routes() -> RouteSet {
    RouteSet::new().subsonic(
        "getDashboardAddress",
        get(get_dashboard_address).post(get_dashboard_address),
    )
}

/// The dashboard's own port as bound at startup, or None when it shares Octo's main port and a
/// same-origin `/admin` link reaches it.
pub(crate) fn dashboard_port(state: &AppState) -> Option<u16> {
    Some(state.deploy_facts().admin_port).filter(|port| *port > 0)
}

/// Whether the caller may open the dashboard: an active Octo admin in Octo mode, one of
/// Navidrome's admins (asked with the caller's own sign-in) otherwise.
pub(super) async fn may_open_dashboard(state: &AppState, call: &SubsonicCall) -> Result<bool, Box<Response>> {
    if !state.settings.startup_mode().is_octo() {
        return Ok(navidrome_admin(state, call).await);
    }
    Ok(match authenticate_octo_call(state, call).await? {
        Principal::User(user) => state.accounts.is_active_admin(&user.username).await,
        Principal::System => true,
    })
}

/// Whether Navidrome says the caller is one of its admins, asked with the caller's own sign-in.
/// False when no name is known or Navidrome cannot say, so an outage never tells anyone the port.
async fn navidrome_admin(state: &AppState, call: &SubsonicCall) -> bool {
    let name = listener_name_of(state, &call.parameters, &call.proxy, &call.parts.headers).await;
    if name.trim().is_empty() {
        return false;
    }
    let mut ask = call.parameters.clone();
    ask.insert("f".into(), "json".into());
    ask.insert("username".into(), name);
    let Some(answer) = call.proxy.relay_safe("rest/getUser", &ask).await else {
        return false;
    };
    let document = serde_json::from_slice::<Value>(&answer.body).ok();
    CallerAdmin::of(document.as_ref()).admin
}

async fn get_dashboard_address(State(state): State<AppState>, req: Request) -> Response {
    let call = match SubsonicCall::read(&state, req).await {
        Ok(call) => call,
        Err(response) => return response,
    };
    match may_open_dashboard(&state, &call).await {
        Ok(true) => {}
        Ok(false) => return subsonic_err(&call, 50, NOT_ADMIN),
        Err(refused) => return *refused,
    }
    let port = dashboard_port(&state);
    let xml = XElement::in_namespace(Some(SUBSONIC_NAMESPACE), "dashboardAddress")
        .attr("split", port.is_some())
        .attr_opt("port", port);
    subsonic_ok(
        &call,
        Some((
            "dashboardAddress",
            json!({ "split": port.is_some(), "port": port }),
        )),
        Some(xml),
    )
}

#[cfg(test)]
#[path = "dashboard_address_tests.rs"]
mod tests;
