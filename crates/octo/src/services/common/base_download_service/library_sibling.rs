//! The album a download joins when no album folder holds it: a library song of the same album, or
//! a file placed lately that the library server does not list yet. The choice is the folder
//! route's own ([`album_identity::choose`](crate::services::common::album_identity::choose)),
//! after a stricter pre-filter, since a library holds namesakes a folder never does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octo_core::common::{LayoutValues, dotnet};
use octo_core::models::domain::Song;
use octo_core::tagging::AlbumTagContext;
use octo_media::audio::Loudness;
use tracing::debug;

use super::placement::{fact_file_of, same_file};
use super::tagging::AlbumSiblingFile;
use super::{BaseDownloadService, RequestedIdentity};
use crate::services::common::album_identity::{
    AlbumIdentity, Candidate, LayoutTags, Shown, Verdict, artist_key, choose, read_layout_tags,
    without_featured,
};
use crate::services::common::recent_placements::{Placed, PlacedScope};
use crate::services::gate::library_read::read_kept_identity;
use crate::services::library::album_ownership::{LibraryAlbum, LibraryAlbumIndex};
use crate::services::library::edit_written::EditWritten;
use crate::services::library::library_api::LibraryApi;
use crate::services::library::library_snapshot::LibrarySnapshot;
use crate::services::library::navidrome_song_path_resolver::get_full_path;
use crate::services::library::quality_upgrade_worker::LibrarySongRow;

/// The most library albums of one name that have their files read for one download.
const MOST_ALBUMS: usize = 4;

/// The file a library row is, by the proofs the library's own edits use: the row's path verified
/// on disk, else the file Octo wrote for that row itself.
pub(crate) type FileOfRow = Arc<dyn Fn(&LibrarySongRow) -> Option<String> + Send + Sync>;

/// What the library route reads: the library as last read, and how a row of it becomes a file.
pub(super) struct LibrarySources {
    snapshot: Arc<LibrarySnapshot>,
    file_of_row: FileOfRow,
}

impl BaseDownloadService {
    /// Gives the service the library it joins a song to when no album folder holds its album.
    /// Once only: until then the library route is off and the folder route is all there is.
    pub fn set_library_sources(
        &self,
        snapshot: Arc<LibrarySnapshot>,
        edit_written: Arc<EditWritten>,
        resolver: Arc<dyn LibraryApi>,
    ) {
        let file_of_row: FileOfRow = Arc::new(move |row| {
            resolver
                .verify_row(row)
                .or_else(|| edit_written.find(&row.id))
                .map(|file| file.absolute_path)
        });
        let _ = self.library_sources.set(LibrarySources {
            snapshot,
            file_of_row,
        });
    }

    /// The same, with the rows' files named by a test.
    #[cfg(test)]
    pub(crate) fn set_library_files(&self, snapshot: Arc<LibrarySnapshot>, file_of_row: FileOfRow) {
        let _ = self.library_sources.set(LibrarySources {
            snapshot,
            file_of_row,
        });
    }

    /// Starts a read of the library in the background when its copy is old or there is none, so
    /// the copy is there by the time the file has landed. Never waits.
    pub(super) fn warm_library(&self) {
        if let Some(sources) = self.library_sources.get() {
            sources.snapshot.read_in_background();
        }
    }

    /// The library as last read, for checking which artist spellings it files under: the shared
    /// library, or for one member's own download that member's view. Never waits.
    pub(super) fn library_now(&self, scope: &PlacedScope) -> Option<Arc<LibraryAlbumIndex>> {
        let snapshot = &self.library_sources.get()?.snapshot;
        match scope {
            PlacedScope::Shared => snapshot.shared_latest(),
            PlacedScope::Members(members) if members.len() == 1 => {
                let shared = snapshot.shared_latest()?;
                let own = snapshot.own_rows(&members[0]);
                if own.is_empty() {
                    return Some(shared);
                }
                Some(Arc::new(LibraryAlbumIndex::new(
                    shared
                        .rows()
                        .iter()
                        .map(|row| (**row).clone())
                        .chain(own.into_iter().map(|row| (*row).clone())),
                )))
            }
            PlacedScope::Members(_) => snapshot.shared_latest(),
        }
    }

