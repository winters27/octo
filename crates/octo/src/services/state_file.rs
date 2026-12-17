//! What every JSON state store under `/app/config` shares.
//!
//! - [`save_atomic`]: writes `<file>.tmp`, then moves it over the file, creating the directory
//!   first.
//! - [`save_private`]: the same, for a file holding a secret: on unix it is readable by its owner
//!   only, from the moment the temporary file exists.
//! - [`read_text`]: the file's text if it exists, a UTF-8 BOM skipped.
//! - [`write_atomic`], [`read_all_text`], [`lines`]: the same for bytes, for a file that must
//!   exist, and line splitting (the journals).
//! - [`flush_every`]: the timer a coalescing store flushes from, plus a last flush on a graceful
//!   shutdown, as a worker for the supervisor.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use tokio_util::sync::CancellationToken;

/// Outcome of a licensed atomic save when no I/O error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landed {
    /// The license passed and the temporary file was renamed over the target path.
    Renamed,
    /// The license refused; the temporary file was removed and the target path was not touched.
    Refused,
}

/// Failure returned by [`save_atomic_licensed`] and [`save_atomic_licensed_pair`], recording
/// whether the rename step had been reached.
#[derive(Debug)]
pub struct LicensedSaveError {
    pub error: io::Error,
    /// `false` when the failure happened before `rename` (creating the directory, writing, or
    /// syncing the temporary file), so the target path does not hold the new contents. `true`
    /// when `rename` itself returned an error, so the target path may or may not hold them.
    pub rename_reached: bool,
}

impl fmt::Display for LicensedSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for LicensedSaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Writes `contents` to `path + ".tmp"` and renames it over `path`, creating the directory.
/// The temporary file reaches the disk before the rename, and the rename reaches it after, so
/// a crash leaves either the old file or the new one whole, never an empty or torn one.
pub fn save_atomic(path: &Path, contents: &str) -> io::Result<()> {
    write_synced(path, &tmp_path(path), contents.as_bytes())
}

/// Writes and syncs `path + ".tmp"`, calls `license()`, and renames the temporary file over
/// `path` only when `license()` returns `true`.
///
/// When `license()` returns `false`, the temporary file is removed and `Ok(Landed::Refused)` is
/// returned without touching `path`. Any error states whether `rename` had been reached.
pub fn save_atomic_licensed(
    path: &Path,
    contents: &str,
    license: impl FnOnce() -> bool,
) -> Result<Landed, LicensedSaveError> {
    save_atomic_licensed_single_inner(path, contents, license, None, None)
}

/// Writes and syncs temporary copies for both `first` and `second`, calls `license()` once, and
/// renames both into place only when `license()` returns `true`.
///
/// On refusal both temporary files are removed and neither destination path is touched.
pub fn save_atomic_licensed_pair(
    first: (&Path, &str),
    second: (&Path, &str),
    license: impl FnOnce() -> bool,
) -> Result<Landed, LicensedSaveError> {
    save_atomic_licensed_pair_inner(first, second, license, None, None)
}

#[cfg(test)]
pub(crate) struct LicensedSaveHooks<'a> {
    /// Runs after both temporary files are written and synced, before `license()`. Returning an
    /// `Err` reports `rename_reached: false`.
    pub before_license: Option<&'a mut dyn FnMut() -> io::Result<()>>,
    /// Runs after `license()` returned `true`, before either `rename`. Returning an `Err` reports
    /// `rename_reached: true`.
    pub before_rename: Option<&'a mut dyn FnMut() -> io::Result<()>>,
}

#[cfg(test)]
pub(crate) fn save_atomic_licensed_pair_hooked(
    first: Option<(&Path, &str)>,
    second: (&Path, &str),
    license: impl FnOnce() -> bool,
    hooks: LicensedSaveHooks<'_>,
) -> Result<Landed, LicensedSaveError> {
    match first {
        Some(first) => {
            save_atomic_licensed_pair_inner(first, second, license, hooks.before_license, hooks.before_rename)
        }
        None => save_atomic_licensed_single_inner(
            second.0,
            second.1,
            license,
            hooks.before_license,
            hooks.before_rename,
        ),
    }
}

