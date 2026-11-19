//! The pure half of the MusicBrainz client: the query builders and the readers of its answers.
//! The HTTP half (the one-a-second gate and the cache) is
//! `octo::services::fingerprint::music_brainz_client`.

use serde_json::Value;

use crate::common::SongIdentity;
use crate::common::dotnet;
use crate::fingerprint::name_check::fold_forms;
use crate::fingerprint::track_match_comparer::TrackMatchComparer;
use crate::json::element::{
    ElementResult, enumerate_array, get_double, get_int32, get_string, try_get_property,
};

/// The search for a recording by name, with a length window of ten seconds either way when
/// the length is known. Every name goes through [`escape_query`], since a quote, a colon or a
/// slash in a title would otherwise change what the query means and the failure would read as
/// "no candidate".
pub fn build_recording_search_url(artist: &str, title: &str, duration_seconds: i32) -> String {
    let mut parts = Vec::new();
    if !dotnet::is_blank(title) {
        parts.push(format!("recording:\"{}\"", escape_query(title.trim())));
    }
    if !dotnet::is_blank(artist) {
        parts.push(format!("artist:\"{}\"", escape_query(artist.trim())));
    }
    if duration_seconds > 0 {
        let low = (duration_seconds - 10).max(0) * 1000;
        let high = (duration_seconds + 10) * 1000;
        parts.push(format!("dur:[{low} TO {high}]"));
    }
    format!(
        "recording/?query={}&fmt=json&limit=25",
        dotnet::escape_data_string(&parts.join(" AND "))
    )
}

/// Every character the query language reads as an operator, made literal.
pub fn escape_query(value: &str) -> String {
    const SPECIAL: &str = "+-&|!(){}[]^\"~*?:\\/";
    let mut sb = String::with_capacity(value.len() + 8);
    for ch in value.chars() {
        if SPECIAL.contains(ch) {
            sb.push('\\');
        }
        sb.push(ch);
    }
    sb
}

/// The quoting the recording lookup uses: backslashes and quotes only.
pub fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The relative URL the recording lookup asks, or None when the song cannot be asked for.
pub fn find_recording_url(artist: &str, title: &str, duration_seconds: i32) -> Option<String> {
    if dotnet::is_blank(artist) || dotnet::is_blank(title) || duration_seconds <= 0 {
        return None;
    }
    let query = format!(
        "recording:\"{}\" AND artist:\"{}\"",
        escape(title),
        escape(artist)
    );
    Some(format!(
        "recording/?query={}&fmt=json&limit=25",
        dotnet::escape_data_string(&query)
    ))
}

/// The search for one artist's recordings of one title, by the artist's MusicBrainz id. None when
/// the id is not a MusicBrainz id or the title is blank.
pub fn artist_recordings_url(artist_id: &str, title: &str) -> Option<String> {
    let id = artist_id.trim().to_lowercase();
    if !is_mbid(&id) || dotnet::is_blank(title) {
        return None;
    }
    let query = format!("arid:{id} AND recording:\"{}\"", escape(title.trim()));
    Some(format!(
        "recording/?query={}&fmt=json&limit=25",
        dotnet::escape_data_string(&query)
    ))
}

/// The recordings one page of an artist's search lists, MusicBrainz's largest page.
pub const SEARCH_PAGE: usize = 100;
/// The most pages of one artist's search asked before what is still unread proves nothing.
pub const MOST_SEARCH_PAGES: usize = 5;

