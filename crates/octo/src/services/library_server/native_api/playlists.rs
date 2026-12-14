//! Native playlists: `/api/playlist` and `/api/playlist/{id}/tracks`. A track's id is its place
//! in the saved playlist (1 for the first), as Navidrome numbers `playlist_tracks`, so removing
//! and moving work on the saved order even while some of its songs are hidden from the caller.
//! Writes go through the same user-data calls, owner checks and playlist role as the Subsonic
//! playlist actions.

use std::collections::HashMap;

use axum::http::{Method, StatusCode, header};
use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value, json};

use super::super::LibraryServer;
use super::super::query::{LibraryScope, SongItem};
use super::catalog::{PRESENT_SONG, scope_sql, song_value, unique};
use super::{CHUNK, Call, Page, Reply, RowPlan, Viewer, flag, sort_of, user_data_reply, value, values};
use crate::services::accounts::Principal;
use crate::services::user_data::{ItemType, PlaylistRecord, UpdatePlaylistPatch};

/// Most albums, artists and discs one add names, Navidrome's `maxContainerIDs`.
const MAX_CONTAINERS: usize = 500;
const SMART_RULES_ELSEWHERE: &str =
    "Octo makes smart playlists in its own player and dashboard, so these rules can't be saved here.";
const NO_PICTURES: &str = "Octo doesn't take playlist pictures through this app yet.";

impl LibraryServer {
    pub(super) async fn native_playlists(&self, call: &Call<'_>) -> Reply {
        let method = call.method;
        match call.path {
            [_] if method == Method::GET => self.native_playlist_list(call).await,
            [_] if method == Method::POST => self.native_playlist_create(call).await,
            [_, id] if method == Method::GET => self.native_playlist_detail(call, id).await,
            [_, id] if method == Method::PUT => self.native_playlist_update(call, id).await,
            [_, id] if method == Method::DELETE => self.native_playlist_delete(call, id).await,
            [_, _, image] if image.eq_ignore_ascii_case("image") => {
                Reply::error(StatusCode::NOT_IMPLEMENTED, NO_PICTURES)
            }
            [_, id, tracks] if tracks.eq_ignore_ascii_case("tracks") => match *method {
                Method::GET => self.native_playlist_tracks(call, id, None).await,
                Method::POST => self.native_playlist_add(call, id).await,
                Method::DELETE => {
                    self.native_playlist_remove(call, id, values(call.params, "id"))
                        .await
                }
                _ => Reply::not_allowed(),
            },
            [_, id, tracks, place] if tracks.eq_ignore_ascii_case("tracks") => match *method {
                Method::GET => self.native_playlist_tracks(call, id, Some(place)).await,
                Method::PUT => self.native_playlist_move(call, id, place).await,
                Method::DELETE => self.native_playlist_remove(call, id, vec![place.clone()]).await,
                _ => Reply::not_allowed(),
            },
            [_] | [_, _] => Reply::not_allowed(),
            _ => Reply::not_found(),
        }
    }

    /// The playlist when the caller may read it: their own, a public one, or any for an admin.
    async fn readable_playlist(&self, call: &Call<'_>, id: &str) -> Result<PlaylistRecord, Reply> {
        match self.user_data.get_playlist(id).await {
            Ok(Some(record))
                if record.public || call.is_admin() || record.owner.eq_ignore_ascii_case(call.username()) =>
            {
                Ok(record)
            }
            Ok(_) => Err(Reply::not_found()),
            Err(error) => Err(user_data_reply(&error)),
        }
    }

    /// The Subsonic playlist role: making and changing playlists needs it.
    fn may_edit_playlists(call: &Call<'_>) -> Result<(), Reply> {
        if call.user.roles.playlist_role || call.is_admin() {
            Ok(())
        } else {
            Err(Reply::forbidden())
        }
    }

