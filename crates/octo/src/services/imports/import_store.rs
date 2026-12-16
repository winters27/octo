//! The import store and its file, `imports.json`: every imported list, with its songs and what
//! the last match found, so a restart keeps them and their playlist and fetch switches. Readers
//! get copies, so a list never changes under them.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use octo_core::common::dotnet::{eq_ignore_case, to_lower_invariant};
use octo_core::common::song_identity::SongIdentity;
use octo_core::soulseek::SoulseekRouting;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::ImportList;
use super::import_models::import_sources;
use crate::services::state_file::null_as_default;

/// The store's file: `{"Lists": [...]}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImportFile {
    #[serde(deserialize_with = "null_as_default")]
    pub lists: Vec<ImportList>,
}

/// The same shape over the store's own lists, for writing without a copy.
#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileRef<'a> {
    lists: &'a [ImportList],
}

pub fn load(path: &Path) -> ImportFile {
    super::load_or_default(path, "the imported lists")
}

pub fn save(path: &Path, file: &ImportFile) -> bool {
    super::save(path, file, "the imported lists")
}

/// Every imported list, in memory and on disk.
pub struct ImportStore {
    path: Option<PathBuf>,
    lists: Mutex<Vec<ImportList>>,
    /// Rebuilt lazily after a change, so a registry miss is O(1) even for a large import.
    previews: Mutex<Option<HashMap<String, SoulseekRouting>>>,
    /// Every song's place in `lists` by its loose title, built on the first ask after lists are
    /// added, removed or have songs retitled, so a finished download finds the lists that miss it
    /// without reading every song.
    titles: Mutex<Option<TitleIndex>>,
}

impl Default for ImportStore {
    fn default() -> Self {
        ImportStore::new(None)
    }
}

