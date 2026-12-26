//! OpenID Connect (OIDC) Authorization Code Flow with PKCE (S256).
//!
//! Uses only existing workspace crates (`reqwest`, `sha2`, `base64`, `rand`, `url`, `serde_json`,
//! `parking_lot`, `chrono`). Claims are fetched directly from the provider's `userinfo_endpoint`
//! over TLS using the freshly-exchanged `access_token`, and when an `id_token` is returned its
//! `iss`, `nonce`, and `sub` claims are cross-checked against discovery and `userinfo`.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, TimeDelta, Utc};
use octo_core::settings::OidcSettings;
use parking_lot::Mutex;
use rand::Rng;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

/// How long an in-flight OIDC login (`state` + `nonce` + PKCE `code_verifier`) stays valid.
const FLOW_TTL_SECONDS: i64 = 300;
/// Cap on simultaneous pending flows so unauthenticated hits cannot exhaust memory.
const MAX_PENDING_FLOWS: usize = 256;
/// How long cached provider discovery metadata is reused.
const DISCOVERY_TTL_SECONDS: i64 = 3600;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OidcError {
    #[error("OIDC sign-in is not enabled.")]
    Disabled,
    #[error("OIDC discovery failed: {0}")]
    Discovery(String),
    #[error("OIDC sign-in state is missing, expired, or already used.")]
    InvalidState,
    #[error("OIDC token exchange failed: {0}")]
    TokenExchange(String),
    #[error("OIDC userinfo request failed: {0}")]
    UserInfo(String),
    #[error("OIDC identity verification failed: {0}")]
    Verification(String),
    #[error("Invalid OIDC redirect URI: {0}")]
    InvalidRedirectUri(String),
}

#[derive(Debug, Clone, Deserialize)]
pub struct OidcDiscovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcIdentity {
    pub subject: String,
    pub username: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub groups: Vec<String>,
}

