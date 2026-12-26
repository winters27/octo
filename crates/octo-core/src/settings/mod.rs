//! The settings classes, the live store that binds them from the layered configuration, and
//! the admin helpers that edit `settings.json` (`SettingsFileWriter`, `RestartTracker`).
//!
//! Each struct derives `Deserialize` with `#[serde(default)]` and carries its defaults in its
//! `Default`; [`crate::config::bind`] fills it from a configuration section. `effective_*`
//! methods clamp at read time.

pub mod admin;
pub mod artist_info;
pub mod backup;
pub mod family;
pub mod gate;
pub mod generated_playlist;
pub mod genre;
pub mod import;
pub mod last_fm;
pub mod library_action;
pub mod lidarr;
pub mod listen_brainz;
pub mod listening;
pub mod metadata;
pub mod mornye_place;
pub mod notification;
pub mod oidc;
pub mod own_library;
pub mod prefetch;
pub mod radio_source;
pub mod restart_tracker;
pub mod server;
pub mod soulseek;
pub mod spotiflac;
pub mod store;
pub mod subsonic;
mod text;
pub mod update;
pub mod writer;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::{BindWarning, ConfigTree, bind};

pub use admin::AdminSettings;
pub use artist_info::ArtistInfoSettings;
pub use backup::BackupSettings;
pub use family::FamilySettings;
pub use gate::GateSettings;
pub use generated_playlist::GeneratedPlaylistSettings;
pub use genre::{
    GenreEmptyBehavior, GenreFallbackSource, GenreMappingSettings, GenreMatchMode, GenreSettings,
};
pub use import::ImportSettings;
pub use last_fm::{DiscoveryStationSettings, LastFmSettings, LastFmUserSession};
pub use library_action::{
    LibraryAction, LibraryActionDefinition, LibraryActionSettings, LibraryActionTrigger, LibraryRatingScope,
    NoticeKind, UpgradeSourceChoice,
};
pub use lidarr::{LidarrCompletionMode, LidarrSettings};
pub use listen_brainz::{ListenBrainzSettings, ListenDestination, is_listen_brainz_itself};
pub use listening::ListeningSettings;
pub use metadata::{AnimatedArtMode, LyricsSaveTo, MetadataSettings};
pub use mornye_place::{MornyePlace, MornyeWrite, finish_mornye_write, prepare_mornye_write};
pub use notification::NotificationSettings;
pub use oidc::OidcSettings;
pub use own_library::OwnLibrarySettings;
pub use prefetch::{PrefetchScope, PrefetchSettings};
pub use radio_source::RadioSourceSettings;
pub use restart_tracker::RestartTracker;
pub use server::{ServerMode, ServerSettings, StartupMode};
pub use soulseek::SoulseekSettings;
pub use spotiflac::{SpotiflacHeartStep, SpotiflacPlacement, SpotiflacSettings};
pub use store::{RawConfig, SettingsStore};
pub use subsonic::{
    DownloadMode, DownloadSource, ExplicitFilter, FolderStructure, HeartDownloadSource, HeartDownloadStep,
    OutsideMusic, StorageMode, SubsonicSettings, YouTubeDownloadFormat,
};
pub use text::IgnoreCaseSet;
pub use update::UpdateSettings;
pub use writer::{JsonObject, SettingsFileCorruptError, SettingsFileWriter, SettingsWriteError};

/// Every bound settings section, as one snapshot. Each class is bound from the configuration
/// section of its name; the section names are the field names in PascalCase.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct AppSettings {
    pub subsonic: SubsonicSettings,
    pub soulseek: SoulseekSettings,
    pub lidarr: LidarrSettings,
    pub last_fm: LastFmSettings,
    pub radio_sources: RadioSourceSettings,
    pub genre: GenreSettings,
    pub library_actions: LibraryActionSettings,
    pub generated_playlists: GeneratedPlaylistSettings,
    pub notifications: NotificationSettings,
    pub metadata: MetadataSettings,
    pub server: ServerSettings,
    pub listen_brainz: ListenBrainzSettings,
    pub updates: UpdateSettings,
    pub admin: AdminSettings,
    pub imports: ImportSettings,
    pub family: FamilySettings,
    pub spotiflac: SpotiflacSettings,
    pub prefetch: PrefetchSettings,
    pub listening: ListeningSettings,
    pub own_library: OwnLibrarySettings,
    pub gate: GateSettings,
    pub backup: BackupSettings,
    pub artist_info: ArtistInfoSettings,
    pub oidc: OidcSettings,
}

