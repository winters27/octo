//! getArtistTopSongs, getTopChart and the standard getTopSongs, plus getCharts.

use octo_core::models::domain::Song;
use serde_json::{Map, Value, json};

use super::{
    Fields, SUBSONIC_NAMESPACE, SUBSONIC_VERSION, SubsonicReply, SubsonicResponseBuilder, envelope,
    subsonic_element,
};
use crate::xml::XElement;

/// What a ranked list says about itself. `chart`, `name` and `country` are set on a chart only,
/// so an artist's list goes out exactly as before charts had them.
#[derive(Debug, Clone, Default)]
pub struct TopSongsHeader<'a> {
    pub artist: Option<&'a str>,
    pub source: &'a str,
    pub chart: Option<&'a str>,
    pub name: Option<&'a str>,
    pub country: Option<&'a str>,
}

/// One ranked row: the song, its counts, and the caller's own library copy when there is one.
#[derive(Debug, Clone)]
pub struct RankedRow<'a> {
    pub rank: usize,
    pub song: &'a Song,
    pub plays: Option<i64>,
    pub listeners: Option<i64>,
    pub library: Option<&'a Value>,
}

/// One row of the standard getTopSongs: the caller's own library song as Navidrome described it
/// to them, or a song from outside the library.
#[derive(Debug, Clone)]
pub enum TopSongRow {
    Library(Value),
    Outside(Song),
}

/// One chart of getCharts.
#[derive(Debug, Clone)]
pub struct ChartChoiceRow {
    pub id: String,
    pub name: String,
    pub label: String,
    pub kind: &'static str,
    pub playlist: Option<String>,
    pub on: bool,
}

/// What getCharts says besides the charts: the country they are for, and the caller's own choices.
#[derive(Debug, Clone, Default)]
pub struct ChartsHeader<'a> {
    pub country: Option<&'a str>,
    /// The caller's own country, `auto` while they follow the server.
    pub setting: &'a str,
    pub pinned: &'a [String],
    /// The server's chart country, which `auto` follows.
    pub server: Option<&'a str>,
    /// Apple Music's countries.
    pub countries: &'a [String],
    pub max_pinned: usize,
}

