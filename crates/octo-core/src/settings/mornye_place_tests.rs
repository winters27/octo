//! Mornye's row: where it reads, how a save stores it, and what the release before it reads
//! from the saved file.

use std::path::Path;

use super::*;
use crate::config::{ConfigTree, bind};
use crate::settings::HeartDownloadSource::{Lidarr, Mornye, Soulseek, YouTube};
use crate::settings::SpotiflacHeartStep;
use crate::settings::SpotiflacPlacement::{AfterSoulseek, BeforeSoulseek, BeforeSoulseekForAsianScripts};

fn row(source: HeartDownloadSource, song: bool, album: bool) -> HeartDownloadStep {
    HeartDownloadStep {
        source,
        enabled: None,
        song_enabled: Some(song),
        album_enabled: Some(album),
    }
}

fn settings(list: Vec<HeartDownloadStep>, placement: SpotiflacPlacement) -> AppSettings {
    let mut settings = AppSettings::default();
    settings.subsonic.heart_download_sources = list;
    settings.spotiflac.placement = placement;
    settings
}

fn stored_step(after: &str, song: bool, album: bool) -> Option<SpotiflacHeartStep> {
    Some(SpotiflacHeartStep {
        after: after.to_string(),
        song_enabled: song,
        album_enabled: album,
    })
}

fn sources(steps: &[HeartDownloadStep]) -> Vec<HeartDownloadSource> {
    steps.iter().map(|step| step.source).collect()
}

fn obj(json: &str) -> JsonObject {
    match Node::parse(json).expect("test JSON parses") {
        Node::Object(map) => map,
        _ => panic!("an object"),
    }
}

fn on(mut settings: AppSettings) -> AppSettings {
    settings.spotiflac.enabled = true;
    settings.spotiflac.url = "http://mornye:8010".to_string();
    settings
}

/// The section `name` of `doc`, which must be there.
fn section<'a>(doc: &'a JsonObject, name: &str) -> &'a JsonObject {
    doc.get(name)
        .and_then(Node::as_object)
        .unwrap_or_else(|| panic!("no {name} in {doc:?}"))
}

// Fails without the change because there is no Mornye variant and no `heart_download_order`.
#[test]
fn nothing_stored_after_soulseek_puts_mornye_just_below_soulseek_with_its_switches() {
    let settings = settings(
        vec![
            row(Soulseek, true, false),
            row(YouTube, true, true),
            row(Lidarr, false, false),
        ],
        AfterSoulseek,
    );

    let order = settings.heart_download_order();

    assert_eq!(order.len(), 4);
    assert_eq!(sources(&order), [Soulseek, Mornye, YouTube, Lidarr]);
    assert_eq!(order[1], row(Mornye, true, false));
    let place = settings.mornye_heart_place();
    assert!(!place.stored && !place.reconciled && !place.asian_scripts_first);
}

// Fails without the change because there is no Mornye variant and no `heart_download_order`.
#[test]
fn before_soulseek_puts_mornye_just_above_soulseek() {
    let listed = settings(
        vec![
            row(YouTube, true, true),
            row(Soulseek, true, false),
            row(Lidarr, false, false),
        ],
        BeforeSoulseek,
    );
    assert_eq!(
        sources(&listed.heart_download_order()),
        [YouTube, Mornye, Soulseek, Lidarr]
    );
    assert_eq!(listed.heart_download_order()[1], row(Mornye, true, false));

    let derived = settings(Vec::new(), BeforeSoulseek);
    assert_eq!(
        sources(&derived.heart_download_order()),
        [Mornye, Soulseek, YouTube, Lidarr]
    );
    assert!(!derived.mornye_heart_place().reconciled);
}

