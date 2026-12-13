//! Listening history: ListenBrainz over its web API and as an export, and Last.fm as files.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::fetch::{Paging, SourceServer, number, page_size, text};
use super::streaming::report_unread;
use super::{BundleBuilder, counted, dates, expand_zip_files, parse_csv_records};
use crate::services::imports::ImportFileReader;
use crate::services::migration::model::{
    MigrationBundle, SourceAnnotation, SourceKind, SourcePlayEvent, SourceTrack,
};
use crate::services::migration::reader::MigrationError;
use crate::services::user_data::format_utc;
use crate::services::user_data::utc::later_utc;

pub(super) const LISTENBRAINZ_API: &str = "https://api.listenbrainz.org";
/// The most ListenBrainz sends in one answer.
const LISTENS_PER_PAGE: usize = page_size(1000);
const MAX_LIVE_LISTENS: usize = 100_000;

const LOVED_PAGES: Paging = Paging {
    start_key: "offset",
    size_key: "count",
    size: page_size(1000),
    items: "/feedback",
    total: Some("/total_count"),
};

/// The song a ListenBrainz listen or loved song names, or `None` when it names none.
fn listenbrainz_song(entry: &Value) -> Option<SourceTrack> {
    let song = entry.get("track_metadata")?;
    let id = |pointer: &str| song.pointer(pointer).and_then(Value::as_str).map(str::to_string);
    Some(SourceTrack {
        title: text(song, "track_name")?,
        artist: text(song, "artist_name")?,
        album: text(song, "release_name"),
        mbz_recording_id: id("/additional_info/recording_mbid")
            .or_else(|| id("/mbid_mapping/recording_mbid"))
            .or_else(|| text(entry, "recording_mbid")),
        isrc: id("/additional_info/isrc"),
        ..Default::default()
    })
}

fn loved(username: Option<&str>, track_idx: usize, entry: &Value) -> SourceAnnotation {
    SourceAnnotation {
        username: username.map(str::to_string),
        track_idx,
        starred: true,
        starred_utc: number(entry, "created")
            .and_then(dates::from_epoch)
            .map(format_utc),
        ..Default::default()
    }
}

pub(super) async fn extract_listenbrainz_live(
    username: &str,
    api: &str,
) -> Result<MigrationBundle, MigrationError> {
    let user = username.trim();
    if user.is_empty() {
        return Err(MigrationError::InvalidInput(
            "Enter your ListenBrainz username or drop a ListenBrainz export ZIP/JSON.".to_string(),
        ));
    }
    let server = SourceServer::new(api.to_string(), Vec::new())?;
    let encoded = percent_encoding::utf8_percent_encode(user, percent_encoding::NON_ALPHANUMERIC);
    let mut b = BundleBuilder::new(SourceKind::ListenBrainz, format!("ListenBrainz ({user})"));
    b.bundle.source_users.push(user.to_string());

    read_live_listens(&server, &format!("/1/user/{encoded}"), user, &mut b).await?;

    let path = format!("/1/feedback/user/{encoded}/get-feedback");
    let query = [("score", "1".to_string()), ("metadata", "true".to_string())];
    let mut nameless = 0usize;
    let read = server
        .list(&path, &query, LOVED_PAGES, &mut |entry| {
            if let Some(song) = listenbrainz_song(entry) {
                let idx = b.intern_track(song);
                b.bundle.annotations.push(loved(Some(user), idx, entry));
            } else {
                nameless += 1;
            }
        })
        .await;
    if let Some(missing) = read.shortfall() {
        b.warn(format!(
            "Your loved songs in ListenBrainz are incomplete: {missing}."
        ));
    }
    report_nameless(&mut b, nameless);
    Ok(b.finish())
}

