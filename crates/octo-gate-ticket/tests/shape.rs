//! Structural invariants for `octo-gate-ticket`, parsed with `syn` so comments and string
//! literals never trigger false positives.

use std::collections::HashSet;

use syn::visit::{self, Visit};
use syn::{ImplItem, Item, Type, UseTree, Visibility};

const NO_BLOCKING_TYPES: &[&str] = &[
    "RootSignal",
    "RootSend",
    "RootMailbox",
    "MailboxSend",
    "Once",
    "OnceSend",
];

fn is_transition_sharing(file_name: &str, method_name: &str) -> bool {
    file_name == "gated.rs" && method_name == "sharing"
}

fn collect_root_idents(tree: &UseTree, out: &mut Vec<String>) {
    match tree {
        UseTree::Path(p) => out.push(p.ident.to_string()),
        UseTree::Name(n) => out.push(n.ident.to_string()),
        UseTree::Rename(r) => out.push(r.ident.to_string()),
        UseTree::Glob(_) => {}
        UseTree::Group(g) => {
            for item in &g.items {
                collect_root_idents(item, out);
            }
        }
    }
}

fn collect_tokio_leaf_imports(tree: &UseTree, under_tokio: bool, out: &mut HashSet<String>) {
    match tree {
        UseTree::Path(p) => {
            let now_tokio = under_tokio || p.ident == "tokio";
            collect_tokio_leaf_imports(&p.tree, now_tokio, out);
        }
        UseTree::Name(n) => {
            if under_tokio && n.ident != "self" {
                out.insert(n.ident.to_string());
            }
        }
        UseTree::Rename(r) => {
            if under_tokio {
                out.insert(r.rename.to_string());
            }
        }
        UseTree::Glob(_) => {}
        UseTree::Group(g) => {
            for item in &g.items {
                collect_tokio_leaf_imports(item, under_tokio, out);
            }
        }
    }
}

fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut found = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("test") {
                found = true;
            }
            Ok(())
        });
        found
    })
}

fn self_type_ident(ty: &Type) -> Option<String> {
    if let Type::Path(tp) = ty {
        tp.path.segments.last().map(|seg| seg.ident.to_string())
    } else {
        None
    }
}

struct SignatureChecker<'a> {
    file_name: &'a str,
    context: &'a str,
    tokio_imports: &'a HashSet<String>,
    errors: &'a mut Vec<String>,
}

impl<'ast> Visit<'ast> for SignatureChecker<'_> {
    fn visit_path(&mut self, node: &'ast syn::Path) {
        if let Some(first) = node.segments.first() {
            let first_name = first.ident.to_string();
            if first_name == "tokio" || first_name == "std" {
                self.errors.push(format!(
                    "{}: forbidden `{first_name}::` path in public signature ({})",
                    self.file_name, self.context
                ));
            } else if node.segments.len() == 1 && self.tokio_imports.contains(&first_name) {
                self.errors.push(format!(
                    "{}: forbidden Tokio-imported type `{first_name}` in public signature ({})",
                    self.file_name, self.context
                ));
            }
        }
        visit::visit_path(self, node);
    }
}

