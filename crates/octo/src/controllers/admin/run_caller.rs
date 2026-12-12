//! Who a dashboard run is for: the token only this file can make, the extractor the dashboard
//! routes take, and the caller of a queued upgrade job.

use std::convert::Infallible;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use super::plumbing::{BROWSE_COOKIE_NAME, BROWSE_TOKEN_HEADER, request_cookie};
use crate::app::AppState;
use crate::services::admin::{AdminCaller, AdminCallerKind};
use crate::services::library::library_action_journal::Via;
use crate::services::library::library_action_policy::RunCaller;
use crate::services::library::upgrade_queue::UpgradeJob;

/// A person signed in on the dashboard. Its field is private, so only this file makes one.
#[derive(Clone, Debug, PartialEq)]
pub struct DashboardAdmin {
    user: String,
}

impl DashboardAdmin {
    /// The person's Navidrome username.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// A token for this crate's unit tests.
    #[cfg(test)]
    pub(crate) fn for_test(user: &str) -> Self {
        DashboardAdmin {
            user: user.to_string(),
        }
    }
}

/// The caller of a dashboard route, resolved once from the request.
pub struct AdminRun(pub RunCaller);

impl FromRequestParts<AppState> for AdminRun {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Infallible> {
        let navidrome_user = browse_user(parts, state);
        let caller = parts.extensions.get::<AdminCaller>();
        Ok(AdminRun(run_caller(caller, navidrome_user.as_deref())))
    }
}

/// The Navidrome admin signed in on this browser, or None (no sign-in, or the recovery code).
fn browse_user(parts: &Parts, state: &AppState) -> Option<String> {
    let token = request_cookie(&parts.headers, BROWSE_COOKIE_NAME).or_else(|| {
        parts
            .headers
            .get(BROWSE_TOKEN_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    });
    state.browse_sessions.navidrome_user_of(token.as_deref())
}

/// The caller of a dashboard request, first match wins: a dashboard sign-in with a name; with the
/// sign-in off, the browse session's person; with the sign-in off and no browse session, an app
/// caller with no name; any other kind, an app caller named by the gate or else by the browse
/// session; no caller, an app caller named by the browse session.
fn run_caller(caller: Option<&AdminCaller>, navidrome_user: Option<&str>) -> RunCaller {
    let named = |user: Option<&str>| user.filter(|user| !user.trim().is_empty()).map(str::to_string);
    let browse = named(navidrome_user);
    let dashboard = match caller.map(|caller| caller.kind) {
        Some(AdminCallerKind::Dashboard) => caller.and_then(|caller| named(caller.user.as_deref())),
        Some(AdminCallerKind::SignInOff) => browse.clone(),
        _ => None,
    };
    if let Some(user) = dashboard {
        return RunCaller::Dashboard(DashboardAdmin { user });
    }
    let user = match caller {
        Some(caller) if caller.kind == AdminCallerKind::SignInOff => None,
        Some(caller) => named(caller.user.as_deref()).or(browse),
        None => browse,
    };
    RunCaller::App { user }
}

/// The caller of a queued upgrade job: the dashboard when a dashboard ask queued it or took it
/// over, else the app of the person it is for. Both name the job's own asker.
pub(crate) fn queued_job_caller(job: &UpgradeJob) -> RunCaller {
    let user = job.requested_by.clone();
    if job.via.is_some_and(|via| via.is_dashboard()) {
        RunCaller::Dashboard(DashboardAdmin { user })
    } else {
        RunCaller::App { user: Some(user) }
    }
}

/// The mark a dashboard ask leaves on a job. It takes the token, so only a dashboard run leaves it.
pub(crate) fn via_of(_admin: &DashboardAdmin) -> Via {
    Via::Dashboard
}

#[cfg(test)]
#[path = "run_caller_tests.rs"]
mod tests;
