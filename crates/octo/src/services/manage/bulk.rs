//! `libraryBulk`: star, unstar or add to a playlist everything a selection names, as the person
//! sees the library (their libraries, and clean songs only for a kid).

use std::collections::HashSet;
use std::sync::Arc;

use octo_store::Store;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

use super::catalog::{default_sort, lib_clause, placeholders, walk_keys};
use super::errors::{ManageError, octo_code, words};
use super::paging::{ListCtx, bind_playlists, seed_of};
use super::rules::{RuleUse, SortKey, check_use};
use super::rules_sql::{CompileInput, ListKind, SqlScope, clean_clause, compile};
use super::selection::{Selection, Viewer};
use super::service::ManageService;
use crate::services::family::kid_filter::is_explicit;
use crate::services::user_data::{ItemType, UpdatePlaylistPatch};

/// Refused when `action` is none of the three.
pub const BAD_ACTION: &str = "Choose star, unstar or addToPlaylist.";

/// A song row Octo can play now.
const PRESENT: &str = "s.missing_since IS NULL AND s.rel_path IS NOT NULL AND s.outside_root = 0";

/// What `libraryBulk` does with the selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkAction {
    Star,
    Unstar,
    /// The playlist's id.
    AddToPlaylist(String),
}

impl BulkAction {
    /// `action`, with `playlistId` for `addToPlaylist`.
    pub fn read(action: Option<&str>, playlist: Option<String>) -> Result<BulkAction, ManageError> {
        match action {
            None => Err(ManageError::missing()),
            Some("star") => Ok(BulkAction::Star),
            Some("unstar") => Ok(BulkAction::Unstar),
            Some("addToPlaylist") => playlist
                .map(BulkAction::AddToPlaylist)
                .ok_or_else(ManageError::missing),
            Some(_) => Err(ManageError::bad_param(BAD_ACTION)),
        }
    }
}

fn item_type(kind: ListKind) -> ItemType {
    match kind {
        ListKind::Song => ItemType::Song,
        ListKind::Album => ItemType::Album,
        ListKind::Artist => ItemType::Artist,
    }
}

fn not_found_words(kind: ListKind) -> &'static str {
    match kind {
        ListKind::Song => words::SONG_NOT_FOUND,
        ListKind::Album => words::ALBUM_NOT_FOUND,
        ListKind::Artist => words::ARTIST_NOT_FOUND,
    }
}

/// A row a kid may not see.
fn hidden(scope: &SqlScope, mark: &str) -> bool {
    scope.clean_only && is_explicit(Some(mark), None, scope.unrated_is_explicit)
}

/// Which of `ids` the scope sees. A song is seen when it is present in the scope's libraries and
/// passes the kid filter; an album or artist when one of its songs is, the way the list's own
/// filter (`rules_sql::compile`) wraps the song filter, kid clause included.
fn visible(
    conn: &Connection,
    kind: ListKind,
    ids: &[String],
    scope: &SqlScope,
) -> rusqlite::Result<HashSet<String>> {
    let mut seen = HashSet::new();
    let songs = format!(
        "{PRESENT} AND {}{}",
        lib_clause("s", &scope.libs),
        clean_clause(scope)
    );
    for chunk in ids.chunks(500) {
        let marks = placeholders(chunk.len());
        let sql = match kind {
            ListKind::Song => format!(
                "SELECT s.id, s.explicit_status FROM song s WHERE s.id IN ({marks}) AND {PRESENT} AND {}",
                lib_clause("s", &scope.libs)
            ),
            ListKind::Album => format!(
                "SELECT al.id, '' FROM album al
                 WHERE al.id IN ({marks}) AND al.missing_since IS NULL
                   AND EXISTS (SELECT 1 FROM song s WHERE s.album_fk = al.ak AND {songs})"
            ),
            ListKind::Artist => format!(
                "SELECT ar.id, '' FROM artist ar
                 WHERE ar.id IN ({marks}) AND ar.missing_since IS NULL
                   AND EXISTS (SELECT 1 FROM song_artist sa JOIN song s ON s.sk = sa.sk
                               WHERE sa.rk = ar.rk AND sa.role IN ('albumartist', 'artist') AND {songs})"
            ),
        };
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let mark: String = row.get(1)?;
            // Only a song carries its own mark; an album or artist passed the kid clause
            // through its songs above.
            if kind != ListKind::Song || !hidden(scope, &mark) {
                seen.insert(id);
            }
        }
    }
    Ok(seen)
}

