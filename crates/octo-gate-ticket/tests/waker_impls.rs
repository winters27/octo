//! Workspace AST gate proving no crate defines custom `Wake`, `LocalWake`, or `ArcWake` impls
//! outside the dedicated lint-canary test files.

use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};

const FORBIDDEN_WAKER_TRAITS: &[&str] = &["Wake", "LocalWake", "ArcWake"];

const ALLOWED_CANARY_FILES: &[&str] = &[
    "crates/octo-core/src/common/lint_canary.rs",
    "crates/octo/src/services/gate/lint_canary.rs",
];

struct WakerImplFinder {
    hits: Vec<String>,
}

impl<'ast> Visit<'ast> for WakerImplFinder {
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if let Some((_, trait_path, _)) = &node.trait_
            && let Some(last) = trait_path.segments.last()
        {
            let name = last.ident.to_string();
            if FORBIDDEN_WAKER_TRAITS.contains(&name.as_str()) {
                self.hits.push(name);
            }
        }
        visit::visit_item_impl(self, node);
    }
}

fn scan_source(source: &str) -> Vec<String> {
    let file = syn::parse_file(source).expect("valid Rust source");
    let mut finder = WakerImplFinder { hits: Vec::new() };
    finder.visit_file(&file);
    finder.hits
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "target" | ".git" | "ui") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn workspace_defines_no_custom_waker_trait_impls() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let crates_dir = workspace_root.join("crates");
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &mut files);
    assert!(!files.is_empty(), "expected workspace Rust files");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(workspace_root)
            .expect("relative path")
            .to_string_lossy()
            .replace('\\', "/");
        if ALLOWED_CANARY_FILES.contains(&rel.as_str()) {
            continue;
        }
        let source = fs::read_to_string(&path).expect("read source");
        for hit in scan_source(&source) {
            violations.push(format!("{rel}: impl {hit}"));
        }
    }

    assert!(
        violations.is_empty(),
        "custom waker trait impls are disallowed outside lint canaries:\n{}",
        violations.join("\n")
    );
}

#[test]
fn waker_impl_scanner_catches_wake_local_wake_and_arc_wake() {
    let bad = r#"
        struct Bad;
        impl std::task::Wake for Bad { fn wake(self: std::sync::Arc<Self>) {} }
        impl std::task::LocalWake for Bad { fn wake(self: std::rc::Rc<Self>) {} }
        impl futures::task::ArcWake for Bad { fn wake_by_ref(_: &std::sync::Arc<Self>) {} }
    "#;
    assert_eq!(scan_source(bad), vec!["Wake", "LocalWake", "ArcWake"]);

    let good = r#"
        struct Good;
        impl Clone for Good { fn clone(&self) -> Self { Good } }
    "#;
    assert!(scan_source(good).is_empty());
}