// Fails without the change because a Mornye row cannot bind and the list keeps every row.
#[test]
fn a_hand_written_mornye_row_stands_where_it_was_written_and_the_legacy_list_drops_it() {
    let settings = settings(
        vec![
            row(Soulseek, true, true),
            row(Lidarr, false, false),
            row(Mornye, true, false),
        ],
        AfterSoulseek,
    );

    let legacy = settings.subsonic.effective_heart_download_sources();
    assert_eq!(sources(&legacy), [Soulseek, Lidarr, YouTube]);
    let order = settings.heart_download_order();
    assert_eq!(sources(&order), [Soulseek, Lidarr, Mornye, YouTube]);
    assert_eq!(order[2], row(Mornye, true, false));
    let place = settings.mornye_heart_place();
    assert!(!place.stored && !place.reconciled);
}

// Fails without the change because there is no `mornye_heart_place`.
#[test]
fn a_stored_row_that_agrees_with_the_placement_stands() {
    let mut above = settings(Vec::new(), BeforeSoulseek);
    above.spotiflac.heart_step = stored_step("", true, false);
    let place = above.mornye_heart_place();
    assert_eq!(place.after, None);
    assert!(place.stored && !place.reconciled);

    let mut below = settings(
        vec![
            row(Soulseek, true, true),
            row(YouTube, true, true),
            row(Lidarr, false, false),
        ],
        AfterSoulseek,
    );
    below.spotiflac.heart_step = stored_step("YouTube", false, true);
    let place = below.mornye_heart_place();
    assert_eq!(place.after, Some(YouTube));
    assert_eq!((place.song_enabled, place.album_enabled), (false, true));
    assert!(place.stored && !place.reconciled);
}

// Fails without the change because there is no `mornye_heart_place`; a rule where the placement
// wins over the row, tested in each direction.
#[test]
fn a_placement_changed_outside_the_row_wins_and_keeps_the_rows_switches() {
    let mut moved_below = settings(Vec::new(), AfterSoulseek);
    moved_below.spotiflac.heart_step = stored_step("", true, false);
    let place = moved_below.mornye_heart_place();
    assert_eq!(place.after, Some(Soulseek));
    assert!(place.reconciled && !place.asian_scripts_first);
    assert_eq!((place.song_enabled, place.album_enabled), (true, false));

    let mut moved_above = settings(Vec::new(), BeforeSoulseek);
    moved_above.spotiflac.heart_step = stored_step("Soulseek", false, true);
    let place = moved_above.mornye_heart_place();
    assert_eq!(place.after, None);
    assert!(place.reconciled);
    assert_eq!((place.song_enabled, place.album_enabled), (false, true));
    assert_eq!(
        sources(&moved_above.heart_download_order()),
        [Mornye, Soulseek, YouTube, Lidarr]
    );

    let mut asian = settings(Vec::new(), BeforeSoulseekForAsianScripts);
    asian.spotiflac.heart_step = stored_step("", true, true);
    asian.spotiflac.asian_scripts_first = Some(false);
    let place = asian.mornye_heart_place();
    assert_eq!(place.after, Some(Soulseek));
    assert!(place.reconciled && place.asian_scripts_first);
}

// Fails without the change because there is no `mornye_heart_place`.
#[test]
fn the_place_always_implies_the_placement_in_use() {
    let lists = [
        Vec::new(),
        vec![
            row(YouTube, true, true),
            row(Soulseek, true, true),
            row(Lidarr, false, false),
        ],
        vec![
            row(Lidarr, true, true),
            row(YouTube, true, true),
            row(Soulseek, true, true),
        ],
    ];
    for list in &lists {
        for placement in SpotiflacPlacement::ALL {
            for after in [None, Some(""), Some("Soulseek"), Some("YouTube"), Some("Lidarr")] {
                for flag in [None, Some(true), Some(false)] {
                    let mut settings = settings(list.clone(), placement);
                    settings.spotiflac.heart_step = after.and_then(|after| stored_step(after, true, true));
                    settings.spotiflac.asian_scripts_first = flag;
                    let place = settings.mornye_heart_place();
                    let order = settings.subsonic.effective_heart_download_sources();
                    assert_eq!(
                        implied_placement(&place, &order),
                        placement,
                        "{list:?} {placement:?} {after:?} {flag:?}"
                    );
                    assert_eq!(place.placement, placement);
                }
            }
        }
    }
}

