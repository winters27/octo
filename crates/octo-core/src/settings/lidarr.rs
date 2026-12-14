//! `Octo.Models.Settings.LidarrSettings` (the `Lidarr` section).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
pub enum LidarrCompletionMode {
    /// The heart is considered handed off once Lidarr accepts AlbumSearch.
    #[default]
    Accepted,

    /// Completion/failure notifications follow the actual import or timeout.
    Imported,
}

/// Connection and add-album defaults for an existing Lidarr server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct LidarrSettings {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub root_folder_path: Option<String>,
    pub quality_profile_id: i32,
    pub metadata_profile_id: i32,
    pub completion_mode: LidarrCompletionMode,
    pub import_timeout_seconds: i32,
    /// Hearted albums are handed to Lidarr, which keeps them (default: false). Environment
    /// variable: LIDARR_KEEPS_ALBUMS. An album heart adds what Lidarr lacks, monitors the album
    /// and searches for it, whether or not its artist already has music in Lidarr; the files stay
    /// where Lidarr imports them, named, judged and tracked by Lidarr, and Octo changes no file in
    /// an artist folder of Lidarr's that Octo did not put there.
    pub keeps_albums: bool,
    /// The password Lidarr's Webhook connection sends; the webhook is off while it is blank.
    pub webhook_secret: Option<String>,
}

impl Default for LidarrSettings {
    fn default() -> Self {
        Self {
            base_url: None,
            api_key: None,
            root_folder_path: None,
            quality_profile_id: 0,
            metadata_profile_id: 0,
            completion_mode: LidarrCompletionMode::Accepted,
            import_timeout_seconds: 1800,
            keeps_albums: false,
            webhook_secret: None,
        }
    }
}

impl LidarrSettings {
    /// Whether hearted albums are handed to Lidarr, which keeps them: asked for, and Lidarr is
    /// connected.
    pub fn keeps_hearted_albums(&self) -> bool {
        let set = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
        self.keeps_albums && set(&self.base_url) && set(&self.api_key)
    }
}
