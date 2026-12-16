//! Independent Octo accounts service: owner bootstrap, user CRUD, sealed password storage,
//! API keys, JWT issuance, and all Subsonic / OpenSubsonic authentication forms.

pub mod auth;
mod earlier_passwords;
pub mod error;
pub mod store;
pub mod throttle;
pub mod vault;

#[cfg(test)]
mod tests;

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use indexmap::IndexMap;
use octo_core::common::Clock;
use octo_core::family::codes::{constant_time_eq, subsonic_token};
use octo_core::settings::SettingsStore;
use octo_store::Store;
use octo_subsonic::SubsonicCredential;

pub use auth::{AccountAuthOutcome, AuthUser, Principal, decode_subsonic_password, extract_bearer_header};
pub use error::AccountError;
pub use store::{
    ACCOUNTS_DB, ACCOUNTS_SCHEMA, AccountStore, ApiKeyInfo, CreatedApiKey, UpdateUserPatch,
    UpdatedUserOutcome, UserRecord, UserRoles, UserSummary, format_utc, hash_api_key,
};
pub use throttle::AccountThrottle;
pub use vault::{AccountVault, JWT_ISSUER, JwtClaims, KEY_FILE as ACCOUNTS_KEY_FILE, SEALED_PREFIX};

/// Minimum password length enforced across bootstrap, creation, resets, and Subsonic changes.
pub const MIN_PASSWORD_LEN: usize = 8;
/// Maximum password length accepted as a sanity bound.
pub const MAX_PASSWORD_LEN: usize = 1024;
/// Minimum interval between updating `last_login_utc` / `last_used_utc` on hot Subsonic traffic
/// once a timestamp has already been recorded.
const TOUCH_INTERVAL_SECS: i64 = 60;

/// Start of the stand-in passwords a move from Navidrome gives an account whose Navidrome
/// password it could not read (only when the move does not switch to Octo mode). Nobody knows a
/// stand-in, so a later move treats it as no password at all.
pub const MOVE_STAND_IN_PREFIX: &str = "octo-reset-";

/// Start of the automatic password Navidrome gives an account it creates for a sign-in gateway's
/// header (`consts.PasswordAutogenPrefix`, set in `server/auth.go`). Nobody ever typed it.
pub const NAVIDROME_AUTOGEN_PREFIX: &str = "__NAVIDROME_AUTOGEN__";

/// Where an Octo account stands before a move from Navidrome sets its password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovedPasswordState {
    /// No Octo account has this name yet.
    NoAccount,
    /// The account's password already equals the Navidrome password being carried.
    Same,
    /// The account has no password anyone knows: a stand-in from an earlier move, Navidrome's
    /// automatic gateway password, the raw Navidrome ciphertext an older Octo copied in, or one
    /// `accounts.key` can no longer open.
    NoKnownPassword,
    /// The account has a different password someone set in Octo.
    SetInOcto,
}

/// Request payload for creating a new Octo account.
#[derive(Debug, Clone)]
pub struct CreateUserInput {
    pub username: String,
    pub password: String,
    pub display_name: String,
    pub email: String,
    pub is_admin: bool,
    pub roles: UserRoles,
    pub library_ids: Vec<i64>,
}

/// Request payload for updating an existing Octo account.
#[derive(Debug, Clone, Default)]
pub struct UpdateUserInput {
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub is_admin: Option<bool>,
    pub disabled: Option<bool>,
    pub password: Option<String>,
    pub roles: Option<UserRoles>,
    pub library_ids: Option<Vec<i64>>,
}

/// Coordinates `accounts.db`, `accounts.key`, brute-force throttling, and Subsonic/admin auth.
pub struct AccountService {
    store: AccountStore,
    vault: AccountVault,
    throttle: AccountThrottle,
    clock: Clock,
    /// The settings store the keeper's name is reported to (Octo mode), set once at start.
    keeper_settings: std::sync::OnceLock<Arc<SettingsStore>>,
}

