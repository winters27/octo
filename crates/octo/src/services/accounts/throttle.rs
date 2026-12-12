//! Sliding-window brute-force throttle for Octo account authentication.
//!
//! Enforces two limits over a 15-minute window:
//! - 20 wrong attempts per `(ip, username)` pair
//! - 100 wrong attempts per `ip` across all accounts/keys
//!
//! It also keeps the last few passwords each account signed in with (sealed), so a sign-in that
//! still carries one after a change is known for the person's own, not a guess.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::common::Clock;
use parking_lot::Mutex;

use crate::services::family::member_bridge::throttle_address;

/// Brute-force throttle for Octo account sign-ins and Subsonic auth checks.
pub struct AccountThrottle {
    state: Mutex<ThrottleState>,
    clock: Clock,
}

#[derive(Default)]
struct ThrottleState {
    per_account: HashMap<(String, String), VecDeque<DateTime<Utc>>>,
    per_ip: HashMap<String, VecDeque<DateTime<Utc>>>,
    /// The sealed passwords each account signed in with, newest first, by account id.
    signed_in_with: HashMap<String, VecDeque<String>>,
}

impl Default for AccountThrottle {
    fn default() -> Self {
        Self::new(Clock::system())
    }
}

impl AccountThrottle {
    pub const WINDOW: TimeDelta = TimeDelta::minutes(15);
    pub const MAX_PER_ACCOUNT: usize = 20;
    pub const MAX_PER_IP: usize = 100;
    /// How many passwords an account signed in with are kept, the current one included.
    pub const KEPT_PASSWORDS: usize = 3;
    const MAX_BUCKETS: usize = 10_000;

    pub fn new(clock: Clock) -> Self {
        Self {
            state: Mutex::new(ThrottleState::default()),
            clock,
        }
    }

