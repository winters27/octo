use std::sync::Arc;

use octo_core::settings::{AppSettings, SettingsStore, SubsonicSettings};
use serde_json::json;

use super::*;
use crate::services::subsonic::NavidromeIdentityService;

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("listed")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn auto_path_is_next_to_the_music_folder() {
    let settings = AppSettings::default();
    assert!(settings.family.members_path_is_auto());
    assert_eq!(resolve_in(&settings, "/srv/music/"), "/srv/music/.octo-family");
    assert_eq!(mode_of("/srv/music/.octo-family"), PlaceMode::NextToMusic);
    assert_eq!(mode_of("/members"), PlaceMode::Custom);

    // The same folder downloads go to: Library:DownloadPath when Navidrome's is not detected.
    let music = tempfile::tempdir().expect("a temp dir");
    let store = Arc::new(SettingsStore::for_tests(AppSettings {
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    }));
    let root = music.path().to_string_lossy().into_owned();
    store.set_raw("Library:DownloadPath", Some(&root));
    let identity = NavidromeIdentityService::new(
        store.clone(),
        crate::services::http_client_factory::default_client(),
    );
    let music_folder = MusicFolder::with_identity(&store, identity);
    assert_eq!(music_root(&music_folder), root);
    assert_eq!(resolve(&store, &music_folder), format!("{root}/.octo-family"));

    // A later Library:DownloadPath save waits for the restart.
    store.set_raw("Library:DownloadPath", Some("/other-music"));
    assert_eq!(music_root(&music_folder), root);
    assert_eq!(resolve(&store, &music_folder), format!("{root}/.octo-family"));

    // A folder written in the setting is used as it is.
    let mut chosen = AppSettings::default();
    chosen.family.members_path = "/srv/members/".into();
    assert_eq!(resolve_in(&chosen, "/srv/music"), "/srv/members");
}

async fn ensure_ndignore_in_test(music_root: &Path) -> Result<bool, GatedFsError> {
    use crate::services::gate::check::{GateCancel, PointOneOutcome, TargetSet};
    use crate::services::gate::test_kit::TestGate;

    let pool = music_root.join(".octo-family");
    let tg = TestGate::new(music_root, &pool);
    let mut unlocked = tg.mint_unlocked();
    let passes = match tg
        .gate
        .point_one(&mut unlocked, TargetSet::music_root(), &GateCancel::none())
        .await
    {
        PointOneOutcome::Pass(pass) => pass.into_passes(),
        other => panic!("expected pass, got {other:?}"),
    };
    ensure_ndignore_with_pass(&passes, music_root)
}

#[tokio::test]
async fn ndignore_line_added_once_and_other_lines_kept() {
    let music = tempfile::tempdir().expect("a temp dir");
    let file = music.path().join(".ndignore");
    std::fs::write(&file, "# kept out\nlive/\n*.tmp").expect("written");
    assert!(ensure_ndignore_in_test(music.path()).await.expect("added"));
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        "# kept out\nlive/\n*.tmp\n.octo-family/\n"
    );
    assert!(
        !ensure_ndignore_in_test(music.path()).await.expect("checked"),
        "the line is added once"
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        "# kept out\nlive/\n*.tmp\n.octo-family/\n"
    );
    assert_eq!(
        files_in(music.path()),
        vec![".ndignore"],
        "no temporary file is left"
    );

    // A line the owner wrote another way counts, and Windows line endings stay.
    std::fs::write(&file, "/.octo-family\r\n").expect("written");
    assert!(!ensure_ndignore_in_test(music.path()).await.expect("checked"));
    std::fs::write(&file, "a\r\nb\r\n").expect("written");
    assert!(ensure_ndignore_in_test(music.path()).await.expect("added"));
    assert_eq!(
        std::fs::read_to_string(&file).expect("read"),
        "a\r\nb\r\n.octo-family/\r\n"
    );
}

