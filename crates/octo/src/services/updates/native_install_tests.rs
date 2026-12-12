use super::*;

fn release_folder() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    std::fs::write(dir.path().join("octo"), b"\x7fELF").unwrap();
    dir
}

#[test]
fn the_marker_beside_the_binary_makes_a_native_install() {
    let dir = release_folder();
    assert_eq!(NativeInstall::in_dir(dir.path(), "x86_64"), None);
    std::fs::write(dir.path().join(MARKER), "Octo for Linux").unwrap();
    assert_eq!(
        NativeInstall::in_dir(dir.path(), "x86_64"),
        Some(NativeInstall {
            dir: dir.path().to_path_buf(),
            arch: Some("amd64"),
        })
    );
}

#[test]
fn a_folder_named_like_the_marker_is_not_one() {
    let dir = release_folder();
    std::fs::create_dir(dir.path().join(MARKER)).unwrap();
    assert_eq!(NativeInstall::in_dir(dir.path(), "x86_64"), None);
}

#[test]
fn the_image_folder_has_no_marker() {
    // The image's /app as the Dockerfile lays it out: the binary, wwwroot/, Assets/, data/.
    let dir = release_folder();
    for folder in ["wwwroot", "Assets", "data", "config", "downloads"] {
        std::fs::create_dir(dir.path().join(folder)).unwrap();
    }
    assert_eq!(NativeInstall::in_dir(dir.path(), "aarch64"), None);
}

#[test]
fn this_test_binary_is_not_a_native_install() {
    assert_eq!(NativeInstall::detect(), None);
}

#[test]
fn each_cpu_takes_its_release_file() {
    assert_eq!(NativeInstall::release_arch("x86_64"), Some("amd64"));
    assert_eq!(NativeInstall::release_arch("aarch64"), Some("arm64"));
    assert_eq!(NativeInstall::release_arch("arm"), None);
    assert_eq!(NativeInstall::release_arch("riscv64"), None);
}

#[test]
fn the_update_downloads_checks_replaces_and_restarts_in_order() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: Some("arm64"),
    };
    let update = install.update("winters27/octo", "2026.11.20").unwrap();
    assert_eq!(
        update.files,
        [
            "octo-2026.11.20-linux-arm64.tar.gz",
            "octo-yt-dlp-shim-2026.11.20.tar.gz",
            "SHA256SUMS"
        ]
    );
    assert_eq!(
        update.download,
        "https://github.com/winters27/octo/releases/download/2026.11.20/"
    );
    assert_eq!(
        update.command,
        [
            r#"cd "$(mktemp -d)" &&"#,
            "base=https://github.com/winters27/octo/releases/download/2026.11.20 &&",
            r#"curl -fLO "$base/octo-2026.11.20-linux-arm64.tar.gz" &&"#,
            r#"curl -fLO "$base/octo-yt-dlp-shim-2026.11.20.tar.gz" &&"#,
            r#"curl -fLO "$base/SHA256SUMS" &&"#,
            "sha256sum -c --ignore-missing SHA256SUMS &&",
            "tar -xzf octo-2026.11.20-linux-arm64.tar.gz &&",
            "tar -xzf octo-yt-dlp-shim-2026.11.20.tar.gz &&",
            "rm -rf /opt/octo.previous &&",
            "mv /opt/octo /opt/octo.previous &&",
            "mv octo-2026.11.20-linux-arm64 /opt/octo &&",
            "cp octo-yt-dlp-shim-2026.11.20/*.py /opt/octo-yt-dlp-shim/ &&",
            "cp octo-yt-dlp-shim-2026.11.20/requirements.txt /opt/octo-yt-dlp-shim/ &&",
            "rm -f octo-2026.11.20-linux-arm64.tar.gz &&",
            "rm -f octo-yt-dlp-shim-2026.11.20.tar.gz SHA256SUMS &&",
            "rm -rf octo-yt-dlp-shim-2026.11.20 &&",
            "cd /opt/octo-yt-dlp-shim &&",
            "venv/bin/pip install -r requirements.txt &&",
            "mkdir -p /etc/systemd/system/octo.service.d &&",
            "cd /etc/systemd/system/octo.service.d &&",
            "t=glibc.malloc.mmap_threshold=131072 &&",
            r#"printf '[Service]\nEnvironment=GLIBC_TUNABLES=%s\n' "$t" > memory.conf &&"#,
            "systemctl daemon-reload &&",
            "systemctl restart octo-yt-dlp-shim octo",
        ]
        .join("\n")
    );
}

#[test]
fn every_line_of_the_command_is_short_enough_to_read_on_the_card() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: Some("amd64"),
    };
    let command = install.update("winters27/octo", "2026.11.20.1").unwrap().command;
    for line in command.lines() {
        assert!(line.len() <= 80, "{} characters: {line}", line.len());
    }
}

/// The command as a shell runs it: every step in order, and a failed step stops the rest.
#[cfg(unix)]
#[test]
fn a_failed_step_stops_every_step_after_it() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: Some("amd64"),
    };
    let command = install.update("winters27/octo", "2026.11.20").unwrap().command;
    // Each command only says it ran; the checksum check fails.
    let stubs = r#"
        mktemp() { echo /tmp; }
        curl() { echo "curl $*"; }
        sha256sum() { echo "sha256sum $*"; return 1; }
        tar() { echo "tar $*"; }
        rm() { echo "rm $*"; }
        mv() { echo "mv $*"; }
        cp() { echo "cp $*"; }
        systemctl() { echo "systemctl $*"; }
    "#;
    let output = std::process::Command::new("bash")
        .arg("-c")
        .arg(format!("{stubs}\n{command}"))
        .output()
        .expect("bash runs");
    let ran = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success());
    assert!(
        ran.contains("curl -fLO https://github.com/winters27/octo/releases/download/2026.11.20/SHA256SUMS"),
        "{ran}"
    );
    assert!(ran.contains("sha256sum -c --ignore-missing SHA256SUMS"), "{ran}");
    for never in ["tar ", "rm ", "mv ", "cp ", "systemctl "] {
        assert!(!ran.contains(never), "{never} ran after the failed check: {ran}");
    }
}

