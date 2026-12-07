//! Submits listens to ListenBrainz, and checks a listener's token for the dashboard.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use octo_core::common::{dotnet, octo_user_agent};
use octo_core::json::element::{get_boolean, get_string, try_get_property};
use octo_core::settings::SettingsStore;
use parking_lot::Mutex;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use crate::services::family::MemberCredentials;
use crate::services::framework::HttpAnswer;
use crate::services::framework::http::client_builder;
use crate::services::http_client_factory::{connect_failure_message, timeout_message};

/// The last submission failure seen for one listener, cleared as soon as a submission or
/// token update succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmissionTrouble {
    pub status: Option<u16>,
    pub kind: String,
    pub message: String,
    pub at_utc: String,
}

/// The token check's answer: whether the token is valid, whose it is, and what to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenValidation {
    pub valid: bool,
    pub user_name: Option<String>,
    pub detail: String,
}

impl TokenValidation {
    fn refused(detail: impl Into<String>) -> Self {
        Self {
            valid: false,
            user_name: None,
            detail: detail.into(),
        }
    }
}

/// Submits listens to ListenBrainz for plays of external tracks. One call per
/// completed play, best effort: a failure is logged and never reaches the client,
/// because a listen is a record of something that already happened.
pub struct ListenBrainzService {
    http: reqwest::Client,
    submit_url: String,
    validate_url: String,
    /// The ListenBrainz settings: read at every use.
    settings: Arc<SettingsStore>,
    version: &'static str,
    /// Which listeners are family members Octo manages, once the app hands it over.
    members: OnceLock<Arc<MemberCredentials>>,
    /// The latest submission trouble per listener (keyed by lowercased username), so Admin and
    /// Family pages can show a plain warning when a token is rejected or rate-limited.
    troubles: Mutex<HashMap<String, (String, SubmissionTrouble)>>,
}

impl ListenBrainzService {
    pub const CLIENT_NAME: &'static str = "listenbrainz";
    pub const API_BASE: &'static str = "https://api.listenbrainz.org";

    /// Listens are records of plays that already happened; a slow ListenBrainz must not
    /// hold a scrobble response or a radio stream, so the client is short-fused.
    pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new(settings: Arc<SettingsStore>) -> Self {
        let http = client_builder()
            .timeout(Self::CLIENT_TIMEOUT)
            .build()
            .expect("the ListenBrainz client builds");
        Self::with_parts(http, Self::API_BASE, settings)
    }

    /// A service that talks to another host: a test's mock server. `api_base` is the part
    /// before `/1/submit-listens`.
    pub fn with_parts(http: reqwest::Client, api_base: &str, settings: Arc<SettingsStore>) -> Self {
        let base = api_base.trim_end_matches('/');
        Self {
            http,
            submit_url: format!("{base}/1/submit-listens"),
            validate_url: format!("{base}/1/validate-token"),
            settings,
            // The assembly's informational version, without its +sha.
            version: octo_user_agent::version(),
            members: OnceLock::new(),
            troubles: Mutex::new(HashMap::new()),
        }
    }

    /// Last submission trouble recorded for `username`, if any.
    pub fn trouble_for(&self, username: &str) -> Option<SubmissionTrouble> {
        self.troubles
            .lock()
            .get(&username.trim().to_lowercase())
            .map(|(_, trouble)| trouble.clone())
    }

    /// Every listener that currently has a recorded submission trouble, keyed by their username.
    pub fn all_troubles(&self) -> HashMap<String, SubmissionTrouble> {
        self.troubles
            .lock()
            .values()
            .map(|(user, trouble)| (user.clone(), trouble.clone()))
            .collect()
    }

    /// Clears any recorded submission trouble for `username` (e.g. after a successful submission,
    /// token validation, or token update/removal).
    pub fn clear_trouble(&self, username: &str) {
        self.troubles.lock().remove(&username.trim().to_lowercase());
    }

    /// Clears recorded submission trouble for `username` only when `kind` is allowed to replace it.
    /// A successful `playing_now` never clears a failed completed `listen` trouble, because a
    /// song-start update succeeding seconds later must not hide a lost play.
    fn clear_trouble_for_kind(&self, username: &str, kind: &str) {
        let key = username.trim().to_lowercase();
        let mut troubles = self.troubles.lock();
        if let Some((_, existing)) = troubles.get(&key)
            && kind == "playing_now"
            && existing.kind == "listen"
        {
            return;
        }
        troubles.remove(&key);
    }

