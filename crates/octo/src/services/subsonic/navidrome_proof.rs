//! Whether the server behind Octo has shown it is Navidrome.
//!
//! Navidrome decides who its admins are, and Octo takes its word for who may change the music
//! library and open the dashboard. Other Subsonic servers call every account an admin and may
//! let anyone sign up, so that word counts only from a server whose ping says it is Navidrome.
//! Every Navidrome says so without a sign-in, development builds included. Music plays through
//! any server either way.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use octo_core::settings::SettingsStore;
use octo_subsonic::{Parameters, SubsonicCredential};
use parking_lot::Mutex;
use reqwest::StatusCode;
use tracing::warn;

use super::navidrome_version::ServerInfo;

/// What is known of the server at the saved address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerProof {
    /// It says it is Navidrome, or Octo runs its own library and asks no other server.
    Navidrome,
    /// A Subsonic server that does not say it is Navidrome.
    OtherMusicServer,
    /// Something answered that is no music server: a web page, a gateway's sign-in, a missing page.
    NotAMusicServer,
    /// No address is saved, or nothing there could answer: it is down, restarting or too slow.
    NoAnswer,
}

impl ServerProof {
    /// True, false, or None when the server could not be asked.
    pub fn is_navidrome(self) -> Option<bool> {
        match self {
            ServerProof::Navidrome => Some(true),
            ServerProof::OtherMusicServer | ServerProof::NotAMusicServer => Some(false),
            ServerProof::NoAnswer => None,
        }
    }

    /// Reads one answer to a ping.
    fn read(status: StatusCode, body: &[u8]) -> ServerProof {
        if let Some(info) = serde_json::from_slice(body)
            .ok()
            .and_then(|document| ServerInfo::read(&document))
        {
            return if info.is_navidrome() {
                ServerProof::Navidrome
            } else {
                ServerProof::OtherMusicServer
            };
        }
        if String::from_utf8_lossy(body).contains("subsonic-response") {
            return ServerProof::OtherMusicServer;
        }
        let not_ready = status.is_server_error()
            || status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::REQUEST_TIMEOUT;
        if not_ready {
            ServerProof::NoAnswer
        } else {
            ServerProof::NotAMusicServer
        }
    }
}

/// The last answer, for the address it came from.
#[derive(Debug, Clone)]
struct Kept {
    address: String,
    proof: ServerProof,
    said_at: DateTime<Utc>,
    ask_again: DateTime<Utc>,
}

/// Asks the server at the saved address what it is, and keeps the answer for that address. A
/// server that proved itself keeps its proof for a day while it cannot be asked, so a restart
/// or a proxy's error page in between takes nobody's rights away.
pub struct NavidromeProof {
    settings: Arc<SettingsStore>,
    http: reqwest::Client,
    kept: Mutex<Option<Kept>>,
    /// One question at a time, holding when the last one went unanswered for that address.
    asking: tokio::sync::Mutex<Option<(String, Instant)>>,
    generation: AtomicU64,
    clock: Mutex<Clock>,
}

impl NavidromeProof {
    /// How long a yes is kept before the server is asked again.
    pub const KEEP: TimeDelta = TimeDelta::hours(1);
    /// How long a no is kept: short, so a server put right counts within moments.
    pub const KEEP_NO: TimeDelta = TimeDelta::seconds(15);
    /// How long a yes stands for a server that cannot be asked.
    pub const STANDS: TimeDelta = TimeDelta::days(1);
    /// How long until a server that proved itself, then could not be asked, is asked again.
    const RETRY: TimeDelta = TimeDelta::minutes(1);
    const ASK_FOR: Duration = Duration::from_secs(10);

    pub fn new(settings: Arc<SettingsStore>, http: reqwest::Client) -> Self {
        NavidromeProof {
            settings,
            http,
            kept: Mutex::new(None),
            asking: tokio::sync::Mutex::new(None),
            generation: AtomicU64::new(0),
            clock: Mutex::new(Clock::system()),
        }
    }