#[tokio::test]
async fn ndignore_created_when_missing() {
    let music = tempfile::tempdir().expect("a temp dir");
    assert!(ensure_ndignore_in_test(music.path()).await.expect("made"));
    assert_eq!(
        std::fs::read_to_string(music.path().join(".ndignore")).expect("read"),
        ".octo-family/\n"
    );
    assert_eq!(files_in(music.path()), vec![".ndignore"]);
    // The page says to add the line by hand only while it is missing.
    let path = format!("{}/.octo-family", music.path().to_string_lossy());
    assert!(!say_all(&next_to_music_message(&path, None), Lang::En).contains("Add the line"));
    let bare = tempfile::tempdir().expect("a temp dir");
    let path = format!("{}/.octo-family", bare.path().to_string_lossy());
    let english = say_all(&next_to_music_message(&path, None), Lang::En);
    assert!(english.contains("Add the line .octo-family/"), "{english}");
    let russian = say_all(&next_to_music_message(&path, None), Lang::Ru);
    let mut allowed = octo_core::i18n::brands();
    allowed.extend([
        path.clone(),
        format!("{}/.ndignore", bare.path().to_string_lossy()),
        ".octo-family/".to_string(),
    ]);
    assert_eq!(octo_core::i18n::latin_left(&russian, &allowed), None, "{russian}");
}

const MOUNTS: &str = "\
/dev/sda1 / ext4 rw,relatime 0 0
proc /proc proc rw,nosuid 0 0
gdrive: /music fuse.rclone rw,nosuid,nodev,user_id=0 0 0
//nas/share /mnt/my\\040music cifs rw,vers=3.0 0 0
nas:/export /mnt/nfs nfs4 rw 0 0
host:/srv /mnt/ssh fuse.sshfs rw 0 0
";

#[test]
fn rclone_mount_names_the_links_flag() {
    assert_eq!(
        mount_type(MOUNTS, Path::new("/music/.octo-family")).as_deref(),
        Some("fuse.rclone")
    );
    let hint = link_hint_from(MOUNTS, "/music/.octo-family");
    let message = hint.message(Lang::En);
    assert!(
        message.contains(
            "Add --vfs-links to the rclone mount that holds your music, then turn Family off and on to check again."
        ),
        "{message}"
    );
    assert!(message.ends_with("Family works either way."), "{message}");
    assert!(hint.fix.render(Lang::En).contains("--vfs-links"));
    let russian = hint.message(Lang::Ru);
    let mut allowed = octo_core::i18n::brands();
    allowed.extend(["--vfs-links".to_string(), "rclone".to_string()]);
    assert_eq!(octo_core::i18n::latin_left(&russian, &allowed), None, "{russian}");
    // A folder on the local disk is not the rclone mount, though its name begins the same.
    assert_eq!(
        mount_type(MOUNTS, Path::new("/musicbox")).as_deref(),
        Some("ext4")
    );
}

#[test]
fn cifs_mount_names_mfsymlinks() {
    let hint = link_hint_from(MOUNTS, "/mnt/my music/.octo-family");
    let message = hint.message(Lang::En);
    assert!(
        message.starts_with("Your music is on a network share."),
        "{message}"
    );
    assert!(
        message.contains("Add the mfsymlinks mount option so a song two members want is stored once."),
        "{message}"
    );
    assert!(message.ends_with("Family works either way."));
    let smb3 = link_hint_from("//nas/a /data smb3 rw 0 0\n", "/data/x");
    assert!(smb3.fix.render(Lang::En).contains("mfsymlinks"));
}

#[test]
fn unknown_fuse_mount_gives_the_general_note() {
    let general = "Your storage cannot keep links, so Family stores a copy for each member who wants a song. Check your storage's docs for symlink support. Family works either way.";
    assert_eq!(
        link_hint_from(MOUNTS, "/mnt/ssh/members").message(Lang::En),
        general
    );
    assert_eq!(
        link_hint_from(MOUNTS, "/mnt/nfs/members").message(Lang::En),
        general
    );
    assert_eq!(link_hint_from("", "/members").message(Lang::En), general);
    let russian = link_hint_from("", "/members").message(Lang::Ru);
    assert_eq!(
        octo_core::i18n::latin_left(&russian, &octo_core::i18n::brands()),
        None,
        "{russian}"
    );
}