// Fails without the change because there is no `asian_scripts_first_effective`.
#[test]
fn the_asian_scripts_flag_follows_the_placement_until_one_is_stored() {
    assert!(settings(Vec::new(), BeforeSoulseekForAsianScripts).asian_scripts_first_effective());
    assert!(!settings(Vec::new(), AfterSoulseek).asian_scripts_first_effective());
    let mut stored = settings(Vec::new(), BeforeSoulseekForAsianScripts);
    stored.spotiflac.asian_scripts_first = Some(true);
    assert!(stored.asian_scripts_first_effective());
    assert!(!stored.mornye_heart_place().reconciled);
}

// Fails without the change because there is no `heart_steps_in_use`.
#[test]
fn mornye_off_leaves_its_row_out_of_the_steps_in_use() {
    let off = settings(Vec::new(), AfterSoulseek);
    assert_eq!(sources(&off.heart_steps_in_use()), [Soulseek, YouTube, Lidarr]);
    assert_eq!(off.heart_download_order().len(), 4);

    let on = on(settings(Vec::new(), AfterSoulseek));
    assert_eq!(
        sources(&on.heart_steps_in_use()),
        [Soulseek, Mornye, YouTube, Lidarr]
    );
}

/// Hearted albums left to Lidarr ask Lidarr first whatever the order, and songs keep the order. A
/// Lidarr that is not connected changes nothing.
#[test]
fn albums_left_to_lidarr_ask_it_first_and_songs_keep_their_order() {
    let rows = vec![
        row(Soulseek, true, true),
        row(Lidarr, true, false),
        row(YouTube, true, true),
    ];
    let mut settings = settings(rows, AfterSoulseek);
    let before = settings.heart_steps_in_use();
    settings.lidarr.keeps_albums = true;
    assert_eq!(settings.heart_steps_in_use(), before, "no Lidarr is connected");

    settings.lidarr.base_url = Some("http://lidarr".into());
    settings.lidarr.api_key = Some("k".into());
    let steps = settings.heart_steps_in_use();
    let asked = |album: bool| -> Vec<_> {
        steps
            .iter()
            .filter(|step| {
                let on = if album {
                    step.album_enabled
                } else {
                    step.song_enabled
                };
                on == Some(true)
            })
            .map(|step| step.source)
            .collect()
    };
    assert_eq!(asked(true), [Lidarr, Soulseek, YouTube]);
    assert_eq!(asked(false), [Soulseek, Lidarr, YouTube]);
}

// T-R4k. Fails without the change because there is no `heart_steps_in_use`; with a reader that
// counted the order instead, the stored row's switches would make the song heart a download.
#[test]
fn with_mornye_off_its_row_never_makes_a_heart_download() {
    let mut off = settings(
        vec![
            row(Soulseek, false, false),
            row(YouTube, false, false),
            row(Lidarr, false, false),
        ],
        AfterSoulseek,
    );
    let steps = off.heart_steps_in_use();
    assert!(!steps.iter().any(|step| step.song_enabled == Some(true)));
    assert!(!steps.iter().any(|step| step.album_enabled == Some(true)));

    off.spotiflac.heart_step = stored_step("Soulseek", true, true);
    let steps = off.heart_steps_in_use();
    assert!(!steps.iter().any(|step| step.song_enabled == Some(true)));
    assert!(!steps.iter().any(|step| step.album_enabled == Some(true)));
    assert!(
        off.heart_download_order()[1].song_enabled == Some(true),
        "the row is still listed"
    );

    let derived_on = on(settings(
        vec![
            row(Soulseek, false, false),
            row(YouTube, false, false),
            row(Lidarr, false, false),
        ],
        AfterSoulseek,
    ));
    assert!(
        !derived_on
            .heart_steps_in_use()
            .iter()
            .any(|step| step.song_enabled == Some(true))
    );
}

