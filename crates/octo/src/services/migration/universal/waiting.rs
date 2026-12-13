//! What a move leaves waiting under the source's own ids: the days music was added, and stars of
//! albums and artists Octo doesn't have yet.

use sha2::{Digest as _, Sha256};

use super::super::binder::reconcile_pending_source_aliases;
use super::super::model::{AnnotationKind, SourceItem};
use super::super::normalizer::normalize_file_path;
use super::super::reader::MigrationError;
use super::carry::{Carrier, item_type};
use super::plays::SongPlaces;
use super::{import_key_for_source_track, library_index, match_item_stars};
use crate::services::user_data::{ItemType, PendingSourceAliasRecord, StagedSourceDates};

impl Carrier<'_> {
    /// Gives songs and albums the day the source added them, and binds what already can be.
    /// Music that isn't in the library keeps its day only while Octo hasn't read the library
    /// yet, so a song that comes later counts as new.
    pub async fn settle(&mut self) {
        if let Err(e) = self.try_settle().await {
            self.fail("added_dates", "batch", "The days your music was added", e);
        }
    }

    async fn try_settle(&mut self) -> Result<(), MigrationError> {
        let places = self.places().await;
        let albums: Vec<&SourceItem> = self
            .bundle
            .items
            .iter()
            .filter(|item| item.added_ms.is_some() && item_type(&item.kind) == ItemType::Album)
            .collect();
        let albums_here = self.albums_here(&albums, &places).await?;
        let unread = self.matched.is_empty() && library_index(self.state, None).await?.is_empty();
        let mut aliases = Vec::new();
        let mut dates = Vec::new();
        let mut stage = |alias: PendingSourceAliasRecord, here: Option<String>, added_ms: i64| {
            if here.is_none() && !unread {
                return;
            }
            dates.push(StagedSourceDates {
                source_kind: alias.source_kind.clone(),
                item_type: alias.item_type,
                source_id: alias.source_id.clone(),
                added_ms: Some(added_ms),
                birth_ms: None,
            });
            aliases.push(PendingSourceAliasRecord {
                bound_utc: here.as_ref().map(|_| alias.created_utc.clone()),
                bound_id: here,
                ..alias
            });
        };
        for (idx, track) in self.bundle.tracks.iter().enumerate() {
            if let (Some(added_ms), Some(source_id)) = (track.added_ms, track.source_id.as_deref()) {
                let path = track.file_path.as_deref();
                let alias = PendingSourceAliasRecord {
                    rel_path: path.map(normalize_file_path).unwrap_or_default(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: track.album.clone().unwrap_or_default(),
                    duration_secs: track.duration_secs,
                    ..self.alias(ItemType::Song, source_id, 1)
                };
                stage(alias, self.matched.get(&idx).cloned(), added_ms);
            }
        }
        for (item, here) in albums.into_iter().zip(albums_here) {
            if let Some(added_ms) = item.added_ms {
                stage(
                    self.item_alias(&item.kind, Some(&item.source_id), 1),
                    here,
                    added_ms,
                );
            }
        }
        let user_data = &self.state.user_data;
        let failed = |e: crate::services::user_data::UserDataError| MigrationError::Failed(e.to_string());
        user_data
            .upsert_pending_source_aliases(&aliases)
            .await
            .map_err(failed)?;
        user_data.stage_source_dates(&dates).await.map_err(failed)?;
        let bound =
            reconcile_pending_source_aliases(&self.state.own_library, &self.state.accounts, user_data)
                .await?;
        self.counts.songs_dated = bound.songs_dated;
        self.counts.albums_dated = bound.albums_dated;
        Ok(())
    }

    /// Octo's album for each of the source's: the one its songs are in, or the one of its name
    /// when the source doesn't tell which songs an album holds.
    async fn albums_here(
        &self,
        albums: &[&SourceItem],
        places: &SongPlaces,
    ) -> Result<Vec<Option<String>>, MigrationError> {
        let by_songs = self.items_by_songs(places);
        let mut here: Vec<Option<String>> = albums
            .iter()
            .map(|item| by_songs.get(&(ItemType::Album, item.source_id.as_str())))
            .map(|id| id.map(|id| (*id).to_string()))
            .collect();
        let Some(store) = self.state.own_library.live_store() else {
            return Ok(here);
        };
        let kinds: Vec<AnnotationKind> = albums.iter().map(|item| item.kind.clone()).collect();
        let by_name = store
            .read(move |conn| match_item_stars(conn, &kinds, None))
            .await
            .map_err(|e| MigrationError::Failed(e.to_string()))?;
        for (here, named) in here.iter_mut().zip(by_name) {
            if here.is_none() {
                *here = named.into_iter().next();
            }
        }
        Ok(here)
    }

    /// The record an id of the source waits under. Two servers of one kind number their items
    /// alike, so the id carries which server it is from.
    fn alias(&self, item_type: ItemType, source_id: &str, library_id: i64) -> PendingSourceAliasRecord {
        let kind = self.bundle.source_kind.id();
        let server = hex::encode(&Sha256::digest(self.bundle.source_label.as_bytes())[..6]);
        PendingSourceAliasRecord {
            source_kind: kind.to_string(),
            item_type,
            source_id: format!("{kind}:{server}:{source_id}"),
            library_id,
            rel_path: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_secs: None,
            bound_id: None,
            bound_utc: None,
            created_utc: self.started_utc.clone(),
        }
    }

    /// What a source song is known by in every run: a server's own id for it, or its words from an
    /// export, which numbers its songs anew each time if at all.
    pub fn song_key(&self, track_idx: usize) -> String {
        let track = &self.bundle.tracks[track_idx];
        let keeps_ids = self.bundle.source_kind.descriptor().is_server;
        match track
            .source_id
            .as_deref()
            .filter(|id| keeps_ids && !id.is_empty())
        {
            Some(id) => self.alias(ItemType::Song, id, 1).source_id,
            None => import_key_for_source_track(track),
        }
    }

    pub fn item_alias(
        &self,
        kind: &AnnotationKind,
        source_id: Option<&str>,
        library_id: i64,
    ) -> PendingSourceAliasRecord {
        let (title, artist) = match kind {
            AnnotationKind::Artist { name } => (String::new(), name.clone()),
            AnnotationKind::Album {
                title, album_artist, ..
            } => (title.clone(), album_artist.clone()),
            AnnotationKind::Song => Default::default(),
        };
        let named = format!("{artist} - {title}");
        let source_id = source_id.filter(|id| !id.is_empty()).unwrap_or(&named);
        PendingSourceAliasRecord {
            album: title.clone(),
            title,
            artist,
            ..self.alias(item_type(kind), source_id, library_id)
        }
    }
}
