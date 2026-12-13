//! Cover versions: a short fingerprint of the picture a song or album shows, stored at commit
//! and carried in its cover art id, so a client's cached picture changes when the picture does
//! and stays when only tags change.

use std::collections::BTreeSet;
use std::path::Path;

use octo_library::read::RawRead;
/// The one mark function: the readers mark pictures with it as they read them.
pub use octo_library::read::{PICTURE_EDGE_BYTES as EDGE_BYTES, PictureMark};
use sha2::{Digest, Sha256};

/// Sidecar image stems in the order `cover.rs` prefers them; any other name ranks after them.
pub const PREFERRED_STEMS: &[&str] = &["cover", "folder", "front", "album", "artwork", "thumb"];

/// How many of [`PREFERRED_STEMS`] come before the picture inside a song.
pub const FRONT_KINDS: usize = 3;

/// The meta key of the order of pictures the stored versions follow, and today's order.
pub const ORDER_KEY: &str = "cover_order";
pub const ORDER: &str = "2";

/// Sixteen lower-case hex digits over the parts, each length-prefixed.
fn hex16(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The version of a file's embedded pictures, in the order the file holds them; none without
/// pictures.
pub fn embedded(marks: &[PictureMark]) -> Option<String> {
    if marks.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(8 + marks.len() * 16);
    bytes.extend_from_slice(&(marks.len() as u64).to_be_bytes());
    for mark in marks {
        bytes.extend_from_slice(&mark.len.to_be_bytes());
        bytes.extend_from_slice(&mark.edges.to_be_bytes());
    }
    Some(hex16(&[b"embedded".as_slice(), bytes.as_slice()]))
}

/// The version of embedded pictures the reader counted but did not mark: the file's size and
/// modification time, so it changes whenever the file does.
pub fn whole_file(size: u64, mtime_ns: i64) -> String {
    hex16(&[
        b"file".as_slice(),
        size.to_be_bytes().as_slice(),
        mtime_ns.to_be_bytes().as_slice(),
    ])
}

/// The embedded version of a fresh read of a file of `size` bytes modified at `mtime_ns`: its
/// marked pictures, else the whole file's when the reader did not mark them; none without
/// pictures.
pub fn of_read(raw: &RawRead, size: u64, mtime_ns: i64) -> Option<String> {
    if !raw.has_picture {
        return None;
    }
    match raw.picture_marks.as_deref() {
        Some(marks) if !marks.is_empty() => embedded(marks),
        _ => Some(whole_file(size, mtime_ns)),
    }
}

/// The version of a sidecar picture: its name, size and modification time.
pub fn sidecar(name: &str, size: u64, mtime_ns: i64) -> String {
    hex16(&[
        b"sidecar".as_slice(),
        name.as_bytes(),
        size.to_be_bytes().as_slice(),
        mtime_ns.to_be_bytes().as_slice(),
    ])
}

/// How `cover.rs` ranks a folder's images: the preferred stems first, in order, then the rest,
/// each rank by lower-case name.
pub fn sidecar_rank(name: &str) -> (usize, String) {
    let lower = name.to_ascii_lowercase();
    let stem = Path::new(&lower)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let position = PREFERRED_STEMS
        .iter()
        .position(|preferred| *preferred == stem)
        .unwrap_or(PREFERRED_STEMS.len());
    (position, lower)
}

/// Whether an image comes before the picture inside a song.
pub fn is_front(name: &str) -> bool {
    sidecar_rank(name).0 < FRONT_KINDS
}

/// An album's version over the order of pictures and every version its cover can come from (its
/// present songs' pictures and the sidecars of the folders it shows), each counted once, so a
/// track that adds no new picture leaves it as it was; none when no part has a version.
pub fn album<'a>(parts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let distinct: BTreeSet<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    if distinct.is_empty() {
        return None;
    }
    let mut items: Vec<&[u8]> = vec![b"album".as_slice(), ORDER.as_bytes()];
    items.extend(distinct.iter().map(|part| part.as_bytes()));
    Some(hex16(&items))
}

/// A new version for a cover Octo set itself: never the one it replaces.
pub fn bumped(previous: Option<&str>, now_ms: i64) -> String {
    let mut round: u64 = 0;
    loop {
        let next = hex16(&[
            b"set".as_slice(),
            previous.unwrap_or("").as_bytes(),
            now_ms.to_be_bytes().as_slice(),
            round.to_be_bytes().as_slice(),
        ]);
        if previous != Some(next.as_str()) {
            return next;
        }
        round += 1;
    }
}

