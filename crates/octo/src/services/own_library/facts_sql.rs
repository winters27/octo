//! The fact columns of song, album and artist rows, and their values in column order. Links
//! (a song's album, genres and credits; an album's genres) are written and read by their callers.

use std::collections::BTreeMap;

use octo_library::{AlbumFacts, ArtistFacts, LibPath, SongFacts};
use rusqlite::Row;
use rusqlite::types::{FromSql, Type, Value};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub const SONG_FACT_COLUMNS: &[&str] = &[
    "title",
    "album",
    "artist",
    "artist_id",
    "album_artist",
    "album_artist_id",
    "has_cover_art",
    "track_number",
    "disc_number",
    "disc_subtitle",
    "year",
    "date",
    "original_year",
    "original_date",
    "release_year",
    "release_date",
    "suffix",
    "duration",
    "bit_rate",
    "sample_rate",
    "bit_depth",
    "channels",
    "codec",
    "genre",
    "sort_title",
    "sort_album_name",
    "sort_artist_name",
    "sort_album_artist_name",
    "order_title",
    "order_album_name",
    "order_artist_name",
    "order_album_artist_name",
    "compilation",
    "comment",
    "lyrics",
    "bpm",
    "explicit_status",
    "catalog_num",
    "mbz_recording_id",
    "mbz_release_track_id",
    "mbz_album_id",
    "mbz_release_group_id",
    "mbz_artist_id",
    "mbz_album_artist_id",
    "mbz_album_type",
    "mbz_album_comment",
    "rg_album_gain",
    "rg_album_peak",
    "rg_track_gain",
    "rg_track_peak",
    "tags",
    "track_pid",
    "album_id",
];

pub const ALBUM_FACT_COLUMNS: &[&str] = &[
    "name",
    "embed_art_path",
    "album_artist_id",
    "album_artist",
    "max_year",
    "min_year",
    "date",
    "max_original_year",
    "min_original_year",
    "original_date",
    "release_date",
    "compilation",
    "comment",
    "song_count",
    "duration",
    "size",
    "discs",
    "sort_album_name",
    "sort_album_artist_name",
    "order_album_name",
    "order_album_artist_name",
    "catalog_num",
    "mbz_album_id",
    "mbz_album_artist_id",
    "mbz_album_type",
    "mbz_album_comment",
    "mbz_release_group_id",
    "folder_ids",
    "explicit_status",
    "rg_album_gain",
    "rg_album_peak",
    "genre",
    "tags",
    "credits",
];

pub const ARTIST_FACT_COLUMNS: &[&str] = &["name", "sort_artist_name", "order_artist_name", "mbz_artist_id"];

/// `a, b, c`
pub fn columns_sql(columns: &[&str]) -> String {
    columns.join(", ")
}

