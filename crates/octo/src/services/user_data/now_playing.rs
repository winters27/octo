//! Ephemeral in-memory registry of active Now Playing sessions (`getNowPlaying`).
//!
//! Entries expire automatically after 15 minutes and are pruned on every read and write.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Entries older than 15 minutes are pruned automatically.
const NOW_PLAYING_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_PLAYER_FIELD_CHARS: usize = 128;
const MAX_ENTRIES_PER_USER: usize = 32;
const MAX_ENTRIES_GLOBAL: usize = 4_096;

fn cap_chars(value: &str, max_chars: usize) -> &str {
    match value.char_indices().nth(max_chars) {
        Some((idx, _)) => &value[..idx],
        None => value,
    }
}

fn normalize_player_id(player_id: &str) -> &str {
    let trimmed = player_id.trim();
    if trimmed.is_empty() {
        "default"
    } else {
        cap_chars(trimmed, MAX_PLAYER_FIELD_CHARS)
    }
}

fn normalize_player_name<'a>(player_name: &'a str, fallback_player_id: &'a str) -> &'a str {
    let trimmed = player_name.trim();
    if trimmed.is_empty() {
        fallback_player_id
    } else {
        cap_chars(trimmed, MAX_PLAYER_FIELD_CHARS)
    }
}

#[derive(Debug, Clone)]
struct NowPlayingEntry {
    song_id: String,
    username: String,
    player_id: String,
    player_name: String,
    started_at: Instant,
}

/// Snapshot of an active Now Playing entry ready for hydration from `library.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlayingSnapshot {
    pub song_id: String,
    pub username: String,
    pub player_id: String,
    pub player_name: String,
    pub minutes_ago: i64,
}

/// Thread-safe registry of currently playing tracks keyed by `(lowercase username, lowercase player_id)`.
#[derive(Default)]
pub struct NowPlayingRegistry {
    entries: Mutex<HashMap<(String, String), NowPlayingEntry>>,
}

impl NowPlayingRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records or refreshes an active playback session for `(username, player_id)`.
    pub fn set_playing(&self, username: &str, player_id: &str, player_name: &str, song_id: &str) {
        self.set_playing_at(username, player_id, player_name, song_id, Instant::now());
    }

    fn set_playing_at(
        &self,
        username: &str,
        player_id: &str,
        player_name: &str,
        song_id: &str,
        now: Instant,
    ) {
        let norm_player = normalize_player_id(player_id);
        let norm_name = normalize_player_name(player_name, norm_player);
        let key = (
            username.trim().to_ascii_lowercase(),
            norm_player.to_ascii_lowercase(),
        );
        let mut map = self.entries.lock();
        prune_locked(&mut map, now);
        if !map.contains_key(&key) {
            let user_count = map.keys().filter(|(u, _)| u == &key.0).count();
            if user_count >= MAX_ENTRIES_PER_USER {
                let to_evict = user_count - MAX_ENTRIES_PER_USER + 1;
                for _ in 0..to_evict {
                    if let Some(oldest_key) = map
                        .iter()
                        .filter(|((u, _), _)| u == &key.0)
                        .min_by_key(|(_, entry)| entry.started_at)
                        .map(|(k, _)| k.clone())
                    {
                        map.remove(&oldest_key);
                    } else {
                        break;
                    }
                }
            }
            while map.len() >= MAX_ENTRIES_GLOBAL {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, entry)| entry.started_at)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        map.insert(
            key,
            NowPlayingEntry {
                song_id: song_id.to_string(),
                username: username.trim().to_string(),
                player_id: norm_player.to_string(),
                player_name: norm_name.to_string(),
                started_at: now,
            },
        );
    }

    /// Removes the active Now Playing entry for `(username, player_id)` and any matching `song_id`
    /// held by the same user, for a player that paused or stopped.
    pub fn clear_playing(&self, username: &str, player_id: &str, song_id: Option<&str>) {
        let now = Instant::now();
        let user_lower = username.trim().to_ascii_lowercase();
        let norm_player = normalize_player_id(player_id);
        let key = (user_lower.clone(), norm_player.to_ascii_lowercase());
        let mut map = self.entries.lock();
        prune_locked(&mut map, now);
        map.remove(&key);
        if let Some(sid) = song_id {
            map.retain(|(u, _), entry| !(*u == user_lower && entry.song_id == sid));
        }
    }

    /// Removes all active Now Playing sessions for a deleted user.
    pub fn clear_user(&self, username: &str) {
        let user_lower = username.trim().to_ascii_lowercase();
        let mut map = self.entries.lock();
        map.retain(|(u, _), _| *u != user_lower);
    }

    /// Returns all unexpired Now Playing sessions, newest first.
    pub fn list_active(&self) -> Vec<NowPlayingSnapshot> {
        let now = Instant::now();
        let mut map = self.entries.lock();
        prune_locked(&mut map, now);
        let mut items: Vec<(Instant, NowPlayingSnapshot)> = map
            .values()
            .map(|entry| {
                let elapsed = now.saturating_duration_since(entry.started_at);
                let minutes_ago = (elapsed.as_secs() / 60) as i64;
                (
                    entry.started_at,
                    NowPlayingSnapshot {
                        song_id: entry.song_id.clone(),
                        username: entry.username.clone(),
                        player_id: entry.player_id.clone(),
                        player_name: entry.player_name.clone(),
                        minutes_ago,
                    },
                )
            })
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        items.into_iter().map(|(_, snap)| snap).collect()
    }
}

