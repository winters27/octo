//! The one-time fill of `song.missing_kind` for songs that were already missing when the column
//! arrived: a missing song whose id a trash note names was moved to the trash, and every other
//! one stays unknown.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use octo_store::{Store, StoreError};
use tracing::{info, warn};

use crate::services::library::{LibraryActionJournal, LibraryActionQuarantine};
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::own_library::meta;

/// Present once the fill ran on this store.
pub const BACKFILLED: &str = "missing_kind_backfilled";

/// Reads the trash notes under a music folder: the song id each note names, or `None` when the
/// trash cannot be read now.
pub type TrashNotes = Arc<dyn Fn(String) -> BoxFuture<'static, Option<Vec<String>>> + Send + Sync>;

/// The trash notes the library action quarantine keeps, read fresh from the trash folder.
pub fn trash_notes(
    quarantine: Arc<LibraryActionQuarantine>,
    journal: Arc<LibraryActionJournal>,
) -> TrashNotes {
    Arc::new(move |music_root: String| {
        let (quarantine, journal) = (Arc::clone(&quarantine), Arc::clone(&journal));
        async move {
            tokio::task::spawn_blocking(move || {
                quarantine.fill_index(&music_root, &journal);
                quarantine
                    .trashed_notes()
                    .into_iter()
                    .map(|note| note.navidrome_id)
                    .collect::<Vec<String>>()
            })
            .await
            .ok()
        }
        .boxed()
    })
}

/// Whether the fill ran on this store.
pub async fn backfilled(store: &Store) -> Result<bool, StoreError> {
    store
        .read(|conn| Ok(meta::get(conn, BACKFILLED)?.is_some()))
        .await
}

/// Marks each missing song of unknown kind that `trashed` names (a live id or an older one) as
/// trashed, and records that the fill ran. `None` when it ran before; else how many songs it
/// marked.
pub async fn backfill(store: &Store, trashed: Vec<String>) -> Result<Option<usize>, StoreError> {
    store
        .write(move |ctx| {
            let conn: &rusqlite::Connection = ctx;
            if meta::get(conn, BACKFILLED)?.is_some() {
                return Ok(None);
            }
            let mut marked = 0;
            for id in &trashed {
                let Some(found) = id_authority::resolve(conn, IdKind::Song, id)? else {
                    continue;
                };
                marked += conn.execute(
                    "UPDATE song SET missing_kind = 'trashed'
                     WHERE sk = ?1 AND missing_since IS NOT NULL AND missing_kind IS NULL",
                    [found.key],
                )?;
            }
            meta::set(conn, BACKFILLED, "1")?;
            Ok(Some(marked))
        })
        .await
}

/// Runs the fill when this store has not had it, reading the trash notes under `music_root`
/// first. A trash that cannot be read now leaves the fill for the next start.
pub async fn run_once(store: &Store, notes: &TrashNotes, music_root: String) {
    match backfilled(store).await {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            warn!("Octo's own library could not check its trash fill: {error}");
            return;
        }
    }
    let Some(trashed) = notes(music_root).await else {
        warn!("Octo's own library could not read the trash notes; it tries again at the next start");
        return;
    };
    match backfill(store, trashed).await {
        Ok(Some(marked)) if marked > 0 => {
            info!("Octo's own library marked {marked} missing songs as moved to the trash");
        }
        Ok(_) => {}
        Err(error) => warn!("Octo's own library could not mark the songs moved to the trash: {error}"),
    }
}
