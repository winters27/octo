//! The little of Spotify's protocol buffer format the link reader needs: asking for many songs or
//! an album at once, and reading the names, lengths and codes in the answer.

use std::collections::HashMap;

use octo_core::common::dotnet::is_blank;

use super::ImportTrack;
use super::import_keys::{ImportKeys, whole_seconds};

const SONG_DETAILS: u64 = 10;
const ALBUM_DETAILS: u64 = 9;
const SONG_URI: &str = "spotify:track:";
const ID_LETTERS: &[u8; 62] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const ID_LENGTH: usize = 22;
/// An answer naming no song at all, for this many songs or more, is one Octo does not know. A
/// smaller one may hold only songs that are odd in themselves.
const UNREAD_MEANS_CHANGED: usize = 10;

/// What Spotify said about one song it was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SongAnswer {
    Song(Box<ImportTrack>),
    /// No longer on Spotify.
    Gone,
    /// Answered, but with nothing Octo could name a song by.
    Unread,
}

pub(super) fn songs_request(ids: &[&str]) -> Vec<u8> {
    let uris = ids.iter().map(|id| format!("{SONG_URI}{id}"));
    details_request(uris, SONG_DETAILS)
}

pub(super) fn album_request(id: &str) -> Vec<u8> {
    details_request(std::iter::once(format!("spotify:album:{id}")), ALBUM_DETAILS)
}

fn details_request(uris: impl Iterator<Item = String>, kind: u64) -> Vec<u8> {
    let mut request = Vec::new();
    put_bytes(&mut request, 1, &[]);
    for uri in uris {
        let mut wanted = Vec::new();
        put_number(&mut wanted, 1, kind);
        let mut entity = Vec::new();
        put_bytes(&mut entity, 1, uri.as_bytes());
        put_bytes(&mut entity, 2, &wanted);
        put_bytes(&mut request, 2, &entity);
    }
    request
}

/// Each song answered, by its Spotify id. None when this is not an answer Octo knows.
pub(super) fn read_songs(body: &[u8]) -> Option<HashMap<String, SongAnswer>> {
    let mut answers = HashMap::new();
    for entity in entities(body)? {
        let Some(id) = entity.uri.strip_prefix(SONG_URI) else {
            continue;
        };
        let answer = match (&entity.details, entity.status) {
            (Some(details), _) => song_of(id, details).unwrap_or(SongAnswer::Unread),
            (None, 403 | 404 | 410 | 451) => SongAnswer::Gone,
            (None, _) => SongAnswer::Unread,
        };
        answers.insert(id.to_string(), answer);
    }
    let unread = answers
        .values()
        .filter(|answer| matches!(answer, SongAnswer::Unread))
        .count();
    let changed = unread == answers.len() && unread >= UNREAD_MEANS_CHANGED;
    (!answers.is_empty() && !changed).then_some(answers)
}

/// The ids of an album's songs, in order. None when this is not an answer Octo knows.
pub(super) fn read_album(body: &[u8]) -> Option<Vec<String>> {
    let entity = entities(body)?.into_iter().next()?;
    let album = Message::read(entity.details?)?;
    let mut ids = Vec::new();
    for disc in album.all(11) {
        for song in Message::read(disc)?.all(3) {
            ids.push(id_of(Message::read(song)?.first(1)?)?);
        }
    }
    (!ids.is_empty()).then_some(ids)
}

struct Entity<'a> {
    uri: &'a str,
    status: u64,
    details: Option<&'a [u8]>,
}

fn entities(body: &[u8]) -> Option<Vec<Entity<'_>>> {
    let mut found = Vec::new();
    for group in Message::read(body)?.all(2) {
        for entity in Message::read(group)?.all(3) {
            let entity = Message::read(entity)?;
            let status = match entity.first(1) {
                Some(header) => Message::read(header)?.number(1).unwrap_or(200),
                None => 200,
            };
            let details = match entity.first(3) {
                Some(wrapped) => Message::read(wrapped)?.first(2),
                None => None,
            };
            found.push(Entity {
                uri: entity.text(2)?,
                status,
                details: details.filter(|details| !details.is_empty()),
            });
        }
    }
    Some(found)
}

