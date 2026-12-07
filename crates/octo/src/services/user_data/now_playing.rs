//! Ephemeral in-memory registry of active Now Playing sessions (`getNowPlaying`).
//!
//! Entries expire automatically after 15 minutes and are pruned on every read and write.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Entries older than 15 minutes are pruned automatically.
const NOW_PLAYING_TTL: Duration = Duration::from_secs(15 * 60);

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
        let now = Instant::now();
        let norm_player = if player_id.trim().is_empty() {
            "default"
        } else {
            player_id.trim()
        };
        let norm_name = if player_name.trim().is_empty() {
            norm_player
        } else {
            player_name.trim()
        };
        let key = (
            username.trim().to_ascii_lowercase(),
            norm_player.to_ascii_lowercase(),
        );
        let mut map = self.entries.lock();
        prune_locked(&mut map, now);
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
    /// held by the same user (for completed scrobble submissions).
    pub fn clear_playing(&self, username: &str, player_id: &str, song_id: Option<&str>) {
        let now = Instant::now();
        let user_lower = username.trim().to_ascii_lowercase();
        let norm_player = if player_id.trim().is_empty() {
            "default"
        } else {
            player_id.trim()
        };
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
