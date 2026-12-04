//! Navidrome's `MediaFiles.ToAlbum` (`model/mediafile.go`) and `Album.SetTags`.

use std::collections::{BTreeMap, HashMap};

use super::clean::Tags;
use super::mappings::Mappings;
use super::participants::{Participants, VARIOUS_ARTISTS_ID, add, credits_of, first};
use crate::facts::AlbumFacts;
use crate::ids::{VARIOUS_ARTISTS, go_lower, tag_id};
use crate::path::LibPath;
use crate::read::AlbumSong;

/// An album's facts from its songs.
pub(super) fn album_of(songs: &[AlbumSong<'_>], mappings: &Mappings) -> AlbumFacts {
    if songs.is_empty() {
        return AlbumFacts::default();
    }
    let mut sorted: Vec<&AlbumSong<'_>> = songs.iter().collect();
    sorted.sort_by(|a, b| a.navidrome_path.as_bytes().cmp(b.navidrome_path.as_bytes()));

    let mut album = AlbumFacts {
        song_count: i64::try_from(songs.len()).unwrap_or(i64::MAX),
        discs: BTreeMap::from([(1, String::new())]),
        ..AlbumFacts::default()
    };
    let mut participants = Participants::new();
    let mut tag_list: Vec<(&str, &str)> = Vec::new();
    let mut years = Vec::with_capacity(songs.len());
    let mut original_years = Vec::with_capacity(songs.len());
    let mut dates = Vec::with_capacity(songs.len());
    let mut original_dates = Vec::with_capacity(songs.len());
    let mut release_dates = Vec::with_capacity(songs.len());
    let mut comments = Vec::with_capacity(songs.len());
    let mut album_ids = Vec::with_capacity(songs.len());
    let mut release_group_ids = Vec::with_capacity(songs.len());
    let mut gains = Vec::with_capacity(songs.len());
    let mut peaks = Vec::with_capacity(songs.len());
    let mut embed: Option<&LibPath> = None;
    let mut embed_disc = 0;

    for song in &sorted {
        let m = song.facts;
        album.name = m.album.clone();
        album.album_artist = m.album_artist.clone();
        album.album_artist_id = m.album_artist_id.clone();
        album.sort_album_name = m.sort_album_name.clone();
        album.sort_album_artist_name = m.sort_album_artist_name.clone();
        album.order_album_name = m.order_album_name.clone();
        album.order_album_artist_name = m.order_album_artist_name.clone();
        album.mbz_album_artist_id = m.mbz_album_artist_id.clone();
        album.mbz_album_type = m.mbz_album_type.clone();
        album.mbz_album_comment = m.mbz_album_comment.clone();
        album.catalog_num = m.catalog_num.clone();
        album.compilation = album.compilation || m.compilation;

        album.duration += m.duration;
        album.size += song.size;
        years.push(m.year);
        dates.push(m.date.as_str());
        original_years.push(m.original_year);
        original_dates.push(m.original_date.as_str());
        release_dates.push(m.release_date.as_str());
        gains.push(m.rg_album_gain);
        peaks.push(m.rg_album_peak);
        comments.push(m.comment.as_str());
        album_ids.push(m.mbz_album_id.as_str());
        release_group_ids.push(m.mbz_release_group_id.as_str());
        if m.disc_number > 0 {
            album.discs.insert(m.disc_number, m.disc_subtitle.clone());
        }
        for (name, values) in &m.tags {
            tag_list.extend(values.iter().map(|value| (name.as_str(), value.as_str())));
        }
        for credit in &m.credits {
            add(&mut participants, &credit.role, vec![credit.clone()]);
        }
        first_art_path(&mut embed, &mut embed_disc, song);
        if m.explicit_status == "c" && album.explicit_status != "e" {
            album.explicit_status = "c".to_owned();
        } else if m.explicit_status == "e" {
            album.explicit_status = "e".to_owned();
        }
    }

    album.embed_art_path = embed.cloned();
    album.tags = group_by_frequency(&tag_list);
    album.tags.retain(|name, _| mappings.is_album_level(name));
    let mut folder_ids: Vec<String> = Vec::new();
    for song in &sorted {
        if !folder_ids.iter().any(|id| id == song.folder_id) {
            folder_ids.push(song.folder_id.to_owned());
        }
    }
    album.folder_ids = folder_ids;
    album.date = all_or_nothing(&dates);
    album.original_date = all_or_nothing(&original_dates);
    album.release_date = all_or_nothing(&release_dates);
    (album.min_year, album.max_year) = min_max(&years);
    (album.min_original_year, album.max_original_year) = min_max(&original_years);
    album.comment = all_or_nothing(&comments);
    album.mbz_album_id = most_frequent(&album_ids);
    album.mbz_release_group_id = most_frequent(&release_group_ids);
    album.rg_album_gain = most_frequent_f64(&gains);
    album.rg_album_peak = most_frequent_f64(&peaks);
    fix_album_artist(&mut album, &participants);
    album.genres = album.tags.get("genre").cloned().unwrap_or_default();
    album.genre = album.genres.first().cloned().unwrap_or_default();
    album.credits = credits_of(&participants);
    album
}

/// Navidrome's `firstArtPath`: the song with a picture on the lowest disc, the lowest path on a
/// tie; a song with disc 0 replaces the pick while the pick's disc is 0.
fn first_art_path<'a>(current: &mut Option<&'a LibPath>, current_disc: &mut i64, song: &AlbumSong<'a>) {
    let m = song.facts;
    if !m.has_cover_art {
        return;
    }
    let path = song.navidrome_path;
    let take = if *current_disc == 0 || (m.disc_number < *current_disc && m.disc_number > 0) {
        true
    } else {
        m.disc_number == *current_disc && current.is_none_or(|now| path.as_bytes() < now.as_bytes())
    };
    if take {
        *current = Some(path);
        *current_disc = m.disc_number;
    }
}

