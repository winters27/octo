//! Who has an account on this server. Octo mode lists the active accounts of `accounts.db` and
//! never asks Navidrome; Navidrome mode lists Navidrome's users.

use std::sync::Arc;

use octo_core::settings::SettingsStore;
use serde_json::{Map, Value};

use super::navidrome_admin::{AdminError, NavidromeAdmin, NdUser};
use crate::services::accounts::AccountService;

pub struct People {
    settings: Arc<SettingsStore>,
    navidrome: Arc<NavidromeAdmin>,
    accounts: Arc<AccountService>,
}

impl People {
    pub fn new(
        settings: Arc<SettingsStore>,
        navidrome: Arc<NavidromeAdmin>,
        accounts: Arc<AccountService>,
    ) -> Self {
        Self {
            settings,
            navidrome,
            accounts,
        }
    }

    /// Every person who can sign in, each with their id, user name, display name and admin flag.
    pub async fn users(&self) -> Result<Vec<NdUser>, AdminError> {
        if !self.settings.startup_mode().is_octo() {
            return self.navidrome.list_users().await;
        }
        let accounts = self
            .accounts
            .list_users()
            .await
            .map_err(|failure| AdminError::Http(failure.to_string()))?;
        Ok(accounts
            .into_iter()
            .filter(|account| !account.disabled)
            .map(|account| {
                let mut fields = Map::new();
                fields.insert("id".to_string(), Value::String(account.id));
                fields.insert("userName".to_string(), Value::String(account.username));
                fields.insert("name".to_string(), Value::String(account.display_name));
                fields.insert("isAdmin".to_string(), Value::Bool(account.is_admin));
                NdUser { fields }
            })
            .collect())
    }
}
