//! Parsing Subsonic search responses and merging local with external search results.

use std::collections::{HashMap, HashSet};

use octo_core::common::SongIdentity;
use octo_core::common::song_identity::SongRef;
use octo_core::models::domain::Song;
use octo_core::models::search::SearchResult;
use octo_core::models::subsonic::ExternalPlaylist;
use serde_json::Value;
use tracing::warn;

use crate::subsonic_response_builder::AlbumShape;
use crate::subsonic_response_builder::{
    Fields, SUBSONIC_NAMESPACE, SubsonicResponseBuilder, curator_artist_id, curator_artist_name, text_of,
};
use crate::xml::XElement;

/// One library row: a JSON object read from Navidrome's JSON, or an element read from its XML.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Json(Value),
    Xml(XElement),
}

impl Row {
    /// The JSON row, if this is one.
    pub fn as_json(&self) -> Option<&Value> {
        match self {
            Row::Json(value) => Some(value),
            Row::Xml(_) => None,
        }
    }

    /// The XML row, if this is one.
    pub fn as_xml(&self) -> Option<&XElement> {
        match self {
            Row::Xml(element) => Some(element),
            Row::Json(_) => None,
        }
    }

    pub fn into_json(self) -> Option<Value> {
        match self {
            Row::Json(value) => Some(value),
            Row::Xml(_) => None,
        }
    }

    pub fn into_xml(self) -> Option<XElement> {
        match self {
            Row::Xml(element) => Some(element),
            Row::Json(_) => None,
        }
    }
}

/// Songs, albums and artists, in that order.
pub type SearchRows = (Vec<Row>, Vec<Row>, Vec<Row>);

/// Handles parsing Subsonic API responses and merging local with external search results.
#[derive(Debug, Clone)]
pub struct SubsonicModelMapper {
    response_builder: SubsonicResponseBuilder,
}

impl SubsonicModelMapper {
    pub fn new(response_builder: SubsonicResponseBuilder) -> Self {
        Self { response_builder }
    }

    /// Parses a Subsonic search response and extracts songs, albums, and artists.
    ///
    /// A body it cannot read is logged and gives whatever rows were read before the problem.
    pub fn parse_search_response(&self, response_body: &[u8], content_type: Option<&str>) -> SearchRows {
        let mut rows: SearchRows = (Vec::new(), Vec::new(), Vec::new());
        if let Err(e) = self.read_search_response(response_body, content_type, &mut rows) {
            warn!("Error parsing Subsonic search response: {e}");
        }
        rows
    }