fn save_atomic_licensed_single_inner(
    path: &Path,
    contents: &str,
    license: impl FnOnce() -> bool,
    before_license: Option<&mut dyn FnMut() -> io::Result<()>>,
    before_rename: Option<&mut dyn FnMut() -> io::Result<()>>,
) -> Result<Landed, LicensedSaveError> {
    let temp = tmp_path(path);
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    write_temp_synced(dir, &temp, contents.as_bytes()).map_err(|error| LicensedSaveError {
        error,
        rename_reached: false,
    })?;
    if let Some(hook) = before_license
        && let Err(error) = hook()
    {
        let _ = std::fs::remove_file(&temp);
        return Err(LicensedSaveError {
            error,
            rename_reached: false,
        });
    }
    if !license() {
        let _ = std::fs::remove_file(&temp);
        return Ok(Landed::Refused);
    }
    if let Some(hook) = before_rename
        && let Err(error) = hook()
    {
        let _ = std::fs::remove_file(&temp);
        return Err(LicensedSaveError {
            error,
            rename_reached: true,
        });
    }
    rename_and_sync(dir, &temp, path).map_err(|error| LicensedSaveError {
        error,
        rename_reached: true,
    })?;
    Ok(Landed::Renamed)
}

fn save_atomic_licensed_pair_inner(
    first: (&Path, &str),
    second: (&Path, &str),
    license: impl FnOnce() -> bool,
    before_license: Option<&mut dyn FnMut() -> io::Result<()>>,
    before_rename: Option<&mut dyn FnMut() -> io::Result<()>>,
) -> Result<Landed, LicensedSaveError> {
    let temp_first = tmp_path(first.0);
    let dir_first = first.0.parent().filter(|d| !d.as_os_str().is_empty());
    let temp_second = tmp_path(second.0);
    let dir_second = second.0.parent().filter(|d| !d.as_os_str().is_empty());

    write_temp_synced(dir_first, &temp_first, first.1.as_bytes()).map_err(|error| LicensedSaveError {
        error,
        rename_reached: false,
    })?;
    if let Err(error) = write_temp_synced(dir_second, &temp_second, second.1.as_bytes()) {
        let _ = std::fs::remove_file(&temp_first);
        return Err(LicensedSaveError {
            error,
            rename_reached: false,
        });
    }
    if let Some(hook) = before_license
        && let Err(error) = hook()
    {
        let _ = std::fs::remove_file(&temp_first);
        let _ = std::fs::remove_file(&temp_second);
        return Err(LicensedSaveError {
            error,
            rename_reached: false,
        });
    }
    if !license() {
        let _ = std::fs::remove_file(&temp_first);
        let _ = std::fs::remove_file(&temp_second);
        return Ok(Landed::Refused);
    }
    if let Some(hook) = before_rename
        && let Err(error) = hook()
    {
        let _ = std::fs::remove_file(&temp_first);
        let _ = std::fs::remove_file(&temp_second);
        return Err(LicensedSaveError {
            error,
            rename_reached: true,
        });
    }
    if let Err(error) = rename_and_sync(dir_first, &temp_first, first.0) {
        let _ = std::fs::remove_file(&temp_second);
        return Err(LicensedSaveError {
            error,
            rename_reached: true,
        });
    }
    rename_and_sync(dir_second, &temp_second, second.0).map_err(|error| LicensedSaveError {
        error,
        rename_reached: true,
    })?;
    Ok(Landed::Renamed)
}

fn write_temp_synced(dir: Option<&Path>, temp: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    let write_res = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(temp);
        return Err(err);
    }
    Ok(())
}

fn rename_and_sync(dir: Option<&Path>, temp: &Path, path: &Path) -> io::Result<()> {
    std::fs::rename(temp, path)?;
    sync_dir(dir.unwrap_or_else(|| Path::new(".")));
    Ok(())
}

/// Moves an unreadable state file aside (typically to `<file>.broken-<unix time>`) and syncs its
/// parent directory, so the store's next save never writes over what could not be read.
pub fn move_aside(path: &Path, kept: &Path) -> io::Result<()> {
    let dir = kept
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .or_else(|| path.parent().filter(|d| !d.as_os_str().is_empty()));
    rename_and_sync(dir, path, kept)
}

/// [`save_atomic`] for a file holding a secret. On unix a leftover `<file>.tmp` is removed first
/// (a mode applies only when a file is created) and the temporary file is created with mode 0600,
/// so the secret is never readable by others, not even before the rename.
pub fn save_private(path: &Path, contents: &str) -> io::Result<()> {
    use std::io::Write;
    let temp = tmp_path(path);
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, path)?;
    sync_dir(dir.unwrap_or_else(|| Path::new(".")));
    Ok(())
}

