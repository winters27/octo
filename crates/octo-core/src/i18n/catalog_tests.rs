//! The catalog guards (PLAN §4.14 L10, §4.14b B11 and R1 to R3, §4.14f F7 and its Minors), over
//! both trees: the server's `crates/octo-core/i18n/` and the web pages' `wwwroot/i18n/`. Every
//! language has the same keys and the same placeholders per key as English, plurals have every
//! CLDR form of their language and nothing else, no value is empty or holds an em or en dash, and
//! no key sits in two surface files. Russian values also keep names in the nominative (a person
//! placeholder only at the start, after ": " or inside «», never before a past-tense verb), use
//! «» quotes only, write е for ё (R2, as the apps' catalog does), have one count that agrees with
//! a word, and have no Latin letters outside the brand list. The key-use scan reads every `key!("…")` in octo-core, octo and octo-subsonic:
//! each names a key in the server's English catalog, and every key there is named somewhere.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::catalog::{CatalogFile, parse};
use super::{brands, latin_left};

const SURFACES: [&str; 4] = ["shared", "family", "player", "admin"];
const LANGS: [&str; 2] = ["en", "ru"];
const PERSON: [&str; 5] = ["name", "approver", "owner", "ownerName", "username"];
const DASHES: [char; 2] = ['\u{2014}', '\u{2013}'];
const NOT_RUSSIAN_QUOTES: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
const NOT_PAST_TENSE: [&str; 2] = ["или", "ли"];

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{[a-zA-Z0-9_]+\}|%[0-9$]*[dsf]").expect("a pattern"));
static NAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{([a-zA-Z0-9_]+)\}").expect("a pattern"));
static KEY_SHAPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_]*(\.[a-z0-9_]+)+$").expect("a pattern"));
static KEY_USE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\bkey!\(\s*"([^"\\]*)"\s*\)"#).expect("a pattern"));

/// One catalog tree: its files by (surface, language), and what was wrong reading it.
struct Tree {
    files: BTreeMap<(String, String), CatalogFile>,
    problems: Vec<String>,
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the workspace root")
        .to_path_buf()
}