/// The search of one artist's recordings of a title running `seconds`, from the `offset`th match:
/// by the artist's MusicBrainz id, the title's core ([`search_title`]) and a length window of 3 s
/// either way (the matcher's own), [`SEARCH_PAGE`] to a page. None when the id is not a MusicBrainz
/// id, the title is blank or no length is known.
pub fn artist_song_url(artist_id: &str, title: &str, seconds: i32, offset: usize) -> Option<String> {
    let id = artist_id.trim().to_lowercase();
    let core = search_title(title);
    if !is_mbid(&id) || dotnet::is_blank(&core) || seconds <= 0 {
        return None;
    }
    let low = (seconds - 3).max(0) * 1000;
    let high = (seconds + 3) * 1000;
    let query = format!(
        "arid:{id} AND recording:\"{}\" AND dur:[{low} TO {high}]",
        escape(&core)
    );
    let from = if offset > 0 {
        format!("&offset={offset}")
    } else {
        String::new()
    };
    Some(format!(
        "recording/?query={}&fmt=json&limit={SEARCH_PAGE}{from}",
        dotnet::escape_data_string(&query)
    ))
}

/// Whether a dash or a bracket is one: the plain ones and the forms a catalog writes them in (the
/// dash family, full-width and CJK brackets), never read through NFKC, which would glue a sign
/// such as "™" onto its word as letters a search index does not hold.
fn opens_bracket(ch: char) -> bool {
    matches!(
        ch,
        '(' | '[' | '\u{FF08}' | '\u{FF3B}' | '\u{3010}' | '\u{3014}' | '\u{3016}'
    )
}

fn is_dash(ch: char) -> bool {
    matches!(ch, '-' | '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FF0D}')
}

/// The words a search of an artist's recordings asks a title by: the title as written, before its
/// first bracket after a space (" (", " [", or their full-width and CJK forms) or its first dash
/// between spaces (" - ", or a long dash), as [`crate::fingerprint::verification::core_title`]
/// cuts the folded title. A catalog title's version tail ("(Remastered 2009)", "- 2011 Remaster",
/// "(feat. X)") is in no MusicBrainz title, and a phrase search carrying it finds nothing; the
/// strict matcher judges the whole title against what the search finds. A title that is all tail
/// is asked as it is.
pub fn search_title(title: &str) -> String {
    let title = title.trim();
    let chars: Vec<(usize, char)> = title.char_indices().collect();
    let mut end = title.len();
    for (at, window) in chars.windows(2).enumerate() {
        let ((cut, ch), (_, next)) = (window[0], window[1]);
        if !ch.is_whitespace() {
            continue;
        }
        let dash_between = is_dash(next) && chars.get(at + 2).is_some_and(|(_, after)| after.is_whitespace());
        if opens_bracket(next) || dash_between {
            end = cut;
            break;
        }
    }
    let core = title[..end].trim();
    let asked = if core.is_empty() { title } else { core };
    asked.to_string()
}

