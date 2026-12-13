//! Source scan proving that product code in `crates/octo/src` performs no raw filesystem
//! mutations outside the reviewed non-rooted allowlist (config, cache, journal, OS temp, and
//! the `gated_fs` implementation itself).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ExprCall, ExprIf, ExprMethodCall, ImplItemFn, Item, ItemFn, ItemImpl, ItemMod, Local,
    Pat, Path as SynPath, Type, UseTree,
};

/// Direct `std::fs` / `tokio::fs` / `std::os::*::fs` mutation function names.
const FORBIDDEN_FS_FUNCS: &[&str] = &[
    "rename",
    "create_dir",
    "create_dir_all",
    "write",
    "copy",
    "remove_file",
    "remove_dir",
    "remove_dir_all",
    "hard_link",
    "set_permissions",
    "symlink",
    "soft_link",
    "symlink_file",
    "symlink_dir",
];

const TWO_PATH_FS_FUNCS: &[&str] = &[
    "rename",
    "copy",
    "hard_link",
    "symlink",
    "soft_link",
    "symlink_file",
    "symlink_dir",
];

/// Reviewed product modules whose filesystem mutations touch only config, cache, journal,
/// log, OS temp, or the gated file layer implementation itself, never the music root or pool.
const ALLOWED_NON_ROOTED_MODULES: &[(&str, &str)] = &[
    ("logging.rs", "rotating server log files in the log directory"),
    (
        "services/state_file.rs",
        "atomic config and state JSON helpers outside every root",
    ),
    (
        "services/gate/gated_fs.rs",
        "the gated filesystem layer implementation",
    ),
    (
        "services/gate/gated_fs/unix.rs",
        "the Unix openat/renameat2 gated filesystem backend",
    ),
    (
        "services/gate/gated_fs/portable.rs",
        "the portable gated filesystem backend",
    ),
    (
        "services/accounts/store.rs",
        "accounts.db SQLite store directory creation under config dir",
    ),
    (
        "services/accounts/vault.rs",
        "accounts.key vault file under config dir",
    ),
    (
        "services/admin/admin_recovery_code.rs",
        "admin recovery code file in config dir",
    ),
    (
        "services/admin/browse_session_store.rs",
        "browse session state file in config dir",
    ),
    (
        "services/backup/archive.rs",
        "backup archive extraction and verification in config/temp dir",
    ),
    (
        "services/backup/mod.rs",
        "backup staging copy of allowlisted config files in config/temp dir",
    ),
    (
        "services/backup/restore.rs",
        "backup restore staging and startup swap inside config dir",
    ),
    (
        "services/backup/snapshot.rs",
        "on-box SQLite snapshot staging and retention under config/backups",
    ),
    (
        "services/charts/chart_country_store.rs",
        "chart country cache in config/cache dir",
    ),
    (
        "services/charts/genre_names.rs",
        "genre names cache in config/cache dir",
    ),
    (
        "services/common/album_walks.rs",
        "album-walks.json journal in config dir",
    ),
    (
        "services/common/cache_cleanup_service.rs",
        "cache and temp directory cleanup worker",
    ),
    (
        "services/common/gate_parked_store.rs",
        "gate-parked.json store in config dir",
    ),
    (
        "services/cover_art/itunes_cover_art_lookup.rs",
        "iTunes cover art cache outside every root",
    ),
    (
        "services/cover_art/local_cover_cache.rs",
        "local cover art cache outside every root",
    ),
    (
        "services/crash_reports/server_panic.rs",
        "panic notes under crash reports dir in config dir",
    ),
    (
        "services/crash_reports/store.rs",
        "crash report archive under config dir",
    ),
    (
        "services/family/family_playlist_store.rs",
        "family playlist store under config dir",
    ),
    (
        "services/family/family_pool_store.rs",
        "family pool metadata store under config dir",
    ),
    (
        "services/family/family_store.rs",
        "family members and devices store under config dir",
    ),
    (
        "services/family/request_store.rs",
        "family request store under config dir",
    ),
    (
        "services/family/saved_store.rs",
        "family saved tracks store under config dir",
    ),
    (
        "services/family/store_file.rs",
        "encrypted family store file helper under config dir",
    ),
    (
        "services/family/vault.rs",
        "family.key vault file under config dir",
    ),
    (
        "services/fingerprint/catalog_clip.rs",
        "OS temp preview clip written for ffmpeg fingerprinting",
    ),
    (
        "services/fingerprint/preview_check.rs",
        "OS temp YouTube preview clip written in tempfile::tempdir()",
    ),
    (
        "services/health/library_health_service.rs",
        "library health state file under config dir",
    ),
    (
        "services/imports/import_store.rs",
        "imports state file under config dir",
    ),
    (
        "services/journal_lines.rs",
        "line-oriented journal helper for config-dir journals",
    ),
    (
        "services/last_fm/last_fm_radio_audio_transcoder.rs",
        "OS temp scratch files for Last.fm radio transcoding",
    ),
    (
        "services/last_fm/last_fm_radio_track_cache.rs",
        "Last.fm radio track cache outside every root",
    ),
    (
        "services/library/edit_written.rs",
        "edit-written state file under config dir",
    ),
    (
        "services/library/generated_playlist_service.rs",
        "generated playlist cache under config dir",
    ),
    (
        "services/library/notice_queue.rs",
        "notice queue JSON under config dir",
    ),
    (
        "services/library/tidy/journal.rs",
        "tidy journal under config dir",
    ),
    ("services/library/tidy/store.rs", "tidy store under config dir"),
    (
        "services/lidarr/lidarr_pending_albums.rs",
        "Lidarr pending albums store JSON under config dir",
    ),
    (
        "services/listening/listening_log.rs",
        "listening log JSON under config dir",
    ),
    (
        "services/local/download_history_service.rs",
        "download history JSON under config dir",
    ),
    (
        "services/metadata/genre_backfill_journal.rs",
        "genre backfill journal under config dir",
    ),
    (
        "services/metadata/genre_backfill_state.rs",
        "genre backfill state under config dir",
    ),
    (
        "services/own_library/witness_copy.rs",
        "durable library-witnesses.json copy in config dir",
    ),
    (
        "services/sonic/sonic_store.rs",
        "sonic analysis store under config dir",
    ),
    (
        "services/sonic/transition_store.rs",
        "sonic transition store under config dir",
    ),
    (
        "services/soulseek/rejected_peer_registry.rs",
        "rejected peer registry JSON under config dir",
    ),
    (
        "services/updates/update_host.rs",
        "self-update download and staging in update/temp dir",
    ),
    (
        "services/user_data/store.rs",
        "userdata.db SQLite store directory creation under config dir",
    ),
    (
        "services/migration/reader.rs",
        "read-only navidrome.db migration inspection outside the music folder",
    ),
    (
        "services/migration/sources.rs",
        "read-only external SQLite DB + WAL/SHM/journal temp snapshot for migration inspection outside the music folder",
    ),
    (
        "services/gate/tag_journal.rs",
        "tag-write intents and their backups under the data folder",
    ),
    (
        "services/manage/edit_journal.rs",
        "Manage edit backups under <data>/edit-runs, beside the tag journal's",
    ),
    (
        "services/manage/artist_images.rs",
        "uploaded artist pictures and their merge records under the data folder",
    ),
    (
        "services/manage/item_pictures.rs",
        "playlist and station pictures under the data folder; every file is named by a valid_id id (no separator, no dot)",
    ),
    (
        "services/library_server/artist_info/store.rs",
        "looked-up artist records and fetched pictures under <config>/artist-info; every file is named by kept_file from a valid_id artist id (no separator, no dot), never a link",
    ),
];

