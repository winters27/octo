use std::collections::{BTreeMap, BTreeSet};

use octo_library::LibPath;
use octo_library::matcher::{MatchKey, MatchRow};
use octo_library::model::{Model, PassResult, SeenFile};

use super::mem_fs::InodeMode;
use super::scanner::PassOutcome;
use super::test_kit::{Kit, KitOptions};

const SEEDS: u64 = 500;
const STEPS: usize = 20;

const TITLES: [&str; 6] = ["Alpha", "Beta", "Gamma", "Delta", "Echo", "Foxtrot"];
const ALBUMS: [&str; 3] = ["North", "South", "West"];
const ARTISTS: [&str; 2] = ["Ana", "Ben"];

/// SplitMix64: one fixed sequence per seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("fits")
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

struct Run {
    kit: Kit,
    model: Model,
    rng: Rng,
    /// Every file on the root.
    files: BTreeSet<String>,
    next_name: u32,
    /// Model id to the library's id.
    ids: BTreeMap<u64, String>,
    seed: u64,
}

impl Run {
    fn body(&mut self) -> String {
        let title = *self.rng.pick(&TITLES);
        let album = *self.rng.pick(&ALBUMS);
        let artist = *self.rng.pick(&ARTISTS);
        let track = self.rng.below(3) + 1;
        format!("title={title};album={album};artist={artist};track={track}")
    }

    fn new_path(&mut self) -> String {
        self.next_name += 1;
        let folder = self.rng.below(5);
        format!("D{folder}/f{}.flac", self.next_name)
    }

    fn any_file(&mut self) -> Option<String> {
        let files: Vec<String> = self.files.iter().cloned().collect();
        (!files.is_empty()).then(|| self.rng.pick(&files).clone())
    }

    /// One outside change; returns its name for the failure message.
    fn change(&mut self) -> String {
        match self.rng.below(7) {
            0 | 1 => {
                let path = self.new_path();
                let body = self.body();
                self.kit.fs.put(&path, &body);
                self.files.insert(path.clone());
                format!("create {path}")
            }
            2 => {
                let Some(from) = self.any_file() else {
                    return "nothing".to_owned();
                };
                let name = LibPath::from_text(&from).file_name().to_vec();
                let to = format!("D{}/{}", self.rng.below(5) + 5, String::from_utf8_lossy(&name));
                if self.files.contains(&to) {
                    return "nothing".to_owned();
                }
                self.kit.fs.rename(&from, &to);
                self.files.remove(&from);
                self.files.insert(to.clone());
                format!("move {from} to {to}")
            }
            3 => {
                let Some(path) = self.any_file() else {
                    return "nothing".to_owned();
                };
                self.kit.fs.remove(&path);
                self.files.remove(&path);
                format!("delete {path}")
            }
            4 => {
                let Some(path) = self.any_file() else {
                    return "nothing".to_owned();
                };
                let body = self.body();
                self.kit.fs.put(&path, &body);
                format!("rewrite {path}")
            }
            5 => {
                let Some(from) = self.any_file() else {
                    return "nothing".to_owned();
                };
                let to = self.new_path();
                self.kit.fs.copy(&from, &to);
                self.files.insert(to.clone());
                format!("copy {from} to {to}")
            }
            _ => {
                let folder = format!("D{}", self.rng.below(10));
                let prefix = format!("{folder}/");
                let moved: Vec<String> = self
                    .files
                    .iter()
                    .filter(|p| p.starts_with(&prefix))
                    .cloned()
                    .collect();
                if moved.is_empty() {
                    return "nothing".to_owned();
                }
                self.next_name += 1;
                let to = format!("R{}", self.next_name);
                self.kit.fs.rename(&folder, &to);
                for path in moved {
                    self.files.remove(&path);
                    self.files.insert(format!("{to}{}", &path[folder.len()..]));
                }
                format!("rename folder {folder} to {to}")
            }
        }
    }

