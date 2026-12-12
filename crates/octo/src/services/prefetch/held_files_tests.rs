//! The serve table, first match, and the one choice of a held file the stream path and every row
//! share: each branch, rows and plays agreeing, Family on and off.

#![allow(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "test harness hold points; the test body holds no gate guard at these waits"
)]

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use octo_core::settings::{AppSettings, PrefetchSettings, SettingsStore, SubsonicSettings};
use octo_core::soulseek::StreamFacts;
use octo_core::soulseek::row_facts::FactsWanted;
use parking_lot::Mutex;

use super::*;
use crate::app::{AppState, TestServices};

/// A file in the fake stores, and whether it is on the disk.
#[derive(Clone)]
struct FakeFile {
    path: String,
    on_disk: bool,
}

/// Stores a test sets: a copy fetched ahead, kept versions by user ("" for nobody's), library
/// files by path, the family scope and ceiling, and what was stamped.
#[derive(Default)]
struct Fake {
    ready: Mutex<Option<(FakeFile, bool, Option<String>)>>,
    kept: Mutex<HashMap<String, FakeFile>>,
    indexed: HashMap<String, IndexedFile>,
    withheld: bool,
    ceiling: Option<u32>,
    stamped: Mutex<Vec<String>>,
}

impl HeldSources for Fake {
    fn parse_song_id(&self, id: &str) -> (String, String) {
        ("soulseek".into(), id.into())
    }

    /// The user's own version, else nobody's. A play that finds the file gone forgets it and
    /// stamps the song, as the mapping index does.
    fn kept_version(
        &self,
        user: Option<&str>,
        _provider: &str,
        id: &str,
        check_disk: bool,
    ) -> Option<KeptFile> {
        let mut kept = self.kept.lock();
        let key = user
            .filter(|user| kept.contains_key(*user))
            .map_or_else(String::new, str::to_string);
        let file = kept.get(&key)?.clone();
        if check_disk && !file.on_disk {
            kept.remove(&key);
            drop(kept);
            self.stamped.lock().push(id.to_string());
            return None;
        }
        Some(KeptFile {
            path: file.path,
            seconds: None,
            size: None,
            ..Default::default()
        })
    }

    fn ready_copy(&self, _provider: &str, _id: &str, check_disk: bool) -> Option<ReadyCopy> {
        let ready = self.ready.lock();
        let (file, promoted, judged) = ready.as_ref()?;
        if *promoted || (check_disk && !file.on_disk) {
            return None;
        }
        Some(ReadyCopy {
            path: file.path.clone(),
            seconds: Some(465),
            size: Some(9_000_000),
            judged_video: judged.clone(),
        })
    }

    fn may_keep_copies(&self, _user: &str, _caller: Option<&FamilyCaller>) -> bool {
        true
    }

    fn full_path(&self, path: &str) -> String {
        path.to_string()
    }

    fn indexed(&self, full_path: &str) -> Option<IndexedFile> {
        self.indexed.get(full_path).cloned()
    }

    fn allows(&self, _caller: &FamilyCaller, _song_id: Option<&str>, _full_path: &str) -> bool {
        !self.withheld
    }

    fn ceiling(&self, _caller: &FamilyCaller) -> Option<u32> {
        self.ceiling
    }

    fn ceiling_format(
        &self,
        _caller: &FamilyCaller,
        _client: GateClient,
        _library_id: &str,
        _path: &str,
    ) -> String {
        "mp3".into()
    }

    fn play_target(&self, _user: Option<&str>) -> bool {
        true
    }

    fn stamp_ids(&self, ids: &[String]) {
        self.stamped.lock().extend(ids.iter().cloned());
    }
}

fn held_over(fake: Fake) -> (Arc<Fake>, HeldFiles) {
    let fake = Arc::new(fake);
    let held = HeldFiles::new(HeldFilesParts {
        sources: fake.clone(),
        settings: Arc::new(SettingsStore::for_tests(AppSettings::default())),
        lossless: false,
    });
    (fake, held)
}

