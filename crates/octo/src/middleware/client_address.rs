//! Who is asking, worked out once per request, before anything else looks at it. The address
//! Octo can vouch for goes on the request as a [`ClientAddress`]: the person behind the trusted
//! proxies (`Family:TrustedProxies`, read with the one rule `client_origin` applies), else the
//! peer that connected, whatever headers it sent. Everything that makes a call for a person
//! (the relays to Navidrome, the player keys, the sign-in throttles) reads it from here.
//!
//! A proxy beside Octo that the setting does not list is noted too, so the dashboard can say
//! which address to add.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Extensions, HeaderMap};
use axum::middleware::Next;
use axum::response::Response;
use octo_core::family::device::client_origin;

use crate::app::AppState;

/// The address of the person making the request, as Octo can vouch for it. Not on a request that
/// came with no connection (a test's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientAddress(pub IpAddr);

impl ClientAddress {
    /// The client of a request, from its extensions; `None` when it has none.
    pub fn of(extensions: &Extensions) -> Option<IpAddr> {
        extensions.get::<ClientAddress>().map(|client| client.0)
    }
}

/// Every `X-Forwarded-For` line of a request, joined with commas in the order they arrived, or
/// `None` when it has none. A proxy that adds its own line instead of extending the first one
/// is read the same as one that extends it.
pub fn forwarded_for(headers: &HeaderMap) -> Option<String> {
    let lines: Vec<String> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
    (!lines.is_empty()).then(|| lines.join(","))
}

/// The first layer of the pipeline: puts the [`ClientAddress`] on the request, and notes a proxy
/// Octo does not trust.
pub async fn client_address(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    if let Some(peer) = peer {
        let settings = state.settings.current();
        let origin = client_origin(
            peer,
            forwarded_for(req.headers()).as_deref(),
            &settings.family.trusted_proxy_list(),
            &settings.family.home_network_list(),
        );
        if let Some(proxy) = origin.untrusted_proxy {
            state.family_bridge.note_untrusted_proxy(proxy);
        }
        req.extensions_mut().insert(ClientAddress(origin.peer));
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_forwarded_for_line_is_joined_in_the_order_it_arrived() {
        let mut headers = HeaderMap::new();
        assert_eq!(forwarded_for(&headers), None);
        headers.append("x-forwarded-for", "192.168.1.5".parse().expect("a value"));
        headers.append(
            "x-forwarded-for",
            "198.51.100.7, 10.0.0.2".parse().expect("a value"),
        );
        assert_eq!(
            forwarded_for(&headers).as_deref(),
            Some("192.168.1.5,198.51.100.7, 10.0.0.2")
        );
    }
}
