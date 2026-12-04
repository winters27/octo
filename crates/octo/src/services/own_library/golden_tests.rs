use std::collections::{BTreeMap, BTreeSet};

use octo_library::LibPath;
use octo_library::rules::{NavidromeVersion, PurgeMissing};
use rusqlite::OptionalExtension;
use serde::Deserialize;
use serde_json::{Value, json};

use super::mem_fs::MemFs;
use super::scanner::{AcceptMode, PassOutcome, PassRequest, WindowMark};
use super::test_kit::{Kit, KitOptions, Root, song};

const GOLDEN: &str = include_str!("testdata/navidrome_matcher_golden.json");
const ANCHOR: &str = "_anchor/anchor.mp3";

#[derive(Deserialize)]
struct Golden {
    versions: Vec<String>,
    scenarios: Vec<Scenario>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    setup_libs: Vec<Value>,
    steps: Vec<Value>,
    expected: BTreeMap<String, Vec<Expected>>,
    #[serde(default)]
    order_dependent: bool,
}

#[derive(Deserialize)]
struct Expected {
    step: usize,
    branches: Vec<String>,
    keys: BTreeMap<String, KeyExpect>,
}

#[derive(Clone, Debug, Deserialize)]
struct KeyExpect {
    relation: String,
    old_id_row: Option<String>,
    pid_changed: Option<bool>,
    album_id_changed: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Whole,
    Watcher,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KeyRow {
    id: String,
    pid: String,
    album_id: Option<String>,
}

fn text<'a>(step: &'a Value, field: &str) -> &'a str {
    step[field]
        .as_str()
        .unwrap_or_else(|| panic!("{field} in {step}"))
}

fn root_of(name: Option<&str>) -> usize {
    match name {
        Some("music2") => 1,
        _ => 0,
    }
}

/// The scripted body of a `create` step: only what makes the file's bytes, so two creates of the
/// same tone and tags are the same size, as Navidrome's recordings were.
fn body_of(step: &Value) -> String {
    json!({
        "fmt": step["fmt"],
        "freq": step["freq"],
        "dur": step["dur"],
        "tags": step["tags"],
        "notags": step["notags"].as_bool().unwrap_or(false),
    })
    .to_string()
}

fn purge_of(env: &BTreeMap<String, String>) -> PurgeMissing {
    match env.get("ND_SCANNER_PURGEMISSING").map(String::as_str) {
        Some("always") => PurgeMissing::Always,
        Some("full") => PurgeMissing::Full,
        _ => PurgeMissing::Never,
    }
}

struct Replay {
    kit: Kit,
    second: Option<Root>,
    mode: Mode,
    /// Each key's root and path now.
    keys: BTreeMap<String, (usize, String)>,
    /// Each key's body, for the groups of identical files.
    bodies: BTreeMap<String, String>,
    /// Every file path on each root.
    files: [BTreeSet<String>; 2],
    /// Files moved out of the library: path to (root, body, time).
    stash: BTreeMap<String, (usize, String, i64)>,
    /// Paths changed since each root's last scan.
    touched: [BTreeSet<String>; 2],
    /// Each key's row after the last scan that found one.
    before: BTreeMap<String, KeyRow>,
    scanned: bool,
}

impl Replay {
    async fn new(version: NavidromeVersion, scenario: &Scenario, mode: Mode) -> Replay {
        let mut options = KitOptions {
            version: Some(version),
            ..KitOptions::default()
        };
        options.settings.purge_missing = purge_of(&scenario.env);
        let kit = Kit::with(options).await;
        kit.fs.put(ANCHOR, &song("Anchor", "Anchor", "Anchor", 1));
        let second = if scenario.setup_libs.is_empty() {
            None
        } else {
            let root = kit.second_root("Second", 2).await;
            root.fs
                .put(ANCHOR, &song("Anchor Two", "Anchor Two", "Anchor", 1));
            Some(root)
        };
        Replay {
            kit,
            second,
            mode,
            keys: BTreeMap::new(),
            bodies: BTreeMap::new(),
            files: Default::default(),
            stash: BTreeMap::new(),
            touched: Default::default(),
            before: BTreeMap::new(),
            scanned: false,
        }
    }

    fn fs(&self, root: usize) -> &MemFs {
        match root {
            0 => &self.kit.fs,
            _ => &self.second.as_ref().expect("the scenario sets up music2").fs,
        }
    }

    fn lib(&self, root: usize) -> i64 {
        match root {
            0 => self.kit.lib,
            _ => self.second.as_ref().expect("the scenario sets up music2").lib,
        }
    }

