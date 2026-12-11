//! Running ffmpeg or fpcalc: from the temp folder, stdout and stderr redirected, stdin
//! inherited, and killed when the caller gives up on it.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::OnceLock;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;

pub(crate) const MAX_STDERR_BYTES: usize = 64 * 1024;
const DSP_DECODE_PERMITS: usize = 2;

static DSP_DECODE_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

pub(crate) fn dsp_decode_semaphore() -> &'static Semaphore {
    DSP_DECODE_SEMAPHORE.get_or_init(|| Semaphore::new(DSP_DECODE_PERMITS))
}

/// What a tool left behind once it exited.
pub(crate) struct ToolRun {
    pub exit_code: i32,
    /// Empty when the run was told to discard stdout.
    pub stdout: Vec<u8>,
    /// Decoded as UTF-8 with replacement characters, as `StreamReader` does.
    pub stderr: String,
}

/// Starts `program` with `arguments` from the temp folder. An error here is the "did not start"
/// case every caller latches as "the binary is missing".
pub(crate) fn spawn(program: &str, arguments: &[&str]) -> io::Result<Child> {
    Command::new(program)
        .args(arguments)
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A dropped run (a timeout, a caller that went away) must not leave the tool decoding.
        .kill_on_drop(true)
        .spawn()
}

/// Reads stdout and stderr to the end side by side, then waits for the exit. `keep_stdout`
/// false reads stdout to the end and drops it.
pub(crate) async fn collect(child: &mut Child, keep_stdout: bool) -> io::Result<ToolRun> {
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let read_stdout = async {
        let mut buffer = Vec::new();
        if keep_stdout {
            stdout.read_to_end(&mut buffer).await?;
        } else {
            tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await?;
        }
        Ok::<_, io::Error>(buffer)
    };
    let read_stderr = async {
        let mut buffer = Vec::new();
        stderr.read_to_end(&mut buffer).await?;
        Ok::<_, io::Error>(String::from_utf8_lossy(&buffer).into_owned())
    };
    let (stdout, stderr) = tokio::try_join!(read_stdout, read_stderr)?;
    let status = child.wait().await?;
    Ok(ToolRun {
        exit_code: exit_code(status),
        stdout,
        stderr,
    })
}

pub(crate) async fn collect_capped(
    child: &mut Child,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> io::Result<ToolRun> {
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let read_stdout = read_capped(&mut stdout, max_stdout_bytes);
    let read_stderr = async {
        let buffer = read_capped(&mut stderr, max_stderr_bytes).await?;
        Ok::<_, io::Error>(String::from_utf8_lossy(&buffer).into_owned())
    };
    let (stdout, stderr) = tokio::try_join!(read_stdout, read_stderr)?;
    let status = child.wait().await?;
    Ok(ToolRun {
        exit_code: exit_code(status),
        stdout,
        stderr,
    })
}

async fn read_capped<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let count = reader.read(&mut buf).await?;
        if count == 0 {
            break;
        }
        if kept.len() < limit {
            let take = (limit - kept.len()).min(count);
            kept.extend_from_slice(&buf[..take]);
        }
    }
    Ok(kept)
}

/// `Process.Kill(entireProcessTree: true)` when it has not exited yet, then waits for it to be
/// reaped, so nothing the tool had open outlives this call. Neither ffmpeg nor fpcalc starts
/// children, so the process itself is the whole tree.
pub(crate) async fn kill(child: &mut Child) {
    if let Ok(None) = child.try_wait() {
        let _ = child.start_kill();
    }
    let _ = child.wait().await;
}

/// `Process.ExitCode`: the exit status, or 128 plus the signal for a process a signal ended.
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    status.code().unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_killed_tool_is_reaped_before_kill_returns() {
        let mut child = spawn("sleep", &["30"]).expect("sleep starts");
        assert!(child.id().is_some(), "the tool is running");
        kill(&mut child).await;
        assert!(child.id().is_none(), "kill returned before the tool was reaped");
    }

    #[tokio::test]
    async fn read_capped_keeps_prefix_and_drains_excess() {
        let payload = vec![0x5Au8; 32 * 1024];
        let mut cursor = io::Cursor::new(payload.as_slice());
        let kept = read_capped(&mut cursor, 1024).await.expect("read succeeds");
        assert_eq!(kept.len(), 1024);
        assert_eq!(cursor.position() as usize, payload.len());
    }

    #[tokio::test]
    async fn read_capped_zero_limit_drains_completely() {
        let payload = vec![0x33u8; 4096];
        let mut cursor = io::Cursor::new(payload.as_slice());
        let kept = read_capped(&mut cursor, 0).await.expect("read succeeds");
        assert!(kept.is_empty());
        assert_eq!(cursor.position() as usize, payload.len());
    }

    #[test]
    fn dsp_decode_semaphore_is_singleton_with_bounded_permits() {
        let first = dsp_decode_semaphore();
        let second = dsp_decode_semaphore();
        assert!(std::ptr::eq(first, second));
        assert_eq!(DSP_DECODE_PERMITS, 2);
        assert!(first.available_permits() <= DSP_DECODE_PERMITS);
    }
}
