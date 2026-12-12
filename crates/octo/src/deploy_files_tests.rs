//! The deploy files keep the app port in one place: the compose mapping and the variable the
//! dashboard reads both come from `OCTO_PORT`, the image names its install kind, and the
//! installer checks and prints the ports `.env` sets.

use std::path::PathBuf;

/// A file at the repository root.
fn repo_file(name: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("the repository root")
        .to_path_buf();
    std::fs::read_to_string(root.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// The comment lines of `text` as one run of prose: each `#` and the spaces around it taken off,
/// and the lines joined with spaces.
fn comment_prose(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix('#'))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

const OVERRIDE_WORDS: &str = "If you publish Octo on another port in docker-compose.override.yml, or run it with network_mode: host (then the port is 8080), set OCTO_PORT to that port too.";

/// T-R1n, compose. Fails without the change because the mapping is the fixed `"5274:8080"`.
#[test]
fn compose_publishes_and_passes_the_port_from_octo_port() {
    let compose = repo_file("docker-compose.yml");
    let lines: Vec<&str> = compose.lines().map(str::trim).collect();
    let mapping = lines
        .iter()
        .position(|line| *line == r#"- "${OCTO_PORT:-5274}:8080""#)
        .expect("the mapping reads OCTO_PORT");
    assert!(!lines.contains(&r#"- "5274:8080""#), "the fixed mapping is gone");
    assert!(
        mapping > 0 && lines[mapping - 1].starts_with('#'),
        "a comment sits right above the mapping"
    );
    assert!(
        lines.contains(&"OCTO_APP_PORT: ${OCTO_PORT:-5274}"),
        "the variable the dashboard reads"
    );
    let prose = comment_prose(&compose);
    assert!(
        prose.contains(
            "Change the outside port with OCTO_PORT in .env, not here, so the dashboard shows the right address for your apps."
        ),
        "the comment above the mapping"
    );
    assert!(
        prose.contains(OVERRIDE_WORDS),
        "the override and host networking words"
    );
}

/// T-R1n, `.env.example`. Fails without the change because it has no `OCTO_PORT` line.
#[test]
fn env_example_offers_octo_port_with_its_words() {
    let example = repo_file(".env.example");
    assert!(
        example.lines().any(|line| line.trim() == "OCTO_PORT="),
        "OCTO_PORT="
    );
    let prose = comment_prose(&example);
    assert!(prose.contains("The port your music apps use to reach Octo. Default 5274."));
    assert!(prose.contains(OVERRIDE_WORDS));
}

/// T-R1n, the image. Fails without the change because no stage sets `OCTO_INSTALL`.
#[test]
fn the_image_names_a_docker_install_in_its_final_stage() {
    let dockerfile = repo_file("Dockerfile");
    let last_stage = dockerfile.rsplit("\nFROM ").next().expect("a stage");
    assert!(
        last_stage
            .lines()
            .any(|line| line.trim() == "ENV OCTO_INSTALL=docker"),
        "{last_stage}"
    );
}

/// T-R1n, the installer. Fails without the change because it names 5274 seven times and checks
/// readiness on the dashboard's status route.
#[test]
fn the_installer_uses_the_ports_env_sets() {
    let installer = repo_file("install.sh");
    let fixed: Vec<&str> = installer.lines().filter(|line| line.contains("5274")).collect();
    assert_eq!(fixed, [r#"OCTO_PORT="$(existing OCTO_PORT 5274)""#]);
    assert!(installer.contains(r#"ADMIN_PORT="$(existing ADMIN_PORT 0)""#));
    assert!(
        !installer
            .lines()
            .any(|line| line.contains("http_code") && line.contains("/api/admin/status")),
        "a readiness check on the dashboard's status route"
    );
    assert!(
        installer.contains(r#""http://localhost:${OCTO_PORT}/rest/ping""#),
        "the readiness check"
    );
}

/// T-R1n, the update helper. Fails without the change because the refusal does not say where
/// port changes go.
#[test]
fn the_update_helper_says_where_port_changes_go() {
    let helper = repo_file("scripts/updater/octo-updater.sh");
    assert!(helper.contains("Port changes go in OCTO_PORT in .env."));
}