    /// Returns `Some(wait)` if `(ip, username)` or `ip` has hit the limit, else `None`.
    pub fn check(&self, ip: IpAddr, username: Option<&str>) -> Option<Duration> {
        let now = self.clock.now();
        let ip_key = throttle_address(&ip);
        let mut state = self.state.lock();

        let ip_wait = state
            .per_ip
            .get_mut(&ip_key)
            .and_then(|tries| bucket_wait(tries, now, Self::MAX_PER_IP));

        let acct_wait = username.and_then(|u| {
            let key = (ip_key, u.to_ascii_lowercase());
            state
                .per_account
                .get_mut(&key)
                .and_then(|tries| bucket_wait(tries, now, Self::MAX_PER_ACCOUNT))
        });

        match (ip_wait, acct_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// Records one failed authentication attempt for `ip` and optional `username`.
    pub fn record_failure(&self, ip: IpAddr, username: Option<&str>) {
        let now = self.clock.now();
        let ip_key = throttle_address(&ip);
        let mut state = self.state.lock();

        push_failure(
            &mut state.per_ip,
            ip_key.clone(),
            now,
            Self::MAX_PER_IP.saturating_add(8),
        );
        if let Some(u) = username {
            let key = (ip_key, u.to_ascii_lowercase());
            push_failure(
                &mut state.per_account,
                key,
                now,
                Self::MAX_PER_ACCOUNT.saturating_add(8),
            );
        }

        if state.per_ip.len() > Self::MAX_BUCKETS {
            prune_map(&mut state.per_ip, now, Self::MAX_BUCKETS);
        }
        if state.per_account.len() > Self::MAX_BUCKETS {
            prune_map(&mut state.per_account, now, Self::MAX_BUCKETS);
        }
    }

    /// Clears the per-account bucket after a valid sign-in from `ip`.
    pub fn record_success(&self, ip: IpAddr, username: Option<&str>) {
        let Some(u) = username else {
            return;
        };
        let key = (throttle_address(&ip), u.to_ascii_lowercase());
        self.state.lock().per_account.remove(&key);
    }

    /// Keeps `sealed` as the password the account `account_id` signed in with last. Only a right
    /// password reaches here, so nothing a guesser sends is ever kept.
    pub fn signed_in_with(&self, account_id: &str, sealed: &str) {
        let mut state = self.state.lock();
        if !state.signed_in_with.contains_key(account_id) && state.signed_in_with.len() >= Self::MAX_BUCKETS {
            return;
        }
        let kept = state.signed_in_with.entry(account_id.to_string()).or_default();
        if kept.front().is_some_and(|newest| newest == sealed) {
            return;
        }
        kept.retain(|earlier| earlier != sealed);
        kept.push_front(sealed.to_string());
        kept.truncate(Self::KEPT_PASSWORDS);
    }

    /// Drops every password kept for `account_id`, once the account is deleted.
    pub fn forget_account(&self, account_id: &str) {
        self.state.lock().signed_in_with.remove(account_id);
    }

    /// The sealed passwords the account `account_id` signed in with other than `current`,
    /// newest first.
    pub fn earlier_passwords(&self, account_id: &str, current: &str) -> Vec<String> {
        self.state
            .lock()
            .signed_in_with
            .get(account_id)
            .map(|kept| kept.iter().filter(|sealed| *sealed != current).cloned().collect())
            .unwrap_or_default()
    }
}

fn bucket_wait(tries: &mut VecDeque<DateTime<Utc>>, now: DateTime<Utc>, limit: usize) -> Option<Duration> {
    while tries
        .front()
        .is_some_and(|first| now - *first >= AccountThrottle::WINDOW)
    {
        tries.pop_front();
    }
    if tries.len() >= limit {
        let first = *tries.front()?;
        let remaining = (first + AccountThrottle::WINDOW) - now;
        Some(remaining.to_std().unwrap_or(Duration::from_secs(1)))
    } else {
        None
    }
}

fn push_failure<K>(map: &mut HashMap<K, VecDeque<DateTime<Utc>>>, key: K, now: DateTime<Utc>, cap: usize)
where
    K: Eq + std::hash::Hash,
{
    let tries = map.entry(key).or_default();
    while tries
        .front()
        .is_some_and(|first| now - *first >= AccountThrottle::WINDOW)
    {
        tries.pop_front();
    }
    tries.push_back(now);
    while tries.len() > cap {
        tries.pop_front();
    }
}

fn prune_map<K>(map: &mut HashMap<K, VecDeque<DateTime<Utc>>>, now: DateTime<Utc>, max_len: usize)
where
    K: Eq + std::hash::Hash + Clone,
{
    map.retain(|_, tries| {
        tries
            .back()
            .is_some_and(|last| now - *last < AccountThrottle::WINDOW)
    });
    if map.len() <= max_len {
        return;
    }
    let mut keys_by_age: Vec<(K, Option<DateTime<Utc>>)> =
        map.iter().map(|(k, v)| (k.clone(), v.back().copied())).collect();
    keys_by_age.sort_by_key(|(_, ts)| *ts);
    let drop_count = map.len().saturating_sub(max_len);
    for (k, _) in keys_by_age.into_iter().take(drop_count) {
        map.remove(&k);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_sign_ins_keep_the_newest_three_passwords_of_an_account() {
        let throttle = AccountThrottle::default();
        for n in 1..=5 {
            throttle.signed_in_with("account", &format!("sealed-{n}"));
        }
        assert_eq!(
            throttle.earlier_passwords("account", "none of them"),
            vec!["sealed-5", "sealed-4", "sealed-3"]
        );
        assert_eq!(
            throttle.earlier_passwords("account", "sealed-5"),
            vec!["sealed-4", "sealed-3"]
        );
    }

    #[test]
    fn signing_in_again_with_a_kept_password_keeps_it_once() {
        let throttle = AccountThrottle::default();
        for sealed in ["sealed-a", "sealed-b", "sealed-a", "sealed-a"] {
            throttle.signed_in_with("account", sealed);
        }
        assert_eq!(
            throttle.earlier_passwords("account", "none of them"),
            vec!["sealed-a", "sealed-b"]
        );
    }

    #[test]
    fn no_more_accounts_are_kept_than_the_bucket_cap() {
        let throttle = AccountThrottle::default();
        for n in 0..AccountThrottle::MAX_BUCKETS {
            throttle.signed_in_with(&format!("account-{n}"), "sealed");
        }
        let past_the_cap = format!("account-{}", AccountThrottle::MAX_BUCKETS);
        throttle.signed_in_with(&past_the_cap, "sealed");
        assert!(throttle.earlier_passwords(&past_the_cap, "other").is_empty());
        assert_eq!(throttle.earlier_passwords("account-0", "other"), vec!["sealed"]);
        throttle.signed_in_with("account-0", "sealed-new");
        assert_eq!(
            throttle.earlier_passwords("account-0", "other"),
            vec!["sealed-new", "sealed"]
        );
    }

    #[test]
    fn a_forgotten_account_keeps_no_passwords_and_frees_its_place() {
        let throttle = AccountThrottle::default();
        for n in 0..AccountThrottle::MAX_BUCKETS {
            throttle.signed_in_with(&format!("account-{n}"), "sealed");
        }
        throttle.forget_account("account-0");
        assert!(throttle.earlier_passwords("account-0", "other").is_empty());
        throttle.signed_in_with("newcomer", "sealed");
        assert_eq!(throttle.earlier_passwords("newcomer", "other"), vec!["sealed"]);
    }
}