fn inputs<'a>(user: Option<&'a str>, caller: Option<&'a FamilyCaller>) -> ServeInputs<'a> {
    ServeInputs {
        user,
        caller,
        octo_app: false,
        prefetch_on: false,
        lossless: false,
        client: GateClient::Other,
        lossless_timeout_zero: true,
        play_target: true,
        check_disk: false,
        next_video: Some("WM8bTdBs-cw"),
    }
}

/// The row's answer and the play's for the same inputs.
fn row_and_play(held: &HeldFiles, ask: &ServeInputs<'_>) -> (Held, Held) {
    let row = held.held_file_for(ask, "soulseek", "song");
    let play = held.held_file_for(
        &ServeInputs {
            check_disk: true,
            ..ask.clone()
        },
        "soulseek",
        "song",
    );
    (row, play)
}

fn on_disk(path: &str) -> FakeFile {
    FakeFile {
        path: path.into(),
        on_disk: true,
    }
}

fn octo_ahead<'a>() -> ServeInputs<'a> {
    ServeInputs {
        octo_app: true,
        prefetch_on: true,
        ..inputs(Some("alice"), None)
    }
}

#[test]
fn a_copy_fetched_ahead_serves_rows_and_plays_alike() {
    let (_, held) = held_over(Fake {
        ready: Mutex::new(Some((
            on_disk("/prefetch/a.flac"),
            false,
            Some("WM8bTdBs-cw".into()),
        ))),
        ..Default::default()
    });
    let (row, play) = row_and_play(&held, &octo_ahead());
    assert!(
        matches!(&row, Held::File { path, ahead: true, .. } if path == "/prefetch/a.flac"),
        "{row:?}"
    );
    assert_eq!(row, play);
}

#[test]
fn a_copy_a_heart_took_serves_no_one_as_a_copy_fetched_ahead() {
    let (_, held) = held_over(Fake {
        ready: Mutex::new(Some((
            on_disk("/prefetch/a.flac"),
            true,
            Some("WM8bTdBs-cw".into()),
        ))),
        ..Default::default()
    });
    let (row, play) = row_and_play(&held, &octo_ahead());
    assert_eq!(row, Held::None);
    assert_eq!(row, play);
}

#[test]
fn a_copy_judged_against_another_video_is_not_served() {
    let (_, held) = held_over(Fake {
        ready: Mutex::new(Some((on_disk("/prefetch/a.flac"), false, Some("other".into())))),
        ..Default::default()
    });
    let (row, play) = row_and_play(&held, &octo_ahead());
    assert_eq!(row, Held::None);
    assert_eq!(row, play);
}

/// The copy is matched to the video the next play starts on, as the row's snapshot and the play's
/// binding name it; a song with no routing takes the copy whatever it was judged against.
#[test]
fn a_copy_serves_the_next_video_it_was_judged_against() {
    let (_, held) = held_over(Fake {
        ready: Mutex::new(Some((on_disk("/prefetch/a.flac"), false, Some("other".into())))),
        ..Default::default()
    });
    let next_is_other = ServeInputs {
        next_video: Some("other"),
        ..octo_ahead()
    };
    let (row, play) = row_and_play(&held, &next_is_other);
    assert!(matches!(&row, Held::File { ahead: true, .. }), "{row:?}");
    assert_eq!(row, play);
    let no_routing = ServeInputs {
        next_video: None,
        ..octo_ahead()
    };
    assert!(matches!(
        held.held_file_for(&no_routing, "soulseek", "song"),
        Held::File { ahead: true, .. }
    ));
}

/// A file's tag length is forgotten when the mapping index names its path, so the next row reads
/// it again; until then the row keeps the catalog's length.
#[tokio::test]
async fn a_tag_length_is_forgotten_when_the_mapping_names_its_path() {
    let fake = Fake::default();
    fake.kept.lock().insert(String::new(), on_disk("/music/a.flac"));
    let (_, held) = held_over(fake);
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("alice"), None)
    };
    held.lengths
        .known
        .lock()
        .insert(("/music/a.flac".to_string(), None), Some(301));
    let seconds = |held: &HeldFiles| match held.held_file_for(&lossless, "soulseek", "song") {
        Held::File { seconds, .. } => seconds,
        other => panic!("{other:?}"),
    };
    assert_eq!(seconds(&held), Some(301));
    held.forget_lengths(&["/music/other.flac".to_string()]);
    assert_eq!(seconds(&held), Some(301), "another path keeps it");
    // Every read permit taken: the row asks for no read and keeps the catalog's length.
    let taken = Arc::clone(&held.lengths.permits)
        .try_acquire_many_owned(TAG_READS_AT_ONCE as u32)
        .expect("the permits are free");
    held.forget_lengths(&["/music/a.flac".to_string()]);
    assert_eq!(seconds(&held), None);
    assert!(held.lengths.reading.lock().is_empty(), "no read past the cap");
    drop(taken);
}

