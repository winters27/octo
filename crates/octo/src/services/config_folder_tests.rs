use std::collections::{BTreeMap, BTreeSet};

use octo_core::settings::{AppSettings, ServerMode, ServerSettings};
use regex::Regex;

use super::*;
use crate::app::{AppState, TestServices};
use crate::services::backup::is_excluded_rel_path;

/// File names written in the code that never name something directly in the config folder, and
/// where the file is instead.
const ELSEWHERE: &[(&str, &str)] = &[
    (".mappings.json", "the music folder"),
    (".auth-backoff.json", "Mornye's own folder"),
    (".octo-action.json", "beside a file in the trash"),
    (".octo-restored.json", "beside a file in the trash"),
    ("appsettings.Development.json", "built into Octo"),
    ("appsettings.json", "built into Octo"),
    ("cover-design.json", "built into Octo"),
    ("headings.json", "built into Octo"),
    ("index.json", "inside crash-reports and heard-samples"),
    ("jellyfin.db", "a server someone moves from"),
    ("kept-since.json", "inside octo-playlists/gone"),
    ("list-hues.json", "built into Octo"),
    ("listening.json", "inside listening"),
    ("pinned_recording.jsonl", "an export someone brings"),
    ("previews.json", "inside preview-copies"),
    ("record.json", "inside edit-runs"),
    ("release.json", "inside update"),
    ("source.db", "a temporary copy of a database someone moves from"),
    (
        "navidrome.db",
        "a server someone moves from, or a temporary copy of it",
    ),
    ("users.db", "a server someone moves from"),
    ("yourlibrary.json", "an export someone brings"),
    ("manifest.json", "inside a backup"),
    ("ready.json", "inside pending-restore"),
    ("applying.json", "inside pending-restore"),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Every crate's code without its tests, by path.
fn production_code() -> BTreeMap<String, String> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates folder");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(crates).expect("the crates") {
        let src = krate.expect("a crate").path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    let tests_start = Regex::new(r"#\[cfg\(test\)\]\s+(pub(\(\w+\))? )?mod \w+ \{").expect("a pattern");
    let is_test = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.contains("test")
            || name.ends_with("_kit.rs")
            || name == "race_rig.rs"
            || path.contains("_tests/")
    };
    files
        .iter()
        .map(|file| {
            let relative = file.strip_prefix(crates).expect("under the crates folder");
            (relative.to_string_lossy().replace('\\', "/"), file)
        })
        .filter(|(path, _)| !is_test(path) && path != "octo/src/services/config_folder.rs")
        .map(|(path, file)| {
            let text = std::fs::read_to_string(file).expect("a source file");
            let end = tests_start.find(&text).map_or(text.len(), |found| found.start());
            let code = text[..end]
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            (path, code)
        })
        .collect()
}

