//! The Family pages' flow for bringing music, leaving and joining, run in Node from
//! `wwwroot/admin/tests/family_flow.test.mjs`, and the shared words for bringing music in
//! `docs/import-guide.json` and `docs/import-words.json`, each the one its `.sha256` pin names
//! (the apps pin the same hashes).

use sha2::{Digest, Sha256};

fn repo(path: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}

fn lf_text(path: &str) -> String {
    let text = std::fs::read_to_string(repo(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    text.strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n")
}

#[test]
fn the_family_flow_page_test_passes_in_node() {
    let node = std::process::Command::new("node").arg("--version").output();
    if !node.is_ok_and(|out| out.status.success()) {
        assert!(
            std::env::var_os("CI").is_none(),
            "node is not installed, and CI must run wwwroot/admin/tests/family_flow.test.mjs"
        );
        eprintln!("node is not installed; the Family flow page test is skipped");
        return;
    }
    let out = std::process::Command::new("node")
        .current_dir(repo(""))
        .arg("--test")
        .arg(repo("wwwroot/admin/tests/family_flow.test.mjs"))
        .output()
        .expect("node ran");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_import_words_are_the_ones_their_pins_name() {
    for path in [
        "docs/import-guide.json",
        "docs/import-words.json",
        "docs/import-guide.ru.json",
        "docs/import-words.ru.json",
    ] {
        let text = lf_text(path);
        serde_json::from_str::<serde_json::Value>(&text)
            .unwrap_or_else(|e| panic!("{path} is not JSON: {e}"));
        let pin = lf_text(&format!("{path}.sha256"));
        assert_eq!(
            hex::encode(Sha256::digest(text.as_bytes())),
            pin.trim(),
            "{path} changed: pin its new hash in {path}.sha256, and copy both files to the apps"
        );
    }
}
