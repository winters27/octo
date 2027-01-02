//! Source artwork named by a discovery routing, served before catalog cover searches.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use octo_core::soulseek::soulseek_metadata_service::SoulseekRouting;

use super::i_cover_art_source::ICoverArtSource;
use crate::services::framework::http::client_builder;

/// The largest source image accepted.
pub const MAX_ARTWORK_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ARTWORK_URL: usize = 2048;
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// An absolute `http` or `https` artwork URL with no user info, at most 2048 characters.
pub fn valid_artwork_url(url: &str) -> bool {
    if url.is_empty() || url.len() > MAX_ARTWORK_URL || url.trim() != url {
        return false;
    }
    let Some((_, after_scheme)) = url.split_once(':') else {
        return false;
    };
    let Some(authority) = after_scheme.strip_prefix("//") else {
        return false;
    };
    if authority.is_empty() || authority.starts_with('/') {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub struct SourceArtworkLookup {
    client: reqwest::Client,
    max_bytes: u64,
}

impl SourceArtworkLookup {
    pub fn new() -> Self {
        Self::with_limit(MAX_ARTWORK_BYTES)
    }

    pub fn with_limit(max_bytes: u64) -> Self {
        Self {
            client: client_builder()
                .timeout(FETCH_TIMEOUT)
                .build()
                .expect("the source artwork client builds"),
            max_bytes,
        }
    }
}

impl Default for SourceArtworkLookup {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ICoverArtSource for SourceArtworkLookup {
    fn name(&self) -> &str {
        "source"
    }

    async fn try_fetch(&self, routing: &SoulseekRouting, _background: bool) -> Option<Bytes> {
        let url = routing
            .artwork_url
            .as_deref()
            .map(str::trim)
            .filter(|url| valid_artwork_url(url))?;
        let response = self.client.get(url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.starts_with("image/") {
            return None;
        }
        if response.content_length().is_some_and(|len| len > self.max_bytes) {
            return None;
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if bytes.len() as u64 + chunk.len() as u64 > self.max_bytes {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return None;
        }
        Some(Bytes::from(bytes))
    }
}

#[cfg(test)]
#[path = "source_artwork_lookup_tests.rs"]
mod tests;