fn prune_locked(map: &mut HashMap<(String, String), NowPlayingEntry>, now: Instant) {
    map.retain(|_, entry| now.saturating_duration_since(entry.started_at) < NOW_PLAYING_TTL);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_player_fields_to_128_chars_utf8_safely() {
        let reg = NowPlayingRegistry::new();
        let long_id = "p".repeat(120) + &"é".repeat(20);
        let long_name = "n".repeat(120) + &"♫".repeat(20);
        reg.set_playing("alice", &long_id, &long_name, "s1");

        let active = reg.list_active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].player_id.chars().count(), MAX_PLAYER_FIELD_CHARS);
        assert_eq!(active[0].player_name.chars().count(), MAX_PLAYER_FIELD_CHARS);

        reg.clear_playing("alice", &long_id, None);
        assert!(reg.list_active().is_empty());
    }

    #[test]
    fn enforces_per_user_and_global_caps_evicting_oldest() {
        let reg = NowPlayingRegistry::new();
        let base = Instant::now();

        for i in 0..(MAX_ENTRIES_PER_USER + 5) {
            let at = base + Duration::from_millis(i as u64);
            reg.set_playing_at("alice", &format!("dev-{i}"), "Player", &format!("s-{i}"), at);
        }
        let alice_entries: Vec<String> = {
            let map = reg.entries.lock();
            assert_eq!(map.len(), MAX_ENTRIES_PER_USER);
            map.values().map(|e| e.player_id.clone()).collect()
        };
        assert!(!alice_entries.contains(&"dev-0".to_string()));
        assert!(!alice_entries.contains(&"dev-4".to_string()));
        assert!(alice_entries.contains(&format!("dev-{}", MAX_ENTRIES_PER_USER + 4)));

        let reg_global = NowPlayingRegistry::new();
        let total = MAX_ENTRIES_GLOBAL + 25;
        for i in 0..total {
            let user = format!("user-{}", i / 16);
            let player = format!("p-{}", i % 16);
            let at = base + Duration::from_micros(i as u64);
            reg_global.set_playing_at(&user, &player, "Client", &format!("song-{i}"), at);
        }
        let map = reg_global.entries.lock();
        assert_eq!(map.len(), MAX_ENTRIES_GLOBAL);
        assert!(
            !map.contains_key(&("user-0".to_string(), "p-0".to_string())),
            "oldest global entry must be evicted"
        );
        let last = total - 1;
        assert!(
            map.contains_key(&(format!("user-{}", last / 16), format!("p-{}", last % 16))),
            "newest global entry must be retained"
        );
    }
}
