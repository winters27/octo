//! Source scan proving that gate capability and ticket constructors (`Unlocked::new`,
//! `LockOnly::new`, `WakeTicket::new`) are called only at the reviewed entry points.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{
    Expr, ExprPath, ImplItemFn, Item, ItemFn, ItemImpl, ItemMod, Local, Pat, Path as SynPath, Type, UseTree,
};

const MINT_TYPES: &[&str] = &["Unlocked", "LockOnly", "WakeTicket"];

/// Exact reviewed mint sites across `crates/octo/src` and `crates/octo-action-driver/src`.
///
/// Format: `(relative_path_with_forward_slashes, enclosing_fn_path, constructor_kind)`.
const REVIEWED_MINT_SITES: &[(&str, &str, &str)] = &[
    // crates/octo/src/services/gate/locks.rs
    (
        "octo/src/services/gate/locks.rs",
        "extract_unlocked_for_request",
        "Unlocked::new",
    ),
    // crates/octo/src/services/gate/spawner.rs
    (
        "octo/src/services/gate/spawner.rs",
        "RootSpawner::run_top",
        "Unlocked::new",
    ),
    (
        "octo/src/services/gate/spawner.rs",
        "RootSpawner::spawn_inner",
        "Unlocked::new",
    ),
    ("octo/src/services/gate/spawner.rs", "child", "LockOnly::new"),
    (
        "octo/src/services/gate/spawner.rs",
        "HeldTasks::spawn",
        "Unlocked::new",
    ),
    // crates/octo/src/services/gate/probe.rs
    (
        "octo/src/services/gate/probe.rs",
        "run_probe_loop",
        "Unlocked::new",
    ),
    // crates/octo/src/services/gate/check.rs
    (
        "octo/src/services/gate/check.rs",
        "PlacementGate::register_ticket",
        "WakeTicket::new",
    ),
    (
        "octo/src/services/gate/check.rs",
        "PlacementGate::follower_ticket",
        "WakeTicket::new",
    ),
    (
        "octo/src/services/gate/check.rs",
        "PlacementGate::run_root",
        "Unlocked::new",
    ),
    // crates/octo/src/services/gate/test_kit.rs
    (
        "octo/src/services/gate/test_kit.rs",
        "TestGate::mint_unlocked_with",
        "Unlocked::new",
    ),
    (
        "octo/src/services/gate/test_kit.rs",
        "TestGate::mint_lock_only",
        "LockOnly::new",
    ),
    (
        "octo/src/services/gate/test_kit.rs",
        "leaked_unlocked",
        "Unlocked::new",
    ),
    // crates/octo/src/services/gate/lint_canary.rs
    (
        "octo/src/services/gate/lint_canary.rs",
        "unlocked_new_canary",
        "Unlocked::new",
    ),
    (
        "octo/src/services/gate/lint_canary.rs",
        "lock_only_new_canary",
        "LockOnly::new",
    ),
    (
        "octo/src/services/gate/lint_canary.rs",
        "wake_ticket_new_canary",
        "WakeTicket::new",
    ),
    // crates/octo-action-driver/src/driver.rs
    ("octo-action-driver/src/driver.rs", "run_driver", "Unlocked::new"),
];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MintSite {
    file: String,
    enclosing_fn: String,
    ctor: String,
}

fn collect_aliases(tree: &UseTree, prefix: &[String], out: &mut BTreeMap<String, String>) {
    match tree {
        UseTree::Path(p) => {
            let mut next = prefix.to_vec();
            next.push(p.ident.to_string());
            collect_aliases(&p.tree, &next, out);
        }
        UseTree::Name(n) => {
            let name = n.ident.to_string();
            if MINT_TYPES.contains(&name.as_str()) {
                out.insert(name.clone(), name);
            }
        }
        UseTree::Rename(r) => {
            let orig = r.ident.to_string();
            let alias = r.rename.to_string();
            if MINT_TYPES.contains(&orig.as_str()) {
                out.insert(alias, orig);
            }
        }
        UseTree::Glob(_) => {}
        UseTree::Group(g) => {
            for item in &g.items {
                collect_aliases(item, prefix, out);
            }
        }
    }
}

fn self_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => tp.path.segments.last().map(|seg| seg.ident.to_string()),
        Type::Group(g) => self_type_name(&g.elem),
        Type::Paren(p) => self_type_name(&p.elem),
        _ => None,
    }
}

fn match_mint_type(ty_name: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
    if MINT_TYPES.contains(&ty_name) {
        return Some(format!("{ty_name}::new"));
    }
    aliases.get(ty_name).map(|canonical| format!("{canonical}::new"))
}