/// Narrow reviewed function-level exceptions inside gated modules:
/// - startup directory creation that is skipped whenever `own_library.enabled` is true;
/// - non-pass test/compat helpers retained on `LibraryActionQuarantine` and hold stores where
///   every production caller routes through the `*_with_pass` entry;
/// - Manage art functions whose raw writes are the data folder's (saved covers under
///   `<data>/edit-runs`, artist pictures); their music-root writes go through the pass set.
const ALLOWED_SCOPED_FUNCTIONS: &[(&str, &str, Reach)] = &[
    ("services/manage/art.rs", "prune_saved", Reach::NotMusicRoot),
    (
        "services/manage/art.rs",
        "ManageService::set_artist_image",
        Reach::NotMusicRoot,
    ),
    (
        "services/manage/art.rs",
        "ManageService::undo_art",
        Reach::NotMusicRoot,
    ),
    (
        "services/local/local_library_service.rs",
        "LocalLibraryService::create_download_directory",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/base_download_service/mod.rs",
        "BaseDownloadService::new",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/folder_token.rs",
        "place_marker_now",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/folder_token.rs",
        "remove_unplaced_markers_now",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/folder_token.rs",
        "settle_now",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/soulseek_hold_store.rs",
        "SoulseekHoldStore::sweep_unnamed",
        Reach::NotMusicRoot,
    ),
    (
        "services/common/soulseek_hold_store.rs",
        "SoulseekHoldStore::delete_unnamed_files",
        Reach::NotMusicRoot,
    ),
    (
        "services/library/library_action_quarantine.rs",
        "LibraryActionQuarantine::write_note_at",
        Reach::MusicTrash,
    ),
    (
        "services/library/library_action_quarantine.rs",
        "LibraryActionQuarantine::rename_to_restored",
        Reach::MusicTrash,
    ),
    (
        "services/library/library_action_quarantine.rs",
        "remove_if_there",
        Reach::MusicTrash,
    ),
    (
        "services/library/library_action_quarantine.rs",
        "try_delete",
        Reach::MusicTrash,
    ),
    // Bootstraps standalone members folder writability before pool marker is written.
    (
        "services/family/members_place.rs",
        "check_writable_standalone_pool",
        Reach::NotMusicRoot,
    ),
    ("services/family/pool.rs", "make_dirs", Reach::NotMusicRoot),
    (
        "services/own_library/service.rs",
        "open_music_root_dir",
        Reach::NotMusicRoot,
    ),
    (
        "services/own_library/service.rs",
        "OwnLibraryService::check_music_root",
        Reach::NotMusicRoot,
    ),
    (
        "services/library/stamp_written.rs",
        "Stamper::bump_on",
        Reach::NavidromeOnly,
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// Writes only outside every music, member and pool root.
    NotMusicRoot,
    /// Writes a music root, and only in Navidrome mode: Octo mode returns before the write.
    NavidromeOnly,
    /// Writes Octo's trash folder inside the music root. Listed for the follow-up that moves
    /// these onto pass sets.
    MusicTrash,
}

/// The only product files that save tags straight through a handle: the funnel itself.
const TAG_FUNNEL_FILES: &[&str] = &["services/gate/tag_commit.rs"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct FsViolation {
    file: String,
    enclosing_fn: String,
    detail: String,
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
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

/// Tracks imports rooted in `std::fs`, `tokio::fs`, `std::os::*::fs`, or `fs::` module aliases.
#[derive(Clone, Default)]
struct FsImports {
    /// Local identifier -> full canonical kind ("fs_mod", "fs_func:<name>", "fs_file", "open_options").
    names: BTreeMap<String, String>,
}

impl FsImports {
    fn collect(&mut self, tree: &UseTree, prefix: &[String]) {
        match tree {
            UseTree::Path(p) => {
                let mut next = prefix.to_vec();
                next.push(p.ident.to_string());
                self.collect(&p.tree, &next);
            }
            UseTree::Name(n) => {
                let leaf = n.ident.to_string();
                self.record(prefix, &leaf, &leaf);
            }
            UseTree::Rename(r) => {
                let orig = r.ident.to_string();
                let alias = r.rename.to_string();
                self.record(prefix, &orig, &alias);
            }
            UseTree::Glob(_) => {}
            UseTree::Group(g) => {
                for item in &g.items {
                    self.collect(item, prefix);
                }
            }
        }
    }

    fn record(&mut self, prefix: &[String], orig: &str, local: &str) {
        let joined = prefix.join("::");
        let is_fs_mod = matches!(
            joined.as_str(),
            "std::fs" | "tokio::fs" | "std::os::unix::fs" | "std::os::windows::fs"
        );
        if (orig == "self" && is_fs_mod)
            || (orig == "fs"
                && matches!(
                    joined.as_str(),
                    "std" | "tokio" | "std::os::unix" | "std::os::windows"
                ))
        {
            self.names.insert(local.to_string(), "fs_mod".to_string());
        } else if is_fs_mod {
            if FORBIDDEN_FS_FUNCS.contains(&orig) {
                self.names.insert(local.to_string(), format!("fs_func:{orig}"));
            } else if orig == "File" {
                self.names.insert(local.to_string(), "fs_file".to_string());
            } else if orig == "OpenOptions" {
                self.names.insert(local.to_string(), "open_options".to_string());
            } else if orig == "DirBuilder" {
                self.names.insert(local.to_string(), "dir_builder".to_string());
            }
        }
    }
}

fn self_type_name(ty: &Type) -> Option<String> {
    if let Type::Path(tp) = ty {
        tp.path.segments.last().map(|seg| seg.ident.to_string())
    } else {
        None
    }
}

fn classify_fs_call_path(path: &SynPath, imports: &FsImports) -> Option<String> {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    if segs.is_empty() {
        return None;
    }
    let last = segs.last()?.as_str();

    // Direct `std::fs::X`, `tokio::fs::X`, `std::os::unix::fs::X`, `std::os::windows::fs::X`.
    if segs.len() >= 3 {
        let prefix = segs[..segs.len() - 1].join("::");
        if matches!(
            prefix.as_str(),
            "std::fs" | "tokio::fs" | "std::os::unix::fs" | "std::os::windows::fs"
        ) && FORBIDDEN_FS_FUNCS.contains(&last)
        {
            return Some(format!("{prefix}::{last}"));
        }
        if matches!(prefix.as_str(), "std::fs::File" | "tokio::fs::File")
            && matches!(last, "create" | "create_new")
        {
            return Some(format!("{prefix}::{last}"));
        }
        if matches!(prefix.as_str(), "std::fs::DirBuilder" | "tokio::fs::DirBuilder") && last == "new" {
            return Some(format!("{prefix}::{last}"));
        }
        if segs.len() == 3
            && imports.names.get(&segs[0]).map(String::as_str) == Some("fs_mod")
            && segs[1] == "DirBuilder"
            && last == "new"
        {
            return Some(format!("{}::DirBuilder::{last}", segs[0]));
        }
    }

    if segs.len() == 2 {
        let head = &segs[0];
        if let Some(kind) = imports.names.get(head) {
            if kind == "fs_mod" && FORBIDDEN_FS_FUNCS.contains(&last) {
                return Some(format!("{head}::{last}"));
            }
            if kind == "fs_file" && matches!(last, "create" | "create_new") {
                return Some(format!("{head}::{last}"));
            }
            if kind == "dir_builder" && last == "new" {
                return Some(format!("{head}::{last}"));
            }
        }
    }

    // Single-segment imported function such as `use std::fs::rename; rename(...)`.
    if segs.len() == 1
        && let Some(kind) = imports.names.get(last)
        && let Some(func) = kind.strip_prefix("fs_func:")
    {
        return Some(format!("imported fs::{func}"));
    }

    None
}

fn is_open_options_root(expr: &Expr, imports: &FsImports) -> bool {
    match expr {
        Expr::Call(call) => {
            if let Expr::Path(ep) = &*call.func {
                let segs: Vec<String> = ep.path.segments.iter().map(|s| s.ident.to_string()).collect();
                let last = segs.last().map(String::as_str);
                if last == Some("new") {
                    if segs.len() >= 2 && segs[segs.len() - 2] == "OpenOptions" {
                        return true;
                    }
                    if segs.len() == 2
                        && imports.names.get(&segs[0]).map(String::as_str) == Some("open_options")
                    {
                        return true;
                    }
                }
                if last == Some("options") {
                    if segs.len() >= 3 {
                        let prefix = segs[..segs.len() - 1].join("::");
                        if matches!(prefix.as_str(), "std::fs::File" | "tokio::fs::File") {
                            return true;
                        }
                    }
                    if segs.len() == 3
                        && imports.names.get(&segs[0]).map(String::as_str) == Some("fs_mod")
                        && segs[1] == "File"
                    {
                        return true;
                    }
                    if segs.len() == 2 && imports.names.get(&segs[0]).map(String::as_str) == Some("fs_file") {
                        return true;
                    }
                }
            }
            false
        }
        Expr::MethodCall(mc) => is_open_options_root(&mc.receiver, imports),
        Expr::Paren(p) => is_open_options_root(&p.expr, imports),
        _ => false,
    }
}

fn is_true_lit(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Bool(b),
            ..
        }) if b.value
    )
}

