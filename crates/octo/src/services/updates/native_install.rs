//! A native install: Octo run from a release's Linux files (`octo-<tag>-linux-<arch>.tar.gz`,
//! made by `scripts/release-binaries.sh`) under systemd, with no Docker.
//!
//! The release folder carries a marker file beside the `octo` binary. The binary is the very
//! file the image runs, so only the folder can tell the two apart, and the image's `/app` never
//! holds the marker. A marker is positive proof: guessing from the absence of a container (no
//! `/.dockerenv`) would call Podman, containerd and Kubernetes native and say nothing about an
//! LXC install.

use std::path::{Path, PathBuf};

/// The marker file's name, beside the `octo` binary.
pub const MARKER: &str = "native-install.txt";

/// The shim's folder in the README's install steps. Octo knows the shim's address, not where
/// its files are.
pub const SHIM_DIR: &str = "/opt/octo-yt-dlp-shim";

/// The systemd units the README's install steps enable, the shim first.
pub const UNITS: &str = "octo-yt-dlp-shim octo";

/// The lines that write Octo's systemd drop-in, `octo.service.d/memory.conf`: it pins glibc's
/// large-allocation threshold at its 128 KiB default, so memory Octo frees (covers, cover cuts)
/// goes back to the system at once. Every update writes it again, so an install that keeps an
/// older unit gets it too, and a person's own setting in `/etc/octo/octo.env` still wins, since
/// `EnvironmentFile=` overrides `Environment=`. Short lines, so each reads on its own line of
/// the update card; the README's install and update steps carry the same lines.
pub const MEMORY_DROP_IN: [&str; 4] = [
    "mkdir -p /etc/systemd/system/octo.service.d",
    "cd /etc/systemd/system/octo.service.d",
    "t=glibc.malloc.mmap_threshold=131072",
    r#"printf '[Service]\nEnvironment=GLIBC_TUNABLES=%s\n' "$t" > memory.conf"#,
];

/// This Octo, run from a release's Linux files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeInstall {
    /// The release folder: the one holding the `octo` binary and the marker.
    pub dir: PathBuf,
    /// The release files' name for this CPU (`amd64`, `arm64`), or `None` when releases carry
    /// no build for it.
    pub arch: Option<&'static str>,
}

/// The files and commands that move a native install to `tag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeUpdate {
    /// The Octo file for this CPU, the shim's file and `SHA256SUMS`, as the release names them.
    pub files: Vec<String>,
    /// Where the release's files download from (ends in `/`).
    pub download: String,
    /// Every step, to paste as root: download, check, replace, the drop-in, restart. Each line ends in `&&`,
    /// so a failed step (a checksum that does not match) stops the rest.
    pub command: String,
}

impl NativeInstall {
    /// This process's install: native when the marker is beside its executable.
    pub fn detect() -> Option<NativeInstall> {
        let exe = std::env::current_exe().ok()?;
        Self::in_dir(exe.parent()?, std::env::consts::ARCH)
    }

    /// The install whose release folder is `dir`, on a CPU Rust calls `cpu`
    /// (`std::env::consts::ARCH`). Only a marker that is a file counts.
    pub fn in_dir(dir: &Path, cpu: &str) -> Option<NativeInstall> {
        dir.join(MARKER).is_file().then(|| NativeInstall {
            dir: dir.to_path_buf(),
            arch: Self::release_arch(cpu),
        })
    }

    /// The release files' name for a CPU, as Docker names platforms.
    pub fn release_arch(cpu: &str) -> Option<&'static str> {
        match cpu {
            "x86_64" => Some("amd64"),
            "aarch64" => Some("arm64"),
            _ => None,
        }
    }

    /// The steps to `tag` of `repo`'s releases, or `None` when releases have no build for this
    /// CPU. The old release folder is kept beside the new one as `<dir>.previous`.
    pub fn update(&self, repo: &str, tag: &str) -> Option<NativeUpdate> {
        let arch = self.arch?;
        let octo = format!("octo-{tag}-linux-{arch}");
        let shim = format!("octo-yt-dlp-shim-{tag}");
        let files = vec![
            format!("{octo}.tar.gz"),
            format!("{shim}.tar.gz"),
            "SHA256SUMS".to_string(),
        ];
        let download = format!("https://github.com/{repo}/releases/download/{tag}/");
        let dir = self.dir.to_string_lossy();
        let previous = format!("{dir}.previous");
        let (dir, previous) = (quote(&dir), quote(&previous));
        let shim_dir = quote(SHIM_DIR);
        // One short command a line, so each step reads on its own line of the card.
        let mut lines = vec![
            r#"cd "$(mktemp -d)""#.to_string(),
            format!("base={}", quote(download.trim_end_matches('/'))),
        ];
        lines.extend(files.iter().map(|f| format!(r#"curl -fLO "$base/{f}""#)));
        lines.extend([
            "sha256sum -c --ignore-missing SHA256SUMS".to_string(),
            format!("tar -xzf {octo}.tar.gz"),
            format!("tar -xzf {shim}.tar.gz"),
            format!("rm -rf {previous}"),
            format!("mv {dir} {previous}"),
            format!("mv {octo} {dir}"),
            format!("cp {shim}/*.py {shim_dir}/"),
            format!("cp {shim}/requirements.txt {shim_dir}/"),
            format!("rm -f {octo}.tar.gz"),
            format!("rm -f {shim}.tar.gz SHA256SUMS"),
            format!("rm -rf {shim}"),
            format!("cd {shim_dir}"),
            "venv/bin/pip install -r requirements.txt".to_string(),
        ]);
        lines.extend(MEMORY_DROP_IN.iter().map(|line| line.to_string()));
        lines.push("systemctl daemon-reload".to_string());
        lines.push(format!("systemctl restart {UNITS}"));
        Some(NativeUpdate {
            files,
            download,
            command: lines.join(" &&\n"),
        })
    }
}

/// `text` as one shell word: as it is when it holds only characters no shell reads specially,
/// else in single quotes.
fn quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:+@%=,".contains(c));
    if plain {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// How this Octo was installed, as the dashboard names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// A release's Linux files under systemd: [`NativeInstall::detect`] finds the marker.
    Native,
    /// The container image, which sets `OCTO_INSTALL=docker`.
    Docker,
    /// Anything else: a source build, other packaging.
    Other,
}

impl InstallKind {
    /// The kind as the dashboard's answers spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            InstallKind::Native => "native",
            InstallKind::Docker => "docker",
            InstallKind::Other => "other",
        }
    }
}

/// This process's install kind: the native marker first, then `OCTO_INSTALL`.
pub fn install_kind() -> InstallKind {
    install_kind_from(
        NativeInstall::detect().is_some(),
        std::env::var("OCTO_INSTALL").ok().as_deref(),
    )
}

/// The install kind from what [`install_kind`] reads: whether the native marker is beside the
/// binary, and the value of `OCTO_INSTALL`. The marker wins, since only a release folder holds
/// it.
pub fn install_kind_from(native_marker: bool, octo_install: Option<&str>) -> InstallKind {
    if native_marker {
        InstallKind::Native
    } else if octo_install.is_some_and(|value| value.trim() == "docker") {
        InstallKind::Docker
    } else {
        InstallKind::Other
    }
}

#[cfg(test)]
#[path = "native_install_tests.rs"]
mod tests;
