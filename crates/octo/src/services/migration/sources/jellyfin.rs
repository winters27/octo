//! Jellyfin and Emby over their web API, with an API key that sees every person.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::fetch::{ListRead, Paging, SourceServer, flag, number, page_size, text};
use super::{BundleBuilder, dates, media_server_sign_in, names_list, stars_of_ten, validate_remote_url};
use crate::services::migration::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourceItem, SourceKind, SourcePlaylist, SourceTrack,
};
use crate::services::migration::reader::MigrationError;

/// Emby knows `DateModified` and `ShareLevel`, Jellyfin `DateLastMediaAdded`. Each passes over the
/// other's.
const PLAYLIST_FIELDS: &str = "CanDelete,ShareLevel,Overview,DateCreated,DateModified,DateLastMediaAdded";

const PAGES: Paging = Paging {
    start_key: "StartIndex",
    size_key: "Limit",
    size: page_size(1000),
    items: "/Items",
    total: Some("/TotalRecordCount"),
};

struct Person {
    id: String,
    name: String,
    admin: bool,
}

struct Viewer {
    name: String,
    admin: bool,
    may_edit: bool,
}

struct SeenPlaylist {
    id: String,
    name: String,
    comment: Option<String>,
    viewers: Vec<Viewer>,
    reader: String,
    created_utc: Option<String>,
    changed_utc: Option<String>,
}

pub(super) async fn from_server(
    url: &str,
    token: &str,
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let token = token.trim();
    let source = kind.display_name();
    if token.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "Enter your {source} server URL and API key."
        )));
    }
    let server = SourceServer::new(base.clone(), vec![media_server_sign_in(kind, token)])?;
    let mut b = BundleBuilder::new(kind, format!("{source} ({base})"));
    let people = read_people(&server, source).await?;
    if people.is_empty() {
        b.warn(format!(
            "{source} listed no people, so favorites, plays and playlists can't be read."
        ));
    }
    b.bundle.source_users = people.iter().map(|person| person.name.clone()).collect();

    let mut songs: HashMap<String, usize> = HashMap::new();
    read_catalog(&server, source, &people, &mut b, &mut songs).await;
    read_albums(&server, source, &mut b).await;
    for person in &people {
        read_marks(&server, kind, person, &mut b, &mut songs).await;
    }
    read_playlists(&server, kind, &people, &mut b, &mut songs).await;

    let dateless = b
        .bundle
        .annotations
        .iter()
        .any(|a| a.starred && a.last_played_utc.is_none());
    if dateless {
        b.warn(format!(
            "{source} doesn't keep the day something became a favorite, so favorites line up by when they were last played."
        ));
    }
    Ok(b.finish())
}

async fn read_people(server: &SourceServer, source: &str) -> Result<Vec<Person>, MigrationError> {
    let answer = server
        .json("/Users", &[])
        .await
        .map_err(|e| MigrationError::InvalidInput(format!("Could not read who uses {source}: {e}.")))?;
    let Some(listed) = answer.as_array() else {
        return Err(MigrationError::InvalidInput(format!(
            "Could not read who uses {source}: it sent something Octo can't read."
        )));
    };
    Ok(listed
        .iter()
        .filter_map(|user| {
            Some(Person {
                id: text(user, "Id")?,
                name: text(user, "Name")?,
                admin: user
                    .get("Policy")
                    .is_some_and(|policy| flag(policy, "IsAdministrator")),
            })
        })
        .collect())
}

fn catalog_query(types: &str, fields: &str) -> Vec<(&'static str, String)> {
    vec![
        ("IncludeItemTypes", types.to_string()),
        ("Recursive", "true".to_string()),
        ("Fields", fields.to_string()),
    ]
}

/// Every song once. A key that can't see the whole library reads what each person sees instead.
async fn read_catalog(
    server: &SourceServer,
    source: &str,
    people: &[Person],
    b: &mut BundleBuilder,
    songs: &mut HashMap<String, usize>,
) {
    let query = catalog_query("Audio", "Path,ProviderIds,DateCreated");
    let read = server
        .list("/Items", &query, PAGES, &mut |item| {
            intern_song(b, songs, item);
        })
        .await;
    if read.read > 0 {
        if let Some(missing) = read.shortfall() {
            b.warn(format!(
                "The {source} song list is incomplete: {missing}. Scan again before importing."
            ));
        }
        return;
    }
    for person in people {
        let path = format!("/Users/{}/Items", person.id);
        let read = server
            .list(&path, &query, PAGES, &mut |item| {
                intern_song(b, songs, item);
            })
            .await;
        if let Some(missing) = read.shortfall() {
            b.warn(format!(
                "The songs {} sees in {source} are incomplete: {missing}. Scan again before importing.",
                person.name
            ));
        }
    }
}

