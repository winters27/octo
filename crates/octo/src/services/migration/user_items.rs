//! Writes the stars, plays, playlists, queues, bookmarks and share links of a Navidrome move into
//! `userdata.db`, each on the Octo item it belongs to, and the plain settings beside them.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::importer::split_normalized_segments;
use super::merge::{self, Landed, Moved, MovedPlaylist};
use super::reader::{
    NavidromeSnapshot, NdMigSong, NdRulesContext, convert_navidrome_smart_rules, nd_capped_line,
    nd_playlist_refs,
};
use crate::services::listening::Play;
use crate::services::user_data::PlaySet;
use crate::services::user_data::utc::utc_moment;

/// The Octo ids of everything already matched, by Navidrome's kind and id.
#[derive(Clone)]
pub(super) struct OctoIds(HashMap<(String, String), String>);

impl OctoIds {
    pub(super) fn read(conn: &Connection) -> rusqlite::Result<OctoIds> {
        let ids = conn
            .prepare(
                "SELECT item_type, source_id, bound_id FROM pending_source_alias
                 WHERE source_kind = 'navidrome' AND bound_id IS NOT NULL",
            )?
            .query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(OctoIds(ids))
    }

    /// The Octo id, or Navidrome's own until the item is found.
    pub(super) fn of(&self, kind: &str, id: &str) -> String {
        self.0
            .get(&(kind.to_string(), id.to_string()))
            .cloned()
            .unwrap_or_else(|| id.to_string())
    }

    fn songs(&self, ids: &[String]) -> Vec<String> {
        ids.iter().map(|id| self.of("song", id)).collect()
    }
}

/// Each playlist's file as Octo finds it, by playlist id. A file outside every library is left out.
pub(super) fn playlist_files(
    snap: &NavidromeSnapshot,
    roots: &HashMap<i64, String>,
) -> HashMap<String, String> {
    let libraries: Vec<(Vec<String>, &String)> = snap
        .libraries
        .iter()
        .filter_map(|library| {
            let (_, segments, _) = split_normalized_segments(&library.path);
            Some((segments, roots.get(&library.id.max(1))?))
        })
        .collect();
    snap.playlists
        .iter()
        .filter(|playlist| !playlist.file_path.is_empty())
        .filter_map(|playlist| {
            let (raw, segments, absolute) = split_normalized_segments(&playlist.file_path);
            let (inside, root) = if absolute {
                libraries
                    .iter()
                    .filter(|(library, _)| segments.len() > library.len() && segments.starts_with(library))
                    .max_by_key(|(library, _)| library.len())
                    .map(|(library, root)| (library.len(), *root))?
            } else {
                (0, roots.get(&1)?)
            };
            let root = root.trim_end_matches(['/', '\\']);
            Some((playlist.id.clone(), format!("{root}/{}", raw[inside..].join("/"))))
        })
        .collect()
}

/// Each person's dated plays as their Listening page lists them.
pub(super) fn listening_plays(snap: &NavidromeSnapshot, ids: &OctoIds) -> HashMap<String, Vec<Play>> {
    let songs: HashMap<&str, &NdMigSong> = snap.songs.iter().map(|song| (song.id.as_str(), song)).collect();
    let mut listened: HashMap<String, Vec<Play>> = HashMap::new();
    for play in &snap.plays {
        let (Some(song), Some(played_at)) = (songs.get(play.song_id.as_str()), utc_moment(&play.played_at))
        else {
            continue;
        };
        let id = ids.of("song", &song.id);
        listened.entry(play.username.clone()).or_default().push(Play {
            cover_id: id.clone(),
            song_id: id,
            artist: song.artist.clone(),
            title: song.title.clone(),
            album: song.album.clone(),
            seconds: song.duration_secs.map_or(0, i64::from),
            is_local: true,
            played_at,
            source: "backfill".to_string(),
            ..Default::default()
        });
    }
    listened
}

/// What the move wrote, for its report.
#[derive(Debug, Default)]
pub(super) struct Written {
    pub annotations: usize,
    pub playlists: usize,
    pub smart_playlists: usize,
    pub smart_as_manual: Vec<String>,
    pub smart_capped: Vec<String>,
    /// Playlists that differ in Octo and stay as they are there.
    pub kept_playlists: Vec<String>,
    pub play_queues: usize,
    pub bookmarks: usize,
    pub shares: usize,
    pub plays: usize,
}

impl Written {
    pub(super) fn write(
        tx: &Connection,
        snap: &NavidromeSnapshot,
        ids: &OctoIds,
        files: &HashMap<String, String>,
        moved: &Moved,
    ) -> rusqlite::Result<Written> {
        let mut written = Written {
            annotations: merge::annotations(tx, &snap.annotations, |kind, id| ids.of(kind, id), moved)?,
            ..Default::default()
        };
        written.write_playlists(tx, snap, ids, files, moved)?;
        for queue in &snap.play_queues {
            let songs = ids.songs(&queue.song_ids);
            written.play_queues += usize::from(merge::play_queue(tx, queue, &songs, moved)?);
        }
        for bookmark in &snap.bookmarks {
            let song = ids.of("song", &bookmark.song_id);
            written.bookmarks += usize::from(merge::bookmark(tx, bookmark, &song, moved)?);
        }
        for share in &snap.shares {
            let songs = ids.songs(&share.resource_ids);
            written.shares += usize::from(merge::share(tx, share, &songs, moved)?);
        }
        let mut plays: HashMap<&str, Vec<(String, String)>> = HashMap::new();
        for play in &snap.plays {
            plays
                .entry(play.username.as_str())
                .or_default()
                .push((ids.of("song", &play.song_id), play.played_at.clone()));
        }
        for (user, plays) in plays {
            written.plays += PlaySet::read(tx, user)?.add(tx, &plays)?;
        }
        Ok(written)
    }

