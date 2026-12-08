//! `Octo.Models.Settings.ServerSettings` (the `Server` section).

use serde::{Deserialize, Serialize};

/// Which backend mode Octo runs in: fronting an upstream Navidrome server (`Navidrome`, default)
/// or running with Octo's own independent accounts and library (`Octo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum ServerMode {
    #[default]
    #[serde(alias = "navidrome", alias = "NAVIDROME")]
    Navidrome,
    #[serde(alias = "octo", alias = "OCTO")]
    Octo,
}

impl ServerMode {
    /// Lowercase wire name for JSON status and session responses.
    pub fn as_str(self) -> &'static str {
        match self {
            ServerMode::Navidrome => "navidrome",
            ServerMode::Octo => "octo",
        }
    }

    /// PascalCase name matching `settings.json`.
    pub fn pascal_name(self) -> &'static str {
        match self {
            ServerMode::Navidrome => "Navidrome",
            ServerMode::Octo => "Octo",
        }
    }
}

/// The mode this process runs in, decided once at start. A mode saved later applies at the next
/// restart; every runtime decision reads this, never the saved setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartupMode {
    mode: ServerMode,
}

impl StartupMode {
    pub fn new(mode: ServerMode) -> StartupMode {
        StartupMode { mode }
    }

    pub fn mode(self) -> ServerMode {
        self.mode
    }

    pub fn is_octo(self) -> bool {
        self.mode == ServerMode::Octo
    }
}

/// Settings about Octo's own address and operating mode, as opposed to the upstream servers it
/// talks to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ServerSettings {
    /// The address Octo is reachable at from outside the local network, for people who
    /// put a reverse proxy or tunnel in front of it (default: empty).
    /// Environment variable: SERVER__PUBLICURL
    ///
    /// Octo cannot work this out on its own. It sees the public hostname on relayed
    /// Subsonic calls, but the admin dashboard is the one place that would display it
    /// and that is exactly the path a sane proxy setup keeps off the public internet,
    /// so the value never arrives where it is needed. It is also not worth detecting:
    /// whoever configured the proxy chose this hostname and already typed it into a
    /// client to test it. This field exists so they only have to remember it once.
    ///
    /// Purely informational. Nothing routes or validates against it; it is displayed
    /// on the dashboard as a second copyable address next to the local one.
    pub public_url: String,

    /// Operating mode (`Navidrome` or `Octo`, default `Navidrome`). Restart required.
    /// Environment variable: SERVER__MODE
    pub mode: ServerMode,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigTree;
    use crate::settings::AppSettings;

    #[test]
    fn server_mode_defaults_to_navidrome_and_binds_case_insensitively() {
        assert_eq!(ServerSettings::default().mode, ServerMode::Navidrome);

        for (raw, expected) in [
            ("Navidrome", ServerMode::Navidrome),
            ("navidrome", ServerMode::Navidrome),
            ("Octo", ServerMode::Octo),
            ("octo", ServerMode::Octo),
            ("OCTO", ServerMode::Octo),
        ] {
            let mut tree = ConfigTree::new();
            tree.set("Server:Mode", Some(raw.to_string()));
            let (settings, warnings) = AppSettings::bind(&tree);
            assert!(warnings.is_empty(), "{raw}: {warnings:?}");
            assert_eq!(settings.server.mode, expected, "{raw}");
        }

        let from_json: ServerSettings = serde_json::from_str(r#"{"Mode":"octo"}"#).expect("deserializes");
        assert_eq!(from_json.mode, ServerMode::Octo);
    }
}
