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
            "cd /opt/octo-yt-dlp-shim &&",
            "venv/bin/pip install -r requirements.txt &&",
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
fn a_cpu_without_a_release_build_gets_no_steps() {
    let install = NativeInstall {
        dir: PathBuf::from("/opt/octo"),
        arch: None,
    };
    assert_eq!(install.update("winters27/octo", "2026.11.20"), None);
}