fn names_in(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Reads a tree: exactly the surface folders and `root_files` at its root, exactly `en.json`
/// and `ru.json` in each folder, each file in catalog shape.
fn read_tree(dir: &Path, root_files: &[&str]) -> Tree {
    let mut tree = Tree {
        files: BTreeMap::new(),
        problems: Vec::new(),
    };
    let expected: BTreeSet<String> = SURFACES
        .iter()
        .chain(root_files)
        .map(|name| (*name).to_string())
        .collect();
    let found = names_in(dir);
    if found != expected {
        tree.problems
            .push(format!("{} holds {found:?}, not {expected:?}", dir.display()));
    }
    for surface in SURFACES {
        let folder = dir.join(surface);
        let files = names_in(&folder);
        let wanted: BTreeSet<String> = LANGS.iter().map(|lang| format!("{lang}.json")).collect();
        if files != wanted {
            tree.problems
                .push(format!("{} holds {files:?}", folder.display()));
        }
        for lang in LANGS {
            let path = folder.join(format!("{lang}.json"));
            let raw = std::fs::read_to_string(&path).unwrap_or_default();
            match parse(&raw) {
                Ok(file) => {
                    tree.files.insert((surface.to_string(), lang.to_string()), file);
                }
                Err(e) => tree.problems.push(format!("{}: {e}", path.display())),
            }
        }
    }
    tree
}

fn placeholders(text: &str) -> Vec<String> {
    let mut found: Vec<String> = PLACEHOLDER
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect();
    found.sort();
    found
}

fn is_cyrillic(c: char) -> bool {
    ('\u{400}'..='\u{4ff}').contains(&c)
}

fn is_past_tense(word: &str) -> bool {
    let word = word.to_lowercase();
    !word.is_empty()
        && word.chars().all(is_cyrillic)
        && !NOT_PAST_TENSE.contains(&word.as_str())
        && ["л", "ла", "ло", "ли"].iter().any(|end| word.ends_with(end))
}

/// R1: a person placeholder sits at the start, right after ": " or inside «», and the word after
/// it is not a past-tense verb.
fn name_problems(value: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for person in PERSON {
        let token = format!("{{{person}}}");
        for (at, _) in value.match_indices(&token) {
            let before = &value[..at];
            let quoted = before
                .rfind('«')
                .is_some_and(|open| before.rfind('»').is_none_or(|close| close < open));
            if !(at == 0 || before.ends_with(": ") || quoted) {
                problems.push(format!("{token} is not at the start, after \": \" or inside «»"));
            }
            let next: String = value[at + token.len()..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_alphabetic())
                .collect();
            if is_past_tense(&next) {
                problems.push(format!("{token} is followed by the past-tense verb {next}"));
            }
        }
    }
    problems
}

/// R4: at most one count agrees with a word, and in a plural only `{count}` does. A placeholder
/// other than a person's, followed by a space and a Cyrillic word, is one that agrees.
fn count_problem(value: &str, plural: bool) -> Option<String> {
    let agreeing: Vec<&str> = NAMED
        .captures_iter(value)
        .filter_map(|found| {
            let name = found.get(1)?.as_str();
            let whole = found.get(0)?;
            let rest = &value[whole.end()..];
            let next = rest.trim_start_matches([' ', '\u{a0}']);
            let spaced = next.len() < rest.len();
            (!PERSON.contains(&name) && spaced && next.chars().next().is_some_and(is_cyrillic))
                .then_some(name)
        })
        .collect();
    let others = agreeing
        .iter()
        .filter(|name| !(plural && **name == "count"))
        .count();
    let allowed = usize::from(!plural);
    (others > allowed)
        .then(|| format!("counts {agreeing:?} each agree with a word; write all but one as «label: {{n}}»"))
}

/// The Russian rules for one value.
fn russian_problems(value: &str, plural: bool, brands: &[String]) -> Vec<String> {
    let mut problems = name_problems(value);
    if value.contains(NOT_RUSSIAN_QUOTES) {
        problems.push("quotes other than «»".to_string());
    }
    if value.contains(['ё', 'Ё']) {
        problems.push("ё (the catalogs write е, as the apps' do)".to_string());
    }
    if let Some(problem) = count_problem(value, plural) {
        problems.push(problem);
    }
    if let Some(word) = latin_left(value, brands) {
        problems.push(format!("the Latin word {word:?} (not in brands.json)"));
    }
    problems
}

/// The rules every value keeps, in every language.
fn value_problems(value: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if value.trim().is_empty() {
        problems.push("an empty value".to_string());
    }
    if value.contains(DASHES) {
        problems.push("an em or en dash".to_string());
    }
    problems
}

fn required_forms(lang: &str) -> BTreeSet<String> {
    let forms: &[&str] = if lang == "ru" {
        &["one", "few", "many", "other"]
    } else {
        &["one", "other"]
    };
    forms.iter().map(|form| (*form).to_string()).collect()
}

/// Every rule over one tree's files; each problem names its file and key.
fn catalog_problems(files: &BTreeMap<(String, String), CatalogFile>, brands: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut owner: BTreeMap<&str, &str> = BTreeMap::new();
    for surface in SURFACES {
        let Some(en) = files.get(&(surface.to_string(), "en".to_string())) else {
            problems.push(format!("{surface}/en.json is missing"));
            continue;
        };
        for key in en.strings.keys().chain(en.plurals.keys()) {
            if let Some(first) = owner.insert(key.as_str(), surface)
                && first != surface
            {
                problems.push(format!("{key} is in both {first} and {surface}"));
            }
            if !KEY_SHAPE.is_match(key) {
                problems.push(format!("{surface}: {key} is not a dotted lowercase key"));
            }
        }
        for key in en.strings.keys().filter(|key| en.plurals.contains_key(*key)) {
            problems.push(format!("{surface}: {key} is both a sentence and a plural"));
        }
        for lang in LANGS {
            let at = |key: &str| format!("{surface}/{lang}.json {key}");
            let Some(file) = files.get(&(surface.to_string(), lang.to_string())) else {
                problems.push(format!("{surface}/{lang}.json is missing"));
                continue;
            };
            let own: BTreeSet<&String> = file.strings.keys().collect();
            let english: BTreeSet<&String> = en.strings.keys().collect();
            if own != english {
                problems.push(format!(
                    "{surface}/{lang}.json sentences {own:?} are not English's {english:?}"
                ));
            }
            let own: BTreeSet<&String> = file.plurals.keys().collect();
            let english: BTreeSet<&String> = en.plurals.keys().collect();
            if own != english {
                problems.push(format!(
                    "{surface}/{lang}.json plurals {own:?} are not English's {english:?}"
                ));
            }
            for (key, value) in &file.strings {
                let mut found = value_problems(value);
                if let Some(english) = en.strings.get(key)
                    && placeholders(value) != placeholders(english)
                {
                    found.push(format!(
                        "placeholders {:?}, English has {:?}",
                        placeholders(value),
                        placeholders(english)
                    ));
                }
                if lang == "ru" {
                    found.extend(russian_problems(value, false, brands));
                }
                problems.extend(found.into_iter().map(|problem| format!("{}: {problem}", at(key))));
            }
            for (key, forms) in &file.plurals {
                let names: BTreeSet<String> = forms.keys().cloned().collect();
                if names != required_forms(lang) {
                    problems.push(format!(
                        "{}: forms {names:?}, not {:?}",
                        at(key),
                        required_forms(lang)
                    ));
                }
                let english = en.plurals.get(key).and_then(|forms| forms.get("other"));
                for (form, value) in forms {
                    let mut found = value_problems(value);
                    if let Some(english) = english
                        && placeholders(value) != placeholders(english)
                    {
                        found.push(format!(
                            "placeholders {:?}, English other has {:?}",
                            placeholders(value),
                            placeholders(english)
                        ));
                    }
                    if lang == "ru" {
                        found.extend(russian_problems(value, true, brands));
                    }
                    problems.extend(
                        found
                            .into_iter()
                            .map(|problem| format!("{}.{form}: {problem}", at(key))),
                    );
                }
            }
        }
    }
    problems
}

fn file(strings: &[(&str, &str)], plurals: &[(&str, &[(&str, &str)])]) -> CatalogFile {
    CatalogFile {
        strings: strings
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect(),
        plurals: plurals
            .iter()
            .map(|(key, forms)| {
                let forms = forms
                    .iter()
                    .map(|(form, value)| ((*form).to_string(), (*value).to_string()))
                    .collect();
                ((*key).to_string(), forms)
            })
            .collect(),
    }
}

/// A tree of empty files with `en` and `ru` put in `shared`.
fn tree_with(en: CatalogFile, ru: CatalogFile) -> BTreeMap<(String, String), CatalogFile> {
    let mut files = BTreeMap::new();
    for surface in SURFACES {
        for lang in LANGS {
            files.insert((surface.to_string(), lang.to_string()), CatalogFile::default());
        }
    }
    files.insert(("shared".to_string(), "en".to_string()), en);
    files.insert(("shared".to_string(), "ru".to_string()), ru);
    files
}

fn problems_of(en: CatalogFile, ru: CatalogFile) -> Vec<String> {
    catalog_problems(&tree_with(en, ru), &brands())
}

fn assert_finds(problems: &[String], needle: &str) {
    assert!(
        problems.iter().any(|problem| problem.contains(needle)),
        "no problem says {needle:?}: {problems:?}"
    );
}

#[test]
fn both_catalog_trees_keep_every_rule() {
    let root = workspace();
    let brands = brands();
    assert!(brands.len() >= 10, "{brands:?}");
    for (dir, root_files) in [
        (root.join("crates/octo-core/i18n"), &["brands.json"][..]),
        (root.join("wwwroot/i18n"), &["i18n.js"][..]),
    ] {
        let tree = read_tree(&dir, root_files);
        assert_eq!(tree.files.len(), 8, "{}", dir.display());
        let mut problems = tree.problems;
        problems.extend(catalog_problems(&tree.files, &brands));
        assert!(problems.is_empty(), "{}:\n{}", dir.display(), problems.join("\n"));
    }
}

#[test]
fn a_clean_pair_has_no_problem() {
    let en = file(
        &[("shared.a", "Ask {owner} to turn it on.")],
        &[("shared.b", &[("one", "{count} song"), ("other", "{count} songs")])],
    );
    let ru = file(
        &[("shared.a", "Попросите включить. Решает: {owner}.")],
        &[(
            "shared.b",
            &[
                ("one", "{count} трек"),
                ("few", "{count} трека"),
                ("many", "{count} треков"),
                ("other", "{count} трека"),
            ],
        )],
    );
    assert_eq!(problems_of(en, ru), Vec::<String>::new());
}

#[test]
fn missing_and_extra_keys_are_found() {
    let en = file(&[("shared.a", "A"), ("shared.b", "B")], &[]);
    let ru = file(&[("shared.a", "А"), ("shared.c", "В")], &[]);
    assert_finds(&problems_of(en, ru), "shared/ru.json sentences");
}

#[test]
fn a_changed_placeholder_is_found() {
    let en = file(&[("shared.a", "Hi {name}")], &[]);
    let ru = file(&[("shared.a", "{user}: привет")], &[]);
    assert_finds(
        &problems_of(en, ru),
        "placeholders [\"{user}\"], English has [\"{name}\"]",
    );
}

#[test]
fn an_incomplete_plural_and_an_extra_form_are_found() {
    let en = file(
        &[],
        &[(
            "shared.b",
            &[
                ("one", "{count} song"),
                ("other", "{count} songs"),
                ("few", "{count} x"),
            ],
        )],
    );
    let ru = file(
        &[],
        &[("shared.b", &[("one", "{count} трек"), ("other", "{count} трека")])],
    );
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/en.json shared.b: forms");
    assert_finds(&problems, "shared/ru.json shared.b: forms");
}

#[test]
fn an_empty_value_and_a_dash_are_found() {
    let en = file(&[("shared.a", " "), ("shared.b", "One \u{2014} two")], &[]);
    let ru = file(&[("shared.a", "А"), ("shared.b", "Раз \u{2013} два")], &[]);
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/en.json shared.a: an empty value");
    assert_finds(&problems, "shared/en.json shared.b: an em or en dash");
    assert_finds(&problems, "shared/ru.json shared.b: an em or en dash");
}

#[test]
fn a_name_out_of_place_or_before_a_past_tense_verb_is_found() {
    let en = file(
        &[
            ("shared.a", "A {name}"),
            ("shared.b", "{name} left"),
            ("shared.c", "C {name}"),
            ("shared.d", "D {approver}, {approver}"),
        ],
        &[],
    );
    let ru = file(
        &[
            ("shared.a", "Удалить {name} из семьи?"),
            ("shared.b", "{name} ушла из семьи"),
            ("shared.c", "Удалить из семьи: {name}?"),
            (
                "shared.d",
                "Открыт плейлист «{approver} и друзья» или {approver} или нет",
            ),
        ],
        &[],
    );
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/ru.json shared.a: {name} is not at the start");
    assert_finds(
        &problems,
        "shared/ru.json shared.b: {name} is followed by the past-tense verb ушла",
    );
    assert!(
        !problems.iter().any(|problem| problem.contains("shared.c")),
        "{problems:?}"
    );
    let d: Vec<&String> = problems
        .iter()
        .filter(|problem| problem.contains("shared.d"))
        .collect();
    assert_eq!(
        d.len(),
        1,
        "inside «» is fine, after «или» is not, and «или» is no verb: {d:?}"
    );
}

#[test]
fn straight_or_english_quotes_in_russian_are_found() {
    let en = file(&[("shared.a", "Tap \"Save\""), ("shared.b", "Tap “Save”")], &[]);
    let ru = file(
        &[
            ("shared.a", "Нажмите \"Сохранить\""),
            ("shared.b", "Нажмите „Сохранить“"),
        ],
        &[],
    );
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/ru.json shared.a: quotes other than «»");
    assert_finds(&problems, "shared/ru.json shared.b: quotes other than «»");
}

#[test]
fn the_letter_yo_in_russian_is_found() {
    let en = file(&[("shared.a", "All of it"), ("shared.b", "Kids")], &[]);
    let ru = file(&[("shared.a", "Всё"), ("shared.b", "Детский аккаунт")], &[]);
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/ru.json shared.a: ё");
    assert!(
        !problems.iter().any(|problem| problem.contains("shared.b")),
        "{problems:?}"
    );
}

#[test]
fn two_counts_that_both_agree_are_found_and_the_label_form_passes() {
    let en = file(
        &[
            ("shared.a", "{songs} songs in {lists} lists"),
            ("shared.b", "{songs} songs, lists: {lists}"),
        ],
        &[(
            "shared.c",
            &[
                ("one", "{count} song in {lists} lists"),
                ("other", "{count} songs in {lists} lists"),
            ],
        )],
    );
    let ru = file(
        &[
            ("shared.a", "{songs} треков в {lists} плейлистах"),
            ("shared.b", "{songs} треков. Плейлистов: {lists}"),
        ],
        &[(
            "shared.c",
            &[
                ("one", "{count} трек из {lists} плейлистов"),
                ("few", "{count} трека. Плейлистов: {lists}"),
                ("many", "{count} треков. Плейлистов: {lists}"),
                ("other", "{count} трека. Плейлистов: {lists}"),
            ],
        )],
    );
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/ru.json shared.a: counts");
    assert_finds(&problems, "shared/ru.json shared.c.one: counts");
    assert!(
        !problems.iter().any(|problem| problem.contains("shared.b")),
        "{problems:?}"
    );
    assert!(
        !problems.iter().any(|problem| problem.contains("shared.c.many")),
        "{problems:?}"
    );
}

#[test]
fn latin_words_in_russian_outside_the_brands_are_found() {
    let en = file(&[("shared.a", "Open Spotify"), ("shared.b", "Press Export")], &[]);
    let ru = file(
        &[("shared.a", "Откройте Spotify"), ("shared.b", "Нажмите Export")],
        &[],
    );
    let problems = problems_of(en, ru);
    assert_finds(&problems, "shared/ru.json shared.b: the Latin word \"Export\"");
    assert!(
        !problems.iter().any(|problem| problem.contains("shared.a")),
        "{problems:?}"
    );
}

#[test]
fn a_key_in_two_surfaces_a_bad_key_and_a_sentence_that_is_also_a_plural_are_found() {
    let mut files = tree_with(
        file(
            &[("shared.a", "A"), ("Shared.B", "B"), ("shared.c", "C")],
            &[("shared.c", &[("one", "c"), ("other", "cs")])],
        ),
        file(
            &[("shared.a", "А"), ("Shared.B", "Б"), ("shared.c", "В")],
            &[(
                "shared.c",
                &[("one", "в"), ("few", "в"), ("many", "в"), ("other", "в")],
            )],
        ),
    );
    files.insert(
        ("family".to_string(), "en".to_string()),
        file(&[("shared.a", "A")], &[]),
    );
    files.insert(
        ("family".to_string(), "ru".to_string()),
        file(&[("shared.a", "А")], &[]),
    );
    let problems = catalog_problems(&files, &brands());
    assert_finds(&problems, "shared.a is in both shared and family");
    assert_finds(&problems, "shared: Shared.B is not a dotted lowercase key");
    assert_finds(&problems, "shared: shared.c is both a sentence and a plural");
}

#[test]
fn a_tree_with_a_stray_file_or_language_is_found() {
    let dir = tempfile::tempdir().expect("a folder");
    for surface in SURFACES {
        std::fs::create_dir(dir.path().join(surface)).expect("a surface");
        for lang in LANGS {
            std::fs::write(
                dir.path().join(surface).join(format!("{lang}.json")),
                r#"{"strings":{},"plurals":{}}"#,
            )
            .expect("a file");
        }
    }
    assert!(read_tree(dir.path(), &[]).problems.is_empty());
    std::fs::write(
        dir.path().join("shared").join("de.json"),
        r#"{"strings":{},"plurals":{}}"#,
    )
    .expect("a file");
    std::fs::write(dir.path().join("notes.txt"), "x").expect("a file");
    std::fs::write(dir.path().join("admin").join("ru.json"), r#"{"strings":{}}"#).expect("a file");
    let problems = read_tree(dir.path(), &[]).problems;
    assert_finds(&problems, "notes.txt");
    assert_finds(&problems, "de.json");
    assert_finds(&problems, "ru.json: missing field");
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The keys named by `key!("…")` in `text`, comment lines left out.
fn keys_used(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| {
            KEY_USE
                .captures_iter(line)
                .filter_map(|found| found.get(1))
                .map(|m| m.as_str().to_string())
        })
        .collect()
}

#[test]
fn the_key_scan_reads_key_macros_and_skips_comments() {
    let text = "let a = key!(\"shared.x\");\n// key!(\"shared.no\")\n/// key!(\"shared.doc\")\nlet b = crate::key!( \"shared.y\" ); my_key!(\"shared.z\")";
    assert_eq!(keys_used(text), ["shared.x", "shared.y"]);
}

#[test]
fn every_key_in_code_is_in_the_english_catalog_and_every_english_key_is_used() {
    let root = workspace();
    let mut files = Vec::new();
    for krate in ["octo-core", "octo", "octo-subsonic"] {
        rust_files(&root.join("crates").join(krate).join("src"), &mut files);
    }
    assert!(files.len() >= 1000, "found only {} Rust files", files.len());
    let mint = concat!("Key::from", "_literal(");
    let may_mint = [
        Path::new("crates/octo-core/src/i18n/mod.rs"),
        Path::new("crates/octo-core/src/i18n/tests.rs"),
    ];
    let mut used: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut problems = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let rel = path.strip_prefix(&root).unwrap_or(path);
        if text.contains(mint) && !may_mint.contains(&rel) {
            problems.push(format!("{} makes a Key without key!", rel.display()));
        }
        for key in keys_used(&text) {
            used.entry(key).or_default().push(rel.display().to_string());
        }
    }
    let tree = read_tree(&root.join("crates/octo-core/i18n"), &["brands.json"]);
    let english: BTreeSet<String> = SURFACES
        .iter()
        .filter_map(|surface| tree.files.get(&((*surface).to_string(), "en".to_string())))
        .flat_map(|file| file.strings.keys().chain(file.plurals.keys()).cloned())
        .collect();
    for (key, places) in &used {
        if !english.contains(key) {
            problems.push(format!(
                "{key} (used in {places:?}) is not in the English catalog"
            ));
        }
    }
    for key in &english {
        if !used.contains_key(key) {
            problems.push(format!("{key} is in the English catalog but no code names it"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