    async fn owner_ids(&self) -> HashMap<String, String> {
        self.accounts
            .list_users()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|user| (user.username.to_ascii_lowercase(), user.id))
            .collect()
    }

    /// A playlist in Navidrome's `model.Playlist` shape, counted over the caller's libraries.
    async fn playlist_value(
        &self,
        record: &PlaylistRecord,
        principal: &Principal,
        scope: &LibraryScope,
        owner_ids: &HashMap<String, String>,
    ) -> Value {
        let summary = if record.is_smart() {
            self.summarize_smart_playlist(record, principal, scope).await
        } else {
            self.summarize_manual_playlist(record, principal, scope).await
        };
        let (song_count, duration, rules, changed, from_file) = match summary {
            Ok(view) => (
                view.song_count,
                view.duration,
                view.smart_rules,
                view.changed,
                view.from_file,
            ),
            Err(_) => (0, 0, None, record.updated_utc.clone(), false),
        };
        let picture = self.playlist_picture(&record.id).await;
        let mut value = json!({
            "id": record.id,
            "name": record.name,
            "comment": record.comment,
            "duration": duration as f64,
            "size": 0,
            "songCount": song_count,
            "ownerName": record.owner,
            "ownerId": owner_ids.get(&record.owner.to_ascii_lowercase()).cloned().unwrap_or_default(),
            "public": record.public,
            "path": "",
            "sync": from_file,
            "rules": rules,
            "evaluatedAt": if record.is_smart() { json!(changed) } else { Value::Null },
            "uploadedImage": "",
            "createdAt": record.created_utc,
            "updatedAt": changed,
        });
        super::picture_fields(&mut value, &record.id, picture.as_ref());
        value
    }

    async fn native_playlist_list(&self, call: &Call<'_>) -> Reply {
        let mut records = match self.user_data.list_visible_playlists(call.username(), None).await {
            Ok(records) => records,
            Err(error) => return user_data_reply(&error),
        };
        let params = call.params;
        if let Some(text) = value(params, "q").map(str::to_lowercase) {
            records.retain(|record| record.name.to_lowercase().contains(&text));
        }
        if let Some(smart) = flag(params, "smart") {
            records.retain(|record| record.is_smart() == smart);
        }
        let ids = values(params, "id");
        if !ids.is_empty() {
            records.retain(|record| ids.contains(&record.id));
        }
        let owner_ids = self.owner_ids().await;
        let owners = values(params, "owner_id");
        if !owners.is_empty() {
            records.retain(|record| {
                owner_ids
                    .get(&record.owner.to_ascii_lowercase())
                    .is_some_and(|id| owners.contains(id))
            });
        }
        let scope = call.scope();
        let mut items = Vec::with_capacity(records.len());
        for record in &records {
            items.push(
                self.playlist_value(record, &call.principal, &scope, &owner_ids)
                    .await,
            );
        }
        let (sort, desc) = sort_of(params);
        let text_key = |item: &Value, key: &str| item[key].as_str().unwrap_or("").to_lowercase();
        let number_key = |item: &Value, key: &str| item[key].as_f64().unwrap_or(0.0);
        match sort.as_str() {
            "owner_name" => items.sort_by_key(|item| text_key(item, "ownerName")),
            "updated_at" => items.sort_by_key(|item| text_key(item, "updatedAt")),
            "created_at" => items.sort_by_key(|item| text_key(item, "createdAt")),
            "public" => items.sort_by_key(|item| item["public"].as_bool().unwrap_or(false)),
            "song_count" | "duration" => {
                let key = if sort == "duration" {
                    "duration"
                } else {
                    "songCount"
                };
                items.sort_by(|a, b| number_key(a, key).total_cmp(&number_key(b, key)));
            }
            _ => items.sort_by_key(|item| text_key(item, "name")),
        }
        if desc {
            items.reverse();
        }
        let total = items.len();
        Reply::list(Page::of(params).apply(items), total)
    }

    async fn native_playlist_detail(&self, call: &Call<'_>, id: &str) -> Reply {
        match self.readable_playlist(call, id).await {
            Ok(record) => Reply::json(
                self.playlist_value(&record, &call.principal, &call.scope(), &self.owner_ids().await)
                    .await,
            ),
            Err(reply) => reply,
        }
    }

    async fn native_playlist_create(&self, call: &Call<'_>) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        if !sent_json(call) {
            return Reply::error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Send the playlist as JSON.");
        }
        let Some(Value::Object(body)) = call.json_body() else {
            return Reply::error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid request payload");
        };
        if body.get("rules").is_some_and(|rules| !rules.is_null()) {
            return Reply::bad_request(SMART_RULES_ELSEWHERE);
        }
        let name = text(&body, "name").unwrap_or_default();
        if name.trim().is_empty() {
            return Reply::bad_request("A playlist needs a name.");
        }
        let comment = text(&body, "comment").unwrap_or_default();
        let public = body.get("public").and_then(Value::as_bool).unwrap_or(false);
        match self
            .user_data
            .create_manual_playlist(call.username(), name.trim(), &comment, public, Vec::new())
            .await
        {
            Ok(record) => Reply::json(json!({ "id": record.id })),
            Err(error) => user_data_reply(&error),
        }
    }

    async fn native_playlist_update(&self, call: &Call<'_>, id: &str) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        let Some(Value::Object(body)) = call.json_body() else {
            return Reply::error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid request payload");
        };
        let record = match self.readable_playlist(call, id).await {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        if let Some(rules) = body.get("rules").filter(|rules| !rules.is_null()) {
            let kept = super::super::smart_rules_of(&record);
            if kept.as_ref() != Some(rules) {
                return Reply::bad_request(SMART_RULES_ELSEWHERE);
            }
        }
        let patch = UpdatePlaylistPatch {
            name: text(&body, "name").filter(|name| !name.trim().is_empty()),
            comment: text(&body, "comment"),
            public: body.get("public").and_then(Value::as_bool),
            ..UpdatePlaylistPatch::default()
        };
        match self
            .user_data
            .update_playlist(id, call.username(), call.is_admin(), patch)
            .await
        {
            Ok(updated) => Reply::json(
                self.playlist_value(&updated, &call.principal, &call.scope(), &self.owner_ids().await)
                    .await,
            ),
            Err(error) => user_data_reply(&error),
        }
    }

    async fn native_playlist_delete(&self, call: &Call<'_>, id: &str) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        match self
            .user_data
            .delete_playlist(id, call.username(), call.is_admin())
            .await
        {
            Ok(()) => Reply::json(json!({})),
            Err(error) => user_data_reply(&error),
        }
    }

    /// Each entry of the playlist the caller can hear, with its place in the saved playlist and
    /// where its song is read from. Ids only: the songs are read as the rows are written.
    async fn track_refs(&self, viewer: &Viewer, record: &PlaylistRecord) -> Vec<(usize, TrackRef)> {
        if record.is_smart() {
            return match self
                .hydrate_playlist(record, &viewer.principal, &viewer.scope)
                .await
            {
                Ok((_, songs)) => songs
                    .into_iter()
                    .enumerate()
                    .map(|(i, song)| (i + 1, TrackRef::Library(song.id)))
                    .collect(),
                Err(_) => Vec::new(),
            };
        }
        let externals = self
            .user_data
            .get_external_tracks_by_ids(&record.song_ids)
            .await
            .unwrap_or_default();
        let lookups: Vec<String> = record
            .song_ids
            .iter()
            .filter_map(|id| match externals.get(id) {
                Some(external) => external.bound_song_id.clone(),
                None => Some(id.clone()),
            })
            .collect();
        let read_scope = if record.public {
            LibraryScope::All
        } else {
            viewer.scope.clone()
        };
        let live = self.live_song_ids(unique(lookups), &read_scope).await;
        let shows_outside = self.shows_outside();
        let mut out = Vec::with_capacity(record.song_ids.len());
        for (index, raw) in record.song_ids.iter().enumerate() {
            let lookup = match externals.get(raw) {
                Some(external) => match &external.bound_song_id {
                    Some(bound) => bound,
                    None => {
                        if shows_outside {
                            out.push((index + 1, TrackRef::Outside(raw.clone())));
                        }
                        continue;
                    }
                },
                None => raw,
            };
            if let Some(id) = live.get(lookup) {
                out.push((index + 1, TrackRef::Library(id.clone())));
            }
        }
        out
    }

    /// The songs of `entries`, in their order; an entry whose song has gone since reads as none.
    async fn track_songs(&self, viewer: &Viewer, entries: &[(usize, TrackRef)]) -> Vec<Option<SongItem>> {
        let library_ids: Vec<String> = entries
            .iter()
            .filter_map(|(_, entry)| match entry {
                TrackRef::Library(id) => Some(id.clone()),
                TrackRef::Outside(_) => None,
            })
            .collect();
        let outside_ids: Vec<String> = entries
            .iter()
            .filter_map(|(_, entry)| match entry {
                TrackRef::Outside(raw) => Some(raw.clone()),
                TrackRef::Library(_) => None,
            })
            .collect();
        let mut songs = match self.query_engine() {
            Some(query) if !library_ids.is_empty() => query
                .get_songs_by_ids(unique(library_ids), viewer.scope.clone())
                .await
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        self.enrich_songs(&viewer.principal, &mut songs).await;
        let by_id: HashMap<String, SongItem> =
            songs.into_iter().map(|song| (song.id.clone(), song)).collect();
        let (externals, pending) = if outside_ids.is_empty() {
            (HashMap::new(), HashMap::new())
        } else {
            (
                self.user_data
                    .get_external_tracks_by_ids(&outside_ids)
                    .await
                    .unwrap_or_default(),
                self.user_data
                    .list_pending_favorite_states(&viewer.username)
                    .await
                    .unwrap_or_default(),
            )
        };
        entries
            .iter()
            .map(|(_, entry)| match entry {
                TrackRef::Library(id) => by_id.get(id).cloned(),
                TrackRef::Outside(raw) => externals.get(raw).map(|external| {
                    let (starred, rating) = pending.get(&external.ext_id).cloned().unwrap_or((None, 0));
                    self.external_track_to_song_item(external, starred, rating)
                }),
            })
            .collect()
    }

    /// Playlist rows for `entries`: each song with its place as `id`, its own id as
    /// `mediaFileId`, and `playlistId`.
    pub(super) async fn track_chunk(
        &self,
        viewer: &Viewer,
        playlist: &str,
        entries: &[(usize, TrackRef)],
    ) -> Vec<Value> {
        let Some(library) = self.native_library() else {
            return Vec::new();
        };
        let songs = self.track_songs(viewer, entries).await;
        let extras = self
            .song_extras(
                &library,
                songs.iter().flatten().map(|song| song.id.clone()).collect(),
            )
            .await;
        let lookups = self.native_lookups(&library).await;
        entries
            .iter()
            .zip(songs)
            .filter_map(|((at, _), song)| {
                let song = song?;
                let mut item = song_value(&song, extras.get(&song.id), &lookups);
                item["id"] = json!(at.to_string());
                item["mediaFileId"] = json!(song.id);
                item["playlistId"] = json!(playlist);
                Some(item)
            })
            .collect()
    }

    /// `entries` in the order of `sort`, their songs read [`CHUNK`] at a time for the sort keys.
    async fn sorted_tracks(
        &self,
        viewer: &Viewer,
        entries: Vec<(usize, TrackRef)>,
        sort: &str,
    ) -> Vec<(usize, TrackRef)> {
        let mut keyed = Vec::with_capacity(entries.len());
        for chunk in entries.chunks(CHUNK) {
            let songs = self.track_songs(viewer, chunk).await;
            for (entry, song) in chunk.iter().zip(songs) {
                let key = song.map(|song| track_key(sort, &song)).unwrap_or_default();
                keyed.push((key, entry.clone()));
            }
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed.into_iter().map(|(_, entry)| entry).collect()
    }

    /// Live ids for song ids or ids a merge left, for the present songs `scope` sees.
    async fn live_song_ids(&self, ids: Vec<String>, scope: &LibraryScope) -> HashMap<String, String> {
        let (Some(store), Some(s_lib)) = (self.own_library.live_store(), scope_sql(scope, "s")) else {
            return HashMap::new();
        };
        if ids.is_empty() {
            return HashMap::new();
        }
        let list = SqlValue::Text(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string()));
        store
            .read(move |conn| {
                let sql = format!(
                    "WITH wanted(req) AS (SELECT value FROM json_each(?1))
                     SELECT w.req, s.id FROM wanted w
                     JOIN song s ON s.sk = COALESCE(
                         (SELECT sk FROM song WHERE id = w.req),
                         (SELECT sk FROM song_alias WHERE id = w.req))
                     WHERE {PRESENT_SONG} AND {s_lib}"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([&list], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default()
    }

    /// `GET /api/playlist/{id}/tracks` (or one track): the songs with their places, as
    /// `{id: place, mediaFileId, playlistId, ...song}`. Feishin asks for every track at once
    /// (`_end=-1`) and never pages, so that answer holds them all, written [`CHUNK`] at a time.
    async fn native_playlist_tracks(&self, call: &Call<'_>, id: &str, place: Option<&String>) -> Reply {
        let record = match self.readable_playlist(call, id).await {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        let mut viewer = call.viewer();
        if !record.is_smart() && record.public {
            viewer.scope = LibraryScope::All;
        }
        let mut entries = self.track_refs(&viewer, &record).await;
        if let Some(place) = place {
            let Ok(place) = place.parse::<usize>() else {
                return Reply::not_found();
            };
            entries.retain(|(at, _)| *at == place);
            return self
                .track_chunk(&viewer, &record.id, &entries)
                .await
                .into_iter()
                .next()
                .map_or_else(Reply::not_found, Reply::json);
        }
        let (sort, desc) = sort_of(call.params);
        if sorts_tracks(&sort) {
            entries = self.sorted_tracks(&viewer, entries, &sort).await;
        }
        if desc {
            entries.reverse();
        }
        let total = entries.len();
        let entries = Page::of(call.params).apply(entries);
        Reply::rows(
            viewer,
            RowPlan::Tracks {
                playlist: record.id,
                entries,
            },
            total,
        )
    }

    /// `POST /api/playlist/{id}/tracks` with `{ids, albumIds, artistIds, discs}`: the songs added
    /// at the end, in that order, as `{"added": n}`.
    async fn native_playlist_add(&self, call: &Call<'_>, id: &str) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        let Some(Value::Object(body)) = call.json_body() else {
            return Reply::bad_request("Invalid request payload");
        };
        let list = |key: &str| -> Vec<String> {
            body.get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let (songs, albums, artists) = (list("ids"), list("albumIds"), list("artistIds"));
        let discs: Vec<(String, i64)> = body
            .get("discs")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|disc| {
                        Some((
                            disc.get("albumId")?.as_str()?.to_string(),
                            disc.get("discNumber")?.as_i64()?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if albums.len() + artists.len() + discs.len() > MAX_CONTAINERS {
            return Reply::bad_request("Too many albums, artists and discs in one add.");
        }
        let scope = call.scope();
        let mut add = Vec::new();
        let query = self.query_engine();
        for song in songs {
            let resolved = match &query {
                Some(q) => q
                    .resolve_entity_id(song.clone(), Some(ItemType::Song))
                    .await
                    .ok()
                    .flatten()
                    .map_or(song, |(_, live)| live),
                None => song,
            };
            add.push(resolved);
        }
        if let Some(q) = &query {
            for album in albums {
                add.extend(
                    q.get_album_song_ids(album, scope.clone())
                        .await
                        .unwrap_or_default(),
                );
            }
            add.extend(self.artist_song_ids(&artists, &scope).await);
            for (album, disc) in discs {
                if let Ok(Some(detail)) = q.get_album(album, scope.clone()).await {
                    add.extend(
                        detail
                            .songs
                            .into_iter()
                            .filter(|song| song.disc_number == disc)
                            .map(|song| song.id),
                    );
                }
            }
        }
        let added = add.len();
        let patch = UpdatePlaylistPatch {
            add_song_ids: add,
            ..UpdatePlaylistPatch::default()
        };
        match self
            .user_data
            .update_playlist(id, call.username(), call.is_admin(), patch)
            .await
        {
            Ok(_) => Reply::json(json!({ "added": added })),
            Err(error) => user_data_reply(&error),
        }
    }

    /// The present songs `scope` sees that credit one of `artists`, album by album in track order.
    async fn artist_song_ids(&self, artists: &[String], scope: &LibraryScope) -> Vec<String> {
        let (Some(store), Some(s_lib)) = (self.own_library.live_store(), scope_sql(scope, "s")) else {
            return Vec::new();
        };
        if artists.is_empty() {
            return Vec::new();
        }
        let list = SqlValue::Text(serde_json::to_string(artists).unwrap_or_else(|_| "[]".to_string()));
        store
            .read(move |conn| {
                let sql = format!(
                    "SELECT s.id FROM song s
                     WHERE {PRESENT_SONG} AND {s_lib}
                       AND s.sk IN (SELECT sa.sk FROM song_artist sa JOIN artist ar ON ar.rk = sa.rk
                                    WHERE ar.id IN (SELECT value FROM json_each(?1))
                                      AND sa.role IN ('albumartist', 'artist'))
                     ORDER BY LOWER(COALESCE(NULLIF(s.order_album_name, ''), s.album)), s.album_fk,
                              s.disc_number, s.track_number, s.sk"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map([&list], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default()
    }

    /// `DELETE /api/playlist/{id}/tracks?id=<place>...` (or `/tracks/{place}`): the songs at those
    /// places of the saved playlist leave it, answered `{"id"}` for one and `{"ids"}` for more.
    async fn native_playlist_remove(&self, call: &Call<'_>, id: &str, places: Vec<String>) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        let record = match self.readable_playlist(call, id).await {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        let stored = record.song_ids.len();
        let indexes: Vec<usize> = places
            .iter()
            .filter_map(|place| place.parse::<usize>().ok())
            .filter(|place| (1..=stored).contains(place))
            .map(|place| place - 1)
            .collect();
        if places.len() == 1 && indexes.is_empty() {
            return Reply::not_found();
        }
        let patch = UpdatePlaylistPatch {
            remove_indexes: indexes,
            ..UpdatePlaylistPatch::default()
        };
        match self
            .user_data
            .update_playlist(id, call.username(), call.is_admin(), patch)
            .await
        {
            Ok(_) if places.len() == 1 => Reply::json(json!({ "id": places[0] })),
            Ok(_) => Reply::json(json!({ "ids": places })),
            Err(error) => user_data_reply(&error),
        }
    }

    /// `PUT /api/playlist/{id}/tracks/{place}` with `{"insert_before": "<place>"}`: the song at
    /// `place` moves to that place (held to the playlist), as Navidrome's `Reorder` moves it.
    async fn native_playlist_move(&self, call: &Call<'_>, id: &str, place: &str) -> Reply {
        if let Err(refused) = Self::may_edit_playlists(call) {
            return refused;
        }
        let Ok(from) = place.parse::<usize>() else {
            return Reply::bad_request("invalid id");
        };
        let Some(to) = call.json_body().and_then(|body| match body.get("insert_before") {
            Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
            Some(Value::Number(number)) => number.as_i64(),
            _ => None,
        }) else {
            return Reply::bad_request("insert_before must be a number");
        };
        let record = match self.readable_playlist(call, id).await {
            Ok(record) => record,
            Err(reply) => return reply,
        };
        if record.is_smart() {
            return user_data_reply(&crate::services::user_data::UserDataError::SmartPlaylistImmutable);
        }
        let mut songs = record.song_ids.clone();
        if from == 0 || from > songs.len() {
            return Reply::not_found();
        }
        let last = i64::try_from(songs.len()).unwrap_or(i64::MAX);
        let to = usize::try_from(to.clamp(1, last)).unwrap_or(1);
        let moving = songs.remove(from - 1);
        songs.insert(to - 1, moving);
        match self
            .user_data
            .replace_manual_playlist_tracks(id, call.username(), call.is_admin(), None, songs)
            .await
        {
            Ok(_) => Reply::json(json!({ "id": from.to_string() })),
            Err(error) => user_data_reply(&error),
        }
    }
}

/// Where one playlist entry the caller can hear reads its song from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::services::library_server) enum TrackRef {
    /// A library song, by its live id.
    Library(String),
    /// An outside song, by the id the playlist saved.
    Outside(String),
}

/// Two texts, then two numbers: what one playlist song sorts by.
type TrackKey = (String, String, i64, i64);

fn sorts_tracks(sort: &str) -> bool {
    matches!(
        sort,
        "title" | "artist" | "album_artist" | "album" | "duration" | "year" | "bpm" | "channels"
    )
}

fn track_key(sort: &str, song: &SongItem) -> TrackKey {
    let lower = |text: &str| text.to_lowercase();
    let none = String::new;
    match sort {
        "title" => (lower(&song.title), none(), 0, 0),
        "artist" => (lower(&song.artist), lower(&song.album), 0, 0),
        "album_artist" => (lower(&song.album_artist), lower(&song.album), 0, 0),
        "album" => (lower(&song.album), none(), song.disc_number, song.track),
        "duration" => (none(), none(), song.duration, 0),
        "year" => (none(), none(), song.year, 0),
        "bpm" => (none(), none(), song.bpm.unwrap_or(-1), 0),
        "channels" => (none(), none(), song.channel_count, 0),
        _ => Default::default(),
    }
}

fn text(body: &Map<String, Value>, key: &str) -> Option<String> {
    body.get(key).and_then(Value::as_str).map(str::to_string)
}

fn sent_json(call: &Call<'_>) -> bool {
    call.headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|kind| {
            kind.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
}