fn match_mint_call(path: &SynPath, aliases: &BTreeMap<String, String>) -> Option<String> {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    if segs.len() < 2 {
        return None;
    }
    let method = segs.last()?.as_str();
    if method != "new" {
        return None;
    }
    let ty_seg = &segs[segs.len() - 2];
    match_mint_type(ty_seg, aliases)
}

fn match_mint_expr_path(expr_path: &ExprPath, aliases: &BTreeMap<String, String>) -> Option<String> {
    if let Some(qself) = &expr_path.qself {
        let last = expr_path.path.segments.last()?.ident.to_string();
        if last == "new"
            && let Some(ty_name) = self_type_name(&qself.ty)
        {
            return match_mint_type(&ty_name, aliases);
        }
        return None;
    }
    match_mint_call(&expr_path.path, aliases)
}

struct MintVisitor<'a> {
    file: &'a str,
    scope_stack: Vec<String>,
    aliases: BTreeMap<String, String>,
    found: Vec<MintSite>,
}

impl MintVisitor<'_> {
    fn current_fn(&self) -> String {
        if self.scope_stack.is_empty() {
            "<top-level>".to_string()
        } else {
            self.scope_stack.join("::")
        }
    }
}

impl<'ast> Visit<'ast> for MintVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let saved_aliases = self.aliases.clone();
        if let Some((_, items)) = &node.content {
            for item in items {
                if let Item::Use(u) = item {
                    collect_aliases(&u.tree, &[], &mut self.aliases);
                }
            }
        }
        visit::visit_item_mod(self, node);
        self.aliases = saved_aliases;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let saved_aliases = self.aliases.clone();
        for stmt in &node.block.stmts {
            if let syn::Stmt::Item(Item::Use(u)) = stmt {
                collect_aliases(&u.tree, &[], &mut self.aliases);
            }
        }
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_item_fn(self, node);
        self.scope_stack.pop();
        self.aliases = saved_aliases;
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let pushed = if let Some(name) = self_type_name(&node.self_ty) {
            self.scope_stack.push(name);
            true
        } else {
            false
        };
        visit::visit_item_impl(self, node);
        if pushed {
            self.scope_stack.pop();
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        let saved_aliases = self.aliases.clone();
        for stmt in &node.block.stmts {
            if let syn::Stmt::Item(Item::Use(u)) = stmt {
                collect_aliases(&u.tree, &[], &mut self.aliases);
            }
        }
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_impl_item_fn(self, node);
        self.scope_stack.pop();
        self.aliases = saved_aliases;
    }

    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        if let Some(ctor) = match_mint_expr_path(node, &self.aliases) {
            self.found.push(MintSite {
                file: self.file.to_string(),
                enclosing_fn: self.current_fn(),
                ctor,
            });
        }
        visit::visit_expr_path(self, node);
    }
}

fn scan_source(rel_path: &str, source: &str) -> Vec<MintSite> {
    let parsed = syn::parse_file(source).unwrap_or_else(|err| {
        panic!("failed to parse {rel_path}: {err}");
    });
    let mut aliases = BTreeMap::new();
    for item in &parsed.items {
        if let Item::Use(u) = item {
            collect_aliases(&u.tree, &[], &mut aliases);
        }
    }
    let mut visitor = MintVisitor {
        file: rel_path,
        scope_stack: Vec::new(),
        aliases,
        found: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.found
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

fn check_sites(found: &[MintSite], allowlist: &[(&str, &str, &str)]) -> Vec<String> {
    let allowed: BTreeSet<MintSite> = allowlist
        .iter()
        .map(|(file, enclosing_fn, ctor)| MintSite {
            file: (*file).to_string(),
            enclosing_fn: (*enclosing_fn).to_string(),
            ctor: (*ctor).to_string(),
        })
        .collect();

    let mut errors = Vec::new();
    for site in found {
        if !allowed.contains(site) {
            errors.push(format!(
                "unreviewed mint site: {} in {} ({})",
                site.ctor, site.enclosing_fn, site.file
            ));
        }
    }
    errors
}

#[test]
fn workspace_mint_sites_match_reviewed_allowlist() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_root = crate_dir.parent().expect("octo-gate-ticket lives under crates/");

    let roots = [
        crates_root.join("octo").join("src"),
        crates_root.join("octo-action-driver").join("src"),
    ];
    let mut files = Vec::new();
    for root in &roots {
        assert!(root.is_dir(), "expected source root {}", root.display());
        collect_rs_files(root, &mut files);
    }

    let mut all_found = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(crates_root)
            .expect("under crates/")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&file).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"));
        all_found.extend(scan_source(&rel, &source));
    }

    let errors = check_sites(&all_found, REVIEWED_MINT_SITES);
    assert!(
        errors.is_empty(),
        "unexpected gate mint sites found:\n{}",
        errors.join("\n")
    );

    let found_set: BTreeSet<MintSite> = all_found.into_iter().collect();
    let mut stale = Vec::new();
    for (file, enclosing_fn, ctor) in REVIEWED_MINT_SITES {
        let expected = MintSite {
            file: (*file).to_string(),
            enclosing_fn: (*enclosing_fn).to_string(),
            ctor: (*ctor).to_string(),
        };
        if !found_set.contains(&expected) {
            stale.push(format!(
                "stale allowlist entry (no longer present): {ctor} in {enclosing_fn} ({file})"
            ));
        }
    }
    assert!(
        stale.is_empty(),
        "reviewed mint allowlist drifted from source:\n{}",
        stale.join("\n")
    );
}

