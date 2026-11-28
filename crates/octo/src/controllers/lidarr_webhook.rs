//! `POST /api/lidarr/webhook`: Lidarr's Webhook connection tells Octo when it imported an
//! album, so a heart waiting on it looks at once, and an album that came in after its heart
//! stopped waiting (or after a restart) is still taken through the download pipeline.
//!
//! Off until `Lidarr:WebhookSecret` is set: until then the address answers 404. Lidarr sends
//! the secret as the password of HTTP Basic authentication (any user name); it is compared in
//! constant time. Wrong passwords are throttled as Family's sign-ins are, per client address and
//! per account from everywhere: after ten wrong ones from an address in fifteen minutes the
//! address gets 429 until the oldest is fifteen minutes old, and strangers who use up the
//! account's tries never hold back the address Lidarr's host is at.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::app::AppState;
use crate::http::routes::RouteSet;
use crate::middleware::client_address::ClientAddress;
use crate::services::admin::SignInThrottle;
use crate::services::lidarr::{LidarrImportEvent, LidarrImportOutcome};

/// The address Lidarr posts to.
pub const WEBHOOK_PATH: &str = "/api/lidarr/webhook";

/// The account the webhook's tries count under in Family's throttle shape.
const WEBHOOK_ACCOUNT: &str = "lidarr-webhook";

/// How long the name of Lidarr's host may take to resolve.
const HOST_LOOKUP: Duration = Duration::from_secs(2);

pub fn routes() -> RouteSet {
    RouteSet::new().route(WEBHOOK_PATH, post(lidarr_webhook))
}

async fn lidarr_webhook(
    State(state): State<AppState>,
    client: Option<Extension<ClientAddress>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let secret = state
        .settings
        .current()
        .lidarr
        .webhook_secret
        .clone()
        .unwrap_or_default();
    if secret.trim().is_empty() {
        return plain(StatusCode::NOT_FOUND, Value::Null);
    }
    let throttle = &state.lidarr_webhook_throttle;
    let address = client.map_or(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        |Extension(ClientAddress(address))| address,
    );
    let bridge = &state.family_bridge;
    let mut keys = bridge.try_keys(&address, &address, WEBHOOK_ACCOUNT, SignInThrottle::MAX_FAILURES);
    let mut waiting = throttle.retry_after_any(keys.keys());
    // The configured Lidarr is known from the start: when strangers have used up the account's
    // tries, the address Lidarr's host is at still gets through.
    if waiting.is_some()
        && !bridge.known.knows(&address, WEBHOOK_ACCOUNT)
        && is_lidarr_host(&state, address).await
    {
        bridge.known.signed_in(&address, WEBHOOK_ACCOUNT);
        keys = bridge.try_keys(&address, &address, WEBHOOK_ACCOUNT, SignInThrottle::MAX_FAILURES);
        waiting = throttle.retry_after_any(keys.keys());
    }
    if let Some(wait) = waiting {
        let mut response = plain(
            StatusCode::TOO_MANY_REQUESTS,
            json!({
                "error": format!(
                    "Too many wrong webhook passwords. Try again in {}.",
                    SignInThrottle::minutes(wait)
                )
            }),
        );
        if let Ok(value) = HeaderValue::from_str(&SignInThrottle::retry_after_seconds(wait).to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    if !authorized(&headers, &secret) {
        throttle.failed_all(keys.keys());
        let mut response = plain(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Wrong webhook password." }),
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Octo\""),
        );
        return response;
    }
    throttle.succeeded(keys.address_key());
    bridge.known.signed_in(&address, WEBHOOK_ACCOUNT);
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return plain(
            StatusCode::BAD_REQUEST,
            json!({ "error": "The body is not JSON." }),
        );
    };
    let event_type = payload
        .get("eventType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match event_type {
        "Test" => {
            info!("Lidarr's webhook test reached Octo");
            plain(StatusCode::OK, json!({ "ok": true }))
        }
        "Download" => {
            let Some(event) = import_event(&payload) else {
                return plain(StatusCode::OK, json!({ "ok": true, "taken": "ignored" }));
            };
            let outcome = state.lidarr_hearts.lidarr_imported(event.clone()).await;
            let taken = match outcome {
                LidarrImportOutcome::Woke => "waiting",
                LidarrImportOutcome::Late => "late",
                LidarrImportOutcome::NotOurs => "ignored",
            };
            if outcome != LidarrImportOutcome::NotOurs {
                info!(
                    "Lidarr imported {} file(s) of '{} - {}' ({})",
                    event.paths.len(),
                    event.artist.as_deref().unwrap_or(""),
                    event.album.as_deref().unwrap_or(""),
                    event.foreign_album_id
                );
            }
            plain(StatusCode::OK, json!({ "ok": true, "taken": taken }))
        }
        // Lidarr's health came back, or it grabbed a release: a heart waiting for its indexers
        // looks whether they search again.
        "HealthRestored" | "Grab" => {
            state.lidarr_hearts.lidarr_health_event();
            plain(StatusCode::OK, json!({ "ok": true }))
        }
        other => {
            if other.is_empty() {
                warn!("Lidarr's webhook sent no eventType");
            }
            plain(StatusCode::OK, json!({ "ok": true, "taken": "ignored" }))
        }
    }
}

