//! `Octo.Models.Settings.ListenBrainzSettings` (the `ListenBrainz` section).

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::text::eq_ignore_case;

/// Listen submission for tracks that never touch Navidrome's library. Plays of local tracks are
/// scrobbled by Navidrome itself (Octo relays every scrobble unchanged); plays of external
/// tracks, previews from search and Continuous Radio, would otherwise be lost to the listener's
/// history. Each listener authorizes with their own ListenBrainz user token; a single default
/// token covers a one-person install. Every value is read from the live settings at submit time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ListenBrainzSettings {
    /// Default user token, used for any Navidrome user without an entry in
    /// `user_tokens`. From listenbrainz.org/settings. Empty disables
    /// submission for users without their own token.
    /// Environment variable: LISTENBRAINZ__TOKEN
    pub token: String,

    /// Where plays sent with `token` go: the web address of a server that takes plays the way
    /// ListenBrainz does (Koito, Maloja). Blank is ListenBrainz itself.
    /// Environment variable: LISTENBRAINZ__URL
    pub url: String,

    /// Username to the web address that listener's own token belongs to. A listener with a token
    /// and no address here sends to ListenBrainz itself, whatever `url` says: a token only goes
    /// where it was made for.
    ///
    /// Keys compare ignoring case, as in `user_tokens`.
    pub user_urls: IndexMap<String, String>,

    /// Navidrome username to ListenBrainz user token, for installs with more than one
    /// listener. Environment variable form: LISTENBRAINZ__USERTOKENS__alice=...
    ///
    /// Keys compare ignoring case; look entries up with
    /// [`ListenBrainzSettings::user_token`], not `get`.
    pub user_tokens: IndexMap<String, String>,

    /// Submit a listen when an external track completes (a scrobble for an
    /// external id, or a Continuous Radio track played to the end).
    pub submit_external_plays: bool,

    /// Also submit library track plays when a listener has a ListenBrainz token configured in
    /// Octo. Leave on unless listeners linked ListenBrainz in Navidrome's own settings, or their
    /// library plays would count twice.
    pub submit_library_plays: bool,
}

impl Default for ListenBrainzSettings {
    fn default() -> Self {
        Self {
            token: String::new(),
            url: String::new(),
            user_urls: IndexMap::new(),
            user_tokens: IndexMap::new(),
            submit_external_plays: true,
            submit_library_plays: true,
        }
    }
}

impl ListenBrainzSettings {
    /// The listener's token, its name matched ignoring case.
    pub fn user_token(&self, username: &str) -> Option<&str> {
        self.user_tokens
            .get(username)
            .or_else(|| {
                self.user_tokens
                    .iter()
                    .find(|(k, _)| eq_ignore_case(k, username))
                    .map(|(_, v)| v)
            })
            .map(String::as_str)
    }

    /// The token that applies to this listener, or None when none is configured.
    pub fn token_for(&self, username: &str) -> Option<String> {
        self.token_for_listener(username, false)
    }

    /// The saved token for a listener regardless of `submit_external_plays`, so account/admin
    /// status and validation still see, check, and disconnect a saved token while play submission
    /// is paused. A family member Octo manages (`managed`) still never inherits the owner's
    /// default token.
    pub fn saved_token_for_listener(&self, username: &str, managed: bool) -> Option<String> {
        self.saved_destination(username, managed)
            .map(|destination| destination.token)
    }

    /// [`Self::saved_token_for_listener`] with the address that token belongs to.
    pub fn saved_destination(&self, username: &str, managed: bool) -> Option<ListenDestination> {
        let name = username.trim();
        if !name.is_empty()
            && let Some(own) = self.user_token(name)
            && !own.trim().is_empty()
        {
            return Some(ListenDestination::new(own, self.user_url(name)));
        }
        (!managed && !self.token.trim().is_empty()).then(|| ListenDestination::new(&self.token, &self.url))
    }

    /// Where this listener's plays go and with which token; none while submission is off.
    pub fn destination_for_listener(&self, username: &str, managed: bool) -> Option<ListenDestination> {
        self.submit_external_plays
            .then(|| self.saved_destination(username, managed))
            .flatten()
    }

    /// The address the listener's own token belongs to; blank for ListenBrainz itself.
    pub fn user_url(&self, username: &str) -> &str {
        self.user_urls
            .iter()
            .find(|(name, _)| eq_ignore_case(name, username))
            .map_or("", |(_, url)| url.as_str())
    }

    /// The default token when it is one of ListenBrainz's own, for reading from ListenBrainz;
    /// empty when there is none or it belongs to another server.
    pub fn listen_brainz_token(&self) -> &str {
        if is_listen_brainz_itself(&self.url) {
            self.token.trim()
        } else {
            ""
        }
    }

    /// The server the admin set for this household in place of ListenBrainz, or None.
    pub fn home_url(&self) -> Option<&str> {
        (!is_listen_brainz_itself(&self.url)).then(|| self.url.trim())
    }