fn is_gated_unrooted_call(call: &ExprCall) -> bool {
    let Expr::Path(ep) = &*call.func else {
        return false;
    };
    let segs: Vec<String> = ep.path.segments.iter().map(|s| s.ident.to_string()).collect();
    if segs.len() < 2 {
        return false;
    }
    let parent = segs[segs.len() - 2].as_str();
    let func = segs[segs.len() - 1].as_str();
    matches!(parent, "gate" | "gated_fs") && func.starts_with("unrooted")
}

fn collect_pat_idents(pat: &Pat, out: &mut BTreeSet<String>) {
    match pat {
        Pat::Ident(pi) => {
            out.insert(pi.ident.to_string());
        }
        Pat::Type(pt) => collect_pat_idents(&pt.pat, out),
        Pat::Reference(pr) => collect_pat_idents(&pr.pat, out),
        Pat::TupleStruct(pts) => {
            for elem in &pts.elems {
                collect_pat_idents(elem, out);
            }
        }
        Pat::Tuple(pt) => {
            for elem in &pt.elems {
                collect_pat_idents(elem, out);
            }
        }
        Pat::Paren(pp) => collect_pat_idents(&pp.pat, out),
        _ => {}
    }
}

fn expr_derived_from_bound(expr: &Expr, bound: &BTreeSet<String>) -> bool {
    match expr {
        Expr::Path(ep) if ep.qself.is_none() && ep.path.segments.len() == 1 => {
            let ident = ep.path.segments[0].ident.to_string();
            bound.contains(&ident)
        }
        Expr::Reference(r) => expr_derived_from_bound(&r.expr, bound),
        Expr::Paren(p) => expr_derived_from_bound(&p.expr, bound),
        Expr::Group(g) => expr_derived_from_bound(&g.expr, bound),
        Expr::MethodCall(mc) => {
            let method = mc.method.to_string();
            matches!(
                method.as_str(),
                "as_path"
                    | "to_path_buf"
                    | "parent"
                    | "join"
                    | "with_extension"
                    | "with_file_name"
                    | "filter"
                    | "map"
                    | "as_ref"
            ) && expr_derived_from_bound(&mc.receiver, bound)
        }
        _ => false,
    }
}