    fn record_trouble(&self, username: &str, status: Option<u16>, kind: &str, message: String) {
        let user = username.trim();
        if user.is_empty() {
            return;
        }
        let key = user.to_lowercase();
        let mut troubles = self.troubles.lock();
        if troubles.len() >= 256 && !troubles.contains_key(&key) {
            return;
        }
        troubles.insert(
            key,
            (
                user.to_string(),
                SubmissionTrouble {
                    status,
                    kind: kind.to_string(),
                    message,
                    at_utc: octo_core::json::datetime::format_utc(&Utc::now()),
                },
            ),
        );
    }

    /// Hands over who the family's members are: with Family on, a member Octo manages
    /// uses their own token or none, never the default one.
    pub fn use_member_credentials(&self, members: Arc<MemberCredentials>) {
        let _ = self.members.set(members);
    }

    /// The token for this listener.
    fn token_for(&self, username: &str) -> Option<String> {
        let managed = self.members.get().is_some_and(|m| m.is_member(username));
        self.settings
            .current()
            .listen_brainz
            .token_for_listener(username, managed)
    }

    /// True when this listener has a token and submission is switched on.
    pub fn is_enabled_for(&self, username: &str) -> bool {
        self.token_for(username).is_some()
    }

    /// True when Octo should also submit plays of library songs to ListenBrainz (leave on unless
    /// listeners linked ListenBrainz in Navidrome's own settings).
    pub fn takes_library_plays(&self) -> bool {
        self.settings.current().listen_brainz.submit_library_plays
    }

    /// Records one completed play. Returns true when ListenBrainz accepted it, false
    /// when nothing was sent (no token) or the submission failed.
    pub async fn submit_listen(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        listened_at_utc: DateTime<Utc>,
    ) -> bool {
        self.submit_proven_listen(
            username,
            artist,
            title,
            album,
            duration_seconds,
            listened_at_utc,
            None,
        )
        .await
    }

    /// Sends a `playing_now` update for a track that just started playing. Uses the same
    /// `track_metadata` as a completed listen, without `listened_at`.
    pub async fn submit_playing_now(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> bool {
        let Some(token) = self.token_for(username) else {
            return false;
        };
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return false;
        }
        let metadata = self.track_metadata(artist, title, album, duration_seconds, proven);
        let body = octo_core::json::to_string(&json!({
            "listen_type": "playing_now",
            "payload": [{
                "track_metadata": Value::Object(metadata),
            }],
        }));
        self.post_submission(username, &token, artist, title, "playing_now", body)
            .await
    }

