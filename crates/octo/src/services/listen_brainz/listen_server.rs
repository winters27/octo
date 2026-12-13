//! Where a listener's plays are sent: ListenBrainz, or a server of their own that takes plays the
//! way ListenBrainz does (Koito, Maloja) at an address an admin typed. Such an address is asked
//! only for the two ListenBrainz calls Octo makes, home network addresses included, redirects
//! are never followed with the token, and nothing it answers is shown or logged beyond its
//! status.

use std::time::Duration;

use octo_core::settings::{ListenBrainzSettings, ListenDestination, is_listen_brainz_itself};
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use url::Url;

use crate::services::address_guard::{GuardedResolver, names_blocked_host, was_blocked};
use crate::services::framework::HttpAnswer;
use crate::services::framework::http::client_builder;
use crate::services::http_client_factory::{connect_failure_message, timeout_message};

/// Koito looks up each song before it answers, so it gets longer than ListenBrainz itself.
pub const OTHER_SERVER_TIMEOUT: Duration = Duration::from_secs(30);

/// The most of an answer that is read: either call answers with a line of JSON.
pub const MOST_ANSWER_BYTES: usize = 64 * 1024;

/// Where Koito and Maloja answer as ListenBrainz does, below their own address.
const COMPATIBLE_PATH: &str = "/apis/listenbrainz";

pub const NOT_AN_ADDRESS: &str =
    "Type the whole address, starting with http:// or https://, such as http://192.168.1.5:4110.";
pub const SIGN_IN_IN_ADDRESS: &str =
    "Leave the username and password out of the address. The token goes in its own box.";
pub const BLOCKED_ADDRESS: &str = "Octo can't send plays to that address.";

/// The client for addresses people typed.
pub fn other_server_client() -> reqwest::Client {
    client_builder()
        .timeout(OTHER_SERVER_TIMEOUT)
        .dns_resolver(std::sync::Arc::new(GuardedResolver))
        .redirect(Policy::none())
        .build()
        .expect("the client for other listen servers builds")
}

/// A typed address as it is kept: without the parts of ListenBrainz's own paths people copy along,
/// and blank for ListenBrainz itself. `Err` says what to type instead.
pub fn typed_address(raw: &str) -> Result<String, &'static str> {
    if is_listen_brainz_itself(raw) {
        return Ok(String::new());
    }
    let address = Url::parse(raw.trim()).map_err(|_| NOT_AN_ADDRESS)?;
    if !matches!(address.scheme(), "http" | "https")
        || address.host().is_none()
        || address.query().is_some()
        || address.fragment().is_some()
    {
        return Err(NOT_AN_ADDRESS);
    }
    if !address.username().is_empty() || address.password().is_some() {
        return Err(SIGN_IN_IN_ADDRESS);
    }
    if names_blocked_host(&address) {
        return Err(BLOCKED_ADDRESS);
    }
    let mut kept = address.as_str().trim_end_matches('/');
    for tail in ["/submit-listens", "/validate-token", "/1"] {
        kept = kept.strip_suffix(tail).unwrap_or(kept).trim_end_matches('/');
    }
    Ok(kept.to_string())
}

/// Where the ListenBrainz calls may be below a kept address, the likelier first.
pub fn possible_bases(address: &str) -> Vec<String> {
    if address.ends_with(COMPATIBLE_PATH) {
        vec![address.to_string()]
    } else {
        vec![format!("{address}{COMPATIBLE_PATH}"), address.to_string()]
    }
}

/// What people read for an address: its host, and its port when it names one.
pub fn server_name(address: &str) -> String {
    if is_listen_brainz_itself(address) {
        return "ListenBrainz".to_string();
    }
    match Url::parse(address.trim()) {
        Ok(url) => match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => "that address".to_string(),
        },
        Err(_) => "that address".to_string(),
    }
}

/// A server a listener may give a token for without typing an address: only an admin types one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenServer {
    pub name: String,
    pub url: String,
}

/// The servers a listener may pick from: ListenBrainz, the one the admin set for the household,
/// and the one their own token already belongs to.
pub fn servers_for(settings: &ListenBrainzSettings, username: &str) -> Vec<ListenServer> {
    let mut servers: Vec<ListenServer> = Vec::new();
    for url in ["", settings.home_url().unwrap_or(""), settings.user_url(username)] {
        let server = ListenServer {
            name: server_name(url),
            url: ListenDestination::new("", url).url,
        };
        if !servers.iter().any(|known| known.name == server.name) {
            servers.push(server);
        }
    }
    servers
}

/// The server a listener's own token belongs to; ListenBrainz while they have none.
pub fn current_server(settings: &ListenBrainzSettings, username: &str) -> ListenServer {
    let url = match settings.user_token(username) {
        Some(token) if !token.trim().is_empty() => settings.user_url(username),
        _ => "",
    };
    ListenServer {
        name: server_name(url),
        url: ListenDestination::new("", url).url,
    }
}

/// The server a listener named for their token, one of [`servers_for`]; the one they have now
/// when they named none. `Err` says it is not one of them.
pub fn chosen_server(
    settings: &ListenBrainzSettings,
    username: &str,
    named: Option<&str>,
) -> Result<ListenServer, String> {
    let Some(named) = named.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(current_server(settings, username));
    };
    servers_for(settings, username)
        .into_iter()
        .find(|server| server.name.eq_ignore_ascii_case(named))
        .ok_or_else(|| "Your admin has not set that server up. Reload the page and pick another.".to_string())
}

/// What a call that got no answer says.
pub fn no_answer_message(error: &reqwest::Error, timeout: Duration) -> String {
    if was_blocked(error) {
        BLOCKED_ADDRESS.to_string()
    } else if error.is_timeout() {
        timeout_message(timeout)
    } else {
        connect_failure_message(error)
    }
}

