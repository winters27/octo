//! The native API's per-person surfaces: `/api/queue`, `/api/user`, `/api/radio` and
//! `/api/share`, over the same user data, accounts and checks as the Subsonic actions (a share is
//! made by the Subsonic `createShare` itself).

use axum::http::{Method, StatusCode};
use serde_json::{Map, Value, json};

use super::super::LibraryServer;
use super::super::response::{RenderedReply, WireFormat};
use super::{Call, Page, Reply, sort_of, user_data_reply, value, values};
use crate::services::accounts::UserSummary;
use crate::services::user_data::{InternetRadioRecord, PlayQueueRecord, ShareRecord};

/// Who a queue saved through this API was changed by, when the app names nothing.
const NATIVE_CLIENT: &str = "Navidrome API";
/// Navidrome's zero time, written for a queue never saved.
const ZERO_TIME: &str = "0001-01-01T00:00:00Z";
const USERS_IN_DASHBOARD: &str = "Octo manages people in its dashboard.";
const NO_PICTURES: &str = "Octo doesn't take radio pictures through this app yet.";

/// A Subsonic answer as a native one: its body when it is `ok`, else its error as an HTTP status.
fn subsonic_outcome(reply: &RenderedReply) -> Result<Value, Reply> {
    let parsed: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    let envelope = parsed.get("subsonic-response").cloned().unwrap_or(Value::Null);
    if envelope.get("status").and_then(Value::as_str) == Some("ok") {
        return Ok(envelope);
    }
    let code = envelope["error"]["code"].as_i64().unwrap_or(0);
    let message = envelope["error"]["message"]
        .as_str()
        .unwrap_or("Octo could not do that.");
    let status = match code {
        10 => StatusCode::BAD_REQUEST,
        40 | 41 | 44 => StatusCode::UNAUTHORIZED,
        50 => StatusCode::FORBIDDEN,
        70 => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Err(Reply::error(status, message))
}

fn pairs(items: &[(&str, String)]) -> Vec<(String, String)> {
    items.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect()
}

impl LibraryServer {
    pub(super) async fn native_queue(&self, call: &Call<'_>) -> Reply {
        if call.path.len() != 1 {
            return Reply::not_found();
        }
        match *call.method {
            Method::GET => self.native_queue_read(call).await,
            Method::POST => self.native_queue_write(call, true).await,
            Method::PUT => self.native_queue_write(call, false).await,
            Method::DELETE => self.native_queue_clear(call).await,
            _ => Reply::not_allowed(),
        }
    }

    /// `GET /api/queue`: Navidrome's `model.PlayQueue`, its songs the ones the caller can still
    /// hear and `current` moved with them, as the Subsonic `getPlayQueue` does.
    async fn native_queue_read(&self, call: &Call<'_>) -> Reply {
        let record = match self.user_data.get_play_queue(call.username()).await {
            Ok(record) => record,
            Err(error) => return user_data_reply(&error),
        };
        let Some(record) = record else {
            return Reply::json(json!({
                "id": "",
                "userId": "",
                "current": 0,
                "position": 0,
                "changedBy": "",
                "createdAt": ZERO_TIME,
                "updatedAt": ZERO_TIME,
            }));
        };
        let scope = call.scope();
        let library = self.native_library();
        let (songs, items) = match &library {
            Some(library) => {
                let songs = self
                    .get_songs_by_ids_for_play_queue(&library.query, &record.song_ids, &scope)
                    .await
                    .unwrap_or_default();
                let ids: Vec<String> = songs.iter().map(|song| song.id.clone()).collect();
                (
                    ids,
                    self.native_song_values(&call.principal, library, songs).await,
                )
            }
            None => (Vec::new(), Vec::new()),
        };
        let current_pos = match record.current_id.as_deref() {
            Some(id) => {
                if let Some(pos) = songs.iter().position(|song| song == id) {
                    Some(pos)
                } else if let Some(library) = &library {
                    self.get_song_for(&library.query, id, &scope)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|song| songs.iter().position(|s| *s == song.id))
                } else {
                    None
                }
            }
            None => None,
        };
        let current = current_pos
            .or_else(|| {
                record
                    .current_index
                    .and_then(|index| usize::try_from(index).ok())
                    .map(|index| index.min(songs.len().saturating_sub(1)))
            })
            .unwrap_or(0);
        Reply::json(json!({
            "id": call.user.id,
            "userId": call.user.id,
            "current": current,
            "position": record.position_ms,
            "changedBy": record.changed_by,
            "items": items,
            "createdAt": record.changed_utc,
            "updatedAt": record.changed_utc,
        }))
    }

    /// `POST /api/queue` (the whole queue) and `PUT /api/queue` (only the fields sent), with
    /// `{ids, current, position}`; `current` must be a place in the queue. Answered 204.
    async fn native_queue_write(&self, call: &Call<'_>, whole: bool) -> Reply {
        let body = match call.json_body() {
            Some(Value::Object(body)) => body,
            None if call.body.is_none_or(|body| body.is_empty()) => Map::new(),
            _ => return Reply::bad_request("Invalid request payload"),
        };
        let ids: Option<Vec<String>> = body.get("ids").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
        let current = body.get("current").and_then(Value::as_i64);
        let position = body.get("position").and_then(Value::as_i64);
        let saved = if whole {
            None
        } else {
            match self.user_data.get_play_queue(call.username()).await {
                Ok(saved) => saved,
                Err(error) => return user_data_reply(&error),
            }
        };
        let song_ids = ids
            .clone()
            .or_else(|| saved.as_ref().map(|queue| queue.song_ids.clone()))
            .unwrap_or_default();
        let current_index = match current {
            Some(index) => Some(index),
            None if whole => Some(0),
            None => saved.as_ref().and_then(|queue| queue.current_index),
        };
        if let Some(index) = current_index
            && (current.is_some() || ids.is_some())
            && !song_ids.is_empty()
            && !usize::try_from(index).is_ok_and(|i| i < song_ids.len())
        {
            return Reply::bad_request("current index out of bounds");
        }
        let current_id = current_index
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| song_ids.get(index).cloned());
        let position_ms = position
            .or_else(|| saved.as_ref().map(|queue| queue.position_ms))
            .unwrap_or(0)
            .max(0);
        let record = PlayQueueRecord {
            username: call.username().to_string(),
            current_id,
            current_index: current_index.filter(|_| !song_ids.is_empty()),
            position_ms,
            changed_by: value(call.params, "c").unwrap_or(NATIVE_CLIENT).to_string(),
            changed_utc: self.user_data.now_utc_str(),
            song_ids,
        };
        match self.user_data.save_play_queue(record).await {
            Ok(()) => Reply::no_content(),
            Err(error) => user_data_reply(&error),
        }
    }

    async fn native_queue_clear(&self, call: &Call<'_>) -> Reply {
        let record = PlayQueueRecord {
            username: call.username().to_string(),
            current_id: None,
            current_index: None,
            position_ms: 0,
            changed_by: value(call.params, "c").unwrap_or(NATIVE_CLIENT).to_string(),
            changed_utc: self.user_data.now_utc_str(),
            song_ids: Vec::new(),
        };
        match self.user_data.save_play_queue(record).await {
            Ok(()) => Reply::no_content(),
            Err(error) => user_data_reply(&error),
        }
    }

    /// `/api/user`: everyone for an admin, only themselves for anyone else (as Navidrome's user
    /// repository reads). Changes stay in Octo's dashboard.
    pub(super) async fn native_users(&self, call: &Call<'_>) -> Reply {
        if call.method != Method::GET {
            return Reply::error(StatusCode::METHOD_NOT_ALLOWED, USERS_IN_DASHBOARD);
        }
        let users = if call.is_admin() {
            self.accounts.list_users().await.unwrap_or_default()
        } else {
            self.accounts
                .get_user_by_username(call.username())
                .await
                .ok()
                .flatten()
                .into_iter()
                .collect()
        };
        match call.path {
            [_] => {
                let mut users = users;
                let ids = values(call.params, "id");
                if !ids.is_empty() {
                    users.retain(|user| ids.contains(&user.id));
                }
                if let Some(name) = value(call.params, "name").map(str::to_lowercase) {
                    users.retain(|user| {
                        user.username.to_lowercase().starts_with(&name)
                            || user.display_name.to_lowercase().starts_with(&name)
                    });
                }
                users.sort_by_key(|user| user.username.to_lowercase());
                if sort_of(call.params).1 {
                    users.reverse();
                }
                let total = users.len();
                Reply::list(
                    Page::of(call.params)
                        .apply(users)
                        .iter()
                        .map(user_value)
                        .collect(),
                    total,
                )
            }
            [_, id] => match users.iter().find(|user| user.id == *id) {
                Some(user) => Reply::json(user_value(user)),
                None if call.is_admin() => Reply::not_found(),
                None => Reply::forbidden(),
            },
            _ => Reply::not_found(),
        }
    }

    /// `/api/radio`: anyone reads the stations; an admin adds, changes and removes them, as the
    /// Subsonic station actions allow.
    pub(super) async fn native_radios(&self, call: &Call<'_>) -> Reply {
        if let [_, _, image] = call.path
            && image.eq_ignore_ascii_case("image")
        {
            return Reply::error(StatusCode::NOT_IMPLEMENTED, NO_PICTURES);
        }
        let read_all = || async {
            self.user_data
                .list_internet_radios()
                .await
                .map_err(|error| user_data_reply(&error))
        };
        match (call.path, call.method.clone()) {
            ([_], Method::GET) => {
                let mut stations = match read_all().await {
                    Ok(stations) => stations,
                    Err(reply) => return reply,
                };
                if let Some(name) = value(call.params, "name").map(str::to_lowercase) {
                    stations.retain(|station| station.name.to_lowercase().contains(&name));
                }
                stations.sort_by_key(|station| station.name.to_lowercase());
                if sort_of(call.params).1 {
                    stations.reverse();
                }
                let total = stations.len();
                Reply::list(
                    Page::of(call.params)
                        .apply(stations)
                        .iter()
                        .map(radio_value)
                        .collect(),
                    total,
                )
            }
            ([_, id], Method::GET) => match read_all().await {
                Ok(stations) => stations
                    .iter()
                    .find(|station| station.id == *id)
                    .map_or_else(Reply::not_found, |station| Reply::json(radio_value(station))),
                Err(reply) => reply,
            },
            ([_], Method::POST) => {
                if !call.is_admin() {
                    return Reply::forbidden();
                }
                let Some((name, stream, home)) = station_fields(call) else {
                    return Reply::bad_request("A station needs a name and a stream address.");
                };
                match self.user_data.create_internet_radio(&name, &stream, &home).await {
                    Ok(station) => Reply::json(json!({ "id": station.id })),
                    Err(error) => user_data_reply(&error),
                }
            }
            ([_, id], Method::PUT) => {
                if !call.is_admin() {
                    return Reply::forbidden();
                }
                let Some((name, stream, home)) = station_fields(call) else {
                    return Reply::bad_request("A station needs a name and a stream address.");
                };
                if let Err(error) = self
                    .user_data
                    .update_internet_radio(id, &name, &stream, &home)
                    .await
                {
                    return user_data_reply(&error);
                }
                match read_all().await {
                    Ok(stations) => stations
                        .iter()
                        .find(|station| station.id == *id)
                        .map_or_else(Reply::not_found, |station| Reply::json(radio_value(station))),
                    Err(reply) => reply,
                }
            }
            ([_, id], Method::DELETE) => {
                if !call.is_admin() {
                    return Reply::forbidden();
                }
                match self.user_data.delete_internet_radio(id).await {
                    Ok(()) => Reply::json(json!({})),
                    Err(error) => user_data_reply(&error),
                }
            }
            ([_] | [_, _], _) => Reply::not_allowed(),
            _ => Reply::not_found(),
        }
    }

    /// `/api/share`: `POST` makes a share through the Subsonic `createShare` (its share role,
    /// libraries and expansion of albums and playlists) and answers `{"id"}`; the caller's shares
    /// are listed, changed and removed as the Subsonic share actions allow.
    pub(super) async fn native_shares(&self, call: &Call<'_>) -> Reply {
        match (call.path, call.method.clone()) {
            ([_], Method::POST) => self.native_share_create(call).await,
            ([_], Method::GET) => match self.user_data.list_shares(call.username(), call.is_admin()).await {
                Ok(shares) => {
                    let total = shares.len();
                    Reply::list(
                        Page::of(call.params)
                            .apply(shares)
                            .iter()
                            .map(share_value)
                            .collect(),
                        total,
                    )
                }
                Err(error) => user_data_reply(&error),
            },
            ([_, id], Method::GET) => {
                match self.user_data.list_shares(call.username(), call.is_admin()).await {
                    Ok(shares) => shares
                        .iter()
                        .find(|share| share.id == *id)
                        .map_or_else(Reply::not_found, |share| Reply::json(share_value(share))),
                    Err(error) => user_data_reply(&error),
                }
            }
            ([_, id], Method::PUT) => {
                let body = call.json_body().unwrap_or(Value::Null);
                let description = body
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let expires = body
                    .get("expiresAt")
                    .map(|expires| expires.as_str().map(str::to_string));
                let downloadable = body.get("downloadable").and_then(Value::as_bool);
                match self
                    .user_data
                    .update_share(
                        id,
                        call.username(),
                        call.is_admin(),
                        description,
                        expires,
                        downloadable,
                    )
                    .await
                {
                    Ok(share) => Reply::json(share_value(&share)),
                    Err(error) => user_data_reply(&error),
                }
            }
            ([_, id], Method::DELETE) => {
                match self
                    .user_data
                    .delete_share(id, call.username(), call.is_admin())
                    .await
                {
                    Ok(()) => Reply::json(json!({})),
                    Err(error) => user_data_reply(&error),
                }
            }
            ([_] | [_, _], _) => Reply::not_allowed(),
            _ => Reply::not_found(),
        }
    }

    async fn native_share_create(&self, call: &Call<'_>) -> Reply {
        let Some(Value::Object(body)) = call.json_body() else {
            return Reply::error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid request payload");
        };
        let resources = body.get("resourceIds").and_then(Value::as_str).unwrap_or("");
        let mut params: Vec<(String, String)> = resources
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| ("id".to_string(), id.to_string()))
            .collect();
        params.extend(pairs(&[
            (
                "description",
                body.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ),
            (
                "downloadable",
                body.get("downloadable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    .to_string(),
            ),
        ]));
        if let Some(expires) = body.get("expires").and_then(Value::as_i64) {
            params.push(("expires".to_string(), expires.to_string()));
        }
        let scope = call.scope();
        let reply = self
            .handle_create_share(&call.principal, &scope, &params, call.headers, &WireFormat::Json)
            .await;
        match subsonic_outcome(&reply) {
            Ok(envelope) => match envelope["shares"]["share"][0]["id"].as_str() {
                Some(id) => Reply::json(json!({ "id": id })),
                None => Reply::not_found(),
            },
            Err(refused) => refused,
        }
    }
}

