//! Where the picture of a song, album, artist or folder can come from, best first, in the order
//! `own_library::cover` gives.

use std::path::{Path, PathBuf};

use octo_library::LibPath;
use rusqlite::{Connection, OptionalExtension, params};

use super::{join_lib_path, root_from_blob};
use crate::services::own_library::cover::{self, AlbumImages};
use crate::services::own_library::cover_v;
use crate::services::own_library::id_authority::{self, IdKind};

/// One place a picture can be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverSource {
    /// An image file.
    Image(PathBuf),
    /// The picture inside an audio file.
    Embedded(PathBuf),
}

/// What `getCoverArt` reads: the first source with a readable picture is served.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverTarget {
    pub sources: Vec<CoverSource>,
}

impl CoverTarget {
    /// One image file.
    pub fn image(path: PathBuf) -> CoverTarget {
        CoverTarget {
            sources: vec![CoverSource::Image(path)],
        }
    }

    fn add(&mut self, source: CoverSource) {
        if !self.sources.contains(&source) {
            self.sources.push(source);
        }
    }

    fn add_images(&mut self, root: &Path, images: &[LibPath]) {
        for image in images {
            self.add(CoverSource::Image(join_lib_path(root, image)));
        }
    }
}

/// A song's own picture, the front image beside it, then its album's chain.
pub(super) fn of_song(conn: &Connection, id: &str, s_lib: &str) -> rusqlite::Result<Option<CoverTarget>> {
    let Some(resolved) = id_authority::resolve(conn, IdKind::Song, id)? else {
        return Ok(None);
    };
    let row: Option<(Vec<u8>, Vec<u8>, bool, Option<i64>, Option<i64>)> = conn
        .query_row(
            &format!(
                "SELECT l.root, s.rel_path, s.has_cover_art, s.folder_fk, s.album_fk
                 FROM song s JOIN library l ON l.lib = s.lib
                 WHERE s.sk = ?1 AND s.missing_since IS NULL AND s.outside_root = 0
                   AND s.rel_path IS NOT NULL AND {s_lib}"
            ),
            [resolved.key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    let Some((root, rel, has_picture, folder, album)) = row else {
        return Ok(None);
    };
    let root = root_from_blob(root);
    let own = CoverSource::Embedded(join_lib_path(&root, &LibPath::from_bytes(rel)));
    let mut target = CoverTarget::default();
    if has_picture {
        target.add(own.clone());
    }
    let beside = match folder
        .map(|fk| cover::read_folder(conn, fk))
        .transpose()?
        .flatten()
    {
        Some(folder) => cover::images_of(&[folder]),
        None => AlbumImages::default(),
    };
    target.add_images(&root, &beside.before);
    if let Some(ak) = album {
        add_album(conn, ak, &root, &mut target)?;
    }
    target.add_images(&root, &beside.after);
    target.add(own);
    Ok(Some(target))
}

pub(super) fn of_album(conn: &Connection, id: &str, a_lib: &str) -> rusqlite::Result<Option<CoverTarget>> {
    match id_authority::resolve(conn, IdKind::Album, id)? {
        Some(resolved) => of_album_key(conn, resolved.key, a_lib),
        None => Ok(None),
    }
}

/// The number right after `stem` in an image's name: 2 in `disc2.jpg` and `CD 2 front.png`.
fn disc_in_name(name: &str) -> Option<i64> {
    let lower = name.to_ascii_lowercase();
    let rest = ["disc", "cd"].iter().find_map(|stem| lower.strip_prefix(stem))?;
    let digits: String = rest
        .trim_start_matches([' ', '-', '_'])
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// A disc's picture, asked for as `<album id>:<disc>` (Navidrome's `dc-` ids): the image named
/// after the disc's number, the front image of the disc's own folder, the one named after its
/// subtitle, the picture inside its songs, then the album's.
pub(super) fn of_disc(conn: &Connection, id: &str, a_lib: &str) -> rusqlite::Result<Option<CoverTarget>> {
    let Some((album, disc)) = id.split_once(':') else {
        return Ok(None);
    };
    let (Ok(disc), Some(resolved)) = (
        disc.parse::<i64>(),
        id_authority::resolve(conn, IdKind::Album, album)?,
    ) else {
        return Ok(None);
    };
    let Some(whole) = of_album_key(conn, resolved.key, a_lib)? else {
        return Ok(None);
    };
    let (root, discs): (Vec<u8>, String) = conn.query_row(
        "SELECT l.root, a.discs FROM album a JOIN library l ON l.lib = a.lib WHERE a.ak = ?1",
        [resolved.key],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let root = root_from_blob(root);
    let subtitle = super::os_fields::discs_of(&discs)
        .remove(&disc)
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let songs: Vec<(Option<i64>, Vec<u8>, bool)> = conn
        .prepare_cached(
            "SELECT folder_fk, rel_path, has_cover_art FROM song
             WHERE album_fk = ?1 AND disc_number = ?2 AND missing_since IS NULL AND outside_root = 0
               AND rel_path IS NOT NULL
             ORDER BY track_number, sk",
        )?
        .query_map([resolved.key, disc], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let folders = cover::album_folders(conn, resolved.key)?;
    let named = |wanted: &dyn Fn(&str) -> bool| -> Vec<LibPath> {
        folders
            .iter()
            .flat_map(|folder| {
                folder
                    .images
                    .iter()
                    .filter(|name| wanted(name))
                    .map(|name| folder.rel.join(&LibPath::from_text(name)))
            })
            .collect()
    };
    let mut target = CoverTarget::default();
    target.add_images(&root, &named(&|name| disc_in_name(name) == Some(disc)));
    let own: Vec<cover::ImageFolder> = folders
        .iter()
        .filter(|folder| folders.len() > 1 && songs.iter().any(|(fk, ..)| *fk == Some(folder.fk)))
        .cloned()
        .collect();
    target.add_images(&root, &cover::images_of(&own).before);
    if !subtitle.is_empty() {
        let is_subtitle = |name: &str| {
            Path::new(name)
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().to_lowercase() == subtitle)
        };
        target.add_images(&root, &named(&is_subtitle));
    }
    let flagged = songs.iter().find(|(.., has_picture)| *has_picture);
    if let Some((_, rel, _)) = flagged {
        let path = join_lib_path(&root, &LibPath::from_bytes(rel.clone()));
        target.add(CoverSource::Embedded(path));
    }
    for source in whole.sources {
        target.add(source);
    }
    if flagged.is_none()
        && let Some((_, rel, _)) = songs.first()
    {
        let path = join_lib_path(&root, &LibPath::from_bytes(rel.clone()));
        target.add(CoverSource::Embedded(path));
    }
    Ok(Some(target))
}

fn of_album_key(conn: &Connection, ak: i64, a_lib: &str) -> rusqlite::Result<Option<CoverTarget>> {
    let root: Option<Vec<u8>> = conn
        .query_row(
            &format!(
                "SELECT l.root FROM album a JOIN library l ON l.lib = a.lib
                 WHERE a.ak = ?1 AND a.missing_since IS NULL AND {a_lib}"
            ),
            [ak],
            |row| row.get(0),
        )
        .optional()?;
    let Some(root) = root else {
        return Ok(None);
    };
    let mut target = CoverTarget::default();
    add_album(conn, ak, &root_from_blob(root), &mut target)?;
    Ok(Some(target))
}

/// The album's front images, the picture inside its first song that has one, then its other
/// images (falling back to the first song's embedded art when no row carries `has_cover_art = 1`).
fn add_album(conn: &Connection, ak: i64, root: &Path, target: &mut CoverTarget) -> rusqlite::Result<()> {
    let images = cover::images_of(&cover::album_folders(conn, ak)?);
    target.add_images(root, &images.before);
    let picture: Option<Vec<u8>> = conn
        .prepare_cached(
            "SELECT rel_path FROM song
             WHERE album_fk = ?1 AND missing_since IS NULL AND outside_root = 0
               AND rel_path IS NOT NULL AND has_cover_art = 1
             ORDER BY disc_number, sk LIMIT 1",
        )?
        .query_row([ak], |row| row.get(0))
        .optional()?;
    if let Some(rel) = picture {
        let path = join_lib_path(root, &LibPath::from_bytes(rel));
        target.add(CoverSource::Embedded(path));
        target.add_images(root, &images.after);
    } else {
        target.add_images(root, &images.after);
        let fallback: Option<Vec<u8>> = conn
            .prepare_cached(
                "SELECT rel_path FROM song
                 WHERE album_fk = ?1 AND missing_since IS NULL AND outside_root = 0
                   AND rel_path IS NOT NULL
                 ORDER BY disc_number, track_number, sk LIMIT 1",
            )?
            .query_row([ak], |row| row.get(0))
            .optional()?;
        if let Some(rel) = fallback {
            let path = join_lib_path(root, &LibPath::from_bytes(rel));
            target.add(CoverSource::Embedded(path));
        }
    }
    Ok(())
}

/// The cover of an album by the artist, else of one they only sing on.
pub(super) fn of_artist(
    conn: &Connection,
    id: &str,
    a_lib: &str,
    s_lib: &str,
) -> rusqlite::Result<Option<CoverTarget>> {
    let Some(resolved) = id_authority::resolve(conn, IdKind::Artist, id)? else {
        return Ok(None);
    };
    let album: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT a.ak FROM album a
                 WHERE a.missing_since IS NULL AND {a_lib}
                   AND (a.album_artist_id = ?1 OR a.ak IN (
                       SELECT s.album_fk FROM song_artist sa JOIN song s ON s.sk = sa.sk
                       WHERE sa.rk = ?2 AND s.missing_since IS NULL AND s.outside_root = 0
                         AND s.rel_path IS NOT NULL AND {s_lib}
                   ))
                 ORDER BY a.album_artist_id = ?1 DESC, a.compilation ASC,
                          (a.embed_art_path IS NOT NULL) DESC, a.created_utc DESC, a.ak ASC
                 LIMIT 1"
            ),
            params![resolved.live_id, resolved.key],
            |row| row.get(0),
        )
        .optional()?;
    match album {
        Some(ak) => of_album_key(conn, ak, a_lib),
        None => Ok(None),
    }
}

/// The cover art id of the first album under a folder without an image of its own.
pub(super) fn id_under(conn: &Connection, lib: i64, dir: &LibPath) -> rusqlite::Result<Option<String>> {
    let Some(ak) = cover::first_album_under(conn, lib, dir)? else {
        return Ok(None);
    };
    let (id, version): (String, Option<String>) = conn
        .prepare_cached("SELECT id, cover_v FROM album WHERE ak = ?1")?
        .query_row([ak], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(Some(cover_v::versioned("al", &id, version.as_deref())))
}

/// A folder's own images, else the cover of the first album under it.
pub(super) fn of_folder(conn: &Connection, id: &str, f_lib: &str) -> rusqlite::Result<Option<CoverTarget>> {
    let row: Option<(i64, i64, Vec<u8>)> = conn
        .query_row(
            &format!(
                "SELECT f.fk, f.lib, l.root FROM folder f JOIN library l ON l.lib = f.lib
                 WHERE f.id = ?1 AND f.missing_since IS NULL AND {f_lib}"
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((fk, lib, root)) = row else {
        return Ok(None);
    };
    let root = root_from_blob(root);
    let mut target = CoverTarget::default();
    let Some(folder) = cover::read_folder(conn, fk)? else {
        return Ok(None);
    };
    let under = cover::first_album_under(conn, lib, &folder.rel)?;
    let images = cover::images_of(&[folder]);
    target.add_images(&root, &images.before);
    target.add_images(&root, &images.after);
    if target.sources.is_empty()
        && let Some(ak) = under
    {
        add_album(conn, ak, &root, &mut target)?;
    }
    Ok(Some(target))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use octo_library::LibPath;
    use octo_library::extract::RustExtractor;
    use octo_library::read::{Extractor, ParseBudget};
    use octo_media::tags::{TagFile, embed_cover};

    use super::*;
    use crate::services::own_library::schema::test_db;

    fn tiny_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([180, 40, 90]));
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Jpeg)
            .expect("encode jpeg");
        out.into_inner()
    }

    #[test]
    fn opus_embed_cover_round_trips_through_rust_extractor_with_has_cover_art() {
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/rust-migration/fixtures/tags/input/input.opus");
        let dir = tempfile::tempdir().expect("tempdir");
        let opus_path = dir.path().join("track.opus");
        std::fs::copy(&fixture, &opus_path).expect("copy opus fixture");

        let mut tags = TagFile::open(&opus_path).expect("open opus");
        embed_cover(&mut tags, tiny_jpeg(), "image/jpeg");
        tags.save_fixture().expect("save opus with cover");

        let extractor = RustExtractor::new(None);
        let mut file = std::fs::File::open(&opus_path).expect("reopen opus");
        let size = file.metadata().expect("metadata").len();
        let raw = extractor
            .extract(
                &mut file,
                &LibPath::from_text("track.opus"),
                size,
                &ParseBudget::new(),
            )
            .expect("extract opus");
        assert!(
            raw.has_picture,
            "RustExtractor must report has_picture == true (has_cover_art == 1) after embed_cover on .opus"
        );
    }

    #[test]
    fn album_and_disc_covers_fall_back_to_first_song_when_unflagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("music");
        let conn = Connection::open_in_memory().expect("in-memory db");
        test_db::apply(&conn);
        let root_bytes = LibPath::from_os(root.as_os_str()).into_bytes();

        conn.execute(
            "INSERT INTO library (lib, name, root, created_utc) VALUES (1, 'Music', ?1, 0)",
            [&root_bytes],
        )
        .expect("insert library");
        conn.execute(
            "INSERT INTO album (ak, lib, id, name, rule, created_utc, updated_utc, discs)
             VALUES (10, 1, 'alb-1', 'Album', 'musicbrainz_albumid|albumartistid,album,albumversion', 1000, 1000, '{}')",
            [],
        )
        .expect("insert album");
        conn.execute(
            "INSERT INTO song (
                sk, lib, id, id_source, rel_path, last_rel_path, album_fk, disc_number, track_number,
                has_cover_art, birth_utc, created_utc, created_source, updated_utc
             ) VALUES
                (100, 1, 'song-1', 'minted', ?1, ?1, 10, 1, 1, 0, 1000, 1000, 'first-sight', 1000),
                (101, 1, 'song-2', 'minted', ?2, ?2, 10, 2, 1, 0, 1000, 1000, 'first-sight', 1000)",
            params![b"a/d1-t1.opus".as_slice(), b"a/d2-t1.opus".as_slice()],
        )
        .expect("insert songs");

        let album_target = of_album(&conn, "alb-1", "a.lib = 1")
            .expect("query album")
            .expect("album target");
        assert_eq!(
            album_target.sources,
            vec![CoverSource::Embedded(root.join("a/d1-t1.opus"))]
        );

        let disc2_target = of_disc(&conn, "alb-1:2", "a.lib = 1")
            .expect("query disc 2")
            .expect("disc 2 target");
        assert!(
            disc2_target
                .sources
                .contains(&CoverSource::Embedded(root.join("a/d2-t1.opus"))),
            "disc 2 target should include its first song as embedded fallback: {:?}",
            disc2_target.sources
        );
    }
}
