use std::sync::Arc;

use octo_library::LibPath;
use octo_library::rules::NavidromeVersion;

use super::*;
use crate::services::own_library::clock::ManualClock;
use crate::services::own_library::mem_fs::MemFs;
use crate::services::own_library::seam::{RootSeam, SeamConfig};
use crate::services::own_library::state::LibraryStateCell;

fn rules() -> SkipRules {
    SkipRules {
        ignore_dot_folders: false,
        follow_symlinks: true,
        respect_no_media: true,
        audio: AUDIO_0_65_0,
        trash: Some(LibPath::from_text("Trash Can")),
        watch: false,
    }
}

fn p(text: &str) -> LibPath {
    LibPath::from_text(text)
}

fn matches(lines: &[&str], path: &str) -> bool {
    let lines: Vec<String> = lines.iter().map(|l| (*l).to_owned()).collect();
    IgnoreStack::root().push(&lines).should_ignore(&p(path))
}

#[test]
fn dot_entries_are_exactly_one_leading_dot() {
    assert!(is_dot_entry(b".hidden"));
    assert!(!is_dot_entry(b"...And Justice for All"));
    assert!(!is_dot_entry(b"..foo"));
    assert!(!is_dot_entry(b"."));
    let r = rules();
    assert!(r.skip_entry(&p("A/.hidden.mp3"), false));
    assert!(
        !r.skip_entry(&p("A/.hidden"), true),
        "dot folders are indexed by default"
    );
    assert!(!r.skip_entry(&p("...And Justice for All"), true));
    assert!(!r.skip_entry(&p("..foo"), true));
    let dot_off = SkipRules {
        ignore_dot_folders: true,
        ..rules()
    };
    assert!(dot_off.skip_entry(&p("A/.hidden"), true));
}

#[test]
fn navidromes_eight_folders_and_octos_own_are_skipped() {
    let r = rules();
    for name in IGNORED_DIRS {
        assert!(r.skip_entry(&p(&format!("Artist/{name}")), true), "{name}");
    }
    assert!(r.skip_entry(&p("Artist/@EADIR"), true), "case is ignored");
    assert!(r.skip_entry(&p(".octo-family"), true));
    assert!(r.skip_entry(&p("Deep/.octo-incoming"), true));
    assert!(r.skip_entry(&p("Trash Can"), true), "the trash by its path");
    assert!(
        !r.skip_entry(&p("Artist/Trash Can"), true),
        "only the trash's own path"
    );
    assert!(r.under_skipped_folder(&p(".octo-family/pool/a.flac")));
    assert_eq!(
        OCTO_FOLDERS,
        [".octo-family", ".octo-incoming"],
        "the names Octo writes"
    );
}

#[test]
fn audio_tables_follow_the_version() {
    let r = rules();
    assert!(r.is_audio(&p("a/B.FLAC")));
    assert!(r.is_audio(&p("a/b.webm")));
    assert!(!r.is_audio(&p("a/b.m3u")));
    assert!(!r.is_audio(&p("a/b.txt")));
    assert_eq!(audio_table(Some(NavidromeVersion::new(0, 64, 2))), AUDIO_0_64_2);
    assert_eq!(audio_table(Some(NavidromeVersion::new(0, 65, 0))), AUDIO_0_65_0);
    assert!(!AUDIO_0_64_2.contains(&"webm"));
    assert!(r.is_image(&p("a/cover.JPG")));
    assert!(r.is_image(&p("a/cover.avif")));
}

