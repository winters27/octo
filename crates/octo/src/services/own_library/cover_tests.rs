use super::*;
use crate::services::own_library::test_kit::{Kit, song};

async fn images_at(kit: &Kit, path: &str) -> (Vec<String>, Vec<String>) {
    let path = path.as_bytes().to_vec();
    kit.store
        .read(move |conn| {
            let ak: i64 = conn.query_row("SELECT album_fk FROM song WHERE rel_path = ?1", [path], |row| {
                row.get(0)
            })?;
            let images = images_of(&album_folders(conn, ak)?);
            let names = |paths: Vec<LibPath>| paths.iter().map(|path| path.display().into_owned()).collect();
            Ok((names(images.before), names(images.after)))
        })
        .await
        .expect("the album's images")
}

async fn version(kit: &Kit, table: &str, path: &str) -> Option<String> {
    let sql = match table {
        "song" => "SELECT cover_v FROM song WHERE rel_path = ?1",
        _ => "SELECT a.cover_v FROM album a JOIN song s ON s.album_fk = a.ak WHERE s.rel_path = ?1",
    };
    kit.query_with(sql, path.as_bytes().to_vec(), |row| row.get(0))
        .await
}

#[tokio::test]
async fn front_images_come_before_the_songs_picture_and_the_rest_after_it() {
    let kit = Kit::new().await;
    kit.fs.write("A/1.flac", &song("One", "Al", "Ar", 1), 10);
    for name in ["back.jpg", "album.jpg", "Front.png", "folder.jpg", "cover.webp"] {
        kit.fs.write(&format!("A/{name}"), "picture", 10);
    }
    kit.whole_pass().await;
    let (before, after) = images_at(&kit, "A/1.flac").await;
    assert_eq!(before, ["A/cover.webp", "A/folder.jpg", "A/Front.png"]);
    assert_eq!(after, ["A/album.jpg", "A/back.jpg"]);
    kit.close().await;
}

#[tokio::test]
async fn an_album_over_disc_folders_shows_the_image_of_the_folder_that_holds_them() {
    let kit = Kit::new().await;
    kit.fs.write("Ar/Al/CD1/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("Ar/Al/CD2/1.flac", &song("Two", "Al", "Ar", 2), 10);
    kit.fs.write("Ar/Al/cover.jpg", "first", 10);
    kit.whole_pass().await;
    assert_eq!(images_at(&kit, "Ar/Al/CD1/1.flac").await.0, ["Ar/Al/cover.jpg"]);
    let album = version(&kit, "album", "Ar/Al/CD1/1.flac").await;
    assert!(album.is_some(), "the album has a version");
    assert_eq!(
        version(&kit, "song", "Ar/Al/CD2/1.flac").await,
        album,
        "a song shows it too"
    );

    kit.fs.write("Ar/Al/cover.jpg", "second picture", 20);
    kit.whole_pass().await;
    let next = version(&kit, "album", "Ar/Al/CD1/1.flac").await;
    assert_ne!(next, album, "a new picture above the discs, a new version");
    assert_eq!(version(&kit, "song", "Ar/Al/CD1/1.flac").await, next);
    kit.close().await;
}

#[tokio::test]
async fn the_image_above_an_album_is_its_own_only_while_no_other_album_is_there() {
    let kit = Kit::new().await;
    kit.fs.write("Ar/Al/1.flac", &song("One", "Al", "Ar", 1), 10);
    kit.fs.write("Ar/folder.jpg", "the artist", 10);
    kit.whole_pass().await;
    assert_eq!(images_at(&kit, "Ar/Al/1.flac").await.0, ["Ar/folder.jpg"]);
    assert!(version(&kit, "album", "Ar/Al/1.flac").await.is_some());

    kit.fs.write("Ar/Bl/1.flac", &song("Uno", "Bl", "Ar", 1), 10);
    kit.whole_pass().await;
    assert!(images_at(&kit, "Ar/Al/1.flac").await.0.is_empty());
    assert_eq!(
        version(&kit, "album", "Ar/Al/1.flac").await,
        None,
        "the first album no longer shows it, so its version goes"
    );
    assert_eq!(version(&kit, "song", "Ar/Al/1.flac").await, None);

    kit.fs.rename("Ar/Bl/1.flac", "Else/1.flac");
    kit.whole_pass().await;
    assert_eq!(images_at(&kit, "Ar/Al/1.flac").await.0, ["Ar/folder.jpg"]);
    assert!(
        version(&kit, "album", "Ar/Al/1.flac").await.is_some(),
        "alone again once the other moved out"
    );
    kit.close().await;
}

#[tokio::test]
async fn a_version_changes_when_the_shown_picture_does() {
    let kit = Kit::new().await;
    kit.fs.write(
        "A/1.flac",
        &format!("{};pic=front", song("One", "Al", "Ar", 1)),
        10,
    );
    kit.fs.write("A/2.flac", &song("Two", "Al", "Ar", 2), 10);
    kit.fs.write("A/album.jpg", "after the picture inside", 10);
    kit.whole_pass().await;
    let album = version(&kit, "album", "A/1.flac").await;
    assert_eq!(
        version(&kit, "song", "A/2.flac").await,
        album,
        "a song without a picture shows the album's, which is the one inside the first song"
    );
    kit.fs.write("A/cover.jpg", "now first", 20);
    kit.whole_pass().await;
    assert_ne!(version(&kit, "album", "A/1.flac").await, album);
    let folder: Option<String> = kit
        .query("SELECT cover_v FROM folder WHERE rel_path = x'41'", |row| {
            row.get(0)
        })
        .await;
    assert_eq!(version(&kit, "song", "A/2.flac").await, folder);
    kit.close().await;
}