/// A read running when its path is forgotten lands nothing; one that is not forgotten lands its
/// length and ends; either way the read is over.
#[test]
fn a_read_whose_path_was_forgotten_lands_nothing() {
    let (_, held) = held_over(Fake::default());
    let forgotten = ("/music/a.flac".to_string(), None);
    let other = ("/music/b.flac".to_string(), Some(9));
    held.lengths.reading.lock().insert(forgotten.clone(), false);
    held.lengths.reading.lock().insert(other.clone(), false);
    held.forget_lengths(&["/music/a.flac".to_string()]);
    assert_eq!(held.lengths.reading.lock().get(&forgotten), Some(&true));

    assert!(!land(&held.lengths, forgotten.clone(), Some(301)));
    assert!(
        held.lengths.known.lock().get(&forgotten).is_none(),
        "nothing kept"
    );
    assert!(land(&held.lengths, other.clone(), Some(240)));
    assert_eq!(held.lengths.known.lock().get(&other), Some(&Some(240)));
    assert!(held.lengths.reading.lock().is_empty(), "both reads are over");
}

/// A forget that comes after a read landed clears what it put.
#[test]
fn a_forget_after_a_landing_clears_its_length() {
    let (_, held) = held_over(Fake::default());
    let key = ("/music/a.flac".to_string(), None);
    held.lengths.reading.lock().insert(key.clone(), false);
    assert!(land(&held.lengths, key.clone(), Some(301)));
    held.forget_lengths(&["/music/a.flac".to_string()]);
    assert!(held.lengths.known.lock().get(&key).is_none());
}

#[test]
fn a_kept_version_on_the_disk_serves_rows_and_plays_alike() {
    let fake = Fake::default();
    fake.kept.lock().insert(String::new(), on_disk("/music/a.flac"));
    let (_, held) = held_over(fake);
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("alice"), None)
    };
    let (row, play) = row_and_play(&held, &lossless);
    assert!(
        matches!(&row, Held::File { path, ahead: false, .. } if path == "/music/a.flac"),
        "{row:?}"
    );
    assert_eq!(row, play);
}

#[test]
fn a_kept_version_gone_from_the_disk_is_forgotten_by_the_play_and_the_row_follows() {
    let fake = Fake::default();
    fake.kept.lock().insert(
        String::new(),
        FakeFile {
            path: "/music/gone.flac".into(),
            on_disk: false,
        },
    );
    let (fake, held) = held_over(fake);
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("alice"), None)
    };
    // The row reads the record; the play reads the disk, forgets the mapping and stamps the song.
    let play = held.held_file_for(
        &ServeInputs {
            check_disk: true,
            ..lossless.clone()
        },
        "soulseek",
        "song",
    );
    assert_eq!(play, Held::None);
    assert_eq!(*fake.stamped.lock(), ["song"]);
    let row = held.held_file_for(&lossless, "soulseek", "song");
    assert_eq!(row, play, "the row reads the mapping the play corrected");
}

#[test]
fn another_members_own_file_is_withheld_from_a_member() {
    let fake = Fake {
        withheld: true,
        ..Default::default()
    };
    fake.kept
        .lock()
        .insert(String::new(), on_disk("/members/sam/a.flac"));
    let (_, held) = held_over(fake);
    let member = FamilyCaller {
        managed: true,
        ..FamilyCaller::unmanaged("kid", false)
    };
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("kid"), Some(&member))
    };
    let (row, play) = row_and_play(&held, &lossless);
    assert_eq!(row, Held::Withheld);
    assert_eq!(row, play);
    // A withheld file counts as none: the next play is the lossless wait's, not a file.
    assert_eq!(serve_branch(&row, Some(&lossless), false), ServeBranch::Lossless);
}