fn fs_op_bound_to_unrooted_param(call: &ExprCall, detail: &str, bound: &BTreeSet<String>) -> bool {
    let op_name = detail.rsplit("::").next().unwrap_or(detail);
    let required_paths = if TWO_PATH_FS_FUNCS.contains(&op_name) {
        2
    } else {
        1
    };
    if call.args.len() < required_paths {
        return false;
    }
    call.args
        .iter()
        .take(required_paths)
        .all(|arg| expr_derived_from_bound(arg, bound))
}

struct FsScanVisitor<'a> {
    file: &'a str,
    scope_stack: Vec<String>,
    imports: FsImports,
    allowed_fns: &'a BTreeSet<(String, String)>,
    matched_scoped_fns: BTreeSet<(String, String)>,
    unrooted_bound_vars: Vec<BTreeSet<String>>,
    inside_bound_open_options: bool,
    violations: Vec<FsViolation>,
}

impl FsScanVisitor<'_> {
    fn current_fn(&self) -> String {
        if self.scope_stack.is_empty() {
            "<top-level>".to_string()
        } else {
            self.scope_stack.join("::")
        }
    }

    fn record_scoped_allowed(&mut self) -> bool {
        let key = (self.file.to_string(), self.current_fn());
        if self.allowed_fns.contains(&key) {
            self.matched_scoped_fns.insert(key);
            true
        } else {
            false
        }
    }

    fn current_unrooted_bound(&self) -> Option<&BTreeSet<String>> {
        self.unrooted_bound_vars.last()
    }

    fn allows_raw_save(&self) -> bool {
        TAG_FUNNEL_FILES.contains(&self.file)
    }
}