fn intern_song(b: &mut BundleBuilder, songs: &mut HashMap<String, usize>, item: &Value) -> usize {
    let id = text(item, "Id");
    if let Some(&known) = id.as_ref().and_then(|id| songs.get(id)) {
        return known;
    }
    let idx = b.intern_track(SourceTrack {
        source_id: id.clone(),
        file_path: text(item, "Path"),
        mbz_recording_id: item
            .get("ProviderIds")
            .and_then(|ids| text(ids, "MusicBrainzRecording").or_else(|| text(ids, "MusicBrainzTrack"))),
        title: text(item, "Name").unwrap_or_default(),
        artist: item
            .pointer("/Artists/0")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| text(item, "AlbumArtist"))
            .unwrap_or_default(),
        album: text(item, "Album"),
        album_artist: text(item, "AlbumArtist"),
        duration_secs: number(item, "RunTimeTicks")
            .filter(|ticks| *ticks > 0)
            .and_then(|ticks| i32::try_from(ticks / 10_000_000).ok()),
        track_number: number(item, "IndexNumber").and_then(|n| i32::try_from(n).ok()),
        year: number(item, "ProductionYear").and_then(|y| i32::try_from(y).ok()),
        added_ms: created_ms(item),
        album_source_id: text(item, "AlbumId"),
        artist_source_id: item
            .pointer("/AlbumArtists/0")
            .and_then(|artist| text(artist, "Id")),
        ..Default::default()
    });
    if let Some(id) = id {
        songs.insert(id, idx);
    }
    idx
}

fn created_ms(item: &Value) -> Option<i64> {
    text(item, "DateCreated")
        .and_then(|raw| dates::parse(&raw))
        .map(|date| date.timestamp_millis())
}

async fn read_albums(server: &SourceServer, source: &str, b: &mut BundleBuilder) {
    let query = catalog_query("MusicAlbum", "DateCreated");
    let read = server
        .list("/Items", &query, PAGES, &mut |item| {
            if let Some(album) = album_or_artist(item) {
                b.bundle.items.push(album);
            }
        })
        .await;
    if let Some(missing) = read.shortfall() {
        b.warn(format!(
            "The days {source} added its albums are incomplete: {missing}."
        ));
    }
}

fn album_or_artist(item: &Value) -> Option<SourceItem> {
    let name = text(item, "Name")?;
    let kind = match text(item, "Type")?.as_str() {
        "MusicAlbum" => AnnotationKind::Album {
            title: name,
            album_artist: text(item, "AlbumArtist").unwrap_or_default(),
            year: number(item, "ProductionYear")
                .and_then(|y| i32::try_from(y).ok())
                .filter(|y| *y > 0),
        },
        "MusicArtist" => AnnotationKind::Artist { name },
        _ => return None,
    };
    Some(SourceItem {
        source_id: text(item, "Id")?,
        added_ms: created_ms(item),
        kind,
    })
}

/// One person's favorites, plays and high ratings. Emby leaves the play counts out of a list
/// unless they are asked for by name.
async fn read_marks(
    server: &SourceServer,
    kind: SourceKind,
    person: &Person,
    b: &mut BundleBuilder,
    songs: &mut HashMap<String, usize>,
) {
    let emby = kind == SourceKind::Emby;
    let fields = if emby {
        "Path,ProviderIds,DateCreated,UserDataPlayCount,UserDataLastPlayedDate"
    } else {
        "Path,ProviderIds,DateCreated"
    };
    let path = format!("/Users/{}/Items", person.id);
    let mut seen: HashSet<String> = HashSet::new();
    let mut filters = vec![
        ("IsFavorite", "Audio,MusicAlbum,MusicArtist", "favorites"),
        ("IsPlayed", "Audio", "played songs"),
    ];
    if !emby {
        filters.push(("Likes", "Audio,MusicAlbum,MusicArtist", "ratings"));
    }
    for (filter, types, what) in filters {
        let mut query = catalog_query(types, fields);
        query.push(("Filters", filter.to_string()));
        query.push(("EnableUserData", "true".to_string()));
        let read: ListRead = server
            .list(&path, &query, PAGES, &mut |item| {
                let Some(id) = text(item, "Id") else {
                    return;
                };
                if !seen.insert(id) {
                    return;
                }
                let Some(mark) = item.get("UserData").and_then(user_mark) else {
                    return;
                };
                let mark = SourceAnnotation {
                    username: Some(person.name.clone()),
                    ..mark
                };
                if text(item, "Type").as_deref() == Some("Audio") {
                    let track_idx = intern_song(b, songs, item);
                    b.bundle.annotations.push(SourceAnnotation { track_idx, ..mark });
                } else if let Some(found) = album_or_artist(item) {
                    b.mark_item(&found.source_id, found.kind, mark);
                }
            })
            .await;
        if let Some(missing) = read.shortfall() {
            b.warn(format!(
                "{}'s {what} are incomplete: {missing}. Scan again before importing.",
                person.name
            ));
        }
    }
}

