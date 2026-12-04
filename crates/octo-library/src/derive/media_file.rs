//! Navidrome's `ToMediaFile` (`model/metadata/map_mediafile.go` and `persistent_ids.go`).

use super::clean::{Tags, clean, pair_parts, values};
use super::go_layer::GoLayer;
use super::mappings::Mappings;
use super::participants::{Participants, credits_of, first, map_participants};
use super::text::{date_year, for_sorting, for_sorting_no_article, go_atoi, nullable_float, tag_number};
use crate::facts::SongFacts;
use crate::ids::{
    PidInput, TagLookup, UNKNOWN_ALBUM, UNKNOWN_ARTIST, VARIOUS_ARTISTS, album_id, go_lower, go_parse_bool,
    track_pid,
};
use crate::lyrics::{list_json, parse_embedded};
use crate::path::LibPath;
use crate::read::DeriveInput;
use crate::rules::{LibraryRules, NavidromeSettings};

/// A song's facts from its stored read.
pub(super) fn song_facts(
    input: &DeriveInput<'_>,
    settings: &NavidromeSettings,
    rules: &LibraryRules,
    mappings: &Mappings,
) -> SongFacts {
    let layer = GoLayer::from_raw(input.raw);
    let tags = clean(&layer.tags, mappings);
    let articles = settings.ignored_articles.as_str();
    let path = input.navidrome_path;

    let title = title_of(&tags, path);
    let album = match tags.first("album") {
        "" => UNKNOWN_ALBUM.to_owned(),
        album => album.to_owned(),
    };
    let compilation = go_parse_bool(tags.first("compilation"));
    let bpm = nullable_float(tags.first("bpm"))
        .map(f64::round)
        .filter(|rounded| *rounded > 0.0 && *rounded <= f64::from(i32::MAX))
        .map(|rounded| rounded as i64);

    let mut song_tags = tags.clone();
    map_movement_numbers(&tags, &mut song_tags);
    let (date, original_date, release_date) = map_dates(&tags);

    let participants = map_participants(&tags, mappings, articles);
    let artist = display_name(&tags, "artist", "artists", &settings.artist_joiner)
        .unwrap_or_else(|| UNKNOWN_ARTIST.to_owned());
    let album_artist = album_artist_name(&tags, &participants, &settings.artist_joiner, compilation);

    let pid_input = PidInput {
        library_id: input.navidrome_library_id,
        path,
        title: &title,
        album_artist: &album_artist,
        release_date: &release_date,
        tags: &tags,
    };
    let track_pid = track_pid(&pid_input, rules);
    let album_id = album_id(&pid_input, rules);

    let lead_artist = first(&participants, "artist");
    let lead_album_artist = first(&participants, "albumartist");
    for (name, conf) in &mappings.main {
        if !conf.album {
            song_tags.remove(name);
        }
    }
    let genres = values(&song_tags, "genre").to_vec();
    let ext = path.go_ext();
    let suffix = go_lower(&String::from_utf8_lossy(ext.strip_prefix(b".").unwrap_or(ext)));

    SongFacts {
        artist,
        artist_id: lead_artist.artist_id,
        album_artist,
        album_artist_id: lead_album_artist.artist_id,
        has_cover_art: layer.has_picture,
        track_number: tuple_number(&tags, "track"),
        disc_number: tuple_number(&tags, "disc"),
        disc_subtitle: tags.first("discsubtitle").to_owned(),
        year: date_year(&date),
        date,
        original_year: date_year(&original_date),
        original_date,
        release_year: date_year(&release_date),
        release_date,
        suffix,
        duration: layer.duration_ms as f32 / 1000.0,
        bit_rate: layer.bit_rate,
        sample_rate: layer.sample_rate,
        bit_depth: (layer.bit_depth > 0).then_some(layer.bit_depth),
        channels: layer.channels,
        codec: layer.codec.clone(),
        genre: genres.first().cloned().unwrap_or_default(),
        sort_title: tags.first("titlesort").to_owned(),
        sort_album_name: tags.first("albumsort").to_owned(),
        sort_artist_name: lead_artist.sort_name,
        sort_album_artist_name: lead_album_artist.sort_name,
        order_title: for_sorting(&title),
        order_album_name: for_sorting_no_article(&album, articles),
        order_artist_name: lead_artist.order_name,
        order_album_artist_name: lead_album_artist.order_name,
        title,
        album,
        compilation,
        comment: tags.first("comment").to_owned(),
        lyrics: lyrics_json(&tags),
        bpm,
        explicit_status: explicit_status(tags.first("explicitstatus")).to_owned(),
        catalog_num: tags.first("catalognumber").to_owned(),
        mbz_recording_id: tags.first("musicbrainz_recordingid").to_owned(),
        mbz_release_track_id: tags.first("musicbrainz_trackid").to_owned(),
        mbz_album_id: tags.first("musicbrainz_albumid").to_owned(),
        mbz_release_group_id: tags.first("musicbrainz_releasegroupid").to_owned(),
        mbz_artist_id: String::new(),
        mbz_album_artist_id: String::new(),
        mbz_album_type: tags.first("releasetype").to_owned(),
        mbz_album_comment: String::new(),
        rg_album_gain: map_gain(&tags, "replaygain_album_gain", "r128_album_gain"),
        rg_album_peak: nullable_float(tags.first("replaygain_album_peak")),
        rg_track_gain: map_gain(&tags, "replaygain_track_gain", "r128_track_gain"),
        rg_track_peak: nullable_float(tags.first("replaygain_track_peak")),
        tags: song_tags,
        track_pid,
        album_id,
        genres,
        credits: credits_of(&participants),
    }
}