impl<'ast> Visit<'ast> for FsScanVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        let saved = self.imports.clone();
        if let Some((_, items)) = &node.content {
            for item in items {
                if let Item::Use(u) = item {
                    self.imports.collect(&u.tree, &[]);
                }
            }
        }
        visit::visit_item_mod(self, node);
        self.imports = saved;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if is_cfg_test(&node.attrs) {
            return;
        }
        let saved = self.imports.clone();
        for stmt in &node.block.stmts {
            if let syn::Stmt::Item(Item::Use(u)) = stmt {
                self.imports.collect(&u.tree, &[]);
            }
        }
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_item_fn(self, node);
        self.scope_stack.pop();
        self.imports = saved;
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        if is_cfg_test(&node.attrs) {
            return;
        }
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
        if is_cfg_test(&node.attrs) {
            return;
        }
        let saved = self.imports.clone();
        for stmt in &node.block.stmts {
            if let syn::Stmt::Item(Item::Use(u)) = stmt {
                self.imports.collect(&u.tree, &[]);
            }
        }
        self.scope_stack.push(node.sig.ident.to_string());
        visit::visit_impl_item_fn(self, node);
        self.scope_stack.pop();
        self.imports = saved;
    }

    fn visit_local(&mut self, node: &'ast Local) {
        if let Some(init) = &node.init
            && let Some(bound) = self.unrooted_bound_vars.last_mut()
            && expr_derived_from_bound(&init.expr, bound)
        {
            collect_pat_idents(&node.pat, bound);
        }
        visit::visit_local(self, node);
    }

    fn visit_expr_if(&mut self, node: &'ast ExprIf) {
        if let Expr::Let(expr_let) = &*node.cond
            && let Some(bound) = self.unrooted_bound_vars.last()
            && expr_derived_from_bound(&expr_let.expr, bound)
        {
            let mut then_bound = bound.clone();
            collect_pat_idents(&expr_let.pat, &mut then_bound);
            self.visit_expr(&node.cond);
            self.unrooted_bound_vars.push(then_bound);
            self.visit_block(&node.then_branch);
            self.unrooted_bound_vars.pop();
            if let Some((_, else_expr)) = &node.else_branch {
                self.visit_expr(else_expr);
            }
            return;
        }
        visit::visit_expr_if(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        // Calls wrapped by `gate::unrooted(...)` or `gated_fs::unrooted*(...)` enforce the
        // UNROOTED allowlist at runtime on their path argument. Still visit every non-callback
        // argument normally, and inside a closure callback permit raw fs ops only when every path
        // argument is derived from the closure's bound path parameter.
        if is_gated_unrooted_call(node) && !node.args.is_empty() {
            let last_idx = node.args.len() - 1;
            for (idx, arg) in node.args.iter().enumerate() {
                if idx < last_idx {
                    self.visit_expr(arg);
                    continue;
                }
                match arg {
                    // Direct function pointer such as `std::fs::remove_file`: receives only the
                    // allowlist-checked path from `unrooted`.
                    Expr::Path(_) => {}
                    Expr::Closure(closure) => {
                        let mut bound = BTreeSet::new();
                        for input in &closure.inputs {
                            collect_pat_idents(input, &mut bound);
                        }
                        self.unrooted_bound_vars.push(bound);
                        self.visit_expr(&closure.body);
                        self.unrooted_bound_vars.pop();
                    }
                    other => self.visit_expr(other),
                }
            }
            return;
        }
        if let Expr::Path(ep) = &*node.func
            && let Some(detail) = classify_fs_call_path(&ep.path, &self.imports)
        {
            let allowed_by_unrooted = self
                .current_unrooted_bound()
                .is_some_and(|bound| fs_op_bound_to_unrooted_param(node, &detail, bound));
            if !allowed_by_unrooted && !self.record_scoped_allowed() {
                self.violations.push(FsViolation {
                    file: self.file.to_string(),
                    enclosing_fn: self.current_fn(),
                    detail,
                });
            }
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if method == "open"
            && is_open_options_root(&node.receiver, &self.imports)
            && self.current_unrooted_bound().is_some_and(|bound| {
                node.args
                    .first()
                    .is_some_and(|arg| expr_derived_from_bound(arg, bound))
            })
        {
            let prev = self.inside_bound_open_options;
            self.inside_bound_open_options = true;
            self.visit_expr(&node.receiver);
            self.inside_bound_open_options = prev;
            for arg in &node.args {
                self.visit_expr(arg);
            }
            return;
        }
        if matches!(method.as_str(), "save_to_handle" | "save_fixture") && !self.allows_raw_save() {
            self.violations.push(FsViolation {
                file: self.file.to_string(),
                enclosing_fn: self.current_fn(),
                detail: format!("TagFile::{method} outside the tag funnel"),
            });
        }
        if matches!(method.as_str(), "create" | "create_new" | "write" | "append")
            && node.args.first().is_some_and(is_true_lit)
            && is_open_options_root(&node.receiver, &self.imports)
            && !self.inside_bound_open_options
            && !self.record_scoped_allowed()
        {
            self.violations.push(FsViolation {
                file: self.file.to_string(),
                enclosing_fn: self.current_fn(),
                detail: format!("OpenOptions::{method}(true)"),
            });
        }
        visit::visit_expr_method_call(self, node);
    }
}

fn scan_product_source_with_matches(
    rel_path: &str,
    source: &str,
) -> (Vec<FsViolation>, BTreeSet<(String, String)>) {
    let parsed = syn::parse_file(source).unwrap_or_else(|err| {
        panic!("failed to parse {rel_path}: {err}");
    });
    let mut imports = FsImports::default();
    for item in &parsed.items {
        if let Item::Use(u) = item {
            imports.collect(&u.tree, &[]);
        }
    }
    let allowed_fns: BTreeSet<(String, String)> = ALLOWED_SCOPED_FUNCTIONS
        .iter()
        .map(|(f, func, _)| ((*f).to_string(), (*func).to_string()))
        .collect();
    let mut visitor = FsScanVisitor {
        file: rel_path,
        scope_stack: Vec::new(),
        imports,
        allowed_fns: &allowed_fns,
        matched_scoped_fns: BTreeSet::new(),
        unrooted_bound_vars: Vec::new(),
        inside_bound_open_options: false,
        violations: Vec::new(),
    };
    visitor.visit_file(&parsed);
    (visitor.violations, visitor.matched_scoped_fns)
}

fn scan_product_source(rel_path: &str, source: &str) -> Vec<FsViolation> {
    scan_product_source_with_matches(rel_path, source).0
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
fn octo_product_code_has_no_ungated_filesystem_mutations() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let octo_src = crate_dir
        .parent()
        .expect("under crates/")
        .join("octo")
        .join("src");
    assert!(octo_src.is_dir(), "expected {}", octo_src.display());

    let allowlist: BTreeSet<&str> = ALLOWED_NON_ROOTED_MODULES
        .iter()
        .map(|(path, _reason)| *path)
        .collect();

    let mut files = Vec::new();
    collect_rs_files(&octo_src, &mut files);

    let mut violations = Vec::new();
    let mut seen_non_rooted_modules: BTreeSet<String> = BTreeSet::new();
    let mut matched_scoped_fns: BTreeSet<(String, String)> = BTreeSet::new();
    for file in files {
        let rel = file
            .strip_prefix(&octo_src)
            .expect("under octo/src")
            .to_string_lossy()
            .replace('\\', "/");
        if is_test_only_file(&rel) {
            continue;
        }
        if allowlist.contains(rel.as_str()) {
            seen_non_rooted_modules.insert(rel);
            continue;
        }
        let source = fs::read_to_string(&file).unwrap_or_else(|err| panic!("failed to read {rel}: {err}"));
        let (file_violations, file_scoped) = scan_product_source_with_matches(&rel, &source);
        violations.extend(file_violations);
        matched_scoped_fns.extend(file_scoped);
    }

    assert!(
        violations.is_empty(),
        "raw filesystem mutations found outside reviewed non-rooted modules:\n{}",
        violations
            .iter()
            .map(|v| format!("  {}: {} in {}", v.file, v.detail, v.enclosing_fn))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let stale_modules: Vec<&str> = ALLOWED_NON_ROOTED_MODULES
        .iter()
        .map(|(path, _)| *path)
        .filter(|path| !seen_non_rooted_modules.contains(*path))
        .collect();
    assert!(
        stale_modules.is_empty(),
        "stale entries in ALLOWED_NON_ROOTED_MODULES (file missing):\n{}",
        stale_modules.join("\n")
    );

    let stale_scoped: Vec<String> = ALLOWED_SCOPED_FUNCTIONS
        .iter()
        .filter(|(file, func, _)| !matched_scoped_fns.contains(&((*file).to_string(), (*func).to_string())))
        .map(|(file, func, _)| format!("  {file}: {func}"))
        .collect();
    assert!(
        stale_scoped.is_empty(),
        "stale entries in ALLOWED_SCOPED_FUNCTIONS (no raw fs mutation matched):\n{}",
        stale_scoped.join("\n")
    );
}

#[test]
fn gated_ops_scan_rejects_every_forbidden_mutation_and_ignores_prose() {
    let cases = [
        ("raw_rename", "fn f() { let _ = std::fs::rename(\"a\", \"b\"); }"),
        (
            "raw_create_dir_all",
            "fn f() { let _ = std::fs::create_dir_all(\"a\"); }",
        ),
        (
            "raw_fs_write",
            "use std::fs;\nfn f() { let _ = fs::write(\"a\", b\"x\"); }",
        ),
        (
            "raw_open_options_create",
            "use std::fs::OpenOptions;\nfn f() { let _ = OpenOptions::new().create(true).write(true).open(\"a\"); }",
        ),
        (
            "raw_file_options_write",
            "fn f() { let _ = std::fs::File::options().write(true).open(\"a\"); }",
        ),
        (
            "imported_file_options_create",
            "use std::fs::File;\nfn f() { let _ = File::options().create(true).write(true).open(\"a\"); }",
        ),
        (
            "fs_alias_file_options_append",
            "use std::fs;\nfn f() { let _ = fs::File::options().append(true).open(\"a\"); }",
        ),
        (
            "tokio_file_options_write",
            "async fn f() { let _ = tokio::fs::File::options().write(true).open(\"a\").await; }",
        ),
        (
            "raw_dir_builder_new",
            "fn f() { let mut b = std::fs::DirBuilder::new(); let _ = b.create(\"a\"); }",
        ),
        (
            "imported_dir_builder_new",
            "use std::fs::DirBuilder;\nfn f() { let _ = DirBuilder::new().create(\"a\"); }",
        ),
        (
            "fs_alias_dir_builder_new",
            "use std::fs;\nfn f() { let _ = fs::DirBuilder::new().create(\"a\"); }",
        ),
        (
            "tokio_dir_builder_new",
            "async fn f() { let _ = tokio::fs::DirBuilder::new().create(\"a\").await; }",
        ),
        (
            "raw_unix_symlink",
            "fn f() { let _ = std::os::unix::fs::symlink(\"a\", \"b\"); }",
        ),
        (
            "raw_tokio_symlink",
            "async fn f() { let _ = tokio::fs::symlink(\"a\", \"b\").await; }",
        ),
        (
            "raw_remove_dir_all",
            "fn f() { let _ = std::fs::remove_dir_all(\"a\"); }",
        ),
    ];
    for (name, src) in cases {
        let found = scan_product_source("services/common/fixture_module.rs", src);
        assert!(
            !found.is_empty(),
            "forbidden op fixture '{name}' unexpectedly passed the gated-ops scan"
        );
    }

    let prose_and_cfg_test = r#"
        /// Documentation mentions std::fs::rename, create_dir_all, fs::write, OpenOptions::new().create(true),
        /// std::os::unix::fs::symlink, tokio::fs::symlink, and std::fs::remove_dir_all.
        fn safe_fn() -> &'static str {
            "std::fs::rename std::fs::remove_dir_all"
        }

        #[cfg(test)]
        mod tests {
            fn helper() {
                let _ = std::fs::rename("a", "b");
            }
        }
    "#;
    let prose_found = scan_product_source("services/common/fixture_module.rs", prose_and_cfg_test);
    assert!(
        prose_found.is_empty(),
        "comments, strings, and #[cfg(test)] must pass the gated-ops scan, got: {prose_found:?}"
    );
}

#[test]
fn gated_ops_scan_rejects_raw_spotiflac_calls_and_non_staging_removes() {
    let spotiflac_mkdir = "fn f() { let _ = std::fs::create_dir_all(\"/music/.octo-incoming/spotiflac\"); }";
    assert!(
        !scan_product_source("services/spotiflac/mod.rs", spotiflac_mkdir).is_empty(),
        "raw create_dir_all in services/spotiflac must fail"
    );

    let spotiflac_chmod =
        "fn f(p: std::fs::Permissions) { let _ = std::fs::set_permissions(\"/music\", p); }";
    assert!(
        !scan_product_source("services/spotiflac/mod.rs", spotiflac_chmod).is_empty(),
        "raw set_permissions in services/spotiflac must fail"
    );

    let gated_staging_discard = r#"
        fn discard_rejected_download_with_pass(passes: &PassSet, landed: &std::path::Path) {
            let _ = gated_fs::remove_file(passes, landed);
        }
    "#;
    assert!(
        scan_product_source(
            "services/soulseek/soulseek_download_service.rs",
            gated_staging_discard
        )
        .is_empty(),
        "gated staging discard via gated_fs::remove_file must pass"
    );

    let raw_remove_outside_staging = r#"
        fn discard_rejected_download_with_pass(passes: &PassSet, landed: &std::path::Path, other: &std::path::Path) {
            let _ = gated_fs::remove_file(passes, landed);
            let _ = std::fs::remove_file(other);
        }
    "#;
    assert!(
        !scan_product_source(
            "services/soulseek/soulseek_download_service.rs",
            raw_remove_outside_staging
        )
        .is_empty(),
        "raw std::fs::remove_file added beside a staging discard must fail"
    );

    let unrooted_bound_ok = r#"
        fn safe_unrooted(path: &std::path::Path) {
            let _ = gated_fs::unrooted_sync(path, |p| {
                if let Some(dir) = p.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::OpenOptions::new().create(true).append(true).open(p)
            });
            let _ = gated_fs::unrooted_sync(path, std::fs::remove_file);
        }
    "#;
    assert!(
        scan_product_source("services/common/fixture_module.rs", unrooted_bound_ok).is_empty(),
        "unrooted callback operating strictly on its bound path parameter must pass"
    );

    let unrooted_smuggled_closure = r#"
        fn bad_unrooted_closure(path: &std::path::Path) {
            let _ = gated_fs::unrooted_sync(path, |_| std::fs::remove_file("/music/escape.flac"));
        }
    "#;
    assert!(
        !scan_product_source("services/common/fixture_module.rs", unrooted_smuggled_closure).is_empty(),
        "raw fs op on non-bound path inside unrooted closure must fail"
    );

    let unrooted_smuggled_rename = r#"
        fn bad_unrooted_rename(path: &std::path::Path) {
            let _ = gated_fs::unrooted_sync(path, |p| std::fs::rename(p, "/music/escape.flac"));
        }
    "#;
    assert!(
        !scan_product_source("services/common/fixture_module.rs", unrooted_smuggled_rename).is_empty(),
        "two-path rename with non-bound destination inside unrooted closure must fail"
    );

    let unrooted_smuggled_arg = r#"
        fn bad_unrooted_arg(path: &std::path::Path) {
            let _ = gated_fs::unrooted_sync(
                {
                    let _ = std::fs::write("/music/escape.flac", b"x");
                    path
                },
                std::fs::remove_file,
            );
        }
    "#;
    assert!(
        !scan_product_source("services/common/fixture_module.rs", unrooted_smuggled_arg).is_empty(),
        "raw fs op smuggled inside unrooted path argument must fail"
    );
}

#[test]
fn gated_ops_scan_rejects_write_and_append_opens_and_raw_saves() {
    for (name, src) in [
        (
            "write_true",
            "use std::fs::OpenOptions;\nfn f() { let _ = OpenOptions::new().write(true).open(\"a\"); }",
        ),
        (
            "append_true",
            "fn f() { let _ = std::fs::OpenOptions::new().append(true).open(\"a\"); }",
        ),
        (
            "raw_save",
            "fn f(t: &mut TagFile, h: &mut Handle) { let _ = t.save_to_handle(h); }",
        ),
        (
            "fixture_save",
            "fn f(t: &mut TagFile) { let _ = t.save_fixture(); }",
        ),
    ] {
        assert!(
            !scan_product_source("services/common/fixture_module.rs", src).is_empty(),
            "{name} passed the scan"
        );
    }
    let funnel = "fn f(t: &mut TagFile, h: &mut Staged) { let _ = t.save_to_handle(h); }";
    assert!(scan_product_source("services/gate/tag_commit.rs", funnel).is_empty());
}

#[test]
fn the_scoped_allowlist_names_no_music_root_writer_in_octo_mode() {
    // Navidrome-only writers return before writing in Octo mode, and trash writers are the
    // listed follow-up; nothing else on the list may reach a music root.
    let navidrome_only: Vec<&str> = ALLOWED_SCOPED_FUNCTIONS
        .iter()
        .filter(|(_, _, reach)| *reach == Reach::NavidromeOnly)
        .map(|(_, func, _)| *func)
        .collect();
    assert_eq!(navidrome_only, ["Stamper::bump_on"]);
    for removed in [
        "LibraryActionQuarantine::try_move",
        "LibraryActionQuarantine::restore",
        "LibraryActionQuarantine::sweep_folder",
        "rename_new",
        "copy_new",
        "LyricsSidecarWriter::restore",
        "LyricsSidecarWriter::write_file",
    ] {
        assert!(
            !ALLOWED_SCOPED_FUNCTIONS
                .iter()
                .any(|(_, func, _)| *func == removed),
            "{removed} is back on the allowlist"
        );
    }
    let octo_source = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../octo/src/services/library/stamp_written.rs"),
    )
    .expect("stamp_written.rs");
    assert_eq!(
        octo_source.matches("if self.octo {").count(),
        2,
        "Stamper::stamp and Stamper::stamp_with_pass must return before writing in Octo mode"
    );
}

#[test]
fn no_file_that_holds_a_library_job_waits_for_music_passes() {
    // `begin_job` holds the library write gate exclusive and `on_music_passes` takes a write
    // share of the same lock, so a save routed through it inside a job never starts. A file that
    // holds a job takes its passes before `begin_job` instead.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../octo/src");
    let mut folders = vec![root.clone()];
    let mut both = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("a source folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "tests.rs" {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("a source file");
            if source.contains(".begin_job(") && source.contains("on_music_passes(") {
                both.push(path.strip_prefix(&root).unwrap_or(&path).display().to_string());
            }
        }
    }
    assert!(
        both.is_empty(),
        "these files hold a library job and call on_music_passes: {both:?}"
    );
}
