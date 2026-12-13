//! Any other server that speaks the Subsonic API (Airsonic, Gonic, Navidrome from outside and the
//! like), signed in as one person. It tells only what that person sees.

use std::collections::{HashMap, HashSet};

use futures::StreamExt;
use futures::stream;
use serde_json::Value;

use super::fetch::{ListRead, Paging, ReadFailure, SourceServer, flag, number, page_size, text};
use super::{BundleBuilder, counted, dates, names_list, subsonic_auth_params, validate_remote_url};
use crate::services::migration::model::{
    AnnotationKind, MigrationBundle, SourceAnnotation, SourceBookmark, SourceItem, SourceKind,
    SourcePlaylist, SourceQueue, SourceRadio, SourceTrack,
};
use crate::services::migration::reader::MigrationError;

/// Most albums opened at once while walking a library album by album.
const ALBUMS_AT_ONCE: usize = 6;
/// The API's codes for a wrong sign-in, a missing right and something that isn't there.
const REFUSED_CODES: [i64; 5] = [40, 41, 42, 44, 50];
const NOT_THERE: i64 = 70;

const SONG_PAGES: Paging = Paging {
    start_key: "songOffset",
    size_key: "songCount",
    size: page_size(500),
    items: "/searchResult3/song",
    total: None,
};

const ALBUM_PAGES: Paging = Paging {
    start_key: "offset",
    size_key: "size",
    size: page_size(500),
    items: "/albumList2/album",
    total: None,
};

/// The answer inside its envelope. These servers report a failure in an answer that looks fine
/// from outside.
fn opened(answer: Value) -> Result<Value, ReadFailure> {
    let Some(inner) = answer.get("subsonic-response") else {
        return Err(ReadFailure::new("it sent something Octo can't read"));
    };
    if inner.get("status").and_then(Value::as_str) != Some("failed") {
        return Ok(inner.clone());
    }
    let error = inner.get("error").cloned().unwrap_or_default();
    let code = number(&error, "code").unwrap_or(0);
    let status = if REFUSED_CODES.contains(&code) {
        Some(401)
    } else {
        (code == NOT_THERE).then_some(404)
    };
    Err(ReadFailure {
        status,
        words: text(&error, "message").map_or_else(
            || "it refused without saying why".to_string(),
            |words| words.trim_end_matches('.').to_string(),
        ),
    })
}

struct Session {
    server: SourceServer,
    auth: Vec<(String, String)>,
}

impl Session {
    async fn ask(&self, method: &str, extra: &[(&str, String)]) -> Result<Value, ReadFailure> {
        self.server
            .json(&format!("/rest/{method}.view"), &self.query(extra))
            .await
    }

    async fn list(
        &self,
        method: &str,
        extra: &[(&str, String)],
        paging: Paging,
        each: &mut (dyn FnMut(&Value) + Send),
    ) -> ListRead {
        self.server
            .list(&format!("/rest/{method}.view"), &self.query(extra), paging, each)
            .await
    }

    fn query<'a>(&'a self, extra: &[(&'a str, String)]) -> Vec<(&'a str, String)> {
        self.auth
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .chain(extra.iter().cloned())
            .collect()
    }
}

struct Album {
    id: String,
    name: String,
    songs: Option<i64>,
}

struct Reading {
    b: BundleBuilder,
    user: String,
    songs: HashMap<String, usize>,
    marked_items: HashSet<String>,
    songs_in_album: HashMap<String, i64>,
}

pub(super) async fn from_server(
    url: &str,
    user: &str,
    pass: &str,
) -> Result<MigrationBundle, MigrationError> {
    let base = validate_remote_url(url)?;
    let user = user.trim();
    if user.is_empty() || pass.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your OpenSubsonic server URL, username, and password.".to_string(),
        ));
    }
    let session = Session {
        server: SourceServer::new(base.clone(), Vec::new())?.opening(opened),
        auth: subsonic_auth_params(user, pass),
    };
    let plain_subsonic = match session.ask("ping", &[]).await {
        Ok(answer) => !flag(&answer, "openSubsonic"),
        Err(failure) if failure.not_offered() => false,
        Err(failure) => {
            return Err(MigrationError::InvalidInput(format!(
                "Could not sign in to {base}: {failure}."
            )));
        }
    };
    let mut reading = Reading {
        b: BundleBuilder::new(SourceKind::OpenSubsonic, format!("OpenSubsonic ({base})")),
        user: user.to_string(),
        songs: HashMap::new(),
        marked_items: HashSet::new(),
        songs_in_album: HashMap::new(),
    };
    reading.b.bundle.source_users.push(user.to_string());
    reading.starred(&session).await;
    reading.library(&session).await;
    reading.artist_ratings(&session).await;
    reading.playlists(&session).await;
    reading.bookmarks(&session).await;
    reading.queue(&session).await;
    reading.radios(&session).await;
    reading.shares(&session).await;
    if plain_subsonic {
        reading.b.warn(
            "This server doesn't say when songs were last played or how you rated albums and artists, and its play counts may add up everyone's plays.",
        );
    }
    Ok(reading.b.finish())
}

