//! Navidrome's participants (`model/participants.go`, `model/metadata/map_participants.go`).

use std::collections::{BTreeMap, HashSet};

use super::clean::{Tags, dedupe_non_empty, pair_parts, values};
use super::mappings::{Mappings, TagConf};
use super::text::{for_sorting_no_article, title_case};
use crate::facts::ArtistCredit;
use crate::ids::{TagLookup, UNKNOWN_ARTIST, VARIOUS_ARTISTS, artist_id, go_parse_bool};

/// Navidrome's `consts.VariousArtistsID`.
pub(super) const VARIOUS_ARTISTS_ID: &str = "63sqASlAfjbGMuLP4JhnZU";
/// Navidrome's `consts.VariousArtistsMbzId`.
pub(super) const VARIOUS_ARTISTS_MBID: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

/// Credits by role name, roles in byte order, Navidrome's order inside a role.
pub(super) type Participants = BTreeMap<String, Vec<ArtistCredit>>;

/// Navidrome's `roleMappings`: the role, its name tag, its sort tag, its MusicBrainz id tag.
const ROLE_TAGS: [(&str, &str, Option<&str>, &str); 10] = [
    (
        "composer",
        "composer",
        Some("composersort"),
        "musicbrainz_composerid",
    ),
    (
        "lyricist",
        "lyricist",
        Some("lyricistsort"),
        "musicbrainz_lyricistid",
    ),
    ("conductor", "conductor", None, "musicbrainz_conductorid"),
    ("arranger", "arranger", None, "musicbrainz_arrangerid"),
    ("director", "director", None, "musicbrainz_directorid"),
    ("producer", "producer", None, "musicbrainz_producerid"),
    ("engineer", "engineer", None, "musicbrainz_engineerid"),
    ("mixer", "mixer", None, "musicbrainz_mixerid"),
    ("remixer", "remixer", None, "musicbrainz_remixerid"),
    ("djmixer", "djmixer", None, "musicbrainz_djmixerid"),
];

/// Navidrome's `Participants.add`: credits under `role`, skipping an artist id and sub-role
/// already there.
pub(super) fn add(participants: &mut Participants, role: &str, credits: Vec<ArtistCredit>) {
    let mut list = participants.remove(role).unwrap_or_default();
    let mut seen: HashSet<String> = list
        .iter()
        .map(|credit| format!("{}{}", credit.artist_id, credit.sub_role))
        .collect();
    for mut credit in credits {
        if seen.insert(format!("{}{}", credit.artist_id, credit.sub_role)) {
            credit.role = role.to_owned();
            list.push(credit);
        }
    }
    if !list.is_empty() {
        participants.insert(role.to_owned(), list);
    }
}

/// Navidrome's `Participants.First`: an empty credit when the role has none.
pub(super) fn first(participants: &Participants, role: &str) -> ArtistCredit {
    participants
        .get(role)
        .and_then(|list| list.first())
        .cloned()
        .unwrap_or_default()
}

/// Every credit, grouped by role in byte order.
pub(super) fn credits_of(participants: &Participants) -> Vec<ArtistCredit> {
    participants.values().flatten().cloned().collect()
}

/// Navidrome's `mapParticipants`.
pub(super) fn map_participants(tags: &Tags, mappings: &Mappings, articles: &str) -> Participants {
    let mut participants = Participants::new();
    let artists = parse_artists(
        tags,
        mappings,
        articles,
        [
            "artist",
            "artists",
            "artistsort",
            "artistssort",
            "musicbrainz_artistid",
        ],
    );
    add(&mut participants, "artist", artists.clone());

    let mut album_artists = parse_artists(
        tags,
        mappings,
        articles,
        [
            "albumartist",
            "albumartists",
            "albumartistsort",
            "albumartistssort",
            "musicbrainz_albumartistid",
        ],
    );
    if album_artists.len() == 1 && album_artists[0].name == UNKNOWN_ARTIST {
        album_artists = if go_parse_bool(tags.first("compilation")) {
            build_artists(
                &[VARIOUS_ARTISTS.to_owned()],
                &[],
                &[VARIOUS_ARTISTS_MBID.to_owned()],
                articles,
            )
        } else {
            artists
        };
    }
    add(&mut participants, "albumartist", album_artists);

    for (role, name_tag, sort_tag, mbid_tag) in ROLE_TAGS {
        let names = role_values(tags, mappings, name_tag);
        if !names.is_empty() {
            let sorts = sort_tag.map_or(&[][..], |tag| values(tags, tag));
            let credits = build_artists(&names, sorts, values(tags, mbid_tag), articles);
            add(&mut participants, role, credits);
        }
    }

    performers(&mut participants, tags, mappings, articles);
    sync_missing_mbids(&mut participants);
    participants
}