/// The song these details name. Spotify answers for a withdrawn song with its names blank. None
/// when these are not details Octo knows.
fn song_of(id: &str, details: &[u8]) -> Option<SongAnswer> {
    let song = Message::read(details)?;
    let title = song.text(2)?.trim();
    let artists: Vec<&str> = song
        .all(4)
        .filter_map(|artist| Message::read(artist)?.text(2))
        .map(str::trim)
        .filter(|artist| !is_blank(artist))
        .collect();
    if is_blank(title) || artists.is_empty() {
        return Some(SongAnswer::Gone);
    }
    let album = song
        .first(3)
        .and_then(Message::read)
        .and_then(|album| album.text(2).map(str::to_string))
        .filter(|album| !is_blank(album));
    let isrc = song
        .all(10)
        .filter_map(Message::read)
        .find(|code| code.text(1).is_some_and(|kind| kind.eq_ignore_ascii_case("isrc")))
        .and_then(|code| code.text(2).map(str::to_string))
        .filter(|isrc| !is_blank(isrc));
    Some(SongAnswer::Song(Box::new(ImportTrack {
        key: ImportKeys::for_spotify(Some(id))?,
        title: title.to_string(),
        artist: artists.join(", "),
        album,
        seconds: song.number(7).map(signed).and_then(whole_seconds),
        isrc,
        ..Default::default()
    })))
}

fn signed(zigzag: u64) -> i64 {
    (zigzag >> 1).cast_signed() ^ -(zigzag & 1).cast_signed()
}

/// Spotify's 22-letter id for the 16 bytes its answers name things by.
fn id_of(raw: &[u8]) -> Option<String> {
    let mut number = u128::from_be_bytes(raw.try_into().ok()?);
    let mut letters = vec![b'0'; ID_LENGTH];
    for letter in letters.iter_mut().rev() {
        *letter = *ID_LETTERS.get((number % 62) as usize)?;
        number /= 62;
    }
    String::from_utf8(letters).ok()
}

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

struct Message<'a>(Vec<(u64, Field<'a>)>);

impl<'a> Message<'a> {
    fn read(mut rest: &'a [u8]) -> Option<Self> {
        let mut fields = Vec::new();
        while !rest.is_empty() {
            let tag = take_number(&mut rest)?;
            let field = match tag & 7 {
                0 => Field::Number(take_number(&mut rest)?),
                1 => Field::Bytes(take(&mut rest, 8)?),
                2 => {
                    let length = usize::try_from(take_number(&mut rest)?).ok()?;
                    Field::Bytes(take(&mut rest, length)?)
                }
                5 => Field::Bytes(take(&mut rest, 4)?),
                _ => return None,
            };
            fields.push((tag >> 3, field));
        }
        Some(Message(fields))
    }

    fn all(&self, number: u64) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.0.iter().filter_map(move |(at, field)| match field {
            Field::Bytes(bytes) if *at == number => Some(*bytes),
            _ => None,
        })
    }

    fn first(&self, number: u64) -> Option<&'a [u8]> {
        self.all(number).next()
    }

    fn text(&self, number: u64) -> Option<&'a str> {
        std::str::from_utf8(self.first(number)?).ok()
    }

    fn number(&self, number: u64) -> Option<u64> {
        self.0.iter().find_map(|(at, field)| match field {
            Field::Number(value) if *at == number => Some(*value),
            _ => None,
        })
    }
}

fn take<'a>(rest: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (taken, after) = rest.split_at_checked(length)?;
    *rest = after;
    Some(taken)
}

