//! The `ArtistInfo` section: how much room the artist pictures Octo fetches for library artists
//! may take in its config folder. Read at each picture Octo keeps.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct ArtistInfoSettings {
    /// Config only, like the `Gate` timings: listed in the settings documents once changed or
    /// saved, not shown as a dashboard field. How much disk fetched artist pictures may use (MB,
    /// 1 to 100,000, default 500). The ones shown longest ago are removed first. Pictures you
    /// uploaded and `artist.*` files beside the music never count and are never removed.
    /// Navidrome's `ImageCacheSize`. ARTISTINFO__PICTUREBUDGETMB.
    #[serde(rename = "PictureBudgetMB")]
    pub picture_budget_mb: i64,
}

impl Default for ArtistInfoSettings {
    fn default() -> Self {
        Self {
            picture_budget_mb: 500,
        }
    }
}

impl ArtistInfoSettings {
    pub const MIN_PICTURE_BUDGET_MB: i64 = 1;
    pub const MAX_PICTURE_BUDGET_MB: i64 = 100_000;

    /// The picture budget in bytes, `PictureBudgetMB` clamped to its range.
    pub fn effective_picture_budget_bytes(&self) -> u64 {
        let megabytes = self
            .picture_budget_mb
            .clamp(Self::MIN_PICTURE_BUDGET_MB, Self::MAX_PICTURE_BUDGET_MB);
        u64::try_from(megabytes).unwrap_or(1) * 1_000_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigTree;
    use crate::settings::AppSettings;

    #[test]
    fn the_budget_defaults_to_500_mb_and_stays_in_range() {
        assert_eq!(
            ArtistInfoSettings::default().effective_picture_budget_bytes(),
            500_000_000
        );
        let low = ArtistInfoSettings {
            picture_budget_mb: -4,
        };
        assert_eq!(low.effective_picture_budget_bytes(), 1_000_000);
        let high = ArtistInfoSettings {
            picture_budget_mb: i64::MAX,
        };
        assert_eq!(high.effective_picture_budget_bytes(), 100_000_000_000);
    }

    #[test]
    fn the_section_binds_through_app_settings_and_is_listed() {
        assert!(AppSettings::SECTIONS.contains(&"ArtistInfo"));
        let mut tree = ConfigTree::new();
        tree.set("ArtistInfo:PictureBudgetMB", Some("40".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.artist_info.picture_budget_mb, 40);
        assert_eq!(settings.artist_info.effective_picture_budget_bytes(), 40_000_000);
    }
}
