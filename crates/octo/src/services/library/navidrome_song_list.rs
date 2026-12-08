//! Navidrome's own song list (`GET /api/song`, 1000 a page, as the admin), which names every
//! song's artist, title, album and tag lyrics in a few requests. A scan that would otherwise open
//! every file over a network mount (a few songs a second) reads this instead.

use std::collections::HashMap;
use std::path::{Component, PathBuf};

use octo_core::common::dotnet::is_blank;
use parking_lot::Mutex;
use reqwest::StatusCode;
use tracing::warn;

use octo_core::settings::SettingsStore;
use octo_store::Store;

use super::navidrome_song_walk::{PageFailure, WalkEnd, WalkFailure, WalkStep, read_page, walk};
use crate::services::family::audio_gate::ExplicitMark;
use crate::services::subsonic::NavidromeIdentityService;

/// One song as Navidrome's native song list has it, by the full path of its file.
#[derive(Debug, Clone, PartialEq)]
pub struct NavidromeSongEntry {
    pub full_path: String,
    pub album_id: Option<String>,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub album: Option<String>,
    pub lyrics: Option<String>,
    /// Navidrome's id for the song.
    pub id: Option<String>,
    /// The length in seconds, as Navidrome read it.
    pub duration: Option<f64>,
    /// What Navidrome read from the advisory tag: "e" (explicit), "c" (clean) or "".
    pub explicit_status: Option<String>,
    /// Navidrome no longer finds the file: it was moved or deleted and the scan could not
    /// match it to a file somewhere else.
    pub missing: bool,
}

impl NavidromeSongEntry {
    /// Whether Navidrome read lyrics from the song's tags (not a file beside it).
    pub fn has_tag_lyrics(&self) -> bool {
        self.lyrics
            .as_deref()
            .is_some_and(|lyrics| !is_blank(lyrics) && !matches!(lyrics.trim(), "[]" | "null"))
    }
}

/// Navidrome's song list as `list` read it.
#[derive(Debug, Clone, Default)]
pub struct SongList {
    /// Every song, keyed by full path (the same file can be named under the library path and the
    /// music root, so both are keys). After a failed walk, the songs of the pass that failed.
    pub songs: HashMap<String, NavidromeSongEntry>,
    /// Whether the walk proved it read every song.
    pub whole: bool,
    /// Whether Navidrome was asked at all: false with no identity, client, address or admin
    /// sign-in.
    pub asked: bool,
}

impl SongList {
    /// A list read whole.
    pub fn whole(songs: HashMap<String, NavidromeSongEntry>) -> Self {
        SongList {
            songs,
            whole: true,
            asked: true,
        }
    }

    /// No list: Navidrome could not be asked.
    pub fn not_asked() -> Self {
        SongList::default()
    }
}

/// Adds one song of the list to `songs`, under every full path its file goes by (the library
/// path and the music root).
fn add_song(songs: &mut HashMap<String, NavidromeSongEntry>, root: &str, song: &serde_json::Value) {
    let text = |name: &str| {
        song.get(name)
            .and_then(|value| value.as_str())
            .map(str::to_string)
    };
    let Some(path) = text("path").filter(|path| !path.is_empty()) else {
        return;
    };
    let relative = path
        .replace('\\', "/")
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let mut paths = Vec::new();
    for base in [text("libraryPath"), Some(root.to_string())]
        .into_iter()
        .flatten()
    {
        if !base.is_empty() {
            paths.push(full_path(&combine(&base, &relative)));
        }
    }
    // An older Navidrome reports the full path instead.
    if path.starts_with('/') {
        paths.push(full_path(&path));
    }
    for full in paths {
        songs.entry(full.clone()).or_insert_with(|| NavidromeSongEntry {
            full_path: full,
            album_id: text("albumId"),
            artist: text("artist"),
            title: text("title"),
            album: text("album"),
            lyrics: text("lyrics"),
            id: text("id"),
            duration: song.get("duration").and_then(serde_json::Value::as_f64),
            explicit_status: text("explicitStatus"),
            missing: song
                .get("missing")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        });
    }
}