    /// [`Self::submit_listen`] with the ids a proof by sound tied to the very video the listener
    /// heard: the recording, its artists and, when exactly one is known, its ISRC.
    #[allow(clippy::too_many_arguments)] // the listen's facts and its proven ids
    pub async fn submit_proven_listen(
        &self,
        username: &str,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        listened_at_utc: DateTime<Utc>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> bool {
        let Some(token) = self.token_for(username) else {
            return false;
        };
        if dotnet::is_blank(artist) || dotnet::is_blank(title) {
            return false;
        }
        let metadata = self.track_metadata(artist, title, album, duration_seconds, proven);
        let body = octo_core::json::to_string(&json!({
            "listen_type": "single",
            "payload": [{
                "listened_at": listened_at_utc.timestamp(),
                "track_metadata": Value::Object(metadata),
            }],
        }));
        self.post_submission(username, &token, artist, title, "listen", body)
            .await
    }

    fn track_metadata(
        &self,
        artist: &str,
        title: &str,
        album: Option<&str>,
        duration_seconds: Option<i32>,
        proven: Option<&octo_core::soulseek::ProvenIds>,
    ) -> Map<String, Value> {
        let mut additional = Map::new();
        additional.insert("media_player".into(), json!("Octo"));
        additional.insert("submission_client".into(), json!("Octo"));
        additional.insert("submission_client_version".into(), json!(self.version));
        if let Some(duration) = duration_seconds.filter(|d| *d > 0) {
            // A 32-bit multiplication that wraps on overflow.
            additional.insert("duration_ms".into(), json!(duration.wrapping_mul(1000)));
        }
        if let Some(proven) = proven {
            if let Some(recording) = proven.recording.as_deref().filter(|id| !id.trim().is_empty()) {
                additional.insert("recording_mbid".into(), json!(recording));
            }
            if !proven.artist_ids.is_empty() {
                additional.insert("artist_mbids".into(), json!(proven.artist_ids));
            }
            if let [isrc] = proven.isrcs.as_slice() {
                additional.insert("isrc".into(), json!(isrc));
            }
        }
        let mut metadata = Map::new();
        metadata.insert("artist_name".into(), json!(artist.trim()));
        metadata.insert("track_name".into(), json!(title.trim()));
        metadata.insert("additional_info".into(), Value::Object(additional));
        if let Some(album) = album.filter(|a| !dotnet::is_blank(a)) {
            metadata.insert("release_name".into(), json!(album.trim()));
        }
        metadata
    }

    async fn post_submission(
        &self,
        username: &str,
        token: &str,
        artist: &str,
        title: &str,
        kind: &str,
        body: String,
    ) -> bool {
        let sent = self
            .http
            .post(&self.submit_url)
            .header(CONTENT_TYPE, "application/json; charset=utf-8")
            .header(AUTHORIZATION, format!("Token {token}"))
            .body(body)
            .send()
            .await;
        let answer = match sent {
            Ok(response) => HttpAnswer::read(response).await,
            Err(e) => Err(e),
        };
        match answer {
            Ok(answer) if answer.is_success() => {
                self.clear_trouble_for_kind(username, kind);
                info!("ListenBrainz {kind} submitted for {username}: {artist} - {title}");
                true
            }
            Ok(answer) => {
                let code = answer.status.as_u16();
                let message = match answer.status {
                    reqwest::StatusCode::UNAUTHORIZED => {
                        "ListenBrainz rejected this token. Check or regenerate it.".to_string()
                    }
                    reqwest::StatusCode::TOO_MANY_REQUESTS => {
                        "Plays sent while ListenBrainz was limiting requests were not saved there."
                            .to_string()
                    }
                    _ => "ListenBrainz could not accept recent submissions. Try again later.".to_string(),
                };
                self.record_trouble(username, Some(code), kind, message);
                warn!(
                    "ListenBrainz rejected a {kind} for {username} with HTTP {}: {}",
                    code,
                    answer.text().trim()
                );
                false
            }
            Err(e) => {
                let message = failure_message(&e);
                self.record_trouble(username, None, kind, message.clone());
                warn!(error = %message, "ListenBrainz {kind} submission failed for {username}");
                false
            }
        }
    }

    /// Asks ListenBrainz whether a token is valid and whose it is.
    pub async fn validate_token(&self, token: &str) -> TokenValidation {
        if dotnet::is_blank(token) {
            return TokenValidation::refused("No token configured.");
        }
        let sent = self
            .http
            .get(&self.validate_url)
            .header(AUTHORIZATION, format!("Token {}", token.trim()))
            .send()
            .await;
        let answer = match sent {
            Ok(response) => HttpAnswer::read(response).await,
            Err(e) => Err(e),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => return TokenValidation::refused(failure_message(&e)),
        };
        if !answer.is_success() {
            let detail = match answer.status {
                reqwest::StatusCode::UNAUTHORIZED => {
                    "ListenBrainz rejected this token. Check or regenerate it."
                }
                reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    "ListenBrainz rate-limited this check. Try again in a moment."
                }
                _ => "ListenBrainz had an error. Try again in a while.",
            };
            return TokenValidation::refused(detail);
        }
        let read = || -> anyhow::Result<TokenValidation> {
            let root = answer.json()?;
            let valid = match try_get_property(&root, "valid")? {
                Some(element) => get_boolean(element)?,
                None => false,
            };
            let user = match try_get_property(&root, "user_name")? {
                Some(element) => get_string(element)?.map(str::to_string),
                None => None,
            };
            let detail = if valid {
                match user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                    Some(name) => format!("Valid, belongs to {name}."),
                    None => "Valid token.".to_string(),
                }
            } else {
                "ListenBrainz says this token is not valid.".to_string()
            };
            Ok(TokenValidation {
                valid,
                user_name: user,
                detail,
            })
        };
        read().unwrap_or_else(|_| {
            TokenValidation::refused("ListenBrainz returned an unreadable answer. Try again in a while.")
        })
    }
}

