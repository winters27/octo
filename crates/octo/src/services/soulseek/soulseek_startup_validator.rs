use std::time::{Duration, Instant};

use async_trait::async_trait;
use octo_core::settings::SettingsStore;
use octo_core::validation::{BaseStartupValidator, ConsoleColor, IStartupValidator, ValidationResult};
use tokio_util::sync::CancellationToken;

use super::soulseek_client::SoulseekClient;
use crate::services::common::MusicFolder;

/// How long the startup check keeps asking an slskd that does not answer yet. slskd started
/// beside Octo answers its API a few seconds after Octo is up.
const REACH_FOR: Duration = Duration::from_secs(10);

/// How often the startup check asks slskd again while it waits.
const ASK_EVERY: Duration = Duration::from_secs(1);

/// Validates that slskd is reachable + that the music source is wired correctly.
pub struct SoulseekStartupValidator {
    /// The Soulseek settings: deliberately the values Octo started with.
    base_url: Option<String>,
    search_wait_seconds: i32,
    min_file_size_bytes: i64,
    client: SoulseekClient,
    /// The shared music folder the writers use, checked when startup validation runs.
    music_folder: MusicFolder,
    /// How long an slskd that does not answer is asked again before it is reported unreachable.
    reach_for: Duration,
    /// How often it is asked again meanwhile.
    ask_every: Duration,
}

impl SoulseekStartupValidator {
    pub fn new(settings: &SettingsStore, client: SoulseekClient, music_folder: MusicFolder) -> Self {
        let soulseek = settings.current().soulseek.clone();
        SoulseekStartupValidator {
            base_url: soulseek.base_url,
            search_wait_seconds: soulseek.search_wait_seconds,
            min_file_size_bytes: soulseek.min_file_size_bytes,
            client,
            music_folder,
            reach_for: REACH_FOR,
            ask_every: ASK_EVERY,
        }
    }

    /// The same check, asking an slskd that does not answer again every `ask_every` for up to
    /// `reach_for`.
    pub fn with_reach(mut self, reach_for: Duration, ask_every: Duration) -> Self {
        self.reach_for = reach_for;
        self.ask_every = ask_every;
        self
    }

    fn normalize(path: &str) -> String {
        path.replace('\\', "/").trim_end_matches('/').to_string()
    }

    /// Whether slskd answers, asked again every `ask_every` until it does or `reach_for` has
    /// passed (or the check is canceled).
    async fn reached(&self, cancellation_token: &CancellationToken) -> bool {
        let started = Instant::now();
        loop {
            if self.client.is_reachable().await {
                return true;
            }
            if started.elapsed() + self.ask_every > self.reach_for {
                return false;
            }
            tokio::select! {
                () = cancellation_token.cancelled() => return false,
                () = tokio::time::sleep(self.ask_every) => {}
            }
        }
    }
}

#[async_trait]
impl IStartupValidator for SoulseekStartupValidator {
    fn service_name(&self) -> &str {
        "Soulseek"
    }

    async fn validate(&self, cancellation_token: &CancellationToken) -> ValidationResult {
        println!();

        let base_url = self.base_url.as_deref().filter(|u| !u.trim().is_empty());
        let (Some(base_url), true) = (base_url, self.client.is_on()) else {
            BaseStartupValidator::write_status("Soulseek (slskd)", "OFF (optional)", ConsoleColor::Cyan);
            BaseStartupValidator::write_detail(
                "Downloads use the other sources. Set Soulseek__BaseUrl (e.g. http://slskd:5030) to use it.",
            );
            return ValidationResult::success("Soulseek is off", None);
        };

        BaseStartupValidator::write_status("Soulseek BaseUrl", base_url, ConsoleColor::Cyan);
        BaseStartupValidator::write_status(
            "Search wait",
            &format!("{}s", self.search_wait_seconds),
            ConsoleColor::Cyan,
        );
        BaseStartupValidator::write_status(
            "Min file size",
            &format!("{} MB", self.min_file_size_bytes / (1024 * 1024)),
            ConsoleColor::Cyan,
        );

        if !self.reached(cancellation_token).await {
            BaseStartupValidator::write_status("slskd API", "UNREACHABLE", ConsoleColor::Red);
            BaseStartupValidator::write_detail(
                "Check that slskd is running and Soulseek__BaseUrl + Username + Password are correct",
            );
            return ValidationResult::failure("-1", "slskd unreachable", ConsoleColor::Red);
        }

        BaseStartupValidator::write_status("slskd API", "REACHABLE", ConsoleColor::Green);

        // Diagnostic only: Octo finds finished files by watching its own
        // DownloadPath, so slskd writing anywhere else means downloads
        // "succeed" in slskd but never reach the library (issue #17).
        if let Some(slskd_downloads) = self
            .client
            .get_downloads_directory()
            .await
            .filter(|d| !d.is_empty())
        {
            let download_path = self.music_folder.current_string();
            let normalized = Self::normalize(&slskd_downloads);
            if normalized == Self::normalize(&download_path) || normalized == "/music" {
                BaseStartupValidator::write_status(
                    "slskd downloads dir",
                    &slskd_downloads,
                    ConsoleColor::Green,
                );
            } else if octo_core::common::dotnet::to_lower_invariant(&normalized).ends_with("/app/downloads") {
                BaseStartupValidator::write_status(
                    "slskd downloads dir",
                    &format!("{slskd_downloads} (MISCONFIGURED)"),
                    ConsoleColor::Yellow,
                );
                BaseStartupValidator::write_detail(
                    "slskd is writing to its internal default, which Octo cannot see.",
                );
                BaseStartupValidator::write_detail(
                    "Set SLSKD_DOWNLOADS_DIR=/music on the slskd container (or point slskd's",
                );
                BaseStartupValidator::write_detail(&format!(
                    "downloads dir at the same directory as Octo's DownloadPath: {download_path})."
                ));
                BaseStartupValidator::write_detail(
                    "If already set, check slskd.yml for a directories.downloads entry: a",
                );
                BaseStartupValidator::write_detail("yaml value overrides the environment variable.");
            } else {
                // A path we can't judge from inside this container: different
                // mounts can make distinct strings point at the same host dir.
                BaseStartupValidator::write_status(
                    "slskd downloads dir",
                    &slskd_downloads,
                    ConsoleColor::Cyan,
                );
            }
        }

        ValidationResult::success("Soulseek validation passed", None)
    }
}

