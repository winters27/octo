//! Where the Sendspin player gets its songs: Octo's own `stream` and `getSong`, asked over the
//! loopback as the person who plays, so library songs, songs found online and everything the
//! stream endpoint does for them work as they do in any app.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::Value;

use super::player::Track;
use crate::services::accounts::{AccountService, AuthUser};
use crate::services::connect::types::TrackKind;

/// A song's encoded sound as it arrives.
pub type Body = BoxStream<'static, Result<Bytes, std::io::Error>>;

#[async_trait]
pub trait AudioSource: Send + Sync {
    /// The song `track_id`'s sound, as `username` hears it.
    async fn open(&self, username: &str, track_id: &str) -> anyhow::Result<Body>;
    /// The song's title and the rest, when it is found.
    async fn describe(&self, username: &str, track_id: &str) -> Option<Track>;
}

/// Asks this Octo over the loopback, signed in as the person with a Subsonic token.
pub struct Loopback {
    base: String,
    http: reqwest::Client,
    accounts: Arc<AccountService>,
}

const CLIENT_NAME: &str = "octo-sendspin";

impl Loopback {
    pub fn new(port: u16, accounts: Arc<AccountService>) -> anyhow::Result<Self> {
        let http = crate::services::http_client_factory::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()?;
        Ok(Loopback {
            base: format!("http://127.0.0.1:{port}"),
            http,
            accounts,
        })
    }

    async fn signed(&self, username: &str, endpoint: &str) -> anyhow::Result<reqwest::RequestBuilder> {
        let user = self
            .accounts
            .get_user_by_username(username)
            .await?
            .filter(|user| !user.disabled)
            .ok_or_else(|| anyhow::anyhow!("{username} has no active account"))?;
        let auth = AuthUser {
            id: user.id,
            username: user.username.clone(),
            display_name: user.display_name,
            email: user.email,
            is_admin: user.is_admin,
            roles: user.roles,
            library_ids: user.library_ids,
            api_key_id: None,
        };
        let (salt, token) = self
            .accounts
            .subsonic_token_for(&auth)
            .await
            .ok_or_else(|| anyhow::anyhow!("no sign-in for {username}"))?;
        Ok(self.http.get(format!("{}/rest/{endpoint}", self.base)).query(&[
            ("u", user.username.as_str()),
            ("t", token.as_str()),
            ("s", salt.as_str()),
            ("v", "1.16.1"),
            ("c", CLIENT_NAME),
            ("f", "json"),
        ]))
    }
}

#[async_trait]
impl AudioSource for Loopback {
    async fn open(&self, username: &str, track_id: &str) -> anyhow::Result<Body> {
        let response = self
            .signed(username, "stream")
            .await?
            .query(&[("id", track_id), ("format", "raw")])
            .send()
            .await?;
        let status = response.status();
        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("json") || v.contains("xml"));
        if !status.is_success() || is_json {
            let text = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.pointer("/subsonic-response/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("HTTP {status}"));
            anyhow::bail!("stream refused: {message}");
        }
        Ok(response
            .bytes_stream()
            .map(|piece| piece.map_err(std::io::Error::other))
            .boxed())
    }

    async fn describe(&self, username: &str, track_id: &str) -> Option<Track> {
        let response = self
            .signed(username, "getSong")
            .await
            .ok()?
            .query(&[("id", track_id)])
            .send()
            .await
            .ok()?;
        let value: Value = response.json().await.ok()?;
        let song = value.pointer("/subsonic-response/song")?;
        Some(track_from_song(track_id, song))
    }
}

/// A Subsonic `song` as a queue track.
pub fn track_from_song(track_id: &str, song: &Value) -> Track {
    let text = |name: &str| {
        song.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Track {
        id: track_id.to_string(),
        title: text("title"),
        artist: text("artist"),
        album: text("album"),
        cover_art_id: song.get("coverArt").and_then(Value::as_str).map(str::to_string),
        duration_ms: song.get("duration").and_then(Value::as_u64).unwrap_or(0) * 1000,
        kind: TrackKind::Library,
        described: true,
    }
}
