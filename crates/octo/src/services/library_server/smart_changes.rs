//! When a smart playlist last changed for the one reading it: its songs follow its rules, so the
//! time moves whenever the songs or their order do, and an app that keeps a copy reads it again.

use octo_store::Store;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use tracing::warn;

use super::LibraryServer;
use super::query::{LibraryScope, format_ms_utc};
use crate::services::manage::service::{ManageClock, SystemClock};
use crate::services::user_data::PlaylistRecord;

/// How long a list that never changed is remembered.
const KEPT_MS: i64 = 400 * 86_400_000;

fn fingerprint(ids: &[String]) -> String {
    let mut hasher = Sha256::new();
    for id in ids {
        hasher.update((id.len() as u64).to_be_bytes());
        hasher.update(id.as_bytes());
    }
    hasher.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// When playlist `id` started to hold `ids` for `viewer`: the remembered time while they are the
/// same, else `now_ms`, which is remembered.
async fn changed_ms(store: &Store, id: &str, viewer: &str, ids: &[String], now_ms: i64) -> i64 {
    let held = fingerprint(ids);
    let (id, viewer) = (id.to_string(), viewer.to_string());
    let (read_id, read_viewer) = (id.clone(), viewer.clone());
    let known: Option<(String, i64)> = store
        .read(move |conn| {
            conn.prepare_cached(
                "SELECT held, changed_utc FROM smart_playlist_seen WHERE playlist_id = ?1 AND viewer = ?2",
            )?
            .query_row([&read_id, &read_viewer], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
        })
        .await
        .unwrap_or_default();
    if let Some((before, at)) = known
        && before == held
    {
        return at;
    }
    let wrote = store
        .write(move |tx| {
            tx.execute(
                "INSERT OR REPLACE INTO smart_playlist_seen (playlist_id, viewer, held, changed_utc)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, viewer, held, now_ms],
            )?;
            tx.execute(
                "DELETE FROM smart_playlist_seen WHERE changed_utc < ?1",
                [now_ms - KEPT_MS],
            )?;
            Ok(())
        })
        .await;
    if let Err(error) = wrote {
        warn!("the time a smart playlist changed could not be kept: {error}");
    }
    now_ms
}

impl LibraryServer {
    /// When smart playlist `pl`, holding `ids` for `scope`, last changed.
    pub(super) async fn smart_changed(
        &self,
        pl: &PlaylistRecord,
        scope: &LibraryScope,
        ids: &[String],
    ) -> String {
        let Some(store) = self.own_library.live_store() else {
            return pl.updated_utc.clone();
        };
        let viewer = match scope {
            LibraryScope::All => "all".to_string(),
            LibraryScope::Only(libs) => libs.iter().map(i64::to_string).collect::<Vec<_>>().join(","),
        };
        let at = changed_ms(&store, &pl.id, &viewer, ids, SystemClock.now_ms()).await;
        format_ms_utc(at).max(pl.updated_utc.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::own_library::schema;

    #[tokio::test]
    async fn the_time_moves_only_when_the_songs_do() {
        let dir = tempfile::tempdir().expect("a folder");
        let store = Store::open(dir.path().join("library.db"), schema::schema()).expect("starts");
        store.opened().await.expect("opens");
        let ids = |list: &[&str]| list.iter().map(|id| (*id).to_string()).collect::<Vec<_>>();
        let first = changed_ms(&store, "pl", "1", &ids(&["a", "b"]), 1_000).await;
        assert_eq!(first, 1_000);
        assert_eq!(
            changed_ms(&store, "pl", "1", &ids(&["a", "b"]), 2_000).await,
            1_000
        );
        assert_eq!(
            changed_ms(&store, "pl", "1", &ids(&["b", "a"]), 3_000).await,
            3_000,
            "a new order is a change"
        );
        assert_eq!(
            changed_ms(&store, "pl", "2", &ids(&["a"]), 4_000).await,
            4_000,
            "someone who sees other libraries has their own time"
        );
        assert_eq!(
            changed_ms(&store, "pl", "1", &ids(&["b", "a"]), 5_000).await,
            3_000
        );
        store.close().await;
    }
}
