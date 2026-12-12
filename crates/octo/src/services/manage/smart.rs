//! Smart playlists through the rules compiler: the songs a saved playlist holds (with the owner's
//! stars, ratings and plays, in the libraries both the owner and the viewer see), and the
//! `getSmartPlaylist`, `previewSmartPlaylist`, `saveSmartPlaylist` and `deleteSmartPlaylist`
//! actions.

use std::sync::Arc;

use octo_store::Store;
use rusqlite::params_from_iter;
use serde_json::{Value, json};
use tracing::warn;

use super::catalog::{items_of, placeholders, walk_keys};
use super::counts::count_exact;
use super::errors::{ManageError, octo_code, words};
use super::paging::{ListCtx, bind_playlists, seed_of};
use super::rules::{Field, RuleUse, Rules, SortKey, check_use};
use super::rules_sql::{CompileInput, ListKind, SqlScope, compile};
use super::selection::Viewer;
use super::service::ManageService;
use crate::services::accounts::AccountService;
use crate::services::user_data::{PlaylistRecord, UserDataService};

/// Refused when a smart playlist's rules name the playlist itself.
pub const USES_ITSELF: &str = "A smart playlist can't use itself.";
/// Songs a preview answers when `size` is not sent.
pub const PREVIEW_SIZE: usize = 100;

/// What reading a smart playlist needs.
pub struct SmartRead<'a> {
    pub library: &'a Store,
    pub user_data: &'a UserDataService,
    pub accounts: &'a AccountService,
    /// Whose rules, stars, ratings, plays and libraries apply.
    pub owner: &'a str,
    /// The viewer's libraries (None: every library).
    pub viewer_libs: Option<&'a [i64]>,
    /// The viewer is a kid: clean songs only.
    pub clean_only: bool,
    pub unrated_is_explicit: bool,
    pub now_ms: i64,
}

/// The songs `rules` hold as `(sk, id)`, in the rules' order (title when they name none), cut to
/// the rules' limit: `limit` (2,000 when unset, at most 2,000), or `limitPercent` of every match.
pub async fn matching(
    read: &SmartRead<'_>,
    rules: &Rules,
    self_id: Option<&str>,
) -> Result<Vec<(i64, String)>, ManageError> {
    Ok(walk_rules(read, rules, self_id, false).await?.0)
}

/// The songs of [`matching`], and how many songs the rules match before the limit cuts them.
pub async fn matching_counted(
    read: &SmartRead<'_>,
    rules: &Rules,
    self_id: Option<&str>,
) -> Result<(Vec<(i64, String)>, usize), ManageError> {
    let (songs, matches) = walk_rules(read, rules, self_id, true).await?;
    let matches = matches.unwrap_or(songs.len());
    Ok((songs, matches))
}

async fn walk_rules(
    read: &SmartRead<'_>,
    rules: &Rules,
    self_id: Option<&str>,
    count_all: bool,
) -> Result<(Vec<(i64, String)>, Option<usize>), ManageError> {
    if let Some(id) = self_id
        && rules.uses_playlists().iter().any(|used| used == id)
    {
        return Err(ManageError::new(10, octo_code::RULES_INVALID, USES_ITSELF));
    }
    let (owner_libs, owner_admin) = match read.accounts.get_user_by_username(read.owner).await {
        Ok(Some(owner)) => (owner.library_ids, owner.is_admin),
        Ok(None) => (Vec::new(), false),
        Err(error) => {
            warn!(
                "smart playlist: the owner {} could not be read: {error}",
                read.owner
            );
            return Err(ManageError::new(0, octo_code::STORE_ERROR, words::STORE_ERROR));
        }
    };
    let libs: Vec<i64> = owner_libs
        .into_iter()
        .filter(|lib| read.viewer_libs.is_none_or(|seen| seen.contains(lib)))
        .collect();
    if libs.is_empty() {
        return Ok((Vec::new(), None));
    }
    let scope = SqlScope {
        libs: Some(libs),
        clean_only: read.clean_only,
        unrated_is_explicit: read.unrated_is_explicit,
        admin: owner_admin,
        with_missing: false,
    };
    let ctx = ListCtx {
        library: read.library,
        user_data: read.user_data,
        accounts: read.accounts,
    };
    let playlists = bind_playlists(ctx, read.owner, rules, self_id, read.viewer_libs, read.now_ms).await?;
    let sort = if rules.sort.is_empty() {
        vec![SortKey {
            field: Field::Title,
            desc: false,
        }]
    } else {
        rules.sort.clone()
    };
    let compiled = Arc::new(compile(&CompileInput {
        kind: ListKind::Song,
        rules,
        sort: &sort,
        scope: &scope,
        owner: read.owner,
        now_ms: read.now_ms,
        playlists: &playlists,
        seed: seed_of(None)?,
    })?);
    let total = if count_all || rules.limit_percent.is_some() {
        Some(usize::try_from(count_exact(ctx, read.owner, &compiled).await?).unwrap_or(usize::MAX))
    } else {
        None
    };
    let skipped = rules.skipped();
    let cap = rules.smart_cap(total).saturating_add(skipped);
    let hits = walk_keys(ctx, read.owner, &compiled, Some(cap)).await?;
    Ok((
        hits.into_iter()
            .skip(skipped)
            .map(|hit| (hit.row, hit.id))
            .collect(),
        total,
    ))
}