/// What an address that takes none of ListenBrainz's calls says.
pub fn not_a_listen_server(name: &str) -> String {
    format!("{name} answered, but not the way ListenBrainz does. Check the address.")
}

/// What a redirect to another server says, such as one to the https:// form of an http:// address
/// or to a sign-in gateway; None for one that stays on the server asked.
pub fn onward_words(response: &reqwest::Response, name: &str) -> Option<String> {
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    words_for_onward(response.url(), location, name)
}

fn words_for_onward(asked: &Url, location: &str, name: &str) -> Option<String> {
    let onward = asked.join(location).ok()?;
    if !matches!(onward.scheme(), "http" | "https") || onward.origin() == asked.origin() {
        return None;
    }
    let server = onward.origin().ascii_serialization();
    Some(if onward.host() == asked.host() {
        format!("{name} sends callers on to {server}. Use that address instead.")
    } else {
        format!(
            "{name} sends callers on to {server}. If that is a sign-in page, use an address that skips it, such as the server's own on your network."
        )
    })
}

/// Whether an answer reads as a ListenBrainz one to a token check: the check itself, or a
/// refusal in JSON. A web page at the same address is neither.
pub fn answers_like_listen_brainz(answer: &HttpAnswer) -> bool {
    let Ok(body) = answer.json() else {
        return false;
    };
    if answer.is_success() {
        body.get("valid").is_some()
    } else {
        answer.status == reqwest::StatusCode::UNAUTHORIZED && body.is_object()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_kept_without_listenbrainzs_own_paths() {
        for (typed, kept) in [
            ("http://192.168.1.5:4110", "http://192.168.1.5:4110"),
            (" https://koito.example/ ", "https://koito.example"),
            (
                "https://koito.example/apis/listenbrainz/1/",
                "https://koito.example/apis/listenbrainz",
            ),
            (
                "https://maloja.example/apis/listenbrainz/1/submit-listens",
                "https://maloja.example/apis/listenbrainz",
            ),
            ("", ""),
            ("https://api.listenbrainz.org/1", ""),
        ] {
            assert_eq!(typed_address(typed).as_deref(), Ok(kept), "{typed}");
        }
    }

    #[test]
    fn an_address_octo_may_not_or_cannot_ask_is_refused_in_words() {
        for (typed, words) in [
            ("koito.lan:4110", NOT_AN_ADDRESS),
            ("192.168.1.5:4110", NOT_AN_ADDRESS),
            ("ftp://koito.lan", NOT_AN_ADDRESS),
            ("http://koito.lan/?token=x", NOT_AN_ADDRESS),
            ("http://me:secret@koito.lan", SIGN_IN_IN_ADDRESS),
            ("http://169.254.169.254/latest", BLOCKED_ADDRESS),
            ("http://metadata.google.internal", BLOCKED_ADDRESS),
        ] {
            assert_eq!(typed_address(typed), Err(words), "{typed}");
        }
    }

    #[test]
    fn a_listener_picks_from_the_servers_an_admin_set_and_never_names_an_address() {
        let settings = ListenBrainzSettings {
            url: "http://koito.lan:4110".into(),
            user_tokens: [("alex".to_string(), "t".to_string())].into(),
            user_urls: [("Alex".to_string(), "https://maloja.example".to_string())].into(),
            ..Default::default()
        };
        let names = |user: &str| -> Vec<String> {
            servers_for(&settings, user)
                .into_iter()
                .map(|server| server.name)
                .collect()
        };
        assert_eq!(
            names("alex"),
            ["ListenBrainz", "koito.lan:4110", "maloja.example"]
        );
        assert_eq!(names("sam"), ["ListenBrainz", "koito.lan:4110"]);
        assert_eq!(servers_for(&ListenBrainzSettings::default(), "sam").len(), 1);

        let picked =
            |user: &str, named: Option<&str>| chosen_server(&settings, user, named).map(|server| server.url);
        assert_eq!(picked("alex", None).as_deref(), Ok("https://maloja.example"));
        assert_eq!(picked("sam", None).as_deref(), Ok(""));
        assert_eq!(
            picked("sam", Some("koito.lan:4110")).as_deref(),
            Ok("http://koito.lan:4110")
        );
        for refused in ["http://router.lan", "maloja.example"] {
            assert!(picked("sam", Some(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn koitos_path_is_tried_before_the_bare_address() {
        assert_eq!(
            possible_bases("http://koito:4110"),
            ["http://koito:4110/apis/listenbrainz", "http://koito:4110"]
        );
        assert_eq!(
            possible_bases("http://koito:4110/apis/listenbrainz"),
            ["http://koito:4110/apis/listenbrainz"]
        );
    }

    #[test]
    fn people_read_a_servers_host_and_port() {
        assert_eq!(server_name(""), "ListenBrainz");
        assert_eq!(
            server_name("http://koito.lan:4110/apis/listenbrainz"),
            "koito.lan:4110"
        );
        assert_eq!(server_name("https://koito.example"), "koito.example");
    }

    #[test]
    fn a_redirect_to_another_server_is_named_and_one_to_a_page_of_its_own_is_not() {
        let asked = Url::parse("http://koito.lan/apis/listenbrainz/1/validate-token").expect("an address");
        let words = |location: &str| words_for_onward(&asked, location, "koito.lan");
        assert_eq!(
            words("https://koito.lan/apis/listenbrainz/1/validate-token").as_deref(),
            Some("koito.lan sends callers on to https://koito.lan. Use that address instead.")
        );
        assert!(words("https://auth.lan/?rd=x").is_some_and(|said| said.contains("sign-in page")));
        assert_eq!(words("/login"), None);
        assert_eq!(words("javascript:alert(1)"), None);
    }
}