/// Every song, keyed by full path (the same file can be named under the library path and the
/// music root, so both are keys), and whether the list is the whole library. A walk that failed
/// is logged and leaves the songs its failed pass read, with `whole` false: a caller that must
/// have every song uses the list only when `whole`.
pub async fn list(
    identity: Option<&NavidromeIdentityService>,
    http: Option<&reqwest::Client>,
    base_url: Option<&str>,
    root: &str,
) -> SongList {
    let mut songs: HashMap<String, NavidromeSongEntry> = HashMap::new();
    let (Some(identity), Some(http), Some(base_url)) =
        (identity, http, base_url.filter(|url| !is_blank(url)))
    else {
        return SongList::not_asked();
    };
    let walked = each_song(identity, http, base_url, |step| {
        match step {
            WalkStep::Restart => songs.clear(),
            WalkStep::Page(page) => {
                for song in &page {
                    add_song(&mut songs, root, song);
                }
            }
        }
        Ok(())
    })
    .await;
    match walked {
        Ok(None) => SongList {
            songs,
            whole: false,
            asked: false,
        },
        Ok(Some(_)) => SongList::whole(songs),
        Err((failure, _)) => {
            warn!(
                "Could not list Navidrome's songs, so each file is read instead where the whole list is needed: {failure}"
            );
            SongList {
                songs,
                whole: false,
                asked: true,
            }
        }
    }
}

/// [`list`] for the mode Octo runs in. Octo mode reads the song list from `library.db` (`own`, the
/// open store) and never asks the Navidrome address the settings may still hold: with no store open
/// the list is not asked. Navidrome mode asks Navidrome as before.
pub async fn list_for(
    settings: &SettingsStore,
    own: Option<Store>,
    identity: Option<&NavidromeIdentityService>,
    http: Option<&reqwest::Client>,
    root: &str,
) -> SongList {
    if settings.startup_mode().is_octo() {
        return match own {
            Some(store) => list_from_library(&store).await,
            None => SongList::not_asked(),
        };
    }
    let base_url = settings.current().subsonic.url.clone();
    list(identity, http, base_url.as_deref(), root).await
}

/// One present song of `library.db`, as the song list reads it.
struct LibraryRow {
    id: String,
    album_id: String,
    artist: String,
    title: String,
    album: String,
    lyrics: String,
    duration: f64,
    explicit_status: String,
    root: Vec<u8>,
    rel_path: Vec<u8>,
}

/// Every present song of `library.db`, keyed by the full path of its file. A read that fails is
/// logged and answers an empty list that is not whole.
pub async fn list_from_library(store: &Store) -> SongList {
    let read = store
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.album_id, s.artist, s.title, s.album, s.lyrics, s.duration,
                        s.explicit_status, l.root, s.rel_path
                 FROM song s
                 JOIN library l ON l.lib = s.lib
                 WHERE s.missing_since IS NULL
                   AND s.outside_root = 0
                   AND s.rel_path IS NOT NULL",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(LibraryRow {
                        id: row.get(0)?,
                        album_id: row.get(1)?,
                        artist: row.get(2)?,
                        title: row.get(3)?,
                        album: row.get(4)?,
                        lyrics: row.get(5)?,
                        duration: row.get(6)?,
                        explicit_status: row.get(7)?,
                        root: row.get(8)?,
                        rel_path: row.get(9)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await;
    let rows = match read {
        Ok(rows) => rows,
        Err(failure) => {
            warn!(
                "Could not list Octo's songs from library.db, so each file is read instead where the whole list is needed: {failure}"
            );
            return SongList {
                songs: HashMap::new(),
                whole: false,
                asked: true,
            };
        }
    };
    let some = |text: String| Some(text).filter(|text| !text.is_empty());
    let mut songs = HashMap::with_capacity(rows.len());
    for row in rows {
        if row.id.is_empty() {
            continue;
        }
        let relative = String::from_utf8_lossy(&row.rel_path)
            .replace('\\', "/")
            .trim_start_matches('/')
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>()
            .join("/");
        let root = String::from_utf8_lossy(&row.root).into_owned();
        let full = if root.is_empty() {
            full_path(&relative)
        } else {
            full_path(&combine(&root, &relative))
        };
        let explicit = match ExplicitMark::normalize_status(&row.explicit_status) {
            "explicit" => "e",
            "clean" => "c",
            _ => "",
        };
        songs.insert(
            full.clone(),
            NavidromeSongEntry {
                full_path: full,
                album_id: some(row.album_id),
                artist: some(row.artist),
                title: some(row.title),
                album: some(row.album),
                lyrics: some(row.lyrics),
                id: Some(row.id),
                duration: Some(row.duration),
                explicit_status: Some(explicit.to_string()),
                missing: false,
            },
        );
    }
    SongList::whole(songs)
}