/// The song ids of [`matching`].
pub async fn matching_ids(
    read: &SmartRead<'_>,
    rules: &Rules,
    self_id: Option<&str>,
) -> Result<Vec<String>, ManageError> {
    Ok(matching(read, rules, self_id)
        .await?
        .into_iter()
        .map(|(_, id)| id)
        .collect())
}

/// The whole seconds the songs `keys` play for.
pub async fn duration_of(store: &Store, keys: Vec<i64>) -> Result<i64, ManageError> {
    let total = store
        .read(move |conn| {
            let mut total = 0i64;
            for chunk in keys.chunks(500) {
                let sql = format!(
                    "SELECT coalesce(sum(MAX(CAST(round(duration) AS INTEGER), 0)), 0) FROM song WHERE sk IN ({})",
                    placeholders(chunk.len())
                );
                total += conn.query_row(&sql, params_from_iter(chunk.iter()), |row| row.get::<_, i64>(0))?;
            }
            Ok(total)
        })
        .await?;
    Ok(total)
}

/// What `saveSmartPlaylist` was sent. `id` None makes a new playlist; on an update a field left
/// None stays as it is.
#[derive(Debug, Clone)]
pub struct SmartSave {
    pub id: Option<String>,
    pub name: Option<String>,
    pub comment: Option<String>,
    pub public: Option<bool>,
    pub rules: Rules,
}

fn playlist_not_found() -> ManageError {
    ManageError::not_found(words::PLAYLIST_NOT_FOUND)
}

impl ManageService {
    fn smart_read<'a>(&'a self, store: &'a Store, viewer: &'a Viewer, owner: &'a str) -> SmartRead<'a> {
        SmartRead {
            library: store,
            user_data: &self.parts.user_data,
            accounts: &self.parts.accounts,
            owner,
            viewer_libs: viewer.scope.libs.as_deref(),
            clean_only: viewer.scope.clean_only,
            unrated_is_explicit: viewer.scope.unrated_is_explicit,
            now_ms: self.now_ms(),
        }
    }

    /// A smart playlist the viewer may see: their own, a public one, or any for an admin.
    /// Anything else, a manual playlist included, is "Playlist not found".
    async fn smart_record(&self, viewer: &Viewer, id: &str) -> Result<PlaylistRecord, ManageError> {
        let found = self
            .parts
            .user_data
            .get_playlist(id)
            .await
            .map_err(ManageError::user_data)?;
        let Some(playlist) = found.filter(PlaylistRecord::is_smart) else {
            return Err(playlist_not_found());
        };
        if viewer.admin || playlist.public || playlist.owner.eq_ignore_ascii_case(&viewer.user) {
            Ok(playlist)
        } else {
            Err(playlist_not_found())
        }
    }

    async fn smart_answer(
        &self,
        viewer: &Viewer,
        playlist: &PlaylistRecord,
        rules: &Rules,
    ) -> Result<Value, ManageError> {
        let store = self.library()?;
        let read = self.smart_read(&store, viewer, &playlist.owner);
        let songs = matching(&read, rules, Some(&playlist.id)).await?;
        Ok(json!({
            "id": playlist.id,
            "name": playlist.name,
            "comment": playlist.comment,
            "public": playlist.public,
            "owner": playlist.owner,
            "rules": rules.to_value(),
            "songCount": songs.len(),
        }))
    }