    /// One file of the album the song joins, taken from a library song of that album or a file
    /// placed lately: the song's album by the album identity, among the library's albums of that
    /// name its scope sees, and the files placed for that scope. None when the library route is
    /// off (no sources, or a download that is no new song of the library), when the song has no
    /// year, type or release group to tell namesakes apart by, and unless exactly one album is
    /// the song's. A track of an album walk takes it only from an album that has no release id of
    /// its own or the walk's. Never waits: with no copy of the library only the placed files are
    /// looked at.
    pub(super) fn library_sibling(
        &self,
        song: &Song,
        requested: &RequestedIdentity,
        walk: Option<&AlbumTagContext<Loudness>>,
    ) -> Option<AlbumSiblingFile> {
        let sources = self.library_sources.get()?;
        let placing = requested.placing.get().filter(|placing| placing.library_route)?;
        if dotnet::is_blank(&song.album) {
            return None;
        }
        let values = Self::layout_values(song, requested, self.name_from_match());
        let wanted = AlbumIdentity::of_song(&values);
        if wanted.album.is_empty() || !can_tell_apart(&wanted) {
            return None;
        }
        let artist = values
            .album_artist
            .as_deref()
            .filter(|name| !dotnet::is_blank(name))
            .unwrap_or(&values.artist);

        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        let mut file_of = |row: &Arc<LibrarySongRow>| -> Option<String> {
            resolved
                .entry(row.id.clone())
                .or_insert_with(|| (sources.file_of_row)(row))
                .clone()
        };
        let albums = scoped_albums(&sources.snapshot, &placing.scope, &values.album, artist);
        let placed = self.placed_files(&placing.scope, &wanted, &albums, &mut file_of);

        let mut groups: Vec<Group> = Vec::new();
        let mut near: Vec<&LibraryAlbum> = albums.iter().filter(|album| rows_fit(&wanted, album)).collect();
        near.sort_by_key(|album| std::cmp::Reverse(rank(&wanted, album)));
        for album in near.into_iter().take(MOST_ALBUMS) {
            if let Some(group) = library_group(album, &mut file_of) {
                groups.push(group);
            }
        }
        merge_placed(&mut groups, placed);

        let candidates: Vec<Candidate> = groups
            .iter()
            .enumerate()
            .filter(|(_, group)| wanted.verdict(&group.identity) != Verdict::Different)
            .filter(|(_, group)| plausible(&wanted, &group.identity))
            .map(|(index, group)| Candidate {
                name: format!("{index:05}"),
                identity: group.identity.clone(),
                audio_files: group.files.len(),
            })
            .collect();
        let weak = candidates
            .iter()
            .filter(|candidate| wanted.verdict(&candidate.identity) == Verdict::Weak)
            .count();
        let same = candidates.len() - weak;
        if same == 0 && weak > 1 {
            debug!(
                "{} could join {weak} albums of the library by name, so it joins none",
                song.title
            );
            return None;
        }
        let chosen = choose(
            &wanted,
            &candidates,
            Shown {
                year: true,
                album_type: true,
            },
        )?;
        let group = &groups[chosen.name.parse::<usize>().ok()?];
        let file = fact_file_of(&group.files, &group.identity)?;
        let sibling = AlbumSiblingFile::read_library(&file);
        if let (Some(walk), Some(theirs)) = (walk, sibling.album_id()) {
            let ours = walk.release_id().or_else(|| song.music_brainz_release_id.clone());
            if !ours.is_some_and(|ours| dotnet::eq_ignore_case(&ours, theirs)) {
                debug!(
                    "{} is a track of a walk whose release is not the library album's",
                    song.title
                );
                return None;
            }
        }
        Some(sibling)
    }

    /// The placed files of the song's own scope that may be of its album, read: each with its tags
    /// and written album id. A file that is gone, or that a library row of the song's album now
    /// resolves to (or is the same file as), is forgotten: the library lists it.
    fn placed_files(
        &self,
        scope: &PlacedScope,
        wanted: &AlbumIdentity,
        albums: &[LibraryAlbum],
        file_of: &mut impl FnMut(&Arc<LibrarySongRow>) -> Option<String>,
    ) -> Vec<PlacedFile> {
        let Some(recent) = &self.services.recent_placements else {
            return Vec::new();
        };
        let kept = recent.of(scope, &wanted.album, &wanted.album_artist);
        if kept.is_empty() {
            return Vec::new();
        }
        let listed: Vec<String> = albums
            .iter()
            .flat_map(|album| album.songs.iter())
            .filter_map(&mut *file_of)
            .collect();
        let mut found = Vec::new();
        for entry in kept {
            let gone = !Path::new(&entry.path).is_file();
            if gone
                || listed.iter().any(|path| {
                    get_full_path(path) == get_full_path(&entry.path) || same_file(path, &entry.path)
                })
            {
                recent.forget(&entry.path);
                continue;
            }
            let Some(tags) = read_layout_tags(Path::new(&entry.path)) else {
                continue;
            };
            let Some(identity) = AlbumIdentity::of_files(std::slice::from_ref(&tags)) else {
                continue;
            };
            if !identity.stable_match(wanted) || wanted.verdict(&identity) == Verdict::Different {
                continue;
            }
            let album_id = read_kept_identity(Path::new(&entry.path), None)
                .and_then(|kept| kept.album_id)
                .map(|id| id.trim().to_lowercase())
                .filter(|id| !id.is_empty())
                .or(entry.album_id);
            found.push(PlacedFile {
                path: PathBuf::from(&entry.path),
                tags,
                identity,
                album_id,
            });
        }
        found
    }

