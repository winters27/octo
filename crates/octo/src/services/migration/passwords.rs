//! What a move from Navidrome does with each person's password: carry the one they chose in
//! Navidrome, keep the one they already have in Octo, take one set during the move, or name them
//! as someone Octo can't give a known password to. A switch to Octo mode never happens while
//! anyone is in that last group.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::reader::{
    MigrationError, MigrationOptions, MigrationPreview, NavidromeSnapshot, NdMigUser,
    inspect_navidrome_snapshot,
};
use crate::services::accounts::{
    AccountService, MIN_PASSWORD_LEN, MOVE_STAND_IN_PREFIX, MovedPasswordState, NAVIDROME_AUTOGEN_PREFIX,
    validate_password, validate_username,
};

/// A Navidrome username Octo can't make an account for, and why. The move names these people
/// before anything is written and won't run until they are renamed in Navidrome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusableUsername {
    pub username: String,
    pub reason: String,
}

/// Every Navidrome username Octo's account rules refuse, in the snapshot's order.
pub(crate) fn unusable_usernames(snap: &NavidromeSnapshot) -> Vec<UnusableUsername> {
    snap.users
        .iter()
        .enumerate()
        .filter_map(|(i, user)| {
            let name = user.username.as_str();
            let reason = match validate_username(name) {
                Err(e) => format!(
                    "{e} Octo account names are 2 to 32 letters, numbers, periods, underscores or hyphens."
                ),
                Ok(trimmed) if trimmed != name => {
                    "The name starts or ends with a space, which an Octo account name can't.".to_string()
                }
                Ok(_) => {
                    let twin = snap.users[..i]
                        .iter()
                        .find(|other| other.username.eq_ignore_ascii_case(name))?;
                    format!(
                        "Octo account names ignore upper and lower case, and Navidrome also has {}.",
                        twin.username
                    )
                }
            };
            Some(UnusableUsername {
                username: user.username.clone(),
                reason,
            })
        })
        .collect()
}

/// The refusal every run gets while Navidrome has usernames Octo can't use.
pub(crate) fn username_refusal(unusable: &[UnusableUsername]) -> MigrationError {
    let named: Vec<String> = unusable
        .iter()
        .map(|u| format!("\"{}\" ({})", u.username, u.reason))
        .collect();
    MigrationError::InvalidInput(format!(
        "Octo can't make an account for {}. Rename them on Navidrome's Users page, then check again. Nothing was changed, and Octo stays in Navidrome mode.",
        named.join("; ")
    ))
}

/// The Navidrome password a move can carry: the decrypted one, unless Navidrome made it itself
/// for a sign-in gateway.
fn carried_password(user: &NdMigUser) -> Option<&str> {
    user.decrypted_password
        .as_deref()
        .filter(|p| !p.starts_with(NAVIDROME_AUTOGEN_PREFIX))
}

fn made_for_gateway(user: &NdMigUser) -> bool {
    user.decrypted_password
        .as_deref()
        .is_some_and(|p| p.starts_with(NAVIDROME_AUTOGEN_PREFIX))
}

/// Per-person password choices sent with a move, beside [`MigrationOptions`] in the same JSON
/// body. Deliberately not `Debug`: it holds passwords.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PasswordChoices {
    /// Username to a password set during the move. Wins over everything else for that person.
    pub passwords: HashMap<String, String>,
    /// Usernames whose existing Octo password stays instead of their Navidrome one.
    pub keep_octo_passwords: Vec<String>,
}

impl PasswordChoices {
    fn password_for(&self, username: &str) -> Option<&str> {
        self.passwords
            .iter()
            .find(|(name, pw)| name.trim().eq_ignore_ascii_case(username) && !pw.is_empty())
            .map(|(_, pw)| pw.as_str())
    }

    fn keeps_octo_password(&self, username: &str) -> bool {
        self.keep_octo_passwords
            .iter()
            .any(|name| name.trim().eq_ignore_ascii_case(username))
    }
}

/// What happens to one person's password.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PasswordStatus {
    /// They sign in to Octo with the password they used in Navidrome.
    Carried,
    /// They sign in with the password set for them during the move.
    SetHere,
    /// They keep the password their Octo account already has.
    KeepsOctoPassword,
    /// Octo can't give them a password they know: the move won't switch to Octo mode until one
    /// is set for them (or Navidrome's key is entered).
    NotCarried,
}

