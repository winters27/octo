//! Structural invariants for `octo-action-driver`, parsed with `syn` so prose in comments and
//! string literals never causes false positives.

use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{
    AttrStyle, ExprUnsafe, Generics, ImplItemType, ItemExternCrate, ItemImpl, ItemTrait, ItemType, ItemUse,
    Signature, TraitItemType, TypeBareFn, TypeImplTrait, TypeTraitObject, UseTree,
};

const ALLOWED_TICKET_ITEMS: &[&str] = &[
    "Unlocked",
    "Beside",
    "RootSignal",
    "RootSend",
    "RootHandle",
    "RootEnded",
    "RootMailbox",
    "MailboxSend",
    "Once",
    "OnceSend",
    "once_channel",
    "DataMutex",
    "DriverThread",
    "WantSend",
    "sleep",
    "Sleep",
];

const FORBIDDEN_FN_TRAITS: &[&str] = &["Fn", "FnMut", "FnOnce"];

struct ShapeChecker<'a> {
    file_name: &'a str,
    errors: &'a mut Vec<String>,
}

impl ShapeChecker<'_> {
    fn check_use_tree(&mut self, prefix: &[String], tree: &UseTree) {
        match tree {
            UseTree::Path(path) => {
                let ident = path.ident.to_string();
                if FORBIDDEN_FN_TRAITS.contains(&ident.as_str()) {
                    self.errors.push(format!(
                        "{}: forbidden callable trait `{ident}` in use tree",
                        self.file_name
                    ));
                }
                let mut next = prefix.to_vec();
                next.push(ident);
                self.check_use_tree(&next, &path.tree);
            }
            UseTree::Name(name) => {
                let ident = name.ident.to_string();
                let mut full = prefix.to_vec();
                full.push(ident);
                self.check_use_path(&full);
            }
            UseTree::Rename(rename) => {
                let ident = rename.ident.to_string();
                let mut full = prefix.to_vec();
                full.push(ident);
                self.check_use_path(&full);
            }
            UseTree::Glob(_) => {
                if prefix
                    .first()
                    .is_some_and(|root| root == "octo_gate_ticket" || root == "std" || root == "tokio")
                {
                    self.errors.push(format!(
                        "{}: forbidden glob import `{}`",
                        self.file_name,
                        prefix.join("::")
                    ));
                }
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.check_use_tree(prefix, item);
                }
            }
        }
    }

    fn check_use_path(&mut self, segments: &[String]) {
        for seg in segments {
            if FORBIDDEN_FN_TRAITS.contains(&seg.as_str()) {
                self.errors.push(format!(
                    "{}: forbidden callable trait `{seg}` in use path `{}`",
                    self.file_name,
                    segments.join("::")
                ));
            }
        }
        let Some(first) = segments.first() else {
            return;
        };
        if first == "std" || first == "tokio" {
            self.errors.push(format!(
                "{}: forbidden `{first}::` import `{}`",
                self.file_name,
                segments.join("::")
            ));
            return;
        }
        if first == "octo_gate_ticket" {
            match segments.get(1) {
                Some(second) if ALLOWED_TICKET_ITEMS.contains(&second.as_str()) => {}
                Some(second) => {
                    self.errors.push(format!(
                        "{}: disallowed `octo_gate_ticket::{second}` import",
                        self.file_name
                    ));
                }
                None => {
                    self.errors.push(format!(
                        "{}: bare `use octo_gate_ticket` is disallowed",
                        self.file_name
                    ));
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for ShapeChecker<'_> {
    fn visit_item_extern_crate(&mut self, node: &'ast ItemExternCrate) {
        if node.ident != "alloc" {
            self.errors.push(format!(
                "{}: forbidden `extern crate {}` (only `extern crate alloc` is allowed)",
                self.file_name, node.ident
            ));
        }
        visit::visit_item_extern_crate(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast ItemUse) {
        self.check_use_tree(&[], &node.tree);
    }

    fn visit_item_type(&mut self, node: &'ast ItemType) {
        self.errors.push(format!(
            "{}: forbidden `type {}` item",
            self.file_name, node.ident
        ));
        visit::visit_item_type(self, node);
    }

    fn visit_impl_item_type(&mut self, node: &'ast ImplItemType) {
        self.errors.push(format!(
            "{}: forbidden associated `type {}` item",
            self.file_name, node.ident
        ));
        visit::visit_impl_item_type(self, node);
    }

    fn visit_trait_item_type(&mut self, node: &'ast TraitItemType) {
        self.errors.push(format!(
            "{}: forbidden trait `type {}` item",
            self.file_name, node.ident
        ));
        visit::visit_trait_item_type(self, node);
    }

    fn visit_generics(&mut self, node: &'ast Generics) {
        if !node.params.is_empty() {
            self.errors
                .push(format!("{}: forbidden generic parameter list", self.file_name));
        }
        if node.where_clause.is_some() {
            self.errors
                .push(format!("{}: forbidden `where` clause", self.file_name));
        }
        visit::visit_generics(self, node);
    }

    fn visit_type_trait_object(&mut self, node: &'ast TypeTraitObject) {
        self.errors
            .push(format!("{}: forbidden `dyn` trait object", self.file_name));
        visit::visit_type_trait_object(self, node);
    }

    fn visit_type_impl_trait(&mut self, node: &'ast TypeImplTrait) {
        self.errors
            .push(format!("{}: forbidden `impl Trait` type", self.file_name));
        visit::visit_type_impl_trait(self, node);
    }

    fn visit_type_bare_fn(&mut self, node: &'ast TypeBareFn) {
        self.errors
            .push(format!("{}: forbidden bare `fn` pointer type", self.file_name));
        visit::visit_type_bare_fn(self, node);
    }

    fn visit_path(&mut self, node: &'ast syn::Path) {
        for segment in &node.segments {
            let ident = segment.ident.to_string();
            if FORBIDDEN_FN_TRAITS.contains(&ident.as_str()) {
                self.errors
                    .push(format!("{}: forbidden callable trait `{ident}`", self.file_name));
            }
        }
        if let Some(first) = node.segments.first() {
            let first_name = first.ident.to_string();
            if first_name == "std" || first_name == "tokio" {
                self.errors
                    .push(format!("{}: forbidden `{first_name}::` path", self.file_name));
            } else if first_name == "octo_gate_ticket" {
                match node.segments.get(1) {
                    Some(second) if ALLOWED_TICKET_ITEMS.contains(&second.ident.to_string().as_str()) => {}
                    Some(second) => {
                        self.errors.push(format!(
                            "{}: disallowed `octo_gate_ticket::{}` path",
                            self.file_name, second.ident
                        ));
                    }
                    None => {
                        self.errors.push(format!(
                            "{}: bare `octo_gate_ticket` path is disallowed",
                            self.file_name
                        ));
                    }
                }
            }
        }
        visit::visit_path(self, node);
    }

    fn visit_signature(&mut self, node: &'ast Signature) {
        if node.unsafety.is_some() {
            self.errors.push(format!(
                "{}: forbidden `unsafe fn {}`",
                self.file_name, node.ident
            ));
        }
        visit::visit_signature(self, node);
    }

    fn visit_expr_unsafe(&mut self, node: &'ast ExprUnsafe) {
        self.errors
            .push(format!("{}: forbidden `unsafe` block", self.file_name));
        visit::visit_expr_unsafe(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if node.unsafety.is_some() {
            self.errors
                .push(format!("{}: forbidden `unsafe impl`", self.file_name));
        }
        visit::visit_item_impl(self, node);
    }

    fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
        self.errors.push(format!(
            "{}: forbidden `trait {}` item",
            self.file_name, node.ident
        ));
        visit::visit_item_trait(self, node);
    }
}

fn check_source(file_name: &str, source: &str, require_no_std: bool) -> Vec<String> {
    let parsed = syn::parse_file(source).unwrap_or_else(|err| {
        panic!("failed to parse {file_name}: {err}");
    });
    let mut errors = Vec::new();
    if require_no_std {
        let has_no_std = parsed
            .attrs
            .iter()
            .any(|attr| matches!(attr.style, AttrStyle::Inner(_)) && attr.path().is_ident("no_std"));
        if !has_no_std {
            errors.push(format!("{file_name}: missing `#![no_std]` attribute"));
        }
    }
    let mut checker = ShapeChecker {
        file_name,
        errors: &mut errors,
    };
    checker.visit_file(&parsed);
    errors
}

fn is_normal_dep_table(section: &str) -> bool {
    if section == "dependencies" {
        return true;
    }
    if let Some(rest) = section.strip_suffix(".dependencies") {
        return !rest.is_empty();
    }
    false
}

fn subtable_normal_dep_name(section: &str) -> Option<&str> {
    let tail = if let Some(rest) = section.strip_prefix("dependencies.") {
        rest
    } else if let Some((_, rest)) = section.split_once(".dependencies.") {
        rest
    } else {
        return None;
    };
    let raw = tail.split('.').next().unwrap_or("").trim();
    Some(raw.trim_matches('"').trim_matches('\''))
}

fn check_cargo_toml(manifest: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let mut section = String::new();
    let mut saw_ticket = false;
    let mut saw_workspace_lints = false;

    for raw_line in manifest.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(dep_name) = subtable_normal_dep_name(&section) {
                if dep_name == "octo-gate-ticket" {
                    if section.starts_with("dependencies.") {
                        saw_ticket = true;
                    }
                } else {
                    errors.push(format!(
                        "Cargo.toml: forbidden dependency `{dep_name}` in [{section}] (only `octo-gate-ticket` is allowed)"
                    ));
                }
            }
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            let value = value.trim();
            if is_normal_dep_table(&section) {
                let dep_name = key
                    .split('.')
                    .next()
                    .unwrap_or(key)
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if dep_name == "octo-gate-ticket" {
                    if section == "dependencies" {
                        saw_ticket = true;
                    }
                } else {
                    errors.push(format!(
                        "Cargo.toml: forbidden dependency `{dep_name}` in [{section}] (only `octo-gate-ticket` is allowed)"
                    ));
                }
            } else if section == "lints" && key == "workspace" && value == "true" {
                saw_workspace_lints = true;
            }
        }
    }
    if !saw_ticket {
        errors.push("Cargo.toml: missing `octo-gate-ticket` under [dependencies]".to_string());
    }
    if !saw_workspace_lints {
        errors.push("Cargo.toml: missing `workspace = true` under [lints]".to_string());
    }
    errors
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| {
        panic!("failed to read {}: {err}", dir.display());
    });
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn crate_sources_and_manifest_obey_shape_rules() {
    let manifest_errors = check_cargo_toml(include_str!("../Cargo.toml"));
    assert!(
        manifest_errors.is_empty(),
        "manifest shape errors:\n{}",
        manifest_errors.join("\n")
    );

    let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rust_files(&src_dir, &mut files);
    files.sort();
    assert!(
        files.len() >= 5,
        "expected at least 5 source files in src/, found {}",
        files.len()
    );

    let mut all_errors = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&src_dir)
            .expect("relative path")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&path).expect("read source file");
        let require_no_std = rel == "lib.rs";
        all_errors.extend(check_source(&rel, &source, require_no_std));
    }
    assert!(
        all_errors.is_empty(),
        "source shape errors:\n{}",
        all_errors.join("\n")
    );
}