// T-R4v. Fails without the change because 3 binds to no variant (a warning and Soulseek).
#[test]
fn source_numbers_bind_in_declaration_order_and_three_is_mornye() {
    let bound = |text: &str| {
        let mut tree = ConfigTree::new();
        tree.set("Step:Source", Some(text.to_string()));
        bind::<HeartDownloadStep>(&tree.section("Step")).0.source
    };
    for (number, source) in HeartDownloadSource::LEGACY.into_iter().enumerate() {
        assert_eq!(bound(&number.to_string()), source);
        assert_eq!(BY_NUMBER[number], source);
    }
    assert_eq!(bound("3"), Mornye);
    assert_eq!(BY_NUMBER[3], Mornye);
    assert_eq!(bound("mornye"), Mornye);
    assert_eq!(HeartDownloadSource::ALL, [Soulseek, Mornye, YouTube, Lidarr]);
}

// Fails without the change because there is no `SpotiflacPlacement::from_config`.
#[test]
fn a_placement_reads_from_its_name_or_its_number() {
    assert_eq!(
        SpotiflacPlacement::from_config("beforesoulseek"),
        Some(BeforeSoulseek)
    );
    assert_eq!(
        SpotiflacPlacement::from_config(" 2 "),
        Some(BeforeSoulseekForAsianScripts)
    );
    assert_eq!(SpotiflacPlacement::from_config("0"), Some(AfterSoulseek));
    assert_eq!(SpotiflacPlacement::from_config("3"), None);
    assert_eq!(SpotiflacPlacement::from_config("first"), None);
}

