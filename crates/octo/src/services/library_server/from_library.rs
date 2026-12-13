//! Top songs and similar songs out of the library alone, for when no outside source had any:
//! the caller's own plays, hearts and ratings for an artist's top songs, and shared genres and
//! artists for a radio.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params};

use super::query::{LibraryScope, QueryError, SongItem};
use super::response::{self, RenderedReply, WireFormat};
use super::{LibraryServer, map_query_error, param_non_empty, parse_usize};
use crate::services::accounts::Principal;
use crate::services::own_library::id_authority::{self, IdKind};
use crate::services::user_data::ItemType;

/// Songs of one artist a radio takes before it takes a second round of them.
const PER_ARTIST: usize = 3;
/// Songs read for a radio before they are picked from.
const POOL: usize = 2_000;

/// A song a radio can take.
struct Candidate {
    id: String,
    artist: String,
    shared: i64,
}

/// What a radio started from: its songs, artists and genres.
#[derive(Default)]
struct Seed {
    songs: HashSet<String>,
    artists: Vec<i64>,
    genres: Vec<i64>,
}

fn keys(conn: &Connection, sql: &str, key: i64) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached(sql)?
        .query_map([key], |row| row.get(0))?
        .collect()
}

fn seed_of(conn: &Connection, id: &str) -> rusqlite::Result<Option<Seed>> {
    if let Some(song) = id_authority::resolve(conn, IdKind::Song, id)? {
        return Ok(Some(Seed {
            songs: HashSet::from([song.live_id]),
            artists: keys(
                conn,
                "SELECT DISTINCT rk FROM song_artist WHERE sk = ?1 AND role = 'artist'",
                song.key,
            )?,
            genres: keys(conn, "SELECT gk FROM song_genre WHERE sk = ?1", song.key)?,
        }));
    }
    if let Some(album) = id_authority::resolve(conn, IdKind::Album, id)? {
        return Ok(Some(Seed {
            songs: HashSet::new(),
            artists: keys(
                conn,
                "SELECT DISTINCT sa.rk FROM song s JOIN song_artist sa ON sa.sk = s.sk
                 WHERE s.album_fk = ?1 AND sa.role = 'albumartist'",
                album.key,
            )?,
            genres: keys(conn, "SELECT gk FROM album_genre WHERE ak = ?1", album.key)?,
        }));
    }
    let Some(artist) = id_authority::resolve(conn, IdKind::Artist, id)? else {
        return Ok(None);
    };
    Ok(Some(Seed {
        songs: HashSet::new(),
        artists: vec![artist.key],
        genres: keys(
            conn,
            "SELECT sg.gk FROM song_artist sa JOIN song_genre sg ON sg.sk = sa.sk
             WHERE sa.rk = ?1 AND sa.role IN ('albumartist', 'artist')
             GROUP BY sg.gk ORDER BY COUNT(*) DESC LIMIT 5",
            artist.key,
        )?,
    }))
}

/// Songs that share a genre with the seed, most shared first, then songs of its artists.
fn candidates(conn: &Connection, seed: &Seed, s_lib: &str) -> rusqlite::Result<Vec<Candidate>> {
    let json = |keys: &[i64]| serde_json::to_string(keys).unwrap_or_else(|_| "[]".to_string());
    let sql = format!(
        "WITH near(sk, shared) AS (
             SELECT sk, SUM(shared) FROM (
                 SELECT sg.sk AS sk, 2 AS shared FROM song_genre sg
                 WHERE sg.gk IN (SELECT value FROM json_each(?1))
                 UNION ALL
                 SELECT DISTINCT sa.sk, 1 FROM song_artist sa
                 WHERE sa.rk IN (SELECT value FROM json_each(?2)) AND sa.role IN ('albumartist', 'artist')
             ) GROUP BY sk
         ),
         pool(sk, shared) AS MATERIALIZED (
             SELECT near.sk, near.shared FROM near CROSS JOIN song s INDEXED BY song_present ON s.sk = near.sk
             WHERE s.missing_since IS NULL AND s.outside_root = 0 AND {s_lib}
             ORDER BY near.shared DESC, RANDOM() LIMIT ?3
         )
         SELECT s.id, s.artist_id, pool.shared FROM pool CROSS JOIN song s ON s.sk = pool.sk"
    );
    conn.prepare(&sql)?
        .query_map(
            params![json(&seed.genres), json(&seed.artists), POOL as i64],
            |row| {
                Ok(Candidate {
                    id: row.get(0)?,
                    artist: row.get(1)?,
                    shared: row.get(2)?,
                })
            },
        )?
        .collect()
}

/// `count` of the candidates, the nearest first, no artist more than [`PER_ARTIST`] times while
/// others are left.
fn pick(mut pool: Vec<Candidate>, seed: &Seed, count: usize) -> Vec<String> {
    pool.retain(|song| !seed.songs.contains(&song.id));
    pool.sort_by_key(|song| std::cmp::Reverse(song.shared));
    let mut taken: HashMap<String, usize> = HashMap::new();
    let (mut first, mut later) = (Vec::new(), Vec::new());
    for song in pool {
        let times = taken.entry(song.artist).or_default();
        *times += 1;
        if *times <= PER_ARTIST {
            first.push(song.id);
        } else {
            later.push(song.id);
        }
    }
    first.append(&mut later);
    first.truncate(count);
    first
}