impl AppSettings {
    /// The configuration section names, in registration order.
    pub const SECTIONS: [&'static str; 24] = [
        "Genre",
        "LibraryActions",
        "GeneratedPlaylists",
        "Subsonic",
        "Soulseek",
        "Lidarr",
        "LastFm",
        "RadioSources",
        "Notifications",
        "Metadata",
        "Server",
        "ListenBrainz",
        "Updates",
        "Admin",
        "Imports",
        "Family",
        "Spotiflac",
        "Prefetch",
        "Listening",
        "OwnLibrary",
        "Gate",
        "Backup",
        "ArtistInfo",
        "Oidc",
    ];

    /// Binds every section from the merged configuration. A value that does not convert
    /// keeps its default (or a lower layer's value) and comes back as a warning whose path
    /// starts with the section name.
    pub fn bind(tree: &ConfigTree) -> (AppSettings, Vec<BindWarning>) {
        let mut warnings = Vec::new();
        let mut settings = AppSettings {
            genre: bind_section(tree, "Genre", &mut warnings),
            library_actions: bind_section(tree, "LibraryActions", &mut warnings),
            generated_playlists: bind_section(tree, "GeneratedPlaylists", &mut warnings),
            subsonic: bind_section(tree, "Subsonic", &mut warnings),
            soulseek: bind_section(tree, "Soulseek", &mut warnings),
            lidarr: bind_section(tree, "Lidarr", &mut warnings),
            last_fm: bind_section(tree, "LastFm", &mut warnings),
            radio_sources: bind_section(tree, "RadioSources", &mut warnings),
            notifications: bind_section(tree, "Notifications", &mut warnings),
            metadata: bind_section(tree, "Metadata", &mut warnings),
            server: bind_section(tree, "Server", &mut warnings),
            listen_brainz: bind_section(tree, "ListenBrainz", &mut warnings),
            updates: bind_section(tree, "Updates", &mut warnings),
            admin: bind_section(tree, "Admin", &mut warnings),
            imports: bind_section(tree, "Imports", &mut warnings),
            family: bind_section(tree, "Family", &mut warnings),
            spotiflac: bind_section(tree, "Spotiflac", &mut warnings),
            prefetch: bind_section(tree, "Prefetch", &mut warnings),
            listening: bind_section(tree, "Listening", &mut warnings),
            own_library: bind_section(tree, "OwnLibrary", &mut warnings),
            gate: bind_section(tree, "Gate", &mut warnings),
            backup: bind_section(tree, "Backup", &mut warnings),
            artist_info: bind_section(tree, "ArtistInfo", &mut warnings),
            oidc: bind_section(tree, "Oidc", &mut warnings),
        };
        // Navidrome's address is read without the spaces and trailing slashes it may have been
        // typed with, so every upstream URL Octo builds from it has one slash (a trailing slash
        // would make the stream relay ask for `//rest/stream`).
        if let Some(url) = settings.subsonic.url.as_mut() {
            *url = normalize_server_url(url);
        }
        // The same for slskd's web address: read without the spaces it may have been typed with.
        settings.soulseek.web_url = settings.soulseek.web_url.trim().to_string();
        settings.oidc.issuer_url = normalize_server_url(&settings.oidc.issuer_url);
        (settings, warnings)
    }
}

/// A server address as Octo keeps it: trimmed, with no trailing slash (`http://nd:4533/ ` is
/// `http://nd:4533`).
pub fn normalize_server_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// The config section `name` bound into `T`, collecting conversion warnings under the
/// section's path. The dashboard reads `Updates` this way on every request.
pub fn bind_section<T: DeserializeOwned + Default>(
    tree: &ConfigTree,
    name: &str,
    warnings: &mut Vec<BindWarning>,
) -> T {
    let (value, w) = bind::<T>(&tree.section(name));
    warnings.extend(w.into_iter().map(|w| BindWarning {
        path: if w.path.is_empty() {
            name.to_string()
        } else {
            format!("{name}:{}", w.path)
        },
        message: w.message,
    }));
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navidromes_address_is_read_without_trailing_slashes_or_spaces() {
        let mut tree = ConfigTree::new();
        tree.set("Subsonic:Url", Some(" http://navidrome:4533// ".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty());
        assert_eq!(settings.subsonic.url.as_deref(), Some("http://navidrome:4533"));
        assert_eq!(
            normalize_server_url("http://nd:4533/base/"),
            "http://nd:4533/base"
        );
        assert_eq!(normalize_server_url(""), "");
    }

    /// slskd's web address is read without the spaces it was typed with.
    #[test]
    fn slskds_web_address_is_read_without_spaces() {
        let mut tree = ConfigTree::new();
        tree.set("Soulseek:WebUrl", Some(" http://slskd.lan:5030/ ".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty());
        assert_eq!(settings.soulseek.web_url, "http://slskd.lan:5030/");
    }
}