#[test]
fn navidrome_dot_folder_answer_is_read() {
    let answer = json!({
        "id": "config",
        "configFile": "/data/navidrome.toml",
        "config": { "Scanner": { "Enabled": true, "IgnoreDotFolders": false } }
    });
    assert_eq!(dot_folder_setting(&answer), Some(false));
    let text = json!({ "config": { "scanner": { "ignoreDotFolders": "true" } } });
    assert_eq!(dot_folder_setting(&text), Some(true));
    assert_eq!(dot_folder_setting(&json!({ "config": {} })), None);
    assert_eq!(dot_folders_json(None), json!("unknown"));
    assert_eq!(dot_folders_json(Some(false)), json!(false));
}

#[test]
fn a_chosen_folder_must_be_a_full_plain_path() {
    assert_eq!(parse_choice(None).expect("fine"), Choice::AsSet);
    assert_eq!(
        parse_choice(Some("nexttomusic")).expect("fine"),
        Choice::NextToMusic
    );
    assert_eq!(
        parse_choice(Some("/srv/family/")).expect("fine"),
        Choice::Folder("/srv/family".into())
    );
    for bad in ["members", "/", "/srv/../etc", "/srv/./x", "/a\nb"] {
        assert!(parse_choice(Some(bad)).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn an_empty_members_like_folder_is_not_pinned_and_a_marked_one_sticks() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let root = dir.path().join("members");
    std::fs::create_dir(&root).expect("an empty mount point");
    let limit = Duration::from_millis(2000);
    let answer: &'static LegacyAnswer = Box::leak(Box::new(LegacyAnswer::new()));
    assert!(
        !legacy_allows_pin(answer, root.clone(), limit).await,
        "an empty folder may be a disk not mounted yet"
    );
    assert!(!answer.in_use());
    let pool = root.join(POOL_FOLDER);
    std::fs::create_dir_all(&pool).expect("the disk is mounted");
    std::fs::write(
        pool.join(POOL_MARKER),
        "Octo keeps the family's downloads in this folder.\ntoken: 0123456789abcdef0123456789abcdef\n",
    )
    .expect("its marker");
    assert!(legacy_allows_pin(answer, root.clone(), limit).await);
    assert!(answer.in_use());
    std::fs::remove_dir_all(&pool).expect("the disk goes again");
    assert_eq!(
        answer.refresh(root.clone(), limit).await,
        Some(LegacyLook::FolderWithoutPool)
    );
    assert!(answer.in_use(), "a true answer sticks");
    let nothing: &'static LegacyAnswer = Box::leak(Box::new(LegacyAnswer::new()));
    assert!(
        legacy_allows_pin(nothing, dir.path().join("no-such-folder"), limit).await,
        "nothing there: the folder in use is saved"
    );
    assert!(!nothing.in_use());
}

#[tokio::test]
async fn settle_next_to_music_refuses_to_write_when_music_root_gate_is_closed() {
    use std::sync::Arc;

    use crate::app::TestServices;
    use crate::services::gate::check::TargetChecker;
    use crate::services::gate::gated_fs::Target;
    use crate::services::gate::test_kit::ScriptedChecker;

    let dir = tempfile::tempdir().expect("tempdir");
    let music_dir = dir.path().join("music");
    std::fs::create_dir_all(&music_dir).expect("music dir");
    let pool_dir = music_dir.join(FAMILY_FOLDER);

    let checker = Arc::new(ScriptedChecker::new(music_dir.clone(), pool_dir.clone()));
    checker.set_wait(Target::MusicRoot, "Music folder is not mounted.", false);

    let mut settings = AppSettings::default();
    settings.subsonic.auto_detect_download_path = false;
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            raw_settings: vec![(
                "Library:DownloadPath".to_string(),
                music_dir.to_string_lossy().into_owned(),
            )],
            gate_checker: Some(Arc::clone(&checker) as Arc<dyn TargetChecker>),
            ..TestServices::default()
        },
    );

    let err = settle(&state, Choice::NextToMusic)
        .await
        .expect_err("must refuse writing next to a closed music root");
    assert_eq!(err.to_string(), "The music folder is not available right now.");
    let russian = err.say(Lang::Ru);
    assert_eq!(
        octo_core::i18n::latin_left(&russian, &octo_core::i18n::brands()),
        None,
        "{russian}"
    );
    assert!(
        !pool_dir.exists(),
        ".octo-family must not be created on a closed music mount"
    );
}