/// Walks Navidrome's native song list (`GET /api/song`, 1000 a page, as the admin; see
/// `navidrome_song_walk`), handing each page's song JSON to `visit` and a `Restart` before
/// every pass after a failed one. One admin token serves the whole walk; a page Navidrome
/// refuses with 401 (the token's session ran out) is asked once more with a fresh sign-in,
/// which then serves the pages after it. `Ok(None)` only when there is no admin sign-in to ask
/// with; a page Navidrome refuses, an answer that is not a list or a list that cannot be proved
/// is `Err` with why, and whether any page was read.
pub async fn each_song(
    identity: &NavidromeIdentityService,
    http: &reqwest::Client,
    base_url: &str,
    visit: impl FnMut(WalkStep<serde_json::Value>) -> Result<(), String>,
) -> Result<Option<WalkEnd>, (WalkFailure, bool)> {
    let Some(jwt) = identity.ensure_admin_jwt().await.filter(|jwt| !jwt.is_empty()) else {
        return Ok(None);
    };
    let jwt = Mutex::new(jwt);
    let base = base_url.trim().trim_end_matches('/').to_string();
    let (jwt, base_ref) = (&jwt, base.as_str());
    let walked = walk(
        &identity.walk_memory(),
        &base,
        |start, end, sort| async move {
            let url = format!("{base_ref}/api/song?_start={start}&_end={end}&{}", sort.query());
            let used = jwt.lock().clone();
            let response = send_page(http, &url, &used).await?;
            if response.status() != StatusCode::UNAUTHORIZED {
                return read_page(response, start).await;
            }
            identity.invalidate_admin_jwt(&used);
            let Some(fresh) = identity
                .ensure_admin_jwt()
                .await
                .filter(|fresh| !fresh.is_empty() && *fresh != used)
            else {
                warn!("Navidrome refused Octo's admin token and no fresh one could be had");
                return Err(PageFailure::NoSignIn);
            };
            *jwt.lock() = fresh.clone();
            read_page(send_page(http, &url, &fresh).await?, start).await
        },
        visit,
    )
    .await?;
    Ok(Some(walked))
}

/// Asks for one page of the song list at `url` with the admin token `jwt`.
async fn send_page(http: &reqwest::Client, url: &str, jwt: &str) -> Result<reqwest::Response, PageFailure> {
    http.get(url)
        .header("X-Nd-Authorization", format!("Bearer {jwt}"))
        .send()
        .await
        .map_err(|e| PageFailure::Network(e.to_string()))
}

/// `relative` joined onto `base` with one separator; `base` alone when `relative` is empty.
pub(crate) fn combine(base: &str, relative: &str) -> String {
    if relative.is_empty() {
        base.to_string()
    } else if base.ends_with('/') {
        format!("{base}{relative}")
    } else {
        format!("{base}/{relative}")
    }
}

/// The full path: made absolute against the working folder, with `.`, `..` and doubled
/// separators taken out.
pub(crate) fn full_path(path: &str) -> String {
    let absolute = if path.starts_with('/') {
        PathBuf::from(path)
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut parts: Vec<String> = Vec::new();
    for component in absolute.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    let mut full = format!("/{}", parts.join("/"));
    if path.ends_with('/') && full.len() > 1 {
        full.push('/');
    }
    full
}

#[cfg(test)]
#[path = "octo_fixture.rs"]
pub(crate) mod octo_fixture;

#[cfg(test)]
#[path = "navidrome_song_list_tests.rs"]
mod tests;