    /// The files as the model sees them: read through the library's own reader.
    async fn seen(&self) -> Vec<SeenFile> {
        let mut seen = Vec::new();
        for path in &self.files {
            let read = self.kit.read_file(path).await;
            let size = i64::try_from(read.stat.size).expect("fits");
            seen.push(SeenFile {
                path: read.path.clone(),
                size,
                mtime_ns: read.stat.mtime_ns,
                row: MatchRow::new(MatchKey::File(0), 1, read.path.clone(), &read.facts, size, 0),
            });
        }
        seen
    }

    fn fail(&self, step: usize, what: &str, detail: String) -> ! {
        panic!("seed {} step {step} ({what}): {detail}", self.seed);
    }

    /// The library and the model hold the same ids at the same paths, the same missing ids and
    /// the same aliases, through one id map that never changes once set.
    async fn compare(&mut self, step: usize, what: &str) {
        let real = self.kit.songs().await;
        let real_present: BTreeMap<String, String> = real
            .iter()
            .filter_map(|(p, id)| p.clone().map(|p| (p, id.clone())))
            .collect();
        let real_missing: BTreeSet<String> = real
            .iter()
            .filter(|(p, _)| p.is_none())
            .map(|(_, id)| id.clone())
            .collect();
        let mut model_present = BTreeMap::new();
        let mut model_missing = BTreeSet::new();
        for row in self.model.rows.values() {
            match &row.path {
                Some(path) => {
                    model_present.insert(path.display().into_owned(), row.id);
                }
                None => {
                    model_missing.insert(row.id);
                }
            }
        }
        let real_paths: BTreeSet<&String> = real_present.keys().collect();
        let model_paths: BTreeSet<&String> = model_present.keys().collect();
        if real_paths != model_paths {
            self.fail(
                step,
                what,
                format!("present paths {real_paths:?}, model {model_paths:?}"),
            );
        }
        for (path, model_id) in &model_present {
            let real_id = &real_present[path];
            match self.ids.get(model_id) {
                Some(known) if known != real_id => self.fail(
                    step,
                    what,
                    format!("{path}: id {real_id}, the model's id {model_id} was {known}"),
                ),
                Some(_) => {}
                None => {
                    if self.ids.values().any(|id| id == real_id) {
                        self.fail(
                            step,
                            what,
                            format!("{path}: id {real_id} already stands for another model id"),
                        );
                    }
                    self.ids.insert(*model_id, real_id.clone());
                }
            }
        }
        let mapped_missing: BTreeSet<String> = model_missing
            .iter()
            .map(|id| {
                self.ids
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| format!("unmapped {id}"))
            })
            .collect();
        if mapped_missing != real_missing {
            self.fail(
                step,
                what,
                format!("missing {real_missing:?}, model {mapped_missing:?}"),
            );
        }
        for (alias, key) in self.model.aliases.clone() {
            let (Some(alias_id), Some(row)) = (self.ids.get(&alias).cloned(), self.model.rows.get(&key))
            else {
                continue;
            };
            let holder = self.ids.get(&row.id).cloned();
            let resolved = self.kit.resolve(&alias_id).await.map(|(id, _)| id);
            if resolved != holder {
                self.fail(
                    step,
                    what,
                    format!("alias {alias_id} names {resolved:?}, model {holder:?}"),
                );
            }
        }
    }

    fn compare_outcome(&self, step: usize, what: &str, real: &PassOutcome, model: &PassResult) {
        let pairs = [
            ("proven", real.end.proven.to_string(), model.proven.to_string()),
            ("held", real.held.to_string(), model.held.to_string()),
            ("marked", real.marked.to_string(), model.marked.len().to_string()),
            (
                "unfinished",
                real.unfinished.to_string(),
                model.unfinished.to_string(),
            ),
        ];
        for (name, got, want) in pairs {
            if got != want {
                self.fail(step, what, format!("{name} {got}, model {want}"));
            }
        }
    }

    async fn whole_pass(&mut self, step: usize, what: &str) {
        let seen = self.seen().await;
        let real = self.kit.whole_pass().await;
        let model = self.model.whole_pass(&seen);
        self.compare_outcome(step, what, &real, &model);
        self.compare(step, what).await;
    }
}