impl ImportStore {
    /// No path keeps the lists in memory only, as the tests build it.
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut lists = path.as_deref().map(|p| load(p).lists).unwrap_or_default();
        for track in lists.iter_mut().flat_map(|list| list.tracks.iter_mut()) {
            track.key = super::import_keys::ImportKeys::current(&track.key, &track.artist, &track.title);
        }
        ImportStore {
            path,
            lists: Mutex::new(lists),
            previews: Mutex::new(None),
            titles: Mutex::new(None),
        }
    }

    /// One person's lists, liked songs first, then by name.
    pub fn lists_of(&self, owner: &str) -> Vec<ImportList> {
        let lists = self.lists.lock();
        let mut mine: Vec<ImportList> = lists
            .iter()
            .filter(|list| eq_ignore_case(&list.owner, owner))
            .cloned()
            .collect();
        // A stable sort: lists that tie keep their order.
        mine.sort_by(|a, b| {
            let liked = |list: &ImportList| i32::from(list.source != import_sources::SPOTIFY_LIKED);
            liked(a)
                .cmp(&liked(b))
                .then_with(|| culture_compare_ignore_case(&a.name, &b.name))
        });
        mine
    }

    /// Everyone's lists, for the work that runs for all of them.
    pub fn all(&self) -> Vec<ImportList> {
        self.lists.lock().clone()
    }

    /// The ISRCs some list holds.
    pub fn held_isrcs(&self) -> HashSet<String> {
        self.lists
            .lock()
            .iter()
            .flat_map(|list| list.tracks.iter())
            .flat_map(|track| SongIdentity::isrcs(track.isrc.iter()))
            .collect()
    }

    pub fn streaming_owners(&self) -> Vec<String> {
        let mut owners: Vec<String> = Vec::new();
        for list in self
            .lists
            .lock()
            .iter()
            .filter(|list| list.stream_without_downloading)
        {
            if !owners.iter().any(|owner| eq_ignore_case(owner, &list.owner)) {
                owners.push(list.owner.clone());
            }
        }
        owners
    }

    /// The owners of streaming lists, and of Liked Songs lists, that have a song by this artist
    /// and title without a library copy yet. Loose on purpose: a wrong guess only costs one more
    /// match.
    pub fn streaming_owners_missing(&self, artist: Option<&str>, title: Option<&str>) -> Vec<String> {
        let Some(title) = title.map(loose).filter(|title| !title.is_empty()) else {
            return Vec::new();
        };
        let artist = artist.map(loose).unwrap_or_default();
        let lists = self.lists.lock();
        let mut titles = self.titles.lock();
        let titles = titles.get_or_insert_with(|| title_index(&lists));
        let mut owners: Vec<String> = Vec::new();
        let mut found_in: Option<usize> = None;
        for &(at, row) in titles.get(&title).map(Vec::as_slice).unwrap_or_default() {
            if found_in == Some(at) {
                continue;
            }
            let Some(list) = lists
                .get(at)
                .filter(|list| list.stream_without_downloading || list.likes)
            else {
                continue;
            };
            let Some(track) = list.tracks.get(row) else {
                continue;
            };
            let misses = track.library_id.is_none()
                && (artist.is_empty() || {
                    let named = loose(&track.artist);
                    named.contains(&artist) || artist.contains(&named)
                });
            if misses {
                found_in = Some(at);
                if !owners.iter().any(|owner| eq_ignore_case(owner, &list.owner)) {
                    owners.push(list.owner.clone());
                }
            }
        }
        owners
    }

    /// Reconstruct an imported song evicted from the registry's bounded LRU or not played yet, and
    /// the album and artist its row is filed under. The import itself is durable, including after
    /// a preview becomes local or Octo restarts.
    pub fn preview_routing(&self, id: &str) -> Option<SoulseekRouting> {
        // All mutations take lists before previews too.
        let lists = self.lists.lock();
        let mut previews = self.previews.lock();
        let previews = previews.get_or_insert_with(|| {
            lists
                .iter()
                .filter(|list| list.stream_without_downloading)
                .flat_map(|list| &list.tracks)
                .flat_map(|track| {
                    [
                        super::import_streaming::listed_routing(track),
                        super::import_streaming::preview_album_routing(track),
                        super::import_streaming::preview_artist_routing(track),
                    ]
                })
                .map(|routing| {
                    (
                        crate::services::soulseek::ExternalIdRegistry::make_short_id(&routing),
                        routing,
                    )
                })
                .collect()
        });
        previews.get(id).cloned()
    }

    pub fn get(&self, owner: &str, id: &str) -> Option<ImportList> {
        let lists = self.lists.lock();
        find(&lists, owner, id).map(|i| lists[i].clone())
    }

    /// Adds a list, or replaces the songs and details of the one with its id. What the person
    /// chose for it (a playlist, fetching, the playlist's id) stays, and so does what the last
    /// match found for each song that is still there, until the next match says otherwise.
    pub fn save(&self, mut read: ImportList) -> ImportList {
        let mut lists = self.lists.lock();
        if let Some(at) = find(&lists, &read.owner, &read.id) {
            let existing = lists.remove(at);
            read.keep_playlist = existing.keep_playlist;
            read.stream_without_downloading = existing.stream_without_downloading;
            read.auto_refresh = existing.auto_refresh;
            read.playlist_id = existing.playlist_id.clone();
            read.playlist_note = existing.playlist_note.clone();
            read.get_missing = existing.get_missing;
            read.family_approved = existing.family_approved;
            read.matched_utc = existing.matched_utc;
            read.likes |= existing.likes;
            let mut matched: HashMap<&str, &Option<String>> = HashMap::with_capacity(existing.tracks.len());
            for track in &existing.tracks {
                matched.entry(&track.key).or_insert(&track.library_id);
            }
            for track in &mut read.tracks {
                if track.library_id.is_none()
                    && let Some(library_id) = matched.get(track.key.as_str())
                {
                    track.library_id = (*library_id).clone();
                }
            }
        }
        lists.push(read.clone());
        self.reshaped();
        self.write(&lists);
        read
    }

    /// Changes one list in place. False when there is no such list.
    pub fn update(&self, owner: &str, id: &str, change: impl FnOnce(&mut ImportList)) -> bool {
        let mut lists = self.lists.lock();
        let Some(at) = find(&lists, owner, id) else {
            return false;
        };
        let before = titles_of(&lists[at]);
        change(&mut lists[at]);
        if !same_titles(&lists[at], &before) {
            self.reshaped();
        }
        self.write(&lists);
        true
    }

    /// Changes every list one person has, in one write.
    pub fn update_all(&self, owner: &str, mut change: impl FnMut(&mut ImportList)) {
        let mut lists = self.lists.lock();
        let mut retitled = false;
        for list in lists.iter_mut().filter(|list| eq_ignore_case(&list.owner, owner)) {
            let before = titles_of(list);
            change(list);
            retitled |= !same_titles(list, &before);
        }
        if retitled {
            self.reshaped();
        }
        self.write(&lists);
    }

    pub fn remove(&self, owner: &str, id: &str) -> bool {
        let mut lists = self.lists.lock();
        let Some(at) = find(&lists, owner, id) else {
            return false;
        };
        lists.remove(at);
        self.reshaped();
        self.write(&lists);
        true
    }

    /// How many lists one person has, counted without copying them.
    pub fn count_of(&self, owner: &str) -> usize {
        self.lists
            .lock()
            .iter()
            .filter(|list| eq_ignore_case(&list.owner, owner))
            .count()
    }

    /// How many of one person's songs have no library copy, are not among `kept` and, while
    /// songs from the web play for them (`web`), are in none of their lists that play from the
    /// web: each song once, counted without copying the lists.
    pub fn count_waiting(&self, owner: &str, kept: &HashSet<String>, web: bool) -> usize {
        let lists = self.lists.lock();
        let mut on_web: HashSet<&str> = HashSet::new();
        let mut missing: HashSet<&str> = HashSet::new();
        for list in lists.iter().filter(|list| eq_ignore_case(&list.owner, owner)) {
            for track in &list.tracks {
                if web && list.stream_without_downloading {
                    on_web.insert(&track.key);
                } else if track.library_id.is_none() && !kept.contains(&track.key) {
                    missing.insert(&track.key);
                }
            }
        }
        missing.difference(&on_web).count()
    }

    /// Removes every list one person has, in one write. Answers how many went.
    pub fn remove_all_of(&self, owner: &str) -> usize {
        let mut lists = self.lists.lock();
        let before = lists.len();
        lists.retain(|list| !eq_ignore_case(&list.owner, owner));
        let removed = before - lists.len();
        if removed > 0 {
            self.reshaped();
            self.write(&lists);
        }
        removed
    }

    fn reshaped(&self) {
        *self.titles.lock() = None;
    }

    // Called with the lock held.
    fn write(&self, lists: &[ImportList]) {
        *self.previews.lock() = None;
        if let Some(path) = &self.path {
            super::save(path, &FileRef { lists }, "the imported lists");
        }
    }
}