    fn roots(&self) -> usize {
        if self.second.is_some() { 2 } else { 1 }
    }

    fn touch(&mut self, root: usize, path: &str) {
        self.touched[root].insert(path.to_owned());
    }

    /// Moves `from` (a file or a folder) on `from_root` to `to` on `to_root`, with its keys.
    fn mv(&mut self, from_root: usize, from: &str, to_root: usize, to: &str) {
        let prefix = format!("{from}/");
        let moved: Vec<String> = self.files[from_root]
            .iter()
            .filter(|path| *path == from || path.starts_with(&prefix))
            .cloned()
            .collect();
        assert!(!moved.is_empty(), "nothing at {from}");
        let renamed = |path: &str| format!("{to}{}", &path[from.len()..]);
        if from_root == to_root {
            self.fs(from_root).rename(from, to);
        } else {
            for path in &moved {
                let body = self.fs(from_root).body_of(path);
                let mtime = self.fs(from_root).stat_of(path).mtime_ns;
                self.fs(to_root).write(&renamed(path), &body, mtime);
            }
            self.fs(from_root).remove(from);
        }
        for path in &moved {
            self.files[from_root].remove(path);
            self.files[to_root].insert(renamed(path));
        }
        for place in self.keys.values_mut() {
            if place.0 == from_root && (place.1 == from || place.1.starts_with(&prefix)) {
                *place = (to_root, renamed(&place.1));
            }
        }
        self.touch(from_root, from);
        self.touch(to_root, to);
    }

    async fn step(&mut self, step: &Value) -> Option<Vec<String>> {
        match text(step, "op") {
            "create" => {
                let root = root_of(step["root"].as_str());
                let path = text(step, "path").to_owned();
                let key = text(step, "key").to_owned();
                let body = body_of(step);
                self.fs(root).put(&path, &body);
                self.files[root].insert(path.clone());
                self.keys.insert(key.clone(), (root, path.clone()));
                self.bodies.insert(key, body);
                self.touch(root, &path);
            }
            "mv" => {
                let from_root = root_of(step["root"].as_str());
                let to_root = step["to_root"]
                    .as_str()
                    .map_or(from_root, |name| root_of(Some(name)));
                self.mv(from_root, text(step, "from"), to_root, text(step, "to"));
            }
            "rm" => {
                let root = root_of(step["root"].as_str());
                let path = text(step, "path").to_owned();
                self.fs(root).remove(&path);
                self.files[root].remove(&path);
                self.touch(root, &path);
            }
            "copy" => {
                let root = root_of(step["root"].as_str());
                let to = text(step, "to").to_owned();
                self.fs(root).copy(text(step, "from"), &to);
                self.files[root].insert(to.clone());
                self.touch(root, &to);
            }
            "stash" => {
                let root = root_of(step["root"].as_str());
                let path = text(step, "path").to_owned();
                let body = self.fs(root).body_of(&path);
                let mtime = self.fs(root).stat_of(&path).mtime_ns;
                self.fs(root).remove(&path);
                self.files[root].remove(&path);
                self.stash.insert(path.clone(), (root, body, mtime));
                self.touch(root, &path);
            }
            "unstash" => {
                let path = text(step, "path").to_owned();
                let (root, body, mtime) = self.stash.remove(&path).expect("stashed first");
                self.fs(root).write(&path, &body, mtime);
                self.files[root].insert(path.clone());
                self.touch(root, &path);
            }
            "sleep" => {
                let seconds = step["s"].as_f64().unwrap_or(1.0);
                self.kit.advance((seconds * 1000.0).round() as u64);
            }
            // Stars play no part in the matcher, so these steps change nothing here.
            "star_song" | "star_album" => {}
            "scan" => return Some(self.scan(step["full"].as_bool().unwrap_or(false)).await),
            other => panic!("an op the replay does not know: {other}"),
        }
        None
    }

    async fn run(&self, root: usize, request: PassRequest) -> PassOutcome {
        let outcome = match root {
            0 => self.kit.pass(request).await,
            _ => {
                let second = self.second.as_ref().expect("the scenario sets up music2");
                second.pass(&self.kit.clock, request).await
            }
        };
        outcome.expect("the pass ends")
    }