    /// The token for a listener. A family member Octo manages (`managed`) uses their own
    /// token or none: the default token is the owner's, and their listening is not.
    pub fn token_for_listener(&self, username: &str, managed: bool) -> Option<String> {
        self.destination_for_listener(username, managed)
            .map(|destination| destination.token)
    }
}

/// A token and the address of the server it belongs to; a blank address is ListenBrainz itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenDestination {
    pub token: String,
    pub url: String,
}

impl ListenDestination {
    /// ListenBrainz's own addresses count as no address at all.
    pub fn new(token: &str, url: &str) -> Self {
        let url = if is_listen_brainz_itself(url) {
            ""
        } else {
            url.trim()
        };
        Self {
            token: token.trim().to_string(),
            url: url.to_string(),
        }
    }
}

/// Whether an address is blank or one of listenbrainz.org's own.
pub fn is_listen_brainz_itself(address: &str) -> bool {
    let address = address.trim();
    if address.is_empty() {
        return true;
    }
    let host = address
        .split_once("://")
        .map_or(address, |(_, rest)| rest)
        .split(['/', ':', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(
        host.as_str(),
        "listenbrainz.org" | "www.listenbrainz.org" | "api.listenbrainz.org"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_brainz_settings_pick_the_listeners_token_then_the_default_and_respect_the_switch() {
        let mut settings = ListenBrainzSettings {
            token: " default ".into(),
            user_tokens: [
                ("Bob".to_string(), "bobs".to_string()),
                ("carol".into(), "  ".into()),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert_eq!(settings.token_for("bob").as_deref(), Some("bobs"));
        assert_eq!(settings.token_for("carol").as_deref(), Some("default"));
        assert_eq!(settings.token_for("alice").as_deref(), Some("default"));
        assert_eq!(settings.token_for("").as_deref(), Some("default"));
        settings.token = String::new();
        assert_eq!(settings.token_for("alice"), None);
        assert_eq!(settings.token_for("bob").as_deref(), Some("bobs"));
        settings.submit_external_plays = false;
        assert_eq!(settings.token_for("bob"), None);
        assert_eq!(
            settings.saved_token_for_listener("bob", true).as_deref(),
            Some("bobs")
        );
    }

    #[test]
    fn a_token_only_goes_to_the_address_it_belongs_to() {
        let settings = ListenBrainzSettings {
            token: "household".into(),
            url: " https://koito.example ".into(),
            user_tokens: [("alex", "alexs"), ("sam", "sams")]
                .map(|(name, token)| (name.to_string(), token.to_string()))
                .into(),
            user_urls: [("SAM".to_string(), "http://maloja.lan:42010".to_string())].into(),
            ..Default::default()
        };
        let went = |name: &str, managed: bool| {
            settings
                .destination_for_listener(name, managed)
                .map(|to| (to.token, to.url))
        };
        let pair = |token: &str, url: &str| Some((token.to_string(), url.to_string()));
        assert_eq!(went("owner", false), pair("household", "https://koito.example"));
        assert_eq!(went("alex", true), pair("alexs", ""));
        assert_eq!(went("sam", true), pair("sams", "http://maloja.lan:42010"));
        assert_eq!(went("kim", true), None);
        assert_eq!(settings.listen_brainz_token(), "");
        assert_eq!(settings.home_url(), Some("https://koito.example"));
    }

    #[test]
    fn listenbrainzs_own_addresses_count_as_no_address() {
        for own in [
            "",
            "  ",
            "https://listenbrainz.org/",
            "https://api.listenbrainz.org/1",
            "API.ListenBrainz.org",
        ] {
            assert!(is_listen_brainz_itself(own), "{own}");
            assert_eq!(ListenDestination::new("t", own).url, "");
        }
        for other in [
            "https://koito.example",
            "http://listenbrainz.org.evil.example",
            "lan",
        ] {
            assert!(!is_listen_brainz_itself(other), "{other}");
        }
        let settings = ListenBrainzSettings {
            token: " t ".into(),
            url: "https://listenbrainz.org".into(),
            ..Default::default()
        };
        assert_eq!(settings.listen_brainz_token(), "t");
        assert_eq!(settings.home_url(), None);
    }

    #[test]
    fn a_managed_listener_never_gets_the_default_token() {
        let settings = ListenBrainzSettings {
            token: "owners".into(),
            user_tokens: [("alex".to_string(), "alexs".to_string())].into_iter().collect(),
            submit_external_plays: false,
            ..Default::default()
        };
        assert_eq!(settings.token_for_listener("alex", true), None);
        assert_eq!(
            settings.saved_token_for_listener("alex", true).as_deref(),
            Some("alexs")
        );
        assert_eq!(settings.saved_token_for_listener("sam", true), None);
        assert_eq!(
            settings.saved_token_for_listener("sam", false).as_deref(),
            Some("owners")
        );
    }
}