#[test]
fn mint_site_scan_rejects_unreviewed_mints_and_ignores_prose() {
    let rogue_own_key = r#"
        use octo_gate_ticket::Unlocked;
        struct OwnKey;
        fn bypass_with_expect() -> Unlocked<(), OwnKey> {
            #[expect(clippy::disallowed_methods, reason = "unreviewed bypass")]
            Unlocked::<(), OwnKey>::new((), OwnKey)
        }
    "#;
    let rogue_found = scan_source("octo/src/services/common/rogue.rs", rogue_own_key);
    let rogue_errs = check_sites(&rogue_found, REVIEWED_MINT_SITES);
    assert!(
        rogue_errs
            .iter()
            .any(|e| e.contains("Unlocked::new") && e.contains("bypass_with_expect")),
        "expected unreviewed Unlocked::new with own key to fail, got: {rogue_errs:?}"
    );

    let sneaky_in_gate = r#"
        use octo_gate_ticket::LockOnly;
        fn sneaky_mint() {
            let _ = LockOnly::new((), ());
        }
    "#;
    let sneaky_found = scan_source("octo/src/services/gate/check.rs", sneaky_in_gate);
    let sneaky_errs = check_sites(&sneaky_found, REVIEWED_MINT_SITES);
    assert!(
        sneaky_errs
            .iter()
            .any(|e| e.contains("LockOnly::new") && e.contains("sneaky_mint")),
        "expected unreviewed function inside services/gate/check.rs to fail, got: {sneaky_errs:?}"
    );

    let aliased_ticket = r#"
        use octo_gate_ticket::WakeTicket as Wt;
        fn forge_ticket() {
            let _ = Wt::new(todo!(), None, ());
        }
    "#;
    let alias_found = scan_source("octo/src/services/common/alias.rs", aliased_ticket);
    let alias_errs = check_sites(&alias_found, REVIEWED_MINT_SITES);
    assert!(
        alias_errs
            .iter()
            .any(|e| e.contains("WakeTicket::new") && e.contains("forge_ticket")),
        "expected aliased WakeTicket::new to fail, got: {alias_errs:?}"
    );

    let qself_mint = r#"
        use octo_gate_ticket::Unlocked;
        struct OwnKey;
        fn qself_bypass() -> Unlocked<(), OwnKey> {
            <Unlocked<(), OwnKey>>::new((), OwnKey)
        }
    "#;
    let qself_found = scan_source("octo/src/services/common/qself.rs", qself_mint);
    let qself_errs = check_sites(&qself_found, REVIEWED_MINT_SITES);
    assert!(
        qself_errs
            .iter()
            .any(|e| e.contains("Unlocked::new") && e.contains("qself_bypass")),
        "expected qself <Unlocked<..>>::new to fail, got: {qself_errs:?}"
    );

    let fn_value_mint = r#"
        use octo_gate_ticket::Unlocked;
        struct OwnKey;
        fn indirect_bypass() -> Unlocked<(), OwnKey> {
            let f = Unlocked::<(), OwnKey>::new;
            f((), OwnKey)
        }
    "#;
    let fn_val_found = scan_source("octo/src/services/common/fn_val.rs", fn_value_mint);
    let fn_val_errs = check_sites(&fn_val_found, REVIEWED_MINT_SITES);
    assert!(
        fn_val_errs
            .iter()
            .any(|e| e.contains("Unlocked::new") && e.contains("indirect_bypass")),
        "expected function-value `let f = Unlocked::new;` to fail, got: {fn_val_errs:?}"
    );

    let prose_only = r#"
        /// Mentions Unlocked::new, LockOnly::new, and WakeTicket::new in documentation prose.
        fn explain() -> &'static str {
            "Unlocked::new(locks, key) LockOnly::new WakeTicket::new"
        }
    "#;
    let prose_found = scan_source("octo/src/services/common/prose.rs", prose_only);
    assert!(
        prose_found.is_empty(),
        "comments and strings must not trigger mint scan, got: {prose_found:?}"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiscardedGuard {
    file: String,
    enclosing_fn: String,
    expr_kind: String,
}

fn is_discard_pat(pat: &Pat) -> bool {
    match pat {
        Pat::Wild(_) => true,
        Pat::Type(pt) => is_discard_pat(&pt.pat),
        Pat::Paren(pp) => is_discard_pat(&pp.pat),
        _ => false,
    }
}

fn match_guarded_ctor_expr(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Call(call) => {
            if let Expr::Path(ep) = &*call.func {
                let segs: Vec<String> = ep.path.segments.iter().map(|s| s.ident.to_string()).collect();
                if segs.len() >= 2 {
                    let ty = segs[segs.len() - 2].as_str();
                    let method = segs[segs.len() - 1].as_str();
                    let matched = (ty == "AppState" && matches!(method, "for_tests" | "for_tests_with"))
                        || (ty == "TestGate" && matches!(method, "new" | "with_settings"))
                        || ty == "Guarded";
                    if matched {
                        return Some(format!("{ty}::{method}"));
                    }
                }
            }
            None
        }
        Expr::MethodCall(mc) => match_guarded_ctor_expr(&mc.receiver),
        Expr::Paren(p) => match_guarded_ctor_expr(&p.expr),
        Expr::Group(g) => match_guarded_ctor_expr(&g.expr),
        Expr::Await(a) => match_guarded_ctor_expr(&a.base),
        Expr::Try(t) => match_guarded_ctor_expr(&t.expr),
        _ => None,
    }
}

