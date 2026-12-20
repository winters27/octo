//! Sendspin: Octo plays into Music Assistant (or any Sendspin server) as an audio input. Octo
//! connects to the server as a Sendspin client with the `source@v1` role; the server lists it
//! among its inputs and plays it on whichever speakers its operator chooses. In Octo, the input
//! is an Octo Connect device each person can move playback to and control, and the songs are
//! decoded here, so playback goes on with every phone and browser closed.
//!
//! Turned on by `OCTO_SENDSPIN_SERVER` (the server's address). Octo mode only: the player signs
//! in to Octo's own `stream` as the person who plays.

pub mod clock;
pub mod device;
pub mod fetch;
pub mod identity;
pub mod link;
pub mod noise;
pub mod player;
pub mod wire;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::app::AppState;
use crate::services::connect::ConnectSession;

/// The port Sendspin servers listen on for clients that connect to them.
pub const DEFAULT_PORT: u16 = 8927;
const USERS_EVERY: Duration = Duration::from_secs(5);

/// How the Sendspin input is set up, from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendspinConfig {
    pub url: String,
    pub name: String,
    pub unpaired_access: bool,
    /// Only these people see the input; everyone when empty.
    pub users: Vec<String>,
}

impl SendspinConfig {
    /// The setup `lookup` (the process environment) gives, or `None` when Sendspin is off.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let server = lookup("OCTO_SENDSPIN_SERVER")
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty())?;
        let Some(url) = server_url(&server) else {
            warn!(
                "OCTO_SENDSPIN_SERVER ({server}) is not a host, host:port or ws:// address; Sendspin stays off"
            );
            return None;
        };
        let name = lookup("OCTO_SENDSPIN_NAME")
            .map(|raw| wire::cut_to(raw.trim(), 64))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Octo".to_string());
        let unpaired_access = lookup("OCTO_SENDSPIN_UNPAIRED_ACCESS")
            .map(|raw| {
                !matches!(
                    raw.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
            })
            .unwrap_or(true);
        let users = lookup("OCTO_SENDSPIN_USERS")
            .map(|raw| {
                raw.split(',')
                    .map(|user| user.trim().to_ascii_lowercase())
                    .filter(|user| !user.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Some(SendspinConfig {
            url,
            name,
            unpaired_access,
            users,
        })
    }
}

/// The server's WebSocket address from a host, a `host:port` or a whole `ws://` address.
pub fn server_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.starts_with("ws://") || raw.starts_with("wss://") {
        let parsed = url::Url::parse(raw).ok()?;
        parsed.host_str()?;
        let mut url = parsed.to_string();
        if parsed.path() == "/" {
            url = format!("{}sendspin", url);
        }
        return Some(url);
    }
    if raw.contains("://") || raw.contains('/') || raw.chars().any(char::is_whitespace) {
        return None;
    }
    let with_port = if raw
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
        && !raw.ends_with(']')
    {
        raw.to_string()
    } else {
        format!("{raw}:{DEFAULT_PORT}")
    };
    let url = format!("ws://{with_port}/sendspin");
    url::Url::parse(&url).ok()?.host_str()?;
    Some(url)
}

/// Starts the Sendspin input when `OCTO_SENDSPIN_SERVER` is set. Call once, after the
/// listener's port is known.
pub fn start(state: &AppState) {
    let Some(config) = SendspinConfig::from_lookup(|name| std::env::var(name).ok()) else {
        return;
    };
    if !state.settings.startup_mode().is_octo() {
        warn!("Sendspin needs Octo's own music server; it stays off while Octo runs in front of Navidrome");
        return;
    }
    let Some(port) = state.deploy.get().map(|deploy| deploy.listener_port) else {
        warn!("Sendspin: Octo's port is not known yet; Sendspin stays off");
        return;
    };
    let settings_path = state
        .settings
        .settings_path()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(octo_core::settings::SettingsStore::default_settings_path);
    let folder = crate::services::config_folder::ConfigFolder::new(
        settings_path.parent().unwrap_or(std::path::Path::new(".")),
    );
    let identity = match identity::Identity::load_or_create(&folder.join("sendspin.json")) {
        Ok(identity) => Arc::new(identity),
        Err(error) => {
            warn!("Sendspin: could not read or make its identity: {error}; Sendspin stays off");
            return;
        }
    };
    let source: Arc<dyn fetch::AudioSource> = match fetch::Loopback::new(port, state.accounts.clone()) {
        Ok(source) => Arc::new(source),
        Err(error) => {
            warn!("Sendspin: {error}; Sendspin stays off");
            return;
        }
    };
    info!(
        "Sendspin: Octo's input \"{}\" connects to {} as client {}{}",
        config.name,
        config.url,
        identity.client_id(),
        if config.unpaired_access {
            " (approve it in the server, or pair it with the pairing token in sendspin.json)"
        } else {
            " (pair it with the pairing token in sendspin.json)"
        }
    );
    let link = link::LinkHandle::new();
    let software_version = env!("CARGO_PKG_VERSION").to_string();
    tokio::spawn(link::run(
        link::LinkConfig {
            url: config.url.clone(),
            name: config.name.clone(),
            unpaired_access: config.unpaired_access,
            software_version: software_version.clone(),
        },
        Arc::clone(&identity),
        link.clone(),
    ));
    let player = player::Player::new(link.clone(), Arc::clone(&source), "ffmpeg".to_string());
    player.start();
    tokio::spawn(list_devices(
        state.clone(),
        config,
        identity.client_id(),
        player,
        source,
        software_version,
    ));
}

/// Lists the input in each person's Octo Connect while the server takes it.
async fn list_devices(
    state: AppState,
    config: SendspinConfig,
    client_id: String,
    player: Arc<player::Player>,
    source: Arc<dyn fetch::AudioSource>,
    app_version: String,
) {
    let device_id = device::device_id(&client_id);
    let mut running: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    loop {
        running.retain(|_, task| !task.is_finished());
        let ready = player.link().status().source_ready;
        if ready {
            let users: Vec<String> = match state.accounts.list_users().await {
                Ok(users) => users
                    .into_iter()
                    .filter(|user| !user.disabled)
                    // Octo Connect keys people by their lowercased name.
                    .map(|user| user.username.trim().to_ascii_lowercase())
                    .filter(|name| config.users.is_empty() || config.users.contains(name))
                    .collect(),
                Err(_) => Vec::new(),
            };
            for username in users {
                if running.contains_key(&username) {
                    continue;
                }
                let device = Arc::new(device::Device {
                    hub: state.connect.clone(),
                    player: Arc::clone(&player),
                    source: Arc::clone(&source),
                    session: ConnectSession {
                        username: username.clone(),
                        device_id: device_id.clone(),
                        base_device_id: device_id.clone(),
                        api_key_id: None,
                    },
                    name: config.name.clone(),
                    app_version: app_version.clone(),
                });
                let link = player.link().clone();
                running.insert(
                    username,
                    tokio::spawn(device.run(move || link.status().source_ready)),
                );
            }
        }
        tokio::time::sleep(USERS_EVERY).await;
    }
}
