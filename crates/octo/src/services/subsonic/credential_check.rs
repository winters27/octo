use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use octo_core::common::SingleFlight;
use octo_core::settings::{ServerMode, SettingsStore};
use octo_subsonic::SubsonicCredential;
use tracing::warn;

use super::expiring_cache::ExpiringCache;
use super::subsonic_proxy_service::{RelayError, SubsonicProxyService};
use crate::services::accounts::{AccountAuthOutcome, AccountService};
use crate::services::family::MemberCredentials;

/// What Navidrome said of a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialVerdict {
    Accepted,
    Refused,
    Unreachable,
}

pub(crate) const ACCEPTED_LIFETIME: Duration = Duration::from_secs(10 * 60);
pub(crate) const CAPACITY: usize = 2048;
const WARN_EVERY: Duration = Duration::from_secs(60);

/// Asks Navidrome whether a sign-in is good, for requests Octo answers without relaying: a
/// star that starts a download and a stream of an outside song. Navidrome checks everything
/// relayed to it, but it never sees those ids, so before this nothing checked them at all.
///
/// Only the sign-in goes to Navidrome, as a ping. An answer is kept under a SHA-256 of the
/// sign-in: a yes for ten minutes, so a player asking for the same address again in ranges
/// pings once, and a no for half a minute, so a wrong password cannot make Octo ask on every
/// retry. An unreachable Navidrome, or one that takes more than five seconds to answer, is
/// never kept. Requests with one sign-in arriving together make one call between them.
pub struct CredentialCheck {
    inner: Arc<Inner>,
    asking: SingleFlight<String, CredentialVerdict>,
    /// Members' sign-ins. The family gate signs a member's request with their hidden password
    /// and a new salt each time; a sign-in made from the current hidden password is filed
    /// under a key that stays the same until that password changes, so one ping answers for
    /// all of them.
    members: OnceLock<Arc<MemberCredentials>>,
    /// Independent Octo accounts + settings for live verification in `ServerMode::Octo`.
    accounts: OnceLock<Arc<AccountService>>,
    settings: OnceLock<Arc<SettingsStore>>,
}

struct Inner {
    verdicts: ExpiringCache<CredentialVerdict>,
    refused_lifetime: Duration,
    /// How long a ping may take before Navidrome counts as unreachable. A request waits on
    /// it, and a player gives up long before a plain HTTP timeout would.
    check_timeout: Duration,
    /// When the last warning went out, in milliseconds since `epoch` plus one (0 = never).
    last_warning: AtomicU64,
    epoch: Instant,
}

impl Default for CredentialCheck {
    fn default() -> Self {
        Self::new()
    }
}

impl CredentialCheck {
    pub fn new() -> Self {
        Self::with_timings(Duration::from_secs(30), Duration::from_secs(5))
    }

    /// With the refused lifetime and the check timeout the tests shorten.
    pub(crate) fn with_timings(refused_lifetime: Duration, check_timeout: Duration) -> Self {
        CredentialCheck {
            inner: Arc::new(Inner {
                verdicts: ExpiringCache::new(CAPACITY),
                refused_lifetime,
                check_timeout,
                last_warning: AtomicU64::new(0),
                epoch: Instant::now(),
            }),
            asking: SingleFlight::new(),
            members: OnceLock::new(),
            accounts: OnceLock::new(),
            settings: OnceLock::new(),
        }
    }

    /// Files members' sign-ins by their current hidden password.
    pub fn use_member_credentials(&self, members: Arc<MemberCredentials>) {
        let _ = self.members.set(members);
    }

    /// Connects Octo's independent account service for live, uncached checks in `ServerMode::Octo`.
    pub fn use_accounts(&self, accounts: Arc<AccountService>, settings: Arc<SettingsStore>) {
        let _ = self.accounts.set(accounts);
        let _ = self.settings.set(settings);
    }

    fn is_octo_mode(&self) -> bool {
        self.settings
            .get()
            .is_some_and(|s| s.startup_mode().mode() == ServerMode::Octo)
    }

    pub fn check_timeout(&self) -> Duration {
        self.inner.check_timeout
    }

    /// The slot a sign-in's verdict is kept under.
    fn slot_of(&self, credential: &SubsonicCredential) -> String {
        self.members
            .get()
            .and_then(|members| members.key_if_current(credential))
            .unwrap_or_else(|| credential.fingerprint().to_string())
    }

    /// Whether Navidrome took this sign-in lately (a kept yes). Asks nothing.
    pub fn has_accepted(&self, credential: &SubsonicCredential) -> bool {
        if self.is_octo_mode() {
            return false;
        }
        self.inner.verdicts.get(&self.slot_of(credential)) == Some(CredentialVerdict::Accepted)
    }