#[test]
fn shape_canaries_reject_every_forbidden_form_and_ignore_prose() {
    let must_reject = [
        ("boxed_closure_alias.rs", "pub type Edit = Box<dyn FnOnce()>;"),
        (
            "generic_fn.rs",
            "pub fn run<C: Send + 'static>(c: C) { let _ = c; }",
        ),
        ("generic_struct.rs", "pub struct Holder<C> { pub c: C }"),
        ("generic_enum.rs", "pub enum Wrap<T> { One(T) }"),
        ("generic_trait.rs", "pub trait Hook<T> {}"),
        (
            "generic_impl.rs",
            "struct X; impl<T> From<T> for X { fn from(_: T) -> Self { X } }",
        ),
        ("where_clause.rs", "pub fn constrained() where i32: Copy {}"),
        (
            "dyn_ref.rs",
            "pub fn uses_dyn(f: &dyn core::fmt::Debug) { let _ = f; }",
        ),
        ("fn_trait.rs", "pub fn uses_fn(f: impl Fn()) { f(); }"),
        (
            "fn_mut_trait.rs",
            "pub fn uses_fn_mut(mut f: impl FnMut()) { f(); }",
        ),
        (
            "fn_once_trait.rs",
            "pub fn uses_fn_once(f: impl FnOnce()) { f(); }",
        ),
        ("extern_std.rs", "extern crate std;"),
        ("disallowed_thread_wait.rs", "use octo_gate_ticket::ThreadWait;"),
        ("disallowed_reaped.rs", "use octo_gate_ticket::Reaped;"),
        ("disallowed_ticket_tokio.rs", "use octo_gate_ticket::tokio;"),
        ("disallowed_timer_seam.rs", "use octo_gate_ticket::TimerSeam;"),
        ("disallowed_quiet.rs", "use octo_gate_ticket::quiet::mark_thread;"),
        (
            "disallowed_inline_path.rs",
            "pub fn bad() { let _ = octo_gate_ticket::GatedMutex::new(()); }",
        ),
        ("disallowed_glob.rs", "use octo_gate_ticket::*;"),
        (
            "std_path.rs",
            "pub fn bad() { let _ = std::fs::metadata(\"/\"); }",
        ),
        ("unsafe_block.rs", "pub fn bad() { unsafe {} }"),
        (
            "impl_trait_non_fn.rs",
            "pub fn bad(x: impl core::fmt::Debug) { let _ = x; }",
        ),
        ("bare_fn_ptr.rs", "pub struct Bad { pub cb: fn(u32) -> u32 }"),
        ("plain_trait.rs", "pub trait Hook { fn run(&self); }"),
    ];
    for (name, src) in must_reject {
        let errs = check_source(name, src, false);
        assert!(!errs.is_empty(), "canary {name} unexpectedly passed shape check");
    }

    assert!(
        !check_source("missing_no_std.rs", "extern crate alloc;", true).is_empty(),
        "missing #![no_std] canary must fail"
    );

    let extra_dep = "[dependencies]\nocto-gate-ticket.workspace = true\ntracing.workspace = true\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(extra_dep).is_empty(),
        "extra dependency canary must fail"
    );

    let dep_subtable = "[dependencies.octo-gate-ticket]\nworkspace = true\n[dependencies.tracing]\nworkspace = true\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(dep_subtable).is_empty(),
        "dependencies subtable canary must fail"
    );

    let target_dep = "[dependencies]\nocto-gate-ticket.workspace = true\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(target_dep).is_empty(),
        "target dependencies canary must fail"
    );

    let target_dev_dep = "[dependencies]\nocto-gate-ticket.workspace = true\n[target.'cfg(unix)'.dev-dependencies]\nsyn = \"2\"\n[lints]\nworkspace = true\n";
    assert!(
        check_cargo_toml(target_dev_dep).is_empty(),
        "target dev-dependencies should remain allowed"
    );

    let prose_only = r#"
        #![no_std]
        extern crate alloc;
        use alloc::collections::BTreeMap;
        use alloc::string::String;
        use alloc::vec::Vec;

        /// Mentions where, dyn, FnOnce, type Edit = Box<dyn FnOnce()>, extern crate std,
        /// and octo_gate_ticket::ThreadWait in documentation prose only.
        pub fn clean_note(items: Vec<String>) -> BTreeMap<u32, Option<String>> {
            let _prose = "where dyn FnOnce extern crate std octo_gate_ticket::ThreadWait";
            let mut out = BTreeMap::new();
            out.insert(items.len() as u32, items.into_iter().next());
            out
        }
    "#;
    let prose_errors = check_source("prose_canary.rs", prose_only, true);
    assert!(
        prose_errors.is_empty(),
        "prose canary must pass, got:\n{}",
        prose_errors.join("\n")
    );
}