impl OidcIdentity {
    /// True if any of the user's groups matches one of `required_groups` (ASCII case-insensitive).
    pub fn has_any_group(&self, required_groups: &[String]) -> bool {
        required_groups.iter().any(|needed| {
            self.groups
                .iter()
                .any(|have| have.eq_ignore_ascii_case(needed))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidcTarget {
    Admin,
    Player,
}

#[derive(Debug, Clone)]
struct PendingFlow {
    nonce: String,
    code_verifier: String,
    redirect_uri: String,
    issuer_url: String,
    target: OidcTarget,
    created_at: DateTime<Utc>,
}

struct CachedDiscovery {
    issuer_url: String,
    doc: OidcDiscovery,
    fetched_at: DateTime<Utc>,
}

pub struct OidcService {
    http: reqwest::Client,
    pending: Mutex<HashMap<String, PendingFlow>>,
    discovery_cache: Mutex<Option<CachedDiscovery>>,
}

impl OidcService {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            pending: Mutex::new(HashMap::new()),
            discovery_cache: Mutex::new(None),
        }
    }

    /// Generates a URL-safe random token (`num_bytes` bytes of entropy).
    fn random_token(num_bytes: usize) -> String {
        let mut buf = vec![0u8; num_bytes];
        rand::rng().fill_bytes(&mut buf);
        URL_SAFE_NO_PAD.encode(buf)
    }

    /// Computes the RFC 7636 S256 PKCE `code_challenge` for `code_verifier`.
    pub fn pkce_challenge(code_verifier: &str) -> String {
        let digest = Sha256::digest(code_verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }

    /// Fetches (or reuses cached) OIDC discovery metadata from `{issuer}/.well-known/openid-configuration`.
    pub async fn discover(&self, issuer_url: &str) -> Result<OidcDiscovery, OidcError> {
        let normalized = issuer_url.trim().trim_end_matches('/');
        if normalized.is_empty() {
            return Err(OidcError::Discovery("issuer URL is empty".into()));
        }

        let now = Utc::now();
        {
            let guard = self.discovery_cache.lock();
            if let Some(cached) = guard.as_ref()
                && cached.issuer_url == normalized
                && now.signed_duration_since(cached.fetched_at)
                    < TimeDelta::seconds(DISCOVERY_TTL_SECONDS)
            {
                return Ok(cached.doc.clone());
            }
        }

        let discovery_url = format!("{normalized}/.well-known/openid-configuration");
        let resp = self
            .http
            .get(&discovery_url)
            .send()
            .await
            .map_err(|e| OidcError::Discovery(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(OidcError::Discovery(format!(
                "provider returned HTTP {}",
                resp.status()
            )));
        }
        let doc: OidcDiscovery = resp
            .json()
            .await
            .map_err(|e| OidcError::Discovery(e.to_string()))?;
        if doc.authorization_endpoint.trim().is_empty()
            || doc.token_endpoint.trim().is_empty()
            || doc.userinfo_endpoint.trim().is_empty()
        {
            return Err(OidcError::Discovery(
                "discovery document is missing required endpoints".into(),
            ));
        }

        *self.discovery_cache.lock() = Some(CachedDiscovery {
            issuer_url: normalized.to_string(),
            doc: doc.clone(),
            fetched_at: now,
        });
        Ok(doc)
    }

    /// Starts an Authorization Code + PKCE flow for the admin dashboard.
    pub async fn begin_login(
        &self,
        settings: &OidcSettings,
        fallback_redirect_uri: &str,
    ) -> Result<Url, OidcError> {
        self.begin_login_for(settings, fallback_redirect_uri, OidcTarget::Admin)
            .await
    }

    /// Starts an Authorization Code + PKCE flow for `target` (Admin dashboard or Web player)
    /// and returns the URL to redirect the browser to.
    pub async fn begin_login_for(
        &self,
        settings: &OidcSettings,
        fallback_redirect_uri: &str,
        target: OidcTarget,
    ) -> Result<Url, OidcError> {
        if !settings.is_configured() {
            return Err(OidcError::Disabled);
        }
        let redirect_uri = if settings.redirect_uri.trim().is_empty() {
            fallback_redirect_uri.trim()
        } else {
            settings.redirect_uri.trim()
        };
        Url::parse(redirect_uri).map_err(|e| OidcError::InvalidRedirectUri(e.to_string()))?;

        let issuer_url = settings.issuer_url.trim().trim_end_matches('/').to_string();
        let discovery = self.discover(&issuer_url).await?;

        let state = Self::random_token(32);
        let nonce = Self::random_token(32);
        let code_verifier = Self::random_token(32);
        let code_challenge = Self::pkce_challenge(&code_verifier);

        let mut auth_url = Url::parse(&discovery.authorization_endpoint)
            .map_err(|e| OidcError::Discovery(format!("invalid authorization_endpoint: {e}")))?;
        auth_url
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", settings.client_id.trim())
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", settings.effective_scopes())
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");

        self.store_pending(
            state,
            PendingFlow {
                nonce,
                code_verifier,
                redirect_uri: redirect_uri.to_string(),
                issuer_url,
                target,
                created_at: Utc::now(),
            },
        );
        Ok(auth_url)
    }

    /// Consumes the single-use `state`, exchanges `code` at `token_endpoint` using PKCE, fetches
    /// verified claims from `userinfo_endpoint`, and cross-checks `id_token` when present.
    pub async fn complete_login(
        &self,
        settings: &OidcSettings,
        code: &str,
        state: &str,
    ) -> Result<OidcIdentity, OidcError> {
        self.complete_login_with_target(settings, code, state)
            .await
            .map(|(identity, _)| identity)
    }

    /// Same as [`Self::complete_login`], also returning which surface (`Admin` or `Player`)
    /// initiated the flow so a single callback URL can serve both.
    pub async fn complete_login_with_target(
        &self,
        settings: &OidcSettings,
        code: &str,
        state: &str,
    ) -> Result<(OidcIdentity, OidcTarget), OidcError> {
        if !settings.is_configured() {
            return Err(OidcError::Disabled);
        }
        let flow = self.take_pending(state)?;
        let discovery = self.discover(&flow.issuer_url).await?;

        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", flow.redirect_uri.as_str()),
            ("client_id", settings.client_id.trim()),
            ("code_verifier", flow.code_verifier.as_str()),
        ];
        let secret = settings.client_secret.trim();
        if !secret.is_empty() {
            form.push(("client_secret", secret));
        }

        let token_resp = self
            .http
            .post(&discovery.token_endpoint)
            .form(&form)
            .send()
            .await
            .map_err(|e| OidcError::TokenExchange(e.to_string()))?;
        if !token_resp.status().is_success() {
            return Err(OidcError::TokenExchange(format!(
                "provider returned HTTP {}",
                token_resp.status()
            )));
        }
        let tokens: TokenResponse = token_resp
            .json()
            .await
            .map_err(|e| OidcError::TokenExchange(e.to_string()))?;

        let id_claims = match tokens.id_token.as_deref() {
            Some(jwt) if !jwt.is_empty() => {
                let claims = decode_jwt_payload(jwt)?;
                verify_id_token_claims(&claims, &discovery.issuer, &flow.nonce)?;
                Some(claims)
            }
            _ => None,
        };

        let userinfo_resp = self
            .http
            .get(&discovery.userinfo_endpoint)
            .bearer_auth(&tokens.access_token)
            .send()
            .await
            .map_err(|e| OidcError::UserInfo(e.to_string()))?;
        if !userinfo_resp.status().is_success() {
            return Err(OidcError::UserInfo(format!(
                "provider returned HTTP {}",
                userinfo_resp.status()
            )));
        }
        let userinfo: Value = userinfo_resp
            .json()
            .await
            .map_err(|e| OidcError::UserInfo(e.to_string()))?;

        let userinfo_sub = claim_string(&userinfo, "sub")
            .ok_or_else(|| OidcError::Verification("userinfo response is missing 'sub'".into()))?;
        if let Some(ref claims) = id_claims
            && let Some(id_sub) = claim_string(claims, "sub")
            && id_sub != userinfo_sub
        {
            return Err(OidcError::Verification(
                "userinfo 'sub' does not match id_token 'sub'".into(),
            ));
        }

        Ok((extract_identity(settings, &userinfo, userinfo_sub), flow.target))
    }

    fn store_pending(&self, state: String, flow: PendingFlow) {
        let now = Utc::now();
        let mut guard = self.pending.lock();
        guard.retain(|_, f| now.signed_duration_since(f.created_at) < TimeDelta::seconds(FLOW_TTL_SECONDS));
        if guard.len() >= MAX_PENDING_FLOWS
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, f)| f.created_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(state, flow);
    }

    fn take_pending(&self, state: &str) -> Result<PendingFlow, OidcError> {
        let mut guard = self.pending.lock();
        let Some(flow) = guard.remove(state) else {
            return Err(OidcError::InvalidState);
        };
        if Utc::now().signed_duration_since(flow.created_at) >= TimeDelta::seconds(FLOW_TTL_SECONDS) {
            return Err(OidcError::InvalidState);
        }
        Ok(flow)
    }
}

fn decode_jwt_payload(jwt: &str) -> Result<Value, OidcError> {
    let mut parts = jwt.split('.');
    let _header = parts.next();
    let payload = parts
        .next()
        .ok_or_else(|| OidcError::Verification("malformed id_token".into()))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| OidcError::Verification(format!("invalid id_token payload encoding: {e}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| OidcError::Verification(format!("invalid id_token payload JSON: {e}")))
}

fn verify_id_token_claims(claims: &Value, expected_issuer: &str, expected_nonce: &str) -> Result<(), OidcError> {
    let actual_issuer = claim_string(claims, "iss")
        .ok_or_else(|| OidcError::Verification("id_token is missing 'iss'".into()))?;
    if actual_issuer.trim_end_matches('/') != expected_issuer.trim_end_matches('/') {
        return Err(OidcError::Verification(
            "id_token 'iss' does not match discovery issuer".into(),
        ));
    }
    let actual_nonce = claim_string(claims, "nonce")
        .ok_or_else(|| OidcError::Verification("id_token is missing 'nonce'".into()))?;
    if actual_nonce != expected_nonce {
        return Err(OidcError::Verification(
            "id_token 'nonce' does not match request nonce".into(),
        ));
    }
    Ok(())
}

fn claim_string(claims: &Value, key: &str) -> Option<String> {
    claims
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_groups(claims: &Value, groups_claim: &str) -> Vec<String> {
    match claims.get(groups_claim) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn extract_identity(settings: &OidcSettings, userinfo: &Value, subject: String) -> OidcIdentity {
    let email = claim_string(userinfo, "email");
    let display_name = claim_string(userinfo, "name");
    let username = claim_string(userinfo, settings.effective_username_claim())
        .or_else(|| claim_string(userinfo, "preferred_username"))
        .or_else(|| email.clone())
        .unwrap_or_else(|| subject.clone());
    let groups = extract_groups(userinfo, settings.effective_groups_claim());
    OidcIdentity {
        subject,
        username,
        email,
        display_name,
        groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Form;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Json};
    use axum::routing::{get, post};
    use axum::Router;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Mutex as AsyncMutex;

    fn settings_for(issuer_url: &str) -> OidcSettings {
        OidcSettings {
            enabled: true,
            provider_name: "Authelia".into(),
            issuer_url: issuer_url.into(),
            client_id: "octo-test".into(),
            client_secret: "secret-123".into(),
            redirect_uri: "http://localhost:5274/api/admin/auth/oidc/callback".into(),
            ..Default::default()
        }
    }

    fn fake_jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{header}.{body}.sig")
    }

    #[derive(Default)]
    struct FakeIdpState {
        last_verifier: Option<String>,
        override_nonce: Option<String>,
        override_issuer: Option<String>,
        override_userinfo_sub: Option<String>,
        expected_nonce: Option<String>,
        groups: Value,
    }

    async fn spawn_fake_idp(state: Arc<AsyncMutex<FakeIdpState>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_for_discovery = base.clone();
        let base_for_token = base.clone();

        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let base = base_for_discovery.clone();
                    async move {
                        Json(json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"),
                            "userinfo_endpoint": format!("{base}/userinfo"),
                        }))
                    }
                }),
            )
            .route(
                "/token",
                post({
                    let state = Arc::clone(&state);
                    move |Form(form): Form<HashMap<String, String>>| {
                        let state = Arc::clone(&state);
                        let base = base_for_token.clone();
                        async move {
                            assert_eq!(form.get("grant_type").map(String::as_str), Some("authorization_code"));
                            assert_eq!(form.get("client_id").map(String::as_str), Some("octo-test"));
                            assert_eq!(form.get("client_secret").map(String::as_str), Some("secret-123"));
                            let mut st = state.lock().await;
                            st.last_verifier = form.get("code_verifier").cloned();
                            let iss = st.override_issuer.clone().unwrap_or(base);
                            let nonce = st
                                .override_nonce
                                .clone()
                                .or_else(|| st.expected_nonce.clone())
                                .unwrap_or_default();
                            let id_token = fake_jwt(json!({
                                "iss": iss,
                                "sub": "user-123",
                                "nonce": nonce,
                            }));
                            Json(json!({
                                "access_token": "tok-abc",
                                "id_token": id_token,
                            }))
                        }
                    }
                }),
            )
            .route(
                "/userinfo",
                get({
                    let state = Arc::clone(&state);
                    move |headers: HeaderMap| {
                        let state = Arc::clone(&state);
                        async move {
                            if headers.get("authorization").and_then(|v| v.to_str().ok())
                                != Some("Bearer tok-abc")
                            {
                                return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "bad token" })))
                                    .into_response();
                            }
                            let st = state.lock().await;
                            let sub = st
                                .override_userinfo_sub
                                .clone()
                                .unwrap_or_else(|| "user-123".into());
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "sub": sub,
                                    "preferred_username": "alice",
                                    "email": "alice@example.com",
                                    "name": "Alice",
                                    "groups": st.groups,
                                })),
                            )
                                .into_response()
                        }
                    }
                }),
            );

        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    fn query_param(url: &Url, key: &str) -> String {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .unwrap()
    }

    #[tokio::test]
    async fn full_pkce_flow_succeeds_and_state_is_single_use() {
        let idp_state = Arc::new(AsyncMutex::new(FakeIdpState {
            groups: json!(["users", "octo-admins"]),
            ..Default::default()
        }));
        let issuer = spawn_fake_idp(Arc::clone(&idp_state)).await;
        let service = OidcService::new(reqwest::Client::new());
        let settings = settings_for(&issuer);

        let auth_url = service
            .begin_login(&settings, "http://fallback/callback")
            .await
            .unwrap();
        let state = query_param(&auth_url, "state");
        let nonce = query_param(&auth_url, "nonce");
        let challenge = query_param(&auth_url, "code_challenge");
        assert_eq!(query_param(&auth_url, "code_challenge_method"), "S256");

        idp_state.lock().await.expected_nonce = Some(nonce);

        let identity = service
            .complete_login(&settings, "code-xyz", &state)
            .await
            .unwrap();
        assert_eq!(identity.subject, "user-123");
        assert_eq!(identity.username, "alice");
        assert_eq!(identity.email.as_deref(), Some("alice@example.com"));
        assert!(identity.has_any_group(&["octo-admins".into()]));

        // Verify PKCE challenge matches the verifier sent to /token.
        let verifier = idp_state.lock().await.last_verifier.clone().unwrap();
        assert_eq!(OidcService::pkce_challenge(&verifier), challenge);

        // Replaying the same state must fail.
        assert_eq!(
            service.complete_login(&settings, "code-xyz", &state).await,
            Err(OidcError::InvalidState)
        );
    }

    #[tokio::test]
    async fn rejects_mismatched_nonce_issuer_and_sub() {
        for (override_nonce, override_issuer, override_sub) in [
            (Some("wrong-nonce".into()), None, None),
            (None, Some("https://evil.example".into()), None),
            (None, None, Some("other-sub".into())),
        ] {
            let idp_state = Arc::new(AsyncMutex::new(FakeIdpState {
                override_nonce,
                override_issuer,
                override_userinfo_sub: override_sub,
                groups: json!(["admins"]),
                ..Default::default()
            }));
            let issuer = spawn_fake_idp(Arc::clone(&idp_state)).await;
            let service = OidcService::new(reqwest::Client::new());
            let settings = settings_for(&issuer);

            let auth_url = service
                .begin_login(&settings, "http://fallback/callback")
                .await
                .unwrap();
            let state = query_param(&auth_url, "state");
            idp_state.lock().await.expected_nonce = Some(query_param(&auth_url, "nonce"));

            let err = service
                .complete_login(&settings, "code-xyz", &state)
                .await
                .unwrap_err();
            assert!(matches!(err, OidcError::Verification(_)), "got {err:?}");
        }
    }
}