    /// Navidrome's answer for this sign-in. None at all is refused without asking. The relay
    /// is the request's own, as with `RequestIdentity`. A caller that gives up drops the
    /// future; the call it waited on carries on for the others.
    ///
    /// `Err` only for a URL the HTTP client cannot use at all.
    pub async fn check(
        &self,
        credential: Option<&SubsonicCredential>,
        relay: &SubsonicProxyService,
    ) -> Result<CredentialVerdict, RelayError> {
        let Some(credential) = credential else {
            return Ok(CredentialVerdict::Refused);
        };
        if self.is_octo_mode()
            && let Some(accounts) = self.accounts.get()
        {
            let client_ip = relay
                .client()
                .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
            return Ok(
                match accounts.verify_subsonic_credential(credential, client_ip).await {
                    AccountAuthOutcome::Accepted(_) => CredentialVerdict::Accepted,
                    _ => CredentialVerdict::Refused,
                },
            );
        }
        let slot = self.slot_of(credential);
        if let Some(known) = self.inner.verdicts.get(&slot) {
            return Ok(known);
        }
        let inner = Arc::clone(&self.inner);
        let credential = credential.clone();
        let relay = relay.clone();
        let key = slot.clone();
        let asking = self.asking.run(
            slot,
            move |_| async move {
                inner
                    .ask(&key, &credential, &relay)
                    .await
                    .map_err(anyhow::Error::new)
            },
            Duration::from_secs(3600),
        );
        asking.await.map_err(|error| {
            error
                .downcast_ref::<RelayError>()
                .cloned()
                .unwrap_or_else(|| RelayError::InvalidOperation(error.to_string()))
        })
    }

    /// `subsonic-response.status` of a JSON answer, or `None` when it is not one.
    pub(crate) fn status(body: &[u8]) -> Option<String> {
        let document: serde_json::Value = serde_json::from_slice(body).ok()?;
        match document.get("subsonic-response")?.get("status")? {
            serde_json::Value::String(status) => Some(status.clone()),
            _ => None,
        }
    }
}

impl Inner {
    async fn ask(
        &self,
        slot: &str,
        credential: &SubsonicCredential,
        relay: &SubsonicProxyService,
    ) -> Result<CredentialVerdict, RelayError> {
        if let Some(known) = self.verdicts.get(slot) {
            return Ok(known);
        }
        // The relay takes no token, so the wait is what is bounded; a late answer is dropped.
        let answer = tokio::time::timeout(
            self.check_timeout,
            relay.relay("rest/ping", &credential.parameters(&[])),
        )
        .await;
        let body = match answer {
            Err(_) => {
                self.warn_unreachable("TimeoutException");
                return Ok(CredentialVerdict::Unreachable);
            }
            Ok(Err(
                error @ (RelayError::Http(_) | RelayError::Canceled(_) | RelayError::NotConfigured(_)),
            )) => {
                self.warn_unreachable(error.type_name());
                return Ok(CredentialVerdict::Unreachable);
            }
            Ok(Err(other)) => return Err(other),
            Ok(Ok(response)) => response.body,
        };
        let verdict = match CredentialCheck::status(&body).as_deref() {
            Some("ok") => CredentialVerdict::Accepted,
            Some("failed") => CredentialVerdict::Refused,
            _ => CredentialVerdict::Unreachable,
        };
        // Not a Subsonic answer at all: the URL points somewhere else. Not the user's fault.
        if verdict == CredentialVerdict::Unreachable {
            self.warn_unreachable("an answer that was not Navidrome's");
            return Ok(verdict);
        }
        let lifetime = if verdict == CredentialVerdict::Accepted {
            ACCEPTED_LIFETIME
        } else {
            self.refused_lifetime
        };
        self.verdicts.set(slot, verdict, lifetime, None);
        Ok(verdict)
    }

    fn warn_unreachable(&self, reason: &str) {
        // Once a minute at most: a player retrying through an outage would fill the log.
        let now = self.epoch.elapsed().as_millis() as u64 + 1;
        let last = self.last_warning.load(Ordering::SeqCst);
        if last != 0 && now - last < WARN_EVERY.as_millis() as u64 {
            return;
        }
        if self
            .last_warning
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        warn!(
            "Octo could not reach Navidrome to check a sign-in ({reason}), so outside songs are refused until it can"
        );
    }
}

#[cfg(test)]
#[path = "credential_check_tests.rs"]
mod tests;