impl Reading {
    /// Says that a list is missing, unless the server has no such list at all.
    fn missed(&mut self, what: &str, failure: &ReadFailure) {
        if !failure.not_offered() {
            self.b.warn(format!("Your {what} couldn't be read: {failure}."));
        }
    }

    async fn starred(&mut self, session: &Session) {
        let answer = match session.ask("getStarred2", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("starred songs, albums and artists", &failure),
        };
        for song in under(&answer, "/starred2/song") {
            self.song(song);
        }
        for album in under(&answer, "/starred2/album") {
            self.item(album, album_kind(album));
        }
        for artist in under(&answer, "/starred2/artist") {
            self.item(artist, artist_kind(artist));
        }
    }

    /// Every song the person sees. Most servers list them all for an empty search; where one
    /// doesn't, the albums that came up short are opened one by one.
    async fn library(&mut self, session: &Session) {
        let everything = [
            ("query", String::new()),
            ("artistCount", "0".to_string()),
            ("albumCount", "0".to_string()),
        ];
        let songs = session
            .list("search3", &everything, SONG_PAGES, &mut |song| {
                self.song(song);
            })
            .await;

        let mut albums = Vec::new();
        let by_name = [("type", "alphabeticalByName".to_string())];
        let read = session
            .list("getAlbumList2", &by_name, ALBUM_PAGES, &mut |album| {
                albums.extend(self.album(album));
            })
            .await;
        if let Some(missing) = read.shortfall() {
            if read.stopped.as_ref().is_some_and(ReadFailure::not_offered) && songs.read > 0 {
                return;
            }
            self.b.warn(format!(
                "The list of albums is incomplete: {missing}. Songs outside it keep no rating, plays or added date. Scan again before importing."
            ));
        }

        let short: Vec<Album> = albums
            .into_iter()
            .filter(|album| {
                let seen = self.songs_in_album.get(&album.id).copied().unwrap_or(0);
                album.songs.map_or(seen == 0, |songs| seen < songs)
            })
            .collect();
        let mut answers = stream::iter(short)
            .map(|album| async move {
                let answer = session.ask("getAlbum", &[("id", album.id)]).await;
                (album.name, answer)
            })
            .buffered(ALBUMS_AT_ONCE);
        let mut unread = Vec::new();
        while let Some((name, answer)) = answers.next().await {
            match answer {
                Ok(answer) => under(&answer, "/album/song").iter().for_each(|song| {
                    self.song(song);
                }),
                Err(_) => unread.push(name),
            }
        }
        if !unread.is_empty() {
            self.b.warn(format!(
                "{} couldn't be read, so their songs may be missing: {}. Scan again before importing.",
                counted(unread.len(), "album", "albums"),
                names_list(&unread)
            ));
        }
    }

    async fn artist_ratings(&mut self, session: &Session) {
        let answer = match session.ask("getArtists", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("artist ratings", &failure),
        };
        for letter in under(&answer, "/artists/index") {
            for artist in under(letter, "/artist") {
                self.item(artist, artist_kind(artist));
            }
        }
    }