/// Reads listens from the newest back. A page starts at the second the one before it ended in,
/// so listens of the same second are never lost between two pages.
async fn read_live_listens(
    server: &SourceServer,
    user_path: &str,
    user: &str,
    b: &mut BundleBuilder,
) -> Result<(), MigrationError> {
    let total = server
        .json(&format!("{user_path}/listen-count"), &[])
        .await
        .map_err(|e| MigrationError::InvalidInput(format!("Could not read {user} from ListenBrainz: {e}.")))?
        .pointer("/payload/count")
        .and_then(Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(0);
    let mut seen: HashSet<(i64, String)> = HashSet::new();
    let mut before: Option<i64> = None;
    let mut stopped = None;
    while seen.len() < MAX_LIVE_LISTENS {
        let mut query = vec![("count", LISTENS_PER_PAGE.to_string())];
        query.extend(before.map(|second| ("max_ts", (second + 1).to_string())));
        let answer = match server.json(&format!("{user_path}/listens"), &query).await {
            Ok(answer) => answer,
            Err(failure) => {
                stopped = Some(failure);
                break;
            }
        };
        let listens = answer
            .pointer("/payload/listens")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let known = seen.len();
        for listen in listens {
            let second = number(listen, "listened_at").unwrap_or(0);
            before = Some(before.map_or(second, |oldest| oldest.min(second)));
            let id = text(listen, "recording_msid").unwrap_or_default();
            if seen.insert((second, id)) {
                add_listen(listen, Some(user), b);
            }
        }
        if seen.len() == known {
            break;
        }
    }
    let read = seen.len();
    if let Some(failure) = stopped {
        b.warn(format!(
            "Only {read} of {total} ListenBrainz listens could be read ({failure}). Scan again, or drop your ListenBrainz export ZIP."
        ));
    } else if read >= MAX_LIVE_LISTENS && read < total {
        b.warn(format!(
            "These are your latest {read} of {total} ListenBrainz listens. To bring all of them, drop your ListenBrainz export ZIP instead."
        ));
    }
    Ok(())
}

/// Adds one listen. Answers the song's place, or `None` when the listen names no song.
fn add_listen(listen: &Value, username: Option<&str>, b: &mut BundleBuilder) -> Option<usize> {
    let idx = b.intern_track(listenbrainz_song(listen)?);
    if let Some(played) = number(listen, "listened_at").and_then(dates::from_epoch) {
        b.bundle.play_events.push(SourcePlayEvent {
            username: username.map(str::to_string),
            track_idx: idx,
            played_utc: format_utc(played),
        });
    }
    Some(idx)
}

fn report_nameless(b: &mut BundleBuilder, nameless: usize) {
    if nameless > 0 {
        b.warn(format!(
            "ListenBrainz gives no title for {}, so {} left out.",
            counted(nameless, "loved song", "loved songs"),
            if nameless == 1 { "it is" } else { "they are" }
        ));
    }
}

/// A ListenBrainz export. Its loved songs carry only ids, so the listens tell their names.
#[derive(Default)]
struct ListenBrainzExport {
    songs: HashMap<String, usize>,
    loved: Vec<Value>,
    broken_lines: usize,
}

impl ListenBrainzExport {
    fn entry(&mut self, entry: Value, b: &mut BundleBuilder) {
        if entry.get("score").is_some() && entry.get("listened_at").is_none() {
            if number(&entry, "score") == Some(1) {
                self.loved.push(entry);
            }
            return;
        }
        let Some(idx) = add_listen(&entry, None, b) else {
            return;
        };
        let recording = b.bundle.tracks[idx].mbz_recording_id.clone();
        for id in [text(&entry, "recording_msid"), recording].into_iter().flatten() {
            self.songs.entry(id).or_insert(idx);
        }
    }

    fn finish(self, b: &mut BundleBuilder) {
        let mut nameless = 0usize;
        for entry in &self.loved {
            let known = ["recording_msid", "recording_mbid"]
                .iter()
                .filter_map(|key| text(entry, key))
                .find_map(|id| self.songs.get(&id).copied())
                .or_else(|| listenbrainz_song(entry).map(|song| b.intern_track(song)));
            match known {
                Some(idx) => b.bundle.annotations.push(loved(None, idx, entry)),
                None => nameless += 1,
            }
        }
        report_nameless(b, nameless);
        if self.broken_lines > 0 {
            b.warn(format!(
                "{} in the export couldn't be read and {} left out.",
                counted(self.broken_lines, "line", "lines"),
                if self.broken_lines == 1 { "is" } else { "are" }
            ));
        }
    }
}

pub(super) fn extract_scrobble_export_files(
    files: &[(String, Vec<u8>)],
    kind: SourceKind,
) -> Result<MigrationBundle, MigrationError> {
    let mut b = BundleBuilder::new(kind, format!("{} Export", kind.display_name()));
    let expanded = expand_zip_files(files, &mut b.bundle.warnings)?;
    let mut export = ListenBrainzExport::default();
    let mut unread = Vec::new();

    for (name, bytes) in &expanded {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".jsonl") {
            if lower.ends_with("pinned_recording.jsonl") {
                continue;
            }
            let lines = String::from_utf8_lossy(bytes);
            for line in lines.lines().filter(|line| !line.trim().is_empty()) {
                match serde_json::from_str::<Value>(line) {
                    Ok(entry) => export.entry(entry, &mut b),
                    Err(_) => export.broken_lines += 1,
                }
            }
            continue;
        }
        if lower.ends_with(".json")
            && let Some(listens) = listens_in_json(bytes)
        {
            listens.into_iter().for_each(|entry| export.entry(entry, &mut b));
            continue;
        }
        let is_loved = lower.contains("loved");
        if lower.ends_with(".csv") && parse_timestamped_scrobble_csv(bytes, is_loved, &mut b) {
            continue;
        }
        match ImportFileReader::read(name, bytes) {
            Ok(lists) => {
                let mut tally = Tally::default();
                for song in lists.into_iter().flat_map(|list| list.tracks) {
                    let track_idx = b.intern_track(SourceTrack {
                        title: song.title,
                        artist: song.artist,
                        album: song.album,
                        duration_secs: song.seconds,
                        isrc: song.isrc,
                        ..Default::default()
                    });
                    tally.add(track_idx, None);
                }
                tally.finish(is_loved, &mut b);
            }
            Err(_) if files.iter().any(|(picked, _)| picked == name) => unread.push(name.clone()),
            Err(_) => {}
        }
    }
    export.finish(&mut b);
    report_unread(&mut b, &unread);

    if b.bundle.tracks.is_empty() {
        return Err(MigrationError::InvalidInput(format!(
            "No scrobbles or loved tracks found in that {} export.",
            kind.display_name()
        )));
    }
    Ok(b.finish())
}