impl AccountService {
    /// Creates an `AccountService` rooted in `config_dir` (`accounts.db` + `accounts.key`).
    /// Does not create either file on disk until an account operation runs.
    pub fn new(config_dir: &Path, clock: Clock) -> Arc<Self> {
        Arc::new(Self {
            store: AccountStore::new(config_dir),
            vault: AccountVault::open(config_dir),
            throttle: AccountThrottle::new(clock.clone()),
            clock,
            keeper_settings: std::sync::OnceLock::new(),
        })
    }

    /// The key artist picture links are signed with, derived from `accounts.key`.
    pub fn image_url_key(&self) -> Option<[u8; 32]> {
        self.vault
            .derived_key(crate::services::manage::artist_images::IMAGE_URL_LABEL)
    }

    /// Path to `<config_dir>/accounts.db`.
    pub fn db_path(&self) -> PathBuf {
        self.store.db_path()
    }

    /// Returns the currently open `octo_store::Store`, if any (registered with `BackupRegistry`).
    pub fn live_store(&self) -> Option<Store> {
        self.store.live_store()
    }

    /// Synchronous `(username, subsonic_token, subsonic_salt)` for the first active admin account,
    /// minted in memory from the cached sealed password (used by `NavidromeIdentityService::get_scan_auth`
    /// in Octo mode).
    pub fn first_active_admin_scan_auth(&self) -> Option<(String, String, String)> {
        let (username, sealed) = self.store.cached_first_admin()?;
        let plain = self.vault.open_sealed(&sealed)?;
        let salt = hex::encode(rand::random::<[u8; 6]>());
        let token = subsonic_token(&plain, &salt);
        Some((username, token, salt))
    }

    /// Synchronous username of the first active admin account, if loaded.
    pub fn first_active_admin_username(&self) -> Option<String> {
        self.store.cached_first_admin().map(|(username, _)| username)
    }

    /// Ensures `accounts.db` is open (called eagerly when running in Octo mode).
    pub async fn open_store(&self) -> Result<(), AccountError> {
        self.store.ensure_open().await.map(|_| ())
    }

    /// The keeper (see [`AccountStore::keeper`]); None when there is no active admin or the
    /// database cannot be read.
    pub async fn keeper(&self, preferred: Option<&str>) -> Option<String> {
        match self.store.keeper(preferred.map(str::to_string)).await {
            Ok(keeper) => keeper,
            Err(e) => {
                tracing::warn!("Could not choose the keeper: {e}");
                None
            }
        }
    }

    /// Reports the keeper to `settings` now and after every account change from here on, so
    /// `SettingsStore::marks_admin` follows the active admins without a restart. Does nothing
    /// outside Octo mode.
    pub async fn keep_keeper_in(&self, settings: Arc<SettingsStore>) {
        let _ = self.keeper_settings.set(settings);
        self.refresh_keeper().await;
    }

    async fn refresh_keeper(&self) {
        let Some(settings) = self.keeper_settings.get() else {
            return;
        };
        if !settings.startup_mode().is_octo() {
            return;
        }
        let retained = settings.current().subsonic.admin_username.clone();
        let keeper = self.keeper(retained.as_deref()).await;
        settings.set_keeper_name(keeper);
    }

    /// Cleanly closes `accounts.db` during server shutdown.
    pub async fn close(&self) {
        self.store.close().await;
    }

