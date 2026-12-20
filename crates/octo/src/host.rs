//! The process: logging, the settings store and its watcher, the state, the listener, the
//! workers, and a graceful shutdown on SIGINT/SIGTERM (or a stop the app asks for itself) within
//! the 10 s shutdown budget.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use anyhow::Context as _;
use octo_core::json::dom::Node;
use octo_core::settings::{JsonObject, SettingsStore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::app::AppState;
use crate::controllers::crash_reports::panics::ingest_pending;
use crate::http::pipeline::{self, App};
use crate::http::static_files::{StaticAssets, StaticRoots};
use crate::logging::{self, HOSTING_LIFETIME};
use crate::middleware::admin_port_split::{LocalPort, effective_admin_port};
use crate::services::admin::deploy_facts::DeployFacts;
use crate::services::crash_reports::server_panic::{
    IngestMode, drain_notes, install_panic_hook, pending_dir_in, set_stop_drain_bound,
};
use crate::services::own_library::drain::LIBRARY_CLOSE_MARGIN;
use crate::services::updates::native_install::install_kind;
use crate::workers::SHUTDOWN_TIMEOUT;

/// The address the container image listens on (`ASPNETCORE_URLS=http://+:8080`).
pub const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8080);

/// The address to listen on from `ASPNETCORE_URLS`: its first `http://` entry, where `+`, `*`
/// and an empty host mean every interface and `localhost` the loopback; the port defaults to
/// 80. Without a usable entry, `0.0.0.0:8080`.
pub fn bind_address(urls: Option<&str>) -> SocketAddr {
    let Some(urls) = urls else { return DEFAULT_BIND };
    for entry in urls.split(';').map(str::trim) {
        if entry.len() < 7 || !entry[..7].eq_ignore_ascii_case("http://") {
            continue;
        }
        let authority = entry[7..].split('/').next().unwrap_or("");
        if let Some(addr) = parse_authority(authority) {
            return addr;
        }
        eprintln!("Ignoring ASPNETCORE_URLS entry {entry}: not a host and port Octo can bind");
    }
    DEFAULT_BIND
}

fn parse_authority(authority: &str) -> Option<SocketAddr> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        // [::1]:8080
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => 80,
            None => return None,
        };
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (authority.to_string(), 80),
        }
    };
    let ip = match host.as_str() {
        "" | "+" | "*" | "0.0.0.0" => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        h if h.eq_ignore_ascii_case("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        // Any other host name binds to every interface.
        h => h.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    };
    Some(SocketAddr::new(ip, port))
}

/// Resolves on SIGINT, SIGTERM or a canceled `lifetime` (the app stopping itself).
pub async fn shutdown_signal(lifetime: CancellationToken) {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("Could not listen for Ctrl+C: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                error!("Could not listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
        _ = lifetime.cancelled() => {}
    }
}

/// The exit status when this system lacks something only its owner can install, so starting
/// again would fail the same way (`EX_CONFIG`). The example `octo.service` does not restart on it.
pub const SYSTEM_SETUP_EXIT: i32 = 78;

/// Why Octo cannot make HTTPS calls on this system, as one log line that names the fix, or
/// `None` when it can. Every HTTP client Octo builds trusts the system's root certificates; with
/// none installed (no `ca-certificates` package) building one fails, so this asks once, before
/// anything builds a client.
pub fn https_unavailable() -> Option<String> {
    let error = reqwest::Client::builder().build().err()?;
    // The innermost cause says what is missing ("builder error" around it says nothing).
    let mut root: &dyn std::error::Error = &error;
    while let Some(source) = root.source() {
        root = source;
    }
    Some(no_https_line(&root.to_string()))
}

/// The line [`https_unavailable`] logs, for the innermost cause the HTTP client gave.
pub fn no_https_line(cause: &str) -> String {
    format!(
        "Octo can't start: this system has no root certificates, so no HTTPS call could be trusted ({cause}). \
         Install ca-certificates (on Debian and Ubuntu: apt install ca-certificates), then start Octo again."
    )
}