#[test]
fn a_capped_caller_gets_the_library_copy_relayed_at_the_ceiling() {
    let mut indexed = HashMap::new();
    indexed.insert(
        "/music/a.flac".to_string(),
        IndexedFile {
            id: "lib1".into(),
            seconds: Some(526),
            size: Some(30_000_000),
        },
    );
    let fake = Fake {
        indexed,
        ceiling: Some(128),
        ..Default::default()
    };
    fake.kept.lock().insert(String::new(), on_disk("/music/a.flac"));
    let (_, held) = held_over(fake);
    let capped = FamilyCaller::unmanaged("pat", false);
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("pat"), Some(&capped))
    };
    let (row, play) = row_and_play(&held, &lossless);
    assert_eq!(
        row,
        Held::RelayedAtCeiling {
            format: "mp3".into(),
            seconds: Some(526),
            library_id: "lib1".into(),
        }
    );
    assert_eq!(row, play);
}

#[test]
fn a_capped_caller_whose_file_the_index_does_not_know_yet_is_withheld() {
    let fake = Fake {
        ceiling: Some(128),
        ..Default::default()
    };
    fake.kept.lock().insert(String::new(), on_disk("/music/new.flac"));
    let (_, held) = held_over(fake);
    let capped = FamilyCaller::unmanaged("pat", false);
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("pat"), Some(&capped))
    };
    let (row, play) = row_and_play(&held, &lossless);
    assert_eq!(row, Held::Withheld);
    assert_eq!(row, play);
}

fn raw() -> RoutingFacts {
    RoutingFacts {
        id: "song".into(),
        registered: true,
        artist: "Massive Attack".into(),
        title: "Teardrop".into(),
        pinned: Some("WM8bTdBs-cw".into()),
        video: Some("WM8bTdBs-cw".into()),
        seconds: Some(465),
        facts: StreamFacts {
            size: Some(7_441_000),
            itag: Some("140".into()),
            ext: Some("m4a".into()),
            track_gain: Some(-6.5),
            track_peak: Some(0.98),
            ..Default::default()
        },
        catalog: Some(526),
        changed_at: Some(Utc::now()),
        ..Default::default()
    }
}

fn loudness_wanted() -> FactsWanted {
    FactsWanted {
        size: false,
        seconds: false,
        loudness: true,
    }
}

fn file() -> Held {
    Held::File {
        path: "/music/a.flac".into(),
        seconds: Some(527),
        suffix: "flac".into(),
        size: Some(30_000_000),
        ahead: false,
    }
}

#[test]
fn a_held_file_serves_its_own_length_and_format() {
    let facts = served_row_facts(
        &raw(),
        loudness_wanted(),
        &file(),
        Some(&inputs(None, None)),
        None,
    );
    assert_eq!(facts.seconds, Some(527));
    assert_eq!(facts.declared.as_ref().map(|d| d.suffix.as_str()), Some("flac"));
    assert_eq!(facts.size, Some(30_000_000));
    assert_eq!(facts.gain, None);
    assert_eq!(
        facts.wanted,
        FactsWanted::default(),
        "nothing is wanted of a video that does not play"
    );

    let relayed = Held::RelayedAtCeiling {
        format: "mp3".into(),
        seconds: Some(527),
        library_id: "lib".into(),
    };
    let facts = served_row_facts(
        &raw(),
        loudness_wanted(),
        &relayed,
        Some(&inputs(None, None)),
        None,
    );
    assert_eq!(
        facts.declared.as_ref().map(|d| d.content_type.as_str()),
        Some("audio/mpeg")
    );
    assert_eq!(facts.size, None);
    // A file whose length is not known yet shows the catalog's until its tags are read.
    let unread = Held::File {
        path: "/music/a.flac".into(),
        seconds: None,
        suffix: "flac".into(),
        size: Some(30_000_000),
        ahead: false,
    };
    assert_eq!(
        served_row_facts(&raw(), FactsWanted::default(), &unread, None, None).seconds,
        Some(526)
    );
}