    fn read_search_response(
        &self,
        response_body: &[u8],
        content_type: Option<&str>,
        (songs, albums, artists): &mut SearchRows,
    ) -> Result<(), String> {
        let content = String::from_utf8_lossy(response_body);

        if content_type.is_some_and(|c| c.contains("json")) {
            let document: Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
            let root = document.as_object().ok_or("the JSON root is not an object")?;
            // Both envelopes: search2 and search3 are the same hijack, and a search2
            // relay answers under searchResult2. Reading only searchResult3 silently
            // dropped every local row for search2 clients.
            let Some(response) = root.get("subsonic-response") else {
                return Ok(());
            };
            let response = response.as_object().ok_or("subsonic-response is not an object")?;
            let Some(search_result) = response
                .get("searchResult3")
                .or_else(|| response.get("searchResult2"))
            else {
                return Ok(());
            };
            let search_result = search_result
                .as_object()
                .ok_or("the search result is not an object")?;
            for (name, list) in [("song", songs), ("album", albums), ("artist", artists)] {
                let Some(elements) = search_result.get(name) else {
                    continue;
                };
                let elements = elements.as_array().ok_or("a row list is not an array")?;
                for element in elements {
                    let row = self
                        .response_builder
                        .convert_subsonic_json_element(element, true)
                        .ok_or("a row is not an object")?;
                    list.push(Row::Json(row));
                }
            }
        } else {
            let root = XElement::parse(&content).map_err(|e| e.to_string())?;
            let ns = root.namespace.as_deref();
            // Descendants of the document: the root itself counts.
            let find = |name: &str| {
                if root.is(ns, name) {
                    Some(&root)
                } else {
                    root.first_descendant(ns, name)
                }
            };
            if let Some(search_result) = find("searchResult3").or_else(|| find("searchResult2")) {
                for song in search_result.elements_named(ns, "song") {
                    songs.push(Row::Xml(
                        self.response_builder.convert_subsonic_xml_element(song, "song"),
                    ));
                }
                for album in search_result.elements_named(ns, "album") {
                    albums.push(Row::Xml(
                        self.response_builder.convert_subsonic_xml_element(album, "album"),
                    ));
                }
                for artist in search_result.elements_named(ns, "artist") {
                    artists.push(Row::Xml(
                        self.response_builder
                            .convert_subsonic_xml_element(artist, "artist"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Merges local and external search results (songs, albums, artists, playlists).
    ///
    /// `trailing_local_songs`: library rows that follow the outside ones. Only a later page of
    /// a search has any: there the rest of the library comes after the outside songs page one
    /// started.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_search_results(
        &self,
        local_songs: Vec<Row>,
        local_albums: Vec<Row>,
        local_artists: Vec<Row>,
        external_result: &SearchResult,
        external_playlists: &[ExternalPlaylist],
        is_json: bool,
        trailing_local_songs: Option<Vec<Row>>,
        album_shape: AlbumShape,
    ) -> SearchRows {
        self.merge_search_results_with_aliases(
            local_songs,
            local_albums,
            local_artists,
            external_result,
            external_playlists,
            is_json,
            trailing_local_songs,
            album_shape,
            &SearchAliases::default(),
        )
    }

    /// Merges local and external search results while matching local own-language songs, albums,
    /// and artists against their catalog names so owned catalog duplicates are omitted.
    #[allow(clippy::too_many_arguments)]
    pub fn merge_search_results_with_aliases(
        &self,
        local_songs: Vec<Row>,
        local_albums: Vec<Row>,
        local_artists: Vec<Row>,
        external_result: &SearchResult,
        external_playlists: &[ExternalPlaylist],
        is_json: bool,
        trailing_local_songs: Option<Vec<Row>>,
        album_shape: AlbumShape,
        aliases: &SearchAliases,
    ) -> SearchRows {
        let trailing = trailing_local_songs.unwrap_or_default();
        if is_json {
            self.merge_search_results_json(
                local_songs,
                local_albums,
                local_artists,
                external_result,
                external_playlists,
                trailing,
                album_shape,
                aliases,
            )
        } else {
            self.merge_search_results_xml(
                local_songs,
                local_albums,
                local_artists,
                external_result,
                external_playlists,
                trailing,
                album_shape,
                aliases,
            )
        }
    }

    /// The library rows as [`Self::parse_search_response`] returns them, JSON or XML, as the
    /// merge reads them to leave out an outside song you already own.
    pub fn local_song_keys<'a>(local_songs: impl IntoIterator<Item = &'a Row>) -> LocalSongs {
        Self::local_song_keys_with_aliases(local_songs, &SearchAliases::default())
    }

    /// [`Self::local_song_keys`] with catalog-name aliases for own-language library songs.
    pub fn local_song_keys_with_aliases<'a>(
        local_songs: impl IntoIterator<Item = &'a Row>,
        aliases: &SearchAliases,
    ) -> LocalSongs {
        let mut local = LocalSongs::default();
        for song in local_songs {
            local.add_with_aliases(song, aliases);
        }
        local
    }

    /// True when `song` is one of the library rows behind `local`.
    pub fn is_listed(song: &Song, local: &LocalSongs) -> bool {
        local.has(song)
    }

    #[allow(clippy::too_many_arguments)]
    fn merge_search_results_json(
        &self,
        local_songs: Vec<Row>,
        local_albums: Vec<Row>,
        local_artists: Vec<Row>,
        external_result: &SearchResult,
        external_playlists: &[ExternalPlaylist],
        trailing_local_songs: Vec<Row>,
        album_shape: AlbumShape,
        aliases: &SearchAliases,
    ) -> SearchRows {
        // Local songs first, external (YouTube placeholder) after. The earlier
        // version flipped this to put externals first because Arpeggi's "play
        // artist radio" feature reused search3 with songCount=2000: locals
        // first would crowd externals out of its top-N. Now Arpeggi/Narjo
        // radio goes through getSimilarSongs2, so search3 is plain search and
        // users expect their owned tracks to top the results, with discovery
        // suggestions following.
        // An outside song you already own is not listed again under it.
        let owned = Self::local_song_keys_with_aliases(
            local_songs
                .iter()
                .chain(trailing_local_songs.iter())
                .filter(|row| matches!(row, Row::Json(_))),
            aliases,
        );
        let mut merged_songs = local_songs;
        merged_songs.extend(
            external_result
                .songs
                .iter()
                .filter(|s| !owned.has(s))
                .map(|s| Row::Json(Value::Object(self.response_builder.convert_song_to_json(s)))),
        );
        merged_songs.extend(trailing_local_songs);

        // Albums, deduplicated by artist+name so an album you own is not listed twice. An
        // outside album with an owned count was already weighed against the library and kept
        // (a one-song namesake does not hide its album), so the name does not drop it here.
        // Playlists follow, appearing as albums with genre "Playlist".
        let mut local_album_index = HashMap::new();
        for (index, album) in local_albums.iter().enumerate() {
            let Row::Json(Value::Object(dict)) = album else {
                continue;
            };
            let artist = text(dict, "artist");
            let name = text(dict, "name");
            if let Some(key) = album_key(artist.as_deref(), name.as_deref()) {
                local_album_index.entry(key.clone()).or_insert(index);
                aliases.album_alias_indices(&key, index, &mut local_album_index);
            }
        }

        let mut merged_albums = local_albums;
        for album in &external_result.albums {
            let key = album_key(Some(&album.artist), Some(&album.title));
            let fields = self.response_builder.convert_album_to_json_as(album, album_shape);
            if let Some(index) = key.as_ref().and_then(|key| local_album_index.get(key))
                && let Some(Row::Json(Value::Object(dict))) = merged_albums.get_mut(*index)
            {
                copy_json_cover(&fields, dict);
            }
            if album.owned_count.is_some()
                || key
                    .as_ref()
                    .is_none_or(|key| !local_album_index.contains_key(key))
            {
                merged_albums.push(Row::Json(Value::Object(fields)));
            }
        }
        merged_albums.extend(
            external_playlists
                .iter()
                .map(|p| Row::Json(Value::Object(convert_playlist_to_album_json(p)))),
        );

        // Deduplicate artists by name - prefer local artists over external ones. A local
        // artist with no picture keeps the external card's artwork.
        let mut local_artist_index = HashMap::new();
        let mut merged_artists = local_artists;
        for (index, artist) in merged_artists.iter().enumerate() {
            if let Row::Json(Value::Object(dict)) = artist
                && dict.contains_key("name")
            {
                let key = SongIdentity::key(text(dict, "name").as_deref().unwrap_or(""));
                if !key.is_empty() {
                    aliases.artist_alias_indices(&key, index, &mut local_artist_index);
                }
                local_artist_index.entry(key).or_insert(index);
            }
        }
        for external_artist in &external_result.artists {
            let key = SongIdentity::key(&external_artist.name);
            let fields = self.response_builder.convert_artist_to_json(external_artist);
            if let Some(index) = local_artist_index.get(&key) {
                if let Some(Row::Json(Value::Object(dict))) = merged_artists.get_mut(*index) {
                    copy_json_cover(&fields, dict);
                    copy_json_artist_image(external_artist.image_url.as_deref(), dict);
                }
            } else {
                merged_artists.push(Row::Json(Value::Object(fields)));
            }
        }

        (merged_songs, merged_albums, merged_artists)
    }

    /// The XML merge. Every library row here is an element, and a JSON row cannot reach it (rows
    /// are read as JSON exactly when the merge is JSON), so one is skipped.
    #[allow(clippy::too_many_arguments)]
    fn merge_search_results_xml(
        &self,
        local_songs: Vec<Row>,
        local_albums: Vec<Row>,
        local_artists: Vec<Row>,
        external_result: &SearchResult,
        external_playlists: &[ExternalPlaylist],
        trailing_local_songs: Vec<Row>,
        album_shape: AlbumShape,
        aliases: &SearchAliases,
    ) -> SearchRows {
        let ns = Some(SUBSONIC_NAMESPACE);
        let rename = |mut element: XElement, name: &str| {
            element.name = name.to_string();
            element.namespace = ns.map(str::to_string);
            element
        };

        // Deduplicate artists by name - prefer local artists over external ones. A local
        // artist with no picture keeps the external card's artwork.
        let mut local_artist_index = HashMap::new();
        let mut merged_artists = Vec::new();

        for artist in local_artists.into_iter().filter_map(Row::into_xml) {
            let index = merged_artists.len();
            if let Some(name) = artist.attribute("name").filter(|n| !n.is_empty()) {
                let key = SongIdentity::key(name);
                if !key.is_empty() {
                    local_artist_index.entry(key.clone()).or_insert(index);
                    aliases.artist_alias_indices(&key, index, &mut local_artist_index);
                }
            }
            merged_artists.push(Row::Xml(rename(artist, "artist")));
        }

        for artist in &external_result.artists {
            let key = SongIdentity::key(&artist.name);
            let converted = self.response_builder.convert_artist_to_xml(artist, ns);
            if let Some(index) = local_artist_index.get(&key) {
                if let Some(Row::Xml(local)) = merged_artists.get_mut(*index) {
                    copy_xml_cover(&converted, local);
                    copy_xml_artist_image(artist.image_url.as_deref(), local);
                }
            } else {
                merged_artists.push(Row::Xml(converted));
            }
        }

        // Albums, deduplicated by artist+name as the JSON merge does, counted albums aside.
        let mut local_album_index = HashMap::new();
        let mut merged_albums = Vec::new();
        for album in local_albums.into_iter().filter_map(Row::into_xml) {
            let index = merged_albums.len();
            if let Some(key) = album_key(album.attribute("artist"), album.attribute("name")) {
                local_album_index.entry(key.clone()).or_insert(index);
                aliases.album_alias_indices(&key, index, &mut local_album_index);
            }
            merged_albums.push(Row::Xml(rename(album, "album")));
        }
        for album in &external_result.albums {
            let key = album_key(Some(&album.artist), Some(&album.title));
            let converted = self
                .response_builder
                .convert_album_to_xml_as(album, ns, album_shape);
            if let Some(index) = key.as_ref().and_then(|key| local_album_index.get(key))
                && let Some(Row::Xml(local)) = merged_albums.get_mut(*index)
            {
                copy_xml_cover(&converted, local);
            }
            if album.owned_count.is_none()
                && key
                    .as_ref()
                    .is_some_and(|key| local_album_index.contains_key(key))
            {
                continue;
            }
            merged_albums.push(Row::Xml(converted));
        }
        // Add playlists as albums
        for playlist in external_playlists {
            merged_albums.push(Row::Xml(convert_playlist_to_album_xml(playlist, ns)));
        }

        // Songs, without an outside song you already own
        let mut merged_songs = Vec::new();
        let mut owned = LocalSongs::default();
        for song in local_songs.into_iter().filter_map(Row::into_xml) {
            owned.add_xml_with_aliases(&song, aliases);
            merged_songs.push(Row::Xml(rename(song, "song")));
        }
        let trailing: Vec<XElement> = trailing_local_songs
            .into_iter()
            .filter_map(Row::into_xml)
            .collect();
        for song in &trailing {
            owned.add_xml_with_aliases(song, aliases);
        }
        for song in &external_result.songs {
            if owned.has(song) {
                continue;
            }
            merged_songs.push(Row::Xml(self.response_builder.convert_song_to_xml(song, ns)));
        }
        for song in trailing {
            merged_songs.push(Row::Xml(rename(song, "song")));
        }

        (merged_songs, merged_albums, merged_artists)
    }
}

/// Alternate catalog names for songs, albums, and artists Octo filed in their own language,
/// passed to search merging so external hits matching local own-language rows are omitted.
#[derive(Debug, Clone, Default)]
pub struct SearchAliases {
    songs_by_own: HashMap<String, Vec<(String, String)>>,
    albums_by_own: HashMap<String, Vec<(String, String)>>,
    artists_by_own: HashMap<String, Vec<String>>,
}

impl SearchAliases {
    pub fn add_song(&mut self, own_artist: &str, own_title: &str, catalog_artist: &str, catalog_title: &str) {
        let Some(own_key) = song_key(Some(own_artist), Some(own_title)) else {
            return;
        };
        let Some(cat_key) = song_key(Some(catalog_artist), Some(catalog_title)) else {
            return;
        };
        if own_key == cat_key {
            return;
        }
        self.songs_by_own
            .entry(own_key)
            .or_default()
            .push((catalog_artist.to_string(), catalog_title.to_string()));
    }

    pub fn add_album(
        &mut self,
        own_artist: &str,
        own_album: &str,
        catalog_artist: &str,
        catalog_album: &str,
    ) {
        let Some(own_key) = album_key(Some(own_artist), Some(own_album)) else {
            return;
        };
        let Some(cat_key) = album_key(Some(catalog_artist), Some(catalog_album)) else {
            return;
        };
        if own_key == cat_key {
            return;
        }
        self.albums_by_own
            .entry(own_key)
            .or_default()
            .push((catalog_artist.to_string(), catalog_album.to_string()));
    }

    pub fn add_artist(&mut self, own_artist: &str, catalog_artist: &str) {
        let own_key = SongIdentity::key(own_artist);
        let cat_key = SongIdentity::key(catalog_artist);
        if own_key.is_empty() || cat_key.is_empty() || own_key == cat_key {
            return;
        }
        let entries = self.artists_by_own.entry(own_key).or_default();
        if !entries
            .iter()
            .any(|existing| SongIdentity::key(existing) == cat_key)
        {
            entries.push(catalog_artist.to_string());
        }
    }

    fn album_alias_indices(&self, own_album_key: &str, index: usize, out: &mut HashMap<String, usize>) {
        if let Some(entries) = self.albums_by_own.get(own_album_key) {
            for (artist, album) in entries {
                if let Some(key) = album_key(Some(artist), Some(album)) {
                    out.entry(key).or_insert(index);
                }
            }
        }
    }

    fn artist_alias_indices(&self, own_artist_key: &str, index: usize, out: &mut HashMap<String, usize>) {
        if let Some(entries) = self.artists_by_own.get(own_artist_key) {
            for artist in entries {
                let key = SongIdentity::key(artist);
                if !key.is_empty() {
                    out.entry(key).or_insert(index);
                }
            }
        }
    }
}

/// The library's songs in a search answer, for leaving out an outside song you already own: one
/// with the same song key, or, when both lengths are known and within 8 seconds, one
/// [`SongIdentity::same`] accepts with [`SongIdentity::owned`] (a title in another script, a
/// credit written another way).
#[derive(Debug, Clone, Default)]
pub struct LocalSongs {
    keys: HashSet<String>,
    timed: Vec<SongRef>,
}

impl LocalSongs {
    /// How far apart two known lengths may be for one song.
    pub const LENGTH_TOLERANCE_SECONDS: i32 = 8;

    /// How many different library songs there are, by key.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn add_with_aliases(&mut self, row: &Row, aliases: &SearchAliases) {
        match row {
            Row::Json(Value::Object(dict)) => {
                let seconds = dict.get("duration").and_then(Value::as_f64);
                let artist = text(dict, "artist");
                let title = text(dict, "title");
                self.add_song_with_aliases(artist.as_deref(), title.as_deref(), seconds, aliases);
                if let Some(sort_title) = text(dict, "sortTitle") {
                    self.add_song_with_aliases(artist.as_deref(), Some(&sort_title), seconds, aliases);
                }
            }
            Row::Json(_) => {}
            Row::Xml(element) => self.add_xml_with_aliases(element, aliases),
        }
    }

    fn add_xml_with_aliases(&mut self, element: &XElement, aliases: &SearchAliases) {
        let seconds = element
            .attribute("duration")
            .and_then(|d| d.trim().parse::<f64>().ok());
        self.add_song_with_aliases(
            element.attribute("artist"),
            element.attribute("title"),
            seconds,
            aliases,
        );
        if let Some(sort_title) = element.attribute("sortTitle") {
            self.add_song_with_aliases(element.attribute("artist"), Some(sort_title), seconds, aliases);
        }
    }

    fn add_song_with_aliases(
        &mut self,
        artist: Option<&str>,
        title: Option<&str>,
        seconds: Option<f64>,
        aliases: &SearchAliases,
    ) {
        self.add_song(artist, title, seconds);
        if let Some(own_key) = song_key(artist, title)
            && let Some(entries) = aliases.songs_by_own.get(&own_key)
        {
            for (cat_artist, cat_title) in entries {
                self.add_song(Some(cat_artist), Some(cat_title), seconds);
            }
        }
    }

    fn add_song(&mut self, artist: Option<&str>, title: Option<&str>, seconds: Option<f64>) {
        let Some(key) = song_key(artist, title) else {
            return;
        };
        self.keys.insert(key);
        if let Some(seconds) = seconds.filter(|s| *s > 0.0) {
            self.timed.push(
                SongRef::new(title.unwrap_or_default(), artist.unwrap_or_default()).with_seconds(seconds),
            );
        }
    }

    /// Whether `song`, an outside song, is one of these library songs.
    pub fn has(&self, song: &Song) -> bool {
        let Some(key) = song_key(Some(&song.artist), Some(&song.title)) else {
            return false;
        };
        if self.keys.contains(&key) {
            return true;
        }
        let Some(seconds) = song.duration.filter(|d| *d > 0).map(f64::from) else {
            return false;
        };
        let tolerance = f64::from(Self::LENGTH_TOLERANCE_SECONDS);
        let wanted = SongRef::new(song.title.as_str(), song.artist.as_str()).with_seconds(seconds);
        let options = SongIdentity::owned(Self::LENGTH_TOLERANCE_SECONDS);
        self.timed.iter().any(|local| {
            local.seconds.is_some_and(|s| (s - seconds).abs() <= tolerance)
                && SongIdentity::same(&wanted, local, Some(&options)).is_same()
        })
    }
}

/// Dedup key for an album, case, accents and punctuation ignored. None when there is not
/// enough to compare on, which means "never treat this as a duplicate". Shared with the native
/// album search, so both APIs agree on what counts as the same album.
pub fn album_key(artist: Option<&str>, name: Option<&str>) -> Option<String> {
    let name = name.filter(|n| !n.trim().is_empty())?;
    Some(format!(
        "{}|{}",
        SongIdentity::key(artist.unwrap_or("")),
        SongIdentity::key(name)
    ))
}

/// Dedup key for a song: one song in one version, however its artist and title are
/// written ("Drake feat. Rihanna" or "Too Good (feat. Rihanna)"). A live take or a remix
/// keeps its own. None without both an artist and a title.
fn song_key(artist: Option<&str>, title: Option<&str>) -> Option<String> {
    let artist = artist.unwrap_or("");
    let title = title.unwrap_or("");
    if SongIdentity::key(artist).is_empty() || SongIdentity::key(title).is_empty() {
        None
    } else {
        Some(SongIdentity::match_key(artist, title))
    }
}

fn text(dict: &Fields, name: &str) -> Option<String> {
    text_of(dict.get(name))
}

fn json_cover_missing(dict: &Fields) -> bool {
    text(dict, "coverArt").is_none_or(|cover| cover.trim().is_empty())
}

fn xml_cover_missing(element: &XElement) -> bool {
    element
        .attribute("coverArt")
        .is_none_or(|cover| cover.trim().is_empty())
}

/// Gives a local card with no picture the cover art the external card for it carries.
fn copy_json_cover(source: &Fields, target: &mut Fields) {
    if !json_cover_missing(target) {
        return;
    }
    if let Some(cover) = text(source, "coverArt").filter(|cover| !cover.trim().is_empty()) {
        target.insert("coverArt".into(), Value::String(cover));
    }
}

fn copy_xml_cover(source: &XElement, target: &mut XElement) {
    if !xml_cover_missing(target) {
        return;
    }
    if let Some(cover) = source
        .attribute("coverArt")
        .filter(|cover| !cover.trim().is_empty())
    {
        target.set_attr("coverArt", cover);
    }
}

fn copy_json_artist_image(source: Option<&str>, target: &mut Fields) {
    if text(target, "artistImageUrl").is_some_and(|url| !url.trim().is_empty()) {
        return;
    }
    if let Some(url) = source.map(str::trim).filter(|url| !url.is_empty()) {
        target.insert("artistImageUrl".into(), Value::String(url.to_string()));
    }
}

fn copy_xml_artist_image(source: Option<&str>, target: &mut XElement) {
    if target
        .attribute("artistImageUrl")
        .is_some_and(|url| !url.trim().is_empty())
    {
        return;
    }
    if let Some(url) = source.map(str::trim).filter(|url| !url.is_empty()) {
        target.set_attr("artistImageUrl", url);
    }
}

/// Converts an ExternalPlaylist to a JSON object representing an album.
/// Playlists are represented as albums with genre "Playlist" and artist "🎵 {Provider} {Curator}".
fn convert_playlist_to_album_json(playlist: &ExternalPlaylist) -> Fields {
    let mut album = Fields::new();
    album.insert("id".into(), playlist.id.clone().into());
    album.insert("name".into(), playlist.name.clone().into());
    album.insert("artist".into(), curator_artist_name(playlist).into());
    album.insert("artistId".into(), curator_artist_id(playlist).into());
    album.insert("genre".into(), "Playlist".into());
    album.insert("songCount".into(), playlist.track_count.into());
    album.insert("duration".into(), playlist.duration.into());

    if let Some(created) = &playlist.created_date {
        album.insert("year".into(), chrono::Datelike::year(created).into());
        album.insert(
            "created".into(),
            created.format("%Y-%m-%dT%H:%M:%S").to_string().into(),
        );
    }

    if playlist.cover_url.as_deref().is_some_and(|url| !url.is_empty()) {
        album.insert("coverArt".into(), playlist.id.clone().into());
    }

    album
}

/// Converts an ExternalPlaylist to an XML element representing an album.
/// Playlists are represented as albums with genre "Playlist" and artist "🎵 {Provider} {Curator}".
fn convert_playlist_to_album_xml(playlist: &ExternalPlaylist, ns: Option<&str>) -> XElement {
    let mut album = XElement::in_namespace(ns, "album")
        .attr("id", &playlist.id)
        .attr("name", &playlist.name)
        .attr("artist", curator_artist_name(playlist))
        .attr("artistId", curator_artist_id(playlist))
        .attr("genre", "Playlist")
        .attr("songCount", playlist.track_count)
        .attr("duration", playlist.duration);

    if let Some(created) = &playlist.created_date {
        album.set_attr("year", chrono::Datelike::year(created));
        album.set_attr("created", created.format("%Y-%m-%dT%H:%M:%S").to_string());
    }

    if playlist.cover_url.as_deref().is_some_and(|url| !url.is_empty()) {
        album.set_attr("coverArt", &playlist.id);
    }

    album
}

#[cfg(test)]
#[path = "subsonic_model_mapper_tests.rs"]
mod tests;