fn take_number(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, after) = rest.split_first()?;
        *rest = after;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value > 0x7f {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_number(out: &mut Vec<u8>, field: u64, value: u64) {
    put_varint(out, field << 3);
    put_varint(out, value);
}

fn put_bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    put_varint(out, field << 3 | 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A song as the stand-in Spotify answers it.
    pub struct StandInSong<'a> {
        pub id: &'a str,
        pub title: &'a str,
        pub artists: &'a [&'a str],
        pub album: &'a str,
        pub milliseconds: u64,
        pub isrc: Option<&'a str>,
    }

    fn wrapped(uri: &str, status: u64, details: Option<&[u8]>) -> Vec<u8> {
        let mut header = Vec::new();
        put_number(&mut header, 1, status);
        let mut entity = Vec::new();
        put_bytes(&mut entity, 1, &header);
        put_bytes(&mut entity, 2, uri.as_bytes());
        if let Some(details) = details {
            let mut any = Vec::new();
            put_bytes(&mut any, 1, b"type.example/Details");
            put_bytes(&mut any, 2, details);
            put_bytes(&mut entity, 3, &any);
        }
        entity
    }

    fn answer(entities: &[Vec<u8>]) -> Vec<u8> {
        let mut group = Vec::new();
        for entity in entities {
            put_bytes(&mut group, 3, entity);
        }
        let mut body = Vec::new();
        put_bytes(&mut body, 2, &group);
        body
    }

    fn named(name: &str) -> Vec<u8> {
        let mut message = Vec::new();
        put_bytes(&mut message, 1, &[7; 16]);
        put_bytes(&mut message, 2, name.as_bytes());
        message
    }

    /// Spotify's answer naming `songs`, and saying it no longer has `gone`.
    pub fn songs_answer(songs: &[StandInSong<'_>], gone: &[&str]) -> Vec<u8> {
        let mut entities: Vec<Vec<u8>> = songs
            .iter()
            .map(|song| {
                let mut details = Vec::new();
                put_bytes(&mut details, 1, &[1; 16]);
                put_bytes(&mut details, 2, song.title.as_bytes());
                put_bytes(&mut details, 3, &named(song.album));
                for artist in song.artists {
                    put_bytes(&mut details, 4, &named(artist));
                }
                put_number(&mut details, 7, song.milliseconds << 1);
                if let Some(isrc) = song.isrc {
                    let mut code = Vec::new();
                    put_bytes(&mut code, 1, b"isrc");
                    put_bytes(&mut code, 2, isrc.as_bytes());
                    put_bytes(&mut details, 10, &code);
                }
                wrapped(&format!("{SONG_URI}{}", song.id), 200, Some(&details))
            })
            .collect();
        entities.extend(
            gone.iter()
                .map(|id| wrapped(&format!("{SONG_URI}{id}"), 404, None)),
        );
        answer(&entities)
    }

    /// Spotify's answer naming the songs of an album, one disc after another.
    pub fn album_answer(id: &str, discs: &[Vec<[u8; 16]>]) -> Vec<u8> {
        let mut album = Vec::new();
        put_bytes(&mut album, 2, b"Box set");
        for songs in discs {
            let mut disc = Vec::new();
            for raw in songs {
                let mut song = Vec::new();
                put_bytes(&mut song, 1, raw);
                put_bytes(&mut disc, 3, &song);
            }
            put_bytes(&mut album, 11, &disc);
        }
        answer(&[wrapped(&format!("spotify:album:{id}"), 200, Some(&album))])
    }

    /// The song ids a request asks for, in its order.
    pub fn asked_songs(request: &[u8]) -> Vec<String> {
        Message::read(request)
            .expect("a request")
            .all(2)
            .filter_map(|entity| Message::read(entity)?.text(1))
            .filter_map(|uri| uri.strip_prefix(SONG_URI).map(str::to_string))
            .collect()
    }

    #[test]
    fn a_song_keeps_its_names_length_and_code() {
        let body = songs_answer(
            &[StandInSong {
                id: "01jBLs7IZQzPt3dVdn5rDa",
                title: "Halcyon",
                artists: &["First", "Second"],
                album: "Daylight",
                milliseconds: 225_500,
                isrc: Some("GBAAA9400010"),
            }],
            &["0000000000000000000000"],
        );
        let answers = read_songs(&body).expect("read");
        let SongAnswer::Song(song) = &answers["01jBLs7IZQzPt3dVdn5rDa"] else {
            panic!("named");
        };
        assert_eq!(song.key, "spotify:01jBLs7IZQzPt3dVdn5rDa");
        assert_eq!(song.title, "Halcyon");
        assert_eq!(song.artist, "First, Second");
        assert_eq!(song.album.as_deref(), Some("Daylight"));
        assert_eq!(song.seconds, Some(226));
        assert_eq!(song.isrc.as_deref(), Some("GBAAA9400010"));
        assert_eq!(answers["0000000000000000000000"], SongAnswer::Gone);
    }

    #[test]
    fn an_albums_songs_come_in_disc_order() {
        let mut last = [0u8; 16];
        last[15] = 61;
        let body = album_answer("5A5XFtOnsqgw9QzghVq5Lf", &[vec![[0; 16]], vec![last, [0xff; 16]]]);
        assert_eq!(
            read_album(&body).expect("read"),
            [
                "0000000000000000000000",
                "000000000000000000000Z",
                "7N42dgm5tFLK9N8MT7fHC7"
            ]
        );
    }

    #[test]
    fn a_few_odd_songs_are_left_out_and_a_whole_answer_of_them_is_refused() {
        let odd = |count: usize| {
            let entities: Vec<Vec<u8>> = (0..count)
                .map(|number| wrapped(&format!("{SONG_URI}{number:022}"), 500, None))
                .collect();
            read_songs(&answer(&entities))
        };
        let few = odd(UNREAD_MEANS_CHANGED - 1).expect("read");
        assert!(few.values().all(|answer| *answer == SongAnswer::Unread));
        assert_eq!(odd(UNREAD_MEANS_CHANGED), None);
    }

    #[test]
    fn an_answer_cut_anywhere_is_refused_or_read_and_never_panics() {
        let body = songs_answer(
            &[StandInSong {
                id: "01jBLs7IZQzPt3dVdn5rDa",
                title: "Halcyon",
                artists: &["First"],
                album: "Daylight",
                milliseconds: 225_000,
                isrc: None,
            }],
            &[],
        );
        for end in 1..body.len() {
            assert_eq!(read_songs(&body[..end]), None, "cut at {end}");
        }
        assert_eq!(read_songs(b"<html>changed</html>"), None);
        assert_eq!(read_songs(&[0xff; 64]), None);
        assert_eq!(read_songs(&[]), None);
        assert_eq!(read_album(&[]), None);
    }
}