/// Runs Octo until it is told to stop.
pub async fn run() -> anyhow::Result<()> {
    let log_file = logging::init();
    let settings_path = SettingsStore::default_settings_path();
    if let Some(config_dir) = settings_path.parent().filter(|p| !p.as_os_str().is_empty())
        && let Some(result) = crate::services::backup::apply_pending_restore_if_ready(config_dir, None)
    {
        if result.ok {
            info!(
                target: "Program",
                "Applied staged backup restore ({} databases, {} files); previous data kept in {}",
                result.restored_databases,
                result.restored_files,
                result.before_restore_dir.as_deref().unwrap_or("before-restore")
            );
        } else {
            error!(
                target: "Program",
                "Staged backup restore failed and was rolled back: {}",
                result.error.as_deref().unwrap_or("unknown error")
            );
        }
    }
    let store = SettingsStore::load(&settings_path);
    let gate = store.current().gate.clone();
    set_stop_drain_bound(gate.config_watchdog());
    install_panic_hook(
        pending_dir_in(&settings_path),
        log_file.clone(),
        gate.panic_note_wait(),
    );
    if let Some(line) = https_unavailable() {
        error!(target: "Program", "{line}");
        std::process::exit(SYSTEM_SETUP_EXIT);
    }

    if let Err(e) = store.start_watching() {
        error!("Could not watch {} for changes: {e:#}", settings_path.display());
    }
    // RestartTracker is snapshotted here, before the dashboard or first-run automation can
    // change anything.
    let startup = store.fix_startup_mode();
    crate::services::library::stamp_written::fix_process_mode(startup.is_octo());
    let state = AppState::build(store);
    state.set_log_file(log_file);
    if startup.is_octo() {
        if let Err(e) = state.accounts.open_store().await {
            warn!("Could not open accounts.db at startup: {e}");
        }
        // Chosen now, and again after every account change (E7a), so the first admin made on a
        // new install becomes the keeper without a restart.
        state.accounts.keep_keeper_in(state.settings.clone()).await;
    }
    // Wanted keeps its rows here in both modes.
    if let Err(e) = state.user_data.open_store().await {
        warn!("Could not open userdata.db at startup: {e}");
    }
    let _ = ingest_pending(&state, IngestMode::Startup).await;

    let roots = StaticRoots::from_env();
    let assets = tokio::task::spawn_blocking(move || {
        let assets = StaticAssets::load(&roots);
        (roots, assets)
    })
    .await
    .context("loading the static files")?;
    let (roots, assets) = assets;
    if assets.is_empty() {
        warn!(
            "No static files found (web root {:?}, assets {:?}); /admin will not load",
            roots.wwwroot, roots.assets
        );
    }
    // The dashboard on a port of its own, when asked for (read once: restart to apply). Its port
    // is added to the one Octo already listens on.
    let urls = std::env::var("ASPNETCORE_URLS").ok();
    let http_ports = std::env::var("ASPNETCORE_HTTP_PORTS").ok();
    let configured_admin_port = state.settings.current().admin.port;
    let admin_port = effective_admin_port(urls.as_deref(), http_ports.as_deref(), configured_admin_port);
    if configured_admin_port > 0 && admin_port == 0 {
        eprintln!(
            "Admin:Port {configured_admin_port} is already one of Octo's own ports, so the dashboard keeps sharing it."
        );
    }
    // How this Octo is deployed, read once for the dashboard: its install kind, the port the
    // music apps use, and the ports bound below.
    let addr = bind_address(urls.as_deref());
    let deploy = DeployFacts::from_lookup(
        |name| std::env::var(name).ok(),
        install_kind(),
        addr.port(),
        admin_port,
    );
    let _ = state.deploy.set(deploy);
    announce_sign_in(&state, admin_port);
    let app = pipeline::build(state.clone(), &assets, admin_port);
    // The Brotli and gzip variants, after the listener is up; plain bodies until then.
    let warming = assets.clone();
    tokio::task::spawn_blocking(move || warming.warm_all());

    // First-run automation, in the background while the host starts.
    tokio::spawn(first_run(state.clone()));

    // Octo's input in Music Assistant, when OCTO_SENDSPIN_SERVER names a Sendspin server.
    crate::services::sendspin::start(&state);

    tokio::spawn({
        let validation = state.startup_validation.clone();
        async move { validation.start().await }
    });

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    info!(target: HOSTING_LIFETIME, "Now listening on: http://{addr}");
    let admin_listener = if admin_port > 0 {
        let admin_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), admin_port);
        let bound = tokio::net::TcpListener::bind(admin_addr)
            .await
            .with_context(|| format!("binding {admin_addr}"))?;
        info!(target: HOSTING_LIFETIME, "Now listening on: http://{admin_addr}");
        Some(bound)
    } else {
        None
    };

    state.workers.start();
    info!(target: HOSTING_LIFETIME, "Application started. Press Ctrl+C to shut down.");

    let lifetime = state.lifetime.clone();
    let stop = CancellationToken::new();
    let server_stop = stop.clone();
    let main_app = on_port(app.clone(), addr.port());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::ServiceExt::into_make_service_with_connect_info::<SocketAddr>(main_app),
        )
        .with_graceful_shutdown(async move { server_stop.cancelled().await })
        .await
    });
    let admin_server = admin_listener.map(|admin_listener| {
        let admin_app = on_port(app, admin_port);
        let admin_stop = stop.clone();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(
                admin_listener,
                axum::ServiceExt::into_make_service_with_connect_info::<SocketAddr>(admin_app),
            )
            .with_graceful_shutdown(async move { admin_stop.cancelled().await })
            .await
            {
                error!("The dashboard's own port failed: {e}");
            }
        })
    });

    shutdown_signal(lifetime.clone()).await;
    info!(target: HOSTING_LIFETIME, "Application is shutting down...");
    stop_action_drivers(&state).await;
    lifetime.cancel();
    stop.cancel();

    // One budget for the in-flight requests and the workers together. The own library's store
    // stays open while both ports drain, and closes when they have or a margin before the
    // deadline, whichever comes first.
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    let drained = CancellationToken::new();
    let server_done = {
        let drained = drained.clone();
        async move {
            match tokio::time::timeout_at(deadline, server).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(e))) => error!("The server failed while stopping: {e}"),
                Ok(Err(e)) => error!("The server task failed: {e}"),
                Err(_) => warn!("Requests still running after the shutdown timeout were dropped"),
            }
            if let Some(admin_server) = admin_server {
                match tokio::time::timeout_at(deadline, admin_server).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => error!("The dashboard's own port task failed: {e}"),
                    Err(_) => {
                        warn!("Dashboard requests still running after the shutdown timeout were dropped")
                    }
                }
            }
            drained.cancel();
        }
    };
    let library_closed = {
        let drained = drained.clone();
        state.own_library.close_after_drain(
            async move { drained.cancelled().await },
            SHUTDOWN_TIMEOUT.saturating_sub(LIBRARY_CLOSE_MARGIN),
        )
    };
    let (_, report, ()) = tokio::join!(
        server_done,
        state.workers.shutdown_until(deadline),
        library_closed
    );
    state.connect.close_places().await;
    state.accounts.close().await;
    state.user_data.close().await;
    if !report.abandoned.is_empty() {
        warn!(
            "Abandoned background workers at shutdown: {}",
            report.abandoned.join(", ")
        );
    }
    finish_action_runtime_shutdown(&state).await;
    let drain_bound = state.settings.current().gate.config_watchdog();
    let _ = tokio::task::spawn_blocking(move || drain_notes(drain_bound)).await;
    Ok(())
}