    /// Reads the time from `clock` from now on.
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.lock() = clock;
    }

    /// Clears any kept proof so the next check asks the server again right away.
    pub fn forget(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.kept.lock() = None;
        if let Ok(mut asking) = self.asking.try_lock() {
            *asking = None;
        }
    }

    /// What the server is, for the person signing in with `credential`. A sign-in gateway may
    /// let only signed calls through to Navidrome, so when the plain question met something
    /// else, it is asked once more with their sign-in.
    pub async fn ask_as(&self, credential: Option<&SubsonicCredential>) -> ServerProof {
        let proof = self.ask().await;
        let Some(credential) = credential.filter(|_| proof == ServerProof::NotAMusicServer) else {
            return proof;
        };
        let address = self.address();
        let generation = self.generation.load(Ordering::SeqCst);
        let signed = self
            .ping(&address, &credential.without_password().parameters(&[]))
            .await;
        if self.generation.load(Ordering::SeqCst) != generation {
            return self.ask().await;
        }
        match signed {
            ServerProof::Navidrome | ServerProof::OtherMusicServer => self.settle(address, signed),
            ServerProof::NotAMusicServer | ServerProof::NoAnswer => proof,
        }
    }

    /// [`Self::ask_as`], for a name and password typed on a sign-in page.
    pub async fn ask_signing_in(&self, username: &str, password: &str) -> ServerProof {
        let typed: Parameters = [("u", username), ("p", password)]
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .into_iter()
            .collect();
        self.ask_as(SubsonicCredential::from(&typed).as_ref()).await
    }

    /// What the server at the saved address is, asked only when no kept answer is recent enough.
    pub async fn ask(&self) -> ServerProof {
        if self.settings.startup_mode().is_octo() {
            return ServerProof::Navidrome;
        }
        let address = self.address();
        if address.is_empty() {
            return ServerProof::NoAnswer;
        }
        if let Some(proof) = self.recent(&address) {
            return proof;
        }
        let came = Instant::now();
        let mut unanswered = self.asking.lock().await;
        let current_address = self.address();
        if current_address.is_empty() {
            return ServerProof::NoAnswer;
        }
        if let Some(proof) = self.recent(&current_address) {
            return proof;
        }
        if unanswered
            .as_ref()
            .is_some_and(|(for_address, at)| for_address == &current_address && *at >= came)
        {
            return ServerProof::NoAnswer;
        }
        for _ in 0..2 {
            if self.settings.startup_mode().is_octo() {
                return ServerProof::Navidrome;
            }
            let address = self.address();
            if address.is_empty() {
                return ServerProof::NoAnswer;
            }
            if let Some(proof) = self.recent(&address) {
                return proof;
            }
            let generation = self.generation.load(Ordering::SeqCst);
            let question = [("f", "json"), ("v", "1.16.1"), ("c", "octo")]
                .map(|(name, value)| (name.to_string(), value.to_string()));
            let answer = self.ping(&address, &question.into_iter().collect()).await;
            if self.generation.load(Ordering::SeqCst) != generation {
                continue;
            }
            let proof = self.settle(address.clone(), answer);
            *unanswered = (proof == ServerProof::NoAnswer).then(|| (address, Instant::now()));
            return proof;
        }
        ServerProof::NoAnswer
    }

    fn address(&self) -> String {
        let settings = self.settings.current();
        let url = settings.subsonic.url.as_deref().unwrap_or("");
        url.trim().trim_end_matches('/').to_string()
    }

    fn recent(&self, address: &str) -> Option<ServerProof> {
        let now = self.clock.lock().now();
        self.kept
            .lock()
            .as_ref()
            .filter(|kept| kept.address == address && now < kept.ask_again)
            .map(|kept| kept.proof)
    }

    async fn ping(&self, address: &str, question: &Parameters) -> ServerProof {
        let sent = self
            .http
            .get(format!("{address}/rest/ping"))
            .query(question)
            .timeout(Self::ASK_FOR)
            .send()
            .await;
        let Ok(response) = sent else {
            return ServerProof::NoAnswer;
        };
        let status = response.status();
        match response.bytes().await {
            Ok(body) => ServerProof::read(status, &body),
            Err(_) => ServerProof::NoAnswer,
        }
    }

    fn settle(&self, address: String, answer: ServerProof) -> ServerProof {
        let now = self.clock.lock().now();
        let mut kept = self.kept.lock();
        let before = kept.take().filter(|kept| kept.address == address);
        let spoke = matches!(answer, ServerProof::Navidrome | ServerProof::OtherMusicServer);
        if let Some(earlier) = &before
            && !spoke
            && earlier.proof == ServerProof::Navidrome
            && now < earlier.said_at + Self::STANDS
        {
            *kept = Some(Kept {
                ask_again: now + Self::RETRY,
                ..earlier.clone()
            });
            return ServerProof::Navidrome;
        }
        if answer == ServerProof::NoAnswer {
            return answer;
        }
        if answer != ServerProof::Navidrome && before.is_none_or(|earlier| earlier.proof != answer) {
            warn!(
                "The server at Octo's Navidrome address does not say it is Navidrome, so its accounts get no admin rights in Octo."
            );
        }
        *kept = Some(Kept {
            address,
            proof: answer,
            said_at: now,
            ask_again: now
                + if answer == ServerProof::Navidrome {
                    Self::KEEP
                } else {
                    Self::KEEP_NO
                },
        });
        answer
    }
}

#[cfg(test)]
#[path = "navidrome_proof_tests.rs"]
mod tests;