    /// One scan: a pass on each root in library order. Returns the branches, sorted.
    async fn scan(&mut self, full: bool) -> Vec<String> {
        let mut branches = Vec::new();
        for root in 0..self.roots() {
            let request = if self.mode == Mode::Watcher && self.scanned && !full {
                let targets: BTreeSet<LibPath> = self.touched[root]
                    .iter()
                    .map(|path| LibPath::from_text(path).parent().unwrap_or_else(LibPath::root))
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                PassRequest::Watcher {
                    targets,
                    window: WindowMark::Closes,
                }
            } else {
                PassRequest::Whole {
                    full,
                    accept: AcceptMode::No,
                }
            };
            let outcome = self.run(root, request).await;
            branches.extend(outcome.branches.iter().map(|b| b.golden_name().to_owned()));
            self.touched[root].clear();
        }
        self.scanned = true;
        branches.sort();
        branches
    }

    async fn key_row(&self, key: &str) -> Option<KeyRow> {
        let (root, path) = self.keys.get(key)?;
        let lib = self.lib(*root);
        let path = path.as_bytes().to_vec();
        self.kit
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT s.id, s.track_pid, a.id FROM song s LEFT JOIN album a ON a.ak = s.album_fk
                     WHERE s.lib = ?1 AND s.rel_path = ?2",
                    rusqlite::params![lib, path],
                    |row| {
                        Ok(KeyRow {
                            id: row.get(0)?,
                            pid: row.get(1)?,
                            album_id: row.get(2)?,
                        })
                    },
                )
                .optional()
            })
            .await
            .expect("the key's row reads")
    }

    /// What became of an id: `present`, `missing` or `absent` (no row has it; an alias is absent,
    /// as Navidrome deletes the row).
    async fn fate(&self, id: &str) -> &'static str {
        let id = id.to_owned();
        let present: Option<bool> = self
            .kit
            .store
            .read(move |conn| {
                conn.query_row(
                    "SELECT rel_path IS NOT NULL FROM song WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()
            })
            .await
            .expect("the id reads");
        match present {
            Some(true) => "present",
            Some(false) => "missing",
            None => "absent",
        }
    }

    /// Keys whose files are byte-identical to another key's (Navidrome's order decided between them).
    fn duplicate_groups(&self) -> Vec<BTreeSet<String>> {
        let mut by_body: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for (key, body) in &self.bodies {
            by_body.entry(body.as_str()).or_default().insert(key.clone());
        }
        by_body.into_values().filter(|keys| keys.len() > 1).collect()
    }

    async fn check(
        &self,
        scenario: &Scenario,
        expected: &Expected,
        branches: &[String],
        failures: &mut Vec<String>,
    ) {
        let tag = format!("{} step {}", scenario.name, expected.step);
        let mut want_branches = expected.branches.clone();
        want_branches.sort();
        if branches != want_branches.as_slice() {
            failures.push(format!(
                "{tag}: branches {branches:?}, recorded {want_branches:?}"
            ));
        }
        let groups = if scenario.order_dependent {
            self.duplicate_groups()
        } else {
            Vec::new()
        };
        let in_group = |key: &str| groups.iter().any(|group| group.contains(key));
        let mut now: BTreeMap<String, Option<KeyRow>> = BTreeMap::new();
        for key in expected.keys.keys() {
            now.insert(key.clone(), self.key_row(key).await);
        }
        for (key, want) in &expected.keys {
            let before = self.before.get(key);
            let current = &now[key];
            let relation = match (before, current) {
                (None, _) => "new",
                (Some(_), None) => "none",
                (Some(old), Some(row)) if old.id == row.id => "same",
                (Some(_), Some(_)) => "different",
            };
            let kept = |r: &str| r == "same" || r == "different";
            let relation_ok = if in_group(key) {
                kept(relation) == kept(&want.relation) || relation == want.relation
            } else {
                relation == want.relation
            };
            if !relation_ok {
                failures.push(format!(
                    "{tag} {key}: relation {relation}, recorded {}",
                    want.relation
                ));
            }
            if let (Some(want_fate), Some(old)) = (&want.old_id_row, before)
                && !in_group(key)
            {
                let fate = self.fate(&old.id).await;
                if fate != want_fate.as_str() {
                    failures.push(format!("{tag} {key}: old id {fate}, recorded {want_fate}"));
                }
            }
            if let (Some(old), Some(row)) = (before, current) {
                if let Some(want_pid) = want.pid_changed
                    && (old.pid != row.pid) != want_pid
                {
                    failures.push(format!(
                        "{tag} {key}: pid changed {}, recorded {want_pid}",
                        old.pid != row.pid
                    ));
                }
                if let Some(want_album) = want.album_id_changed
                    && (old.album_id != row.album_id) != want_album
                {
                    failures.push(format!(
                        "{tag} {key}: album id changed {}, recorded {want_album}",
                        old.album_id != row.album_id
                    ));
                }
            }
        }
        // Among identical files only the set of ids is recorded.
        for group in &groups {
            // Which identical file's old id survived is Navidrome's order; only the fates as a set
            // are recorded.
            let mut fates = Vec::new();
            let mut want_fates = Vec::new();
            for key in group {
                if let (Some(want), Some(old)) = (expected.keys.get(key), self.before.get(key))
                    && let Some(want_fate) = &want.old_id_row
                {
                    want_fates.push(want_fate.as_str());
                    fates.push(self.fate(&old.id).await);
                }
            }
            fates.sort_unstable();
            want_fates.sort_unstable();
            if fates != want_fates {
                failures.push(format!(
                    "{tag}: the identical files {group:?} left old ids {fates:?}, recorded {want_fates:?}"
                ));
            }
            let all_kept = group.iter().all(|key| {
                expected
                    .keys
                    .get(key)
                    .is_some_and(|want| want.relation == "same" || want.relation == "different")
            });
            if !all_kept {
                continue;
            }
            let had: BTreeSet<&str> = group
                .iter()
                .filter_map(|key| self.before.get(key))
                .map(|r| r.id.as_str())
                .collect();
            let has: BTreeSet<&str> = group
                .iter()
                .filter_map(|key| now.get(key).and_then(Option::as_ref))
                .map(|r| r.id.as_str())
                .collect();
            if had != has {
                failures.push(format!(
                    "{tag}: the identical files {group:?} hold {has:?}, had {had:?}"
                ));
            }
        }
    }

    async fn remember(&mut self) {
        let keys: Vec<String> = self.keys.keys().cloned().collect();
        for key in keys {
            if let Some(row) = self.key_row(&key).await {
                self.before.insert(key, row);
            }
        }
    }
}