/// The songs of albums or artists the scope sees, in play order, each once.
fn songs_of(
    conn: &Connection,
    kind: ListKind,
    ids: &[String],
    scope: &SqlScope,
) -> rusqlite::Result<Vec<String>> {
    let lib = lib_clause("s", &scope.libs);
    let sql = match kind {
        ListKind::Song => return Ok(ids.to_vec()),
        ListKind::Album => format!(
            "SELECT s.id, s.explicit_status FROM song s JOIN album al ON al.ak = s.album_fk
             WHERE al.id = ?1 AND {PRESENT} AND {lib}
             ORDER BY s.disc_number, s.track_number, s.order_title, s.sk"
        ),
        ListKind::Artist => format!(
            "SELECT s.id, s.explicit_status FROM song s
             WHERE s.sk IN (SELECT sa.sk FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
                            WHERE ar.id = ?1 AND sa.role IN ('artist', 'albumartist'))
               AND {PRESENT} AND {lib}
             ORDER BY s.order_album_name, s.disc_number, s.track_number, s.sk"
        ),
    };
    let mut statement = conn.prepare(&sql)?;
    let mut seen = HashSet::new();
    let mut songs = Vec::new();
    for id in ids {
        let mut rows = statement.query([id])?;
        while let Some(row) = rows.next()? {
            let song: String = row.get(0)?;
            let mark: String = row.get(1)?;
            if !hidden(scope, &mark) && seen.insert(song.clone()) {
                songs.push(song);
            }
        }
    }
    Ok(songs)
}

impl ManageService {
    /// The ids the selection names that the viewer sees, and a `{id, message}` for each named id
    /// they don't. Rules select every match (less the exclusions) and name no failures.
    async fn selected(
        &self,
        store: &Store,
        viewer: &Viewer,
        selection: &Selection,
    ) -> Result<(Vec<String>, Vec<Value>), ManageError> {
        let kind = selection.kind;
        if let Some(rules) = &selection.rules {
            check_use(rules, RuleUse::ManageList { admin: viewer.admin })?;
            let ctx = ListCtx {
                library: store,
                user_data: &self.parts.user_data,
                accounts: &self.parts.accounts,
            };
            let now_ms = self.now_ms();
            let playlists = bind_playlists(
                ctx,
                &viewer.user,
                rules,
                None,
                viewer.scope.libs.as_deref(),
                now_ms,
            )
            .await?;
            let sort = vec![SortKey {
                field: default_sort(kind),
                desc: false,
            }];
            let compiled = Arc::new(compile(&CompileInput {
                kind,
                rules,
                sort: &sort,
                scope: &viewer.scope,
                owner: &viewer.user,
                now_ms,
                playlists: &playlists,
                seed: seed_of(None)?,
            })?);
            let hits = walk_keys(ctx, &viewer.user, &compiled, None).await?;
            let exclude: HashSet<&String> = selection.exclude.iter().collect();
            let found = hits
                .into_iter()
                .map(|hit| hit.id)
                .filter(|id| !exclude.contains(id))
                .collect();
            return Ok((found, Vec::new()));
        }
        let mut once = HashSet::new();
        let asked: Vec<String> = selection
            .ids
            .iter()
            .filter(|id| once.insert(id.as_str()))
            .cloned()
            .collect();
        let (read_ids, scope) = (asked.clone(), viewer.scope.clone());
        let seen = store
            .read(move |conn| visible(conn, kind, &read_ids, &scope))
            .await?;
        let mut found = Vec::new();
        let mut failed = Vec::new();
        for id in asked {
            if seen.contains(&id) {
                found.push(id);
            } else {
                failed.push(json!({ "id": id, "message": not_found_words(kind) }));
            }
        }
        Ok((found, failed))
    }

    /// `libraryBulk`: answers `{done, failed[]}`; `done` counts the selected items.
    pub async fn bulk(
        &self,
        viewer: &Viewer,
        action: BulkAction,
        selection: Selection,
    ) -> Result<Value, ManageError> {
        let store = self.library()?;
        let (found, failed) = self.selected(&store, viewer, &selection).await?;
        let user_data = &self.parts.user_data;
        match action {
            BulkAction::Star | BulkAction::Unstar => {
                let item = item_type(selection.kind);
                let items: Vec<(ItemType, String)> = found.iter().map(|id| (item, id.clone())).collect();
                if !items.is_empty() {
                    user_data
                        .set_starred(&viewer.user, &items, action == BulkAction::Star)
                        .await
                        .map_err(ManageError::user_data)?;
                }
            }
            BulkAction::AddToPlaylist(id) => {
                let playlist = user_data
                    .get_playlist(&id)
                    .await
                    .map_err(ManageError::user_data)?
                    .ok_or_else(|| ManageError::not_found(words::PLAYLIST_NOT_FOUND))?;
                let mine = playlist.owner.eq_ignore_ascii_case(&viewer.user);
                if !mine && !playlist.public {
                    return Err(ManageError::not_found(words::PLAYLIST_NOT_FOUND));
                }
                if !mine {
                    return Err(ManageError::not_owner());
                }
                if playlist.is_smart() {
                    return Err(ManageError::new(
                        10,
                        octo_code::SMART_PLAYLIST,
                        words::SMART_PLAYLIST,
                    ));
                }
                let (kind, scope, picked) = (selection.kind, viewer.scope.clone(), found.clone());
                let songs = store
                    .read(move |conn| songs_of(conn, kind, &picked, &scope))
                    .await?;
                if !songs.is_empty() {
                    user_data
                        .update_playlist(
                            &id,
                            &viewer.user,
                            false,
                            UpdatePlaylistPatch {
                                add_song_ids: songs,
                                ..UpdatePlaylistPatch::default()
                            },
                        )
                        .await
                        .map_err(ManageError::user_data)?;
                }
            }
        }
        Ok(json!({ "done": found.len(), "failed": failed }))
    }
}
