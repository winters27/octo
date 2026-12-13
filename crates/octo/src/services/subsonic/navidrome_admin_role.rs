//! Whether a Subsonic sign-in belongs to an admin: the one place Octo reads that from the server
//! behind it.

use octo_subsonic::{Parameters, SubsonicCredential};
use serde_json::Value;

use super::SubsonicProxyService;
use super::navidrome_version::ServerInfo;

/// Whether the caller is an admin, and whether Navidrome could say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallerAdmin {
    pub admin: bool,
    /// False when there is no name to ask for, or Navidrome did not answer with a role.
    pub known: bool,
}

impl CallerAdmin {
    pub const UNKNOWN: CallerAdmin = CallerAdmin {
        admin: false,
        known: false,
    };

    /// Read from a getUser answer: known only when it carries the role.
    pub fn of(document: Option<&Value>) -> CallerAdmin {
        match document.and_then(|document| document.pointer("/subsonic-response/user/adminRole")) {
            Some(Value::Bool(admin)) => CallerAdmin {
                admin: *admin,
                known: true,
            },
            _ => CallerAdmin::UNKNOWN,
        }
    }
}

/// What Navidrome says of `username`, asked with the sign-in in `parameters`. An outage never
/// grants anything. Asked every time, so a role taken away counts at once. A yes counts only in
/// an answer that says it is Navidrome's: another server's yes is a no.
pub async fn caller_admin(
    relay: &SubsonicProxyService,
    mut parameters: Parameters,
    username: &str,
) -> CallerAdmin {
    if username.trim().is_empty() {
        return CallerAdmin::UNKNOWN;
    }
    parameters.insert("f".into(), "json".into());
    parameters.insert("username".into(), username.to_string());
    let Some(answer) = relay.relay_safe("rest/getUser", &parameters).await else {
        return CallerAdmin::UNKNOWN;
    };
    let Ok(document) = serde_json::from_slice::<Value>(&answer.body) else {
        return CallerAdmin::UNKNOWN;
    };
    let said = CallerAdmin::of(Some(&document));
    let counts =
        relay.serves_own_library() || ServerInfo::read(&document).is_some_and(|server| server.is_navidrome());
    CallerAdmin {
        admin: said.admin && counts,
        ..said
    }
}

/// Whether a Subsonic sign-in belongs to one of Navidrome's admins.
pub async fn is_admin(credential: &SubsonicCredential, username: &str, relay: &SubsonicProxyService) -> bool {
    caller_admin(relay, credential.parameters(&[]), username)
        .await
        .admin
}