    async fn playlists(&mut self, session: &Session) {
        let answer = match session.ask("getPlaylists", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("playlists", &failure),
        };
        let mut from_others = Vec::new();
        for list in under(&answer, "/playlists/playlist") {
            let name = text(list, "name").unwrap_or_else(|| "Playlist".to_string());
            let Some(id) = text(list, "id") else {
                continue;
            };
            let opened = match session.ask("getPlaylist", &[("id", id.clone())]).await {
                Ok(opened) => opened,
                Err(failure) => {
                    self.b
                        .warn(format!("The playlist \"{name}\" couldn't be read: {failure}."));
                    continue;
                }
            };
            let mine =
                text(list, "owner").is_none_or(|owner| owner.to_lowercase() == self.user.to_lowercase());
            if !mine {
                from_others.push(name.clone());
            }
            let track_indices: Vec<usize> = under(&opened, "/playlist/entry")
                .iter()
                .map(|song| self.song(song))
                .collect();
            let told = number(list, "songCount").and_then(|count| usize::try_from(count).ok());
            if let Some(told) = told.filter(|told| *told > track_indices.len()) {
                self.b.warn(format!(
                    "The playlist \"{name}\" is incomplete: only {} of {told} songs could be read.",
                    track_indices.len()
                ));
            }
            self.b.bundle.playlists.push(SourcePlaylist {
                source_playlist_id: format!("os-{id}"),
                owner_username: Some(self.user.clone()),
                name,
                comment: text(list, "comment").unwrap_or_default(),
                public: mine && flag(list, "public"),
                created_utc: text(list, "created").and_then(|raw| dates::kept(&raw)),
                changed_utc: text(list, "changed").and_then(|raw| dates::kept(&raw)),
                track_indices,
                ..Default::default()
            });
        }
        if !from_others.is_empty() {
            self.b.warn(format!(
                "Other people shared these playlists with you, so you get your own copy of each: {}.",
                names_list(&from_others)
            ));
        }
    }

    async fn bookmarks(&mut self, session: &Session) {
        let answer = match session.ask("getBookmarks", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("bookmarks", &failure),
        };
        for mark in under(&answer, "/bookmarks/bookmark") {
            let Some(song) = mark.get("entry") else {
                continue;
            };
            let track_idx = self.song(song);
            self.b.bundle.bookmarks.push(SourceBookmark {
                username: Some(self.user.clone()),
                track_idx,
                position_ms: number(mark, "position").unwrap_or(0),
                comment: text(mark, "comment").unwrap_or_default(),
            });
        }
    }

    async fn queue(&mut self, session: &Session) {
        let answer = match session.ask("getPlayQueue", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("play queue", &failure),
        };
        let songs = under(&answer, "/playQueue/entry");
        if songs.is_empty() {
            return;
        }
        let queue = answer.get("playQueue").cloned().unwrap_or_default();
        let playing = text(&queue, "current");
        let current = playing.and_then(|id| {
            songs
                .iter()
                .position(|song| text(song, "id").as_ref() == Some(&id))
        });
        let track_indices = songs.iter().map(|song| self.song(song)).collect();
        self.b.bundle.queues.push(SourceQueue {
            username: Some(self.user.clone()),
            track_indices,
            current,
            position_ms: number(&queue, "position").unwrap_or(0),
        });
    }

    async fn radios(&mut self, session: &Session) {
        let answer = match session.ask("getInternetRadioStations", &[]).await {
            Ok(answer) => answer,
            Err(failure) => return self.missed("internet radio stations", &failure),
        };
        for station in under(&answer, "/internetRadioStations/internetRadioStation") {
            if let (Some(name), Some(stream_url)) = (text(station, "name"), text(station, "streamUrl")) {
                self.b.bundle.radios.push(SourceRadio {
                    name,
                    stream_url,
                    homepage_url: text(station, "homePageUrl").unwrap_or_default(),
                });
            }
        }
    }

    /// A share is a link at the old server's address, so it can't be brought over.
    async fn shares(&mut self, session: &Session) {
        let Ok(answer) = session.ask("getShares", &[]).await else {
            return;
        };
        let shares = under(&answer, "/shares/share").len();
        if shares > 0 {
            self.b.warn(format!(
                "Share links lead to the old server's address, so {} can't be brought over. Share those songs again from Octo.",
                counted(shares, "share link", "share links")
            ));
        }
    }