/// Navidrome's `parseArtists` over the single, multi, sort, multi sort and id tags.
fn parse_artists(
    tags: &Tags,
    mappings: &Mappings,
    articles: &str,
    [name, names, sort, sorts, mbid]: [&str; 5],
) -> Vec<ArtistCredit> {
    let mut name_values = artist_values(tags, mappings, name, names);
    let sort_values = artist_values(tags, mappings, sort, sorts);
    if name_values.is_empty() {
        name_values = vec![UNKNOWN_ARTIST.to_owned()];
    }
    build_artists(&name_values, &sort_values, values(tags, mbid), articles)
}

/// Navidrome's `buildArtists`: sort names and ids by position.
fn build_artists(names: &[String], sorts: &[String], mbids: &[String], articles: &str) -> Vec<ArtistCredit> {
    names
        .iter()
        .enumerate()
        .map(|(at, name)| ArtistCredit {
            role: String::new(),
            sub_role: String::new(),
            artist_id: artist_id(name),
            name: name.clone(),
            sort_name: sorts.get(at).cloned().unwrap_or_default(),
            order_name: for_sorting_no_article(name, articles),
            mbz_artist_id: mbids.get(at).cloned().unwrap_or_default(),
        })
        .collect()
}

/// Navidrome's `splitParticipantValues`.
fn split_participant_values(conf: &TagConf, found: &[String]) -> Vec<String> {
    if conf.split.as_ref().is_none_or(Vec::is_empty) {
        return found.to_vec();
    }
    dedupe_non_empty(conf.split_values(found))
}

/// Navidrome's `getRoleValues`.
fn role_values(tags: &Tags, mappings: &Mappings, role: &str) -> Vec<String> {
    let found = values(tags, role);
    if found.is_empty() {
        return Vec::new();
    }
    let conf = match mappings.main.get(role) {
        Some(conf) if conf.split.is_some() => conf,
        _ => &mappings.roles,
    };
    split_participant_values(&mappings.with_exceptions(role, conf), found)
}

/// Navidrome's `getArtistValues`: the multi tag as it is, else one single value split.
fn artist_values(tags: &Tags, mappings: &Mappings, single: &str, multi: &str) -> Vec<String> {
    let multi_values = values(tags, multi);
    if !multi_values.is_empty() {
        return multi_values.to_vec();
    }
    let single_values = values(tags, single);
    if single_values.len() != 1 {
        return single_values.to_vec();
    }
    let conf = match mappings.main.get(single) {
        Some(conf) if conf.split.is_some() => conf,
        _ => &mappings.artists,
    };
    split_participant_values(&mappings.with_exceptions(single, conf), single_values)
}

/// Navidrome's `processPerformers`: performer pairs as `performer` credits with the title-cased
/// key as sub-role, MusicBrainz ids handed out in order per sub-role.
fn performers(participants: &mut Participants, tags: &Tags, mappings: &Mappings, articles: &str) {
    let mut ids_by_role: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in values(tags, "musicbrainz_performerid") {
        let (key, value) = pair_parts(entry);
        ids_by_role
            .entry(title_case(key))
            .or_default()
            .push(value.to_owned());
    }
    let mut handed: BTreeMap<String, usize> = BTreeMap::new();
    let conf = mappings.with_exceptions("performer", &mappings.roles);
    for entry in values(tags, "performer") {
        let (key, value) = pair_parts(entry);
        let sub_role = title_case(key);
        for name in split_participant_values(&conf, &[value.to_owned()]) {
            let mbz_artist_id = match ids_by_role.get(&sub_role) {
                Some(ids) => {
                    let next = handed.entry(sub_role.clone()).or_insert(0);
                    match ids.get(*next) {
                        Some(id) => {
                            *next += 1;
                            id.clone()
                        }
                        None => String::new(),
                    }
                }
                None => String::new(),
            };
            let credit = ArtistCredit {
                role: String::new(),
                sub_role: sub_role.clone(),
                artist_id: artist_id(&name),
                order_name: for_sorting_no_article(&name, articles),
                name,
                sort_name: String::new(),
                mbz_artist_id,
            };
            add(participants, "performer", vec![credit]);
        }
    }
}

/// Navidrome's `syncMissingMbzIDs`: a credit with no MusicBrainz id takes the one an artist or
/// album artist of the same name has (the album artist's when both have one).
fn sync_missing_mbids(participants: &mut Participants) {
    let mut by_name: BTreeMap<String, String> = BTreeMap::new();
    for role in ["artist", "albumartist"] {
        for credit in participants.get(role).into_iter().flatten() {
            if !credit.mbz_artist_id.is_empty() {
                by_name.insert(credit.name.clone(), credit.mbz_artist_id.clone());
            }
        }
    }
    for credit in participants.values_mut().flatten() {
        if credit.mbz_artist_id.is_empty()
            && let Some(id) = by_name.get(&credit.name)
        {
            credit.mbz_artist_id = id.clone();
        }
    }
}