#[test]
fn the_table_takes_its_first_match() {
    let base = inputs(Some("alice"), None);
    assert_eq!(
        serve_branch(&Held::Withheld, Some(&base), false),
        ServeBranch::Video
    );
    let lossless = ServeInputs {
        lossless: true,
        ..base.clone()
    };
    assert_eq!(
        serve_branch(&Held::None, Some(&lossless), false),
        ServeBranch::Lossless
    );
    let octo = ServeInputs {
        octo_app: true,
        prefetch_on: true,
        ..lossless.clone()
    };
    assert_eq!(serve_branch(&Held::None, Some(&octo), false), ServeBranch::Video);
    let no_target = ServeInputs {
        play_target: false,
        ..lossless.clone()
    };
    assert_eq!(
        serve_branch(&Held::None, Some(&no_target), false),
        ServeBranch::Video
    );
    let bounded_wait = ServeInputs {
        lossless_timeout_zero: false,
        ..lossless.clone()
    };
    assert_eq!(
        serve_branch(&Held::None, Some(&bounded_wait), false),
        ServeBranch::StandIn
    );
    assert_eq!(
        serve_branch(&Held::None, Some(&lossless), true),
        ServeBranch::StandIn
    );
    assert_eq!(serve_branch(&file(), Some(&octo), false), ServeBranch::Held);
    assert_eq!(serve_branch(&Held::None, None, false), ServeBranch::Video);
}

#[test]
fn each_branch_declares_what_it_serves() {
    let lossless = ServeInputs {
        lossless: true,
        ..inputs(Some("alice"), None)
    };
    let file_wait = served_row_facts(&raw(), loudness_wanted(), &Held::None, Some(&lossless), None);
    assert_eq!(file_wait.seconds, Some(526));
    assert!(file_wait.lossless_declared);
    assert_eq!(file_wait.size, None);
    assert_eq!(file_wait.gain, None);

    let stand_in = served_row_facts(
        &raw(),
        loudness_wanted(),
        &Held::None,
        Some(&ServeInputs {
            lossless_timeout_zero: false,
            ..lossless.clone()
        }),
        None,
    );
    assert_eq!(stand_in.seconds, Some(465));
    assert_eq!(
        stand_in.declared.as_ref().map(|d| d.content_type.as_str()),
        Some("audio/flac")
    );
    assert_eq!(stand_in.size, None);
    assert_eq!(stand_in.gain, Some((-6.5, Some(0.98))));
    assert!(stand_in.wanted.loudness && !stand_in.wanted.size);

    let tempo_at = Utc::now() + chrono::TimeDelta::minutes(5);
    let video = served_row_facts(
        &raw(),
        loudness_wanted(),
        &Held::None,
        Some(&inputs(None, None)),
        Some((98, tempo_at)),
    );
    assert_eq!(video.seconds, Some(465));
    assert_eq!(video.declared.as_ref().map(|d| d.suffix.as_str()), Some("m4a"));
    assert_eq!(video.size, Some(7_441_000));
    assert_eq!(video.bpm, Some(98));
    assert_eq!(video.catalog, Some(526));
    assert_eq!(
        video.changed_at,
        Some(tempo_at),
        "the later of the served values and the tempo"
    );
}

#[test]
fn under_wait_for_lossless_a_video_with_no_known_format_is_declared_as_one_never_flac() {
    // An Octo app with getting songs ahead on plays the video even with the wait on.
    let octo = ServeInputs {
        lossless: true,
        octo_app: true,
        prefetch_on: true,
        ..inputs(Some("alice"), None)
    };
    let unknown = RoutingFacts {
        facts: StreamFacts::default(),
        ..raw()
    };
    let facts = served_row_facts(&unknown, FactsWanted::default(), &Held::None, Some(&octo), None);
    let declared = facts.declared.expect("a declaration");
    assert_eq!(declared.suffix, "m4a");
    assert_eq!(declared.bit_rate, Some(128));
    assert!(!facts.lossless_declared);
}

#[test]
fn the_tempo_is_asked_for_what_the_branch_serves() {
    assert_eq!(
        next_play(&file(), ServeBranch::Held, None),
        NextPlay::File {
            path: "/music/a.flac",
            size: Some(30_000_000),
        }
    );
    assert_eq!(
        next_play(&Held::None, ServeBranch::StandIn, Some("/prefetch/a.flac")),
        NextPlay::Video {
            judged_copy: Some("/prefetch/a.flac"),
        }
    );
    assert_eq!(
        next_play(&Held::None, ServeBranch::Lossless, None),
        NextPlay::Other
    );
}