fn user_mark(data: &Value) -> Option<SourceAnnotation> {
    let starred = flag(data, "IsFavorite");
    let play_count = number(data, "PlayCount").unwrap_or(0).max(0);
    let rating = stars_of_ten(data.get("Rating").and_then(Value::as_f64));
    let last_played_utc = kept_day(data, "LastPlayedDate");
    if !starred && play_count == 0 && rating == 0 && last_played_utc.is_none() {
        return None;
    }
    Some(SourceAnnotation {
        starred,
        starred_utc: last_played_utc.clone().filter(|_| starred),
        rating,
        play_count,
        last_played_utc,
        ..Default::default()
    })
}

async fn read_playlists(
    server: &SourceServer,
    kind: SourceKind,
    people: &[Person],
    b: &mut BundleBuilder,
    songs: &mut HashMap<String, usize>,
) {
    let source = kind.display_name();
    let owners_shown = server
        .json("/System/Info", &[])
        .await
        .ok()
        .and_then(|info| text(&info, "Version"))
        .is_some_and(|version| shows_owners(kind, &version));
    let mut lists: Vec<SeenPlaylist> = Vec::new();
    for person in people {
        let path = format!("/Users/{}/Items", person.id);
        let query = catalog_query("Playlist", PLAYLIST_FIELDS);
        let read = server
            .list(&path, &query, PAGES, &mut |item| {
                see_playlist(&mut lists, person, item);
            })
            .await;
        if let Some(failure) = read.stopped {
            b.warn(format!(
                "{}'s playlists in {source} couldn't all be read: {failure}.",
                person.name
            ));
        }
    }

    let mut unowned = Vec::new();
    let mut shared_with_some = Vec::new();
    let mut dateless = Vec::new();
    for list in lists {
        let owner = playlist_owner(&list.viewers, owners_shown);
        if owner.is_none() {
            unowned.push(list.name.clone());
        }
        let mut track_indices = Vec::new();
        let path = format!("/Playlists/{}/Items", list.id);
        let query = [("UserId", list.reader.clone())];
        let read = server
            .list(&path, &query, PAGES, &mut |item| {
                if text(item, "Type").as_deref() == Some("Audio") {
                    track_indices.push(intern_song(b, songs, item));
                }
            })
            .await;
        if let Some(missing) = read.shortfall() {
            b.warn(format!(
                "The playlist \"{}\" is incomplete: {missing}.",
                list.name
            ));
        }
        if track_indices.is_empty() && read.read > 0 {
            continue;
        }
        let everyone_sees_it = people.len() > 1 && list.viewers.len() == people.len();
        if list.viewers.len() > 1 && !everyone_sees_it {
            shared_with_some.push(list.name.clone());
        }
        if list.created_utc.is_none() && list.changed_utc.is_none() {
            dateless.push(list.name.clone());
        }
        b.bundle.playlists.push(SourcePlaylist {
            source_playlist_id: format!("jf-{}", list.id),
            visible_to: if owner.is_none() {
                list.viewers.into_iter().map(|viewer| viewer.name).collect()
            } else {
                Vec::new()
            },
            owner_username: owner,
            name: list.name,
            comment: list.comment.unwrap_or_else(|| format!("Imported from {source}")),
            public: everyone_sees_it,
            created_utc: list.created_utc,
            changed_utc: list.changed_utc,
            track_indices,
            ..Default::default()
        });
    }
    report_partly_shared(b, &shared_with_some);
    if !dateless.is_empty() {
        b.warn(format!(
            "{source} doesn't say when these playlists were made, so they show the day of this move: {}.",
            names_list(&dateless)
        ));
    }
    if !unowned.is_empty() {
        b.warn(format!(
            "{source} doesn't say who made these shared playlists, so each goes to the first person brought over who sees it: {}.",
            names_list(&unowned)
        ));
    }
}

