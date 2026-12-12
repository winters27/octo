//! A refused sign-in that carries a password the account signed in with before its current one
//! is the person's own sign-in gone out of date, never a guess: Octo's own work started on a page
//! load (Made for you, charts, radio) re-checks the sign-in it was started with, and an open tab
//! or another device keeps the old password until someone updates it. Such a sign-in is refused
//! as before but does not count toward the sign-in throttle, so changing a password never locks
//! out the person who changed it. Every other wrong password counts as it always did.

use std::net::IpAddr;

use octo_core::family::codes::{constant_time_eq, subsonic_token};

use super::{AccountService, UserRecord, decode_subsonic_password};

impl AccountService {
    /// Counts a refused sign-in for `username` at `client_ip` toward the throttle, unless
    /// `matches` takes a password the account signed in with before its current one.
    pub(super) fn failed_sign_in(
        &self,
        client_ip: IpAddr,
        username: &str,
        rec: &UserRecord,
        matches: impl Fn(&str) -> bool,
    ) {
        if !self.is_earlier_password(rec, matches) {
            self.throttle.record_failure(client_ip, Some(username));
        }
    }

    /// Clears the account's wrong tries at `client_ip` after a right password, and keeps the
    /// password it signed in with.
    pub(super) fn signed_in(&self, client_ip: IpAddr, username: &str, rec: &UserRecord) {
        self.throttle.record_success(client_ip, Some(username));
        self.throttle.signed_in_with(&rec.id, &rec.sealed_password);
    }

    fn is_earlier_password(&self, rec: &UserRecord, matches: impl Fn(&str) -> bool) -> bool {
        self.throttle
            .earlier_passwords(&rec.id, &rec.sealed_password)
            .iter()
            .filter_map(|sealed| self.vault.open_sealed(sealed))
            .any(|earlier| matches(earlier.as_str()))
    }
}

/// Whether a Subsonic sign-in was made from `password`: the `t` token over the salt `s` when
/// both came, else `p` (plain or `enc:`).
pub(super) fn subsonic_sign_in_matches(
    password: &str,
    t: Option<&str>,
    s: Option<&str>,
    p: Option<&str>,
) -> bool {
    if let (Some(token), Some(salt)) = (t, s) {
        let expected = subsonic_token(password, salt);
        return constant_time_eq(expected.as_bytes(), token.to_ascii_lowercase().as_bytes());
    }
    p.and_then(decode_subsonic_password)
        .is_some_and(|candidate| constant_time_eq(password.as_bytes(), candidate.as_bytes()))
}

#[cfg(test)]
#[path = "earlier_passwords_tests.rs"]
mod tests;