/// A state over a temp config folder with the settings given.
fn state_with(change: impl FnOnce(&mut AppSettings)) -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let mut settings = AppSettings {
        subsonic: SubsonicSettings {
            auto_detect_download_path: false,
            ..Default::default()
        },
        ..Default::default()
    };
    change(&mut settings);
    let state = AppState::for_tests_with(
        settings,
        TestServices {
            config_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
    );
    (dir, (*state).clone())
}

#[test]
fn the_frozen_lossless_value_holds_after_a_live_toggle() {
    let (_dir, state) = state_with(|s| s.subsonic.wait_for_lossless_on_play = true);
    assert!(state.serve_lossless());
    assert!(state.held_files().lossless());
    let mut changed = state.settings.current().as_ref().clone();
    changed.subsonic.wait_for_lossless_on_play = false;
    state.settings.set(changed);
    assert!(
        state.serve_lossless(),
        "restart-required: the frozen value stands"
    );
    assert!(state.held_files().lossless());
}

/// The lossless wait does not depend on AcoustID: with it off and the wait at its default, a
/// caller whose plays keep a copy gets the lossless branch, in the inputs the request builder
/// makes from the app's own state.
///
/// Fails without the change because `serve_branch` answered `StandIn` while AcoustID was off.
#[test]
fn with_acoust_id_off_the_serve_table_picks_the_lossless_wait() {
    let (_dir, state) = state_with(|s| {
        s.subsonic.wait_for_lossless_on_play = true;
        s.soulseek.acoust_id_api_key = "off".into();
    });
    assert!(!state.acoust_id.is_on(), "AcoustID is off in this state");
    let context = crate::middleware::serve_context::ServeContext {
        user: Arc::new(std::sync::OnceLock::new()),
        client: "Symfonium".into(),
        user_agent: String::new(),
        octo_device: false,
        family: None,
        held: state.held_files(),
    };
    context.user.set("alice".to_string()).expect("set once");
    let ask = context.inputs(Some("WM8bTdBs-cw"));
    assert!(
        ask.lossless && ask.play_target && ask.lossless_timeout_zero,
        "{ask:?}"
    );
    assert_eq!(
        serve_branch(&Held::None, Some(&ask), false),
        ServeBranch::Lossless
    );
    assert_eq!(
        serve_branch(&Held::None, Some(&ask), true),
        ServeBranch::StandIn,
        "a song that cannot be proven still stands in"
    );
}

#[test]
fn over_the_apps_stores_nothing_held_gives_no_file() {
    let (_dir, state) = state_with(|s| {
        s.prefetch = PrefetchSettings {
            enabled: true,
            ..Default::default()
        };
    });
    let held = state.held_files();
    for octo in [false, true] {
        let ask = ServeInputs {
            octo_app: octo,
            prefetch_on: true,
            ..inputs(Some("alice"), None)
        };
        assert_eq!(held.held_file_for(&ask, "soulseek", "nothing-here"), Held::None);
    }
}

/// `HeldSources` backed by a real `LocalLibraryService` so tests exercise the actual `kept_version`
/// and `KeptFile::of_with` disk stats through `HeldFiles::candidate_blocking`.
struct LocalBackedSources {
    local: Arc<dyn ILocalLibraryService>,
}

impl HeldSources for LocalBackedSources {
    fn parse_song_id(&self, id: &str) -> (String, String) {
        ("soulseek".into(), id.into())
    }

    fn kept_version(
        &self,
        user: Option<&str>,
        provider: &str,
        id: &str,
        check_disk: bool,
    ) -> Option<KeptFile> {
        self.local.kept_version(user, provider, id, check_disk)
    }

    fn ready_copy(&self, _provider: &str, _id: &str, _check_disk: bool) -> Option<ReadyCopy> {
        None
    }

    fn may_keep_copies(&self, _user: &str, _caller: Option<&FamilyCaller>) -> bool {
        true
    }

    fn full_path(&self, path: &str) -> String {
        path.to_string()
    }

