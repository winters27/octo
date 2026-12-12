//! Navidrome's native API (`auth/login`, `api/*`) answered in Octo mode by the in-process library
//! server as a response the catch-all sends on, so a whole list goes out as its rows are read
//! instead of being read whole first.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};

use super::{IncomingRequest, RelayError, SubsonicProxyService, run_local_guarded};

impl SubsonicProxyService {
    /// The native answer in Octo mode; `None` in Navidrome mode (the relay answers) and for every
    /// endpoint that is not Navidrome's native API.
    pub async fn relay_native<I, K, V>(&self, endpoint: &str, parameters: I) -> Option<Response>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let local = Arc::clone(self.local_upstream()?);
        let incoming = self.incoming.as_deref();
        let method = incoming.map_or(Method::GET, |r| r.method.clone());
        let params = self.local_pairs(parameters);
        let headers = self.incoming_headers();
        let body = incoming.and_then(IncomingRequest::raw_body);
        let answer = local.handle_native(endpoint, &method, &params, &headers, body, self.client());
        run_local_guarded(async { Ok::<_, RelayError>(answer.await) })
            .await
            .unwrap_or_else(|_| Some(StatusCode::BAD_GATEWAY.into_response()))
    }
}
