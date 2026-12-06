//! Source pins: rules the code keeps that no behavior test can catch everywhere at once.

use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source folder") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn is_test_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.ends_with("_tests.rs")
        || name == "tests.rs"
        || name.starts_with("test_")
        || name == "test_support.rs"
}

/// Wait for lossless on play is read once, by the response builder, and everything else reads that
/// frozen value through `AppState::serve_lossless`: rows, the stream path, native answers, the
/// versions sheet and the heart coordinator decide alike until a restart. Every crate is read: the
/// setting is declared in octo-core, read once in octo-subsonic, and the dashboard's settings page
/// reads and saves it itself.
#[test]
fn wait_for_lossless_is_read_only_through_the_frozen_value() {
    let crates = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates folder")
        .to_path_buf();
    let allowed = [
        "octo/src/controllers/admin/settings.rs",
        "octo-core/src/settings/subsonic.rs",
        "octo-subsonic/src/subsonic_response_builder/mod.rs",
    ];
    let mut readers = Vec::new();
    for name in ["octo", "octo-core", "octo-subsonic"] {
        let mut files = Vec::new();
        rust_files(&crates.join(name).join("src"), &mut files);
        for file in files.iter().filter(|file| !is_test_file(file)) {
            let text = std::fs::read_to_string(file).expect("a source file");
            let relative = file.strip_prefix(&crates).expect("under the crates folder");
            let relative_unix = relative.to_string_lossy().replace('\\', "/");
            if allowed.contains(&relative_unix.as_str()) {
                continue;
            }
            for (number, line) in text.lines().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                if code.contains("wait_for_lossless_on_play") && !code.contains("#[cfg(test)]") {
                    readers.push(format!("{relative_unix}:{}", number + 1));
                }
            }
        }
    }
    assert!(
        readers.is_empty(),
        "read the frozen value (AppState::serve_lossless): {readers:?}"
    );
}

/// The allowed files hold only what they are allowed for: octo-subsonic reads the setting once,
/// where the builder freezes it.
#[test]
fn the_builder_reads_the_setting_once() {
    let builder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crates folder")
        .join("octo-subsonic/src/subsonic_response_builder/mod.rs");
    let text = std::fs::read_to_string(builder).expect("the builder");
    let reads = text
        .lines()
        .filter(|line| {
            line.split("//")
                .next()
                .unwrap_or("")
                .contains("wait_for_lossless_on_play")
        })
        .count();
    assert_eq!(reads, 1, "the builder freezes the setting in one place");
}

/// A panic before the state exists still leaves a note, and the note's folder is the one the
/// store uses: the hook goes in between the logger and the state, and the state gets the file.
#[test]
fn host_run_installs_the_panic_hook_between_logging_and_the_state() {
    let host = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/host.rs"))
        .expect("host.rs");
    let start = host.find("pub async fn run()").expect("run");
    let body: String = host
        .get(start..)
        .expect("the run body")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let init = body.find("logging::init(").expect("the logger starts");
    let hook = body.find("install_panic_hook(").expect("the hook is installed");
    let build = body.find("AppState::build(").expect("the state is built");
    assert!(init < hook, "the hook comes after the logger");
    assert!(hook < build, "the hook comes before the state");
    assert!(body.contains("set_log_file("), "the state gets the log file");
    assert!(body.contains("IngestMode::Startup"), "the start reads the notes");
    let close = body.find("close_after_drain(").expect("the stores shut down");
    let drain = body.find("drain_notes(").expect("panic notes drain at shutdown");
    assert!(close < drain, "panic notes drain after the stores shut down");
}

/// A panic on a runtime thread names and marks the thread quiet in its note.
#[test]
fn main_names_the_runtime_threads() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let main = std::fs::read_to_string(manifest.join("src/main.rs")).expect("main.rs");
    let runtime = std::fs::read_to_string(manifest.join("src/runtime.rs")).expect("runtime.rs");
    assert!(
        main.contains("set_thread_name(\"main\")"),
        "the main thread is named"
    );
    assert!(
        main.contains("octo::runtime::builder()"),
        "main builds the runtime through octo::runtime::builder"
    );
    assert!(
        runtime.contains("on_thread_start"),
        "worker and blocking-pool threads are configured as they start"
    );
    assert!(
        runtime.contains("set_thread_name("),
        "runtime threads are named as they start"
    );
    assert!(
        runtime.contains("mark_thread("),
        "runtime threads are marked quiet as they start"
    );
}