/// Pinned against Navidrome's `resources/mime_types.yaml` and `model/file_types.go` (`IsAudioFile`)
/// inside the image (no system `/etc/mime.types`), and against `octo_core::common::layout`.
#[test]
fn audio_tables_match_navidrome_is_audio_file_output() {
    let navidrome_0_64_2 = [
        "mp3", "ogg", "oga", "opus", "aac", "alac", "m4a", "m4b", "flac", "wav", "wma", "ape", "mpc", "shn",
        "aif", "aiff", "dsf", "wv", "wvp", "tak", "mka",
    ];
    let navidrome_0_65_0 = [
        "mp3", "ogg", "oga", "opus", "aac", "alac", "m4a", "m4b", "flac", "wav", "wma", "ape", "mpc", "shn",
        "aif", "aiff", "dsf", "wv", "wvp", "tak", "mka", "webm",
    ];
    let excluded_and_non_audio = [
        "m3u", "m3u8", "pls", "nsp", "gif", "jpg", "jpeg", "webp", "png", "bmp", "jxl", "heic", "heif",
        "avif", "svg", "txt", "lrc", "mp4", "dff",
    ];

    assert_eq!(AUDIO_0_64_2, navidrome_0_64_2);
    assert_eq!(AUDIO_0_65_0, navidrome_0_65_0);
    assert_eq!(octo_core::common::layout::AUDIO_EXTENSION_NAMES, navidrome_0_65_0);

    let r64 = SkipRules {
        audio: AUDIO_0_64_2,
        ..rules()
    };
    let r65 = rules();
    for ext in navidrome_0_64_2 {
        assert!(r64.is_audio(&p(&format!("Artist/song.{ext}"))), "0.64.2 {ext}");
        assert!(r65.is_audio(&p(&format!("Artist/song.{ext}"))), "0.65.0 {ext}");
        assert!(
            octo_core::common::layout::is_audio_name(&format!("song.{ext}")),
            "layout name {ext}"
        );
        assert!(
            octo_core::common::layout::is_audio_extension(ext),
            "layout ext {ext}"
        );
    }
    assert!(!r64.is_audio(&p("Artist/song.webm")));
    assert!(r65.is_audio(&p("Artist/song.webm")));
    assert!(octo_core::common::layout::is_audio_name("song.webm"));

    for ext in excluded_and_non_audio {
        assert!(!r64.is_audio(&p(&format!("Artist/file.{ext}"))), "exclude {ext}");
        assert!(!r65.is_audio(&p(&format!("Artist/file.{ext}"))), "exclude {ext}");
        assert!(
            !octo_core::common::layout::is_audio_name(&format!("file.{ext}")),
            "layout exclude {ext}"
        );
    }
}

#[test]
fn gitignore_patterns_follow_go_gitignore() {
    // Plain names match at any depth, as files or folders.
    assert!(matches(&["*.flac"], "A/B/song.flac"));
    assert!(!matches(&["*.flac"], "A/B/song.mp3"));
    assert!(matches(&["Live"], "A/Live/x.mp3"));
    assert!(matches(&["Live"], "Live"));
    // A leading slash anchors at the root.
    assert!(matches(&["/Live"], "Live/x.mp3"));
    assert!(!matches(&["/Live"], "A/Live/x.mp3"));
    // A trailing slash is a folder (and what is below it).
    assert!(matches(&["Live/"], "A/Live/x.mp3"));
    // `**` forms.
    assert!(matches(&["**/demo"], "a/b/demo"));
    assert!(matches(&["a/**/b"], "a/x/y/b"));
    assert!(matches(&["a/**/b"], "a/b"));
    assert!(matches(&["a/**"], "a/x/y"));
    // A middle slash before a star-dot anchors (go-gitignore's `([^\/+])/.*\*\.` rule).
    assert!(matches(&["foo/*.mp3"], "foo/a.mp3"));
    assert!(!matches(&["foo/*.mp3"], "x/foo/a.mp3"));
    // A star does not cross folders.
    assert!(!matches(&["a*b"], "a/b"));
    // `?` is a literal question mark in this version.
    assert!(!matches(&["a?c"], "abc"));
    assert!(matches(&["a?c"], "a?c"));
    // An escaped star is a literal star.
    assert!(matches(&[r"a\*b"], "a*b"));
    assert!(!matches(&[r"a\*b"], "axb"));
    // Negation unsets a match; order decides.
    assert!(!matches(&["*.mp3", "!keep.mp3"], "A/keep.mp3"));
    assert!(matches(&["!keep.mp3", "*.mp3"], "A/keep.mp3"));
    // Comments, blanks and escaped `#`.
    assert!(!matches(&["# comment"], "# comment"));
    assert!(matches(&[r"\#hash"], "#hash"));
    // The root is never ignored.
    assert!(
        !IgnoreStack::root()
            .push(&["**/*".to_owned()])
            .should_ignore(&LibPath::root())
    );
    assert!(
        IgnoreStack::root()
            .push(&["**/*".to_owned()])
            .should_ignore(&p("x"))
    );
}