/// Whether `address` is where the configured Lidarr is: its host written as an address, or an
/// address its name resolved to in the last minute (a name is looked up only here, when the
/// account's tries are used up, for at most [`HOST_LOOKUP`], and kept for a minute).
async fn is_lidarr_host(state: &AppState, address: IpAddr) -> bool {
    let Some(base) = state.settings.current().lidarr.base_url.clone() else {
        return false;
    };
    let Ok(url) = url::Url::parse(base.trim()) else {
        return false;
    };
    let Some(host) = url.host() else {
        return false;
    };
    let address = address.to_canonical();
    match host {
        url::Host::Ipv4(ip) => IpAddr::V4(ip) == address,
        url::Host::Ipv6(ip) => IpAddr::V6(ip).to_canonical() == address,
        url::Host::Domain(name) => {
            let bridge = &state.family_bridge;
            let found = match bridge.lidarr_host_addresses(name) {
                Some(found) => found,
                None => {
                    let port = url.port_or_known_default().unwrap_or(80);
                    let looked_up =
                        tokio::time::timeout(HOST_LOOKUP, tokio::net::lookup_host((name, port))).await;
                    let Ok(Ok(found)) = looked_up else {
                        return false;
                    };
                    let found: Vec<IpAddr> = found.map(|found| found.ip().to_canonical()).collect();
                    bridge.remember_lidarr_host(name, found.clone());
                    found
                }
            };
            found.contains(&address)
        }
    }
}

/// The import a Download payload describes: the album (singular `album`, with `mbId`), the
/// paths of `trackFiles`, `isUpgrade`, and the download it came from (`downloadId`) and its
/// client (`downloadClient`, left out for a folder import). None without an album id.
pub fn import_event(payload: &Value) -> Option<LidarrImportEvent> {
    let album = payload.get("album")?;
    let foreign_album_id = album
        .get("mbId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_string();
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
    let paths = payload
        .get("trackFiles")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.get("path").and_then(Value::as_str))
                .filter(|path| !path.trim().is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let present = |value: Option<&Value>| text(value).filter(|value| !value.trim().is_empty());
    Some(LidarrImportEvent {
        foreign_album_id,
        artist: text(payload.get("artist").and_then(|artist| artist.get("name"))),
        album: text(album.get("title")),
        paths,
        is_upgrade: payload.get("isUpgrade").and_then(Value::as_bool).unwrap_or(false),
        download_id: present(payload.get("downloadId")),
        download_client: present(payload.get("downloadClient")),
    })
}

/// Whether the request carries HTTP Basic credentials whose password is the secret. Both are
/// hashed first, so the comparison takes the same time whatever was sent.
pub fn authorized(headers: &HeaderMap, secret: &str) -> bool {
    let Some(sent) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, rest) = value.trim().split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("basic")
                .then(|| rest.trim().to_string())
        })
        .and_then(|encoded| base64::engine::general_purpose::STANDARD.decode(encoded).ok())
    else {
        return false;
    };
    let password = match sent.iter().position(|&b| b == b':') {
        Some(colon) => &sent[colon + 1..],
        None => return false,
    };
    let sent_hash = Sha256::digest(password);
    let secret_hash = Sha256::digest(secret.as_bytes());
    sent_hash
        .iter()
        .zip(secret_hash.iter())
        .fold(0u8, |differs, (a, b)| differs | (a ^ b))
        == 0
}

fn plain(status: StatusCode, body: Value) -> Response {
    let mut response = if body.is_null() {
        Response::new(Body::empty())
    } else {
        let mut response = Response::new(Body::from(body.to_string()));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        response
    };
    *response.status_mut() = status;
    response
}

#[cfg(test)]
#[path = "lidarr_webhook_tests.rs"]
mod tests;