    fn indexed(&self, _full_path: &str) -> Option<IndexedFile> {
        None
    }

    fn allows(&self, _caller: &FamilyCaller, _song_id: Option<&str>, _full_path: &str) -> bool {
        true
    }

    fn ceiling(&self, _caller: &FamilyCaller) -> Option<u32> {
        None
    }

    fn ceiling_format(
        &self,
        _caller: &FamilyCaller,
        _client: GateClient,
        _library_id: &str,
        _path: &str,
    ) -> String {
        "flac".into()
    }

    fn play_target(&self, _user: Option<&str>) -> bool {
        true
    }

    fn stamp_ids(&self, _ids: &[String]) {}
}

struct HoldingStatOps {
    entered: tokio::sync::Notify,
    entered_count: std::sync::atomic::AtomicUsize,
    thread_names: Mutex<Vec<String>>,
    thread_ids: Mutex<Vec<std::thread::ThreadId>>,
    release: (std::sync::Mutex<bool>, std::sync::Condvar),
}

impl HoldingStatOps {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Notify::new(),
            entered_count: std::sync::atomic::AtomicUsize::new(0),
            thread_names: Mutex::new(Vec::new()),
            thread_ids: Mutex::new(Vec::new()),
            release: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
        })
    }

    async fn wait_entered(&self) {
        loop {
            let notified = self.entered.notified();
            if self.entered_count.load(std::sync::atomic::Ordering::Acquire) >= 1 {
                return;
            }
            notified.await;
        }
    }

    fn release(&self) {
        let (lock, cv) = &self.release;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        *released = true;
        cv.notify_all();
    }
}

impl crate::services::gate::FileOps for HoldingStatOps {
    fn stat_at(
        &self,
        path: crate::services::gate::OpPath<'_>,
    ) -> Result<crate::services::gate::FileStat, crate::services::gate::OpError> {
        let current = std::thread::current();
        self.thread_names
            .lock()
            .push(current.name().unwrap_or("").to_string());
        self.thread_ids.lock().push(current.id());
        self.entered_count
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.entered.notify_waiters();
        let (lock, cv) = &self.release;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*released {
            released = cv.wait(released).unwrap_or_else(|p| p.into_inner());
        }
        crate::services::gate::RealFileOps.stat_at(path)
    }
}