async fn run_seed(seed: u64) {
    let kit = Kit::with(KitOptions {
        inodes: InodeMode::PathHash,
        ..KitOptions::default()
    })
    .await;
    let mut run = Run {
        kit,
        model: Model::new(),
        rng: Rng(seed),
        files: BTreeSet::new(),
        next_name: 0,
        ids: BTreeMap::new(),
        seed,
    };
    for _ in 0..8 {
        run.change();
    }
    run.whole_pass(0, "first pass").await;
    for step in 1..=STEPS {
        match run.rng.below(10) {
            // A bare mount point holding an unknown file and a twin at a known path with another
            // size: one pass over it, then the share is back. No row whose file is on the real
            // tree is marked missing.
            0 => {
                let twin = run.files.iter().next().cloned();
                let real_tree = run.files.clone();
                run.kit.fs.take_tree();
                let mut bare = vec![format!("Bare/u{step}.flac")];
                run.kit
                    .fs
                    .put(&bare[0], "title=Unknown;album=Bare;artist=Nobody;track=1");
                if let Some(twin) = twin {
                    run.kit.fs.put(
                        &twin,
                        "title=A twin with a much longer title;album=Bare;artist=Nobody;track=2",
                    );
                    bare.push(twin);
                }
                run.files = bare.into_iter().collect();
                let seen = run.seen().await;
                let real = run.kit.whole_pass().await;
                let model = run.model.whole_pass(&seen);
                if real.marked != 0 {
                    run.fail(
                        step,
                        "bare mount",
                        format!("{} rows marked on a bare mount", real.marked),
                    );
                }
                run.compare_outcome(step, "bare mount", &real, &model);
                run.compare(step, "bare mount").await;
                run.files = real_tree;
                run.kit.fs.put_tree();
                run.whole_pass(step, "share back").await;
            }
            // A restart after the reads committed, then the pass resumes.
            1 => {
                let what = run.change();
                let seen = run.seen().await;
                run.kit.whole_pass_stopped_after_reads().await;
                run.model.stopped_pass(&seen);
                run.compare(step, &format!("{what}, stopped")).await;
                run.whole_pass(step, &format!("{what}, resumed")).await;
            }
            _ => {
                let changes = run.rng.below(3) + 1;
                let what: Vec<String> = (0..changes).map(|_| run.change()).collect();
                run.whole_pass(step, &what.join("; ")).await;
            }
        }
    }
    run.kit.close().await;
}

#[tokio::test]
async fn the_library_keeps_the_reference_models_ids_over_seeded_runs() {
    for seed in 1..=SEEDS {
        run_seed(seed).await;
    }
}

#[tokio::test]
async fn the_model_comparison_catches_an_id_swap() {
    // The comparison itself: a library whose ids are swapped behind the model fails it.
    let result = tokio::spawn(async {
        let kit = Kit::with(KitOptions {
            inodes: InodeMode::PathHash,
            ..KitOptions::default()
        })
        .await;
        kit.fs.put("D0/a.flac", "title=A;album=X;artist=Y;track=1");
        kit.fs.put("D0/b.flac", "title=B;album=X;artist=Y;track=2");
        let mut run = Run {
            kit,
            model: Model::new(),
            rng: Rng(0),
            files: ["D0/a.flac".to_owned(), "D0/b.flac".to_owned()].into_iter().collect(),
            next_name: 0,
            ids: BTreeMap::new(),
            seed: 0,
        };
        run.whole_pass(0, "first pass").await;
        run.kit
            .store
            .write(|ctx| {
                ctx.execute_batch(
                    "UPDATE song SET rel_path = CAST('tmp' AS BLOB) WHERE rel_path = CAST('D0/a.flac' AS BLOB);
                     UPDATE song SET rel_path = CAST('D0/a.flac' AS BLOB) WHERE rel_path = CAST('D0/b.flac' AS BLOB);
                     UPDATE song SET rel_path = CAST('D0/b.flac' AS BLOB) WHERE rel_path = CAST('tmp' AS BLOB);",
                )
                .map_err(octo_store::StoreError::Sql)
            })
            .await
            .expect("the swap writes");
        run.compare(1, "swapped").await;
    })
    .await;
    assert!(result.is_err(), "the swap is caught");
}