/// A cover art id: `<prefix>-<id>_<version>`, or `<prefix>-<id>` with no stored version.
pub fn versioned(prefix: &str, id: &str, cover_v: Option<&str>) -> String {
    match cover_v.filter(|version| !version.is_empty()) {
        Some(version) => format!("{prefix}-{id}_{version}"),
        None => format!("{prefix}-{id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_is_sixteen_lower_case_hex_digits() {
        for version in [
            embedded(&[PictureMark::of(b"jpeg")]).expect("a picture"),
            sidecar("cover.jpg", 10, 20),
            bumped(None, 5),
        ] {
            assert_eq!(version.len(), 16, "{version}");
            assert!(
                version
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{version}"
            );
        }
    }

    #[test]
    fn the_embedded_version_follows_the_pictures_only() {
        assert_eq!(embedded(&[]), None, "no picture, no version");
        let picture = vec![7u8; 20_000];
        let one = embedded(&[PictureMark::of(&picture)]);
        assert_eq!(
            one,
            embedded(&[PictureMark::of(&picture)]),
            "the same picture, the same version"
        );
        let mut recolored = picture.clone();
        recolored[0] = 8;
        assert_ne!(one, embedded(&[PictureMark::of(&recolored)]), "a new first byte");
        let mut longer = picture.clone();
        longer.push(7);
        assert_ne!(one, embedded(&[PictureMark::of(&longer)]), "a new length");
        let two = embedded(&[PictureMark::of(&picture), PictureMark::of(&recolored)]);
        let swapped = embedded(&[PictureMark::of(&recolored), PictureMark::of(&picture)]);
        assert_ne!(two, swapped, "the order the file holds them");
        let read_by_ends =
            PictureMark::from_edges(20_000, &picture[..EDGE_BYTES], &picture[20_000 - EDGE_BYTES..]);
        assert_eq!(
            read_by_ends,
            PictureMark::of(&picture),
            "seeking readers mark the same"
        );
    }

    #[test]
    fn a_sidecar_version_follows_its_name_size_and_time() {
        let base = sidecar("cover.jpg", 100, 5);
        assert_eq!(base, sidecar("cover.jpg", 100, 5));
        assert_ne!(base, sidecar("folder.jpg", 100, 5));
        assert_ne!(base, sidecar("cover.jpg", 101, 5));
        assert_ne!(base, sidecar("cover.jpg", 100, 6));
    }

    #[test]
    fn a_cover_octo_sets_always_gets_a_new_version() {
        let first = bumped(None, 1_000);
        let second = bumped(Some(&first), 1_000);
        assert_ne!(first, second);
        assert_ne!(second, bumped(Some(&second), 1_000));
    }

    #[test]
    fn ids_carry_the_version_when_there_is_one() {
        assert_eq!(
            versioned("mf", "abc", Some("0123456789abcdef")),
            "mf-abc_0123456789abcdef"
        );
        assert_eq!(versioned("al", "abc", None), "al-abc");
        assert_eq!(versioned("al", "abc", Some("")), "al-abc");
    }

    fn read(has_picture: bool, picture_marks: Option<Vec<PictureMark>>) -> RawRead {
        RawRead {
            container: octo_library::read::Container::Flac,
            source: octo_library::read::ExtractSource::Rust,
            tags: Default::default(),
            audio: Default::default(),
            has_picture,
            lyrics: Default::default(),
            picture_marks,
        }
    }

    #[test]
    fn a_read_is_versioned_by_its_marks_else_by_the_whole_file() {
        let mark = PictureMark::of(b"front");
        assert_eq!(
            of_read(&read(false, Some(Vec::new())), 10, 20),
            None,
            "no picture"
        );
        assert_eq!(of_read(&read(true, Some(vec![mark])), 10, 20), embedded(&[mark]));
        assert_eq!(
            of_read(&read(true, Some(vec![mark])), 11, 21),
            embedded(&[mark]),
            "marks ignore the stat"
        );
        assert_eq!(
            of_read(&read(true, None), 10, 20),
            Some(whole_file(10, 20)),
            "counted, not marked"
        );
        assert_ne!(whole_file(10, 20), whole_file(11, 20));
        assert_ne!(whole_file(10, 20), whole_file(10, 21));
    }

    #[test]
    fn sidecars_rank_as_cover_rs_ranks_them() {
        let mut names = vec!["zebra.jpg", "Folder.png", "back.jpg", "cover.jpg", "thumb.gif"];
        names.sort_by_key(|name| sidecar_rank(name));
        assert_eq!(
            names,
            ["cover.jpg", "Folder.png", "thumb.gif", "back.jpg", "zebra.jpg"]
        );
    }

    #[test]
    fn an_album_version_counts_each_version_once_in_any_order() {
        assert_eq!(album([]), None);
        assert_eq!(album([""]), None);
        let one = album(["a", "b"]);
        assert!(one.is_some());
        assert_eq!(one, album(["b", "a", "b"]), "order and repeats change nothing");
        assert_ne!(one, album(["a"]));
        assert_ne!(one, album(["a", "c"]));
    }
}