/// The album id of one read under each rule: the inputs `song_facts` gives `album_id`,
/// computed once.
pub(super) fn album_ids(
    input: &DeriveInput<'_>,
    settings: &NavidromeSettings,
    candidates: &[LibraryRules],
    mappings: &Mappings,
) -> Vec<String> {
    let layer = GoLayer::from_raw(input.raw);
    let tags = clean(&layer.tags, mappings);
    let path = input.navidrome_path;
    let title = title_of(&tags, path);
    let compilation = go_parse_bool(tags.first("compilation"));
    let (_, _, release_date) = map_dates(&tags);
    let participants = map_participants(&tags, mappings, settings.ignored_articles.as_str());
    let album_artist = album_artist_name(&tags, &participants, &settings.artist_joiner, compilation);
    let pid_input = PidInput {
        library_id: input.navidrome_library_id,
        path,
        title: &title,
        album_artist: &album_artist,
        release_date: &release_date,
        tags: &tags,
    };
    candidates
        .iter()
        .map(|rules| album_id(&pid_input, rules))
        .collect()
}

/// The title tag, else the file's base name.
fn title_of(tags: &Tags, path: &LibPath) -> String {
    match tags.first("title") {
        "" => String::from_utf8_lossy(path.go_base_name()).into_owned(),
        title => title.to_owned(),
    }
}

/// The album artist `ToMediaFile` shows: the album artist tags joined, else the first album
/// artist credit, else Various Artists for a compilation and Unknown Artist for the rest.
fn album_artist_name(tags: &Tags, participants: &Participants, joiner: &str, compilation: bool) -> String {
    display_name(tags, "albumartist", "albumartists", joiner)
        .or_else(|| Some(first(participants, "albumartist").name).filter(|name| !name.is_empty()))
        .unwrap_or_else(|| {
            if compilation {
                VARIOUS_ARTISTS.to_owned()
            } else {
                UNKNOWN_ARTIST.to_owned()
            }
        })
}

/// Navidrome's `NumAndTotal`, the number only.
fn tuple_number(tags: &Tags, name: &str) -> i64 {
    match tags.first(name) {
        "" => 0,
        value => tag_number(value.split('/').next().unwrap_or("")),
    }
}

/// Navidrome's `mapGain`: the ReplayGain value without its `dB`, else the R128 value (Q7.8)
/// raised by 5 dB.
fn map_gain(tags: &Tags, replay_gain: &str, r128: &str) -> Option<f64> {
    if let Some(gain) = nullable_float(tags.first(replay_gain).replacen("dB", "", 1).trim()) {
        return Some(gain);
    }
    match tags.first(r128) {
        "" => None,
        q78 => go_atoi(q78).map(|value| value as f64 / 256.0 + 5.0),
    }
}

/// Navidrome's `mapExplicitStatusTag`.
fn explicit_status(value: &str) -> &'static str {
    match value {
        "1" | "4" => "e",
        "2" => "c",
        _ => "",
    }
}

/// Navidrome's `mapMovementNumbers`: `n/N` movement values split, the totals kept only when every
/// value has one and the file has no movement total of its own.
fn map_movement_numbers(tags: &Tags, song_tags: &mut Tags) {
    let found = values(tags, "movement");
    if !found.iter().any(|value| value.contains('/')) {
        return;
    }
    let mut numbers = Vec::with_capacity(found.len());
    let mut totals = Vec::with_capacity(found.len());
    let mut all_have_totals = true;
    for value in found {
        match value.split_once('/') {
            Some((number, total)) => {
                numbers.push(number.to_owned());
                totals.push(total.to_owned());
            }
            None => {
                numbers.push(value.clone());
                totals.push(String::new());
                all_have_totals = false;
            }
        }
    }
    song_tags.insert("movement".to_owned(), numbers);
    if all_have_totals && values(tags, "movementtotal").is_empty() {
        song_tags.insert("movementtotal".to_owned(), totals);
    }
}

/// Navidrome's `mapDates`: (date, original date, release date). A file with an original date, no
/// release date and a date not before the original reads its date as the release date.
fn map_dates(tags: &Tags) -> (String, String, String) {
    let date = tags.first("recordingdate");
    let original = tags.first("originaldate");
    let release = tags.first("releasedate");
    if !original.is_empty() && release.is_empty() && date >= original {
        return (original.to_owned(), original.to_owned(), date.to_owned());
    }
    let date = [date, original, release]
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or("");
    (date.to_owned(), original.to_owned(), release.to_owned())
}

/// Navidrome's `mapDisplayName`: the single tag's values joined, else the multi tag's.
fn display_name(tags: &Tags, single: &str, multi: &str, joiner: &str) -> Option<String> {
    [single, multi]
        .into_iter()
        .map(|name| values(tags, name).join(joiner))
        .find(|joined| !joined.is_empty())
}

/// Navidrome's `mapLyrics`: each lyrics pair parsed under its language, empty ones left out, as
/// Navidrome's JSON; a pair that fails to parse is skipped.
fn lyrics_json(tags: &Tags) -> String {
    let mut list = Vec::new();
    for entry in values(tags, "lyrics") {
        let (lang, text) = pair_parts(entry);
        if let Ok(parsed) = parse_embedded(lang, text) {
            list.extend(parsed.into_iter().filter(|lyrics| !lyrics.is_empty()));
        }
    }
    list_json(&list)
}
