//! Tests of what a pick reads before its search: an artist's music in Lidarr and in its folder,
//! and the waits on Lidarr's own commands.

use super::*;

#[test]
fn audio_in_a_folder_counts_and_a_dot_folder_never_does() {
    let root = tempfile::tempdir().expect("a temp dir");
    let held = root.path().join(".octo-incoming/held/1");
    std::fs::create_dir_all(&held).expect("the folder");
    std::fs::write(held.join("01 - Angel.flac"), b"held").expect("written");
    std::fs::write(root.path().join("cover.jpg"), b"art").expect("written");
    assert!(!holds_audio(root.path()));

    let album = root.path().join("Mezzanine");
    std::fs::create_dir_all(&album).expect("the folder");
    std::fs::write(album.join("03 - Teardrop.FLAC"), b"the user's").expect("written");
    assert!(holds_audio(root.path()));
    assert!(!holds_audio(&root.path().join("missing")));
}

/// A folder holding a link back up its own tree is read once: the look ends, with or without
/// audio, instead of following the loop for ever.
#[test]
fn a_folder_linking_back_up_its_tree_is_read_once() {
    let root = tempfile::tempdir().expect("a temp dir");
    let artist = root.path().join("Massive Attack");
    std::fs::create_dir_all(&artist).expect("the folder");
    let link = artist.join("again");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&artist, &link).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&artist, &link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let linked = false;
    if !linked {
        // This system lets nobody but an administrator make a link: nothing to read here.
        return;
    }
    assert!(!holds_audio(root.path()));

    std::fs::write(artist.join("01 - Angel.flac"), b"the user's").expect("written");
    assert!(holds_audio(root.path()));
}

#[test]
fn octo_root_uses_shared_music_folder_over_pending_save() {
    let settings = Arc::new(SettingsStore::for_tests(octo_core::settings::AppSettings {
        subsonic: octo_core::settings::SubsonicSettings {
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    settings.set_raw("Library:DownloadPath", Some("/start-music"));
    let music_folder = MusicFolder::new(&settings);
    let music = LidarrArtistMusic::with_music_folder(
        Arc::new(LidarrClient::new(settings.clone())),
        settings.clone(),
        music_folder.clone(),
    );

    settings.set_raw("Library:DownloadPath", Some("/saved-for-restart"));
    assert_eq!(music.octo_root(), "/start-music");

    music_folder.set_for_tests("/override-music");
    assert_eq!(music.octo_root(), "/override-music");
}