    /// Keeps the file at `path`, just placed with these names, as one the next song of its album
    /// may join before the library lists it.
    pub(super) fn note_placed(
        &self,
        values: &LayoutValues,
        path: &str,
        scope: PlacedScope,
        album_id: Option<&str>,
    ) {
        let Some(recent) = &self.services.recent_placements else {
            return;
        };
        let identity = AlbumIdentity::of_song(values);
        if identity.album.is_empty() {
            return;
        }
        recent.note(Placed::new(
            path,
            &scope,
            &identity.album,
            &identity.album_artist,
            album_id,
        ));
    }
}

/// One album the song might join: a library album, or files placed lately that belong together.
struct Group {
    identity: AlbumIdentity,
    files: Vec<(PathBuf, LayoutTags)>,
    /// The release ids its songs carry, in lower case.
    release_ids: Vec<String>,
    from_library: bool,
}

/// A file placed lately, read.
struct PlacedFile {
    path: PathBuf,
    tags: LayoutTags,
    identity: AlbumIdentity,
    album_id: Option<String>,
}

/// Whether the song says anything that tells namesakes apart: a release group, a year or a type.
fn can_tell_apart(wanted: &AlbumIdentity) -> bool {
    wanted.release_group.is_some() || wanted.year.is_some() || wanted.album_type.is_some()
}

/// The library's albums of this name by this artist that `scope` sees, with only the songs it
/// sees. A member's scope is their own songs; a set of members sees none, only files placed for
/// exactly that set.
fn scoped_albums(
    snapshot: &LibrarySnapshot,
    scope: &PlacedScope,
    name: &str,
    artist: &str,
) -> Vec<LibraryAlbum> {
    let album_of = |album: &LibraryAlbum, songs: Vec<Arc<LibrarySongRow>>| LibraryAlbum {
        id: album.id.clone(),
        name: album.name.clone(),
        album_artist: album.album_artist.clone(),
        songs,
    };
    match scope {
        PlacedScope::Shared => {
            let Some(index) = snapshot.latest() else {
                return Vec::new();
            };
            index
                .same_album(Some(name), Some(artist))
                .iter()
                .filter_map(|album| {
                    let songs = snapshot.shared_rows(&album.songs);
                    (!songs.is_empty()).then(|| album_of(album, songs))
                })
                .collect()
        }
        PlacedScope::Members(members) if members.len() == 1 => {
            let own = snapshot.own_rows(&members[0]);
            if own.is_empty() {
                return Vec::new();
            }
            LibraryAlbumIndex::new(own.iter().map(|row| (**row).clone()))
                .same_album(Some(name), Some(artist))
                .iter()
                .map(|album| album_of(album, album.songs.clone()))
                .collect()
        }
        PlacedScope::Members(_) => Vec::new(),
    }
}

/// Whether a library album can be the song's on what its rows say without opening a file: one of
/// its songs is under the song's album artist, and, when the song has a release group, no row
/// names another one on every song.
fn rows_fit(wanted: &AlbumIdentity, album: &LibraryAlbum) -> bool {
    let artist_fits = album.songs.iter().any(|row| {
        let credit = row
            .album_artist
            .as_deref()
            .filter(|name| !dotnet::is_blank(name))
            .unwrap_or(&row.artist);
        artist_key(&without_featured(credit)) == wanted.album_artist
    });
    if !artist_fits {
        return false;
    }
    let Some(group) = wanted.release_group.as_deref() else {
        return true;
    };
    album.songs.iter().any(|row| {
        row.release_group_id
            .as_deref()
            .is_none_or(|id| dotnet::is_blank(id) || dotnet::eq_ignore_case(id, group))
    })
}

