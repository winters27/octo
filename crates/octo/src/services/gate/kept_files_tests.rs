//! Whatever asks, the gate leaves a kept song and the pictures beside it as they are.

use std::collections::HashSet;

use parking_lot::Mutex;

use super::*;
use crate::services::gate::RealFileOps;

const WHY: &str = "Lidarr keeps this song";

#[derive(Default)]
struct Keeps {
    off: bool,
    made: Mutex<HashSet<PathBuf>>,
}

impl FileKeeper for Keeps {
    fn watches(&self) -> bool {
        !self.off
    }

    fn keeps(&self, path: &Path) -> Option<&'static str> {
        (path.components().any(|part| part.as_os_str() == "theirs") && !self.made.lock().contains(path))
            .then_some(WHY)
    }

    fn made(&self, path: &Path) {
        self.made.lock().insert(path.to_path_buf());
    }

    fn gone(&self, path: &Path) {
        self.made.lock().remove(path);
    }
}

struct Kit {
    folder: tempfile::TempDir,
    ops: KeptOps,
}

impl Kit {
    fn new(off: bool) -> Kit {
        let folder = tempfile::tempdir().expect("a folder");
        for name in [
            "theirs/a.flac",
            "theirs/cover.jpg",
            "ours/b.flac",
            "ours/cover.jpg",
        ] {
            let path = folder.path().join(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("made");
            fs::write(path, name).expect("written");
        }
        let slot = KeeperSlot::default();
        slot.set(Arc::new(Keeps {
            off,
            ..Default::default()
        }));
        Kit {
            ops: KeptOps::new(Arc::new(RealFileOps), slot),
            folder,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }
}

fn says_why<T>(answer: Result<T, OpError>) -> bool {
    answer.is_err_and(|error| error.errno == OsErrno::Perm && kept_words(&error.io) == Some(WHY))
}

#[test]
fn a_kept_song_is_never_moved_replaced_written_or_deleted() {
    let kit = Kit::new(false);
    let (song, ours) = (kit.at("theirs/a.flac"), kit.at("ours/b.flac"));
    let cover = kit.at("theirs/cover.jpg");
    let elsewhere = kit.at("ours/c.flac");
    let ops = &kit.ops;

    assert!(says_why(ops.unlink_at(OpPath::Unrooted(&song))));
    assert!(says_why(ops.unlink_at(OpPath::Unrooted(&cover))));
    assert!(says_why(
        ops.rename_at(OpPath::Unrooted(&song), OpPath::Unrooted(&elsewhere))
    ));
    assert!(says_why(
        ops.rename_at(OpPath::Unrooted(&ours), OpPath::Unrooted(&song))
    ));
    assert!(says_why(
        ops.open_at(OpPath::Unrooted(&song), OpenMode::ReadWrite)
    ));
    assert!(says_why(
        ops.open_at(OpPath::Unrooted(&song), OpenMode::CreateTrunc)
    ));
    assert!(says_why(
        ops.remove_dir_all_at(OpPath::Unrooted(&kit.at("theirs")))
    ));
    assert!(says_why(ops.rename_at(
        OpPath::Unrooted(&kit.at("theirs")),
        OpPath::Unrooted(&kit.at("moved"))
    )));
    assert_eq!(ops.kept(&song), Some(WHY));
    assert_eq!(fs::read_to_string(&song).expect("there"), "theirs/a.flac");
    assert!(ops.open_at(OpPath::Unrooted(&song), OpenMode::Read).is_ok());
}

#[test]
fn octos_own_songs_are_changed_as_ever() {
    let kit = Kit::new(false);
    let ours = kit.at("ours/b.flac");
    let beside = kit.at("theirs/octo.flac");
    let ops = &kit.ops;

    ops.rename_at(OpPath::Unrooted(&ours), OpPath::Unrooted(&beside))
        .expect("a song of Octo's goes beside Lidarr's");
    ops.open_at(OpPath::Unrooted(&beside), OpenMode::ReadWrite)
        .expect("and stays Octo's");
    ops.unlink_at(OpPath::Unrooted(&beside)).expect("to the end");
    ops.unlink_at(OpPath::Unrooted(&kit.at("ours/cover.jpg")))
        .expect("a cover of Octo's");
}

#[test]
fn a_keeper_that_watches_nothing_changes_nothing() {
    let kit = Kit::new(true);
    assert_eq!(kit.ops.kept(&kit.at("theirs/a.flac")), None);
    kit.ops
        .remove_dir_all_at(OpPath::Unrooted(&kit.at("theirs")))
        .expect("removed");
    assert!(!kit.at("theirs").exists());
}

#[test]
fn a_picture_above_kept_subfolders_is_kept_while_octos_album_picture_is_free() {
    let kit = Kit::new(false);
    let ops = &kit.ops;

    let disc_song = kit.at("theirs/Box/CD1/01.flac");
    fs::create_dir_all(disc_song.parent().expect("disc")).expect("dir");
    fs::write(&disc_song, "disc").expect("song");
    let box_cover = kit.at("theirs/Box/cover.jpg");
    fs::write(&box_cover, "jpg").expect("cover");
    assert!(says_why(ops.unlink_at(OpPath::Unrooted(&box_cover))));

    let octo_song = kit.at("theirs/OctoAlbum/01.flac");
    fs::create_dir_all(octo_song.parent().expect("octo album")).expect("dir");
    let ours = kit.at("ours/b.flac");
    ops.rename_at(OpPath::Unrooted(&ours), OpPath::Unrooted(&octo_song))
        .expect("octo owns its placed song");
    let octo_cover = kit.at("theirs/OctoAlbum/cover.jpg");
    fs::write(&octo_cover, "jpg").expect("cover");
    ops.unlink_at(OpPath::Unrooted(&octo_cover))
        .expect("picture beside Octo-only album stays editable");
}
