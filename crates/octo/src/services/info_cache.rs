//! What outside sources said about library items (an album's notes, an artist's biography), kept
//! in `<config>/info-cache.db` by kind and id with when it was fetched, so an answer survives a
//! restart and a source is asked again only when its answer is old. It is a cache: nothing else
//! reads it, a backup leaves it out, and a lost file is simply fetched again. The file is opened
//! at the first use; a file that cannot be opened leaves every read empty and every write undone.

use std::path::{Path, PathBuf};

use chrono::Utc;
use octo_store::{Migration, Schema, Store};
use rusqlite::{OptionalExtension, params};
use tokio::sync::OnceCell;
use tracing::warn;

/// The file inside the config folder.
pub const INFO_CACHE_DB: &str = "info-cache.db";

const MIGRATIONS: &[Migration] = &[Migration {
    to_version: 1,
    sql: "
        CREATE TABLE info (
            kind TEXT NOT NULL,
            id TEXT NOT NULL,
            body TEXT NOT NULL,
            fetched_ms INTEGER NOT NULL,
            PRIMARY KEY (kind, id)
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX info_fetched ON info (fetched_ms);
    ",
}];

/// How long an answer nobody asked about again is kept: 90 days, in milliseconds.
pub const KEEP_FOR_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// The most old answers one write takes out.
pub const PRUNE_AT_ONCE: i64 = 500;

const SCHEMA: Schema = Schema {
    version: 1,
    min_reader_version: 1,
    migrations: MIGRATIONS,
};

/// One kept answer: its body (JSON, written by the kind's owner) and when it was fetched, in
/// Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedInfo {
    pub body: String,
    pub fetched_ms: i64,
}

pub struct InfoCache {
    path: PathBuf,
    store: OnceCell<Option<Store>>,
}

impl InfoCache {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            store: OnceCell::new(),
        }
    }

    /// The cache in `config_dir` ([`INFO_CACHE_DB`]).
    pub fn in_config(config_dir: &Path) -> Self {
        Self::new(crate::services::config_folder::at(config_dir, INFO_CACHE_DB))
    }

    async fn store(&self) -> Option<&Store> {
        self.store
            .get_or_init(|| async {
                let store = match Store::open(&self.path, SCHEMA) {
                    Ok(store) => store,
                    Err(error) => {
                        warn!(error = %error, "The info cache {} could not be opened", self.path.display());
                        return None;
                    }
                };
                match store.opened().await {
                    Ok(()) => Some(store),
                    Err(error) => {
                        warn!(error = %error, "The info cache {} could not be opened", self.path.display());
                        None
                    }
                }
            })
            .await
            .as_ref()
    }

    /// The kept answer for `kind` and `id`, if there is one.
    pub async fn get(&self, kind: &str, id: &str) -> Option<CachedInfo> {
        let store = self.store().await?;
        let (kind, id) = (kind.to_string(), id.to_string());
        let read = store
            .read(move |conn| {
                conn.query_row(
                    "SELECT body, fetched_ms FROM info WHERE kind = ?1 AND id = ?2",
                    params![kind, id],
                    |row| {
                        Ok(CachedInfo {
                            body: row.get(0)?,
                            fetched_ms: row.get(1)?,
                        })
                    },
                )
                .optional()
            })
            .await;
        match read {
            Ok(found) => found,
            Err(error) => {
                warn!(error = %error, "The info cache could not be read");
                None
            }
        }
    }

    /// Keeps `body` as the answer for `kind` and `id`, fetched at `fetched_ms`, in place of any
    /// earlier one. Answers whether it was kept. First it takes out up to [`PRUNE_AT_ONCE`]
    /// answers fetched longer than [`KEEP_FOR_MS`] ago (an album or artist no longer asked about).
    pub async fn put(&self, kind: &str, id: &str, body: &str, fetched_ms: i64) -> bool {
        let Some(store) = self.store().await else {
            return false;
        };
        let (kind, id, body) = (kind.to_string(), id.to_string(), body.to_string());
        let cutoff = Utc::now().timestamp_millis().saturating_sub(KEEP_FOR_MS);
        let written = store
            .write(move |tx| {
                tx.execute(
                    "DELETE FROM info WHERE (kind, id) IN
                         (SELECT kind, id FROM info WHERE fetched_ms < ?1 LIMIT ?2)",
                    params![cutoff, PRUNE_AT_ONCE],
                )?;
                tx.execute(
                    "INSERT INTO info (kind, id, body, fetched_ms) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (kind, id) DO UPDATE SET body = excluded.body,
                         fetched_ms = excluded.fetched_ms",
                    params![kind, id, body, fetched_ms],
                )?;
                Ok(())
            })
            .await;
        match written {
            Ok(()) => true,
            Err(error) => {
                warn!(error = %error, "The info cache could not be written");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_write_takes_out_answers_older_than_the_keeping_age() {
        let dir = tempfile::tempdir().expect("temp dir");
        let cache = InfoCache::in_config(dir.path());
        let now = Utc::now().timestamp_millis();

        assert!(
            cache
                .put("album", "forgotten", "{}", now - KEEP_FOR_MS - 60_000)
                .await
        );
        assert!(
            cache.get("album", "forgotten").await.is_some(),
            "kept until the next write"
        );

        assert!(
            cache
                .put("album", "young", "{}", now - KEEP_FOR_MS + 60_000)
                .await
        );
        assert!(cache.get("album", "forgotten").await.is_none());
        assert!(cache.get("album", "young").await.is_some());
    }
}
