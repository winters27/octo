use std::time::Duration;

use super::*;

#[test]
fn defaults_are_the_documented_ones() {
    let settings = OwnLibrarySettings::default();
    assert!(!settings.enabled);
    assert_eq!(settings.effective_scan_threads(), 6);
    assert_eq!(
        settings.effective_quick_scan(),
        Some(Duration::from_secs(15 * 60))
    );
    assert!(settings.watch);
    assert_eq!(settings.effective_proof_retry(), Duration::from_secs(30));
    assert_eq!(settings.watcher_wait(), Duration::from_secs(5));
    assert_eq!(settings.watcher_cap(), Duration::from_secs(60));
    assert_eq!(settings.racy_window(), Duration::from_secs(2));
    assert_eq!(settings.watchdog(), Duration::from_secs(60));
    assert_eq!(settings.parse_deadline(), Duration::from_secs(10));
}

#[test]
fn values_bind_by_their_config_names_and_clamp_when_read() {
    let settings: OwnLibrarySettings = serde_json::from_str(
        r#"{"Enabled":true,"ScanThreads":9,"QuickScanMinutes":0,"ProofRetrySeconds":1,"WatchdogMs":250,"ParseDeadlineMs":0}"#,
    )
    .expect("binds");
    assert!(settings.enabled);
    assert_eq!(settings.effective_scan_threads(), 6);
    assert_eq!(settings.effective_quick_scan(), None);
    assert_eq!(settings.effective_proof_retry(), Duration::from_secs(5));
    assert_eq!(settings.watchdog(), Duration::from_millis(250));
    assert_eq!(settings.parse_deadline(), Duration::from_millis(1));
    assert!(settings.watch);
    let long: OwnLibrarySettings =
        serde_json::from_str(r#"{"QuickScanMinutes":5000,"ScanThreads":0}"#).expect("binds");
    assert_eq!(long.effective_quick_scan(), Some(Duration::from_secs(1_440 * 60)));
    assert_eq!(long.effective_scan_threads(), 1);
}
