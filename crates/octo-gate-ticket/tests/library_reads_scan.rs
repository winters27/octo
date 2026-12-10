//! Every read of a library song file in the `octo` crate takes the file's shared lock, so a tag
//! write in place never overlaps it. Each read form below must stand in a place allowed to take
//! the lock itself, or inside the arguments of a call that holds it while they run. Anything else
//! fails with its file, function and form.
//!
//! Each file is parsed with `syn`. The walk leaves out every `#[cfg(test)]` item, field, variant,
//! statement, expression, match arm and impl or trait item, as if they were removed from the
//! tree, and matches the read forms on what remains: calls by their path, method calls by their
//! name, and macro bodies as expressions where they parse, by their tokens where they do not.
//! Comments and string contents are not code to `syn`, so they never match.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{
    Arm, Attribute, Expr, ExprCall, ExprMethodCall, Field, FieldValue, ImplItem, ImplItemFn, Item, ItemFn,
    ItemImpl, ItemMod, ItemTrait, ItemUse, Lit, Local, Macro, Meta, StmtMacro, Token, TraitItem, TraitItemFn,
    Type, UseTree, Variant,
};

/// Calls that hold the file's shared lock while their arguments run.
const LOCK_CALLS: &[&str] = &["with_file_lock", "with_header_lock", "while_child_reads"];

