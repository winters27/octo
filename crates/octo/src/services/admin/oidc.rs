//! OpenID Connect (OIDC) Authorization Code Flow with PKCE (S256).
//!
//! Uses only existing workspace crates (`reqwest`, `sha2`, `base64`, `rand`, `url`, `serde_json`,
//! `parking_lot`, `chrono`). Claims are fetched directly from the provider's `userinfo_endpoint`
//! over TLS using the freshly-exchanged `access_token`, and when an `id_token` is returned its
//! `iss`, `aud`, `exp`, `nonce`, and `sub` claims are verified against discovery and `userinfo`.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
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
/// Clock skew tolerance when checking `id_token` `exp` (in seconds).
const EXP_SKEW_SECONDS: i64 = 60;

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
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Vec<String>,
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
        required_groups
            .iter()
            .any(|needed| self.groups.iter().any(|have| have.eq_ignore_ascii_case(needed)))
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

/// Validates that `raw` is a well-formed `http://` or `https://` URL.
pub fn validate_http_url(raw: &str, label: &str) -> Result<Url, OidcError> {
    let parsed = Url::parse(raw.trim()).map_err(|e| OidcError::Discovery(format!("invalid {label}: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(OidcError::Discovery(format!(
            "{label} must use http:// or https://"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(OidcError::Discovery(format!("{label} is missing a host")));
    }
    Ok(parsed)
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
        validate_http_url(normalized, "issuer URL")?;

        let now = Utc::now();
        {
            let guard = self.discovery_cache.lock();
            if let Some(cached) = guard.as_ref()
                && cached.issuer_url == normalized
                && now.signed_duration_since(cached.fetched_at) < TimeDelta::seconds(DISCOVERY_TTL_SECONDS)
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
        validate_http_url(&doc.authorization_endpoint, "authorization_endpoint")?;
        validate_http_url(&doc.token_endpoint, "token_endpoint")?;
        validate_http_url(&doc.userinfo_endpoint, "userinfo_endpoint")?;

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
        let parsed_redirect =
            Url::parse(redirect_uri).map_err(|e| OidcError::InvalidRedirectUri(e.to_string()))?;
        if !matches!(parsed_redirect.scheme(), "http" | "https") {
            return Err(OidcError::InvalidRedirectUri(
                "redirect URI must use http:// or https://".into(),
            ));
        }

        let issuer_url = settings.issuer_url.trim().trim_end_matches('/').to_string();
        let discovery = self.discover(&issuer_url).await?;

        let state = Self::random_token(32);
        let nonce = Self::random_token(32);
        let code_verifier = Self::random_token(32);
        let code_challenge = Self::pkce_challenge(&code_verifier);

        let mut auth_url = validate_http_url(&discovery.authorization_endpoint, "authorization_endpoint")?;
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

        let tokens = self.exchange_code(settings, &discovery, code, &flow).await?;

        let id_claims = match tokens.id_token.as_deref() {
            Some(jwt) if !jwt.is_empty() => {
                let claims = decode_jwt_payload(jwt)?;
                verify_id_token_claims(
                    &claims,
                    &discovery.issuer,
                    settings.client_id.trim(),
                    &flow.nonce,
                    Utc::now().timestamp(),
                )?;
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

        Ok((
            extract_identity(settings, &userinfo, id_claims.as_ref(), userinfo_sub),
            flow.target,
        ))
    }

    async fn exchange_code(
        &self,
        settings: &OidcSettings,
        discovery: &OidcDiscovery,
        code: &str,
        flow: &PendingFlow,
    ) -> Result<TokenResponse, OidcError> {
        let client_id = settings.client_id.trim();
        let secret = settings.client_secret.trim();
        if secret.is_empty() {
            return self
                .post_token_form(&discovery.token_endpoint, client_id, None, code, flow, false)
                .await;
        }

        let mode = settings.effective_client_auth_method();
        let discovery_supports_basic = discovery.token_endpoint_auth_methods_supported.is_empty()
            || discovery
                .token_endpoint_auth_methods_supported
                .iter()
                .any(|m| m.eq_ignore_ascii_case("client_secret_basic"));
        let discovery_supports_post = discovery.token_endpoint_auth_methods_supported.is_empty()
            || discovery
                .token_endpoint_auth_methods_supported
                .iter()
                .any(|m| m.eq_ignore_ascii_case("client_secret_post"));

        match mode {
            "basic" => {
                self.post_token_form(
                    &discovery.token_endpoint,
                    client_id,
                    Some(secret),
                    code,
                    flow,
                    true,
                )
                .await
            }
            "post" => {
                self.post_token_form(
                    &discovery.token_endpoint,
                    client_id,
                    Some(secret),
                    code,
                    flow,
                    false,
                )
                .await
            }
            _ => {
                // "auto": follow RFC 6749 §2.3.1 (client_secret_basic first when supported) and
                // fall back to client_secret_post on 400/401 so both Authelia/Authentik defaults
                // and explicit client_secret_post registrations work without extra config.
                if discovery_supports_basic {
                    match self
                        .post_token_form(
                            &discovery.token_endpoint,
                            client_id,
                            Some(secret),
                            code,
                            flow,
                            true,
                        )
                        .await
                    {
                        Ok(tokens) => Ok(tokens),
                        Err(OidcError::TokenExchange(msg))
                            if discovery_supports_post && (msg.contains("400") || msg.contains("401")) =>
                        {
                            self.post_token_form(
                                &discovery.token_endpoint,
                                client_id,
                                Some(secret),
                                code,
                                flow,
                                false,
                            )
                            .await
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    self.post_token_form(
                        &discovery.token_endpoint,
                        client_id,
                        Some(secret),
                        code,
                        flow,
                        false,
                    )
                    .await
                }
            }
        }
    }

    async fn post_token_form(
        &self,
        token_endpoint: &str,
        client_id: &str,
        client_secret: Option<&str>,
        code: &str,
        flow: &PendingFlow,
        use_basic_auth: bool,
    ) -> Result<TokenResponse, OidcError> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", flow.redirect_uri.as_str()),
            ("code_verifier", flow.code_verifier.as_str()),
        ];

        let mut req = self.http.post(token_endpoint);
        if use_basic_auth && let Some(secret) = client_secret {
            // RFC 6749 §2.3.1: form-urlencoded client_id and client_secret joined by ':'.
            let enc_id: String = url::form_urlencoded::byte_serialize(client_id.as_bytes()).collect();
            let enc_secret: String = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect();
            let encoded = BASE64_STANDARD.encode(format!("{enc_id}:{enc_secret}"));
            req = req.header(reqwest::header::AUTHORIZATION, format!("Basic {encoded}"));
        } else {
            form.push(("client_id", client_id));
            if let Some(secret) = client_secret {
                form.push(("client_secret", secret));
            }
        }

        let token_resp = req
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
        token_resp
            .json()
            .await
            .map_err(|e| OidcError::TokenExchange(e.to_string()))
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

fn verify_id_token_claims(
    claims: &Value,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    now_unix: i64,
) -> Result<(), OidcError> {
    let actual_issuer = claim_string(claims, "iss")
        .ok_or_else(|| OidcError::Verification("id_token is missing 'iss'".into()))?;
    if actual_issuer.trim_end_matches('/') != expected_issuer.trim_end_matches('/') {
        return Err(OidcError::Verification(
            "id_token 'iss' does not match discovery issuer".into(),
        ));
    }

    let aud_matches = match claims.get("aud") {
        Some(Value::String(s)) => s == expected_client_id,
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s == expected_client_id),
        _ => false,
    };
    if !aud_matches {
        return Err(OidcError::Verification(
            "id_token 'aud' does not include configured client_id".into(),
        ));
    }

    if let Some(exp) = claims.get("exp").and_then(Value::as_i64)
        && exp + EXP_SKEW_SECONDS < now_unix
    {
        return Err(OidcError::Verification("id_token has expired".into()));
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

fn claim_string_merged(primary: &Value, fallback: Option<&Value>, key: &str) -> Option<String> {
    claim_string(primary, key).or_else(|| fallback.and_then(|fb| claim_string(fb, key)))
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

fn extract_identity(
    settings: &OidcSettings,
    userinfo: &Value,
    id_claims: Option<&Value>,
    subject: String,
) -> OidcIdentity {
    let email = claim_string_merged(userinfo, id_claims, "email");
    let display_name = claim_string_merged(userinfo, id_claims, "name");
    let username = claim_string_merged(userinfo, id_claims, settings.effective_username_claim())
        .or_else(|| claim_string_merged(userinfo, id_claims, "preferred_username"))
        .or_else(|| email.clone())
        .unwrap_or_else(|| subject.clone());
    let mut groups = extract_groups(userinfo, settings.effective_groups_claim());
    if groups.is_empty()
        && let Some(fb) = id_claims
    {
        groups = extract_groups(fb, settings.effective_groups_claim());
    }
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
    use axum::Router;
    use axum::extract::Form;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Json};
    use axum::routing::{get, post};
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
            redirect_uri: "http://localhost:5274/api/auth/oidc/callback".into(),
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
        require_post_auth: bool,
        last_verifier: Option<String>,
        override_nonce: Option<String>,
        override_issuer: Option<String>,
        override_aud: Option<Value>,
        override_exp: Option<i64>,
        override_userinfo_sub: Option<String>,
        expected_nonce: Option<String>,
        userinfo_groups: Value,
        id_token_groups: Value,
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
                            "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"],
                        }))
                    }
                }),
            )
            .route(
                "/token",
                post({
                    let state = Arc::clone(&state);
                    move |headers: HeaderMap, Form(form): Form<HashMap<String, String>>| {
                        let state = Arc::clone(&state);
                        let base = base_for_token.clone();
                        async move {
                            assert_eq!(form.get("grant_type").map(String::as_str), Some("authorization_code"));
                            let mut st = state.lock().await;
                            let expected_basic = format!(
                                "Basic {}",
                                BASE64_STANDARD.encode("octo-test:secret-123")
                            );
                            let got_basic = headers
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                == Some(expected_basic.as_str());
                            let got_post = form.get("client_id").map(String::as_str) == Some("octo-test")
                                && form.get("client_secret").map(String::as_str) == Some("secret-123");

                            if st.require_post_auth && !got_post {
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({ "error": "invalid_client" })),
                                )
                                    .into_response();
                            }
                            if !got_basic && !got_post {
                                return (
                                    StatusCode::UNAUTHORIZED,
                                    Json(json!({ "error": "invalid_client" })),
                                )
                                    .into_response();
                            }

                            st.last_verifier = form.get("code_verifier").cloned();
                            let iss = st.override_issuer.clone().unwrap_or(base);
                            let aud = st.override_aud.clone().unwrap_or_else(|| json!("octo-test"));
                            let exp = st.override_exp.unwrap_or_else(|| Utc::now().timestamp() + 300);
                            let nonce = st
                                .override_nonce
                                .clone()
                                .or_else(|| st.expected_nonce.clone())
                                .unwrap_or_default();
                            let mut payload = json!({
                                "iss": iss,
                                "sub": "user-123",
                                "aud": aud,
                                "exp": exp,
                                "nonce": nonce,
                            });
                            if !st.id_token_groups.is_null() {
                                payload["groups"] = st.id_token_groups.clone();
                            }
                            let id_token = fake_jwt(payload);
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "tok-abc",
                                    "id_token": id_token,
                                })),
                            )
                                .into_response()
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
                            let mut body = json!({
                                "sub": sub,
                                "preferred_username": "alice",
                                "email": "alice@example.com",
                                "name": "Alice",
                            });
                            if !st.userinfo_groups.is_null() {
                                body["groups"] = st.userinfo_groups.clone();
                            }
                            (StatusCode::OK, Json(body)).into_response()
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
    async fn full_pkce_flow_succeeds_with_basic_and_post_fallback_and_single_use_state() {
        for require_post_auth in [false, true] {
            let idp_state = Arc::new(AsyncMutex::new(FakeIdpState {
                require_post_auth,
                userinfo_groups: json!(["users", "octo-admins"]),
                ..Default::default()
            }));
            let issuer = spawn_fake_idp(Arc::clone(&idp_state)).await;
            let service = OidcService::new(reqwest::Client::new());
            let settings = settings_for(&issuer);

            let auth_url = service
                .begin_login_for(&settings, "http://fallback/callback", OidcTarget::Player)
                .await
                .unwrap();
            let state = query_param(&auth_url, "state");
            let nonce = query_param(&auth_url, "nonce");
            let challenge = query_param(&auth_url, "code_challenge");
            assert_eq!(query_param(&auth_url, "code_challenge_method"), "S256");

            idp_state.lock().await.expected_nonce = Some(nonce);

            let (identity, target) = service
                .complete_login_with_target(&settings, "code-xyz", &state)
                .await
                .unwrap();
            assert_eq!(target, OidcTarget::Player);
            assert_eq!(identity.subject, "user-123");
            assert_eq!(identity.username, "alice");
            assert_eq!(identity.email.as_deref(), Some("alice@example.com"));
            assert!(identity.has_any_group(&["octo-admins".into()]));

            let verifier = idp_state.lock().await.last_verifier.clone().unwrap();
            assert_eq!(OidcService::pkce_challenge(&verifier), challenge);

            // Replaying the same state must fail.
            assert_eq!(
                service.complete_login(&settings, "code-xyz", &state).await,
                Err(OidcError::InvalidState)
            );
        }
    }

    #[tokio::test]
    async fn falls_back_to_id_token_groups_when_userinfo_omits_them() {
        let idp_state = Arc::new(AsyncMutex::new(FakeIdpState {
            id_token_groups: json!(["admins"]),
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

        let identity = service
            .complete_login(&settings, "code-xyz", &state)
            .await
            .unwrap();
        assert!(identity.has_any_group(&["admins".into()]));
    }

    #[tokio::test]
    async fn rejects_mismatched_nonce_issuer_sub_aud_and_expired_token() {
        let cases = [
            FakeIdpState {
                override_nonce: Some("wrong-nonce".into()),
                ..Default::default()
            },
            FakeIdpState {
                override_issuer: Some("https://evil.example".into()),
                ..Default::default()
            },
            FakeIdpState {
                override_userinfo_sub: Some("other-sub".into()),
                ..Default::default()
            },
            FakeIdpState {
                override_aud: Some(json!("someone-else")),
                ..Default::default()
            },
            FakeIdpState {
                override_exp: Some(Utc::now().timestamp() - 3600),
                ..Default::default()
            },
        ];

        for case in cases {
            let idp_state = Arc::new(AsyncMutex::new(case));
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

    #[test]
    fn rejects_non_http_urls() {
        assert!(validate_http_url("javascript:alert(1)", "endpoint").is_err());
        assert!(validate_http_url("file:///etc/passwd", "endpoint").is_err());
        assert!(validate_http_url("https://auth.example.com", "endpoint").is_ok());
    }
}
