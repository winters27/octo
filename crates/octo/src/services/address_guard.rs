//! A guard for web addresses a person types and this server then asks: home network addresses
//! are fine (that is where a household's own servers are), and a cloud machine's metadata
//! service, link-local, multicast and unspecified addresses never are, whether written in the
//! address or found for its name.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tracing::warn;

/// The error a client with [`GuardedResolver`] fails with for a name that leads nowhere Octo may
/// ask.
#[derive(Debug)]
pub struct BlockedAddress;

impl fmt::Display for BlockedAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("that address is not allowed")
    }
}

impl std::error::Error for BlockedAddress {}

/// Looks names up as usual, refusing any that leads to an address Octo may not ask.
pub struct GuardedResolver;

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            type Failure = Box<dyn std::error::Error + Send + Sync>;
            if is_blocked_host(&host) {
                warn!("Refused to look up the metadata host '{host}'");
                return Err(Failure::from(BlockedAddress));
            }
            let found: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(Failure::from)?
                .collect();
            if found.is_empty() {
                return Err(Failure::from(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("Host '{host}' did not resolve to any address."),
                )));
            }
            if let Some(blocked) = found.iter().find(|address| is_blocked_ip(address.ip())) {
                warn!("Refused host '{host}', which leads to {}", blocked.ip());
                return Err(Failure::from(BlockedAddress));
            }
            let addresses: Addrs = Box::new(found.into_iter());
            Ok(addresses)
        })
    }
}

/// Whether a request failed because [`GuardedResolver`] refused its host.
pub fn was_blocked(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if cause.is::<BlockedAddress>() {
            return true;
        }
        source = cause.source();
    }
    false
}

/// Whether the host written in an address is one Octo may not ask. A name is looked up, and
/// judged again, by [`GuardedResolver`] on every request.
pub fn names_blocked_host(address: &url::Url) -> bool {
    match address.host() {
        Some(url::Host::Ipv4(ip)) => is_blocked_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_blocked_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(name)) => {
            let bare = name.trim_start_matches('[').trim_end_matches(']');
            is_blocked_host(name) || bare.parse::<IpAddr>().is_ok_and(is_blocked_ip)
        }
        None => true,
    }
}

/// Redirect policy matching reqwest's default hop limit while refusing any hop to a blocked host.
pub fn guarded_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if names_blocked_host(attempt.url()) {
            warn!(
                "Refused redirect to blocked host '{}'",
                attempt.url().host_str().unwrap_or("")
            );
            return attempt.error(BlockedAddress);
        }
        attempt.follow()
    })
}

/// Whether `raw` parses as an http/https URL whose host is blocked (e.g. cloud metadata or
/// link-local). Used at entry points for literal IP addresses, since reqwest only calls
/// [`GuardedResolver`] for domain names.
pub fn is_blocked_url(raw: &str) -> bool {
    url::Url::parse(raw.trim())
        .ok()
        .is_some_and(|u| names_blocked_host(&u))
}

fn is_blocked_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "metadata.google.internal"
        || lower == "metadata.goog"
        || lower == "instance-data"
        || lower.ends_with(".metadata.google.internal")
}

fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            let link_local = (segments[0] & 0xffc0) == 0xfe80;
            let metadata = segments == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
            link_local || metadata || v6.is_unspecified() || v6.is_multicast()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked(address: &str) -> bool {
        names_blocked_host(&url::Url::parse(address).expect("an address"))
    }

    #[test]
    fn home_addresses_pass_and_metadata_and_link_local_ones_do_not() {
        for home in [
            "http://192.168.1.5:4110",
            "http://10.0.0.2",
            "http://127.0.0.1:4110",
            "http://koito:4110",
            "http://[::1]:4110",
            "http://[fd12::5]",
            "https://koito.example.com",
        ] {
            assert!(!blocked(home), "{home}");
        }
        for never in [
            "http://169.254.169.254",
            "http://2852039166/",
            "http://[::ffff:169.254.169.254]",
            "http://[fd00:ec2::254]",
            "http://[fe80::1]",
            "http://0.0.0.0",
            "http://224.0.0.1",
            "http://metadata.google.internal",
            "http://metadata.goog.",
        ] {
            assert!(blocked(never), "{never}");
        }
    }

    #[tokio::test]
    async fn a_client_refuses_a_name_it_may_not_look_up_and_says_why() {
        let client = reqwest::Client::builder()
            .dns_resolver(std::sync::Arc::new(GuardedResolver))
            .build()
            .expect("the client builds");
        let error = client
            .get("http://metadata.google.internal/")
            .send()
            .await
            .expect_err("the name is refused");
        assert!(was_blocked(&error));
    }

    #[tokio::test]
    async fn guarded_redirect_policy_refuses_hop_to_metadata_ip() {
        use wiremock::matchers::any;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::builder().start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "http://169.254.169.254/latest/meta-data/"),
            )
            .mount(&server)
            .await;

        let client = crate::services::http_client_factory::builder()
            .build()
            .expect("builder succeeds");
        let error = client
            .get(server.uri())
            .send()
            .await
            .expect_err("redirect to IMDS must be refused");
        assert!(was_blocked(&error));
    }

    #[test]
    fn is_blocked_url_catches_literal_metadata_and_allows_home_urls() {
        assert!(is_blocked_url("http://169.254.169.254/latest/meta-data"));
        assert!(is_blocked_url("http://[fd00:ec2::254]/latest"));
        assert!(is_blocked_url("http://metadata.google.internal/"));
        assert!(!is_blocked_url("http://127.0.0.1:4533"));
        assert!(!is_blocked_url("http://192.168.1.10:5030"));
        assert!(!is_blocked_url("https://ntfy.sh/octo"));
    }
}