/// One person's password outcome, shown by name before the switch and returned after the run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPasswordOutcome {
    pub username: String,
    pub status: PasswordStatus,
    /// Why Navidrome's password can't be carried, in plain words with the precise detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The carried password is shorter than Octo's minimum for new passwords; it still works.
    pub under_octo_minimum: bool,
    /// An Octo account with this name already exists.
    pub octo_account_exists: bool,
    /// The move replaces a different password someone set for this account in Octo.
    pub replaces_octo_password: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum PasswordAction {
    Set(String),
    AlreadySet,
    Keep,
    StandIn,
}

pub(crate) struct PlannedPassword {
    pub outcome: UserPasswordOutcome,
    pub action: PasswordAction,
}

/// A stand-in password nobody knows, given only by a move that does not switch to Octo mode.
pub(crate) fn stand_in_password() -> String {
    format!("{MOVE_STAND_IN_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

fn unreadable_reason(user: &NdMigUser, snap: &NavidromeSnapshot, password_key: Option<&str>) -> String {
    if made_for_gateway(user) {
        return format!(
            "Navidrome made this account for sign-in through a gateway in front of it, such as Authelia or Authentik, so nobody ever chose its password (Navidrome stored an automatic {NAVIDROME_AUTOGEN_PREFIX} one). Octo signs people in with a password, not through the gateway's sign-in header."
        );
    }
    if user.raw_password.trim().is_empty() {
        return "Navidrome has no password saved for this account.".to_string();
    }
    let entered = password_key.map(str::trim).is_some_and(|k| !k.is_empty());
    let key_recorded = snap.password_key_sum.is_some();
    let reason = match (key_recorded, snap.entered_key_matches(password_key)) {
        (true, Some(false)) => {
            "The key entered isn't the PasswordEncryptionKey Navidrome locked its passwords with."
        }
        (true, _) if !entered => {
            "Navidrome locks its passwords with its own key (PasswordEncryptionKey, or ND_PASSWORDENCRYPTIONKEY), and none was entered."
        }
        _ if entered => {
            "Navidrome's saved password doesn't unlock with the key entered or with Navidrome's default key."
        }
        _ => {
            "Navidrome's saved password doesn't unlock with Navidrome's default key, so Navidrome probably uses its own PasswordEncryptionKey."
        }
    };
    reason.to_string()
}

/// Decides one person's password from their Navidrome row, their Octo account and the choices.
pub(crate) fn plan_password(
    user: &NdMigUser,
    snap: &NavidromeSnapshot,
    password_key: Option<&str>,
    account: MovedPasswordState,
    choices: &PasswordChoices,
) -> PlannedPassword {
    let exists = account != MovedPasswordState::NoAccount;
    let outcome = |status, reason: Option<String>, under_min: bool, replaces: bool| UserPasswordOutcome {
        username: user.username.clone(),
        status,
        reason,
        under_octo_minimum: under_min,
        octo_account_exists: exists,
        replaces_octo_password: replaces,
    };
    if let Some(set_here) = choices.password_for(&user.username) {
        return PlannedPassword {
            outcome: outcome(
                PasswordStatus::SetHere,
                None,
                false,
                account == MovedPasswordState::SetInOcto,
            ),
            action: PasswordAction::Set(set_here.to_string()),
        };
    }
    match (carried_password(user), account) {
        (Some(_), MovedPasswordState::SetInOcto) if choices.keeps_octo_password(&user.username) => {
            PlannedPassword {
                outcome: outcome(PasswordStatus::KeepsOctoPassword, None, false, false),
                action: PasswordAction::Keep,
            }
        }
        (Some(carried), state) => PlannedPassword {
            outcome: outcome(
                PasswordStatus::Carried,
                None,
                carried.chars().count() < MIN_PASSWORD_LEN,
                state == MovedPasswordState::SetInOcto,
            ),
            action: if state == MovedPasswordState::Same {
                PasswordAction::AlreadySet
            } else {
                PasswordAction::Set(carried.to_string())
            },
        },
        (None, MovedPasswordState::SetInOcto) => PlannedPassword {
            outcome: outcome(
                PasswordStatus::KeepsOctoPassword,
                Some(format!(
                    "{} Their Octo account already has a password, and it stays.",
                    unreadable_reason(user, snap, password_key)
                )),
                false,
                false,
            ),
            action: PasswordAction::Keep,
        },
        (None, _) => PlannedPassword {
            outcome: outcome(
                PasswordStatus::NotCarried,
                Some(unreadable_reason(user, snap, password_key)),
                false,
                false,
            ),
            action: PasswordAction::StandIn,
        },
    }
}

/// Plans every person's password without looking at Octo's accounts (as if none exist).
pub(crate) fn plan_passwords_without_accounts(
    snap: &NavidromeSnapshot,
    password_key: Option<&str>,
) -> Vec<PlannedPassword> {
    let choices = PasswordChoices::default();
    snap.users
        .iter()
        .map(|u| plan_password(u, snap, password_key, MovedPasswordState::NoAccount, &choices))
        .collect()
}

/// What a run does first, before any write: refuses while Navidrome has usernames Octo can't
/// use, then plans every person's password against Octo's accounts as they are now.
pub(crate) async fn plan_passwords(
    accounts: &AccountService,
    snap: &NavidromeSnapshot,
    password_key: Option<&str>,
    choices: &PasswordChoices,
) -> Result<Vec<PlannedPassword>, MigrationError> {
    let unusable = unusable_usernames(snap);
    if !unusable.is_empty() {
        return Err(username_refusal(&unusable));
    }
    plan_account_passwords(accounts, snap, password_key, choices).await
}

/// Plans every person's password against Octo's accounts as they are now.
async fn plan_account_passwords(
    accounts: &AccountService,
    snap: &NavidromeSnapshot,
    password_key: Option<&str>,
    choices: &PasswordChoices,
) -> Result<Vec<PlannedPassword>, MigrationError> {
    let mut planned = Vec::with_capacity(snap.users.len());
    for user in &snap.users {
        let state = accounts
            .moved_password_state(&user.username, carried_password(user), &user.raw_password)
            .await
            .map_err(|e| {
                MigrationError::Failed(format!(
                    "Could not check the existing Octo account '{}': {e}",
                    user.username
                ))
            })?;
        planned.push(plan_password(user, snap, password_key, state, choices));
    }
    Ok(planned)
}

/// Checks the passwords set during the move against Octo's rules for new passwords.
pub(crate) fn check_set_here_passwords(planned: &[PlannedPassword]) -> Result<(), MigrationError> {
    for plan in planned {
        if plan.outcome.status == PasswordStatus::SetHere
            && let PasswordAction::Set(pw) = &plan.action
            && let Err(e) = validate_password(pw)
        {
            return Err(MigrationError::InvalidInput(format!(
                "The password set for {}: {e}",
                plan.outcome.username
            )));
        }
    }
    Ok(())
}

/// The people Octo can't give a known password to.
pub(crate) fn not_carried(planned: &[PlannedPassword]) -> Vec<String> {
    planned
        .iter()
        .filter(|p| p.outcome.status == PasswordStatus::NotCarried)
        .map(|p| p.outcome.username.clone())
        .collect()
}

/// The refusal a run that asked to switch to Octo mode gets while `names` have no known password.
pub(crate) fn switch_refusal(names: &[String]) -> MigrationError {
    MigrationError::InvalidInput(format!(
        "Octo can't carry the Navidrome password for {}. Set a password for each of them (or, where Navidrome uses its own PasswordEncryptionKey, enter it), then move again. Nothing was changed, and Octo stays in Navidrome mode.",
        names.join(", ")
    ))
}

/// Read-only precheck for the dashboard: [`super::reader::inspect_navidrome_db_with_music_folder`]
/// plus each person's password outcome against Octo's accounts as they are now.
pub async fn inspect_navidrome_move(
    accounts: Arc<AccountService>,
    opts: MigrationOptions,
    octo_music_folder: Option<PathBuf>,
) -> Result<MigrationPreview, MigrationError> {
    let read_opts = opts.clone();
    let (mut preview, snap) = tokio::task::spawn_blocking(move || {
        inspect_navidrome_snapshot(&read_opts, octo_music_folder.as_deref(), true)
    })
    .await
    .map_err(|e| MigrationError::Failed(format!("Inspection task failed: {e}")))??;
    let planned = plan_account_passwords(
        &accounts,
        &snap,
        opts.password_key.as_deref(),
        &PasswordChoices::default(),
    )
    .await?;
    preview.users_needing_password_reset = not_carried(&planned);
    preview.password_outcomes = planned.into_iter().map(|p| p.outcome).collect();
    Ok(preview)
}

#[cfg(test)]
#[path = "passwords_tests.rs"]
mod tests;