impl SubsonicResponseBuilder {
    /// getArtistTopSongs and getTopChart: a ranked list, each entry a song with its rank, the
    /// Last.fm counts when there are any, and whether the caller's library has it. A library song
    /// is sent as Navidrome described it to the caller, so it plays from the library and keeps
    /// its heart and rating; an outside one in the shape every outside song has. Always JSON. The
    /// field names are a contract with the Octo apps.
    pub fn create_top_songs_response(
        &self,
        header: &TopSongsHeader<'_>,
        rows: &[RankedRow<'_>],
    ) -> SubsonicReply {
        let entries: Vec<Value> = rows
            .iter()
            .map(|row| {
                let song = match row.library {
                    Some(owned) => self.library_json(owned),
                    None => Value::Object(self.convert_song_to_json(row.song)),
                };
                json!({
                    "rank": row.rank,
                    "plays": row.plays,
                    "listeners": row.listeners,
                    "inLibrary": row.library.is_some(),
                    "song": song,
                })
            })
            .collect();
        let mut top = Map::new();
        top.insert(
            "artist".into(),
            header.artist.map_or(Value::Null, |a| Value::String(a.into())),
        );
        top.insert("source".into(), Value::String(header.source.into()));
        if let Some(chart) = header.chart {
            top.insert("chart".into(), Value::String(chart.into()));
            top.insert(
                "name".into(),
                header.name.map_or(Value::Null, |n| Value::String(n.into())),
            );
            top.insert(
                "country".into(),
                header.country.map_or(Value::Null, |c| Value::String(c.into())),
            );
        }
        top.insert("entry".into(), Value::Array(entries));
        self.create_json_response(json!({
            "status": "ok",
            "version": SUBSONIC_VERSION,
            "type": "octo",
            "openSubsonic": true,
            "topSongs": Value::Object(top),
        }))
    }

    /// getCharts: every chart the country has, Popular right now first, then Best New Songs and
    /// Trending Songs, then the genres in Apple's order; `playlist` is the chart's playlist for
    /// this listener while it is one. The header says the listener's own country and pinned
    /// ones, the server's, and Apple's countries to pick from. Always JSON.
    pub fn create_charts_response(
        &self,
        header: &ChartsHeader<'_>,
        charts: &[ChartChoiceRow],
    ) -> SubsonicReply {
        let rows: Vec<Value> = charts
            .iter()
            .map(|chart| {
                let mut row = Map::new();
                row.insert("id".into(), Value::String(chart.id.clone()));
                row.insert("name".into(), Value::String(chart.name.clone()));
                row.insert("label".into(), Value::String(chart.label.clone()));
                row.insert("kind".into(), Value::String(chart.kind.into()));
                if let Some(playlist) = &chart.playlist {
                    row.insert("playlist".into(), Value::String(playlist.clone()));
                }
                row.insert("on".into(), Value::Bool(chart.on));
                Value::Object(row)
            })
            .collect();
        self.create_json_response(json!({
            "status": "ok",
            "version": SUBSONIC_VERSION,
            "type": "octo",
            "openSubsonic": true,
            "charts": {
                "country": header.country,
                "setting": header.setting,
                "pinned": header.pinned,
                "serverCountry": header.server,
                "countries": header.countries,
                "maxPinned": header.max_pinned,
                "chart": rows,
            },
        }))
    }

    /// The standard Subsonic getTopSongs, answered by Octo: `topSongs` holding one `song` per
    /// row, in rank order, in the format asked for. A library song goes out as Navidrome sent it
    /// (in XML its fields as attributes and its lists as child elements, the shape Navidrome's
    /// own XML has), an outside song in the shape every outside song has.
    pub fn create_standard_top_songs_response(&self, format: &str, rows: &[TopSongRow]) -> SubsonicReply {
        if format == "json" {
            let songs: Vec<Value> = rows
                .iter()
                .map(|row| match row {
                    TopSongRow::Library(library) => self.library_json(library),
                    TopSongRow::Outside(song) => Value::Object(self.convert_song_to_json(song)),
                })
                .collect();
            return self.create_json_response(json!({
                "status": "ok",
                "version": SUBSONIC_VERSION,
                "openSubsonic": true,
                "topSongs": { "song": songs },
            }));
        }
        let mut top = subsonic_element("topSongs");
        for row in rows {
            top.push(match row {
                TopSongRow::Library(library) => self.library_xml_of(library, "song"),
                TopSongRow::Outside(song) => self.convert_song_to_xml(song, Some(SUBSONIC_NAMESPACE)),
            });
        }
        SubsonicReply::xml(&envelope("ok").attr("openSubsonic", "true").child(top))
    }
}

/// What "Popular right now" says it is, in apps that show a playlist's comment.
pub const POPULAR_COMMENT: &str =
    "The most played songs right now, made by Octo. Songs you have play from your library.";

/// What a chart list says it is: Popular right now's words, and the same for the others.
/// `kind` is `overall`, `new`, `trending` or `genre`; `genre` names the genre; `country` names a
/// pinned country's list's country.
pub fn chart_playlist_comment(kind: &str, genre: &str, country: Option<&str>) -> String {
    const TAIL: &str = ", made by Octo. Songs you have play from your library.";
    let place = country.map_or_else(String::new, |c| format!(" in {}", c.trim()));
    match kind {
        "new" => format!("The best new songs of the week{place}{TAIL}"),
        "trending" => format!("The songs catching on this week{place}{TAIL}"),
        "genre" => format!("The most played {} songs right now{place}{TAIL}", genre.trim()),
        _ if country.is_some() => format!("The most played songs right now{place}{TAIL}"),
        _ => POPULAR_COMMENT.to_string(),
    }
}

impl SubsonicResponseBuilder {
    /// A list of songs made for this answer (the family playlist): library songs as Navidrome
    /// described them to the listener, outside songs as [`Self::convert_song_to_json`] made them.
    /// In XML each song is an `entry`, written by the one row writer. The count and length are
    /// the rows'.
    pub fn create_chart_playlist_response(
        &self,
        format: &str,
        fields: Fields,
        entries: &[Value],
    ) -> SubsonicReply {
        let rows = entries.iter().map(|entry| self.value_row(entry, false)).collect();
        self.playlist_reply(format, fields, rows, false)
    }

    /// A chart list as made earlier: library songs as Navidrome described them then, outside songs
    /// as stored, each brought up to what its next play serves now; a row made for this answer
    /// ([`Self::convert_song_to_json_fresh`]) is taken as it is. The count and length are the
    /// rows'.
    pub fn create_stored_chart_playlist_response(
        &self,
        format: &str,
        fields: Fields,
        entries: &[Value],
    ) -> SubsonicReply {
        let rows = entries.iter().map(|entry| self.value_row(entry, true)).collect();
        self.playlist_reply(format, fields, rows, false)
    }
}

/// A library song Navidrome described in JSON, as the `song` element its XML would have held,
/// marked as the library's like every library row Octo passes on.
pub fn library_song_xml(song: &Value) -> XElement {
    let mut element = json_as_xml("song", song);
    element.set_attr("isExternal", "false");
    element
}

/// A Subsonic JSON object as the XML element the API writes for it: plain values as attributes,
/// an object as a child element, a list of objects as one child element each (`genres`,
/// `artists`), and a list of plain values as one child element each holding the value as text
/// (`isrc`).
pub fn json_as_xml(name: &str, value: &Value) -> XElement {
    let mut element = subsonic_element(name);
    let Value::Object(map) = value else {
        return element;
    };
    for (key, child) in map {
        match child {
            Value::Object(_) => element.push(json_as_xml(key, child)),
            Value::Array(items) => {
                for item in items {
                    if item.is_object() {
                        element.push(json_as_xml(key, item));
                    } else if let Some(text) = scalar(item) {
                        element.push(subsonic_element(key.as_str()).text(text));
                    }
                }
            }
            other => {
                if let Some(text) = scalar(other) {
                    element.set_attr(key.as_str(), text);
                }
            }
        }
    }
    element
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(true) => Some("true".into()),
        Value::Bool(false) => Some("false".into()),
        _ => None,
    }
}

#[cfg(test)]
#[path = "top_songs_tests.rs"]
mod tests;