    fn write_playlists(
        &mut self,
        tx: &Connection,
        snap: &NavidromeSnapshot,
        ids: &OctoIds,
        files: &HashMap<String, String>,
        moved: &Moved,
    ) -> rusqlite::Result<()> {
        let refs = nd_playlist_refs(&snap.playlists);
        for playlist in &snap.playlists {
            let ctx = NdRulesContext {
                playlist_id: &playlist.id,
                owner_username: &playlist.owner_username,
                playlists: &refs,
            };
            let rules = playlist
                .rules_json
                .as_deref()
                .and_then(|raw| convert_navidrome_smart_rules(raw, &ctx))
                .map(|rules| rules.to_string());
            let smart = rules.is_some();
            let landed = merge::playlist(
                tx,
                &MovedPlaylist {
                    playlist,
                    rules,
                    songs: ids.songs(&playlist.song_ids),
                },
                moved,
            )?;
            match landed {
                Landed::Added => {
                    self.playlists += 1;
                    self.smart_playlists += usize::from(smart);
                }
                Landed::KeptOctos => self.kept_playlists.push(playlist.name.clone()),
                Landed::Updated | Landed::Same => {}
            }
            if landed == Landed::Added || landed == Landed::Updated {
                if smart {
                    self.smart_capped.extend(nd_capped_line(playlist));
                } else if playlist.rules_json.is_some() {
                    self.smart_as_manual.push(playlist.name.clone());
                }
            }
            if let Some(path) = files.get(&playlist.id)
                && landed != Landed::KeptOctos
                && smart == path.to_ascii_lowercase().ends_with(".nsp")
            {
                tx.execute(
                    "INSERT OR IGNORE INTO playlist_file (path, playlist_id, sync, updated_utc)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![path, playlist.id, i64::from(playlist.follows_file), moved.now],
                )?;
            }
        }
        Ok(())
    }
}

/// The settings written through other services, as Navidrome has them: whoever has one that is
/// unchanged since the last move keeps what Octo has now.
#[derive(Debug, Clone)]
pub(super) struct PlainSettings(Vec<(&'static str, String, String, Value)>);

pub(super) struct Unchanged(HashSet<(&'static str, String, String)>);

impl Unchanged {
    pub(super) fn has(&self, kind: &'static str, owner: &str, id: &str) -> bool {
        self.0.contains(&(kind, owner.to_string(), id.to_string()))
    }
}

impl PlainSettings {
    pub(super) fn of(snap: &NavidromeSnapshot, access: &HashMap<String, Vec<i64>>) -> PlainSettings {
        let mut settings = Vec::new();
        for user in &snap.users {
            settings.push((
                "user",
                user.username.clone(),
                String::new(),
                json!([
                    user.display_name,
                    user.email,
                    user.is_admin,
                    access.get(&user.username)
                ]),
            ));
        }
        for radio in &snap.radios {
            settings.push((
                "radio",
                String::new(),
                radio.id.clone(),
                json!([radio.name, radio.stream_url, radio.home_page_url]),
            ));
        }
        for (cap, _) in snap.player_caps() {
            settings.push((
                "player",
                cap.username,
                cap.client.to_lowercase(),
                json!([cap.max_bit_rate, cap.transcoding_format]),
            ));
        }
        for (kind, links) in [
            ("lastfm", &snap.last_fm_sessions),
            ("listenbrainz", &snap.listen_brainz_tokens),
        ] {
            for (user, key) in links {
                settings.push((kind, user.clone(), String::new(), merge::secret_mark(key)));
            }
        }
        PlainSettings(settings)
    }

    pub(super) fn unchanged(&self, conn: &Connection) -> rusqlite::Result<Unchanged> {
        let mut found = HashSet::new();
        for (kind, owner, id, theirs) in &self.0 {
            if merge::same_there(conn, kind, owner, id, theirs)? {
                found.insert((*kind, owner.clone(), id.clone()));
            }
        }
        Ok(Unchanged(found))
    }

    /// Notes every setting but the Last.fm links of `not_linked`, which a later run may carry.
    pub(super) fn note(&self, conn: &Connection, not_linked: &[String]) -> rusqlite::Result<()> {
        for (kind, owner, id, theirs) in &self.0 {
            if *kind == "lastfm" && not_linked.contains(owner) {
                continue;
            }
            merge::changed_there(conn, kind, owner, id, theirs)?;
        }
        Ok(())
    }
}