/// How near an album looks to the song before its files are read: its release group first, then
/// its year, then its size. The albums beyond the first [`MOST_ALBUMS`] are not read.
fn rank(wanted: &AlbumIdentity, album: &LibraryAlbum) -> (bool, bool, usize) {
    let group = wanted.release_group.as_deref().is_some_and(|group| {
        album.songs.iter().any(|row| {
            row.release_group_id
                .as_deref()
                .is_some_and(|id| dotnet::eq_ignore_case(id, group))
        })
    });
    let year = wanted
        .year
        .is_some_and(|year| album.songs.iter().any(|row| row.year == Some(year)));
    (group, year, album.songs.len())
}

/// A library album read as the folder route reads a folder: its files' tags together are one
/// album, which has its identity. The songs whose file is not found are left out; an album none
/// of whose files can be read has no group.
fn library_group(
    album: &LibraryAlbum,
    file_of: &mut impl FnMut(&Arc<LibrarySongRow>) -> Option<String>,
) -> Option<Group> {
    let mut files: Vec<(PathBuf, LayoutTags)> = Vec::new();
    for row in &album.songs {
        let Some(path) = file_of(row) else {
            continue;
        };
        if let Some(tags) = read_layout_tags(Path::new(&path)) {
            files.push((PathBuf::from(path), tags));
        }
    }
    let tags: Vec<LayoutTags> = files.iter().map(|(_, tags)| tags.clone()).collect();
    let identity = AlbumIdentity::of_files(&tags)?;
    let mut release_ids: Vec<String> = Vec::new();
    for id in album
        .songs
        .iter()
        .filter_map(|row| row.release_id.as_deref())
        .map(|id| id.trim().to_lowercase())
        .filter(|id| !id.is_empty())
    {
        if !release_ids.contains(&id) {
            release_ids.push(id);
        }
    }
    Some(Group {
        identity,
        files,
        release_ids,
        from_library: true,
    })
}

/// Whether a placed file is of the group's album.
fn same_album_as(placed: &PlacedFile, group: &Group) -> bool {
    matches_album(
        &placed.identity,
        placed.album_id.as_deref(),
        &group.identity,
        &group.release_ids,
    )
}

/// Whether a placed file, with the album id its tags were written with, is of the album whose
/// identity and release ids are `album`'s: the album key and album artist agree, and so do the
/// release group, or the album id, or the year when both have one. A file with a year against an
/// album with none matches only by release group or album id, and two release groups that
/// differ are two albums whatever else agrees.
pub(super) fn matches_album(
    placed: &AlbumIdentity,
    placed_id: Option<&str>,
    album: &AlbumIdentity,
    album_ids: &[String],
) -> bool {
    if matches!((&placed.release_group, &album.release_group), (Some(a), Some(b)) if a != b) {
        return false;
    }
    placed.stable_match(album)
        && (matches!((&placed.release_group, &album.release_group), (Some(a), Some(b)) if a == b)
            || placed_id.is_some_and(|id| album_ids.iter().any(|known| known == id))
            || matches!((placed.year, album.year), (Some(a), Some(b)) if a == b))
}

/// Puts each placed file with the library album it is of, when it is of exactly one, so a second
/// single placed before the library has scanned the first sees one album and not two; else with
/// the placed files of its own album, or as an album of its own.
fn merge_placed(groups: &mut Vec<Group>, placed: Vec<PlacedFile>) {
    for file in placed {
        let hits: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter(|(_, group)| group.from_library && same_album_as(&file, group))
            .map(|(index, _)| index)
            .collect();
        let entry = (file.path.clone(), file.tags.clone());
        if let [only] = hits[..] {
            groups[only].files.push(entry);
            continue;
        }
        match groups
            .iter_mut()
            .find(|group| !group.from_library && same_album_as(&file, group))
        {
            Some(group) => {
                group.files.push(entry);
                group.release_ids.extend(file.album_id);
            }
            None => groups.push(Group {
                identity: file.identity.clone(),
                files: vec![entry],
                release_ids: file.album_id.into_iter().collect(),
                from_library: false,
            }),
        }
    }
}

/// Whether an album can be the song's on the year and type the song has: each it has must be the
/// album's too, and it must have one. The same release group needs neither. A song with no year
/// and no type joins no album that shares its name only.
fn plausible(wanted: &AlbumIdentity, album: &AlbumIdentity) -> bool {
    if wanted.release_group.is_some() && wanted.release_group == album.release_group {
        return true;
    }
    let year = wanted.year.map(|year| album.year == Some(year));
    let kind = wanted
        .album_type
        .as_ref()
        .map(|kind| album.album_type.as_ref() == Some(kind));
    let checks: Vec<bool> = [year, kind].into_iter().flatten().collect();
    !checks.is_empty() && checks.into_iter().all(|agrees| agrees)
}