struct DiscardedGuardVisitor<'a> {
    file: &'a str,
    scope_stack: Vec<String>,
    found: Vec<DiscardedGuard>,
}

impl DiscardedGuardVisitor<'_> {
    fn current_fn(&self) -> String {
        if self.scope_stack.is_empty() {
            "<top-level>".to_string()
        } else {
            self.scope_stack.join("::")
        }
    }
}

impl<'ast> Visit<'ast> for DiscardedGuardVisitor<'_> {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_item_fn(self, node);
        self.scope_stack.pop();
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let pushed = if let Some(name) = self_type_name(&node.self_ty) {
            self.scope_stack.push(name);
            true
        } else {
            false
        };
        visit::visit_item_impl(self, node);
        if pushed {
            self.scope_stack.pop();
        }
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_impl_item_fn(self, node);
        self.scope_stack.pop();
    }

    fn visit_local(&mut self, node: &'ast Local) {
        if is_discard_pat(&node.pat)
            && let Some(init) = &node.init
            && let Some(expr_kind) = match_guarded_ctor_expr(&init.expr)
        {
            self.found.push(DiscardedGuard {
                file: self.file.to_string(),
                enclosing_fn: self.current_fn(),
                expr_kind,
            });
        }
        visit::visit_local(self, node);
    }
}

fn scan_discarded_guards(rel_path: &str, source: &str) -> Vec<DiscardedGuard> {
    let parsed = syn::parse_file(source).unwrap_or_else(|err| {
        panic!("failed to parse {rel_path}: {err}");
    });
    let mut visitor = DiscardedGuardVisitor {
        file: rel_path,
        scope_stack: Vec::new(),
        found: Vec::new(),
    };
    visitor.visit_file(&parsed);
    visitor.found
}

#[test]
fn octo_tests_never_discard_guarded_state_or_gate() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let octo_src = crate_dir
        .parent()
        .expect("octo-gate-ticket lives under crates/")
        .join("octo")
        .join("src");
    assert!(octo_src.is_dir(), "expected {}", octo_src.display());

    let mut files = Vec::new();
    collect_rs_files(&octo_src, &mut files);

    let mut violations = Vec::new();
    for file in files {
        let rel = file
            .strip_prefix(&octo_src)
            .expect("under octo/src")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&file).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"));
        violations.extend(scan_discarded_guards(&rel, &source));
    }

    assert!(
        violations.is_empty(),
        "found `let _ =` discarding a guarded test state or gate:\n{}",
        violations
            .iter()
            .map(|v| format!("  {}: {} in {}", v.file, v.expr_kind, v.enclosing_fn))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn discarded_guard_scan_catches_discarded_for_tests_and_test_gate() {
    let bad = r#"
        fn bad_test() {
            let _ = AppState::for_tests(Default::default());
            let _ = AppState::for_tests_with(Default::default(), Default::default());
            let _ = TestGate::new(Default::default());
            let _ = TestGate::with_settings(Default::default());
            let _ = Guarded::new((), ());
        }
        fn good_test() {
            let _state = AppState::for_tests(Default::default());
            let _gate = TestGate::new(Default::default());
        }
    "#;
    let found = scan_discarded_guards("tests/sample.rs", bad);
    let kinds: Vec<&str> = found.iter().map(|v| v.expr_kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "AppState::for_tests",
            "AppState::for_tests_with",
            "TestGate::new",
            "TestGate::with_settings",
            "Guarded::new",
        ]
    );
}