#[test]
fn every_file_name_in_the_code_says_whether_a_backup_holds_it() {
    let named = Regex::new(r#""(\.?[A-Za-z0-9][A-Za-z0-9._-]*\.(?:json|jsonl|db|key|bin|log|octograph))""#)
        .expect("a pattern");
    let mut unsaid: BTreeSet<String> = BTreeSet::new();
    let mut seen = BTreeSet::new();
    for (path, code) in production_code() {
        for found in named.captures_iter(&code) {
            let name = found[1].to_string();
            if entry(&name).is_none() && !ELSEWHERE.iter().any(|(elsewhere, _)| *elsewhere == name) {
                unsaid.insert(format!("{name} ({path})"));
            }
            seen.insert(name);
        }
    }
    assert!(seen.len() > 60, "the scan reads the code: {seen:?}");
    assert!(
        unsaid.is_empty(),
        "These files are new. If one is in the config folder, add it to ENTRIES in \
         services/config_folder.rs and say whether a backup holds it: Kept when people made or chose \
         what is in it or it took long to learn, KeptSecret when it holds a key, LeftOut(why) \
         otherwise. If it is somewhere else, add it to ELSEWHERE in config_folder_tests.rs.\n{unsaid:#?}"
    );
}

#[test]
fn the_config_folder_is_only_reached_through_its_list() {
    let joined = Regex::new(r"config_dir(\(\))?\s*\.join\(").expect("a pattern");
    let around: Vec<String> = production_code()
        .into_iter()
        .filter(|(path, code)| {
            joined.is_match(code)
                && path != "octo/src/app.rs"
                && !path.starts_with("octo/src/services/backup/")
        })
        .map(|(path, _)| path)
        .collect();
    assert!(
        around.is_empty(),
        "Use services::config_folder::at(config_dir, name) in place of config_dir.join(name), so the \
         name is checked against the list of what a backup holds: {around:?}"
    );
    let app = &production_code()["octo/src/app.rs"];
    assert!(
        !app.contains("config_dir: &Path") && !app.contains("config_dir: Option<&Path>"),
        "app.rs takes the config folder as a ConfigFolder, whose join checks the name"
    );
}

#[test]
#[should_panic(expected = "Add it there and say whether a backup holds it")]
fn a_file_nobody_listed_stops_every_test_that_builds_octo() {
    ConfigFolder::new("config").join("somebodys-new-choices.json");
}

#[test]
fn the_list_names_each_thing_once_and_agrees_with_what_a_restore_refuses() {
    let names: BTreeSet<&str> = ENTRIES.iter().map(|entry| entry.name).collect();
    assert_eq!(names.len(), ENTRIES.len());
    for entry in ENTRIES.iter().filter(|entry| entry.is_kept()) {
        assert!(
            !is_excluded_rel_path(entry.name),
            "{} could never be restored",
            entry.name
        );
    }
}

#[test]
fn files_that_belong_together_are_copied_in_an_order_that_restores_whole() {
    let at = |name: &str| {
        ENTRIES
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("{name} is listed"))
    };
    for (first, then) in [
        ("imports-likes.json", "imports.json"),
        ("imports.json", "imports-trickle.json"),
        ("family-requests.json", "family.json"),
        ("family-pool.json", "family.json"),
        ("imports.json", "external-ids.json"),
        ("family-saved.json", "external-ids.json"),
        ("album-hearts.json", "external-ids.json"),
        ("stream-choices.json", "external-ids.json"),
        ("external-ids.json", "library.db"),
    ] {
        assert!(at(first) < at(then), "{first} comes before {then}");
    }
}

#[test]
fn what_is_found_in_the_folder_belongs_to_its_entry() {
    for (found, owner) in [
        ("imports.json.tmp", "imports.json"),
        ("family.json.broken-1765584000", "family.json"),
        ("gate-parked.json.bad-638", "gate-parked.json"),
        ("library.db-wal", "library.db"),
        ("library.3.db", "library.db"),
        ("accounts.gen", "accounts.db"),
        ("server.log.1", "server.log"),
        ("before-restore-2026-12-13-101112", "pending-restore"),
    ] {
        assert_eq!(entry_of(found).map(|entry| entry.name), Some(owner), "{found}");
    }
    assert!(entry_of("somebodys-new-choices.json").is_none());
    assert!(entry_of("libraryish.json").is_none());
}

#[tokio::test]
async fn everything_octo_makes_in_its_config_folder_is_listed_in_both_modes() {
    for mode in [ServerMode::Navidrome, ServerMode::Octo] {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = AppState::for_tests_with(
            AppSettings {
                server: ServerSettings {
                    mode,
                    ..Default::default()
                },
                ..Default::default()
            },
            TestServices {
                config_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        );
        state.accounts.open_store().await.expect("accounts.db");
        state.user_data.open_store().await.expect("userdata.db");
        let registered: BTreeSet<String> = state
            .backup
            .registry()
            .stores()
            .into_iter()
            .map(|store| store.filename)
            .collect();
        let listed: BTreeSet<String> = ENTRIES
            .iter()
            .filter(|entry| entry.in_backup == InBackup::Database)
            .map(|entry| entry.name.to_string())
            .collect();
        assert_eq!(registered, listed, "every database is backed up");
        let found: Vec<String> = std::fs::read_dir(dir.path())
            .expect("the config folder")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(found.iter().any(|name| name == "userdata.db"), "{found:?}");
        let unlisted: Vec<&String> = found
            .iter()
            .filter(|name| *name != "music" && entry_of(name).is_none())
            .collect();
        assert!(
            unlisted.is_empty(),
            "add these to ENTRIES in services/config_folder.rs: {unlisted:?}"
        );
        state.accounts.close().await;
        state.user_data.close().await;
    }
}