/// Creates `path`'s folder, writes `temp` and syncs it, renames it over `path`, then syncs the
/// folder so the rename is on disk too.
fn write_synced(path: &Path, temp: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    {
        let mut file = std::fs::File::create(temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
    }
    std::fs::rename(temp, path)?;
    sync_dir(dir.unwrap_or_else(|| Path::new(".")));
    Ok(())
}

/// Syncs a folder's entries to disk (a rename in it). Best effort: some file systems refuse.
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(folder) = std::fs::File::open(dir) {
        let _ = folder.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

/// `<file>.tmp`, beside the file.
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// The file's text, or None when it does not exist. A leading BOM is dropped.
pub fn read_text(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(match text.strip_prefix('\u{FEFF}') {
                Some(rest) => rest.to_string(),
                None => text,
            }))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `<path>.tmp`, the temporary name every state store writes through.
pub fn temp_path(path: &Path) -> PathBuf {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    PathBuf::from(temp)
}

/// Creates the file's folder, writes `<path>.tmp` and renames it over `path`. No byte order
/// mark is written.
pub fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    write_synced(path, &temp_path(path), contents)
}

/// The text of a file the caller knows exists: UTF-8, a byte order mark skipped, bytes that are
/// not UTF-8 read as U+FFFD.
pub fn read_all_text(path: &Path) -> io::Result<String> {
    let bytes = std::fs::read(path)?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

/// The file's lines: lines end at "\r\n", "\n" or "\r", and a final line ending does not start
/// another line.
pub fn lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find(['\r', '\n']) {
            Some(end) => {
                lines.push(&rest[..end]);
                let skip = if rest[end..].starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[end + skip..];
            }
            None => {
                lines.push(rest);
                break;
            }
        }
    }
    lines
}