/// `?first, ?first+1, ...`
pub fn placeholders_sql(columns: &[&str], first: usize) -> String {
    (first..first + columns.len())
        .map(|at| format!("?{at}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `a = ?first, b = ?first+1, ...`
pub fn assignments_sql(columns: &[&str], first: usize) -> String {
    columns
        .iter()
        .enumerate()
        .map(|(at, column)| format!("{column} = ?{}", first + at))
        .collect::<Vec<_>>()
        .join(", ")
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

fn flag(value: bool) -> Value {
    Value::Integer(i64::from(value))
}

fn real(value: f32) -> Value {
    Value::Real(f64::from(value))
}

fn json<T: Serialize>(value: &T) -> Value {
    Value::Text(serde_json::to_string(value).expect("facts serialize"))
}

pub fn song_fact_values(facts: &SongFacts) -> Vec<Value> {
    vec![
        text(&facts.title),
        text(&facts.album),
        text(&facts.artist),
        text(&facts.artist_id),
        text(&facts.album_artist),
        text(&facts.album_artist_id),
        flag(facts.has_cover_art),
        Value::Integer(facts.track_number),
        Value::Integer(facts.disc_number),
        text(&facts.disc_subtitle),
        Value::Integer(facts.year),
        text(&facts.date),
        Value::Integer(facts.original_year),
        text(&facts.original_date),
        Value::Integer(facts.release_year),
        text(&facts.release_date),
        text(&facts.suffix),
        real(facts.duration),
        Value::Integer(facts.bit_rate),
        Value::Integer(facts.sample_rate),
        facts.bit_depth.map_or(Value::Null, Value::Integer),
        Value::Integer(facts.channels),
        text(&facts.codec),
        text(&facts.genre),
        text(&facts.sort_title),
        text(&facts.sort_album_name),
        text(&facts.sort_artist_name),
        text(&facts.sort_album_artist_name),
        text(&facts.order_title),
        text(&facts.order_album_name),
        text(&facts.order_artist_name),
        text(&facts.order_album_artist_name),
        flag(facts.compilation),
        text(&facts.comment),
        text(&facts.lyrics),
        facts.bpm.map_or(Value::Null, Value::Integer),
        text(&facts.explicit_status),
        text(&facts.catalog_num),
        text(&facts.mbz_recording_id),
        text(&facts.mbz_release_track_id),
        text(&facts.mbz_album_id),
        text(&facts.mbz_release_group_id),
        text(&facts.mbz_artist_id),
        text(&facts.mbz_album_artist_id),
        text(&facts.mbz_album_type),
        text(&facts.mbz_album_comment),
        facts.rg_album_gain.map_or(Value::Null, Value::Real),
        facts.rg_album_peak.map_or(Value::Null, Value::Real),
        facts.rg_track_gain.map_or(Value::Null, Value::Real),
        facts.rg_track_peak.map_or(Value::Null, Value::Real),
        json(&facts.tags),
        text(&facts.track_pid),
        text(&facts.album_id),
    ]
}

pub fn album_fact_values(facts: &AlbumFacts) -> Vec<Value> {
    vec![
        text(&facts.name),
        facts
            .embed_art_path
            .as_ref()
            .map_or(Value::Null, |path| Value::Blob(path.as_bytes().to_vec())),
        text(&facts.album_artist_id),
        text(&facts.album_artist),
        Value::Integer(facts.max_year),
        Value::Integer(facts.min_year),
        text(&facts.date),
        Value::Integer(facts.max_original_year),
        Value::Integer(facts.min_original_year),
        text(&facts.original_date),
        text(&facts.release_date),
        flag(facts.compilation),
        text(&facts.comment),
        Value::Integer(facts.song_count),
        real(facts.duration),
        Value::Integer(facts.size),
        json(&facts.discs),
        text(&facts.sort_album_name),
        text(&facts.sort_album_artist_name),
        text(&facts.order_album_name),
        text(&facts.order_album_artist_name),
        text(&facts.catalog_num),
        text(&facts.mbz_album_id),
        text(&facts.mbz_album_artist_id),
        text(&facts.mbz_album_type),
        text(&facts.mbz_album_comment),
        text(&facts.mbz_release_group_id),
        json(&facts.folder_ids),
        text(&facts.explicit_status),
        facts.rg_album_gain.map_or(Value::Null, Value::Real),
        facts.rg_album_peak.map_or(Value::Null, Value::Real),
        text(&facts.genre),
        json(&facts.tags),
        json(&facts.credits),
    ]
}

pub fn artist_fact_values(facts: &ArtistFacts) -> Vec<Value> {
    vec![
        text(&facts.name),
        text(&facts.sort_artist_name),
        text(&facts.order_artist_name),
        text(&facts.mbz_artist_id),
    ]
}

/// Reads a row's columns in order from a starting column.
struct Columns<'r, 's> {
    row: &'r Row<'s>,
    at: usize,
}

impl Columns<'_, '_> {
    fn get<T: FromSql>(&mut self) -> rusqlite::Result<T> {
        let value = self.row.get(self.at)?;
        self.at += 1;
        Ok(value)
    }

    fn real32(&mut self) -> rusqlite::Result<f32> {
        Ok(self.get::<f64>()? as f32)
    }

    fn json<T: DeserializeOwned>(&mut self) -> rusqlite::Result<T> {
        let at = self.at;
        let text: String = self.get()?;
        serde_json::from_str(&text)
            .map_err(|error| rusqlite::Error::FromSqlConversionFailure(at, Type::Text, Box::new(error)))
    }
}

/// A song's facts from `SONG_FACT_COLUMNS` selected from column `first` on; the links are left
/// empty.
pub fn song_facts_from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<SongFacts> {
    let mut c = Columns { row, at: first };
    Ok(SongFacts {
        title: c.get()?,
        album: c.get()?,
        artist: c.get()?,
        artist_id: c.get()?,
        album_artist: c.get()?,
        album_artist_id: c.get()?,
        has_cover_art: c.get()?,
        track_number: c.get()?,
        disc_number: c.get()?,
        disc_subtitle: c.get()?,
        year: c.get()?,
        date: c.get()?,
        original_year: c.get()?,
        original_date: c.get()?,
        release_year: c.get()?,
        release_date: c.get()?,
        suffix: c.get()?,
        duration: c.real32()?,
        bit_rate: c.get()?,
        sample_rate: c.get()?,
        bit_depth: c.get()?,
        channels: c.get()?,
        codec: c.get()?,
        genre: c.get()?,
        sort_title: c.get()?,
        sort_album_name: c.get()?,
        sort_artist_name: c.get()?,
        sort_album_artist_name: c.get()?,
        order_title: c.get()?,
        order_album_name: c.get()?,
        order_artist_name: c.get()?,
        order_album_artist_name: c.get()?,
        compilation: c.get()?,
        comment: c.get()?,
        lyrics: c.get()?,
        bpm: c.get()?,
        explicit_status: c.get()?,
        catalog_num: c.get()?,
        mbz_recording_id: c.get()?,
        mbz_release_track_id: c.get()?,
        mbz_album_id: c.get()?,
        mbz_release_group_id: c.get()?,
        mbz_artist_id: c.get()?,
        mbz_album_artist_id: c.get()?,
        mbz_album_type: c.get()?,
        mbz_album_comment: c.get()?,
        rg_album_gain: c.get()?,
        rg_album_peak: c.get()?,
        rg_track_gain: c.get()?,
        rg_track_peak: c.get()?,
        tags: c.json()?,
        track_pid: c.get()?,
        album_id: c.get()?,
        genres: Vec::new(),
        credits: Vec::new(),
    })
}

/// An album's facts from `ALBUM_FACT_COLUMNS` selected from column `first` on; genres are left
/// empty.
pub fn album_facts_from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<AlbumFacts> {
    let mut c = Columns { row, at: first };
    Ok(AlbumFacts {
        name: c.get()?,
        embed_art_path: c.get::<Option<Vec<u8>>>()?.map(LibPath::from_bytes),
        album_artist_id: c.get()?,
        album_artist: c.get()?,
        max_year: c.get()?,
        min_year: c.get()?,
        date: c.get()?,
        max_original_year: c.get()?,
        min_original_year: c.get()?,
        original_date: c.get()?,
        release_date: c.get()?,
        compilation: c.get()?,
        comment: c.get()?,
        song_count: c.get()?,
        duration: c.real32()?,
        size: c.get()?,
        discs: c.json::<BTreeMap<i64, String>>()?,
        sort_album_name: c.get()?,
        sort_album_artist_name: c.get()?,
        order_album_name: c.get()?,
        order_album_artist_name: c.get()?,
        catalog_num: c.get()?,
        mbz_album_id: c.get()?,
        mbz_album_artist_id: c.get()?,
        mbz_album_type: c.get()?,
        mbz_album_comment: c.get()?,
        mbz_release_group_id: c.get()?,
        folder_ids: c.json()?,
        explicit_status: c.get()?,
        rg_album_gain: c.get()?,
        rg_album_peak: c.get()?,
        genre: c.get()?,
        tags: c.json()?,
        credits: c.json()?,
        genres: Vec::new(),
    })
}

pub fn artist_facts_from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<ArtistFacts> {
    let mut c = Columns { row, at: first };
    Ok(ArtistFacts {
        name: c.get()?,
        sort_artist_name: c.get()?,
        order_artist_name: c.get()?,
        mbz_artist_id: c.get()?,
    })
}