#[cfg(test)]
mod tests {
    use octo_core::settings::{AppSettings, SoulseekSettings};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn store(base_url: Option<String>) -> SettingsStore {
        SettingsStore::for_tests(AppSettings {
            soulseek: SoulseekSettings {
                base_url,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn validator(settings: &SettingsStore) -> SoulseekStartupValidator {
        SoulseekStartupValidator::new(
            settings,
            SoulseekClient::new(&settings.current().soulseek),
            MusicFolder::new(settings),
        )
    }

    #[tokio::test]
    async fn without_a_base_url_soulseek_is_off_and_optional() {
        let result = validator(&store(Some(" ".into())))
            .validate(&CancellationToken::new())
            .await;
        assert!(result.is_valid);
        assert_eq!(result.details.as_deref(), Some("Soulseek is off"));

        let switched_off = SettingsStore::for_tests(AppSettings {
            soulseek: SoulseekSettings {
                enabled: false,
                base_url: Some("http://127.0.0.1:1".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let result = validator(&switched_off).validate(&CancellationToken::new()).await;
        assert!(result.is_valid);
        assert_eq!(result.details.as_deref(), Some("Soulseek is off"));
    }

    #[tokio::test]
    async fn an_slskd_that_does_not_answer_is_unreachable() {
        let started = std::time::Instant::now();
        let result = validator(&store(Some("http://127.0.0.1:1".into())))
            .with_reach(Duration::from_millis(300), Duration::from_millis(50))
            .validate(&CancellationToken::new())
            .await;
        assert!(!result.is_valid);
        assert_eq!(result.details.as_deref(), Some("slskd unreachable"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "asked only as long as it was told"
        );
    }

    /// Started beside Octo, slskd's API answers a moment after Octo's check begins: the check
    /// asks again until it does, and reports it reachable.
    #[tokio::test]
    async fn an_slskd_whose_api_comes_up_a_moment_later_is_reachable() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/application"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(3)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v0/application"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .with_priority(2)
            .mount(&server)
            .await;
        let settings = store(Some(server.uri()));
        let result = validator(&settings)
            .with_reach(Duration::from_secs(5), Duration::from_millis(50))
            .validate(&CancellationToken::new())
            .await;
        assert!(result.is_valid, "{:?}", result.details);
        let asked = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == "/api/v0/application")
            .count();
        assert!(asked >= 4, "asked again until it answered: {asked}");
    }

    /// A canceled check stops asking at once.
    #[tokio::test]
    async fn a_canceled_check_stops_asking() {
        let token = CancellationToken::new();
        token.cancel();
        let started = std::time::Instant::now();
        let result = validator(&store(Some("http://127.0.0.1:1".into())))
            .with_reach(Duration::from_secs(60), Duration::from_secs(1))
            .validate(&token)
            .await;
        assert!(!result.is_valid);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_reachable_slskd_passes_whatever_its_downloads_directory() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/application"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v0/options"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"directories":{"downloads":"/app/downloads"}}"#),
            )
            .mount(&server)
            .await;
        let settings = store(Some(server.uri()));
        let checker = validator(&settings);
        assert_eq!(checker.service_name(), "Soulseek");
        assert_eq!(
            checker.music_folder.current(),
            std::path::PathBuf::from("./downloads")
        );
        let result = checker.validate(&CancellationToken::new()).await;
        assert!(result.is_valid);
        assert_eq!(result.details.as_deref(), Some("Soulseek validation passed"));
        assert_eq!(SoulseekStartupValidator::normalize(r"C:\music\"), "C:/music");
    }

    #[tokio::test]
    async fn validate_compares_against_music_folder_current() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v0/application"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v0/options"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string(r#"{"directories":{"downloads":"/srv/music"}}"#),
            )
            .mount(&server)
            .await;
        let settings = store(Some(server.uri()));
        settings.set_raw("Library:DownloadPath", Some("/srv/music"));
        let music_folder = MusicFolder::new(&settings);
        let checker = SoulseekStartupValidator::new(
            &settings,
            SoulseekClient::new(&settings.current().soulseek),
            music_folder.clone(),
        );
        // A later save to Library:DownloadPath does not change the active folder until restart.
        settings.set_raw("Library:DownloadPath", Some("/other"));
        assert_eq!(checker.music_folder.current_string(), "/srv/music");
        let result = checker.validate(&CancellationToken::new()).await;
        assert!(result.is_valid);
    }
}