/// What a failed call says: its timeout, or why the connection failed.
fn failure_message(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        timeout_message(ListenBrainzService::CLIENT_TIMEOUT)
    } else {
        connect_failure_message(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::received;
    use chrono::TimeZone;
    use octo_core::settings::{AppSettings, ListenBrainzSettings};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn service(server: &MockServer, settings: ListenBrainzSettings) -> ListenBrainzService {
        ListenBrainzService::with_parts(
            reqwest::Client::new(),
            &server.uri(),
            Arc::new(SettingsStore::for_tests(AppSettings {
                listen_brainz: settings,
                ..Default::default()
            })),
        )
    }

    /// A listen of a proven video carries the recording, its artists and its one ISRC; two ISRCs
    /// send none; a listen with no proof carries nothing of it.
    #[tokio::test]
    async fn listenbrainz_carries_proven_ids() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let proven = octo_core::soulseek::ProvenIds {
            video: "AAAAAAAAAA1".into(),
            recording: Some("rec-1".into()),
            artist_ids: vec!["artist-1".into()],
            isrcs: vec!["GBAAA0000001".into()],
        };
        let two_codes = octo_core::soulseek::ProvenIds {
            isrcs: vec!["GBAAA0000001".into(), "GBAAA0000002".into()],
            ..proven.clone()
        };
        let at = Utc::now();

        assert!(
            service
                .submit_proven_listen("alice", "The Beatles", "Help!", None, None, at, Some(&proven))
                .await
        );
        assert!(
            service
                .submit_proven_listen("alice", "The Beatles", "Help!", None, None, at, Some(&two_codes))
                .await
        );
        assert!(
            service
                .submit_listen("alice", "The Beatles", "Help!", None, None, at)
                .await
        );

        let bodies: Vec<String> = received(&server)
            .await
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).to_string())
            .collect();
        assert_eq!(bodies.len(), 3);
        assert!(bodies[0].contains(r#""recording_mbid":"rec-1""#), "{}", bodies[0]);
        assert!(
            bodies[0].contains(r#""artist_mbids":["artist-1"]"#),
            "{}",
            bodies[0]
        );
        assert!(bodies[0].contains(r#""isrc":"GBAAA0000001""#), "{}", bodies[0]);
        assert!(bodies[1].contains(r#""recording_mbid":"rec-1""#), "{}", bodies[1]);
        assert!(!bodies[1].contains("isrc"), "{}", bodies[1]);
        assert!(!bodies[2].contains("recording_mbid"), "{}", bodies[2]);
        assert!(!bodies[2].contains("artist_mbids"), "{}", bodies[2]);
    }

    fn tokens() -> ListenBrainzSettings {
        ListenBrainzSettings {
            token: "default-token".into(),
            user_tokens: [("Alice".to_string(), " alice-token ".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    /// The listen as ListenBrainz is sent it, with the listener's own token.
    #[tokio::test]
    async fn a_listen_is_submitted_with_the_listeners_token_and_every_field() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let at = Utc
            .with_ymd_and_hms(2026, 10, 4, 12, 0, 0)
            .single()
            .expect("a time");

        assert!(service.is_enabled_for("alice"));
        assert!(
            service
                .submit_listen(
                    "alice",
                    " Sigur Rós ",
                    "Hoppípolla",
                    Some("Takk..."),
                    Some(268),
                    at
                )
                .await
        );

        let requests = received(&server).await;
        let request = requests.first().expect("one request");
        assert_eq!(
            request.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        assert_eq!(
            request.headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            String::from_utf8_lossy(&request.body),
            format!(
                r#"{{"listen_type":"single","payload":[{{"listened_at":{},"track_metadata":{{"artist_name":"Sigur R\u00F3s","track_name":"Hopp\u00EDpolla","additional_info":{{"media_player":"Octo","submission_client":"Octo","submission_client_version":"{}","duration_ms":268000}},"release_name":"Takk..."}}}}]}}"#,
                at.timestamp(),
                octo_user_agent::version()
            )
        );
    }

    /// A `playing_now` notification uses the same metadata shape without `listened_at`.
    #[tokio::test]
    async fn playing_now_is_submitted_without_listened_at() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let service = service(&server, tokens());
        let proven = octo_core::soulseek::ProvenIds {
            video: "AAAAAAAAAA1".into(),
            recording: Some("rec-1".into()),
            artist_ids: vec!["artist-1".into()],
            isrcs: vec!["GBAAA0000001".into()],
        };

        assert!(
            service
                .submit_playing_now(
                    "alice",
                    " Sigur Rós ",
                    "Hoppípolla",
                    Some("Takk..."),
                    Some(268),
                    Some(&proven),
                )
                .await
        );
        assert!(
            !service
                .submit_playing_now("alice", " ", "Hoppípolla", None, None, None)
                .await
        );

        let requests = received(&server).await;
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains(r#""listen_type":"playing_now""#), "{body}");
        assert!(!body.contains("listened_at"), "{body}");
        assert!(body.contains(r#""recording_mbid":"rec-1""#), "{body}");
        assert!(body.contains(r#""duration_ms":268000"#), "{body}");
        assert!(body.contains(r#""release_name":"Takk...""#), "{body}");
    }

    /// Nothing is sent without a token or a song, and a refusal is false.
    #[tokio::test]
    async fn nothing_goes_without_a_token_and_a_refusal_is_false() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string(" bad token "))
            .mount(&server)
            .await;
        let off = service(
            &server,
            ListenBrainzSettings {
                submit_external_plays: false,
                ..tokens()
            },
        );
        assert!(!off.is_enabled_for("alice"));
        assert!(!off.submit_listen("alice", "A", "T", None, None, Utc::now()).await);
        let on = service(&server, tokens());
        assert!(!on.submit_listen("bob", " ", "T", None, None, Utc::now()).await);
        assert!(received(&server).await.is_empty());

        assert!(!on.submit_listen("bob", "A", "T", None, Some(0), Utc::now()).await);
        let requests = received(&server).await;
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token default-token")
        );
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("duration_ms"));
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("release_name"));
    }

    /// The dashboard's token check and its texts.
    #[tokio::test]
    async fn validate_token_says_whose_it_is() {
        let server = MockServer::start().await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token good"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"valid":true,"user_name":"alice_lb"}"#),
            )
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token stale"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":false}"#))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token broken"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let service = service(&server, tokens());

        assert_eq!(
            service.validate_token(" good ").await,
            TokenValidation {
                valid: true,
                user_name: Some("alice_lb".into()),
                detail: "Valid, belongs to alice_lb.".into()
            }
        );
        assert_eq!(
            service.validate_token("stale").await.detail,
            "ListenBrainz says this token is not valid."
        );
        assert_eq!(
            service.validate_token("other").await.detail,
            "ListenBrainz rejected this token. Check or regenerate it."
        );
        assert_eq!(
            service.validate_token("broken").await.detail,
            "ListenBrainz had an error. Try again in a while."
        );
        assert_eq!(service.validate_token("  ").await.detail, "No token configured.");
    }

    #[tokio::test]
    async fn member_never_uses_owner_listenbrainz_token() {
        use crate::services::family::member_credentials::tests::member;
        use crate::services::family::{FamilyStore, FamilyVault};
        use octo_core::settings::FamilySettings;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&server)
            .await;
        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            listen_brainz: tokens(),
            family: FamilySettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = Arc::new(FamilyStore::in_memory());
        let vault = Arc::new(FamilyVault::in_memory());
        store.set_owner("winters");
        store.upsert_member(member("alex", vault.seal("hidden").expect("sealed")));
        let service = ListenBrainzService::with_parts(reqwest::Client::new(), &server.uri(), settings);
        service.use_member_credentials(Arc::new(MemberCredentials::new(
            store.clone(),
            vault,
            service.settings.clone(),
        )));

        // A member has no token of their own, so nothing is sent for them.
        assert!(!service.is_enabled_for("alex"));
        assert!(
            !service
                .submit_listen("alex", "A", "T", None, None, Utc::now())
                .await
        );
        assert!(received(&server).await.is_empty());
        // The owner, and anyone outside the family, still use the default token.
        assert!(service.is_enabled_for("winters"));
        assert!(
            service
                .submit_listen("winters", "A", "T", None, None, Utc::now())
                .await
        );
        let requests = received(&server).await;
        assert_eq!(
            requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token default-token")
        );
        assert!(service.is_enabled_for("bob"));
        // A member with their own token uses it.
        store.upsert_member(member("alice", String::new()));
        assert!(service.is_enabled_for("alice"));
    }

    #[tokio::test]
    async fn playing_now_and_validation_edge_cases_handle_429_malformed_json_timeout_and_member_isolation() {
        use crate::services::family::member_credentials::tests::member;
        use crate::services::family::{FamilyStore, FamilyVault};
        use octo_core::settings::FamilySettings;

        let server = MockServer::start().await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token no-name"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"valid":true}"#))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token bad-json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>502 Bad Gateway</html>"))
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"valid":true,"user_name":"slow"}"#)
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        Mock::given(path("/1/validate-token"))
            .and(wiremock::matchers::header("authorization", "Token throttled"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "5"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .mount(&server)
            .await;

        let settings = Arc::new(SettingsStore::for_tests(AppSettings {
            listen_brainz: tokens(),
            family: FamilySettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = Arc::new(FamilyStore::in_memory());
        let vault = Arc::new(FamilyVault::in_memory());
        store.set_owner("winters");
        store.upsert_member(member("alex", vault.seal("hidden").expect("sealed")));
        store.upsert_member(member("alice", vault.seal("hidden").expect("sealed")));

        let short_http = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .expect("client");
        let service = ListenBrainzService::with_parts(short_http, &server.uri(), settings);
        service.use_member_credentials(Arc::new(MemberCredentials::new(
            store,
            vault,
            service.settings.clone(),
        )));

        // Valid token with missing user_name formats cleanly.
        let no_name = service.validate_token("no-name").await;
        assert!(no_name.valid);
        assert_eq!(no_name.user_name, None);
        assert_eq!(no_name.detail, "Valid token.");

        // Malformed JSON on 200 returns a clean message instead of raw parser internals.
        let bad_json = service.validate_token("bad-json").await;
        assert!(!bad_json.valid);
        assert_eq!(
            bad_json.detail,
            "ListenBrainz returned an unreadable answer. Try again in a while."
        );

        // HTTP 429 and timeout refuse cleanly with distinct messages.
        let throttled = service.validate_token("throttled").await;
        assert!(!throttled.valid);
        assert_eq!(
            throttled.detail,
            "ListenBrainz rate-limited this check. Try again in a moment."
        );
        let timed_out = service.validate_token("slow").await;
        assert!(!timed_out.valid);
        assert!(
            timed_out.detail.contains("stopped waiting"),
            "{}",
            timed_out.detail
        );

        // Managed member without own token sends zero playing_now requests; member with own token
        // sends only with their own token (and HTTP 429 returns false cleanly).
        assert!(
            !service
                .submit_playing_now("alex", "Artist", "Title", None, None, None)
                .await
        );
        let submit_requests: Vec<_> = received(&server)
            .await
            .into_iter()
            .filter(|r| r.url.path() == "/1/submit-listens")
            .collect();
        assert!(
            submit_requests.is_empty(),
            "member without own token must not use owner default token for playing_now"
        );
        assert!(
            !service
                .submit_playing_now("alice", "Artist", "Title", None, None, None)
                .await
        );
        let submit_requests: Vec<_> = received(&server)
            .await
            .into_iter()
            .filter(|r| r.url.path() == "/1/submit-listens")
            .collect();
        assert_eq!(submit_requests.len(), 1);
        assert_eq!(
            submit_requests[0]
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Token alice-token")
        );
        // The 429 failure for alice is recorded as user-facing runtime trouble (never for alex).
        assert!(service.trouble_for("alex").is_none());
        let trouble = service.trouble_for("alice").expect("alice trouble recorded");
        assert_eq!(trouble.status, Some(429));
        assert!(trouble.message.contains("not saved"), "{}", trouble.message);
        assert!(service.all_troubles().contains_key("alice"));
        service.clear_trouble("alice");
        assert!(service.trouble_for("alice").is_none());
    }

    #[tokio::test]
    async fn playing_now_success_does_not_clear_failed_listen_trouble() {
        let server = MockServer::builder().start().await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/1/submit-listens"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let service = service(&server, tokens());
        assert!(
            !service
                .submit_listen("alice", "Artist", "Failed Song", None, Some(180), Utc::now())
                .await
        );
        let trouble = service.trouble_for("alice").expect("listen trouble recorded");
        assert_eq!(trouble.kind, "listen");
        assert_eq!(trouble.status, Some(429));

        // Next song starts: playing_now succeeds, but must NOT wipe the failed listen trouble.
        assert!(
            service
                .submit_playing_now("alice", "Artist", "Next Song", None, Some(180), None)
                .await
        );
        let still = service
            .trouble_for("alice")
            .expect("listen trouble must remain visible after playing_now");
        assert_eq!(still.kind, "listen");

        // A later completed listen succeeding clears the listen trouble.
        assert!(
            service
                .submit_listen("alice", "Artist", "Next Song", None, Some(180), Utc::now())
                .await
        );
        assert!(service.trouble_for("alice").is_none());
    }
}