impl LibraryServer {
    /// `getTopSongs` from the library: the artist's songs the caller played, hearted or rated
    /// four stars and up, most played first.
    pub(super) async fn library_top_songs(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        fmt: &WireFormat,
    ) -> RenderedReply {
        let count = parse_usize(params, "count", 50, 500);
        let found = self
            .top_songs_of(
                principal,
                scope,
                param_non_empty(params, "artist"),
                param_non_empty(params, "id"),
                count,
            )
            .await;
        match found {
            Ok(songs) => response::song_list(fmt, "topSongs", &songs),
            Err(error) => map_query_error(fmt, error),
        }
    }

    async fn top_songs_of(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        name: Option<&str>,
        id: Option<&str>,
        count: usize,
    ) -> Result<Vec<SongItem>, QueryError> {
        let (Some(query), Some(store), Some(username)) = (
            self.query_engine(),
            self.own_library.live_store(),
            principal.username(),
        ) else {
            return Ok(Vec::new());
        };
        let annotations = self
            .user_data
            .annotations_map(username, ItemType::Song)
            .await
            .unwrap_or_default();
        let liked: HashMap<&str, (i64, bool, i32)> = annotations
            .values()
            .filter(|ann| ann.play_count > 0 || ann.starred || ann.rating >= 4)
            .map(|ann| (ann.item_id.as_str(), (ann.play_count, ann.starred, ann.rating)))
            .collect();
        if liked.is_empty() {
            return Ok(Vec::new());
        }
        let (name, id) = (
            name.map(|name| name.trim().to_lowercase()).unwrap_or_default(),
            id.unwrap_or_default().to_string(),
        );
        let mut ids: Vec<String> = store
            .read(move |conn| {
                let artists: Vec<i64> = match id_authority::resolve(conn, IdKind::Artist, &id)? {
                    Some(artist) => vec![artist.key],
                    None => conn
                        .prepare(
                            "SELECT rk FROM artist WHERE lower(name) = ?1 OR lower(order_artist_name) = ?1",
                        )?
                        .query_map([&name], |row| row.get(0))?
                        .collect::<rusqlite::Result<_>>()?,
                };
                let list = serde_json::to_string(&artists).unwrap_or_else(|_| "[]".to_string());
                conn.prepare(
                    "SELECT DISTINCT s.id FROM song_artist sa JOIN song s ON s.sk = sa.sk
                     WHERE sa.rk IN (SELECT value FROM json_each(?1)) AND sa.role = 'artist'
                       AND s.missing_since IS NULL AND s.outside_root = 0
                     ORDER BY s.sk",
                )?
                .query_map([list], |row| row.get(0))?
                .collect()
            })
            .await?;
        ids.retain(|id| liked.contains_key(id.as_str()));
        ids.sort_by_key(|id| std::cmp::Reverse(liked[id.as_str()]));
        let mut songs = query.get_songs_by_ids(ids, scope.clone()).await?;
        songs.truncate(count);
        self.enrich_songs(principal, &mut songs).await;
        Ok(songs)
    }

    /// `getSimilarSongs` and `getSimilarSongs2` from the library: songs that share genres with
    /// the song, album or artist asked about, then songs of its artists.
    pub(super) async fn library_similar_songs(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        params: &[(String, String)],
        wrapper: &str,
        fmt: &WireFormat,
    ) -> RenderedReply {
        let Some(id) = param_non_empty(params, "id") else {
            return response::error(fmt, 10, "Required parameter 'id' is missing");
        };
        let count = parse_usize(params, "count", 50, 500);
        match self
            .similar_songs_of(principal, scope, id.to_string(), count)
            .await
        {
            Ok(songs) => response::song_list(fmt, wrapper, &songs),
            Err(error) => map_query_error(fmt, error),
        }
    }

    async fn similar_songs_of(
        &self,
        principal: &Principal,
        scope: &LibraryScope,
        id: String,
        count: usize,
    ) -> Result<Vec<SongItem>, QueryError> {
        let (Some(query), Some(store), Some(s_lib)) = (
            self.query_engine(),
            self.own_library.live_store(),
            scope.sql_clause("s"),
        ) else {
            return Ok(Vec::new());
        };
        let ids = store
            .read(move |conn| {
                let Some(seed) = seed_of(conn, &id)? else {
                    return Ok(Vec::new());
                };
                Ok(pick(candidates(conn, &seed, &s_lib)?, &seed, count))
            })
            .await?;
        let mut songs = query.get_songs_by_ids(ids, scope.clone()).await?;
        self.enrich_songs(principal, &mut songs).await;
        Ok(songs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_radio_takes_the_nearest_first_and_spreads_over_artists() {
        let song = |id: &str, artist: &str, shared| Candidate {
            id: id.into(),
            artist: artist.into(),
            shared,
        };
        let pool = vec![
            song("far", "z", 1),
            song("a1", "a", 4),
            song("a2", "a", 4),
            song("a3", "a", 4),
            song("a4", "a", 4),
            song("seed", "a", 4),
            song("b1", "b", 2),
        ];
        let seed = Seed {
            songs: HashSet::from(["seed".to_string()]),
            ..Seed::default()
        };
        assert_eq!(pick(pool, &seed, 5), ["a1", "a2", "a3", "b1", "far"]);
    }
}