    /// `getSmartPlaylist`: the playlist, its widened rules and how many songs it holds for the
    /// viewer now.
    pub async fn get_smart(&self, viewer: &Viewer, id: &str) -> Result<Value, ManageError> {
        let playlist = self.smart_record(viewer, id).await?;
        let rules = match playlist.rules() {
            Some(Ok(rules)) => rules,
            Some(Err(error)) => return Err(error.into()),
            None => return Err(playlist_not_found()),
        };
        self.smart_answer(viewer, &playlist, &rules).await
    }

    /// `previewSmartPlaylist`: the first `size` songs the rules hold for the viewer, how many songs
    /// match the rules (`total`) and how many of them the playlist plays (`plays`).
    pub async fn preview_smart(
        &self,
        viewer: &Viewer,
        rules: &Rules,
        size: usize,
    ) -> Result<Value, ManageError> {
        check_use(rules, RuleUse::Saved)?;
        let store = self.library()?;
        let read = self.smart_read(&store, viewer, &viewer.user);
        let (songs, matches) = matching_counted(&read, rules, None).await?;
        let plays = songs.len();
        let keys: Vec<i64> = songs.iter().take(size).map(|(sk, _)| *sk).collect();
        let ann = self
            .parts
            .user_data
            .ann_cache(&viewer.user)
            .await
            .map_err(ManageError::user_data)?;
        let admin = viewer.admin;
        let items = store
            .read(move |conn| items_of(conn, ListKind::Song, &keys, &ann, admin, &None))
            .await?;
        Ok(json!({ "items": items, "total": matches, "plays": plays }))
    }

    /// `saveSmartPlaylist`: makes a playlist for the viewer, or changes one the viewer owns (an
    /// admin may change anyone's). The rules are kept in the widened form.
    pub async fn save_smart(&self, viewer: &Viewer, save: SmartSave) -> Result<Value, ManageError> {
        check_use(&save.rules, RuleUse::Saved)?;
        let store = self.library()?;
        let user_data = &self.parts.user_data;
        let ctx = ListCtx {
            library: &store,
            user_data,
            accounts: &self.parts.accounts,
        };
        let now_ms = self.now_ms();
        let saved = match save.id.as_deref() {
            Some(id) => {
                let playlist = self.smart_record(viewer, id).await?;
                if !viewer.admin && !playlist.owner.eq_ignore_ascii_case(&viewer.user) {
                    return Err(ManageError::not_owner());
                }
                if save.rules.uses_playlists().iter().any(|used| used == id) {
                    return Err(ManageError::new(10, octo_code::RULES_INVALID, USES_ITSELF));
                }
                bind_playlists(
                    ctx,
                    &playlist.owner,
                    &save.rules,
                    Some(id),
                    viewer.scope.libs.as_deref(),
                    now_ms,
                )
                .await?;
                user_data
                    .update_smart_playlist_rules(id, save.name, save.comment, save.public, Some(&save.rules))
                    .await?
            }
            None => {
                let name = save
                    .name
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .ok_or_else(ManageError::missing)?;
                bind_playlists(
                    ctx,
                    &viewer.user,
                    &save.rules,
                    None,
                    viewer.scope.libs.as_deref(),
                    now_ms,
                )
                .await?;
                user_data
                    .create_smart_playlist_rules(
                        &viewer.user,
                        &name,
                        save.comment.as_deref().unwrap_or(""),
                        save.public.unwrap_or(false),
                        &save.rules,
                    )
                    .await?
            }
        };
        let rules = saved.rules().and_then(Result::ok).unwrap_or(save.rules);
        self.smart_answer(viewer, &saved, &rules).await
    }

    /// `deleteSmartPlaylist`: the owner or an admin.
    pub async fn delete_smart(&self, viewer: &Viewer, id: &str) -> Result<(), ManageError> {
        let playlist = self.smart_record(viewer, id).await?;
        self.parts
            .user_data
            .delete_playlist(&playlist.id, &viewer.user, viewer.admin)
            .await
            .map_err(ManageError::user_data)
    }
}