fn check_items(file_name: &str, items: &[Item], tokio_imports: &HashSet<String>, errors: &mut Vec<String>) {
    for item in items {
        match item {
            Item::Use(item_use) => {
                if matches!(item_use.vis, Visibility::Public(_)) {
                    let mut roots = Vec::new();
                    collect_root_idents(&item_use.tree, &mut roots);
                    for root in roots {
                        if root == "tokio" || root == "std" {
                            errors.push(format!("{file_name}: forbidden `pub use {root}` re-export"));
                        }
                    }
                }
            }
            Item::ExternCrate(item_ec) => {
                if matches!(item_ec.vis, Visibility::Public(_)) {
                    errors.push(format!(
                        "{file_name}: forbidden `pub extern crate {}`",
                        item_ec.ident
                    ));
                }
            }
            Item::Fn(item_fn) => {
                if matches!(item_fn.vis, Visibility::Public(_)) {
                    let ctx = format!("pub fn {}", item_fn.sig.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_signature(&item_fn.sig);
                }
            }
            Item::Struct(item_struct) => {
                if matches!(item_struct.vis, Visibility::Public(_)) {
                    let ctx = format!("pub struct {}", item_struct.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_generics(&item_struct.generics);
                    for field in &item_struct.fields {
                        if matches!(field.vis, Visibility::Public(_)) {
                            checker.visit_type(&field.ty);
                        }
                    }
                }
            }
            Item::Enum(item_enum) => {
                if matches!(item_enum.vis, Visibility::Public(_)) {
                    let ctx = format!("pub enum {}", item_enum.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_generics(&item_enum.generics);
                    for variant in &item_enum.variants {
                        for field in &variant.fields {
                            checker.visit_type(&field.ty);
                        }
                    }
                }
            }
            Item::Type(item_type) => {
                if matches!(item_type.vis, Visibility::Public(_)) {
                    let ctx = format!("pub type {}", item_type.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_generics(&item_type.generics);
                    checker.visit_type(&item_type.ty);
                }
            }
            Item::Const(item_const) => {
                if matches!(item_const.vis, Visibility::Public(_)) {
                    let ctx = format!("pub const {}", item_const.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_type(&item_const.ty);
                }
            }
            Item::Static(item_static) => {
                if matches!(item_static.vis, Visibility::Public(_)) {
                    let ctx = format!("pub static {}", item_static.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_type(&item_static.ty);
                }
            }
            Item::Trait(item_trait) => {
                if matches!(item_trait.vis, Visibility::Public(_)) {
                    let ctx = format!("pub trait {}", item_trait.ident);
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_generics(&item_trait.generics);
                    for bound in &item_trait.supertraits {
                        checker.visit_type_param_bound(bound);
                    }
                    for trait_item in &item_trait.items {
                        if let syn::TraitItem::Fn(method) = trait_item {
                            checker.visit_signature(&method.sig);
                        }
                    }
                }
            }
            Item::Impl(item_impl) => {
                let target_name = self_type_ident(&item_impl.self_ty);
                let impl_ctx = format!("impl {}", target_name.as_deref().unwrap_or("<anonymous>"));
                {
                    let mut checker = SignatureChecker {
                        file_name,
                        context: &impl_ctx,
                        tokio_imports,
                        errors,
                    };
                    checker.visit_generics(&item_impl.generics);
                    checker.visit_type(&item_impl.self_ty);
                    if let Some((_, trait_path, _)) = &item_impl.trait_ {
                        checker.visit_path(trait_path);
                    }
                }
                let is_trait_impl = item_impl.trait_.is_some();
                for impl_item in &item_impl.items {
                    if let ImplItem::Fn(method) = impl_item
                        && (is_trait_impl || matches!(method.vis, Visibility::Public(_)))
                    {
                        let method_name = method.sig.ident.to_string();
                        if let Some(ref ty_name) = target_name
                            && NO_BLOCKING_TYPES.contains(&ty_name.as_str())
                            && method_name.starts_with("blocking_")
                        {
                            errors.push(format!(
                                "{file_name}: forbidden `{ty_name}::{method_name}` blocking method"
                            ));
                        }
                        if is_transition_sharing(file_name, &method_name) {
                            continue;
                        }
                        let ctx = format!("{impl_ctx}::{method_name}");
                        let mut checker = SignatureChecker {
                            file_name,
                            context: &ctx,
                            tokio_imports,
                            errors,
                        };
                        checker.visit_signature(&method.sig);
                    }
                }
            }
            Item::Mod(item_mod) => {
                if !is_cfg_test(&item_mod.attrs)
                    && let Some((_, inner_items)) = &item_mod.content
                {
                    let mut nested_imports = tokio_imports.clone();
                    for inner in inner_items {
                        if let Item::Use(u) = inner {
                            collect_tokio_leaf_imports(&u.tree, false, &mut nested_imports);
                        }
                    }
                    check_items(file_name, inner_items, &nested_imports, errors);
                }
            }
            _ => {}
        }
    }
}

fn check_source(file_name: &str, source: &str) -> Vec<String> {
    let parsed = syn::parse_file(source).unwrap_or_else(|err| {
        panic!("failed to parse {file_name}: {err}");
    });
    let mut tokio_imports = HashSet::new();
    for item in &parsed.items {
        if let Item::Use(item_use) = item {
            collect_tokio_leaf_imports(&item_use.tree, false, &mut tokio_imports);
        }
    }
    let mut errors = Vec::new();
    check_items(file_name, &parsed.items, &tokio_imports, &mut errors);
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
    let mut saw_tokio = false;
    let mut saw_workspace_lints = false;

    for raw_line in manifest.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(dep_name) = subtable_normal_dep_name(&section) {
                if dep_name == "tokio" {
                    if section.starts_with("dependencies.") {
                        saw_tokio = true;
                    }
                } else {
                    errors.push(format!(
                        "Cargo.toml: forbidden dependency `{dep_name}` in [{section}] (only `tokio` is allowed)"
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
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if dep_name == "tokio" {
                    if section == "dependencies" {
                        saw_tokio = true;
                    }
                } else {
                    errors.push(format!(
                        "Cargo.toml: forbidden dependency `{dep_name}` in [{section}] (only `tokio` is allowed)"
                    ));
                }
            } else if section == "lints" && key == "workspace" && value == "true" {
                saw_workspace_lints = true;
            }
        }
    }
    if !saw_tokio {
        errors.push("Cargo.toml: missing `tokio` under [dependencies]".to_string());
    }
    if !saw_workspace_lints {
        errors.push("Cargo.toml: missing `workspace = true` under [lints]".to_string());
    }
    errors
}

#[test]
fn crate_sources_and_manifest_obey_shape_rules() {
    let manifest_errors = check_cargo_toml(include_str!("../Cargo.toml"));
    assert!(
        manifest_errors.is_empty(),
        "manifest shape errors:\n{}",
        manifest_errors.join("\n")
    );

    let sources = [
        ("lib.rs", include_str!("../src/lib.rs")),
        ("park.rs", include_str!("../src/park.rs")),
        ("unlocked.rs", include_str!("../src/unlocked.rs")),
        ("gated.rs", include_str!("../src/gated.rs")),
        ("root.rs", include_str!("../src/root.rs")),
        ("guarded.rs", include_str!("../src/guarded.rs")),
        ("quiet.rs", include_str!("../src/quiet.rs")),
        ("thread.rs", include_str!("../src/thread.rs")),
    ];
    let mut all_errors = Vec::new();
    for (name, src) in sources {
        all_errors.extend(check_source(name, src));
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
        ("reexport_tokio.rs", "pub use tokio;"),
        ("reexport_std.rs", "pub use std::fs;"),
        ("pub_extern.rs", "pub extern crate std;"),
        (
            "fn_returns_tokio.rs",
            "pub fn bad<T>() -> tokio::sync::oneshot::Receiver<T> { todo!() }",
        ),
        (
            "fn_returns_imported_tokio.rs",
            "use tokio::sync::oneshot::Receiver;\npub fn bad<T>() -> Receiver<T> { todo!() }",
        ),
        ("fn_returns_std.rs", "pub fn bad() -> std::fs::File { todo!() }"),
        (
            "pub_field_std.rs",
            "pub struct Bad { pub path: std::path::PathBuf }",
        ),
        (
            "pub_alias_tokio.rs",
            "pub type Bad<T> = tokio::sync::watch::Receiver<T>;",
        ),
        (
            "blocking_mailbox.rs",
            "pub struct RootMailbox<T>(T);\nimpl<T> RootMailbox<T> { pub fn blocking_recv(&mut self) -> Option<T> { None } }",
        ),
        (
            "blocking_once.rs",
            "pub struct Once<T>(T);\nimpl<T> Once<T> { pub fn blocking_wait(self) -> Option<T> { None } }",
        ),
    ];
    for (name, src) in must_reject {
        let errs = check_source(name, src);
        assert!(!errs.is_empty(), "canary {name} unexpectedly passed shape check");
    }

    let manifest_with_extra_dep =
        "[dependencies]\ntokio.workspace = true\ntracing.workspace = true\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(manifest_with_extra_dep).is_empty(),
        "extra dependency canary must fail"
    );

    let manifest_with_dep_subtable = "[dependencies.tokio]\nworkspace = true\n[dependencies.tracing]\nworkspace = true\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(manifest_with_dep_subtable).is_empty(),
        "dependencies subtable canary must fail"
    );

    let manifest_with_target_dep = "[dependencies]\ntokio.workspace = true\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n[lints]\nworkspace = true\n";
    assert!(
        !check_cargo_toml(manifest_with_target_dep).is_empty(),
        "target dependencies canary must fail"
    );

    let manifest_with_target_dev_dep = "[dependencies]\ntokio.workspace = true\n[target.'cfg(unix)'.dev-dependencies]\nsyn = \"2\"\n[lints]\nworkspace = true\n";
    assert!(
        check_cargo_toml(manifest_with_target_dev_dep).is_empty(),
        "target dev-dependencies should remain allowed"
    );

    let prose_only = r#"
        /// Mentions pub use tokio;, tokio::sync::oneshot::Receiver, std::fs::File,
        /// pub extern crate std;, and blocking_recv in documentation prose.
        pub fn clean_note() -> &'static str {
            "pub use tokio; std::fs::File blocking_recv"
        }
    "#;
    let prose_errors = check_source("prose_canary.rs", prose_only);
    assert!(
        prose_errors.is_empty(),
        "prose canary must pass, got:\n{}",
        prose_errors.join("\n")
    );
}
