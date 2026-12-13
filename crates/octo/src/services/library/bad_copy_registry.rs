use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use octo_core::fingerprint::compressed_print;
use octo_core::json::datetime;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::services::family::store_file;
use crate::services::gate::{UNROOTED, UnrootedGuard, gated_fs};
use crate::services::state_file;

pub const BAD_COPIES_FILENAME: &str = "bad-copies.json";
pub const MAX_BAD_COPY_ENTRIES: usize = 5_000;
pub const MAX_BAD_COPY_PRINTS: usize = 500;
pub const BAD_COPY_TTL_DAYS: i64 = 180;
pub const EXACT_MASTER_MAX_DISTANCE: f64 = 0.08;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "user", rename_all = "camelCase")]
pub enum BadCopyScope {
    Shared,
    Personal(String),
}

impl BadCopyScope {
    pub fn personal(username: &str) -> Self {
        Self::Personal(username.trim().to_ascii_lowercase())
    }

    pub fn normalized(&self) -> Self {
        match self {
            Self::Shared => Self::Shared,
            Self::Personal(user) => Self::Personal(user.trim().to_ascii_lowercase()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BadCopyRole {
    FlaggedOriginal,
    RejectedCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "compressedPrint", rename_all = "camelCase")]
pub enum FingerprintRule {
    HashOnly,
    ExactMasterOnly(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BadCopyEntry {
    pub sha256: String,
    pub song_id: String,
    pub scope: BadCopyScope,
    pub role: BadCopyRole,
    pub fix_id: String,
    pub issue: String,
    pub fingerprint_rule: FingerprintRule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(with = "datetime::utc")]
    pub recorded_utc: DateTime<Utc>,
}

pub fn truncate_to_100ns(dt: DateTime<Utc>) -> DateTime<Utc> {
    let rem = i64::from(dt.timestamp_subsec_nanos() % 100);
    dt - TimeDelta::nanoseconds(rem)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct BadCopyFile {
    entries: Vec<BadCopyEntry>,
}

struct RegistryLimits {
    max_entries: usize,
    max_prints: usize,
    ttl_days: i64,
}

impl Default for RegistryLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_BAD_COPY_ENTRIES,
            max_prints: MAX_BAD_COPY_PRINTS,
            ttl_days: BAD_COPY_TTL_DAYS,
        }
    }
}

pub struct BadCopyRegistry {
    path: Option<PathBuf>,
    _unrooted: Option<UnrootedGuard<'static>>,
    limits: RegistryLimits,
    save_lock: Mutex<()>,
    entries: Mutex<Vec<BadCopyEntry>>,
}

impl BadCopyRegistry {
    pub fn in_memory() -> Self {
        Self::new(None)
    }

    pub fn new(path: Option<PathBuf>) -> Self {
        Self::with_limits(path, RegistryLimits::default(), Utc::now())
    }

    fn with_limits(path: Option<PathBuf>, limits: RegistryLimits, now: DateTime<Utc>) -> Self {
        let path = path.filter(|p| !p.to_string_lossy().trim().is_empty());
        let unrooted = path.as_deref().map(allow_parent_dir);
        let mut loaded = path.as_deref().map(load).unwrap_or_default();
        normalize_and_enforce(&mut loaded, &limits, now);
        Self {
            path,
            _unrooted: unrooted,
            limits,
            save_lock: Mutex::new(()),
            entries: Mutex::new(loaded),
        }
    }

    pub fn record(&self, entry: BadCopyEntry) -> bool {
        self.record_at(entry, Utc::now())
    }

    pub fn record_at(&self, mut entry: BadCopyEntry, now: DateTime<Utc>) -> bool {
        entry.sha256 = entry.sha256.trim().to_ascii_lowercase();
        entry.scope = entry.scope.normalized();
        entry.recorded_utc = truncate_to_100ns(entry.recorded_utc);
        if entry.sha256.is_empty() {
            return false;
        }
        store_file::blocking(|| {
            let _saving = self.save_lock.lock();
            let (before, snapshot) = {
                let mut entries = self.entries.lock();
                let before = entries.clone();
                entries
                    .retain(|existing| !(existing.scope == entry.scope && existing.sha256 == entry.sha256));
                entries.push(entry);
                normalize_and_enforce(&mut entries, &self.limits, now);
                (
                    before,
                    BadCopyFile {
                        entries: entries.clone(),
                    },
                )
            };
            if self.persist_locked(&snapshot) {
                true
            } else {
                *self.entries.lock() = before;
                false
            }
        })
    }

    pub fn is_rejected(
        &self,
        scope: &BadCopyScope,
        sha256: &str,
        raw_print: Option<&[u32]>,
    ) -> Option<BadCopyEntry> {
        self.is_rejected_at(scope, sha256, raw_print, Utc::now())
    }

    pub fn is_rejected_at(
        &self,
        scope: &BadCopyScope,
        sha256: &str,
        raw_print: Option<&[u32]>,
        now: DateTime<Utc>,
    ) -> Option<BadCopyEntry> {
        let target_scope = scope.normalized();
        let target_sha = sha256.trim().to_ascii_lowercase();
        let cutoff = now - TimeDelta::days(self.limits.ttl_days);
        let print_candidates: Vec<(BadCopyEntry, String)> = {
            let entries = self.entries.lock();
            for entry in entries.iter().rev() {
                if entry.scope != target_scope || entry.recorded_utc < cutoff {
                    continue;
                }
                if !target_sha.is_empty() && entry.sha256 == target_sha {
                    return Some(entry.clone());
                }
            }
            raw_print?;
            entries
                .iter()
                .rev()
                .filter(|entry| entry.scope == target_scope && entry.recorded_utc >= cutoff)
                .filter_map(|entry| match &entry.fingerprint_rule {
                    FingerprintRule::ExactMasterOnly(compressed) if !compressed.trim().is_empty() => {
                        Some((entry.clone(), compressed.clone()))
                    }
                    _ => None,
                })
                .collect()
        };

        let raw = raw_print?;
        for (entry, compressed) in print_candidates {
            let Some(stored) = compressed_print::decompress(&compressed) else {
                continue;
            };
            if compressed_print::bit_distance(&stored, raw)
                .is_some_and(|distance| distance <= EXACT_MASTER_MAX_DISTANCE)
            {
                return Some(entry);
            }
        }
        None
    }

    pub fn remove_original_by_fix_id(&self, fix_id: &str) -> usize {
        self.remove_original_by_fix_id_at(fix_id, Utc::now())
    }

    pub fn remove_original_by_fix_id_at(&self, fix_id: &str, now: DateTime<Utc>) -> usize {
        let fix_id = fix_id.trim();
        if fix_id.is_empty() {
            return 0;
        }
        store_file::blocking(|| {
            let _saving = self.save_lock.lock();
            let (before, removed, snapshot) = {
                let mut entries = self.entries.lock();
                let before = entries.clone();
                let start_len = entries.len();
                entries
                    .retain(|entry| !(entry.fix_id == fix_id && entry.role == BadCopyRole::FlaggedOriginal));
                let removed = start_len - entries.len();
                if removed == 0 {
                    return 0;
                }
                normalize_and_enforce(&mut entries, &self.limits, now);
                (
                    before,
                    removed,
                    BadCopyFile {
                        entries: entries.clone(),
                    },
                )
            };
            if self.persist_locked(&snapshot) {
                removed
            } else {
                *self.entries.lock() = before;
                0
            }
        })
    }

    pub fn entries(&self) -> Vec<BadCopyEntry> {
        self.entries.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    fn persist_locked(&self, file: &BadCopyFile) -> bool {
        let Some(path) = &self.path else {
            return true;
        };
        let json = octo_core::json::to_string(file);
        match gated_fs::unrooted_sync(path, |p| state_file::save_atomic(p, &json)) {
            Ok(()) => true,
            Err(error) => {
                warn!("bad-copies.json could not be written: {error}");
                false
            }
        }
    }
}

fn normalize_and_enforce(entries: &mut Vec<BadCopyEntry>, limits: &RegistryLimits, now: DateTime<Utc>) {
    let cutoff = now - TimeDelta::days(limits.ttl_days);
    for entry in entries.iter_mut() {
        entry.sha256 = entry.sha256.trim().to_ascii_lowercase();
        entry.scope = entry.scope.normalized();
        entry.recorded_utc = truncate_to_100ns(entry.recorded_utc);
    }
    entries.retain(|entry| !entry.sha256.is_empty() && entry.recorded_utc >= cutoff);

    if entries.len() > limits.max_entries {
        let excess = entries.len() - limits.max_entries;
        entries.drain(..excess);
    }

    let mut print_count = entries
        .iter()
        .filter(|entry| matches!(entry.fingerprint_rule, FingerprintRule::ExactMasterOnly(_)))
        .count();
    if print_count > limits.max_prints {
        for entry in entries.iter_mut() {
            if print_count <= limits.max_prints {
                break;
            }
            if matches!(entry.fingerprint_rule, FingerprintRule::ExactMasterOnly(_)) {
                entry.fingerprint_rule = FingerprintRule::HashOnly;
                print_count -= 1;
            }
        }
    }
}

fn allow_parent_dir(path: &Path) -> UnrootedGuard<'static> {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(path);
    UNROOTED.allow(dir)
}

fn load(path: &Path) -> Vec<BadCopyEntry> {
    match state_file::read_text(path) {
        Ok(Some(text)) => serde_json::from_str::<Option<BadCopyFile>>(&text)
            .unwrap_or_else(|error| {
                let mut aside = path.as_os_str().to_owned();
                aside.push(".bad");
                let aside_path = PathBuf::from(&aside);
                match gated_fs::unrooted_rename(path, &aside_path) {
                    Ok(()) => warn!(
                        "bad-copies.json could not be read: {error}; the file was kept as {}",
                        aside_path.display()
                    ),
                    Err(rename) => {
                        warn!("bad-copies.json could not be read: {error}; nor set aside: {rename}")
                    }
                }
                None
            })
            .map(|file| file.entries)
            .unwrap_or_default(),
        Ok(None) => Vec::new(),
        Err(error) => {
            warn!("bad-copies.json could not be read: {error}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use chrono::TimeZone;

    use super::*;
    use crate::services::config_folder;

    fn compress_test_print(items: &[u32]) -> String {
        const MAX_NORMAL: u8 = 7;
        let mut steps: Vec<u8> = Vec::new();
        let mut exceptions: Vec<u8> = Vec::new();
        for (at, item) in items.iter().enumerate() {
            let mut x = if at == 0 { *item } else { item ^ items[at - 1] };
            let (mut bit, mut last) = (1u8, 0u8);
            while x != 0 {
                if x & 1 == 1 {
                    let step = bit - last;
                    if step >= MAX_NORMAL {
                        steps.push(MAX_NORMAL);
                        exceptions.push(step - MAX_NORMAL);
                    } else {
                        steps.push(step);
                    }
                    last = bit;
                }
                x >>= 1;
                bit += 1;
            }
            steps.push(0);
        }
        let pack = |values: &[u8], width: usize| -> Vec<u8> {
            let mut out = vec![0u8; (values.len() * width).div_ceil(8)];
            for (index, value) in values.iter().enumerate() {
                for offset in 0..width {
                    if (value >> offset) & 1 == 1 {
                        let at = index * width + offset;
                        out[at / 8] |= 1 << (at % 8);
                    }
                }
            }
            out
        };
        let count = items.len();
        let mut bytes = vec![1, (count >> 16) as u8, (count >> 8) as u8, count as u8];
        bytes.extend(pack(&steps, 3));
        bytes.extend(pack(&exceptions, 5));
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn synthetic_print(seed_init: u32, len: usize) -> Vec<u32> {
        let mut seed = seed_init;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed
            })
            .collect()
    }

    fn flip_one_bit_per_item(items: &[u32]) -> Vec<u32> {
        items.iter().map(|v| v ^ 1).collect()
    }

    fn entry(
        sha256: &str,
        scope: BadCopyScope,
        role: BadCopyRole,
        fix_id: &str,
        rule: FingerprintRule,
        recorded_utc: DateTime<Utc>,
    ) -> BadCopyEntry {
        BadCopyEntry {
            sha256: sha256.to_string(),
            song_id: "song-1".to_string(),
            scope,
            role,
            fix_id: fix_id.to_string(),
            issue: "wrongVersion".to_string(),
            fingerprint_rule: rule,
            peer: Some("peer-a".to_string()),
            filename: Some("track.flac".to_string()),
            recorded_utc,
        }
    }

    #[test]
    fn scope_cap_backup_and_putback_cleanup() {
        assert!(config_folder::entry(BAD_COPIES_FILENAME).is_some_and(config_folder::Entry::is_kept));

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(BAD_COPIES_FILENAME);
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap() + TimeDelta::nanoseconds(123_456_789);
        let expected_ts = truncate_to_100ns(now);
        assert_eq!(expected_ts.timestamp_subsec_nanos(), 123_456_700);

        let master_print = synthetic_print(0x2545_f491, 140);
        let close_print = flip_one_bit_per_item(&master_print);
        let other_print = synthetic_print(0x9e37_79b9, 140);
        let compressed_master = compress_test_print(&master_print);

        let registry = BadCopyRegistry::with_limits(
            Some(path.clone()),
            RegistryLimits {
                max_entries: 6,
                max_prints: 2,
                ttl_days: BAD_COPY_TTL_DAYS,
            },
            now,
        );

        assert!(registry.record_at(
            entry(
                "AABBCC",
                BadCopyScope::Shared,
                BadCopyRole::FlaggedOriginal,
                "fix-1",
                FingerprintRule::ExactMasterOnly(compressed_master.clone()),
                now,
            ),
            now,
        ));
        assert!(registry.record_at(
            entry(
                "112233",
                BadCopyScope::Shared,
                BadCopyRole::RejectedCandidate,
                "fix-1",
                FingerprintRule::HashOnly,
                now,
            ),
            now,
        ));
        assert!(registry.record_at(
            entry(
                "DDEEFF",
                BadCopyScope::Personal("Alex".to_string()),
                BadCopyRole::FlaggedOriginal,
                "fix-2",
                FingerprintRule::HashOnly,
                now,
            ),
            now,
        ));

        let reloaded = BadCopyRegistry::with_limits(
            Some(path.clone()),
            RegistryLimits {
                max_entries: 6,
                max_prints: 2,
                ttl_days: BAD_COPY_TTL_DAYS,
            },
            now,
        );
        let shared_orig = reloaded
            .is_rejected_at(&BadCopyScope::Shared, "aabbcc", None, now)
            .expect("shared original matched by hash");
        assert_eq!(shared_orig.recorded_utc, expected_ts);

        let by_print = reloaded
            .is_rejected_at(&BadCopyScope::Shared, "different-hash", Some(&close_print), now)
            .expect("close print <= 0.08 matches ExactMasterOnly");
        assert_eq!(by_print.sha256, "aabbcc");

        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::Shared, "different-hash", Some(&other_print), now)
                .is_none()
        );
        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::personal("alex"), "aabbcc", Some(&close_print), now)
                .is_none()
        );
        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::Shared, "ddeeff", None, now)
                .is_none()
        );
        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::personal("ALEX"), "ddeeff", None, now)
                .is_some()
        );

        let removed = reloaded.remove_original_by_fix_id_at("fix-1", now);
        assert_eq!(removed, 1);
        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::Shared, "aabbcc", Some(&close_print), now)
                .is_none()
        );
        assert!(
            reloaded
                .is_rejected_at(&BadCopyScope::Shared, "112233", None, now)
                .is_some()
        );

        let after_putback = BadCopyRegistry::with_limits(Some(path), RegistryLimits::default(), now);
        assert!(
            after_putback
                .is_rejected_at(&BadCopyScope::Shared, "aabbcc", None, now)
                .is_none()
        );
        assert!(
            after_putback
                .is_rejected_at(&BadCopyScope::Shared, "112233", None, now)
                .is_some()
        );
    }

    #[test]
    fn enforces_entry_cap_print_cap_dedupe_and_ttl() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        let p1 = compress_test_print(&synthetic_print(0x1111_2222, 120));
        let p2 = compress_test_print(&synthetic_print(0x3333_4444, 120));
        let p3 = compress_test_print(&synthetic_print(0x5555_6666, 120));

        let registry = BadCopyRegistry::with_limits(
            None,
            RegistryLimits {
                max_entries: 4,
                max_prints: 2,
                ttl_days: 180,
            },
            now,
        );

        assert!(registry.record_at(
            entry(
                "expired",
                BadCopyScope::Shared,
                BadCopyRole::RejectedCandidate,
                "fix-old",
                FingerprintRule::HashOnly,
                now - TimeDelta::days(181),
            ),
            now,
        ));
        assert!(registry.is_empty());

        for (idx, (hash, print)) in [("h1", p1), ("h2", p2), ("h3", p3)].into_iter().enumerate() {
            assert!(registry.record_at(
                entry(
                    hash,
                    BadCopyScope::Shared,
                    BadCopyRole::FlaggedOriginal,
                    &format!("fix-{idx}"),
                    FingerprintRule::ExactMasterOnly(print),
                    now,
                ),
                now,
            ));
        }

        let entries = registry.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].sha256, "h1");
        assert_eq!(entries[0].fingerprint_rule, FingerprintRule::HashOnly);
        assert!(matches!(
            entries[1].fingerprint_rule,
            FingerprintRule::ExactMasterOnly(_)
        ));
        assert!(matches!(
            entries[2].fingerprint_rule,
            FingerprintRule::ExactMasterOnly(_)
        ));

        assert!(registry.record_at(
            entry(
                "h1",
                BadCopyScope::Shared,
                BadCopyRole::RejectedCandidate,
                "fix-dedupe",
                FingerprintRule::HashOnly,
                now,
            ),
            now,
        ));
        assert_eq!(registry.len(), 3);

        for hash in ["h4", "h5"] {
            assert!(registry.record_at(
                entry(
                    hash,
                    BadCopyScope::Shared,
                    BadCopyRole::RejectedCandidate,
                    "fix-cap",
                    FingerprintRule::HashOnly,
                    now,
                ),
                now,
            ));
        }
        assert_eq!(registry.len(), 4);
        assert!(
            registry
                .is_rejected_at(&BadCopyScope::Shared, "h2", None, now)
                .is_none()
        );
        assert!(
            registry
                .is_rejected_at(&BadCopyScope::Shared, "h5", None, now)
                .is_some()
        );
    }

    #[test]
    fn refuses_write_under_gated_music_root() {
        use crate::services::gate::Roots;

        let dir = tempfile::tempdir().expect("temp dir");
        let music = dir.path().join("music");
        let pool = dir.path().join("pool");
        std::fs::create_dir_all(&music).expect("music");
        std::fs::create_dir_all(&pool).expect("pool");
        let _roots_guard = gated_fs::set_live_roots_guard(Roots::new(&music, Some(pool.as_path())));

        let now = Utc::now();
        let bad_path = music.join(BAD_COPIES_FILENAME);
        let registry = BadCopyRegistry::new(Some(bad_path.clone()));
        assert!(!registry.record_at(
            entry(
                "deadbeef",
                BadCopyScope::Shared,
                BadCopyRole::FlaggedOriginal,
                "fix-bad",
                FingerprintRule::HashOnly,
                now,
            ),
            now,
        ));
        assert!(registry.is_empty());
        assert!(!bad_path.exists());
    }
}