    /// The song's place in the bundle, with its mark the first time it is seen.
    fn song(&mut self, song: &Value) -> usize {
        let id = text(song, "id");
        if let Some(&known) = id.as_ref().and_then(|id| self.songs.get(id)) {
            return known;
        }
        let album_source_id = text(song, "albumId");
        if let Some(album) = album_source_id.clone() {
            *self.songs_in_album.entry(album).or_default() += 1;
        }
        let track_idx = self.b.intern_track(SourceTrack {
            source_id: id.clone(),
            file_path: text(song, "path"),
            isrc: song
                .pointer("/isrc/0")
                .and_then(Value::as_str)
                .map(str::to_string),
            mbz_recording_id: text(song, "musicBrainzId"),
            title: text(song, "title").unwrap_or_default(),
            artist: text(song, "artist").unwrap_or_default(),
            album: text(song, "album"),
            album_artist: text(song, "displayAlbumArtist"),
            duration_secs: number(song, "duration").and_then(|d| i32::try_from(d).ok()),
            track_number: number(song, "track").and_then(|n| i32::try_from(n).ok()),
            year: number(song, "year").and_then(|y| i32::try_from(y).ok()),
            added_ms: created_ms(song),
            album_source_id,
            artist_source_id: text(song, "artistId"),
            ..Default::default()
        });
        if let Some(id) = id {
            self.songs.insert(id, track_idx);
        }
        let mark = self.mark(song);
        if mark.starred || mark.rating > 0 || mark.play_count > 0 || mark.last_played_utc.is_some() {
            self.b
                .bundle
                .annotations
                .push(SourceAnnotation { track_idx, ..mark });
        }
        track_idx
    }

    fn mark(&self, item: &Value) -> SourceAnnotation {
        let starred = text(item, "starred");
        SourceAnnotation {
            username: Some(self.user.clone()),
            starred: starred.is_some(),
            starred_utc: starred.and_then(|raw| dates::kept(&raw)),
            rating: number(item, "userRating").map_or(0, |rating| rating.clamp(0, 5) as i32),
            play_count: number(item, "playCount").unwrap_or(0).max(0),
            last_played_utc: text(item, "played").and_then(|raw| dates::kept(&raw)),
            ..Default::default()
        }
    }

    /// Carries an album's or artist's star and rating, once however many lists name it.
    fn item(&mut self, item: &Value, kind: Option<AnnotationKind>) {
        let (Some(id), Some(kind)) = (text(item, "id"), kind) else {
            return;
        };
        let slot = match &kind {
            AnnotationKind::Artist { .. } => format!("artist {id}"),
            _ => format!("album {id}"),
        };
        if self.marked_items.insert(slot) {
            let mark = self.mark(item);
            self.b.mark_item(&id, kind, mark);
        }
    }

    fn album(&mut self, album: &Value) -> Option<Album> {
        let kind = album_kind(album)?;
        let id = text(album, "id")?;
        self.item(album, Some(kind.clone()));
        self.b.bundle.items.push(SourceItem {
            source_id: id.clone(),
            kind,
            added_ms: created_ms(album),
        });
        Some(Album {
            id,
            name: album_name(album)?,
            songs: number(album, "songCount"),
        })
    }
}

fn under<'a>(answer: &'a Value, pointer: &str) -> &'a [Value] {
    answer
        .pointer(pointer)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn created_ms(item: &Value) -> Option<i64> {
    text(item, "created")
        .and_then(|raw| dates::parse(&raw))
        .map(|date| date.timestamp_millis())
}

fn album_name(album: &Value) -> Option<String> {
    ["name", "title", "album"].iter().find_map(|key| text(album, key))
}

fn album_kind(album: &Value) -> Option<AnnotationKind> {
    Some(AnnotationKind::Album {
        title: album_name(album)?,
        album_artist: text(album, "artist").unwrap_or_default(),
        year: number(album, "year")
            .filter(|year| *year > 0)
            .and_then(|year| i32::try_from(year).ok()),
    })
}

fn artist_kind(artist: &Value) -> Option<AnnotationKind> {
    text(artist, "name").map(|name| AnnotationKind::Artist { name })
}
