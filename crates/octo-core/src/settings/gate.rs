//! The `Gate` section: config-only timings and bounds for the placement gate, probe backoff,
//! queue fairness, action patience, journal flushing and panic-note waits.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct GateSettings {
    /// How long a play check waits before returning a slow answer while the check runs on.
    pub placement_check_ms: i64,

    /// Initial backoff between probe checks of an unavailable root.
    pub gate_probe_start_ms: i64,

    /// Maximum backoff between probe checks of an unavailable root.
    pub gate_probe_cap_ms: i64,

    /// Maximum consecutive plays dispatched ahead of waiting star requests before one star goes.
    pub play_streak_max: i32,

    /// How long an HTTP library action waits before publishing `pending` and continuing in the
    /// background.
    pub action_patience_ms: i64,

    /// How long a driver waits for a promise save to land before deciding whether it was written.
    pub promise_save_ms: i64,

    /// Periodic save interval for the library action journal flusher thread.
    pub journal_tick_ms: i64,

    /// Filesystem watchdog bound for config-folder saves, journal acks and shutdown drains.
    pub config_watchdog_ms: i64,

    /// How long a runtime thread waits for the panic-note writer to acknowledge its note before
    /// returning from the panic hook.
    pub panic_note_wait_ms: i64,
}

impl Default for GateSettings {
    fn default() -> Self {
        Self {
            placement_check_ms: 2_000,
            gate_probe_start_ms: 1_000,
            gate_probe_cap_ms: 60_000,
            play_streak_max: 3,
            action_patience_ms: 20_000,
            promise_save_ms: 5_000,
            journal_tick_ms: 10_000,
            config_watchdog_ms: 60_000,
            panic_note_wait_ms: 2_000,
        }
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(1) as u64)
}

impl GateSettings {
    pub fn placement_check(&self) -> Duration {
        millis(self.placement_check_ms)
    }

    pub fn gate_probe_start(&self) -> Duration {
        millis(self.gate_probe_start_ms)
    }

    pub fn gate_probe_cap(&self) -> Duration {
        millis(self.gate_probe_cap_ms).max(self.gate_probe_start())
    }

    pub fn effective_play_streak_max(&self) -> usize {
        self.play_streak_max.max(1) as usize
    }

    pub fn action_patience(&self) -> Duration {
        millis(self.action_patience_ms)
    }

    pub fn promise_save(&self) -> Duration {
        millis(self.promise_save_ms)
    }

    pub fn journal_tick(&self) -> Duration {
        millis(self.journal_tick_ms)
    }

    pub fn config_watchdog(&self) -> Duration {
        millis(self.config_watchdog_ms)
    }

    pub fn panic_note_wait(&self) -> Duration {
        millis(self.panic_note_wait_ms)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::ConfigTree;
    use crate::settings::AppSettings;

    #[test]
    fn defaults_are_the_documented_ones() {
        let settings = GateSettings::default();
        assert_eq!(settings.placement_check_ms, 2_000);
        assert_eq!(settings.gate_probe_start_ms, 1_000);
        assert_eq!(settings.gate_probe_cap_ms, 60_000);
        assert_eq!(settings.play_streak_max, 3);
        assert_eq!(settings.action_patience_ms, 20_000);
        assert_eq!(settings.promise_save_ms, 5_000);
        assert_eq!(settings.journal_tick_ms, 10_000);
        assert_eq!(settings.config_watchdog_ms, 60_000);
        assert_eq!(settings.panic_note_wait_ms, 2_000);

        assert_eq!(settings.placement_check(), Duration::from_millis(2_000));
        assert_eq!(settings.gate_probe_start(), Duration::from_millis(1_000));
        assert_eq!(settings.gate_probe_cap(), Duration::from_millis(60_000));
        assert_eq!(settings.effective_play_streak_max(), 3);
        assert_eq!(settings.action_patience(), Duration::from_millis(20_000));
        assert_eq!(settings.promise_save(), Duration::from_millis(5_000));
        assert_eq!(settings.journal_tick(), Duration::from_millis(10_000));
        assert_eq!(settings.config_watchdog(), Duration::from_millis(60_000));
        assert_eq!(settings.panic_note_wait(), Duration::from_millis(2_000));
    }

    #[test]
    fn values_bind_by_their_config_names_and_clamp_when_read() {
        let settings: GateSettings = serde_json::from_str(
            r#"{"PlacementCheckMs":250,"GateProbeStartMs":500,"GateProbeCapMs":200,"PlayStreakMax":0,"ActionPatienceMs":-5,"PromiseSaveMs":0,"JournalTickMs":1500,"ConfigWatchdogMs":0,"PanicNoteWaitMs":-10}"#,
        )
        .expect("binds");
        assert_eq!(settings.placement_check(), Duration::from_millis(250));
        assert_eq!(settings.gate_probe_start(), Duration::from_millis(500));
        assert_eq!(settings.gate_probe_cap(), Duration::from_millis(500));
        assert_eq!(settings.effective_play_streak_max(), 1);
        assert_eq!(settings.action_patience(), Duration::from_millis(1));
        assert_eq!(settings.promise_save(), Duration::from_millis(1));
        assert_eq!(settings.journal_tick(), Duration::from_millis(1_500));
        assert_eq!(settings.config_watchdog(), Duration::from_millis(1));
        assert_eq!(settings.panic_note_wait(), Duration::from_millis(1));
    }

    #[test]
    fn gate_section_binds_through_app_settings_and_is_listed() {
        assert!(AppSettings::SECTIONS.contains(&"Gate"));
        let mut tree = ConfigTree::new();
        tree.set("Gate:PlacementCheckMs", Some("750".into()));
        tree.set("Gate:PlayStreakMax", Some("5".into()));
        tree.set("Gate:PanicNoteWaitMs", Some("900".into()));
        let (settings, warnings) = AppSettings::bind(&tree);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.gate.placement_check(), Duration::from_millis(750));
        assert_eq!(settings.gate.effective_play_streak_max(), 5);
        assert_eq!(settings.gate.panic_note_wait(), Duration::from_millis(900));
        assert_eq!(settings.gate.promise_save(), Duration::from_millis(5_000));
    }
}