/// Navidrome's `TagList.GroupByFrequency`: per tag, its values most frequent first, then first
/// seen; values that differ only in case count as one and show the last seen.
fn group_by_frequency(list: &[(&str, &str)]) -> Tags {
    let mut ids_by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut shown: HashMap<String, String> = HashMap::new();
    let mut first_seen: HashMap<String, usize> = HashMap::new();
    for (at, (name, value)) in list.iter().enumerate() {
        let name = go_lower(name);
        let id = tag_id(&name, value);
        let count = counts.entry(id.clone()).or_insert(0);
        if *count == 0 {
            ids_by_name.entry(name).or_default().push(id.clone());
        }
        *count += 1;
        shown.insert(id.clone(), (*value).to_owned());
        first_seen.entry(id).or_insert(at);
    }
    ids_by_name
        .into_iter()
        .map(|(name, mut ids)| {
            ids.sort_by(|a, b| counts[b].cmp(&counts[a]).then(first_seen[a].cmp(&first_seen[b])));
            let values = ids.iter().map(|id| shown[id].clone()).collect();
            (name, values)
        })
        .collect()
}

/// Navidrome's `allOrNothing`: the value when all songs share it, else empty.
fn all_or_nothing(items: &[&str]) -> String {
    match items.split_first() {
        Some((head, rest)) if rest.iter().all(|item| item == head) => (*head).to_owned(),
        _ => String::new(),
    }
}

/// Navidrome's `minMax`: the lowest year above 0 (0 when the first is 0 and none follow above
/// it), and the highest.
fn min_max(items: &[i64]) -> (i64, i64) {
    let Some(&start) = items.first() else {
        return (0, 0);
    };
    let (mut low, mut high) = (start, start);
    for &value in items {
        high = high.max(value);
        if low == 0 {
            low = value;
        } else if value > 0 {
            low = low.min(value);
        }
    }
    (low, high)
}

/// Navidrome's `slice.MostFrequent`: the non-empty value seen most, the first to reach the top
/// count on a tie.
fn most_frequent(items: &[&str]) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let (mut top, mut top_count) = ("", 0);
    for &item in items {
        if item.is_empty() {
            continue;
        }
        let count = counts.entry(item).or_insert(0);
        *count += 1;
        if *count > top_count {
            top = item;
            top_count = *count;
        }
    }
    top.to_owned()
}

/// Navidrome's `mostFrequentPtr`: the same over values that are present.
fn most_frequent_f64(items: &[Option<f64>]) -> Option<f64> {
    let mut counts: Vec<(f64, usize)> = Vec::new();
    let mut best: Option<(f64, usize)> = None;
    for value in items.iter().flatten() {
        let count = match counts.iter_mut().find(|(seen, _)| seen == value) {
            Some((_, count)) => {
                *count += 1;
                *count
            }
            None => {
                counts.push((*value, 1));
                1
            }
        };
        if best.is_none_or(|(_, top)| count > top) {
            best = Some((*value, count));
        }
    }
    best.map(|(value, _)| value)
}

/// Navidrome's `fixAlbumArtist`: a compilation credited to more than one album artist is
/// Various Artists; any other album with no album artist takes its first artist.
fn fix_album_artist(album: &mut AlbumFacts, participants: &Participants) {
    if !album.compilation {
        if album.album_artist_id.is_empty() {
            let artist = first(participants, "artist");
            album.album_artist_id = artist.artist_id;
            album.album_artist = artist.name;
        }
        return;
    }
    let mut ids: Vec<&str> = participants
        .get("albumartist")
        .into_iter()
        .flatten()
        .map(|credit| credit.artist_id.as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() > 1 {
        album.album_artist = VARIOUS_ARTISTS.to_owned();
        album.album_artist_id = VARIOUS_ARTISTS_ID.to_owned();
    }
}
