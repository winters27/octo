//! The kind of folder the library database lives in, read from the mount table.
//!
//! - **Local**: a folder only this machine writes (a block device, or zfs, btrfs, bcachefs, overlay, tmpfs and the
//!   Unraid and mergerfs pools). The lock alone keeps a second server out.
//! - **Shared**: a network share whose locks reach the server (NFS with locking, CIFS with byte-range locks, WSL's
//!   drvfs). The lock keeps out every server that mounts the share with locks; an owner file is kept too, for a
//!   server that mounts the same share without them.
//! - **HostLocal**: everything else, where a lock may stay on one host (NFS `nolock` or local locks, CIFS `nobrl`,
//!   network FUSE, 9p, virtiofs, unknown kinds). These also keep an owner file.

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub mount_point: String,
    pub major: u32,
    pub fstype: String,
    pub source: String,
    /// The mount options and the filesystem's own options, joined by commas.
    pub options: String,
}

/// The class of folder a library database lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsClass {
    Local,
    Shared,
    HostLocal,
}

/// How many stacked filesystems are followed down to the one that holds the files.
const MAX_STACK: u32 = 4;

/// Every mount in `text`, in file order. Lines that do not parse are skipped.
pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines().filter_map(parse_line).collect()
}

fn parse_line(line: &str) -> Option<Mount> {
    let (left, right) = line.split_once(" - ")?;
    let left: Vec<&str> = left.split(' ').collect();
    let mut right = right.split(' ');
    let (major, _) = left.get(2)?.split_once(':')?;
    let major = major.parse().ok()?;
    let mount_point = unescape(left.get(4)?);
    let mount_options = left.get(5)?;
    let fstype = right.next()?.to_string();
    let source = unescape(right.next()?);
    let super_options = right.next().unwrap_or("");
    Some(Mount {
        mount_point,
        major,
        fstype,
        source,
        options: format!("{mount_options},{super_options}"),
    })
}

/// The kernel writes a space, tab, newline and backslash in a mount field as `\ooo` (octal).
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\'
            && let Some(digits) = bytes.get(at + 1..at + 4)
            && digits.iter().all(|b| (b'0'..=b'7').contains(b))
        {
            let value = digits
                .iter()
                .fold(0u32, |value, b| value * 8 + u32::from(b - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                out.push(byte);
                at += 4;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mount that holds `path`: the longest mount point that covers it, the later line when two are equal.
pub fn mount_of<'a>(mounts: &'a [Mount], path: &str) -> Option<&'a Mount> {
    let mut best: Option<&Mount> = None;
    for mount in mounts {
        if covers(&mount.mount_point, path)
            && best.is_none_or(|b| mount.mount_point.len() >= b.mount_point.len())
        {
            best = Some(mount);
        }
    }
    best
}

fn covers(point: &str, path: &str) -> bool {
    point == "/" || path == point || path.strip_prefix(point).is_some_and(|rest| rest.starts_with('/'))
}

/// The class of the folder `folder` (an absolute, resolved path) and its filesystem type. `visible` answers whether
/// a stacked filesystem's source path can be seen from here.
pub fn classify(mounts: &[Mount], folder: &str, visible: &dyn Fn(&str) -> bool) -> (FsClass, String) {
    match mount_of(mounts, folder) {
        Some(mount) => (class_of(mounts, mount, visible, 0), mount.fstype.clone()),
        None => (FsClass::HostLocal, "unknown".to_string()),
    }
}

fn has_option(options: &str, name: &str) -> bool {
    options.split(',').any(|option| option == name)
}

fn option_value<'a>(options: &'a str, key: &str) -> Option<&'a str> {
    options
        .split(',')
        .find_map(|option| option.strip_prefix(key)?.strip_prefix('='))
}

fn class_of(mounts: &[Mount], mount: &Mount, visible: &dyn Fn(&str) -> bool, depth: u32) -> FsClass {
    let kind = mount.fstype.as_str();
    match kind {
        "zfs" | "btrfs" | "bcachefs" | "overlay" | "tmpfs" | "fuse.shfs" | "fuse.mergerfs" => FsClass::Local,
        "nfs" | "nfs4" => {
            let local_locks = option_value(&mount.options, "local_lock").is_some_and(|v| v != "none");
            if has_option(&mount.options, "nolock") || local_locks {
                FsClass::HostLocal
            } else {
                FsClass::Shared
            }
        }
        "cifs" | "smb3" => {
            if has_option(&mount.options, "nobrl") {
                FsClass::HostLocal
            } else {
                FsClass::Shared
            }
        }
        "drvfs" => FsClass::Shared,
        "9p" => {
            let drvfs = option_value(&mount.options, "aname")
                .is_some_and(|v| v == "drvfs" || v.starts_with("drvfs;"));
            if drvfs {
                FsClass::Shared
            } else {
                FsClass::HostLocal
            }
        }
        "ecryptfs" | "fuse.gocryptfs" | "fuse.bindfs" => stacked(mounts, mount, visible, depth),
        "virtiofs" => FsClass::HostLocal,
        "fuseblk" => {
            if mount.major != 0 {
                FsClass::Local
            } else {
                FsClass::HostLocal
            }
        }
        _ if kind == "fuse" || kind.starts_with("fuse.") => FsClass::HostLocal,
        _ => {
            if mount.major != 0 {
                FsClass::Local
            } else {
                FsClass::HostLocal
            }
        }
    }
}

/// A filesystem stacked on a folder is local only when that folder can be seen and is local itself.
fn stacked(mounts: &[Mount], mount: &Mount, visible: &dyn Fn(&str) -> bool, depth: u32) -> FsClass {
    if depth >= MAX_STACK || !visible(&mount.source) {
        return FsClass::HostLocal;
    }
    match mount_of(mounts, &mount.source) {
        Some(under) if !std::ptr::eq(under, mount) => {
            if class_of(mounts, under, visible, depth + 1) == FsClass::Local {
                FsClass::Local
            } else {
                FsClass::HostLocal
            }
        }
        _ => FsClass::HostLocal,
    }
}