/// Whether what each person may do with a playlist tells whose it is. Emby before 4.8 gives every
/// playlist to everyone, and Jellyfin from 12 on tells a key that everyone may delete all of them.
fn shows_owners(kind: SourceKind, version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
    let release = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    match kind {
        SourceKind::Emby => release >= (4, 8),
        _ => ((1, 0)..(12, 0)).contains(&release),
    }
}

/// Says which playlists lose the people they were shared with.
pub(super) fn report_partly_shared(b: &mut BundleBuilder, names: &[String]) {
    if !names.is_empty() {
        b.warn(format!(
            "These playlists were shared with some people only. Octo shares with everyone or nobody, so they arrive private: {}.",
            names_list(names)
        ));
    }
}

fn see_playlist(lists: &mut Vec<SeenPlaylist>, person: &Person, item: &Value) {
    let Some(id) = text(item, "Id") else {
        return;
    };
    let viewer = Viewer {
        name: person.name.clone(),
        admin: person.admin,
        may_edit: flag(
            item,
            if item.get("CanEditItems").is_some() {
                "CanEditItems"
            } else {
                "CanDelete"
            },
        ),
    };
    if let Some(known) = lists.iter_mut().find(|list| list.id == id) {
        if !known.viewers.iter().any(|seen| seen.name == viewer.name) {
            known.viewers.push(viewer);
        }
        return;
    }
    lists.push(SeenPlaylist {
        id,
        name: text(item, "Name").unwrap_or_else(|| "Playlist".to_string()),
        comment: text(item, "Overview"),
        viewers: vec![viewer],
        reader: person.id.clone(),
        created_utc: kept_day(item, "DateCreated"),
        changed_utc: kept_day(item, "DateModified").or_else(|| kept_day(item, "DateLastMediaAdded")),
    });
}

/// A day as Octo keeps it. Both programs write the year 1 for one they don't know.
fn kept_day(item: &Value, key: &str) -> Option<String> {
    text(item, key).and_then(|raw| dates::kept(&raw))
}

/// Whose a playlist is: the one person who sees it, or the one who may change it. An
/// administrator may change everyone's, so they own it only when nobody else may.
fn playlist_owner(viewers: &[Viewer], owners_shown: bool) -> Option<String> {
    if let [only] = viewers {
        return Some(only.name.clone());
    }
    if !owners_shown {
        return None;
    }
    let editors: Vec<&Viewer> = viewers.iter().filter(|viewer| viewer.may_edit).collect();
    let plain: Vec<&&Viewer> = editors.iter().filter(|viewer| !viewer.admin).collect();
    match (plain.as_slice(), editors.as_slice()) {
        ([one], _) => Some(one.name.clone()),
        ([], [one]) => Some(one.name.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{SourceKind, Viewer, playlist_owner, shows_owners};

    #[test]
    fn only_some_versions_show_whose_a_playlist_is() {
        assert!(shows_owners(SourceKind::Jellyfin, "10.10.7"));
        assert!(shows_owners(SourceKind::Jellyfin, "10.11.5"));
        assert!(!shows_owners(SourceKind::Jellyfin, "12.4.0"));
        assert!(!shows_owners(SourceKind::Emby, "4.7.14.0"));
        assert!(shows_owners(SourceKind::Emby, "4.8.10.0"));
        assert!(shows_owners(SourceKind::Emby, "4.10.3.0"));
    }

    fn viewer(name: &str, admin: bool, may_edit: bool) -> Viewer {
        Viewer {
            name: name.to_string(),
            admin,
            may_edit,
        }
    }

    #[test]
    fn a_shared_playlist_belongs_to_the_one_who_may_change_it() {
        let owners = [viewer("owner", true, true), viewer("anna", false, false)];
        let annas = [viewer("owner", true, true), viewer("anna", false, true)];
        assert_eq!(playlist_owner(&owners, true).as_deref(), Some("owner"));
        assert_eq!(playlist_owner(&annas, true).as_deref(), Some("anna"));
        assert_eq!(playlist_owner(&owners, false), None);
        assert_eq!(playlist_owner(&owners[..1], false).as_deref(), Some("owner"));
        let two_admins = [viewer("owner", true, true), viewer("carl", true, true)];
        assert_eq!(playlist_owner(&two_admins, true), None);
    }
}