/// Whether the pages read so far, this one from the `offset`th match, hold every match the
/// search counts: then nothing missing from them is missing from the artist's recordings.
pub fn search_pages_are_whole(root: &Value, offset: usize) -> bool {
    let listed = root
        .get("recordings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    root.get("count")
        .and_then(Value::as_u64)
        .is_none_or(|count| count <= (offset + listed) as u64)
}

/// A search answer cut to what [`artist_has_song`] and [`search_pages_are_whole`] read: its count,
/// and each recording's id, score, title, disambiguation, length, video flag, ISRCs and the ids
/// of its credited artists. None for an answer of any other shape (not an object, no list of
/// recording objects, a credit that is not a list of objects): it proves nothing, and is not kept.
pub fn trim_recordings(root: &Value) -> Option<Value> {
    let well_formed = root
        .get("recordings")
        .and_then(Value::as_array)
        .is_some_and(|recordings| {
            recordings.iter().all(|recording| {
                recording.is_object()
                    && recording.get("artist-credit").is_none_or(|credit| {
                        credit
                            .as_array()
                            .is_some_and(|entries| entries.iter().all(Value::is_object))
                    })
            })
        });
    if !well_formed {
        return None;
    }
    let keep = [
        "id",
        "score",
        "title",
        "disambiguation",
        "length",
        "video",
        "isrcs",
    ];
    let recordings: Vec<Value> = root
        .get("recordings")
        .and_then(Value::as_array)
        .map(|recordings| {
            recordings
                .iter()
                .map(|recording| {
                    let mut kept = serde_json::Map::new();
                    for field in keep {
                        if let Some(value) = recording.get(field) {
                            kept.insert(field.to_string(), value.clone());
                        }
                    }
                    let credit: Vec<Value> = recording
                        .get("artist-credit")
                        .and_then(Value::as_array)
                        .map(|credit| {
                            credit
                                .iter()
                                .map(|entry| {
                                    let id = entry
                                        .get("artist")
                                        .and_then(|artist| artist.get("id"))
                                        .cloned()
                                        .unwrap_or(Value::Null);
                                    serde_json::json!({ "artist": { "id": id } })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    kept.insert("artist-credit".into(), Value::Array(credit));
                    Value::Object(kept)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut trimmed = serde_json::Map::new();
    if let Some(count) = root.get("count") {
        trimmed.insert("count".into(), count.clone());
    }
    trimmed.insert("recordings".into(), Value::Array(recordings));
    Some(Value::Object(trimmed))
}

/// The relative URL of one artist by MusicBrainz id, or None for a blank id.
pub fn artist_lookup_url(mbid: &str) -> Option<String> {
    if dotnet::is_blank(mbid) {
        return None;
    }
    Some(format!(
        "artist/{}?fmt=json",
        dotnet::escape_data_string(mbid.trim())
    ))
}

/// The relative URL of the search for an artist by name or alias: the best three, or None for
/// a name with nothing to search by.
pub fn artist_search_url(name: &str) -> Option<String> {
    if SongIdentity::key(name).is_empty() {
        return None;
    }
    let escaped = escape_query(name.trim());
    let query = format!("artist:\"{escaped}\" OR alias:\"{escaped}\"");
    Some(format!(
        "artist/?query={}&limit=3&fmt=json",
        dotnet::escape_data_string(&query)
    ))
}

/// Where one artist is from, as a known two-letter country: `country`, else the first of
/// `area.iso-3166-1-codes`. Empty when MusicBrainz names no country, or names a region that is
/// not one ("XW", "XE").
pub fn artist_country(artist: &Value) -> String {
    let own = artist.get("country").and_then(Value::as_str);
    let area = artist
        .get("area")
        .and_then(|area| area.get("iso-3166-1-codes"))
        .and_then(Value::as_array)
        .and_then(|codes| codes.first())
        .and_then(Value::as_str);
    own.and_then(crate::common::countries::normalize)
        .or_else(|| area.and_then(crate::common::countries::normalize))
        .unwrap_or_default()
        .to_string()
}

/// The country of the artist a name search found: the one result scoring at least 90 whose
/// name, or one of whose aliases, is the same name as `name` ([`SongIdentity::key`]). Empty
/// when no result is that artist, or when two artists of that name both qualify: a near name is
/// another artist, a shared name cannot tell which is meant, and a wrong country is worse than
/// none.
pub fn searched_artist_country(root: &Value, name: &str) -> String {
    let wanted = SongIdentity::key(name);
    let Some(artists) = root.get("artists").and_then(Value::as_array) else {
        return String::new();
    };
    let same = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| SongIdentity::key(text) == wanted)
    };
    let mut found: Option<(&str, &Value)> = None;
    for artist in artists {
        let score = artist.get("score").and_then(Value::as_i64).unwrap_or(0);
        if score < 90 {
            continue;
        }
        let aliased = artist
            .get("aliases")
            .and_then(Value::as_array)
            .is_some_and(|aliases| aliases.iter().any(|alias| same(alias.get("name"))));
        if !(same(artist.get("name")) || aliased) {
            continue;
        }
        let id = artist.get("id").and_then(Value::as_str).unwrap_or("");
        match found {
            None => found = Some((id, artist)),
            Some((known, _)) if !id.is_empty() && known.eq_ignore_ascii_case(id) => {}
            Some(_) => return String::new(),
        }
    }
    found
        .map(|(_, artist)| artist_country(artist))
        .unwrap_or_default()
}

/// Whether a release date ("2009", "2009-09" or "2009-09-08") is earlier than a known one.
/// Only the part both dates have is compared, so "2009" is not earlier than "2009-09-08";
/// when that part is the same, the more precise date wins.
pub(crate) fn is_earlier_date(date: &str, known: &str) -> bool {
    let (date, known) = (date.as_bytes(), known.as_bytes());
    let shared = date.len().min(known.len());
    match date[..shared].cmp(&known[..shared]) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => date.len() > known.len(),
    }
}

/// The "isrcs" list of a recording lookup, each one normalized; invalid ones dropped.
pub fn parse_isrcs(root: &Value) -> ElementResult<Vec<String>> {
    let mut codes: Vec<String> = Vec::new();
    if let Some(isrcs @ Value::Array(_)) = try_get_property(root, "isrcs")? {
        for isrc in enumerate_array(isrcs)? {
            if let Value::String(text) = isrc
                && let Some(code) = SongIdentity::normalize_isrc(text)
                && !codes.contains(&code)
            {
                codes.push(code);
            }
        }
    }
    Ok(codes)
}

/// The one recording that is this song, this version, by this artist, at this length. Names are
/// read folded, a Chinese character written two ways read as one where that is safe.
pub fn pick(root: &Value, artist: &str, title: &str, duration_seconds: i32) -> ElementResult<Option<String>> {
    let artist = fold_forms(artist);
    pick_where(root, title, duration_seconds, |recording| {
        let mut credits: Vec<String> = Vec::new();
        if let Some(credit @ Value::Array(_)) = try_get_property(recording, "artist-credit")? {
            for entry in enumerate_array(credit)? {
                let name = match try_get_property(entry, "name")? {
                    Some(n) => get_string(n)?.unwrap_or(""),
                    None => "",
                };
                if !name.is_empty() {
                    credits.push(fold_forms(name));
                }
            }
        }
        Ok(TrackMatchComparer::artist_matches(
            &artist,
            &credits.join(" & "),
            &credits,
        ))
    })
}

/// The one recording by the artist with this MusicBrainz id that is this song, this version, at
/// this length: one of its credits names that very artist.
pub fn pick_by_artist(
    root: &Value,
    artist_id: &str,
    title: &str,
    duration_seconds: i32,
) -> ElementResult<Option<String>> {
    let wanted = artist_id.trim();
    pick_where(root, title, duration_seconds, |recording| {
        credits_artist(recording, wanted)
    })
}

/// Whether the artist with this MusicBrainz id has a recording of this song in a search answer:
/// one or more of its recordings pass [`matching_recordings`] for `title` at `duration_seconds`,
/// one of their credits naming that very artist, and R's codes `r_isrcs` do not rule them out.
/// They fit when R carries no code, when a matched recording carries one of R's, or when a
/// matched recording lists none; matched recordings that each list only other codes are another
/// recording that shares the title (an artist's own cover of a same-titled song).
pub fn artist_has_song(
    root: &Value,
    artist_id: &str,
    title: &str,
    duration_seconds: i32,
    r_isrcs: &[String],
) -> ElementResult<bool> {
    let wanted = artist_id.trim();
    if wanted.is_empty() || duration_seconds <= 0 {
        return Ok(false);
    }
    let matched = matching_recordings(root, title, duration_seconds, |recording| {
        credits_artist(recording, wanted)
    })?;
    if matched.is_empty() {
        return Ok(false);
    }
    let r_codes: Vec<String> = r_isrcs
        .iter()
        .filter_map(|code| SongIdentity::normalize_isrc(code))
        .collect();
    if r_codes.is_empty() {
        return Ok(true);
    }
    for recording in matched {
        let codes = parse_isrcs(recording)?;
        if codes.is_empty() || codes.iter().any(|code| r_codes.contains(code)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether one of a recording's credits names the artist with the MusicBrainz id `wanted`.
fn credits_artist(recording: &Value, wanted: &str) -> ElementResult<bool> {
    if let Some(credit @ Value::Array(_)) = try_get_property(recording, "artist-credit")? {
        for entry in enumerate_array(credit)? {
            let id = match try_get_property(entry, "artist")? {
                Some(artist) => match try_get_property(artist, "id")? {
                    Some(id) => get_string(id)?.unwrap_or(""),
                    None => "",
                },
                None => "",
            };
            if !id.is_empty() && id.eq_ignore_ascii_case(wanted) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The one recording [`matching_recordings`] gives by id (two spellings of one id are one): None
/// when none or several do.
fn pick_where(
    root: &Value,
    title: &str,
    duration_seconds: i32,
    credited: impl Fn(&Value) -> ElementResult<bool>,
) -> ElementResult<Option<String>> {
    // A HashSet with OrdinalIgnoreCase: the first spelling seen is kept.
    let mut ids: Vec<String> = Vec::new();
    for recording in matching_recordings(root, title, duration_seconds, credited)? {
        if let Some(id) = try_get_property(recording, "id")?
            && let Some(recording_id) = get_string(id)?.filter(|id| !id.is_empty())
            && !ids
                .iter()
                .any(|known| dotnet::eq_ignore_case(known, recording_id))
        {
            ids.push(recording_id.to_string());
        }
    }
    Ok(if ids.len() == 1 { ids.pop() } else { None })
}

/// Every recording of a search answer that scores at least 90, is not a video, runs within 3 s of
/// `duration_seconds`, has `title` as its title under the strict title rules (its disambiguation
/// read as a bracket, both read folded) and that `credited` lets through, in the answer's order.
fn matching_recordings<'a>(
    root: &'a Value,
    title: &str,
    duration_seconds: i32,
    credited: impl Fn(&Value) -> ElementResult<bool>,
) -> ElementResult<Vec<&'a Value>> {
    let Some(recordings @ Value::Array(_)) = try_get_property(root, "recordings")? else {
        return Ok(Vec::new());
    };
    let title = fold_forms(title);
    let strict = SongIdentity::strict_titles();

    let mut matched = Vec::new();
    for recording in enumerate_array(recordings)? {
        if let Some(score @ Value::Number(_)) = try_get_property(recording, "score")?
            && get_int32(score)? < 90
        {
            continue;
        }
        if let Some(Value::Bool(true)) = try_get_property(recording, "video")? {
            continue;
        }
        let Some(length @ Value::Number(_)) = try_get_property(recording, "length")? else {
            continue;
        };
        if (get_double(length)? / 1000.0 - f64::from(duration_seconds)).abs() > 3.0 {
            continue;
        }

        let name = match try_get_property(recording, "title")? {
            Some(t) => get_string(t)?.unwrap_or(""),
            None => "",
        };
        let disambiguation = match try_get_property(recording, "disambiguation")? {
            Some(d) => get_string(d)?.unwrap_or(""),
            None => "",
        };
        // A live take or a remix says so in its disambiguation, not always in its title.
        let described = if disambiguation.is_empty() {
            name.to_string()
        } else {
            format!("{name} ({disambiguation})")
        };
        if !SongIdentity::same_title(&title, &fold_forms(&described), Some(&strict)).is_same() {
            continue;
        }
        if !credited(recording)? {
            continue;
        }
        matched.push(recording);
    }
    Ok(matched)
}

// ---- links: the artists a YouTube channel's pages are linked to -----------------------------

/// The most links one URL lookup asks for, as MusicBrainz takes them.
pub const MOST_URL_RESOURCES: usize = 100;

/// The URL lookup of these links with the artists each is related to, every link a `resource`
/// value of its own, percent-encoded, at most [`MOST_URL_RESOURCES`], each once. None for no link.
pub fn url_lookup_url(links: &[String]) -> Option<String> {
    let mut asked: Vec<&str> = Vec::new();
    for link in links.iter().map(|link| link.trim()) {
        if !link.is_empty() && !asked.contains(&link) && asked.len() < MOST_URL_RESOURCES {
            asked.push(link);
        }
    }
    if asked.is_empty() {
        return None;
    }
    let resources: Vec<String> = asked
        .iter()
        .map(|link| format!("resource={}", dotnet::escape_data_string(link)))
        .collect();
    Some(format!("url?{}&inc=artist-rels&fmt=json", resources.join("&")))
}

/// The artists a URL lookup's links are related to as their YouTube or YouTube Music pages, by
/// lower-case MusicBrainz id, each once, in the answer's order. Both answers: one link's lookup
/// is the url object itself, several links' is `{"url-count": N, "urls": [...]}`. A relation of
/// another kind, one that ended, or one to anything but an artist links nothing.
pub fn parse_url_artists(root: &Value) -> Vec<String> {
    let urls: Vec<&Value> = match root.get("urls").and_then(Value::as_array) {
        Some(urls) => urls.iter().collect(),
        None if root.get("resource").is_some() => vec![root],
        None => Vec::new(),
    };
    let mut artists: Vec<String> = Vec::new();
    for relation in urls
        .iter()
        .filter_map(|url| url.get("relations").and_then(Value::as_array))
        .flatten()
    {
        let kind = relation.get("type").and_then(Value::as_str).unwrap_or("");
        let to_artist = relation.get("target-type").and_then(Value::as_str) == Some("artist");
        let ended = relation.get("ended").and_then(Value::as_bool) == Some(true);
        if !matches!(kind, "youtube" | "youtube music") || !to_artist || ended {
            continue;
        }
        let Some(id) = relation
            .get("artist")
            .and_then(|artist| artist.get("id"))
            .and_then(Value::as_str)
            .map(|id| id.trim().to_lowercase())
            .filter(|id| is_mbid(id))
        else {
            continue;
        };
        if !artists.contains(&id) {
            artists.push(id);
        }
    }
    artists
}

// ---- artists by name, and the credits of recordings -----------------------------------------

/// One MusicBrainz artist: its id and the name MusicBrainz spells it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MusicBrainzArtist {
    pub id: String,
    pub name: String,
}

/// One artist of a recording's credit, and the words that join it to the next ("" for the
/// last, which MusicBrainz leaves out).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreditPart {
    pub name: String,
    #[serde(default)]
    pub join_phrase: String,
}

/// The search for artists by a name, under their name or any alias.
pub fn artists_named_url(name: &str) -> String {
    let wanted = escape_query(name.trim());
    let query = format!("artist:\"{wanted}\" OR alias:\"{wanted}\"");
    format!(
        "artist/?query={}&fmt=json&limit=25",
        dotnet::escape_data_string(&query)
    )
}

/// The artists of a search answer named `name`, by their name or one of their aliases, read the
/// way Octo reads names (case, accents, "&" and "and" aside). The search ranks near matches
/// alongside, and a resemblance is somebody else, so those are dropped.
pub fn parse_artists_named(root: &Value, name: &str) -> Vec<MusicBrainzArtist> {
    let wanted = SongIdentity::key(name);
    let mut found: Vec<MusicBrainzArtist> = Vec::new();
    if wanted.is_empty() {
        return found;
    }
    let Some(artists) = root.get("artists").and_then(Value::as_array) else {
        return found;
    };
    let text =
        |value: &Value, field: &str| value.get(field).and_then(Value::as_str).unwrap_or("").to_string();
    for artist in artists {
        let id = text(artist, "id");
        let artist_name = text(artist, "name");
        if id.is_empty() || found.iter().any(|known| known.id.eq_ignore_ascii_case(&id)) {
            continue;
        }
        let by_name = SongIdentity::key(&artist_name) == wanted;
        let by_alias = artist
            .get("aliases")
            .and_then(Value::as_array)
            .is_some_and(|aliases| {
                aliases
                    .iter()
                    .any(|alias| SongIdentity::key(&text(alias, "name")) == wanted)
            });
        if by_name || by_alias {
            found.push(MusicBrainzArtist {
                id,
                name: artist_name,
            });
        }
    }
    found
}

/// Whether `id` looks like a MusicBrainz id, so it can go into a query as it is.
pub fn is_mbid(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// One search for the credits of up to 100 recordings by id. Ids that are not MusicBrainz ids
/// are left out.
pub fn recording_credits_url(ids: &[String]) -> Option<String> {
    let ids: Vec<String> = ids
        .iter()
        .filter(|id| is_mbid(id))
        .map(|id| id.to_lowercase())
        .collect();
    if ids.is_empty() {
        return None;
    }
    let query = format!("rid:({})", ids.join(" OR "));
    Some(format!(
        "recording/?query={}&fmt=json&limit=100",
        dotnet::escape_data_string(&query)
    ))
}

/// Each recording of a search answer with its artist credit, by lowercase id.
pub fn parse_recording_credits(root: &Value) -> std::collections::HashMap<String, Vec<CreditPart>> {
    let mut credits = std::collections::HashMap::new();
    let Some(recordings) = root.get("recordings").and_then(Value::as_array) else {
        return credits;
    };
    for recording in recordings {
        let Some(id) = recording
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let parts: Vec<CreditPart> = recording
            .get("artist-credit")
            .and_then(Value::as_array)
            .map(|credit| {
                credit
                    .iter()
                    .filter_map(|entry| {
                        let name = entry.get("name").and_then(Value::as_str).or_else(|| {
                            entry
                                .get("artist")
                                .and_then(|artist| artist.get("name"))
                                .and_then(Value::as_str)
                        })?;
                        Some(CreditPart {
                            name: name.to_string(),
                            join_phrase: entry
                                .get("joinphrase")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        credits.insert(id.to_lowercase(), parts);
    }
    credits
}

#[cfg(test)]
#[path = "music_brainz_client_tests.rs"]
mod tests;

/// The lookup of one recording with every release it is on and their groups: what the music
/// database says the recording is, beyond what AcoustID sends.
pub fn recording_facts_url(recording_id: &str) -> Option<String> {
    is_mbid(recording_id).then(|| {
        format!(
            "recording/{}?inc=releases+release-groups&fmt=json",
            dotnet::escape_data_string(recording_id)
        )
    })
}

/// A recording lookup's title, disambiguation, length and releases (each with its status and
/// its group's title and secondary types).
pub fn parse_recording_facts(
    root: &Value,
) -> ElementResult<crate::fingerprint::recording_identity::RecordingFacts> {
    use crate::fingerprint::recording_identity::{FactRelease, RecordingFacts};
    use crate::json::element::{str_prop, string_prop};

    let mut releases = Vec::new();
    if let Some(list @ Value::Array(_)) = try_get_property(root, "releases")? {
        for release in enumerate_array(list)? {
            let group = try_get_property(release, "release-group")?;
            let mut secondary = Vec::new();
            if let Some(group) = group
                && let Some(types @ Value::Array(_)) = try_get_property(group, "secondary-types")?
            {
                for kind in enumerate_array(types)? {
                    if let Some(kind) = get_string(kind)? {
                        secondary.push(kind.to_string());
                    }
                }
            }
            releases.push(FactRelease {
                title: str_prop(release, "title")?.unwrap_or("").to_string(),
                status: string_prop(release, "status")?,
                group_title: match group {
                    Some(group) => string_prop(group, "title")?,
                    None => None,
                },
                group_secondary_types: secondary,
            });
        }
    }
    let length_ms = match try_get_property(root, "length")? {
        Some(length @ Value::Number(_)) => Some(get_double(length)? as i64).filter(|ms| *ms > 0),
        _ => None,
    };
    Ok(RecordingFacts {
        recording_id: str_prop(root, "id")?.unwrap_or("").to_string(),
        title: str_prop(root, "title")?.unwrap_or("").to_string(),
        disambiguation: string_prop(root, "disambiguation")?.filter(|text| !dotnet::is_blank(text)),
        length_ms,
        releases,
    })
}
