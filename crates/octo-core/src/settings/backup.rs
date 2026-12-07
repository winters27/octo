//! The `Backup` section: automatic on-box database snapshots and retention.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct BackupSettings {
    /// Whether Octo takes automatic on-box SQLite snapshots.
    pub snapshot_enabled: bool,

    /// Hours between scheduled on-box SQLite snapshots (1 to 168).
    pub snapshot_interval_hours: i32,

    /// Number of completed on-box snapshots to keep (1 to 90).
    pub keep_snapshots: i32,
}

impl Default for BackupSettings {
    fn default() -> Self {
        Self {
            snapshot_enabled: true,
            snapshot_interval_hours: 24,
            keep_snapshots: 7,
        }
    }
}

impl BackupSettings {
    pub const MIN_INTERVAL_HOURS: i32 = 1;
    pub const MAX_INTERVAL_HOURS: i32 = 168;
    pub const MIN_KEEP_SNAPSHOTS: i32 = 1;
    pub const MAX_KEEP_SNAPSHOTS: i32 = 90;

    pub fn effective_snapshot_interval_hours(&self) -> u64 {
        self.snapshot_interval_hours
            .clamp(Self::MIN_INTERVAL_HOURS, Self::MAX_INTERVAL_HOURS) as u64
    }

    pub fn effective_snapshot_interval(&self) -> Duration {
        Duration::from_secs(self.effective_snapshot_interval_hours() * 3600)
    }

    pub fn effective_keep_snapshots(&self) -> usize {
        self.keep_snapshots
            .clamp(Self::MIN_KEEP_SNAPSHOTS, Self::MAX_KEEP_SNAPSHOTS) as usize
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::ConfigTree;
    use crate::settings::AppSettings;

    #[test]
    fn defaults_match_documented_values() {
        let settings = BackupSettings::default();
        assert!(settings.snapshot_enabled);
        assert_eq!(settings.snapshot_interval_hours, 24);
        assert_eq!(settings.keep_snapshots, 7);
        assert_eq!(settings.effective_snapshot_interval_hours(), 24);
        assert_eq!(
            settings.effective_snapshot_interval(),
            Duration::from_secs(24 * 3600)
        );
        assert_eq!(settings.effective_keep_snapshots(), 7);
    }

    #[test]
    fn effective_helpers_clamp_out_of_range_values() {
        let low: BackupSettings =
            serde_json::from_str(r#"{"SnapshotEnabled":false,"SnapshotIntervalHours":0,"KeepSnapshots":-2}"#)
                .expect("binds");
        assert!(!low.snapshot_enabled);
        assert_eq!(low.effective_snapshot_interval_hours(), 1);
        assert_eq!(low.effective_keep_snapshots(), 1);

        let high: BackupSettings =
            serde_json::from_str(r#"{"SnapshotIntervalHours":500,"KeepSnapshots":999}"#).expect("binds");
        assert!(high.snapshot_enabled);
        assert_eq!(high.effective_snapshot_interval_hours(), 168);
        assert_eq!(high.effective_keep_snapshots(), 90);
    }

    #[test]
    fn backup_section_binds_through_app_settings_and_is_listed() {
        assert!(AppSettings::SECTIONS.contains(&"Backup"));
        let mut tree = ConfigTree::new();
        tree.set("Backup:SnapshotEnabled", Some("false".into()));
        tree.set("Backup:SnapshotIntervalHours", Some("12".into()));
        tree.set("Backup:KeepSnapshots", Some("14".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!settings.backup.snapshot_enabled);
        assert_eq!(settings.backup.snapshot_interval_hours, 12);
        assert_eq!(settings.backup.keep_snapshots, 14);
    }
}