/// Scenarios the watcher replay leaves to the whole replay, with the reason: a full scan is a
/// whole pass by definition, and `PurgeMissing` deletes on scans the watcher does not run.
fn whole_only(scenario: &Scenario) -> bool {
    !scenario.env.is_empty()
        || scenario
            .steps
            .iter()
            .any(|step| step["op"] == "scan" && step["full"].as_bool().unwrap_or(false))
}

async fn replay_all(mode: Mode) {
    let golden: Golden = serde_json::from_str(GOLDEN).expect("the golden file parses");
    assert_eq!(golden.scenarios.len(), 69, "every recorded scenario is here");
    let mut failures = Vec::new();
    let mut checked = 0;
    for version_text in &golden.versions {
        let version = NavidromeVersion::parse(version_text).expect("a version");
        for scenario in &golden.scenarios {
            if mode == Mode::Watcher && whole_only(scenario) {
                continue;
            }
            let expected = scenario
                .expected
                .get(version_text)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let mut replay = Replay::new(version, scenario, mode).await;
            for (index, step) in scenario.steps.iter().enumerate() {
                if let Some(branches) = replay.step(step).await {
                    for want in expected.iter().filter(|want| want.step == index) {
                        replay.check(scenario, want, &branches, &mut failures).await;
                        checked += 1;
                    }
                    replay.remember().await;
                }
            }
            replay.kit.close().await;
        }
    }
    assert!(checked > 0);
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[tokio::test]
async fn every_recorded_navidrome_scan_keeps_the_same_ids_through_whole_passes() {
    replay_all(Mode::Whole).await;
}

#[tokio::test]
async fn every_recorded_navidrome_scan_keeps_the_same_ids_through_watcher_passes() {
    replay_all(Mode::Watcher).await;
}

#[tokio::test]
async fn a_cross_library_move_keeps_its_id_through_crosslib() {
    let golden: Golden = serde_json::from_str(GOLDEN).expect("the golden file parses");
    let scenario = golden
        .scenarios
        .iter()
        .find(|s| s.name == "s11g-cross-library-move-nombz")
        .expect("the recorded scenario");
    let mut replay = Replay::new(NavidromeVersion::new(0, 65, 0), scenario, Mode::Whole).await;
    let mut last = Vec::new();
    for step in &scenario.steps {
        if let Some(branches) = replay.step(step).await {
            if replay.before.is_empty() {
                replay.remember().await;
            }
            last = branches;
        }
    }
    assert!(last.iter().any(|b| b == "CROSSLIB"), "branches {last:?}");
    for (key, old) in replay.before.clone() {
        let now = replay.key_row(&key).await.expect("the key has a row");
        assert_eq!(now.id, old.id, "{key} kept its id");
        assert_eq!(replay.keys[&key].0, 1, "{key} is on music2");
    }
    replay.kit.close().await;
}