/// How a read form shows in the code.
enum Shape {
    /// A call whose path ends with one of these segment lists: `["TagFile", "open"]` matches
    /// `octo_media::tags::TagFile::open(..)`, never `MyTagFile::open(..)`.
    Call(&'static [&'static [&'static str]]),
    /// `Command::new` with this program, a string literal, as its first argument.
    Spawn(&'static str),
    /// A method call of this name with at least one argument: `.fingerprint(path, ..)`, never a
    /// key's `.fingerprint()`.
    Method(&'static str),
    /// Any path or import that names this type.
    Name(&'static str),
    /// Any path that goes through this type to an item of it, such as `ReaderStream::new`.
    Through(&'static str),
}

/// A place a form may stand without a lock-taking call around it: a file under `octo/src`, the
/// function in it (`Type::method`, a free `function`, or `*` for the whole file), and why.
type Allowed = (&'static str, &'static str, &'static str);

/// One read form of a song file's bytes.
struct Form {
    label: &'static str,
    shape: Shape,
    allowed: &'static [Allowed],
}

const LIBRARY_READ: Allowed = ("services/gate/library_read.rs", "*", "the locked read helpers");
const COVER: Allowed = (
    "services/library_server/cover.rs",
    "*",
    "embedded art is read inside with_header_lock",
);
const CONVERTED_COPIES: Allowed = (
    "services/prefetch/converted_copies.rs",
    "*",
    "lofty and ffprobe run under the shared side, a copy build holds it for the child's life, the encoder list opens no file",
);
const COMPANIONS: &str = "a song's companion files (covers and lyrics), never the song";
const LIDARR_HOLD: &str =
    "a file Lidarr just imported, moved into Octo's hold before Octo files it; no tag write targets it there";
const PREFETCHED: &str = "a prefetched copy, kept outside the music folder";
const PRINTER: &str = "prints through file_printer(), a Printer whose AudioFingerprinter impl holds the file";

const FORMS: &[Form] = &[
    Form {
        label: "TagFile::open(",
        shape: Shape::Call(&[&["TagFile", "open"]]),
        allowed: &[LIBRARY_READ, COVER],
    },
    Form {
        label: "TagFile::open_handle(",
        shape: Shape::Call(&[&["TagFile", "open_handle"]]),
        allowed: &[
            LIBRARY_READ,
            (
                "services/gate/tag_commit.rs",
                "*",
                "the tag writer reads under its own exclusive side",
            ),
            (
                "services/manage/copies.rs",
                "format_and_size",
                "the copy check holds the pool file and the copy with hold_paths for the whole compare",
            ),
        ],
    },
    Form {
        label: "KeptIdentityTags::read(",
        shape: Shape::Call(&[&["KeptIdentityTags", "read"]]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "KeptIdentityTags::read_handle(",
        shape: Shape::Call(&[&["KeptIdentityTags", "read_handle"]]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "extras::read_facts(",
        shape: Shape::Call(&[&["tag_writer_extras", "read_facts"], &["extras", "read_facts"]]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "extras::read_album(",
        shape: Shape::Call(&[&["tag_writer_extras", "read_album"], &["extras", "read_album"]]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "extras::read_identity(",
        shape: Shape::Call(&[
            &["tag_writer_extras", "read_identity"],
            &["extras", "read_identity"],
        ]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "tags::read_lyrics(",
        shape: Shape::Call(&[&["tags", "read_lyrics"]]),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "TagWriterExtras",
        shape: Shape::Name("TagWriterExtras"),
        allowed: &[LIBRARY_READ],
    },
    Form {
        label: "lofty::read_from_path(",
        shape: Shape::Call(&[&["lofty", "read_from_path"]]),
        allowed: &[CONVERTED_COPIES],
    },
    Form {
        label: "lofty::read_from(",
        shape: Shape::Call(&[&["lofty", "read_from"]]),
        allowed: &[],
    },
    Form {
        label: "Probe::open(",
        shape: Shape::Call(&[&["Probe", "open"]]),
        allowed: &[(
            "services/library/library_action_quarantine.rs",
            "*",
            "reads a trashed file, which no tag write touches in place",
        )],
    },
    Form {
        label: "Probe::new(",
        shape: Shape::Call(&[&["Probe", "new"]]),
        allowed: &[COVER],
    },
    Form {
        label: "Command::new(\"ffmpeg\")",
        shape: Shape::Spawn("ffmpeg"),
        allowed: &[
            (
                "services/library_server/transcode.rs",
                "*",
                "a transcode holds the shared side for the child's life",
            ),
            CONVERTED_COPIES,
            (
                "services/fingerprint/heard_master_check.rs",
                "*",
                "run_measured holds both files until every decode has ended",
            ),
            (
                "services/soulseek/you_tube_audio.rs",
                "*",
                "encodes a download before it reaches the library",
            ),
            (
                "services/prefetch/preview_copies.rs",
                "*",
                "builds a copy in Octo's data folder",
            ),
            (
                "services/soulseek/soulseek_gate.rs",
                "*",
                "remuxes a fetched video's audio before it reaches the library",
            ),
            (
                "services/last_fm/last_fm_radio_audio_transcoder.rs",
                "*",
                "encodes the radio spool",
            ),
        ],
    },
    Form {
        label: "Command::new(\"ffprobe\")",
        shape: Shape::Spawn("ffprobe"),
        allowed: &[CONVERTED_COPIES],
    },
    Form {
        label: "Command::new(\"fpcalc\")",
        shape: Shape::Spawn("fpcalc"),
        allowed: &[],
    },
    Form {
        label: ".raw_fingerprint(",
        shape: Shape::Method("raw_fingerprint"),
        allowed: &[],
    },
    Form {
        label: ".fingerprint_at_speed(",
        shape: Shape::Method("fingerprint_at_speed"),
        allowed: &[],
    },
    Form {
        label: "AudioFingerprinter::fingerprint(",
        shape: Shape::Call(&[&["AudioFingerprinter", "fingerprint"]]),
        allowed: &[],
    },
    Form {
        label: ".fingerprint(",
        shape: Shape::Method("fingerprint"),
        allowed: &[
            (
                "services/fingerprint/download_verification_heart.rs",
                "*",
                "runs through the Printer, whose AudioFingerprinter impl holds the file",
            ),
            (
                "services/fingerprint/download_verification_service.rs",
                "DownloadVerificationService::identify",
                PRINTER,
            ),
            ("services/soulseek/soulseek_gate.rs", "*", PRINTER),
        ],
    },
    Form {
        label: ".measure(",
        shape: Shape::Method("measure"),
        allowed: &[],
    },
    Form {
        label: ".analyze(",
        shape: Shape::Method("analyze"),
        allowed: &[
            (
                "services/fingerprint/download_verification_service.rs",
                "DownloadVerificationService::check_lossless",
                "runs only on download candidates, before they reach the library",
            ),
            (
                "services/sonic/sonic_analysis_worker.rs",
                "*",
                "asks the sonic service over HTTP; it reads the file itself",
            ),
        ],
    },
    Form {
        label: "ReaderStream::",
        shape: Shape::Through("ReaderStream"),
        allowed: &[
            (
                "controllers/subsonic/internet_radio.rs",
                "*",
                "the radio pipe; its songs come through counted direct streams",
            ),
            (
                "controllers/subsonic/media.rs",
                "*",
                "serve_handle serves a complete converted copy the copy store holds",
            ),
            (
                "services/library_server/media.rs",
                "*",
                "guarded_range counts the stream and locks the tag bytes",
            ),
            (
                "services/library_server/transcode.rs",
                "*",
                "ffmpeg's output under the transcode's hold",
            ),
        ],
    },
    Form {
        label: "gated_fs::copy(",
        shape: Shape::Call(&[&["gated_fs", "copy"]]),
        allowed: &[
            (
                "services/common/base_download_service/placement.rs",
                "copy_new_with_pass",
                "the cross-device fallback for the files written beside a placed song (lyrics), never the song",
            ),
            (
                "services/common/base_download_service/placement.rs",
                "copy_into_place_gated",
                "copies a download into the library; the source is not a library file",
            ),
            (
                "services/common/heart_keep_anyway.rs",
                "HeartAcquisitionCoordinator::copies_for_unlocked",
                "copies a hold's files, which are not library files",
            ),
            (
                "services/family/pool.rs",
                "copy_file_with_pass",
                "its one caller holds the source's lock; the copy_file_with_pass( form checks that call",
            ),
            (
                "services/lidarr/lidarr_heart_acquisition_service.rs",
                "Inner::move_into_dir_gated",
                LIDARR_HOLD,
            ),
            (
                "services/lidarr/lidarr_hold_folder.rs",
                "Inner::move_new_into_hold_gated",
                LIDARR_HOLD,
            ),
            (
                "services/soulseek/soulseek_download_service.rs",
                "rename_or_copy_remove_with_pass",
                "the cross-device fallback for download files moving between download and hold folders",
            ),
            (
                "services/prefetch/store.rs",
                "PrefetchStore::take_with_pass",
                PREFETCHED,
            ),
            ("services/prefetch/store.rs", "move_file_with_pass", PREFETCHED),
        ],
    },
    Form {
        label: "gated_fs::copy_atomic(",
        shape: Shape::Call(&[&["gated_fs", "copy_atomic"]]),
        allowed: &[
            (
                "services/family/pool.rs",
                "carry_companions_with_pass",
                COMPANIONS,
            ),
            (
                "services/family/pool.rs",
                "copy_with_companions_with_pass",
                COMPANIONS,
            ),
            (
                "services/family/pool.rs",
                "PoolMove::move_in_pool_with_pass",
                "a folder's covers",
            ),
            (
                "services/library/tidy/worker.rs",
                "copy_cover",
                "a folder's cover",
            ),
        ],
    },
    Form {
        label: "copy_file_with_pass(",
        shape: Shape::Call(&[&["copy_file_with_pass"]]),
        allowed: &[],
    },
];

/// Imports that bring a read in under a bare name: a module path the import goes through, and
/// the names it may not import from there (`*` for a glob).
const USE_FORMS: &[(&str, &[&str])] = &[
    (
        "octo_media::tags",
        &["read_lyrics", "read_facts", "read_album", "read_identity", "*"],
    ),
    ("lofty", &["read_from_path", "read_from"]),
    ("gated_fs", &["copy", "copy_atomic", "*"]),
];

/// Same list as `gated_ops_scan.rs`: files that are test-only by name.
fn is_test_only_file(rel: &str) -> bool {
    let file_name = Path::new(rel).file_name().and_then(|s| s.to_str()).unwrap_or(rel);
    file_name.ends_with("_tests.rs")
        || file_name == "tests.rs"
        || file_name == "test_support.rs"
        || file_name.ends_with("_test_support.rs")
        || file_name == "test_fakes.rs"
        || file_name == "test_app.rs"
        || file_name == "test_kit.rs"
        || file_name == "service_kit.rs"
        || file_name == "test_audio.rs"
        || file_name == "race_rig.rs"
        || file_name == "fake_lidarr.rs"
        || file_name == "known_fake.rs"
        || file_name == "octo_fixture.rs"
        || file_name == "test_fixture.rs"
        || file_name == "test_lib.rs"
        || rel.contains("/route_tests/")
        || rel.ends_with("lint_canary.rs")
}

/// Whether `attrs` hold a `cfg` that is on only under test.
fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|predicate| on_only_in_tests(&predicate))
    })
}

/// `test`; `all(..)` with a part that is on only under test; `any(..)` whose parts all are.
fn on_only_in_tests(predicate: &Meta) -> bool {
    match predicate {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let Ok(parts) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
                return false;
            };
            if list.path.is_ident("all") {
                parts.iter().any(on_only_in_tests)
            } else if list.path.is_ident("any") {
                !parts.is_empty() && parts.iter().all(on_only_in_tests)
            } else {
                false
            }
        }
        Meta::NameValue(_) => false,
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(item) => &item.attrs,
        Item::Enum(item) => &item.attrs,
        Item::ExternCrate(item) => &item.attrs,
        Item::Fn(item) => &item.attrs,
        Item::ForeignMod(item) => &item.attrs,
        Item::Impl(item) => &item.attrs,
        Item::Macro(item) => &item.attrs,
        Item::Mod(item) => &item.attrs,
        Item::Static(item) => &item.attrs,
        Item::Struct(item) => &item.attrs,
        Item::Trait(item) => &item.attrs,
        Item::TraitAlias(item) => &item.attrs,
        Item::Type(item) => &item.attrs,
        Item::Union(item) => &item.attrs,
        Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(item) => &item.attrs,
        ImplItem::Fn(item) => &item.attrs,
        ImplItem::Type(item) => &item.attrs,
        ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
    match item {
        TraitItem::Const(item) => &item.attrs,
        TraitItem::Fn(item) => &item.attrs,
        TraitItem::Type(item) => &item.attrs,
        TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Array(expr) => &expr.attrs,
        Expr::Assign(expr) => &expr.attrs,
        Expr::Async(expr) => &expr.attrs,
        Expr::Await(expr) => &expr.attrs,
        Expr::Binary(expr) => &expr.attrs,
        Expr::Block(expr) => &expr.attrs,
        Expr::Break(expr) => &expr.attrs,
        Expr::Call(expr) => &expr.attrs,
        Expr::Cast(expr) => &expr.attrs,
        Expr::Closure(expr) => &expr.attrs,
        Expr::Const(expr) => &expr.attrs,
        Expr::Continue(expr) => &expr.attrs,
        Expr::Field(expr) => &expr.attrs,
        Expr::ForLoop(expr) => &expr.attrs,
        Expr::Group(expr) => &expr.attrs,
        Expr::If(expr) => &expr.attrs,
        Expr::Index(expr) => &expr.attrs,
        Expr::Infer(expr) => &expr.attrs,
        Expr::Let(expr) => &expr.attrs,
        Expr::Lit(expr) => &expr.attrs,
        Expr::Loop(expr) => &expr.attrs,
        Expr::Macro(expr) => &expr.attrs,
        Expr::Match(expr) => &expr.attrs,
        Expr::MethodCall(expr) => &expr.attrs,
        Expr::Paren(expr) => &expr.attrs,
        Expr::Path(expr) => &expr.attrs,
        Expr::Range(expr) => &expr.attrs,
        Expr::Reference(expr) => &expr.attrs,
        Expr::Repeat(expr) => &expr.attrs,
        Expr::Return(expr) => &expr.attrs,
        Expr::Struct(expr) => &expr.attrs,
        Expr::Try(expr) => &expr.attrs,
        Expr::TryBlock(expr) => &expr.attrs,
        Expr::Tuple(expr) => &expr.attrs,
        Expr::Unary(expr) => &expr.attrs,
        Expr::Unsafe(expr) => &expr.attrs,
        Expr::While(expr) => &expr.attrs,
        Expr::Yield(expr) => &expr.attrs,
        _ => &[],
    }
}

/// The type an impl block is for, by its last path segment, as `gated_ops_scan.rs` names it.
fn type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(path) => path.path.segments.last().map(|segment| segment.ident.to_string()),
        _ => None,
    }
}

/// The file a `#[path = ".."]` attribute names.
fn path_attr(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find_map(|attr| match &attr.meta {
        Meta::NameValue(pair) if pair.path.is_ident("path") => match &pair.value {
            Expr::Lit(literal) => match &literal.lit {
                Lit::Str(text) => Some(text.value()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    })
}

/// A call's first argument when it is a string literal.
fn first_text(call: &ExprCall) -> Option<String> {
    match call.args.first()? {
        Expr::Lit(literal) => match &literal.lit {
            Lit::Str(text) => Some(text.value()),
            _ => None,
        },
        _ => None,
    }
}

fn ends_with(segments: &[String], tail: &[&str]) -> bool {
    segments.len() >= tail.len()
        && segments[segments.len() - tail.len()..]
            .iter()
            .map(String::as_str)
            .eq(tail.iter().copied())
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// `tokens` as `TokenStream` prints them, with the spaces between tokens taken out except between
/// two words: `TagFile :: open (p)` reads `TagFile::open(p)`, and `return x` stays two words.
fn squeeze(tokens: &str) -> String {
    let mut out = String::with_capacity(tokens.len());
    let mut spaced = false;
    for ch in tokens.chars() {
        if ch.is_whitespace() {
            spaced = true;
            continue;
        }
        if spaced && is_word_char(ch) && out.chars().next_back().is_some_and(is_word_char) {
            out.push(' ');
        }
        spaced = false;
        out.push(ch);
    }
    out
}

/// Whether `needle` stands in `text` with no word character right before it, and, when `whole`
/// is set, none right after it.
fn has_word(text: &str, needle: &str, whole: bool) -> bool {
    text.match_indices(needle).any(|(at, _)| {
        let before = text[..at].chars().next_back().is_none_or(|ch| !is_word_char(ch));
        let after = !whole
            || text[at + needle.len()..]
                .chars()
                .next()
                .is_none_or(|ch| !is_word_char(ch));
        before && after
    })
}

/// Whether `text` calls a method `name` with at least one argument.
fn has_method_call(text: &str, name: &str) -> bool {
    let needle = format!(".{name}(");
    text.match_indices(needle.as_str()).any(|(at, _)| {
        text[at + needle.len()..]
            .chars()
            .next()
            .is_some_and(|ch| ch != ')')
    })
}

/// One read form found in a file.
#[derive(Debug)]
struct Found {
    /// The form's index in `FORMS`; `None` for an import of a bare read name.
    form: Option<usize>,
    label: String,
    /// The function it stands in: `Type::method`, `function`, or `<top-level>`.
    scope: String,
    /// Inside the arguments of a lock-taking call.
    in_lock_call: bool,
}

/// An out-of-line module declared under `#[cfg(test)]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TestMod {
    /// The inline modules around the declaration, outermost first.
    inline: Vec<String>,
    name: String,
    /// The file its `#[path = ".."]` names, if it has one.
    path: Option<String>,
}

/// Walks one file's syntax tree, leaving out what only tests compile.
#[derive(Default)]
struct Scanner {
    scope: Vec<String>,
    inline: Vec<String>,
    lock_depth: usize,
    found: Vec<Found>,
    test_mods: Vec<TestMod>,
}

impl Scanner {
    fn scope_name(&self) -> String {
        if self.scope.is_empty() {
            "<top-level>".to_string()
        } else {
            self.scope.join("::")
        }
    }

    fn record(&mut self, form: usize) {
        self.found.push(Found {
            form: Some(form),
            label: FORMS[form].label.to_string(),
            scope: self.scope_name(),
            in_lock_call: self.lock_depth > 0,
        });
    }

    /// Records every form whose shape `hit` accepts.
    fn record_where(&mut self, hit: impl Fn(&Shape) -> bool) {
        for (index, form) in FORMS.iter().enumerate() {
            if hit(&form.shape) {
                self.record(index);
            }
        }
    }

    fn import(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
        match tree {
            UseTree::Path(step) => {
                prefix.push(step.ident.to_string());
                self.import(&step.tree, prefix);
                prefix.pop();
            }
            UseTree::Name(leaf) => self.imported(prefix, &leaf.ident.to_string()),
            UseTree::Rename(leaf) => self.imported(prefix, &leaf.ident.to_string()),
            UseTree::Glob(_) => self.imported(prefix, "*"),
            UseTree::Group(group) => {
                for item in &group.items {
                    self.import(item, prefix);
                }
            }
        }
    }

    fn imported(&mut self, prefix: &[String], name: &str) {
        self.record_where(|shape| matches!(shape, Shape::Name(named) if *named == name));
        for (module, names) in USE_FORMS {
            let segments: Vec<&str> = module.split("::").collect();
            let under = prefix
                .windows(segments.len())
                .any(|window| window.iter().map(String::as_str).eq(segments.iter().copied()));
            if under && names.contains(&name) {
                self.found.push(Found {
                    form: None,
                    label: format!("use of {name} from {module}"),
                    scope: self.scope_name(),
                    in_lock_call: false,
                });
            }
        }
    }

    /// Read forms in a macro body that does not parse as expressions, found in its tokens.
    fn scan_tokens(&mut self, tokens: &str) {
        let text = squeeze(tokens);
        self.record_where(|shape| match shape {
            Shape::Call(paths) => paths
                .iter()
                .any(|tail| has_word(&text, &format!("{}(", tail.join("::")), false)),
            Shape::Spawn(program) => has_word(&text, &format!("Command::new(\"{program}\""), false),
            Shape::Method(name) => has_method_call(&text, name),
            Shape::Name(name) => has_word(&text, name, true),
            Shape::Through(name) => has_word(&text, &format!("{name}::"), false),
        });
    }
}

impl<'ast> Visit<'ast> for Scanner {
    fn visit_item(&mut self, item: &'ast Item) {
        if test_only(item_attrs(item)) {
            if let Item::Mod(module) = item
                && module.content.is_none()
            {
                self.test_mods.push(TestMod {
                    inline: self.inline.clone(),
                    name: module.ident.to_string(),
                    path: path_attr(&module.attrs),
                });
            }
            return;
        }
        visit::visit_item(self, item);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        self.inline.push(module.ident.to_string());
        visit::visit_item_mod(self, module);
        self.inline.pop();
    }

    fn visit_item_fn(&mut self, function: &'ast ItemFn) {
        self.scope.push(function.sig.ident.to_string());
        visit::visit_item_fn(self, function);
        self.scope.pop();
    }

    fn visit_item_impl(&mut self, block: &'ast ItemImpl) {
        let name = type_name(&block.self_ty);
        if let Some(name) = &name {
            self.scope.push(name.clone());
        }
        visit::visit_item_impl(self, block);
        if name.is_some() {
            self.scope.pop();
        }
    }

    fn visit_item_trait(&mut self, block: &'ast ItemTrait) {
        self.scope.push(block.ident.to_string());
        visit::visit_item_trait(self, block);
        self.scope.pop();
    }

    fn visit_item_use(&mut self, item: &'ast ItemUse) {
        self.import(&item.tree, &mut Vec::new());
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if !test_only(impl_item_attrs(item)) {
            visit::visit_impl_item(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, function: &'ast ImplItemFn) {
        self.scope.push(function.sig.ident.to_string());
        visit::visit_impl_item_fn(self, function);
        self.scope.pop();
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        if !test_only(trait_item_attrs(item)) {
            visit::visit_trait_item(self, item);
        }
    }

    fn visit_trait_item_fn(&mut self, function: &'ast TraitItemFn) {
        self.scope.push(function.sig.ident.to_string());
        visit::visit_trait_item_fn(self, function);
        self.scope.pop();
    }

    fn visit_field(&mut self, field: &'ast Field) {
        if !test_only(&field.attrs) {
            visit::visit_field(self, field);
        }
    }

    fn visit_variant(&mut self, variant: &'ast Variant) {
        if !test_only(&variant.attrs) {
            visit::visit_variant(self, variant);
        }
    }

    fn visit_field_value(&mut self, value: &'ast FieldValue) {
        if !test_only(&value.attrs) {
            visit::visit_field_value(self, value);
        }
    }

    fn visit_arm(&mut self, arm: &'ast Arm) {
        if !test_only(&arm.attrs) {
            visit::visit_arm(self, arm);
        }
    }

    fn visit_local(&mut self, local: &'ast Local) {
        if !test_only(&local.attrs) {
            visit::visit_local(self, local);
        }
    }

    fn visit_stmt_macro(&mut self, stmt: &'ast StmtMacro) {
        if !test_only(&stmt.attrs) {
            visit::visit_stmt_macro(self, stmt);
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if !test_only(expr_attrs(expr)) {
            visit::visit_expr(self, expr);
        }
    }

    fn visit_expr_call(&mut self, call: &'ast ExprCall) {
        if let Expr::Path(path) = &*call.func {
            let segments: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect();
            if segments
                .last()
                .is_some_and(|last| LOCK_CALLS.contains(&last.as_str()))
            {
                self.visit_expr(&call.func);
                self.lock_depth += 1;
                for argument in &call.args {
                    self.visit_expr(argument);
                }
                self.lock_depth -= 1;
                return;
            }
            let program = first_text(call);
            self.record_where(|shape| match shape {
                Shape::Call(paths) => paths.iter().any(|tail| ends_with(&segments, tail)),
                Shape::Spawn(name) => {
                    ends_with(&segments, &["Command", "new"]) && program.as_deref() == Some(*name)
                }
                _ => false,
            });
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
        if !call.args.is_empty() {
            let method = call.method.to_string();
            self.record_where(|shape| matches!(shape, Shape::Method(name) if *name == method));
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let last = path.segments.len().saturating_sub(1);
        self.record_where(|shape| match shape {
            Shape::Name(name) => path.segments.iter().any(|segment| segment.ident == *name),
            Shape::Through(name) => path
                .segments
                .iter()
                .take(last)
                .any(|segment| segment.ident == *name),
            _ => false,
        });
        visit::visit_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast Macro) {
        match mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            Ok(arguments) => {
                for argument in &arguments {
                    self.visit_expr(argument);
                }
            }
            Err(_) => self.scan_tokens(&mac.tokens.to_string()),
        }
    }
}

struct Scanned {
    reads: Vec<Found>,
    test_mods: Vec<TestMod>,
}

/// The read forms in one file's code outside tests, in source order, and the test modules it
/// declares out of line.
fn reads_in(rel: &str, source: &str) -> Scanned {
    let file = syn::parse_file(source).unwrap_or_else(|err| panic!("failed to parse {rel}: {err}"));
    let mut scanner = Scanner::default();
    if !test_only(&file.attrs) {
        scanner.visit_file(&file);
    }
    Scanned {
        reads: scanner.found,
        test_mods: scanner.test_mods,
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// `path` with its `.` and `..` steps resolved.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files a `#[cfg(test)]` out-of-line module declared in `rel` may live in, by rustc's rules.
/// Without `#[path]`: beside a `mod.rs`, `lib.rs` or `main.rs`, in a folder named for any other
/// file, one folder deeper per inline module around it. With `#[path]`: from the declaring file's
/// folder when no inline module is around it, else from the inline modules' folder.
fn test_module_files(rel: &str, module: &TestMod) -> Vec<String> {
    let path = Path::new(rel);
    let dir = path
        .parent()
        .map(|parent| parent.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let own = if matches!(file_name, "mod.rs" | "lib.rs" | "main.rs") {
        dir.clone()
    } else {
        join(
            &dir,
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default(),
        )
    };
    let within = module.inline.iter().fold(own, |folder, name| join(&folder, name));
    match &module.path {
        Some(file) if module.inline.is_empty() => vec![normalize(&join(&dir, file))],
        Some(file) => vec![normalize(&join(&within, file))],
        None => vec![
            format!("{}.rs", join(&within, &module.name)),
            format!("{}/mod.rs", join(&within, &module.name)),
        ],
    }
}

/// The folder a module file's own child modules live in, with a trailing slash.
fn child_dir(rel: &str) -> String {
    match rel.strip_suffix("/mod.rs") {
        Some(dir) => format!("{dir}/"),
        None => format!("{}/", rel.strip_suffix(".rs").unwrap_or(rel)),
    }
}

struct Judged {
    violations: Vec<String>,
    stale: Vec<String>,
}

/// Every read form outside the places and calls that hold the lock, and every allowlist entry no
/// read matched.
fn judge(sources: &BTreeMap<String, String>) -> Judged {
    let mut scanned: BTreeMap<&str, Vec<Found>> = BTreeMap::new();
    let mut test_files: BTreeSet<String> = BTreeSet::new();
    for (rel, source) in sources.iter().filter(|(rel, _)| !is_test_only_file(rel)) {
        let found = reads_in(rel, source);
        for module in &found.test_mods {
            test_files.extend(test_module_files(rel, module));
        }
        scanned.insert(rel.as_str(), found.reads);
    }
    let test_dirs: Vec<String> = sources
        .keys()
        .filter(|rel| is_test_only_file(rel))
        .chain(test_files.iter())
        .map(|rel| child_dir(rel))
        .collect();
    let mut violations = Vec::new();
    let mut seen: BTreeSet<(usize, &str, &str)> = BTreeSet::new();
    for (rel, reads) in &scanned {
        let test_only =
            test_files.contains(*rel) || test_dirs.iter().any(|dir| rel.starts_with(dir.as_str()));
        if test_only {
            continue;
        }
        for read in reads {
            let entry = read.form.and_then(|form| {
                FORMS[form]
                    .allowed
                    .iter()
                    .find(|(file, scope, _)| file == rel && (*scope == "*" || *scope == read.scope))
                    .map(|(file, scope, _)| (form, *file, *scope))
            });
            match entry {
                Some(entry) => {
                    seen.insert(entry);
                }
                None if !read.in_lock_call => {
                    violations.push(format!("  {rel}: {} in {}", read.label, read.scope));
                }
                None => {}
            }
        }
    }
    let mut stale = Vec::new();
    for (index, form) in FORMS.iter().enumerate() {
        for (file, scope, _) in form.allowed {
            if !seen.contains(&(index, *file, *scope)) {
                stale.push(if *scope == "*" {
                    format!("  {file}: {}", form.label)
                } else {
                    format!("  {file} in {scope}: {}", form.label)
                });
            }
        }
    }
    Judged { violations, stale }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn octo_product_code_reads_library_files_only_under_the_file_lock() {
    let octo_src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("under crates/")
        .join("octo")
        .join("src");
    assert!(octo_src.is_dir(), "expected {}", octo_src.display());
    let mut files = Vec::new();
    collect_rs_files(&octo_src, &mut files);
    let sources: BTreeMap<String, String> = files
        .iter()
        .map(|file| {
            let rel = file
                .strip_prefix(&octo_src)
                .expect("under octo/src")
                .to_string_lossy()
                .replace('\\', "/");
            let source = fs::read_to_string(file).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"));
            (rel, source)
        })
        .collect();
    let judged = judge(&sources);
    assert!(
        judged.violations.is_empty(),
        "song file reads without the file's shared lock. Use crate::services::gate::library_read \
         (open_tags, read_kept_identity, read_file_facts, with_file_lock, while_child_reads, ...), \
         or add an allowlist entry with its reason:\n{}",
        judged.violations.join("\n")
    );
    assert!(
        judged.stale.is_empty(),
        "stale allowlist entries (no such read in that module any more):\n{}",
        judged.stale.join("\n")
    );
}

fn reads(source: &str) -> Vec<(String, String, bool)> {
    reads_in("fixture.rs", source)
        .reads
        .into_iter()
        .map(|found| (found.scope, found.label, found.in_lock_call))
        .collect()
}

fn read(scope: &str, label: &str, in_lock_call: bool) -> (String, String, bool) {
    (scope.to_string(), label.to_string(), in_lock_call)
}

#[test]
fn a_raw_read_is_reported_with_its_function_even_when_wrapped() {
    let source = "fn a() {}\nasync fn b(p: &Path) {\n    let f = TagFile::open(p);\n    let print = printer\n        .raw_fingerprint(\n            p,\n            1,\n        )\n        .await;\n}\n";
    assert_eq!(
        reads(source),
        vec![
            read("b", "TagFile::open(", false),
            read("b", ".raw_fingerprint(", false)
        ]
    );
}

#[test]
fn test_items_comments_and_strings_are_not_reads() {
    let source = concat!(
        "#[cfg(test)]\nmod tests {\n    fn t(p: &Path) { TagFile::open(p); }\n}\n",
        "#[cfg(test)]\n#[allow(dead_code)]\nfn helper(p: &Path) { lofty::read_from_path(p); }\n",
        "#[cfg(all(test, unix))]\nmod fixtures;\n",
        "#[cfg(any(test, test))]\nfn twice(p: &Path) { Probe::open(p); }\n",
        "// TagFile::open(p)\n/* lofty::read_from_path(p) /* nested */ Probe::open(p) */\n",
        "const S: &str = \"TagFile::open(p)\";\n",
        "const R: &str = r#\"KeptIdentityTags::read(p)\"#;\n",
        "fn note() -> String {\n    format!(\"{} TagFile::open(p)\", 1)\n}\n",
    );
    let scanned = reads_in("fixture.rs", source);
    assert!(scanned.reads.is_empty(), "found {:?}", reads(source));
    assert_eq!(
        scanned.test_mods,
        vec![TestMod {
            inline: Vec::new(),
            name: "fixtures".to_string(),
            path: None,
        }]
    );
    let whole_file = "#![cfg(test)]\nfn f(p: &Path) { TagFile::open(p); }\n";
    assert!(reads(whole_file).is_empty(), "found {:?}", reads(whole_file));
}

#[test]
fn items_that_also_build_outside_tests_are_scanned() {
    let source = concat!(
        "#[cfg(not(test))]\nfn a(p: &Path) { TagFile::open(p); }\n",
        "#[cfg(any(test, unix))]\nfn b(p: &Path) { Probe::open(p); }\n",
        "#[cfg(all(unix, not(test)))]\nfn c(p: &Path) { lofty::read_from(p); }\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("a", "TagFile::open(", false),
            read("b", "Probe::open(", false),
            read("c", "lofty::read_from(", false),
        ]
    );
}

/// A test-only field hides itself and nothing after it: the impl that follows the struct is
/// scanned, and its raw reads are reported.
#[test]
fn a_test_only_field_hides_nothing_after_it() {
    let source = concat!(
        "struct Worker {\n",
        "    spectrum: Spectrum,\n",
        "    #[cfg(test)]\n",
        "    hook: Option<Hook>,\n",
        "}\n",
        "impl Worker {\n",
        "    async fn run(&self, p: &Path) {\n",
        "        let tags = TagFile::open(p);\n",
        "        let report = self.spectrum.analyze(p, 5).await;\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("Worker::run", "TagFile::open(", false),
            read("Worker::run", ".analyze(", false),
        ]
    );
}

#[test]
fn test_only_parts_hide_only_themselves() {
    let source = concat!(
        "enum Kind {\n    A,\n    #[cfg(test)]\n    B = TagFile::open(p),\n}\n",
        "fn pick(kind: Kind, p: &Path) {\n",
        "    match kind {\n",
        "        #[cfg(test)]\n",
        "        Kind::B => { TagFile::open(p); }\n",
        "        Kind::A => { lofty::read_from_path(p); }\n",
        "    }\n",
        "    #[cfg(test)]\n",
        "    TagFile::open(p);\n",
        "    #[cfg(test)]\n",
        "    let _held = TagFile::open(p);\n",
        "    let _made = Made {\n        #[cfg(test)]\n        hook: TagFile::open(p),\n        tags: Probe::open(p),\n    };\n",
        "}\n",
        "impl Kind {\n",
        "    #[cfg(test)]\n",
        "    fn hook(p: &Path) { TagFile::open(p); }\n",
        "    fn real(p: &Path) { KeptIdentityTags::read(p, None); }\n",
        "}\n",
        "trait Reads {\n",
        "    #[cfg(test)]\n",
        "    fn hook(p: &Path) { TagFile::open(p); }\n",
        "    fn real(p: &Path, h: &mut File) { KeptIdentityTags::read_handle(p, h, None); }\n",
        "}\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("pick", "lofty::read_from_path(", false),
            read("pick", "Probe::open(", false),
            read("Kind::real", "KeptIdentityTags::read(", false),
            read("Reads::real", "KeptIdentityTags::read_handle(", false),
        ]
    );
}

#[test]
fn other_names_and_reads_of_no_file_are_not_reads() {
    let source = concat!(
        "fn a(credential: &Key, timer: &Timer, p: &Path) {\n",
        "    ServiceProbe::new(x);\n",
        "    let id = credential.fingerprint();\n",
        "    MyTagFile::open(p);\n",
        "    Command::new(\"git\");\n",
        "    timer.measure();\n",
        "    let stream = ReaderStream;\n",
        "    let field = tag_writer_extras::TagField::Title;\n",
        "}\n",
    );
    assert!(reads(source).is_empty(), "found {:?}", reads(source));
    let spawn = "fn b() {\n    tokio::process::Command::new(\n        \"ffprobe\",\n    );\n}\n";
    assert_eq!(reads(spawn), vec![read("b", "Command::new(\"ffprobe\")", false)]);
}

#[test]
fn a_read_inside_a_lock_taking_call_is_marked_held() {
    let source = concat!(
        "async fn a(p: &Path) {\n",
        "    let t = with_file_lock(p, || { let c = ')'; lofty::read_from_path(p) });\n",
        "    let f = while_child_reads(\n        p,\n        spectrum.analyze(p, 5),\n    )\n    .await;\n",
        "    with_file_lock(p, || x);\n",
        "    lofty::read_from_path(p);\n",
        "    let copied = library_read::with_file_lock(p, || gated_fs::copy(passes, p, q));\n",
        "}\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("a", "lofty::read_from_path(", true),
            read("a", ".analyze(", true),
            read("a", "lofty::read_from_path(", false),
            read("a", "gated_fs::copy(", true),
        ]
    );
}

/// Macro bodies are read as expressions where they parse (`join!`), by their tokens where they do
/// not (`select!`, a `target:` in `info!`).
#[test]
fn reads_inside_macros_are_found() {
    let source = concat!(
        "async fn a(p: &Path) {\n",
        "    let (r, _) = tokio::join!(spectrum.analyze(p, 1), other());\n",
        "    tokio::select! {\n        m = meter.measure(p, 1, &c) => m,\n        () = stop.cancelled() => None,\n    };\n",
        "    let held = while_child_reads(p, async { tokio::join!(spectrum.analyze(p, 2)) }).await;\n",
        "    info!(target: \"octo\", \"{}\", TagFile::open(p).is_ok());\n",
        "}\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("a", ".analyze(", false),
            read("a", ".measure(", false),
            read("a", ".analyze(", true),
            read("a", "TagFile::open(", false),
        ]
    );
}

#[test]
fn imports_of_bare_read_names_are_reads() {
    let source = concat!(
        "use octo_media::tags::{TagFile, read_lyrics};\n",
        "use lofty::file::TaggedFileExt;\n",
        "use octo_media::tags::tag_writer_extras as extras;\n",
        "use octo_media::tags::tag_writer_extras::{self, read_facts};\n",
        "use lofty::read_from_path;\n",
        "use octo_media::tags::TagWriterExtras;\n",
        "use crate::services::gate::gated_fs::{self, copy};\n",
        "use octo_media::tags::*;\n",
    );
    assert_eq!(
        reads(source),
        vec![
            read("<top-level>", "use of read_lyrics from octo_media::tags", false),
            read("<top-level>", "use of read_facts from octo_media::tags", false),
            read("<top-level>", "use of read_from_path from lofty", false),
            read("<top-level>", "TagWriterExtras", false),
            read("<top-level>", "use of copy from gated_fs", false),
            read("<top-level>", "use of * from octo_media::tags", false),
        ]
    );
}

#[test]
fn test_modules_resolve_as_rustc_finds_them() {
    let module = |inline: &[&str], name: &str, path: Option<&str>| TestMod {
        inline: inline.iter().map(|part| (*part).to_string()).collect(),
        name: name.to_string(),
        path: path.map(str::to_string),
    };
    assert_eq!(
        test_module_files("services/gate/mod.rs", &module(&[], "x", None)),
        vec!["services/gate/x.rs", "services/gate/x/mod.rs"]
    );
    assert_eq!(
        test_module_files("services/a/b.rs", &module(&[], "t", None)),
        vec!["services/a/b/t.rs", "services/a/b/t/mod.rs"]
    );
    assert_eq!(
        test_module_files(
            "services/library/navidrome_song_list.rs",
            &module(&[], "octo_fixture", Some("octo_fixture.rs"))
        ),
        vec!["services/library/octo_fixture.rs"]
    );
    assert_eq!(
        test_module_files(
            "services/a/b.rs",
            &module(&[], "x", Some("../shared/x_fixture.rs"))
        ),
        vec!["services/shared/x_fixture.rs"]
    );
    assert_eq!(
        test_module_files("services/a/b.rs", &module(&["inner"], "t", None)),
        vec!["services/a/b/inner/t.rs", "services/a/b/inner/t/mod.rs"]
    );
    assert_eq!(
        test_module_files("services/a/mod.rs", &module(&["inner"], "t", Some("other.rs"))),
        vec!["services/a/inner/other.rs"]
    );
    assert_eq!(child_dir("services/a/b.rs"), "services/a/b/");
    assert_eq!(child_dir("services/a/mod.rs"), "services/a/");
}

#[test]
fn judging_skips_test_modules_reports_raw_reads_and_names_stale_entries() {
    let sources: BTreeMap<String, String> = [
        ("a/mod.rs", "#[cfg(test)]\nmod t;\n"),
        ("a/t.rs", "fn f(p: &Path) { TagFile::open(p); }\n"),
        ("a/t/inner.rs", "fn f(p: &Path) { TagFile::open(p); }\n"),
        ("a/c.rs", "#[cfg(test)]\n#[path = \"shared_fixture.rs\"]\nmod fixture;\n"),
        ("a/shared_fixture.rs", "fn f(p: &Path) { TagFile::open(p); }\n"),
        ("a/b.rs", "fn f(p: &Path) {\n    TagFile::open(p);\n}\n"),
        ("a/b_tests.rs", "fn f(p: &Path) { TagFile::open(p); }\n"),
        ("services/library_server/cover.rs", "fn f(p: &Path) { TagFile::open(p); }\n"),
        (
            "services/family/pool.rs",
            "fn copy_file_with_pass(p: &Path) { gated_fs::copy(passes, p, q); }\nfn other(p: &Path) { gated_fs::copy(passes, p, q); }\n",
        ),
    ]
    .into_iter()
    .map(|(rel, source)| (rel.to_string(), source.to_string()))
    .collect();
    let judged = judge(&sources);
    assert_eq!(
        judged.violations,
        vec![
            "  a/b.rs: TagFile::open( in f",
            "  services/family/pool.rs: gated_fs::copy( in other"
        ]
    );
    assert!(
        judged
            .stale
            .contains(&"  services/gate/library_read.rs: TagFile::open(".to_string())
    );
    assert!(
        !judged
            .stale
            .contains(&"  services/library_server/cover.rs: TagFile::open(".to_string()),
        "a matched entry is not stale"
    );
    assert!(
        judged
            .stale
            .contains(&"  services/library_server/cover.rs: Probe::new(".to_string())
    );
    assert!(
        !judged
            .stale
            .contains(&"  services/family/pool.rs in copy_file_with_pass: gated_fs::copy(".to_string()),
        "a matched function entry is not stale"
    );
    assert!(
        judged.stale.contains(
            &"  services/family/pool.rs in carry_companions_with_pass: gated_fs::copy_atomic(".to_string()
        )
    );
}