#[test]
fn a_folder_with_a_space_is_quoted() {
    let install = NativeInstall {
        dir: PathBuf::from("/srv/my octo"),
        arch: Some("amd64"),
    };
    let command = install.update("winters27/octo", "2026.11.20").unwrap().command;
    assert!(command.contains(
        "rm -rf '/srv/my octo.previous' &&\nmv '/srv/my octo' '/srv/my octo.previous' &&\nmv octo-2026.11.20-linux-amd64 '/srv/my octo' &&"
    ));
    assert_eq!(quote("it's"), r"'it'\''s'");
}

#[test]
fn the_update_writes_the_memory_drop_in_and_reloads_before_its_restart() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: Some("amd64"),
    };
    let command = install.update("winters27/octo", "2026.11.20").unwrap().command;
    let lines: Vec<&str> = command.lines().collect();
    let at = |wanted: &str| -> usize {
        let found: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim_end_matches(" &&") == wanted)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(found.len(), 1, "{wanted} once in {command}");
        found[0]
    };
    let restart = at("systemctl restart octo-yt-dlp-shim octo");
    let mut last = 0;
    for wanted in MEMORY_DROP_IN.iter().copied().chain(["systemctl daemon-reload"]) {
        let index = at(wanted);
        assert!(
            index > last && index < restart,
            "{wanted} in order, before the restart: {command}"
        );
        assert!(lines[index].ends_with(" &&"), "{}", lines[index]);
        last = index;
    }
}

/// The drop-in as bash writes it, in a folder of the test's own.
#[cfg(unix)]
#[test]
fn the_drop_in_holds_the_line_systemd_reads() {
    let folder = tempfile::tempdir().expect("a temp dir");
    let script = format!(
        "cd '{}' && {} && {}",
        folder.path().display(),
        MEMORY_DROP_IN[2],
        MEMORY_DROP_IN[3]
    );
    let status = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .status()
        .expect("bash runs");
    assert!(status.success());
    let written = std::fs::read_to_string(folder.path().join("memory.conf")).expect("the drop-in");
    assert_eq!(
        written,
        "[Service]\nEnvironment=GLIBC_TUNABLES=glibc.malloc.mmap_threshold=131072\n"
    );
}

/// The README's lines from the first one starting with `from` up to the next one starting with
/// `to`.
fn readme_part<'a>(readme: &'a str, from: &str, to: &str) -> Vec<&'a str> {
    let mut lines = readme.lines().skip_while(|line| !line.starts_with(from));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("no README line starts with {from}"));
    std::iter::once(first)
        .chain(lines.take_while(|line| !line.starts_with(to)))
        .collect()
}

#[test]
fn the_readmes_install_and_update_steps_write_the_memory_drop_in() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{} reads: {e}", path.display()));
    let at = |part: &[&str], wanted: &str| -> usize {
        let found: Vec<usize> = part
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim() == wanted)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(found.len(), 1, "{wanted} once in {part:?}");
        found[0]
    };

    let install = readme_part(&readme, "**Install** on Debian", "Then open");
    let reload = at(
        &install,
        "systemctl daemon-reload && systemctl enable --now octo-yt-dlp-shim octo",
    );
    for line in MEMORY_DROP_IN {
        assert!(at(&install, line) < reload, "{line} before the install's reload");
    }

    let update = readme_part(&readme, "**Updating:**", "`/var/lib/octo` stays");
    let restart = update
        .iter()
        .position(|line| line.contains("`systemctl restart octo-yt-dlp-shim octo`"))
        .expect("the update's restart step");
    for line in MEMORY_DROP_IN.iter().copied().chain(["systemctl daemon-reload"]) {
        assert!(at(&update, line) < restart, "{line} before the update's restart");
    }
}

#[test]
fn a_cpu_without_a_release_build_gets_no_steps() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: None,
    };
    assert_eq!(install.update("winters27/octo", "2026.11.20"), None);
}

/// T-R1h. Fails without the change because `install_kind_from` and `InstallKind` do not exist.
#[test]
fn the_marker_wins_then_the_image_variable_then_other() {
    assert_eq!(install_kind_from(true, Some("docker")), InstallKind::Native);
    assert_eq!(install_kind_from(true, None), InstallKind::Native);
    assert_eq!(install_kind_from(false, Some("docker")), InstallKind::Docker);
    assert_eq!(install_kind_from(false, Some(" docker\n")), InstallKind::Docker);
    assert_eq!(install_kind_from(false, None), InstallKind::Other);
    assert_eq!(install_kind_from(false, Some("")), InstallKind::Other);
    assert_eq!(install_kind_from(false, Some("podman")), InstallKind::Other);
    let spelled: Vec<&str> = [InstallKind::Native, InstallKind::Docker, InstallKind::Other]
        .into_iter()
        .map(InstallKind::as_str)
        .collect();
    assert_eq!(spelled, ["native", "docker", "other"]);
}