// Called with the lock held.
fn find(lists: &[ImportList], owner: &str, id: &str) -> Option<usize> {
    lists
        .iter()
        .position(|list| eq_ignore_case(&list.owner, owner) && list.id == id)
}

/// A case-insensitive name order that sorts accented letters with plain ones: letters compared
/// without their accents and case first, then with their accents. Names equal by both compare
/// equal, so a stable sort keeps their order.
pub(crate) fn culture_compare_ignore_case(a: &str, b: &str) -> Ordering {
    let primary = |s: &str| -> String {
        to_lower_invariant(&s.nfd().filter(|c| !is_combining_mark(*c)).collect::<String>())
    };
    primary(a).cmp(&primary(b)).then_with(|| {
        to_lower_invariant(&a.nfd().collect::<String>())
            .cmp(&to_lower_invariant(&b.nfd().collect::<String>()))
    })
}

/// Lowercase letters and digits only, for comparing names written slightly differently.
fn loose(text: &str) -> String {
    text.nfkc()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

type TitleIndex = HashMap<String, Vec<(usize, usize)>>;

fn title_index(lists: &[ImportList]) -> TitleIndex {
    let mut index = TitleIndex::new();
    for (at, list) in lists.iter().enumerate() {
        for (row, track) in list.tracks.iter().enumerate() {
            let title = loose(&track.title);
            if !title.is_empty() {
                index.entry(title).or_default().push((at, row));
            }
        }
    }
    index
}

fn titles_of(list: &ImportList) -> Vec<String> {
    list.tracks.iter().map(|track| track.title.clone()).collect()
}

fn same_titles(list: &ImportList, before: &[String]) -> bool {
    list.tracks.len() == before.len()
        && list
            .tracks
            .iter()
            .zip(before)
            .all(|(track, title)| track.title == *title)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/rust-migration/fixtures/state/imports.json"
    );

    #[test]
    fn the_fixture_round_trips_byte_for_byte() {
        let text = std::fs::read_to_string(FIXTURE).expect("the fixture is in the repo");
        let file: ImportFile = serde_json::from_str(&text).expect("the fixture reads");
        assert_eq!(file.lists.len(), 2);
        assert_eq!(file.lists[0].tracks[0].library_id.as_deref(), Some("nd-8f7e6d5c"));
        assert_eq!(octo_core::json::to_string(&file), text.trim_end_matches('\n'));
        assert_eq!(
            octo_core::json::to_string(&FileRef { lists: &file.lists }),
            text.trim_end_matches('\n')
        );
    }

    #[test]
    fn load_and_save_go_through_the_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config").join("imports.json");
        assert_eq!(load(&path), ImportFile::default(), "no file is no lists");
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("creates");
        std::fs::write(&path, "{ not json").expect("writes");
        assert_eq!(
            load(&path),
            ImportFile::default(),
            "an unreadable file is no lists"
        );
        let file: ImportFile =
            serde_json::from_str(&std::fs::read_to_string(FIXTURE).expect("the fixture")).expect("reads");
        assert!(save(&path, &file));
        assert_eq!(load(&path), file);
    }

    fn list(owner: &str, id: &str, name: &str, source: &str) -> ImportList {
        ImportList {
            id: id.into(),
            owner: owner.into(),
            name: name.into(),
            source: source.into(),
            ..Default::default()
        }
    }

    fn song(title: &str, artist: &str, library_id: Option<&str>) -> super::super::ImportTrack {
        super::super::ImportTrack {
            key: format!("{artist}|{title}"),
            title: title.into(),
            artist: artist.into(),
            library_id: library_id.map(str::to_string),
            ..Default::default()
        }
    }

    fn streaming(mut list: ImportList, tracks: Vec<super::super::ImportTrack>) -> ImportList {
        list.stream_without_downloading = true;
        list.tracks = tracks;
        list
    }

    fn owners_by_scan(lists: &[ImportList], artist: Option<&str>, title: Option<&str>) -> Vec<String> {
        let Some(title) = title.map(loose).filter(|title| !title.is_empty()) else {
            return Vec::new();
        };
        let artist = artist.map(loose).unwrap_or_default();
        let mut owners: Vec<String> = Vec::new();
        for list in lists
            .iter()
            .filter(|list| list.stream_without_downloading || list.likes)
        {
            let misses = list.tracks.iter().any(|track| {
                track.library_id.is_none()
                    && loose(&track.title) == title
                    && (artist.is_empty() || {
                        let named = loose(&track.artist);
                        named.contains(&artist) || artist.contains(&named)
                    })
            });
            if misses && !owners.iter().any(|owner| eq_ignore_case(owner, &list.owner)) {
                owners.push(list.owner.clone());
            }
        }
        owners
    }

    const ASKED: [(Option<&str>, Option<&str>); 12] = [
        (Some("Adele"), Some("Hello")),
        (None, Some("hello!")),
        (Some("Lionel"), Some("HELLO")),
        (Some("Portishead"), Some("Roads")),
        (Some("Zaz"), Some("cafe")),
        (Some("zaz"), Some("Café")),
        (None, None),
        (Some("Adele"), Some("")),
        (Some(""), Some("Angel")),
        (Some("Massive Attack"), Some("Angel")),
        (None, Some("Teardrop")),
        (Some("Friends"), Some("Ｈｅｌｌｏ")),
    ];

    fn same_owners_as_a_scan(store: &ImportStore, after: &str) {
        let lists = store.all();
        for (artist, title) in ASKED {
            assert_eq!(
                store.streaming_owners_missing(artist, title),
                owners_by_scan(&lists, artist, title),
                "{after}: {artist:?} - {title:?}"
            );
        }
    }

    #[test]
    fn the_title_index_finds_the_same_owners_as_reading_every_song() {
        let store = ImportStore::default();
        store.save(streaming(
            list("alice", "s1", "S1", import_sources::FILE),
            vec![
                song("Hello", "Adele", None),
                song("Ｈｅｌｌｏ！", "ADELE", Some("nd-1")),
                song("Café", "Zaz", None),
            ],
        ));
        let mut liked = list("Alice", "s2", "Liked Songs", import_sources::SPOTIFY_LIKED);
        liked.likes = true;
        liked.tracks = vec![song("hello", "Lionel Richie", None)];
        store.save(liked);
        store.save(streaming(
            list("bob", "b1", "B1", import_sources::FILE),
            vec![
                song("Hello", "Adele & Friends", None),
                song("Roads", "Portishead", None),
            ],
        ));
        let mut kept = list("carol", "c1", "C1", import_sources::FILE);
        kept.tracks = vec![song("Hello", "Adele", None)];
        store.save(kept);
        store.save(streaming(
            list("BOB", "b2", "B2", import_sources::FILE),
            vec![song("Roads", "Portishead", Some("nd-2"))],
        ));
        store.save(streaming(
            list("dave", "d1", "D1", import_sources::FILE),
            vec![song("", "Nobody", None), song("Angel", "", None)],
        ));
        same_owners_as_a_scan(&store, "saved");
        assert_eq!(
            store.streaming_owners_missing(Some("Adele"), Some("hello")),
            ["alice", "bob"]
        );
        store.update("alice", "s1", |list| {
            list.tracks[0].library_id = Some("nd-3".into());
        });
        same_owners_as_a_scan(&store, "a match landed");
        store.update("bob", "b1", |list| {
            list.tracks[1].title = "Teardrop".into();
        });
        same_owners_as_a_scan(&store, "a song retitled");
        store.update_all("ALICE", |list| {
            list.stream_without_downloading = !list.stream_without_downloading;
        });
        same_owners_as_a_scan(&store, "switches flipped");
        store.update_all("dave", |list| list.tracks.push(song("Hello", "Adele", None)));
        same_owners_as_a_scan(&store, "a song added in place");
        store.save(streaming(
            list("alice", "s1", "S1 again", import_sources::FILE),
            vec![song("Roads", "Portishead", None)],
        ));
        same_owners_as_a_scan(&store, "read again");
        assert!(store.remove("bob", "b1"));
        same_owners_as_a_scan(&store, "a list removed");
        assert_eq!(store.remove_all_of("alice"), 2);
        same_owners_as_a_scan(&store, "a person removed");
        store.save(streaming(
            list("erin", "e1", "E1", import_sources::FILE),
            vec![song("Hello", "Adele", None)],
        ));
        same_owners_as_a_scan(&store, "a new person");
    }

    #[test]
    fn a_finished_download_finds_its_lists_quickly_at_thirty_thousand_songs() {
        let store = ImportStore::default();
        for owner in ["alice", "bob", "carol"] {
            for n in 0..10 {
                let tracks = (0..1_000)
                    .map(|i| song(&format!("Song {owner} {n} {i}"), &format!("Artist {i}"), None))
                    .collect();
                store.save(streaming(
                    list(owner, &format!("{owner}-{n}"), "List", import_sources::FILE),
                    tracks,
                ));
            }
        }
        assert_eq!(
            store.streaming_owners_missing(Some("Artist 999"), Some("Song carol 9 999")),
            ["carol"]
        );
        let calls: u32 = 50;
        let started = std::time::Instant::now();
        for _ in 0..calls {
            assert!(
                store
                    .streaming_owners_missing(Some("Nobody"), Some("Not imported"))
                    .is_empty()
            );
            assert_eq!(
                store.streaming_owners_missing(Some("Artist 999"), Some("Song carol 9 999")),
                ["carol"]
            );
        }
        let each = started.elapsed() / (2 * calls);
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_micros(4_700)
        } else {
            std::time::Duration::from_millis(1)
        };
        assert!(each < budget, "{each:?} a call, over {budget:?}");
    }

    #[test]
    fn a_persons_lists_come_liked_songs_first_then_by_name() {
        let store = ImportStore::default();
        store.save(list("alice", "b", "zebra", import_sources::FILE));
        store.save(list("alice", "a", "Émile", import_sources::FILE));
        store.save(list("Alice", "l", "Liked Songs", import_sources::SPOTIFY_LIKED));
        store.save(list("bob", "c", "Apple", import_sources::FILE));
        let names: Vec<String> = store.lists_of("ALICE").into_iter().map(|l| l.name).collect();
        assert_eq!(names, ["Liked Songs", "Émile", "zebra"]);
    }

    #[test]
    fn saving_again_keeps_the_choices_and_what_the_last_match_found() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("imports.json");
        let store = ImportStore::new(Some(path.clone()));
        let mut first = list("alice", "x", "X", import_sources::FILE);
        first.tracks = vec![super::super::ImportTrack {
            key: "k".into(),
            library_id: Some("nd-1".into()),
            ..Default::default()
        }];
        first.keep_playlist = true;
        first.playlist_id = Some("pl".into());
        store.save(first);
        let mut again = list("alice", "x", "X2", import_sources::FILE);
        again.tracks = vec![super::super::ImportTrack {
            key: "k".into(),
            ..Default::default()
        }];
        let saved = store.save(again);
        assert!(saved.keep_playlist);
        assert_eq!(saved.playlist_id.as_deref(), Some("pl"));
        assert_eq!(saved.tracks[0].library_id.as_deref(), Some("nd-1"));
        assert_eq!(
            ImportStore::new(Some(path)).get("ALICE", "x").map(|l| l.name),
            Some("X2".into())
        );
    }

    /// Fails without the change: a person's lists could only be counted by copying them all and
    /// removed one at a time.
    #[test]
    fn a_persons_lists_are_counted_and_removed_without_touching_anyone_elses() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("imports.json");
        let store = ImportStore::new(Some(path.clone()));
        store.save(list("alice", "a", "A", import_sources::FILE));
        store.save(list("Alice", "b", "B", import_sources::FILE));
        store.save(list("bob", "c", "C", import_sources::FILE));
        assert_eq!(store.count_of("ALICE"), 2);
        assert_eq!(store.remove_all_of("alice"), 2);
        assert_eq!(store.count_of("alice"), 0);
        assert_eq!(store.remove_all_of("alice"), 0);
        let reloaded = ImportStore::new(Some(path));
        assert_eq!(reloaded.count_of("alice"), 0);
        assert_eq!(reloaded.count_of("bob"), 1);
    }
}