    /// Returns the number of accounts in `accounts.db` (returns 0 without creating `accounts.db`
    /// if the file does not exist yet on disk).
    pub async fn user_count(&self) -> Result<usize, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(0);
        }
        self.store.user_count().await
    }

    /// First-run owner bootstrap. Succeeds ONLY when zero accounts exist, inside a single SQLite
    /// write transaction. Creates `accounts.key` if missing and inserts an admin with library `[1]`.
    pub async fn bootstrap_owner(
        &self,
        username: &str,
        password: &str,
        display_name: Option<&str>,
        email: Option<&str>,
    ) -> Result<UserSummary, AccountError> {
        let username = validate_username(username)?;
        validate_password(password)?;
        if !self.vault.create_key_if_missing()? {
            return Err(AccountError::VaultUnavailable);
        }
        let sealed_password = self.vault.seal(password).ok_or(AccountError::VaultUnavailable)?;
        let now_utc = format_utc(self.clock.now());
        let row = store::NewUserRow {
            id: generate_user_id(),
            username: username.to_string(),
            display_name: display_name.map(str::trim).unwrap_or("").to_string(),
            email: email.map(str::trim).unwrap_or("").to_string(),
            is_admin: true,
            sealed_password,
            roles: UserRoles::default(),
            library_ids: vec![1],
            now_utc,
        };
        let made = self.store.bootstrap_owner(row).await;
        if made.is_ok() {
            self.refresh_keeper().await;
        }
        made
    }

    pub async fn list_users(&self) -> Result<Vec<UserSummary>, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(Vec::new());
        }
        self.store.list_users().await
    }

    pub async fn get_user_by_id(&self, id: &str) -> Result<Option<UserSummary>, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(None);
        }
        Ok(self.store.get_by_id(id).await?.map(|r| r.to_summary()))
    }

    pub async fn get_user_by_username(&self, username: &str) -> Result<Option<UserSummary>, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(None);
        }
        Ok(self
            .store
            .get_by_username(username)
            .await?
            .map(|r| r.to_summary()))
    }

    pub async fn create_user(&self, input: CreateUserInput) -> Result<UserSummary, AccountError> {
        validate_username(&input.username)?;
        validate_password(&input.password)?;
        self.insert_user(input).await
    }

    /// Creates an account a move from Navidrome brings in, keeping the password the person chose
    /// there even when it is shorter than [`MIN_PASSWORD_LEN`] (see [`validate_moved_password`]).
    pub async fn create_moved_user(&self, input: CreateUserInput) -> Result<UserSummary, AccountError> {
        validate_username(&input.username)?;
        validate_moved_password(&input.password)?;
        self.insert_user(input).await
    }

    /// Sets the password a move from Navidrome carries onto an existing account, bumping
    /// `password_epoch` like any reset. Returns the account's username.
    pub async fn set_moved_password_by_id(&self, id: &str, password: &str) -> Result<String, AccountError> {
        validate_moved_password(password)?;
        if !self.vault.create_key_if_missing()? {
            return Err(AccountError::VaultUnavailable);
        }
        let sealed = self.vault.seal(password).ok_or(AccountError::VaultUnavailable)?;
        let now_utc = format_utc(self.clock.now());
        self.store.set_password_by_id(id, sealed, now_utc).await
    }

    /// How the account named `username` stands before a move from Navidrome sets its password:
    /// `carried` is the Navidrome password the move can carry, `navidrome_stored` the raw
    /// `user.password` value Navidrome keeps for it.
    pub async fn moved_password_state(
        &self,
        username: &str,
        carried: Option<&str>,
        navidrome_stored: &str,
    ) -> Result<MovedPasswordState, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(MovedPasswordState::NoAccount);
        }
        let Some(rec) = self.store.get_by_username(username).await? else {
            return Ok(MovedPasswordState::NoAccount);
        };
        let Some(current) = self.vault.open_sealed(&rec.sealed_password) else {
            return Ok(MovedPasswordState::NoKnownPassword);
        };
        let stored = navidrome_stored.trim();
        if current.starts_with(MOVE_STAND_IN_PREFIX)
            || current.starts_with(NAVIDROME_AUTOGEN_PREFIX)
            || (!stored.is_empty() && current == stored)
        {
            return Ok(MovedPasswordState::NoKnownPassword);
        }
        if carried.is_some_and(|c| constant_time_eq(c.as_bytes(), current.as_bytes())) {
            return Ok(MovedPasswordState::Same);
        }
        Ok(MovedPasswordState::SetInOcto)
    }

    async fn insert_user(&self, input: CreateUserInput) -> Result<UserSummary, AccountError> {
        let username = validate_username(&input.username)?;
        if !self.vault.create_key_if_missing()? {
            return Err(AccountError::VaultUnavailable);
        }
        let sealed_password = self
            .vault
            .seal(&input.password)
            .ok_or(AccountError::VaultUnavailable)?;
        let now_utc = format_utc(self.clock.now());
        let row = store::NewUserRow {
            id: generate_user_id(),
            username: username.to_string(),
            display_name: input.display_name.trim().to_string(),
            email: input.email.trim().to_string(),
            is_admin: input.is_admin,
            sealed_password,
            roles: input.roles,
            library_ids: input.library_ids,
            now_utc,
        };
        let made = self.store.create_user(row).await;
        if made.is_ok() {
            self.refresh_keeper().await;
        }
        made
    }

    pub async fn update_user_by_id(
        &self,
        id: &str,
        input: UpdateUserInput,
    ) -> Result<UpdatedUserOutcome, AccountError> {
        let patch = self.prepare_update_patch(input)?;
        let now_utc = format_utc(self.clock.now());
        let updated = self.store.update_user_by_id(id, patch, now_utc).await;
        if updated.is_ok() {
            self.refresh_keeper().await;
        }
        updated
    }

    pub async fn update_user_by_username(
        &self,
        username: &str,
        input: UpdateUserInput,
    ) -> Result<UpdatedUserOutcome, AccountError> {
        let patch = self.prepare_update_patch(input)?;
        let now_utc = format_utc(self.clock.now());
        let updated = self.store.update_user_by_username(username, patch, now_utc).await;
        if updated.is_ok() {
            self.refresh_keeper().await;
        }
        updated
    }

    fn prepare_update_patch(&self, input: UpdateUserInput) -> Result<UpdateUserPatch, AccountError> {
        let sealed_password = match input.password {
            Some(ref pw) => {
                validate_password(pw)?;
                if !self.vault.create_key_if_missing()? {
                    return Err(AccountError::VaultUnavailable);
                }
                Some(self.vault.seal(pw).ok_or(AccountError::VaultUnavailable)?)
            }
            None => None,
        };
        Ok(UpdateUserPatch {
            display_name: input.display_name.map(|s| s.trim().to_string()),
            email: input.email.map(|s| s.trim().to_string()),
            is_admin: input.is_admin,
            disabled: input.disabled,
            sealed_password,
            roles: input.roles,
            library_ids: input.library_ids,
        })
    }

    /// Resets a user's password by user ID, bumping `password_epoch`. Returns the user's username
    /// so the caller can revoke dashboard sessions immediately.
    pub async fn reset_password_by_id(&self, id: &str, new_password: &str) -> Result<String, AccountError> {
        validate_password(new_password)?;
        if !self.vault.create_key_if_missing()? {
            return Err(AccountError::VaultUnavailable);
        }
        let sealed = self
            .vault
            .seal(new_password)
            .ok_or(AccountError::VaultUnavailable)?;
        let now_utc = format_utc(self.clock.now());
        self.store.set_password_by_id(id, sealed, now_utc).await
    }

    /// Changes a user's password by username, bumping `password_epoch`. Returns canonical username.
    pub async fn change_password_by_username(
        &self,
        username: &str,
        new_password: &str,
    ) -> Result<String, AccountError> {
        validate_password(new_password)?;
        if !self.vault.create_key_if_missing()? {
            return Err(AccountError::VaultUnavailable);
        }
        let sealed = self
            .vault
            .seal(new_password)
            .ok_or(AccountError::VaultUnavailable)?;
        let now_utc = format_utc(self.clock.now());
        self.store
            .set_password_by_username(username, sealed, now_utc)
            .await
    }

    pub async fn delete_user_by_id(&self, id: &str) -> Result<String, AccountError> {
        let deleted = self.store.delete_user_by_id(id).await;
        if deleted.is_ok() {
            self.throttle.forget_account(id);
            self.refresh_keeper().await;
        }
        deleted
    }

    pub async fn delete_user_by_username(&self, username: &str) -> Result<String, AccountError> {
        let account_id = self
            .store
            .get_by_username(username)
            .await
            .ok()
            .flatten()
            .map(|rec| rec.id);
        let deleted = self.store.delete_user_by_username(username).await;
        if deleted.is_ok() {
            if let Some(account_id) = account_id {
                self.throttle.forget_account(&account_id);
            }
            self.refresh_keeper().await;
        }
        deleted
    }

    pub async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyInfo>, AccountError> {
        if !self.store.exists_or_open() {
            return Err(AccountError::NotFound);
        }
        self.store.list_api_keys(user_id).await
    }

    pub async fn create_api_key(&self, user_id: &str, label: &str) -> Result<CreatedApiKey, AccountError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(AccountError::InvalidInput(
                "API key label is required.".to_string(),
            ));
        }
        if label.chars().count() > 100 {
            return Err(AccountError::InvalidInput(
                "API key label must be 100 characters or fewer.".to_string(),
            ));
        }
        let raw_key = format!("octo_{}", URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()));
        let key_prefix = raw_key.chars().take(12).collect::<String>();
        let key_hash = hash_api_key(&raw_key);
        let key_id = generate_user_id();
        let now_utc = format_utc(self.clock.now());
        self.store
            .create_api_key(
                user_id,
                key_id,
                label.to_string(),
                key_hash,
                key_prefix,
                raw_key,
                now_utc,
            )
            .await
    }

    pub async fn revoke_api_key(&self, user_id: &str, key_id: &str) -> Result<(), AccountError> {
        let now_utc = format_utc(self.clock.now());
        self.store.revoke_api_key(user_id, key_id, now_utc).await
    }

    /// Removes a deleted library's grant rows from `user_library` across all accounts.
    pub async fn remove_library_grant_from_all_users(&self, library_id: i64) -> Result<usize, AccountError> {
        if !self.store.exists_or_open() {
            return Ok(0);
        }
        self.store.remove_library_grant_from_all_users(library_id).await
    }

    /// Direct live check whether `username` exists, is not disabled, and has `is_admin = true`.
    pub async fn is_active_admin(&self, username: &str) -> bool {
        if !self.store.exists_or_open() {
            return false;
        }
        matches!(
            self.store.get_by_username(username).await,
            Ok(Some(user)) if user.is_admin && !user.disabled
        )
    }

    /// Direct live lookup of the username owning an active (non-revoked, non-disabled) API key.
    pub async fn resolve_api_key_username(&self, api_key: &str) -> Option<String> {
        if api_key.is_empty() || !self.store.exists_or_open() {
            return None;
        }
        match self.store.find_active_api_key(api_key).await {
            Ok(Some(matched)) if !matched.user.disabled => Some(matched.user.username),
            _ => None,
        }
    }

    /// Direct live lookup of the username for a valid HS256 JWT (matching `password_epoch` and `!disabled`).
    pub async fn resolve_jwt_username(&self, token: &str) -> Option<String> {
        let now = self.clock.now().timestamp();
        let claims = self.vault.verify_jwt(token, now)?;
        if !self.store.exists_or_open() {
            return None;
        }
        match self.store.get_by_id(&claims.uid).await {
            Ok(Some(user)) if !user.disabled && user.password_epoch == claims.pe => Some(user.username),
            _ => None,
        }
    }

    /// Issues an HS256 JWT for `user` with lifetime `ttl`, binding it to the user's current
    /// `password_epoch` so password resets or disabling invalidate it immediately.
    pub async fn issue_jwt(&self, user: &AuthUser, ttl: Duration) -> Result<String, AccountError> {
        let rec = self
            .store
            .get_by_id(&user.id)
            .await?
            .ok_or(AccountError::NotFound)?;
        let now = self.clock.now().timestamp();
        let exp = now.saturating_add(ttl.as_secs().min(i64::MAX as u64) as i64);
        let claims = JwtClaims {
            iss: JWT_ISSUER.to_string(),
            sub: rec.username,
            uid: rec.id,
            adm: rec.is_admin,
            pe: rec.password_epoch,
            iat: now,
            exp,
        };
        self.vault.sign_jwt(&claims).ok_or(AccountError::VaultUnavailable)
    }

    /// Generates a fresh `(salt, md5_token)` pair from `user`'s sealed password for internal
    /// system/owner Subsonic relays.
    pub async fn subsonic_token_for(&self, user: &AuthUser) -> Option<(String, String)> {
        if !self.store.exists_or_open() {
            return None;
        }
        let rec = self.store.get_by_id(&user.id).await.ok()??;
        let plain = self.vault.open_sealed(&rec.sealed_password)?;
        let salt = hex::encode(rand::random::<[u8; 6]>());
        let token = subsonic_token(&plain, &salt);
        Some((salt, token))
    }

    /// Verifies a plain `(username, password)` pair (for dashboard sign-in) with brute-force
    /// throttling and constant-time comparison.
    pub async fn verify_password(
        &self,
        username: &str,
        password: &str,
        client_ip: IpAddr,
    ) -> AccountAuthOutcome {
        let username = username.trim();
        if username.is_empty() || password.is_empty() {
            return AccountAuthOutcome::MissingCredentials;
        }
        if let Some(wait) = self.throttle.check(client_ip, Some(username)) {
            return AccountAuthOutcome::RateLimited(wait);
        }
        if !self.store.exists_or_open() {
            dummy_password_work(password);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        }
        let Ok(Some(rec)) = self.store.get_by_username(username).await else {
            dummy_password_work(password);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        };
        let Some(stored) = self.vault.open_sealed(&rec.sealed_password) else {
            dummy_password_work(password);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        };
        if !constant_time_eq(stored.as_bytes(), password.as_bytes()) {
            self.failed_sign_in(client_ip, username, &rec, |earlier| {
                constant_time_eq(earlier.as_bytes(), password.as_bytes())
            });
            return AccountAuthOutcome::InvalidCredentials;
        }
        if rec.disabled {
            return AccountAuthOutcome::Disabled;
        }
        self.signed_in(client_ip, username, &rec);
        let now_utc = format_utc(self.clock.now());
        let _ = self.store.touch_last_login(rec.uk, now_utc).await;
        AccountAuthOutcome::Accepted(AuthUser::from(&rec))
    }

    /// Verifies a `SubsonicCredential` directly against `accounts.db` (zero stale cache) using
    /// the real client IP for per-IP rate limiting.
    pub async fn verify_subsonic_credential(
        &self,
        credential: &SubsonicCredential,
        client_ip: IpAddr,
    ) -> AccountAuthOutcome {
        let params = credential.parameters(&[]);
        self.authenticate_params(&params, None, client_ip).await
    }

    /// Authenticates a Subsonic / OpenSubsonic request across all 4 auth mechanisms:
    /// `apiKey`, `jwt` (param or Bearer header), `u`+`t`+`s`, and `u`+`p` (plain or `enc:`).
    pub async fn authenticate_params(
        &self,
        parameters: &IndexMap<String, String>,
        bearer_token: Option<&str>,
        client_ip: IpAddr,
    ) -> AccountAuthOutcome {
        let get = |k: &str| parameters.get(k).map(|v| v.as_str()).filter(|v| !v.is_empty());

        let u = get("u");
        let p = get("p");
        let t = get("t");
        let s = get("s");
        let api_key = get("apiKey");
        let jwt_param = get("jwt");
        let bearer = bearer_token.filter(|v| !v.trim().is_empty());

        // Enforce OpenSubsonic error 43 when multiple auth mechanisms are combined.
        if api_key.is_some() && (u.is_some() || jwt_param.is_some() || p.is_some() || t.is_some()) {
            return AccountAuthOutcome::MultipleAuthMechanisms;
        }
        if jwt_param.is_some() && (u.is_some() || p.is_some() || t.is_some()) {
            return AccountAuthOutcome::MultipleAuthMechanisms;
        }

        // 1. OpenSubsonic API key authentication
        if let Some(api_key) = api_key {
            if let Some(wait) = self.throttle.check(client_ip, None) {
                return AccountAuthOutcome::RateLimited(wait);
            }
            if !self.store.exists_or_open() {
                self.throttle.record_failure(client_ip, None);
                return AccountAuthOutcome::InvalidCredentials;
            }
            let Ok(Some(matched)) = self.store.find_active_api_key(api_key).await else {
                self.throttle.record_failure(client_ip, None);
                return AccountAuthOutcome::InvalidCredentials;
            };
            if matched.user.disabled {
                return AccountAuthOutcome::Disabled;
            }
            if should_touch(&matched.last_used_utc, self.clock.now()) {
                let _ = self
                    .store
                    .touch_api_key_used(&matched.key_id, format_utc(self.clock.now()))
                    .await;
            }
            return AccountAuthOutcome::Accepted(AuthUser {
                api_key_id: Some(matched.key_id.clone()),
                ..AuthUser::from(&matched.user)
            });
        }

        // 2. JWT parameter or Authorization: Bearer token (when no `u` is provided)
        if let Some(jwt) = jwt_param.or_else(|| bearer.filter(|_| u.is_none())) {
            if let Some(wait) = self.throttle.check(client_ip, None) {
                return AccountAuthOutcome::RateLimited(wait);
            }
            let now = self.clock.now().timestamp();
            let Some(claims) = self.vault.verify_jwt(jwt, now) else {
                self.throttle.record_failure(client_ip, None);
                return AccountAuthOutcome::InvalidCredentials;
            };
            if !self.store.exists_or_open() {
                self.throttle.record_failure(client_ip, None);
                return AccountAuthOutcome::InvalidCredentials;
            }
            let Ok(Some(rec)) = self.store.get_by_id(&claims.uid).await else {
                self.throttle.record_failure(client_ip, None);
                return AccountAuthOutcome::InvalidCredentials;
            };
            if rec.password_epoch != claims.pe {
                return AccountAuthOutcome::InvalidCredentials;
            }
            if rec.disabled {
                return AccountAuthOutcome::Disabled;
            }
            return AccountAuthOutcome::Accepted(AuthUser::from(&rec));
        }

        // 3 & 4. Username + token/salt or Username + password
        let Some(username) = u else {
            return AccountAuthOutcome::MissingCredentials;
        };

        let has_token = t.is_some() && s.is_some();
        let has_pass = p.is_some();
        if !has_token && !has_pass {
            return AccountAuthOutcome::MissingCredentials;
        }

        if let Some(wait) = self.throttle.check(client_ip, Some(username)) {
            return AccountAuthOutcome::RateLimited(wait);
        }

        if !self.store.exists_or_open() {
            dummy_subsonic_work(t, s, p);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        }

        let Ok(Some(rec)) = self.store.get_by_username(username).await else {
            dummy_subsonic_work(t, s, p);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        };

        let Some(stored) = self.vault.open_sealed(&rec.sealed_password) else {
            dummy_subsonic_work(t, s, p);
            self.throttle.record_failure(client_ip, Some(username));
            return AccountAuthOutcome::InvalidCredentials;
        };

        if !earlier_passwords::subsonic_sign_in_matches(&stored, t, s, p) {
            self.failed_sign_in(client_ip, username, &rec, |earlier| {
                earlier_passwords::subsonic_sign_in_matches(earlier, t, s, p)
            });
            return AccountAuthOutcome::InvalidCredentials;
        }

        if rec.disabled {
            return AccountAuthOutcome::Disabled;
        }

        self.signed_in(client_ip, username, &rec);
        if should_touch(&rec.last_login_utc, self.clock.now()) {
            let _ = self
                .store
                .touch_last_login(rec.uk, format_utc(self.clock.now()))
                .await;
        }
        AccountAuthOutcome::Accepted(AuthUser::from(&rec))
    }
}