#[test]
fn ndignore_lines_trim_skip_and_an_empty_file_ignores_all() {
    assert_eq!(ndignore_lines(b"  *.wav \n# c\n\n"), vec!["*.wav".to_owned()]);
    assert_eq!(ndignore_lines(b"\n\n# only comments\n"), vec!["**/*".to_owned()]);
    assert_eq!(ndignore_lines(b""), vec!["**/*".to_owned()]);
}

#[test]
fn the_watcher_filter_is_navidromes_is_ignored_path() {
    let r = rules();
    assert!(!r.watcher_ignores(&p("A/B/song.flac")));
    assert!(r.watcher_ignores(&p("A/B/.song.flac")), "dot media files");
    assert!(r.watcher_ignores(&p("A/.DS_Store")));
    assert!(!r.watcher_ignores(&p("A/New Folder")), "other names are folders");
    assert!(!r.watcher_ignores(&p("A/.hidden")), "dot folders pass by default");
    assert!(r.watcher_ignores(&p("A/@eaDir")));
    assert!(r.watcher_ignores(&p("A/@eaDir/x.jpg")), "under an ignored folder");
    assert!(r.watcher_ignores(&p(".octo-incoming/job/a.flac")));
    assert!(r.watcher_ignores(&p(".octo-incoming")));
    assert!(r.watcher_ignores(&p("Trash Can/2026/a.flac")));
}

fn seam(fs: &MemFs) -> Arc<RootSeam> {
    RootSeam::new(
        Arc::new(fs.clone()),
        ManualClock::new(0),
        LibraryStateCell::new(),
        SeamConfig {
            watchdog: std::time::Duration::from_secs(3600),
            parse_deadline: std::time::Duration::from_secs(3600),
            racy_window: std::time::Duration::from_millis(2000),
        },
    )
}

#[tokio::test]
async fn is_indexed_reads_the_folders_ignore_files_through_the_seam() {
    let fs = MemFs::new();
    fs.put("A/keep.flac", "x");
    fs.put("A/Live/live.flac", "x");
    fs.put("A/.ndignore", "Live\n");
    fs.put("B/.nomedia", "");
    fs.put("B/hidden.flac", "x");
    fs.put("C/notes.txt", "x");
    fs.put("C/.dot.flac", "x");
    let seam = seam(&fs);
    let r = rules();
    let indexed = |path: &str| {
        let seam = Arc::clone(&seam);
        let r = r.clone();
        let path = p(path);
        async move { is_indexed(&seam, &r, SlotClass::Ingest, &path).await.unwrap() }
    };
    assert!(indexed("A/keep.flac").await);
    assert!(!indexed("A/Live/live.flac").await, ".ndignore of a parent");
    assert!(!indexed("B/hidden.flac").await, ".nomedia with RespectNoMedia");
    assert!(!indexed("C/notes.txt").await, "not audio");
    assert!(!indexed("C/.dot.flac").await, "dot file");
    assert!(!indexed(".octo-incoming/x.flac").await);
    let counted = fs.counters();
    assert!(
        counted.stats > 0 && counted.opens > 0,
        "read through the seam: {counted:?}"
    );
    let ignoring_off = SkipRules {
        respect_no_media: false,
        ..r.clone()
    };
    assert!(
        is_indexed(&seam, &ignoring_off, SlotClass::Ingest, &p("B/hidden.flac"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_listing_records_each_folders_lyric_stems() {
    let fs = MemFs::new();
    fs.put("A/1 One.flac", "x");
    fs.put("A/1 One.lrc", "[00:01.00]One");
    fs.put("A/1 One.txt", "One");
    fs.put("A/notes.txt", "liner notes");
    fs.put("A/cover.jpg", "x");
    fs.put("B/2.flac", "x");
    let seam = seam(&fs);
    let cancel = tokio_util::sync::CancellationToken::new();
    let listing =
        crate::services::own_library::walk::walk(&seam, &rules(), &[LibPath::root()], 2, &cancel, &|_| {})
            .await
            .expect("the walk");
    let a = listing.folders.get(&p("A")).expect("A was listed");
    assert_eq!(a.lyrics, vec!["1 One".to_string(), "notes".to_string()]);
    assert_eq!(a.images, vec!["cover.jpg".to_string()]);
    let b = listing.folders.get(&p("B")).expect("B was listed");
    assert!(b.lyrics.is_empty(), "a listed folder with none records none");
    assert!(
        !listing.files.contains_key(&p("A/1 One.lrc")),
        "a lyric file is not a song"
    );
}