#[test]
fn candidate_blocking_stats_on_blocking_thread_and_times_out_at_placement_check() {
    use octo_core::models::domain::Song;
    use octo_core::settings::GateSettings;
    use octo_gate_ticket::TimerSeam;

    use crate::services::local::LocalLibraryService;
    use crate::services::local::local_library_service::MappingsSeams;
    use crate::services::subsonic::NavidromeIdentityService;

    // Single-worker current-thread runtime with named blocking threads so any sync stat on the
    // runtime thread would deadlock a second request on the same runtime.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_name("octo-blocking-pool")
        .build()
        .expect("single-worker runtime");

    rt.block_on(async {
        let worker_tid = std::thread::current().id();
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("kept.flac");
        std::fs::write(&file, b"audio bytes").expect("write audio");
        let file_str = file.to_string_lossy().into_owned();

        let store = SettingsStore::for_tests(AppSettings {
            gate: GateSettings {
                placement_check_ms: 5_000,
                ..GateSettings::default()
            },
            ..AppSettings::default()
        });
        store.set_raw("Library:DownloadPath", Some(&dir.path().to_string_lossy()));
        let settings = Arc::new(store);
        let http = crate::services::http_client_factory::default_client();
        let local = Arc::new(LocalLibraryService::new(
            Arc::clone(&settings),
            http.clone(),
            Arc::new(ExternalIdRegistry::in_memory()),
            NavidromeIdentityService::new(Arc::clone(&settings), http),
        ));
        local
            .register_downloaded_song(
                &Song {
                    id: "ext-soulseek-song-1".into(),
                    title: "Kept".into(),
                    artist: "Artist".into(),
                    external_provider: Some("soulseek".into()),
                    external_id: Some("song-1".into()),
                    ..Default::default()
                },
                &file_str,
            )
            .await
            .expect("registered");

        let ops = HoldingStatOps::new();
        local.set_seams(MappingsSeams {
            file_ops: Some(Arc::clone(&ops) as Arc<dyn crate::services::gate::FileOps>),
            ..Default::default()
        });

        let held = Arc::new(HeldFiles::new(HeldFilesParts {
            sources: Arc::new(LocalBackedSources {
                local: Arc::clone(&local) as Arc<dyn ILocalLibraryService>,
            }),
            settings: Arc::clone(&settings),
            lossless: true,
        }));

        let timer_seam = TimerSeam::new();
        let _timer_guard = timer_seam.install_on_thread();

        let local_set = tokio::task::LocalSet::new();
        let outcome = local_set
            .run_until(async {
                let held_stream = Arc::clone(&held);
                let stream_task = tokio::task::spawn_local(async move {
                    let ask = ServeInputs {
                        lossless: true,
                        check_disk: true,
                        ..inputs(Some("alice"), None)
                    };
                    held_stream.candidate_blocking(&ask, "soulseek", "song-1").await
                });

                ops.wait_entered().await;
                let armed = timer_seam.wait_armed("held-candidate").await;
                assert_eq!(armed.duration, std::time::Duration::from_millis(5_000));

                // The stat ran on a blocking pool thread, never the runtime worker thread.
                assert_eq!(ops.thread_names.lock().as_slice(), ["octo-blocking-pool"]);
                assert_ne!(ops.thread_ids.lock()[0], worker_tid);

                // A second request on the same single-worker runtime answers while the stat is held.
                let held_row = Arc::clone(&held);
                let second_request = tokio::task::spawn_local(async move {
                    let row_ask = ServeInputs {
                        lossless: true,
                        check_disk: false,
                        ..inputs(Some("alice"), None)
                    };
                    held_row.held_file_for(&row_ask, "soulseek", "song-1")
                });
                let row_answer = second_request.await.expect("second request answered");
                assert!(
                    matches!(row_answer, Held::File { ref path, .. } if path == &file_str),
                    "expected row answer while stream stat is held: {row_answer:?}"
                );

                // Firing PlacementCheckMs through the timer seam answers as no kept file.
                assert!(timer_seam.fire_label("held-candidate"));
                let candidate = stream_task.await.expect("stream task joined");
                assert_eq!(candidate, None);
                ops.release();
                candidate
            })
            .await;

        assert_eq!(outcome, None);
    });
}

#[tokio::test]
async fn loading_mappings_answer_none_without_waiting_in_held_files() {
    use crate::services::gate::Target;
    use crate::services::gate::test_kit::{ManualProbeSleeper, TestGate};
    use crate::services::local::{LoadState, LocalLibraryService};
    use crate::services::subsonic::NavidromeIdentityService;

    let music = tempfile::tempdir().expect("music temp dir");
    let pool = tempfile::tempdir().expect("pool temp dir");
    let sleeper = Arc::new(ManualProbeSleeper::new());
    let tg = TestGate::with_settings(
        music.path(),
        pool.path(),
        AppSettings::default(),
        Some(Arc::clone(&sleeper)),
    );
    tg.checker.set_wait(Target::MusicRoot, "Offline at start.", false);

    let http = crate::services::http_client_factory::default_client();
    let local = Arc::new(LocalLibraryService::with_music_folder(
        Arc::clone(&tg.settings),
        http.clone(),
        Arc::new(ExternalIdRegistry::in_memory()),
        NavidromeIdentityService::new(Arc::clone(&tg.settings), http),
        tg.music_folder.clone(),
    ));
    local.start_initial_load(tg.parts());
    sleeper.wait_next_sleep().await;
    assert_eq!(local.loaded().current(), LoadState::Loading);

    let held = Arc::new(HeldFiles::new(HeldFilesParts {
        sources: Arc::new(LocalBackedSources {
            local: Arc::clone(&local) as Arc<dyn ILocalLibraryService>,
        }),
        settings: Arc::clone(&tg.settings),
        lossless: true,
    }));

    let ask = ServeInputs {
        lossless: true,
        check_disk: true,
        ..inputs(Some("alice"), None)
    };
    assert_eq!(held.candidate(&ask, "soulseek", "any-song"), None);
    assert_eq!(held.candidate_blocking(&ask, "soulseek", "any-song").await, None);
}