/// For a field that is a string or a list: a JSON `null` there would fail the whole file under
/// serde, so existing state files with `null` keep loading. Read `null` as the default instead.
pub fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// A coalescing store's flush timer: calls `flush` every `interval` (the first call one interval
/// in), and once more when `token` is canceled, for a last flush on a graceful shutdown. The
/// flush runs on the blocking pool: a store can be a few megabytes of JSON.
pub async fn flush_every(
    interval: Duration,
    token: CancellationToken,
    flush: Arc<dyn Fn() + Send + Sync>,
) -> anyhow::Result<()> {
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let flush = flush.clone();
                tokio::task::spawn_blocking(move || flush()).await?;
            }
            _ = token.cancelled() => {
                let flush = flush.clone();
                tokio::task::spawn_blocking(move || flush()).await?;
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_split_on_any_line_ending_without_a_trailing_empty_line() {
        assert_eq!(lines("a\r\nb\nc\rd"), ["a", "b", "c", "d"]);
        assert_eq!(lines("a\n"), ["a"]);
        assert_eq!(lines("a\n\nb"), ["a", "", "b"]);
        assert!(lines("").is_empty());
    }

    #[test]
    fn write_atomic_leaves_no_temp_file_and_read_all_text_skips_the_bom() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("deeper").join("state.json");
        write_atomic(&path, b"\xEF\xBB\xBF{}").expect("written");
        assert!(!temp_path(&path).exists());
        assert_eq!(read_all_text(&path).expect("read"), "{}");
    }
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn save_atomic_creates_the_directory_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("nested").join("state.json");
        save_atomic(&path, "[1]").expect("saves");
        save_atomic(&path, "[2]").expect("overwrites");
        assert_eq!(std::fs::read_to_string(&path).expect("reads"), "[2]");
        assert!(!tmp_path(&path).exists());
        assert_eq!(
            tmp_path(&path).file_name().and_then(|n| n.to_str()),
            Some("state.json.tmp")
        );
    }

    #[test]
    fn a_write_torn_by_a_crash_leaves_the_last_whole_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("state.json");
        save_atomic(&path, r#"[{"a":1}]"#).expect("saves");
        // A crash halfway through the next write leaves a torn temporary file only.
        std::fs::write(tmp_path(&path), r#"[{"a":"#).expect("a torn temp file");
        assert_eq!(read_text(&path).expect("reads").as_deref(), Some(r#"[{"a":1}]"#));
        save_atomic(&path, r#"[{"a":2}]"#).expect("saves over the torn temp file");
        assert_eq!(read_text(&path).expect("reads").as_deref(), Some(r#"[{"a":2}]"#));
        assert!(!tmp_path(&path).exists());
        write_atomic(&path, b"[3]").expect("writes bytes");
        assert_eq!(read_all_text(&path).expect("reads"), "[3]");
    }

    #[test]
    fn save_private_writes_over_a_leftover_temp_file_and_leaves_none() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("nested").join("secret.json");
        save_private(&path, "1").expect("saves");
        std::fs::write(tmp_path(&path), "torn").expect("a leftover temp file");
        save_private(&path, "2").expect("saves over the leftover");
        assert_eq!(std::fs::read_to_string(&path).expect("reads"), "2");
        assert!(!tmp_path(&path).exists());
    }

    /// Readable by its owner only, even when a leftover temp file was readable by everyone.
    #[cfg(unix)]
    #[test]
    fn save_private_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("secret.json");
        std::fs::write(tmp_path(&path), "old").expect("a leftover temp file");
        std::fs::set_permissions(tmp_path(&path), std::fs::Permissions::from_mode(0o644)).expect("chmod");
        save_private(&path, "key").expect("saves");
        let mode = std::fs::metadata(&path).expect("exists").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn read_text_skips_a_bom_and_answers_none_for_a_missing_file() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("a.json");
        assert!(read_text(&path).expect("no error").is_none());
        std::fs::write(&path, "\u{FEFF}[]").expect("writes");
        assert_eq!(read_text(&path).expect("reads").as_deref(), Some("[]"));
    }

    #[tokio::test(start_paused = true)]
    async fn flush_every_ticks_and_flushes_once_more_on_shutdown() {
        let calls = Arc::new(AtomicU32::new(0));
        let token = CancellationToken::new();
        let c = calls.clone();
        let task = tokio::spawn(flush_every(
            Duration::from_secs(10),
            token.clone(),
            Arc::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        ));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the first flush is one interval in"
        );
        tokio::time::sleep(Duration::from_secs(21)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        token.cancel();
        task.await.expect("joins").expect("ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn save_atomic_licensed_renames_on_grant_and_removes_temp_on_refusal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("licensed.json");
        save_atomic(&path, "[1]").expect("initial");

        let refused = save_atomic_licensed(&path, "[2]", || {
            assert!(
                tmp_path(&path).exists(),
                "temp file must already be written and synced before license runs"
            );
            false
        })
        .expect("refusal is Ok");
        assert_eq!(refused, Landed::Refused);
        assert_eq!(std::fs::read_to_string(&path).expect("reads"), "[1]");
        assert!(!tmp_path(&path).exists(), "refused temp file must be removed");

        let renamed = save_atomic_licensed(&path, "[3]", || true).expect("rename succeeds");
        assert_eq!(renamed, Landed::Renamed);
        assert_eq!(std::fs::read_to_string(&path).expect("reads"), "[3]");
        assert!(!tmp_path(&path).exists());
    }

    #[test]
    fn save_atomic_licensed_reports_whether_rename_was_reached() {
        let dir = tempfile::tempdir().expect("temp dir");

        // Parent path is a regular file, so directory/temp creation fails before rename.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "file").expect("blocker");
        let before_err = save_atomic_licensed(&blocker.join("state.json"), "[]", || true)
            .expect_err("cannot create file under a regular file");
        assert!(!before_err.rename_reached);

        // Destination is a non-empty directory, so temp write succeeds and rename itself fails.
        let target_dir = dir.path().join("state.json");
        std::fs::create_dir_all(target_dir.join("child")).expect("dir");
        let rename_err =
            save_atomic_licensed(&target_dir, "[]", || true).expect_err("rename over directory fails");
        assert!(rename_err.rename_reached);
    }

    #[test]
    fn save_atomic_licensed_pair_writes_both_and_removes_both_on_refusal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let first = dir.path().join("answers.json");
        let second = dir.path().join("actions.json");
        save_atomic(&first, "[0]").expect("first");
        save_atomic(&second, "[0]").expect("second");

        let refused = save_atomic_licensed_pair((&first, "[1]"), (&second, "[2]"), || {
            assert!(tmp_path(&first).exists());
            assert!(tmp_path(&second).exists());
            false
        })
        .expect("refusal");
        assert_eq!(refused, Landed::Refused);
        assert!(!tmp_path(&first).exists());
        assert!(!tmp_path(&second).exists());
        assert_eq!(std::fs::read_to_string(&first).expect("first"), "[0]");
        assert_eq!(std::fs::read_to_string(&second).expect("second"), "[0]");

        let renamed = save_atomic_licensed_pair((&first, "[3]"), (&second, "[4]"), || true).expect("renamed");
        assert_eq!(renamed, Landed::Renamed);
        assert_eq!(std::fs::read_to_string(&first).expect("first"), "[3]");
        assert_eq!(std::fs::read_to_string(&second).expect("second"), "[4]");
        assert!(!tmp_path(&first).exists());
        assert!(!tmp_path(&second).exists());
    }

    #[test]
    fn move_aside_moves_the_file_to_the_kept_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("imports.json");
        let kept = dir.path().join("imports.json.broken-123");
        std::fs::write(&path, "{ broken").expect("written");
        move_aside(&path, &kept).expect("moved aside");
        assert!(!path.exists());
        assert_eq!(std::fs::read_to_string(&kept).expect("kept"), "{ broken");
    }
}