/// Validates a username: 2 to 32 ASCII chars in `[a-zA-Z0-9._-]`, cannot start or end with `.`.
pub fn validate_username(raw: &str) -> Result<&str, AccountError> {
    let name = raw.trim();
    if name.len() < 2 || name.len() > 32 {
        return Err(AccountError::InvalidUsername(
            "Username must be between 2 and 32 characters.".to_string(),
        ));
    }
    if name.starts_with('.') || name.ends_with('.') {
        return Err(AccountError::InvalidUsername(
            "Username cannot start or end with a period.".to_string(),
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(AccountError::InvalidUsername(
            "Username may only contain letters, numbers, periods, underscores, and hyphens.".to_string(),
        ));
    }
    Ok(name)
}

/// Validates a password: at least 8 characters and not blank.
pub fn validate_password(password: &str) -> Result<(), AccountError> {
    if password.chars().count() < MIN_PASSWORD_LEN || password.trim().is_empty() {
        return Err(AccountError::InvalidPassword(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters."
        )));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(AccountError::InvalidPassword("Password is too long.".to_string()));
    }
    Ok(())
}

/// Validates a password a move from Navidrome carries in: the person chose it in Navidrome, so
/// only emptiness and [`MAX_PASSWORD_LEN`] are checked, never [`MIN_PASSWORD_LEN`]. Used only by
/// [`AccountService::create_moved_user`] and [`AccountService::set_moved_password_by_id`].
pub fn validate_moved_password(password: &str) -> Result<(), AccountError> {
    if password.is_empty() {
        return Err(AccountError::InvalidPassword(
            "Password cannot be empty.".to_string(),
        ));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(AccountError::InvalidPassword("Password is too long.".to_string()));
    }
    Ok(())
}

/// Generates a 22-character uniform base62 ID.
pub fn generate_user_id() -> String {
    const ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(22);
    while out.len() < 22 {
        for byte in rand::random::<[u8; 32]>() {
            // 248 = 62 * 4: reject 248..=255 for exact uniformity.
            if byte < 248 {
                out.push(ALPHABET[(byte % 62) as usize] as char);
                if out.len() == 22 {
                    break;
                }
            }
        }
    }
    out
}

fn should_touch(existing: &Option<String>, now: DateTime<Utc>) -> bool {
    let Some(ts) = existing.as_deref() else {
        return true;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return true;
    };
    now - parsed.with_timezone(&Utc) >= TimeDelta::seconds(TOUCH_INTERVAL_SECS)
}

fn dummy_password_work(candidate: &str) {
    let dummy = "octo-dummy-password-for-constant-time-check";
    let _ = constant_time_eq(dummy.as_bytes(), candidate.as_bytes());
}

fn dummy_subsonic_work(t: Option<&str>, s: Option<&str>, p: Option<&str>) {
    if let (Some(token), Some(salt)) = (t, s) {
        let expected = subsonic_token("octo-dummy-password", salt);
        let _ = constant_time_eq(expected.as_bytes(), token.to_ascii_lowercase().as_bytes());
    } else if let Some(raw_p) = p {
        let candidate = decode_subsonic_password(raw_p).unwrap_or_default();
        dummy_password_work(&candidate);
    }
}