// T-R4h at the write rule. Fails without the change because there is no `prepare_mornye_write`.
#[test]
fn a_posted_mornye_row_is_split_from_the_list_and_stored_as_posted() {
    let mut patch = obj(r#"{"Subsonic":{"HeartDownloadSources":[
            {"Source":"Mornye","SongEnabled":true,"AlbumEnabled":false},
            {"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"YouTube","SongEnabled":false,"AlbumEnabled":false},
            {"Source":"Lidarr","SongEnabled":false,"AlbumEnabled":false},
            {"Source":"Mornye","SongEnabled":false,"AlbumEnabled":true}]}}"#);

    let write = prepare_mornye_write(
        &AppSettings::default(),
        AfterSoulseek,
        &JsonObject::new(),
        &mut patch,
    );

    assert!(!write.remove_placement);
    let list = section(&patch, "Subsonic")
        .get("HeartDownloadSources")
        .expect("the list");
    assert_eq!(
        list,
        &Node::parse(
            r#"[{"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"YouTube","SongEnabled":false,"AlbumEnabled":false},
            {"Source":"Lidarr","SongEnabled":false,"AlbumEnabled":false}]"#
        )
        .expect("JSON")
    );
    let spotiflac = section(&patch, "Spotiflac");
    assert_eq!(
        spotiflac.get("HeartStep"),
        Some(&Node::parse(r#"{"After":"","SongEnabled":true,"AlbumEnabled":false}"#).expect("JSON"))
    );
    assert_eq!(
        spotiflac.get("Placement"),
        Some(&Node::String("BeforeSoulseek".into()))
    );
    assert_eq!(spotiflac.get("AsianScriptsFirst"), None);
}

// T-R4e at the write rule. Fails without the change because there is no `prepare_mornye_write`.
#[test]
fn a_list_without_mornye_keeps_the_stored_row_after_its_source() {
    let mut stored = settings(
        vec![
            row(Soulseek, true, true),
            row(YouTube, true, true),
            row(Lidarr, false, false),
        ],
        AfterSoulseek,
    );
    stored.spotiflac.heart_step = stored_step("YouTube", true, false);
    let mut patch = obj(r#"{"Subsonic":{"HeartDownloadSources":[
            {"Source":"YouTube","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"Lidarr","SongEnabled":false,"AlbumEnabled":false}]}}"#);

    prepare_mornye_write(&stored, AfterSoulseek, &JsonObject::new(), &mut patch);

    let spotiflac = section(&patch, "Spotiflac");
    assert_eq!(
        spotiflac.get("HeartStep"),
        Some(&Node::parse(r#"{"After":"YouTube","SongEnabled":true,"AlbumEnabled":false}"#).expect("JSON"))
    );
    // YouTube now stands above Soulseek, and the row after it with it.
    assert_eq!(
        spotiflac.get("Placement"),
        Some(&Node::String("BeforeSoulseek".into()))
    );
}

// Fails without the change because there is no `prepare_mornye_write`.
#[test]
fn a_posted_placement_that_differs_moves_the_row_and_an_equal_one_is_never_pinned() {
    let mut stored = settings(Vec::new(), AfterSoulseek);
    stored.spotiflac.heart_step = stored_step("Soulseek", true, true);
    let mut stale = obj(r#"{"Spotiflac":{"Placement":"BeforeSoulseek"}}"#);
    prepare_mornye_write(&stored, AfterSoulseek, &JsonObject::new(), &mut stale);
    let spotiflac = section(&stale, "Spotiflac");
    assert_eq!(
        spotiflac.get("HeartStep"),
        Some(&Node::parse(r#"{"After":"","SongEnabled":true,"AlbumEnabled":true}"#).expect("JSON"))
    );
    assert_eq!(
        spotiflac.get("Placement"),
        Some(&Node::String("BeforeSoulseek".into()))
    );

    let mut same = obj(r#"{"Spotiflac":{"Placement":"AfterSoulseek","Url":"http://mornye:8010"}}"#);
    prepare_mornye_write(
        &AppSettings::default(),
        AfterSoulseek,
        &JsonObject::new(),
        &mut same,
    );
    let spotiflac = section(&same, "Spotiflac");
    assert_eq!(spotiflac.get("Placement"), None);
    assert_eq!(spotiflac.get("HeartStep"), None);
    assert_eq!(
        spotiflac.get("Url"),
        Some(&Node::String("http://mornye:8010".into()))
    );
}

// T-R4m at the write rule. Fails without the change because there is no `prepare_mornye_write`.
#[test]
fn an_address_save_with_nothing_stored_writes_no_row() {
    let mut patch = obj(r#"{"Spotiflac":{"Enabled":true,"Url":"http://mornye:8010"}}"#);
    let write = prepare_mornye_write(
        &AppSettings::default(),
        AfterSoulseek,
        &JsonObject::new(),
        &mut patch,
    );
    assert!(!write.remove_placement);
    assert_eq!(
        section(&patch, "Spotiflac")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["Enabled", "Url"]
    );
}

// Fails without the change because there is no `prepare_mornye_write`.
#[test]
fn a_placement_equal_to_the_value_below_the_file_comes_out_of_the_file() {
    let mut stored = settings(Vec::new(), BeforeSoulseek);
    stored.spotiflac.heart_step = stored_step("", true, true);
    let file = obj(r#"{"Spotiflac":{"Placement":"BeforeSoulseek","HeartStep":{"After":""}}}"#);
    let mut patch = obj(r#"{"Subsonic":{"HeartDownloadSources":[
            {"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"Mornye","SongEnabled":true,"AlbumEnabled":true}]}}"#);

    let write = prepare_mornye_write(&stored, AfterSoulseek, &file, &mut patch);

    assert!(write.remove_placement);
    assert_eq!(section(&patch, "Spotiflac").get("Placement"), None);
    assert_eq!(
        section(&patch, "Spotiflac").get("HeartStep"),
        Some(&Node::parse(r#"{"After":"Soulseek","SongEnabled":true,"AlbumEnabled":true}"#).expect("JSON"))
    );
}

/// The heart download shapes a server without Mornye's own row binds, and its walk over them.
mod shipped {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
    pub enum HeartDownloadSource {
        #[default]
        Soulseek,
        YouTube,
        Lidarr,
    }

    impl HeartDownloadSource {
        pub const ALL: [HeartDownloadSource; 3] = [
            HeartDownloadSource::Soulseek,
            HeartDownloadSource::YouTube,
            HeartDownloadSource::Lidarr,
        ];
    }

    #[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
    #[serde(default, rename_all = "PascalCase")]
    pub struct HeartDownloadStep {
        pub source: HeartDownloadSource,
        pub enabled: Option<bool>,
        pub song_enabled: Option<bool>,
        pub album_enabled: Option<bool>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
    pub enum SpotiflacPlacement {
        #[default]
        AfterSoulseek,
        BeforeSoulseek,
        BeforeSoulseekForAsianScripts,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
    pub enum DownloadSource {
        #[default]
        Soulseek,
        YouTube,
        SoulseekThenYouTube,
        Lidarr,
    }

    #[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
    #[serde(default, rename_all = "PascalCase")]
    pub struct SubsonicSettings {
        pub download_on_star: bool,
        pub download_album_on_star: bool,
        pub download_source: DownloadSource,
        pub heart_download_sources: Vec<HeartDownloadStep>,
    }

    impl Default for SubsonicSettings {
        fn default() -> Self {
            Self {
                download_on_star: true,
                download_album_on_star: true,
                download_source: DownloadSource::Soulseek,
                heart_download_sources: Vec::new(),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
    #[serde(default, rename_all = "PascalCase")]
    pub struct SpotiflacSettings {
        pub placement: SpotiflacPlacement,
    }

    impl SubsonicSettings {
        pub fn effective_heart_download_sources(&self) -> Vec<HeartDownloadStep> {
            let mut configured: Vec<HeartDownloadStep> = Vec::new();
            for step in &self.heart_download_sources {
                if configured.iter().any(|s| s.source == step.source) {
                    continue;
                }
                configured.push(HeartDownloadStep {
                    source: step.source,
                    enabled: None,
                    song_enabled: Some(step.song_enabled.or(step.enabled).unwrap_or(false)),
                    album_enabled: Some(step.album_enabled.or(step.enabled).unwrap_or(false)),
                });
            }
            if !configured.is_empty() {
                for source in HeartDownloadSource::ALL {
                    if configured.iter().all(|step| step.source != source) {
                        configured.push(HeartDownloadStep {
                            source,
                            enabled: None,
                            song_enabled: Some(false),
                            album_enabled: Some(false),
                        });
                    }
                }
                return configured;
            }

            match self.download_source {
                DownloadSource::YouTube => self.default_heart_sources(false, true, false),
                DownloadSource::SoulseekThenYouTube => self.default_heart_sources(true, true, false),
                DownloadSource::Lidarr => self.default_heart_sources(false, false, true),
                _ => self.default_heart_sources(true, false, false),
            }
        }

        fn default_heart_sources(
            &self,
            soulseek: bool,
            youtube: bool,
            lidarr: bool,
        ) -> Vec<HeartDownloadStep> {
            let step = |source, on: bool| HeartDownloadStep {
                source,
                enabled: None,
                song_enabled: Some(on && self.download_on_star),
                album_enabled: Some(on && self.download_album_on_star),
            };
            vec![
                step(HeartDownloadSource::Soulseek, soulseek),
                step(HeartDownloadSource::YouTube, youtube),
                step(HeartDownloadSource::Lidarr, lidarr),
            ]
        }
    }
}

/// Saves `posted` over the settings file at `path` the way the settings page's save does: the
/// write rule over the stored settings and the file as loaded, one merge, then the removal.
fn save_through_the_post(path: &Path, posted: &str) {
    let writer = SettingsFileWriter::new(path);
    let tree = ConfigTree::from_json_file(path).expect("the settings file reads");
    let (stored, _) = AppSettings::bind(&tree);
    let mut patch = obj(posted);
    let write = prepare_mornye_write(&stored, SpotiflacPlacement::default(), &writer.load(), &mut patch);
    let mut merged = writer.merge(&patch, &[]).expect("saved");
    finish_mornye_write(&writer, &write, &mut merged).expect("finished");
}

const MORNYE_ABOVE_SOULSEEK: &str = r#"{"Subsonic":{"HeartDownloadSources":[
    {"Source":"Mornye","SongEnabled":true,"AlbumEnabled":false},
    {"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
    {"Source":"YouTube","SongEnabled":false,"AlbumEnabled":false},
    {"Source":"Lidarr","SongEnabled":false,"AlbumEnabled":false}]}}"#;

// T-R4r. Fails without the change because the Mornye row is written into the list, where the
// release before binds it as a second Soulseek row (an unknown name keeps the default) and no
// Placement is written.
#[test]
fn a_saved_mornye_row_reads_back_on_the_release_before_as_soulseek_with_its_own_switches() {
    let dir = tempfile::tempdir().expect("a temp folder");
    let path = dir.path().join("settings.json");

    save_through_the_post(&path, MORNYE_ABOVE_SOULSEEK);

    let tree = ConfigTree::from_json_file(&path).expect("the saved file reads");
    let (subsonic, _) = bind::<shipped::SubsonicSettings>(&tree.section("Subsonic"));
    let (spotiflac, _) = bind::<shipped::SpotiflacSettings>(&tree.section("Spotiflac"));
    let steps = subsonic.effective_heart_download_sources();
    assert_eq!(steps.len(), 3);
    assert_eq!(
        steps.iter().map(|step| step.source).collect::<Vec<_>>(),
        [
            shipped::HeartDownloadSource::Soulseek,
            shipped::HeartDownloadSource::YouTube,
            shipped::HeartDownloadSource::Lidarr,
        ]
    );
    // Soulseek's own switches, never Mornye's (songs only).
    assert_eq!(
        (steps[0].song_enabled, steps[0].album_enabled),
        (Some(true), Some(true))
    );
    assert_eq!(spotiflac.placement, shipped::SpotiflacPlacement::BeforeSoulseek);
}

// T-R4r second case and T-R4s. Fails without the change because the posted list, Mornye row and
// all, is written as posted.
#[test]
fn the_saved_heart_list_never_names_mornye() {
    let dir = tempfile::tempdir().expect("a temp folder");
    let path = dir.path().join("settings.json");

    save_through_the_post(&path, MORNYE_ABOVE_SOULSEEK);
    save_through_the_post(
        &path,
        r#"{"Subsonic":{"HeartDownloadSources":[
            {"Source":"Soulseek","SongEnabled":true,"AlbumEnabled":true},
            {"Source":"YouTube","SongEnabled":false,"AlbumEnabled":false},
            {"Source":"Lidarr","SongEnabled":false,"AlbumEnabled":false},
            {"Source":3,"SongEnabled":true,"AlbumEnabled":true}]}}"#,
    );

    let text = std::fs::read_to_string(&path).expect("the settings file");
    let doc = Node::parse(&text).expect("JSON");
    let Some(Node::Array(rows)) = doc
        .get("Subsonic")
        .and_then(|subsonic| subsonic.get("HeartDownloadSources"))
    else {
        panic!("no heart list in {text}");
    };
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert!(!format!("{row:?}").contains("Mornye"), "{text}");
        assert_ne!(row.get("Source"), Some(&Node::Number("3".into())), "{text}");
    }
    // Mornye moved to the bottom, below Soulseek: the placement in use again, so it left the file.
    let spotiflac = doc.get("Spotiflac").expect("the Spotiflac section");
    assert_eq!(spotiflac.get("Placement"), None, "{text}");
    assert_eq!(
        spotiflac.get("HeartStep"),
        Some(&Node::parse(r#"{"After":"Lidarr","SongEnabled":true,"AlbumEnabled":true}"#).expect("JSON"))
    );
}
