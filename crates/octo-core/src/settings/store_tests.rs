//! How the settings store layers, binds and reloads the configuration.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use super::*;
use crate::settings::{SettingsFileWriter, StorageMode};

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    path: PathBuf,
}

fn settings_file(content: Option<&str>) -> Fixture {
    let tmp = tempfile::tempdir().expect("temp dir");
    let path = tmp.path().join("settings.json");
    if let Some(content) = content {
        std::fs::write(&path, content).expect("write settings");
    }
    Fixture { _tmp: tmp, path }
}

#[test]
fn env_value_reads_the_environment_alone() {
    let file = settings_file(Some(r#"{"Lidarr": {"BaseUrl": "http://file"}}"#));
    let store = SettingsStore::from_env(
        env(&[
            ("Lidarr__BaseUrl", "http://env"),
            ("Lidarr__ApiKey", " "),
            ("LibraryActions__AllowedUsers__0", "alice"),
            ("LibraryActions__AllowedUsers__1", "bob"),
            ("Probe__Parts__ann__Name", "Ann"),
        ]),
        Some(file.path.clone()),
    );
    assert_eq!(
        store.env_value("lidarr:baseurl"),
        Some(Node::String("http://env".into()))
    );
    assert_eq!(store.env_value("Lidarr:ApiKey"), None);
    assert_eq!(store.env_value("Lidarr:RootFolderPath"), None);
    assert_eq!(
        store.env_value("LibraryActions:AllowedUsers"),
        Some(Node::Array(vec![
            Node::String("alice".into()),
            Node::String("bob".into())
        ]))
    );
    assert_eq!(
        store.env_value("Probe:Parts"),
        Some(Node::parse(r#"{"ann": {"Name": "Ann"}}"#).unwrap())
    );
    // The file's value is still the one in force.
    assert_eq!(store.raw("Lidarr:BaseUrl").as_deref(), Some("http://file"));
    let in_tests =
        SettingsStore::for_tests_in(AppSettings::default(), &env(&[("Lidarr__BaseUrl", "http://env")]));
    assert_eq!(
        in_tests.env_value("Lidarr:BaseUrl"),
        Some(Node::String("http://env".into()))
    );
    assert_eq!(
        SettingsStore::for_tests(AppSettings::default()).env_value("Lidarr:BaseUrl"),
        None
    );
}

#[test]
fn defaults_are_the_appsettings_without_the_environment_or_the_file() {
    let file = settings_file(Some(r#"{"Soulseek": {"SearchWaitSeconds": 45}}"#));
    let store = SettingsStore::from_env(
        env(&[
            ("Soulseek__BaseUrl", "http://env:5030"),
            ("Lidarr__BaseUrl", "http://env"),
        ]),
        Some(file.path.clone()),
    );
    let (defaults, tree) = store.defaults();
    assert_eq!(defaults.soulseek.base_url.as_deref(), Some("http://slskd:5030"));
    assert_eq!(defaults.soulseek.search_wait_seconds, 30);
    assert_eq!(defaults.subsonic.storage_mode, StorageMode::Stream);
    assert_eq!(tree.get("Lidarr:BaseUrl"), Some(""));
    let live = store.current();
    assert_eq!(live.soulseek.base_url.as_deref(), Some("http://env:5030"));
    assert_eq!(live.soulseek.search_wait_seconds, 45);
}

#[test]
fn the_built_in_appsettings_bind_without_warnings() {
    let tree = base_layers(&[]);
    let (settings, warnings) = AppSettings::bind(&tree);
    assert!(warnings.is_empty(), "{warnings:?}");
    // appsettings.json disagrees with the class defaults on these three.
    assert_eq!(settings.subsonic.storage_mode, StorageMode::Stream);
    assert!(!settings.subsonic.enable_external_playlists);
    assert_eq!(settings.metadata.lyrics_sources, "kugou,lrclib,lyricsovh");
    // And the literal U+1F6E0 escape in it arrives as the character.
    assert_eq!(settings.library_actions.playlist_prefix, "\u{1F6E0} ");
}

#[test]
fn class_default_then_appsettings_then_env_then_settings_json() {
    let file = settings_file(Some(r#"{"Subsonic": {"FolderStructure": "ByArtist"}}"#));
    let store = SettingsStore::from_env(
        env(&[
            ("Subsonic__FolderStructure", "Organized"),
            ("Subsonic__ExplicitFilter", "CleanOnly"),
            ("Subsonic__AdminUsername", "admin"),
        ]),
        Some(file.path.clone()),
    );
    let s = store.current();
    // settings.json beats env.
    assert_eq!(
        s.subsonic.folder_structure,
        crate::settings::FolderStructure::ByArtist
    );
    // env beats appsettings.json ("All").
    assert_eq!(
        s.subsonic.explicit_filter,
        crate::settings::ExplicitFilter::CleanOnly
    );
    // appsettings.json beats the class default (Permanent).
    assert_eq!(s.subsonic.storage_mode, StorageMode::Stream);
    // A key only env supplies still arrives next to the file's keys: merging is key by key.
    assert_eq!(s.subsonic.admin_username.as_deref(), Some("admin"));
    // A key nothing supplies keeps the class default.
    assert_eq!(s.server.public_url, "");
    assert!(s.listen_brainz.submit_external_plays);
}

#[test]
fn env_names_map_double_underscores_to_sections_ignoring_case() {
    let store = SettingsStore::from_env(
        env(&[
            ("SUBSONIC__URL", "http://nd:4533"),
            ("soulseek__searchwaitseconds", "45"),
            ("Genre__Blocklist__1", "b"),
            ("Genre__Blocklist__0", "a"),
            ("LISTENBRAINZ__USERTOKENS__alice", "tok"),
            ("LastFm__UserSessions__bob__SessionKey", "sk"),
            ("Single_Underscore", "x"),
        ]),
        None,
    );
    let s = store.current();
    assert_eq!(s.subsonic.url.as_deref(), Some("http://nd:4533"));
    assert_eq!(s.soulseek.search_wait_seconds, 45);
    assert_eq!(s.genre.blocklist, ["a", "b"]);
    assert_eq!(s.listen_brainz.token_for("ALICE").as_deref(), Some("tok"));
    assert_eq!(
        s.last_fm.session_for("Bob").map(|x| x.session_key.as_str()),
        Some("sk")
    );
    assert_eq!(store.raw("subsonic:url").as_deref(), Some("http://nd:4533"));
    assert_eq!(store.raw("Single_Underscore").as_deref(), Some("x"));
}

#[test]
fn a_value_only_the_environment_sets_is_told_apart_from_a_saved_one() {
    let key = "Family:TrustedProxies";
    // Nothing sets it.
    let none = settings_file(None);
    let store = SettingsStore::from_env(env(&[]), Some(none.path.clone()));
    assert!(!store.set_outside_the_file(key));
    // The environment sets it and settings.json says nothing: outside the file.
    let store = SettingsStore::from_env(
        env(&[("FAMILY__TRUSTEDPROXIES", "10.0.0.0/8")]),
        Some(none.path.clone()),
    );
    assert!(store.set_outside_the_file(key));
    // A saved value beats the environment, so the value in use is the file's.
    let saved = settings_file(Some(r#"{"Family": {"TrustedProxies": "172.18.0.0/16"}}"#));
    let store = SettingsStore::from_env(
        env(&[("FAMILY__TRUSTEDPROXIES", "10.0.0.0/8")]),
        Some(saved.path.clone()),
    );
    assert!(!store.set_outside_the_file(key));
    assert_eq!(store.current().family.trusted_proxies, "172.18.0.0/16");
    // A blank variable sets nothing.
    let store = SettingsStore::from_env(env(&[("FAMILY__TRUSTEDPROXIES", "  ")]), Some(none.path.clone()));
    assert!(!store.set_outside_the_file(key));
}

#[test]
fn raw_keys_read_through_every_layer() {
    let file = settings_file(Some(r#"{"YouTube": {"ShimUrl": "http://shim:1"}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    assert_eq!(store.raw("Library:DownloadPath").as_deref(), Some("/music"));
    assert_eq!(store.raw("youtube:shimurl").as_deref(), Some("http://shim:1"));
    assert_eq!(store.raw("Nope:Missing"), None);
    // A list has no scalar value of its own.
    assert_eq!(store.raw("Genre:Blocklist"), None);
}

/// A cleared number field is saved as null. For a typed setting that falls through to the
/// layer below; for a string it is "" and shadows the layers below.
#[test]
fn null_in_settings_json_falls_back_for_typed_settings_and_shadows_strings() {
    let file = settings_file(Some(
        r#"{"Soulseek": {"SearchWaitSeconds": null, "PreferredExtension": null, "VerifyDownloads": null}}"#,
    ));
    let store = SettingsStore::from_env(
        env(&[
            ("Soulseek__SearchWaitSeconds", "45"),
            ("Soulseek__PreferredExtension", "mp3"),
        ]),
        Some(file.path.clone()),
    );
    let s = store.current();
    assert_eq!(s.soulseek.search_wait_seconds, 45);
    // appsettings.json's own value, beneath the cleared one.
    assert!(s.soulseek.verify_downloads);
    assert_eq!(s.soulseek.preferred_extension, "");
    assert_eq!(store.raw("Soulseek:SearchWaitSeconds").as_deref(), Some(""));
}

#[test]
fn an_unconvertible_value_keeps_the_lower_layer_and_its_neighbours() {
    let file = settings_file(Some(r#"{"Genre": {"MaxGenres": "lots", "Enabled": true}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    let s = store.current();
    assert_eq!(s.genre.max_genres, 10);
    assert!(s.genre.enabled);
}

#[test]
fn development_adds_appsettings_development_json() {
    let key = "Logging:LogLevel:Microsoft.AspNetCore";
    assert_eq!(SettingsStore::from_env(env(&[]), None).raw(key), None);
    let dev = SettingsStore::from_env(env(&[("ASPNETCORE_ENVIRONMENT", "Development")]), None);
    assert_eq!(dev.raw(key).as_deref(), Some("Warning"));
    let dotnet = SettingsStore::from_env(env(&[("DOTNET_ENVIRONMENT", "development")]), None);
    assert_eq!(dotnet.raw(key).as_deref(), Some("Warning"));
    // ASPNETCORE_ENVIRONMENT wins over DOTNET_ENVIRONMENT.
    let both = SettingsStore::from_env(
        env(&[
            ("DOTNET_ENVIRONMENT", "Development"),
            ("ASPNETCORE_ENVIRONMENT", "Production"),
        ]),
        None,
    );
    assert_eq!(both.raw(key), None);
    // The prefix-stripped host keys are readable too.
    assert_eq!(dev.raw("environment").as_deref(), Some("Development"));
}

#[test]
fn a_settings_json_that_does_not_parse_at_startup_is_ignored() {
    let file = settings_file(Some(r#"{"Subsonic": {"Url": "x""#));
    let store = SettingsStore::from_env(env(&[("Subsonic__Url", "from-env")]), Some(file.path.clone()));
    assert_eq!(store.current().subsonic.url.as_deref(), Some("from-env"));
}

#[test]
fn case_only_duplicate_keys_in_the_file_are_a_parse_error() {
    assert!(parse_config_json(r#"{"Subsonic": {"Url": "a", "url": "b"}}"#).is_err());
    assert!(parse_config_json("[]").is_err());
    assert!(parse_config_json(r#"{"A": {"N": 1.50, "On": true, "E": [], "O": {}}}"#).is_ok());
    let tree = parse_config_json(r#"{"A": {"N": 1.50, "On": false, "E": []}}"#).unwrap();
    assert_eq!(tree.get("a:n"), Some("1.50"));
    assert_eq!(tree.get("A:On"), Some("False"));
    assert!(tree.contains("A:E"));
    assert_eq!(tree.get("A:E"), None);
}

#[test]
fn reload_now_picks_up_a_rewrite_and_keeps_the_last_good_snapshot_on_a_bad_one() {
    let file = settings_file(Some(r#"{"Genre": {"MaxGenres": 3}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    let mut rx = store.subscribe();
    assert_eq!(store.current().genre.max_genres, 3);

    std::fs::write(&file.path, r#"{"Genre": {"MaxGenres": 4}}"#).unwrap();
    store.reload_now().unwrap();
    assert_eq!(store.current().genre.max_genres, 4);
    assert!(rx.has_changed().unwrap());
    assert_eq!(rx.borrow_and_update().genre.max_genres, 4);

    std::fs::write(&file.path, r#"{"Genre": {"MaxGenres": "#).unwrap();
    assert!(store.reload_now().is_err());
    assert_eq!(store.current().genre.max_genres, 4);
    assert_eq!(store.raw("Genre:MaxGenres").as_deref(), Some("4"));
    assert!(!rx.has_changed().unwrap());

    // A deleted file is an empty layer, not an error.
    std::fs::remove_file(&file.path).unwrap();
    store.reload_now().unwrap();
    assert_eq!(store.current().genre.max_genres, 10);
}

#[test]
fn only_a_change_to_the_spotiflac_section_counts_as_a_spotiflac_change() {
    // Through a set.
    let store = SettingsStore::for_tests(AppSettings::default());
    let mut other = AppSettings::default();
    other.genre.max_genres = 2;
    store.set(other.clone());
    assert_eq!(store.spotiflac_changes(), 0, "another section changed");
    let mut on = other.clone();
    on.spotiflac.enabled = true;
    store.set(on);
    store.set(other);
    assert_eq!(store.spotiflac_changes(), 2, "switched on, then off again");

    // Through a reload of settings.json.
    let file = settings_file(Some(r#"{"Genre": {"MaxGenres": 3}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    std::fs::write(&file.path, r#"{"Genre": {"MaxGenres": 4}}"#).unwrap();
    store.reload_now().unwrap();
    store.reload_now().unwrap();
    assert_eq!(
        store.spotiflac_changes(),
        0,
        "another section, and a reload with no change"
    );
    std::fs::write(
        &file.path,
        r#"{"Genre": {"MaxGenres": 4}, "Spotiflac": {"Enabled": true}}"#,
    )
    .unwrap();
    store.reload_now().unwrap();
    assert_eq!(store.spotiflac_changes(), 1);
}

#[test]
fn for_tests_set_notifies_subscribers() {
    let store = SettingsStore::for_tests(AppSettings::default());
    let mut rx = store.subscribe();

    let mut next = AppSettings::default();
    next.soulseek.parallel_downloads = 5;
    store.set(next);

    assert!(rx.has_changed().unwrap());
    assert_eq!(rx.borrow_and_update().soulseek.parallel_downloads, 5);
    assert_eq!(store.current().soulseek.parallel_downloads, 5);
    // A test store has nothing to reload from, so a reload keeps what set gave it.
    store.reload_now().unwrap();
    assert_eq!(store.current().soulseek.parallel_downloads, 5);

    store.set_raw("Library:DownloadPath", Some("/x"));
    assert_eq!(store.raw("library:downloadpath").as_deref(), Some("/x"));
}

#[test]
fn restart_tracker_reads_the_live_store() {
    let file = settings_file(Some(r#"{"Soulseek": {"Password": "a"}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    let tracker = crate::settings::RestartTracker::new(&store);
    assert!(tracker.pending(&store).is_empty());

    std::fs::write(&file.path, r#"{"Soulseek": {"Password": "b"}}"#).unwrap();
    store.reload_now().unwrap();
    assert_eq!(tracker.pending(&store), ["Soulseek:Password"]);
}

#[test]
fn the_default_path_can_be_overridden_for_local_runs() {
    assert_eq!(
        SettingsStore::default_settings_path_from([]),
        PathBuf::from("/app/config/settings.json")
    );
    assert_eq!(
        SettingsStore::default_settings_path_from([(SETTINGS_PATH_ENV, "/tmp/s.json")]),
        PathBuf::from("/tmp/s.json")
    );
    assert_eq!(
        SettingsStore::default_settings_path_from([(SETTINGS_PATH_ENV, " ")]),
        PathBuf::from("/app/config/settings.json")
    );
}

async fn wait_for(rx: &mut watch::Receiver<Arc<AppSettings>>, check: impl Fn(&AppSettings) -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if check(&rx.borrow_and_update()) {
                return;
            }
            rx.changed().await.expect("store alive");
        }
    })
    .await
    .expect("the change arrives within 10 s");
}

/// The dashboard's save path end to end: the writer's tmp + rename is seen and reloaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_save_is_picked_up_by_the_watcher() {
    let file = settings_file(Some(r#"{"Genre": {"MaxGenres": 3}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    store.start_watching().unwrap();
    let mut rx = store.subscribe();

    let writer = SettingsFileWriter::new(&file.path);
    let mut patch = crate::settings::JsonObject::new();
    patch.insert("Genre".into(), Node::parse(r#"{"MaxGenres": 7}"#).expect("json"));
    writer.merge(&patch, &[]).unwrap();

    wait_for(&mut rx, |s| s.genre.max_genres == 7).await;
    assert_eq!(store.raw("Genre:MaxGenres").as_deref(), Some("7"));
}

/// /app/config may not exist when Octo starts; a settings.json created there later still counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_file_in_a_directory_created_later_is_picked_up() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config").join("settings.json");
    let store = SettingsStore::from_env(env(&[]), Some(path.clone()));
    store.start_watching().unwrap();
    let mut rx = store.subscribe();
    assert_eq!(store.current().genre.max_genres, 10);

    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"Genre": {"MaxGenres": 2}}"#).unwrap();
    wait_for(&mut rx, |s| s.genre.max_genres == 2).await;

    // And the directory is watched from then on.
    std::fs::write(&path, r#"{"Genre": {"MaxGenres": 5}}"#).unwrap();
    wait_for(&mut rx, |s| s.genre.max_genres == 5).await;
}

#[test]
fn the_search_duration_wait_binds_from_the_environment_and_is_clamped() {
    let none = settings_file(None);
    let default = SettingsStore::from_env(Vec::new(), Some(none.path.clone()));
    assert_eq!(default.current().subsonic.search_duration_wait_ms, 1000);
    for (value, expected) in [("250", 250), ("0", 0), ("90000", 10_000)] {
        let file = settings_file(None);
        let store = SettingsStore::from_env(
            env(&[("Subsonic__SearchDurationWaitMs", value)]),
            Some(file.path.clone()),
        );
        assert_eq!(
            store.current().subsonic.effective_search_duration_wait(),
            std::time::Duration::from_millis(expected),
            "{value}"
        );
    }
    let file = settings_file(Some(r#"{"Subsonic": {"WaitForSearchDurations": false}}"#));
    let store = SettingsStore::from_env(
        env(&[("Subsonic__SearchDurationWaitMs", "5000")]),
        Some(file.path.clone()),
    );
    assert_eq!(
        store.current().subsonic.effective_search_duration_wait(),
        std::time::Duration::ZERO
    );
}

/// YOUTUBE_DOWNLOAD_FORMAT, through the compose file's mapping: Opus when it is unset or not a
/// format, else the format named in any case. `.env.example` shows the default.
#[test]
fn the_youtube_download_format_binds_from_env_through_compose() {
    use crate::settings::YouTubeDownloadFormat;

    let none = settings_file(None);
    let default = SettingsStore::from_env(Vec::new(), Some(none.path.clone()));
    assert_eq!(
        default.current().subsonic.you_tube_download_format,
        YouTubeDownloadFormat::Opus
    );
    for (value, expected) in [
        (None, YouTubeDownloadFormat::Opus),
        (Some("Opus"), YouTubeDownloadFormat::Opus),
        (Some("m4a"), YouTubeDownloadFormat::M4a),
        (Some("M4A"), YouTubeDownloadFormat::M4a),
        (Some("MP3"), YouTubeDownloadFormat::Mp3),
        (Some("flac"), YouTubeDownloadFormat::Opus),
    ] {
        let (key, value_passed) = composed("YOUTUBE_DOWNLOAD_FORMAT", value);
        assert_eq!(key, "Subsonic__YouTubeDownloadFormat");
        let file = settings_file(None);
        let store = SettingsStore::from_env(
            env(&[(key.as_str(), value_passed.as_str())]),
            Some(file.path.clone()),
        );
        assert_eq!(
            store.current().subsonic.you_tube_download_format,
            expected,
            "{value:?}"
        );
    }
    assert!(
        repo_file(".env.example")
            .lines()
            .any(|line| line == "YOUTUBE_DOWNLOAD_FORMAT=Opus"),
        ".env.example shows the default"
    );
    assert_eq!(YouTubeDownloadFormat::M4a.label(), "M4A");
    assert_eq!(YouTubeDownloadFormat::Mp3.shim_name(), "mp3");
}

// ---- The File layout through .env -------------------------------------------------------------

fn repo_file(name: &str) -> String {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(repo.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Every mapping line of the compose files Octo ships has a space after its key's colon (or ends
/// there), so Docker reads each environment entry as a key and its value instead of failing on
/// the whole file.
#[test]
fn every_line_of_the_compose_files_reads_as_a_key_and_its_value() {
    for name in ["docker-compose.yml", "deploy/cloud/docker-compose.yml"] {
        for (number, line) in repo_file(name).lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
                continue;
            }
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            assert!(
                rest.is_empty() || rest.starts_with(' '),
                "{name}:{}: `{key}` runs into its value: {line}",
                number + 1
            );
        }
    }
}

/// What `docker-compose.yml` hands Octo for one `.env` variable: the key it maps the variable
/// to, and `value`, or the compose file's own default when the variable is unset.
fn composed(variable: &str, value: Option<&str>) -> (String, String) {
    let compose = repo_file("docker-compose.yml");
    let wanted = format!("${{{variable}:-");
    let line = compose
        .lines()
        .find(|line| line.contains(&wanted))
        .unwrap_or_else(|| panic!("docker-compose.yml maps {variable}"));
    let (key, rest) = line.trim().split_once(':').expect("a key: value line");
    let default = rest
        .split_once(&wanted)
        .and_then(|(_, after)| after.trim_end().strip_suffix('}'))
        .unwrap_or_else(|| panic!("a default for {variable}"));
    (key.to_string(), value.unwrap_or(default).to_string())
}

/// The example `.env.example` gives for a variable it shows commented out
/// (`# FOLDER_TEMPLATE=...`).
fn env_example(variable: &str) -> String {
    let prefix = format!("# {variable}=");
    repo_file(".env.example")
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
        .unwrap_or_else(|| panic!(".env.example shows {variable}"))
}

const TEMPLATE_VARIABLES: [&str; 3] = [
    "FOLDER_TEMPLATE",
    "FOLDER_TEMPLATE_SINGLES",
    "FOLDER_TEMPLATE_COMPILATIONS",
];

/// `.env.example`'s three template lines, through the compose file's mapping, give the Custom
/// layout they show. Left unset, compose passes them empty, and Custom files every kind as
/// Organized with no problem; an unset FOLDER_STRUCTURE is Flat.
#[test]
fn custom_layout_binds_from_env() {
    use crate::common::layout::{Layout, ORGANIZED};
    use crate::settings::FolderStructure;

    let examples = TEMPLATE_VARIABLES.map(env_example);
    let file = settings_file(None);
    let mut set = vec![composed("FOLDER_STRUCTURE", Some("Custom"))];
    set.extend(
        TEMPLATE_VARIABLES
            .iter()
            .zip(&examples)
            .map(|(variable, example)| composed(variable, Some(example.as_str()))),
    );
    let store = SettingsStore::from_env(set, Some(file.path.clone()));
    let settings = store.current();
    let subsonic = &settings.subsonic;
    assert_eq!(subsonic.folder_structure, FolderStructure::Custom);
    assert_eq!(
        [
            subsonic.folder_template.clone(),
            subsonic.folder_template_singles.clone(),
            subsonic.folder_template_compilations.clone(),
        ],
        examples
    );
    let layout = Layout::from_settings(subsonic);
    assert!(layout.problems().is_empty(), "{:?}", layout.problems());
    assert_eq!(layout.texts(), examples);
    // Templates from .env are remembered on load: the compilations line's caps (the other two
    // lines cut as Organized does, which every layout knows).
    assert_eq!(subsonic.layout_caps, [69, 86]);

    let mut unset = vec![composed("FOLDER_STRUCTURE", Some("Custom"))];
    unset.extend(TEMPLATE_VARIABLES.iter().map(|variable| composed(variable, None)));
    assert!(unset[1..].iter().all(|(_, value)| value.is_empty()), "{unset:?}");
    let store = SettingsStore::from_env(unset, Some(file.path.clone()));
    let layout = Layout::from_settings(&store.current().subsonic);
    assert!(layout.problems().is_empty(), "{:?}", layout.problems());
    assert_eq!(layout.texts(), [ORGANIZED; 3].map(String::from));

    let store = SettingsStore::from_env(vec![composed("FOLDER_STRUCTURE", None)], Some(file.path.clone()));
    assert_eq!(store.current().subsonic.folder_structure, FolderStructure::Flat);
}

/// A layout saved on the dashboard lives in settings.json, so it outlives a restart over the
/// same .env, beside a template only .env sets; switching back to a built-in layout keeps the
/// saved templates for the next switch to Custom.
#[test]
fn custom_layout_survives_a_restart_from_env() {
    use crate::common::layout::Layout;
    use crate::settings::FolderStructure;

    let from_env = vec![
        composed("FOLDER_STRUCTURE", None),
        composed("FOLDER_TEMPLATE", Some("{Artist}/{Title}")),
        composed("FOLDER_TEMPLATE_SINGLES", None),
        composed(
            "FOLDER_TEMPLATE_COMPILATIONS",
            Some("Various/{Album}/{Track:00} - {Title}"),
        ),
    ];
    let file = settings_file(None);
    let store = SettingsStore::from_env(from_env.clone(), Some(file.path.clone()));
    assert_eq!(store.current().subsonic.folder_structure, FolderStructure::Flat);

    // The card's save: the writer merges its fields into settings.json.
    let save = |subsonic: String| {
        let mut patch = crate::settings::JsonObject::new();
        patch.insert("Subsonic".into(), Node::parse(&subsonic).expect("json"));
        SettingsFileWriter::new(&file.path)
            .merge(&patch, &[])
            .expect("saved");
    };
    let albums = "M\u{fa}sica/{Artist}/{Album}/{Track:00} - {Title}";
    let singles = "{Artist}/Singles/{Title}";
    save(format!(
        r#"{{"FolderStructure": "Custom", "FolderTemplate": "{albums}", "FolderTemplateSingles": "{singles}"}}"#
    ));
    store.reload_now().expect("reloaded");
    let restarted = SettingsStore::from_env(from_env.clone(), Some(file.path.clone()));
    for settings in [store.current(), restarted.current()] {
        assert_eq!(settings.subsonic.folder_structure, FolderStructure::Custom);
        let layout = Layout::from_settings(&settings.subsonic);
        assert!(layout.problems().is_empty(), "{:?}", layout.problems());
        assert_eq!(
            layout.texts(),
            [albums, singles, "Various/{Album}/{Track:00} - {Title}"].map(String::from)
        );
    }

    save(r#"{"FolderStructure": "Organized"}"#.to_string());
    let restarted = SettingsStore::from_env(from_env, Some(file.path.clone()));
    let settings = restarted.current();
    assert_eq!(settings.subsonic.folder_structure, FolderStructure::Organized);
    assert_eq!(settings.subsonic.folder_template, albums);
    assert_eq!(settings.subsonic.folder_template_singles, singles);
}

/// A template's folder caps are remembered in layout-caps.json beside settings.json, so they
/// outlive an edit that takes the template away and a restart after it. The file is written only
/// when the remembered caps grow, and never for the built-in layouts' caps.
#[test]
fn a_template_s_caps_survive_a_restart_after_it_is_edited_away() {
    use crate::common::layout::Layout;

    let file = settings_file(None);
    let caps_file = file.path.with_file_name(LAYOUT_CAPS_FILE);
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    assert!(store.current().subsonic.layout_caps.is_empty());
    assert!(!caps_file.exists(), "the built-in caps are never written");

    let save = |albums: &str| {
        let mut patch = crate::settings::JsonObject::new();
        let subsonic = format!(r#"{{"FolderStructure": "Custom", "FolderTemplate": "{albums}"}}"#);
        patch.insert("Subsonic".into(), Node::parse(&subsonic).expect("json"));
        SettingsFileWriter::new(&file.path)
            .merge(&patch, &[])
            .expect("saved");
        store.reload_now().expect("reloaded");
    };
    // Cut to 83 and 67.
    save("{Artist}/{Album}/{Disc:00}-{Track:00} - {Track Artist} - {Title}");
    assert_eq!(store.current().subsonic.layout_caps, [67, 83]);
    // Edited to one cut to 86 and 69: the first template's caps stay.
    save("{Artist}/{Album}/{Track:00} - {Track Artist} - {Title}");
    assert_eq!(store.current().subsonic.layout_caps, [67, 69, 83, 86]);
    assert_eq!(
        std::fs::read_to_string(&caps_file).expect("written").trim(),
        "[67, 69, 83, 86]"
    );

    // Written another way, the file is read as it is and left alone while nothing is added.
    std::fs::write(&caps_file, "[67,69,83,86]").expect("written");
    let restarted = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    let settings = restarted.current();
    assert_eq!(settings.subsonic.layout_caps, [67, 69, 83, 86]);
    assert_eq!(
        std::fs::read_to_string(&caps_file).expect("kept"),
        "[67,69,83,86]"
    );
    let layout = Layout::from_settings(&settings.subsonic);
    assert!(layout.cut_caps().contains(&83) && layout.cut_caps().contains(&67));
}

/// A write of layout-caps.json that fails (a folder of that name is in the way, which fails on
/// Windows and Linux alike) keeps the caps known, names the file and the error, and is tried
/// again at the next settings reload, which writes the file.
#[test]
fn a_failed_layout_caps_write_is_retried_at_the_next_reload() {
    let file = settings_file(None);
    let caps_file = file.path.with_file_name(LAYOUT_CAPS_FILE);
    std::fs::create_dir(&caps_file).expect("a folder in the way");
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    assert_eq!(store.layout_caps_problem(), None);

    let mut patch = crate::settings::JsonObject::new();
    patch.insert(
        "Subsonic".into(),
        Node::parse(
            r#"{"FolderStructure": "Custom", "FolderTemplate": "{Artist}/{Album}/{Disc:00}-{Track:00} - {Track Artist} - {Title}"}"#,
        )
        .expect("json"),
    );
    SettingsFileWriter::new(&file.path)
        .merge(&patch, &[])
        .expect("saved");
    store.reload_now().expect("reloaded");
    assert_eq!(store.current().subsonic.layout_caps, [67, 83]);
    let problem = store.layout_caps_problem().expect("the failed write is said");
    assert!(problem.contains(LAYOUT_CAPS_FILE), "{problem}");
    assert!(caps_file.is_dir());

    std::fs::remove_dir(&caps_file).expect("the folder is gone");
    store.reload_now().expect("reloaded");
    assert_eq!(
        std::fs::read_to_string(&caps_file).ok().as_deref().map(str::trim),
        Some("[67, 83]")
    );
    assert_eq!(store.layout_caps_problem(), None);
}

/// Asking why layout-caps.json is not saved tries the write again first: once the folder in the
/// way is gone, the next ask answers None and the file holds the caps, with no reload between.
#[test]
fn asking_about_unsaved_layout_caps_tries_the_write_again() {
    let file = settings_file(Some(
        r#"{"Subsonic": {"FolderStructure": "Custom", "FolderTemplate": "{Artist}/{Album}/{Disc:00}-{Track:00} - {Track Artist} - {Title}"}}"#,
    ));
    let caps_file = file.path.with_file_name(LAYOUT_CAPS_FILE);
    std::fs::create_dir(&caps_file).expect("a folder in the way");
    let store = SettingsStore::from_env(env(&[]), Some(file.path.clone()));
    assert_eq!(store.current().subsonic.layout_caps, [67, 83]);
    let problem = store.layout_caps_problem().expect("the failed write is said");
    assert!(problem.contains(LAYOUT_CAPS_FILE), "{problem}");
    // Still in the way: the ask tries again, fails again, and says so again.
    assert!(store.layout_caps_problem().is_some());

    std::fs::remove_dir(&caps_file).expect("the folder is gone");
    assert_eq!(store.layout_caps_problem(), None);
    assert_eq!(
        std::fs::read_to_string(&caps_file).ok().as_deref().map(str::trim),
        Some("[67, 83]")
    );
}

#[test]
fn startup_mode_holds_while_the_saved_mode_changes() {
    use crate::settings::{AppSettings, ServerMode, SettingsStore};
    let mut settings = AppSettings::default();
    settings.server.mode = ServerMode::Octo;
    let store = SettingsStore::for_tests(settings.clone());
    assert_eq!(store.pending_mode(), None);
    let fixed = store.fix_startup_mode();
    assert!(fixed.is_octo());
    settings.server.mode = ServerMode::Navidrome;
    store.set(settings);
    assert_eq!(store.startup_mode(), fixed);
    assert_eq!(
        store.current().server.mode,
        ServerMode::Navidrome,
        "the saved choice reads live"
    );
    assert_eq!(store.pending_mode(), Some(ServerMode::Navidrome));
    assert_eq!(store.fix_startup_mode(), fixed, "fixed once");
}

#[test]
fn startup_marks_admin_is_the_keeper_in_octo_mode() {
    use crate::settings::{AppSettings, ServerMode, SettingsStore};
    let mut settings = AppSettings::default();
    settings.subsonic.admin_username = Some("navi".to_string());
    let navidrome = SettingsStore::for_tests(settings.clone());
    navidrome.fix_startup_mode();
    assert_eq!(navidrome.marks_admin().as_deref(), Some("navi"));
    settings.server.mode = ServerMode::Octo;
    let octo = SettingsStore::for_tests(settings);
    octo.fix_startup_mode();
    assert_eq!(octo.marks_admin(), None);
    octo.set_keeper_name(Some("amy".to_string()));
    assert_eq!(octo.marks_admin().as_deref(), Some("amy"));
}

// ---- GENRE_BLOCKLIST --------------------------------------------------------------------------

use crate::settings::GenreSettings;

#[test]
fn genre_blocklist_binds_from_a_comma_list_through_compose() {
    let (key, value) = composed("GENRE_BLOCKLIST", Some("Rap, Trap ,"));
    assert_eq!(key, "Genre__Blocklist");
    let none = settings_file(None);
    let store = SettingsStore::from_env(env(&[(key.as_str(), value.as_str())]), Some(none.path.clone()));
    assert_eq!(store.current().genre.blocklist, ["Rap", "Trap"]);
    // Unset, compose passes it blank, which sets nothing.
    let (key, value) = composed("GENRE_BLOCKLIST", None);
    let store = SettingsStore::from_env(env(&[(key.as_str(), value.as_str())]), Some(none.path.clone()));
    assert!(store.current().genre.blocklist.is_empty());
}

#[test]
fn a_saved_blocklist_even_an_empty_one_wins_and_keeps_the_rest_of_the_section() {
    let mapping = r#"{"Id":"m1","Pattern":"hip hop","Genre":"Hip-Hop","Match":"Contains","Enabled":true}"#;
    for (saved, expected) in [(r#"["Pop"]"#, vec!["Pop".to_string()]), ("[]", Vec::new())] {
        let file = settings_file(Some(&format!(
            r#"{{"Genre": {{"Enabled": true, "Mappings": [{mapping}], "Blocklist": {saved}}}}}"#
        )));
        let store = SettingsStore::from_env(env(&[("GENRE__BLOCKLIST", "Rap")]), Some(file.path.clone()));
        let (settings, warnings) = AppSettings::bind(&store.tree());
        assert!(warnings.is_empty(), "{saved}: {warnings:?}");
        assert_eq!(settings.genre.blocklist, expected, "{saved}");
        assert!(settings.genre.enabled, "{saved}: the section kept its switch");
        assert_eq!(
            settings.genre.mappings.len(),
            1,
            "{saved}: the section kept its mapping"
        );
    }
}

#[test]
fn the_blocklist_reads_a_json_list_and_a_json_null() {
    let listed: GenreSettings =
        serde_json::from_value(serde_json::json!({"Blocklist": ["A", "B"]})).expect("a list");
    assert_eq!(listed.blocklist, ["A", "B"]);
    let null: GenreSettings = serde_json::from_value(serde_json::json!({"Blocklist": null})).expect("a null");
    assert!(null.blocklist.is_empty());
}

#[test]
fn env_example_shows_the_genre_blocklist() {
    assert_eq!(env_example("GENRE_BLOCKLIST"), "");
}

// ---- LYRICS_BESIDE_DOWNLOADS ------------------------------------------------------------------

/// An older install (LYRICS_FETCH on, no LYRICS_BESIDE_DOWNLOADS) keeps its lyrics files; a new
/// one with only Lyrics for downloads gets them without live lookups. Through the compose file,
/// so the mapping, its blank default and the absence of an appsettings.json entry all count.
#[test]
fn lyrics_for_downloads_through_compose_follows_fetch_until_set() {
    let none = settings_file(None);
    let (fetch_key, fetch_on) = composed("LYRICS_FETCH", Some("true"));
    let (beside_key, beside_unset) = composed("LYRICS_BESIDE_DOWNLOADS", None);
    assert_eq!(beside_key, "Metadata__LyricsBesideDownloads");
    assert_eq!(beside_unset, "");
    let older = SettingsStore::from_env(
        env(&[
            (fetch_key.as_str(), fetch_on.as_str()),
            (beside_key.as_str(), beside_unset.as_str()),
        ]),
        Some(none.path.clone()),
    );
    let current = older.current();
    assert_eq!(current.metadata.lyrics_beside_downloads, None);
    assert!(current.metadata.writes_lyrics_beside_downloads());
    assert!(current.metadata.looks_up_lyrics());

    let (_, fetch_unset) = composed("LYRICS_FETCH", None);
    let (_, beside_on) = composed("LYRICS_BESIDE_DOWNLOADS", Some("true"));
    let split = SettingsStore::from_env(
        env(&[
            (fetch_key.as_str(), fetch_unset.as_str()),
            (beside_key.as_str(), beside_on.as_str()),
        ]),
        Some(none.path.clone()),
    );
    let current = split.current();
    assert_eq!(current.metadata.lyrics_beside_downloads, Some(true));
    assert!(current.metadata.writes_lyrics_beside_downloads());
    assert!(!current.metadata.looks_up_lyrics());
}

#[test]
fn env_example_turns_on_lyrics_for_downloads() {
    assert!(
        repo_file(".env.example")
            .lines()
            .any(|line| line == "LYRICS_BESIDE_DOWNLOADS=true"),
        ".env.example shows LYRICS_BESIDE_DOWNLOADS=true"
    );
}

#[test]
fn existing_listen_brainz_token_migrates_submit_library_plays_to_false_while_fresh_stays_true() {
    // Existing install with default Token and no SubmitLibraryPlays key -> loads false and writes it.
    let existing = settings_file(Some(r#"{"ListenBrainz": {"Token": "lb-existing-tok"}}"#));
    let store = SettingsStore::from_env(env(&[]), Some(existing.path.clone()));
    assert!(!store.current().listen_brainz.submit_library_plays);
    let saved = std::fs::read_to_string(&existing.path).expect("migrated settings.json");
    assert!(
        saved.contains(r#""SubmitLibraryPlays": false"#),
        "migration must persist SubmitLibraryPlays = false: {saved}"
    );

    // Existing install with per-user token and no SubmitLibraryPlays key -> also loads false and writes it.
    let existing_user = settings_file(Some(
        r#"{"ListenBrainz": {"UserTokens": {"alice": "lb-alice-tok"}}}"#,
    ));
    let store_user = SettingsStore::from_env(env(&[]), Some(existing_user.path.clone()));
    assert!(!store_user.current().listen_brainz.submit_library_plays);
    let saved_user = std::fs::read_to_string(&existing_user.path).expect("migrated user settings.json");
    assert!(
        saved_user.contains(r#""SubmitLibraryPlays": false"#),
        "user-token migration must persist SubmitLibraryPlays = false: {saved_user}"
    );

    // Explicit SubmitLibraryPlays: true is respected and never overwritten.
    let explicit = settings_file(Some(
        r#"{"ListenBrainz": {"Token": "lb-tok", "SubmitLibraryPlays": true}}"#,
    ));
    let store_explicit = SettingsStore::from_env(env(&[]), Some(explicit.path.clone()));
    assert!(store_explicit.current().listen_brainz.submit_library_plays);

    // Fresh/empty settings file and missing file stay true without writing settings.json,
    // and write the one-time marker so linking a token later never flips SubmitLibraryPlays off.
    let empty = settings_file(Some("{}"));
    let store_empty = SettingsStore::from_env(env(&[]), Some(empty.path.clone()));
    assert!(store_empty.current().listen_brainz.submit_library_plays);
    let marker = empty
        .path
        .with_file_name(super::LISTEN_BRAINZ_LIBRARY_PLAYS_MIGRATION_FILE);
    assert!(marker.exists(), "fresh load must write one-time migration marker");

    // Running migration a second time (even after a token is added without SubmitLibraryPlays)
    // is a complete no-op: SubmitLibraryPlays stays true and the file is not rewritten.
    let manual_token = r#"{"ListenBrainz": {"Token": "lb-added-after-upgrade"}}"#;
    std::fs::write(&empty.path, manual_token).expect("write token after upgrade");
    let store_restarted = SettingsStore::from_env(env(&[]), Some(empty.path.clone()));
    assert!(
        store_restarted.current().listen_brainz.submit_library_plays,
        "reloading after marker is written must keep SubmitLibraryPlays = true"
    );
    assert_eq!(
        std::fs::read_to_string(&empty.path).expect("read settings"),
        manual_token,
        "second migration check must be a no-op"
    );

    let missing = settings_file(None);
    let store_missing = SettingsStore::from_env(env(&[]), Some(missing.path.clone()));
    assert!(store_missing.current().listen_brainz.submit_library_plays);
    assert!(!missing.path.exists());
    assert!(
        missing
            .path
            .with_file_name(super::LISTEN_BRAINZ_LIBRARY_PLAYS_MIGRATION_FILE)
            .exists(),
        "missing settings.json load must also write the one-time marker"
    );

    // Existing settings.json with ListenBrainz token configured only in the environment migrates
    // SubmitLibraryPlays to false and persists it; a fresh install without settings.json keeps true.
    let env_existing = settings_file(Some(r#"{"Admin": {"Port": 5031}}"#));
    let store_env_existing = SettingsStore::from_env(
        env(&[("LISTENBRAINZ__TOKEN", "lb-env-token")]),
        Some(env_existing.path.clone()),
    );
    assert!(!store_env_existing.current().listen_brainz.submit_library_plays);
    let saved_env = std::fs::read_to_string(&env_existing.path).expect("migrated env settings.json");
    assert!(
        saved_env.contains(r#""SubmitLibraryPlays": false"#),
        "env-only token on existing install must persist SubmitLibraryPlays = false: {saved_env}"
    );
    let env_fresh = settings_file(None);
    let store_env_fresh = SettingsStore::from_env(
        env(&[("LISTENBRAINZ__TOKEN", "lb-env-token")]),
        Some(env_fresh.path.clone()),
    );
    assert!(store_env_fresh.current().listen_brainz.submit_library_plays);

    // Relative settings.json paths (empty parent) resolve their marker directory to ".".
    let rel_marker = super::listen_brainz_migration_marker_path(Path::new("settings.json"));
    assert_eq!(super::marker_parent_dir(&rel_marker), Path::new("."));
}

#[test]
fn outside_music_binds_its_names_numbers_and_spelled_out_words() {
    use crate::settings::{ExplicitFilter, OutsideMusic};
    let cases = [
        ("StreamOnly", OutsideMusic::StreamOnly, true),
        ("Stream only", OutsideMusic::StreamOnly, true),
        ("stream-only", OutsideMusic::StreamOnly, true),
        ("stream and save", OutsideMusic::StreamAndSave, true),
        ("OFF", OutsideMusic::Off, true),
        ("0", OutsideMusic::StreamAndSave, true),
        ("1", OutsideMusic::Off, true),
        ("2", OutsideMusic::StreamOnly, true),
        ("3", OutsideMusic::StreamAndSave, false),
        ("Sideways", OutsideMusic::StreamAndSave, false),
    ];
    for (value, expected, readable) in cases {
        let store = SettingsStore::from_env(env(&[("Subsonic__OutsideMusic", value)]), None);
        let (settings, warnings) = AppSettings::bind(&store.tree());
        assert_eq!(settings.subsonic.outside_music, expected, "{value}");
        assert!(
            warnings.is_empty(),
            "{value}: an unreadable env value falls to appsettings.json's: {warnings:?}"
        );
        assert_eq!(
            OutsideMusic::from_setting(value),
            readable.then_some(expected),
            "{value}: the dashboard saves exactly what a restart reads"
        );
    }
    let store = SettingsStore::from_env(env(&[("Subsonic__ExplicitFilter", "clean-only")]), None);
    assert_eq!(
        store.current().subsonic.explicit_filter,
        ExplicitFilter::CleanOnly
    );
    assert_eq!(
        AppSettings::default().subsonic.outside_music,
        OutsideMusic::StreamAndSave
    );
}