fn station_fields(call: &Call<'_>) -> Option<(String, String, String)> {
    let body = call.json_body()?;
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let (name, stream) = (text("name"), text("streamUrl"));
    if name.is_empty() || stream.is_empty() {
        return None;
    }
    Some((name, stream, text("homePageUrl")))
}

fn user_value(user: &UserSummary) -> Value {
    json!({
        "id": user.id,
        "userName": user.username,
        "name": if user.display_name.trim().is_empty() { &user.username } else { &user.display_name },
        "email": user.email,
        "isAdmin": user.is_admin,
        "lastLoginAt": user.last_login_utc,
        "lastAccessAt": user.last_login_utc,
        "createdAt": user.created_utc,
        "updatedAt": user.updated_utc,
    })
}

fn radio_value(station: &InternetRadioRecord) -> Value {
    let mut value = json!({
        "id": station.id,
        "name": station.name,
        "streamUrl": station.stream_url,
        "homePageUrl": station.homepage_url,
        "createdAt": station.created_utc,
        "updatedAt": station.updated_utc,
    });
    super::picture_fields(&mut value, &station.id, station.picture.as_ref());
    if station.picture.is_none() {
        value["imageAbsent"] = json!(true);
    }
    value
}

fn share_value(share: &ShareRecord) -> Value {
    json!({
        "id": share.id,
        "username": share.owner,
        "description": share.description,
        "downloadable": share.downloadable,
        "expiresAt": share.expires_utc,
        "visitCount": share.visit_count,
        "lastVisitedAt": share.last_visited_utc,
        "resourceType": "song",
        "resourceIds": share.entry_ids.join(","),
        "createdAt": share.created_utc,
        "updatedAt": share.updated_utc,
    })
}