/// Stops the action drivers OS thread before cancelling the app lifetime token so woken action
/// workers cannot emit `WorkerEnded` to a live driver and close entries that belong to the next
/// boot.
pub(crate) async fn stop_action_drivers(state: &AppState) {
    let drivers = std::sync::Arc::clone(&state.action_drivers);
    let _ = tokio::task::spawn_blocking(move || drivers.shutdown()).await;
}

/// Finishes action runtime shutdown after HTTP and background workers drain: wait for all
/// main-runtime action supervisors to finish and drop their `Joiners` seats, then shut down the
/// journal flusher OS thread for its final save.
pub(crate) async fn finish_action_runtime_shutdown(state: &AppState) {
    state.library_action_executor.shutdown_supervisors().await;

    let journal = std::sync::Arc::clone(&state.library_action_journal);
    let _ = tokio::task::spawn_blocking(move || journal.shutdown()).await;
}

#[cfg(test)]
async fn shutdown_action_runtime_with_hook(state: &AppState, mut on_step: impl FnMut(&'static str)) {
    stop_action_drivers(state).await;
    on_step("drivers");

    state.library_action_executor.shutdown_supervisors().await;
    on_step("supervisors");

    let journal = std::sync::Arc::clone(&state.library_action_journal);
    let _ = tokio::task::spawn_blocking(move || journal.shutdown()).await;
    on_step("journal");
}

/// The app as one listener serves it: every request carries the port it came in on, which the
/// admin port split reads.
fn on_port(app: App, port: u16) -> App {
    use tower::ServiceExt as _;
    App::new(app.map_request(move |mut req: axum::extract::Request| {
        req.extensions_mut().insert(LocalPort(port));
        req
    }))
}

/// What the log says about the sign-in at start: an unknown `Admin:SignIn` value, the
/// sign-in being off, or where the recovery code is (the code itself while no Navidrome is set,
/// since there is no other way in then), and the dashboard's own port.
fn announce_sign_in(state: &AppState, admin_port: u16) {
    let settings = state.settings.current();
    let admin = &settings.admin;
    if !admin.sign_in_known() {
        warn!(
            target: "Program",
            "Admin:SignIn is \"{}\", which Octo does not know, so the dashboard sign-in stays on.",
            admin.sign_in
        );
    }
    if admin.sign_in_off() {
        warn!(
            target: "Program",
            "The dashboard sign-in is OFF (ADMIN_SIGN_IN=off). Anyone who can reach Octo can change it."
        );
    } else {
        let recovery = &state.admin_recovery_code;
        let code = recovery.current();
        let no_navidrome = settings.server.mode != octo_core::settings::ServerMode::Octo
            && state
                .settings
                .raw("Subsonic:Url")
                .is_none_or(|url| octo_core::common::dotnet::is_blank(&url));
        match code {
            Some(code) if no_navidrome => info!(
                target: "Program",
                "No Navidrome is set yet, so sign in to the dashboard with the recovery code {code} (also in {}).",
                recovery.file_path().display()
            ),
            _ => info!(
                target: "Program",
                "Locked out of the dashboard? The recovery code is in {}.",
                recovery.file_path().display()
            ),
        }
    }
    if admin_port > 0 {
        info!(
            target: "Program",
            "The dashboard answers only on port {admin_port} now; Octo's own port refuses it."
        );
    }
}

/// First-run automation (best-effort, background). Octo is an accessory to an existing
/// Navidrome, so it self-configures what it can: if no upstream URL is set, scan the LAN and
/// adopt the server when exactly one is found; then detect the music folder from it. Anything
/// ambiguous (several servers, none found) is left for the dashboard so we never silently point
/// at the wrong server.
pub async fn first_run(state: AppState) {
    if state.settings.startup_mode().is_octo() {
        state.own_library.music_folder_known();
        return;
    }
    let url_missing = state
        .settings
        .current()
        .subsonic
        .url
        .as_deref()
        .is_none_or(|u| u.trim().is_empty());
    if url_missing {
        let servers = state.subsonic_discovery.scan().await;
        if servers.len() == 1 {
            let server = &servers[0];
            let mut section = JsonObject::new();
            section.insert("Url".to_string(), Node::String(server.url.clone()));
            let mut patch = JsonObject::new();
            patch.insert("Subsonic".to_string(), Node::Object(section));
            match state.settings_writer.merge(&patch, &[]) {
                Ok(_) => {
                    // The URL is a restart-required setting (services bind it at startup), so
                    // restart cleanly to apply it. A supervised deploy (compose restart policy /
                    // systemd) brings Octo straight back, now with the URL loaded; on next boot
                    // the URL is set so this is skipped.
                    info!(
                        target: "Program",
                        "First-run: auto-configured Navidrome URL -> {} ({} {}). Restarting to apply.",
                        server.url,
                        server.kind.as_deref().unwrap_or(""),
                        server.server_version.as_deref().unwrap_or("")
                    );
                    state.stop_application();
                    return;
                }
                Err(e) => warn!(target: "Program", "First-run server auto-detect failed: {e}"),
            }
        } else if servers.len() > 1 {
            info!(target: "Program", "First-run: {} servers found; pick one in the dashboard.", servers.len());
        } else {
            info!(target: "Program", "First-run: no Navidrome auto-detected; set the URL in the dashboard.");
        }
    }

    // Detect the music folder from whatever URL we now have (configured or adopted).
    state.navidrome_identity.detect_music_folder(true).await;
    // The own library reads its root from the folder found here (D18).
    state.own_library.music_folder_known();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspnetcore_urls_pick_the_first_http_entry() {
        let cases: [(Option<&str>, &str); 10] = [
            (None, "0.0.0.0:8080"),
            (Some("http://+:8080"), "0.0.0.0:8080"),
            (Some("http://*:5000"), "0.0.0.0:5000"),
            (Some("http://127.0.0.1:18181"), "127.0.0.1:18181"),
            (Some("https://+:443;http://localhost:9000"), "127.0.0.1:9000"),
            (Some("HTTP://[::1]:7000/"), "[::1]:7000"),
            (Some("http://+"), "0.0.0.0:80"),
            (Some("http://0.0.0.0:1234/base"), "0.0.0.0:1234"),
            (Some("https://+:443"), "0.0.0.0:8080"),
            (Some("http://example.com:81"), "0.0.0.0:81"),
        ];
        for (urls, expected) in cases {
            assert_eq!(bind_address(urls).to_string(), expected, "{urls:?}");
        }
    }

    #[test]
    fn with_root_certificates_https_is_available() {
        assert_eq!(https_unavailable(), None);
    }

    /// T-R6e. Fails without the change because the line is a warning.
    #[tokio::test]
    async fn the_recovery_code_line_at_startup_is_information() {
        use crate::app::TestServices;
        use crate::services::test_support::LogCapture;
        use tracing::Level;

        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            octo_core::settings::AppSettings::default(),
            TestServices {
                sign_in: Some("required".to_string()),
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        let code = state.admin_recovery_code.current().expect("a recovery code");
        let (logs, _guard) = LogCapture::start();
        announce_sign_in(&state, 0);
        let info = logs.at(Level::INFO);
        assert!(info.iter().any(|line| line.contains(&code)), "{info:?}");
        let warnings = logs.at(Level::WARN);
        assert!(!warnings.iter().any(|line| line.contains(&code)), "{warnings:?}");
    }

    #[test]
    fn the_no_certificates_line_names_the_cause_and_the_package() {
        let line = no_https_line("unexpected error: No CA certificates were loaded from the system");
        assert!(line.starts_with("Octo can't start: this system has no root certificates"));
        assert!(line.contains("(unexpected error: No CA certificates were loaded from the system)"));
        assert!(line.contains("apt install ca-certificates"));
        assert!(!line.contains('\n'));
    }

    #[tokio::test]
    async fn shutdown_action_runtime_stops_drivers_then_supervisors_then_journal() {
        let mut settings = octo_core::settings::AppSettings::default();
        settings.library_actions.enabled = true;
        settings.library_actions.allowed_users = vec!["alice".to_string()];
        let state = AppState::for_tests(settings);
        let mut steps: Vec<&'static str> = Vec::new();
        shutdown_action_runtime_with_hook(&state, |step| steps.push(step)).await;
        assert_eq!(steps, vec!["drivers", "supervisors", "journal"]);
        assert!(
            state.library_action_executor.joiners().is_empty(),
            "all joiner seats must be cleared after supervisor drain"
        );
    }
}