/// The listens of an older ListenBrainz export, one JSON list, or `None` for any other file.
fn listens_in_json(bytes: &[u8]) -> Option<Vec<Value>> {
    let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(bytes) else {
        return None;
    };
    let is_listens = entries
        .first()
        .is_some_and(|entry| entry.get("track_metadata").is_some() || entry.get("recording_msid").is_some());
    is_listens.then_some(entries)
}

/// How often each song of a list comes up, in the list's order: plays, or just loves when the
/// list is of loved songs.
#[derive(Default)]
struct Tally {
    order: Vec<usize>,
    plays: HashMap<usize, (i64, Option<String>)>,
}

impl Tally {
    fn add(&mut self, track_idx: usize, day: Option<String>) {
        let entry = self.plays.entry(track_idx).or_insert_with(|| {
            self.order.push(track_idx);
            (0, None)
        });
        entry.0 += 1;
        entry.1 = later_utc(entry.1.take(), day);
    }

    fn finish(mut self, is_loved: bool, b: &mut BundleBuilder) {
        for track_idx in self.order {
            let (plays, day) = self.plays.remove(&track_idx).unwrap_or_default();
            b.bundle.annotations.push(if is_loved {
                SourceAnnotation {
                    track_idx,
                    starred: true,
                    starred_utc: day,
                    ..Default::default()
                }
            } else {
                SourceAnnotation {
                    track_idx,
                    play_count: plays,
                    last_played_utc: day,
                    ..Default::default()
                }
            });
        }
    }
}

/// Reads a scrobble CSV as Last.fm, lastfmstats and others write it, or a list of loved songs
/// in the same form. Answers whether the file was one.
fn parse_timestamped_scrobble_csv(bytes: &[u8], is_loved: bool, b: &mut BundleBuilder) -> bool {
    let content = String::from_utf8_lossy(bytes);
    let mut records = parse_csv_records(content.trim_start_matches('\u{feff}')).into_iter();
    let Some(header_row) = records.next() else {
        return false;
    };
    let headers: Vec<String> = header_row
        .into_iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let column = |names: &[&str]| headers.iter().position(|h| names.contains(&h.as_str()));
    let (Some(artist_at), Some(title_at), Some(date_at)) = (
        column(&["artist", "artist name", "artist_name"]),
        column(&["track", "title", "track name", "track_name", "song"]),
        column(&[
            "uts",
            "utc_time",
            "date",
            "date_utc",
            "timestamp",
            "played_at",
            "listened_at",
            "time",
        ]),
    ) else {
        return false;
    };
    let album_at = column(&["album", "album name", "release_name"]);

    let mut tally = Tally::default();
    for row in records {
        let cell = |at: usize| row.get(at).map(|c| c.trim()).filter(|c| !c.is_empty());
        let (Some(artist), Some(title)) = (cell(artist_at), cell(title_at)) else {
            continue;
        };
        let track_idx = b.intern_track(SourceTrack {
            title: title.to_string(),
            artist: artist.to_string(),
            album: album_at.and_then(cell).map(str::to_string),
            ..Default::default()
        });
        let day = cell(date_at).and_then(dates::kept);
        if let Some(played_utc) = day.clone().filter(|_| !is_loved) {
            b.bundle.play_events.push(SourcePlayEvent {
                username: None,
                track_idx,
                played_utc,
            });
        }
        tally.add(track_idx, day);
    }
    let parsed_any = !tally.order.is_empty();
    tally.finish(is_loved, b);
    parsed_any
}
