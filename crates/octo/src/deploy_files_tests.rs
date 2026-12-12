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

/// The graph the image carries, pinned, with its license. Fails without the change because
/// there is no music-graph.pin.
#[test]
fn the_music_graph_pin_names_a_public_release_asset_and_its_sha256() {
    let pin = repo_file("music-graph.pin");
    let value = |key: &str| {
        pin.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .map(str::to_string)
            .unwrap_or_else(|| panic!("music-graph.pin has no {key}"))
    };
    let url = value("URL=");
    assert!(
        url.starts_with("https://github.com/winters27/octo/releases/download/music-graph-"),
        "{url}"
    );
    assert!(url.ends_with("/octo-music-graph-v1.octograph"), "{url}");
    let sha = value("SHA256=");
    assert_eq!(sha.len(), 64, "{sha}");
    assert!(
        sha.chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "{sha}"
    );
    assert_eq!(
        sha,
        "93fbc131ebc97642ca814ccf94d098f86059b8e2801df4b4401b68dfd710cc0a"
    );
    let built = value("BUILT=");
    assert!(
        chrono::NaiveDate::parse_from_str(&built, "%Y-%m-%d").is_ok(),
        "{built}"
    );
    assert_eq!(
        built, "2026-12-12",
        "the UTC day of the pinned graph's own build time (builtUnixS 1797052830)"
    );
    assert_eq!(value("LICENSE="), "CC-BY-NC-4.0");
    let keys: Vec<&str> = pin
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('=').map(|(key, _)| key))
        .collect();
    assert_eq!(keys, ["URL", "SHA256", "BUILT", "LICENSE"], "the pin's lines");
}

/// The image puts the graph where the server looks, above the binary in a linked layer with
/// fixed file times, with its license beside it, and both ends of the release requirement are
/// in place. Fails without the change because the Dockerfile has no musicgraph stage.
#[test]
fn the_image_carries_the_music_graph_above_the_binary_where_the_server_looks() {
    use crate::services::radio::open_music_graph_store::{BUNDLED_GRAPH_FILE, GRAPH_FILENAME};
    let dockerfile = repo_file("Dockerfile");
    assert!(dockerfile.contains("FROM debian:bookworm-slim AS musicgraph"));
    assert!(dockerfile.contains("ARG MUSIC_GRAPH_REQUIRED=0"));
    assert!(dockerfile.contains(r#"if [ "$MUSIC_GRAPH_REQUIRED" = 1 ]; then"#));
    assert!(dockerfile.contains("COPY VERSION music-graph.pin music-graph-dat[a] /graph/"));
    assert!(
        dockerfile.contains("sha256sum -c --strict --status -"),
        "a second, badly formed checksum line fails the check instead of being skipped"
    );
    assert!(dockerfile.contains(r#"find /out -exec touch -h -d "$built 00:00:00 UTC" {} +"#));
    assert!(dockerfile.contains(&format!("/out/{BUNDLED_GRAPH_FILE}")));
    assert!(dockerfile.contains(&format!("file={GRAPH_FILENAME}")));
    assert!(dockerfile.contains("/out/licenses/Octo-Music-Graph.txt"));
    assert!(
        dockerfile
            .contains(r#""Licensed under CC BY-NC 4.0 (https://creativecommons.org/licenses/by-nc/4.0/):""#)
    );
    assert!(dockerfile.contains(r#""free for noncommercial use with credit to Octo.""#));

    let last_stage: Vec<&str> = dockerfile
        .rsplit("\nFROM ")
        .next()
        .expect("a stage")
        .lines()
        .map(str::trim)
        .collect();
    let at = |line: &str| {
        last_stage
            .iter()
            .position(|l| *l == line)
            .unwrap_or_else(|| panic!("the runtime stage has no `{line}`"))
    };
    let installs = last_stage
        .iter()
        .position(|l| l.starts_with("RUN apt-get update"))
        .expect("the runtime install layer");
    let graph = at("COPY --link --from=musicgraph /out/ /app/");
    let binary = at("COPY --from=build /out/octo /app/octo");
    assert!(
        installs < graph && graph < binary,
        "the graph layer sits after the install layer ({installs}) and before the binary ({binary}), not at {graph}"
    );
}

/// Release builds fail without the graph, keyed on the octo image itself, with words that say
/// what to do; compose passes the override through; the file never lands in git. Fails
/// without the change because docker.yml has no music-graph job.
#[test]
fn ci_requires_the_pinned_music_graph_for_the_octo_image_and_compose_passes_the_override() {
    let workflow = repo_file(".github/workflows/docker.yml");
    assert!(workflow.contains("needs: [versions, checks, places, music-graph]"));
    assert!(workflow.contains("music-graph.pin"));
    assert!(workflow.contains("sha256sum -c --strict -"));
    assert!(
        workflow.contains("::error::The Octo Music Graph release asset at $url could not be downloaded.")
    );
    let lines: Vec<&str> = workflow.lines().map(str::trim).collect();
    assert!(
        lines.contains(&"${{ matrix.image.name == 'octo' && 'MUSIC_GRAPH_REQUIRED=1' || '' }}"),
        "the line that turns the requirement on for the octo image"
    );
    let fetch = lines
        .iter()
        .position(|l| *l == "- name: Fetch the music graph")
        .expect("the fetch step");
    assert_eq!(lines[fetch + 1], "if: matrix.image.name == 'octo'");
    assert!(
        !lines.iter().any(|l| l.starts_with("graph:")),
        "no second matrix flag to drift"
    );
    for compose in ["docker-compose.yml", "deploy/cloud/docker-compose.yml"] {
        assert!(
            repo_file(compose)
                .lines()
                .any(|line| line.trim() == "OCTO_MUSIC_GRAPH_FILE: ${OCTO_MUSIC_GRAPH_FILE:-}"),
            "{compose} passes OCTO_MUSIC_GRAPH_FILE through"
        );
    }
    let ignore = repo_file(".gitignore");
    assert!(ignore.lines().any(|line| line.trim() == "/music-graph-data/"));
}
