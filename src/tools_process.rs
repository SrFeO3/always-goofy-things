//! Child-process execution for tools (bash and the `json_query` child).
//!
//! Separates how tool child processes are run (controlled environment,
//! bounded output, wall-clock timeout, signal-kill reporting) from the
//! tool definitions and command policy in [`crate::tools`].

use std::collections::VecDeque;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command as TokioCommand;

/// Tool execution limits for tool child processes.
#[derive(Clone, Copy)]
pub struct ToolLimits {
    /// Hard cap (bytes) per output stream; `0` = unlimited. Bash keeps the
    /// tail; `json_query` also uses this as its result byte budget.
    pub max_output_bytes: usize,
    /// Maximum visible bytes per stream returned by `execute_bash`; `0` = unlimited.
    /// Excess output keeps the tail and is marked truncated.
    pub bash_visible_bytes: usize,
    /// Wall-clock timeout in seconds (0 = unlimited).
    pub tool_timeout_secs: u64,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 131_072,
            bash_visible_bytes: 4096,
            tool_timeout_secs: 30,
        }
    }
}

static TOOL_LIMITS: OnceLock<ToolLimits> = OnceLock::new();

/// Register tool execution limits (called at startup from Config).
pub fn set_tool_limits(limits: ToolLimits) {
    let _ = TOOL_LIMITS.set(limits);
}

/// Tool limits registered at startup; shared by the mini python interpreter's
/// output cap (spec: reuse `--max-tool-result-bytes`).
pub(crate) fn tool_limits() -> ToolLimits {
    TOOL_LIMITS.get().copied().unwrap_or_default()
}

/// Captured result of a tool child process.
pub struct CapturedOutput {
    /// stdout, capped to the requested capture limit (`0` = unlimited) and
    /// lossy UTF-8. Bash keeps the tail; structured callers keep the head.
    pub stdout: String,
    /// stderr, capped the same way.
    pub stderr: String,
    /// Exit code (1 when killed by a signal).
    pub exit_code: i32,
    /// Signal number when the process was killed by a signal.
    pub signal: Option<i32>,
    /// True when stdout was cut by the cap or its drain was aborted.
    pub stdout_truncated: bool,
    /// True when stderr was cut by the cap or its drain was aborted.
    pub stderr_truncated: bool,
    /// Bytes of real stdout not included in `stdout` (cap overflow, or bytes
    /// already buffered when the drain was aborted; a lower bound in the
    /// abort case because the pipe remainder is unreadable).
    pub stdout_omitted: u64,
    /// Bytes of real stderr not included in `stderr` (same semantics).
    pub stderr_omitted: u64,
}

/// Which part of a stream to keep when the capture cap is exceeded.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// Keep the tail (bash keeps recent output).
    Tail,
    /// Keep the head; the rest is drained and counted as omitted. Used for
    /// structured output (JSON), where a tail would be unparseable.
    Head,
}

/// Environment policy for a child process.
#[derive(Clone, Copy)]
pub enum ChildEnv {
    /// Keep the minimal shell/build toolchain set (PATH, HOME, LANG,
    /// CARGO_HOME, RUSTUP_HOME). Secrets are never inherited. Used by bash.
    Toolchain,
    /// Pass no environment at all. Used by self-exec children that need none
    /// (the `json_query` child has no shell, no exec, and no env reads).
    Empty,
}

/// Description of a child process to run.
pub struct ChildRun<'a> {
    /// Program path; `OsStr` keeps a non-UTF-8 executable path intact.
    pub program: &'a std::ffi::OsStr,
    pub args: &'a [&'a str],
    /// Tag used in error messages (e.g. "BASH", "JSON").
    pub tool: &'a str,
    /// Environment passed to the child.
    pub env: ChildEnv,
    /// Bytes written to stdin; `None` leaves stdin closed.
    pub stdin: Option<&'a [u8]>,
    /// Wall-clock timeout; `None` = unlimited.
    pub timeout: Option<Duration>,
    /// Per-stream capture cap in bytes (`0` = unlimited).
    pub cap: usize,
    pub keep: Keep,
    /// Best-effort `RLIMIT_CPU` in seconds (Unix only).
    pub cpu_secs: Option<u64>,
    /// Best-effort `RLIMIT_AS` (`RLIMIT_DATA` on macOS) in bytes (Unix only).
    pub memory_bytes: Option<u64>,
    /// Working directory for the child; `None` keeps the parent's cwd.
    pub cwd: Option<&'a std::path::Path>,
}

/// Result of [`run_child`] when the process ended (rather than timing out).
pub enum ChildOutcome {
    Exited(CapturedOutput),
    TimedOut,
}

/// Shared capture state: bounded buffer plus truncation stats, so a
/// timed-out drain can still surface the bytes read so far.
struct CaptureState {
    buf: VecDeque<u8>,
    truncated: bool,
    /// Bytes of real output discarded (not included in `buf`).
    omitted: u64,
}

impl CaptureState {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(cap.min(1 << 20)),
            truncated: false,
            omitted: 0,
        }
    }
}

/// Run a child with the tail-keeping capture used by `execute_bash`.
/// Errors are tagged with `tool` (e.g. "BASH") so the LLM-facing messages
/// keep their `[BASH_...]` prefixes.
pub async fn run_captured(program: &str, args: &[&str], tool: &str) -> Result<CapturedOutput> {
    let limits = tool_limits();
    let spec = ChildRun {
        program: std::ffi::OsStr::new(program),
        args,
        tool,
        env: ChildEnv::Toolchain,
        stdin: None,
        timeout: (limits.tool_timeout_secs > 0)
            .then(|| Duration::from_secs(limits.tool_timeout_secs)),
        cap: limits.max_output_bytes,
        keep: Keep::Tail,
        cpu_secs: None,
        memory_bytes: None,
        cwd: None,
    };
    match run_child(spec).await? {
        ChildOutcome::Exited(out) => Ok(out),
        ChildOutcome::TimedOut => Err(anyhow!(
            "[{}_TIMED_OUT] Command timed out after {} seconds.",
            tool,
            limits.tool_timeout_secs
        )),
    }
}

/// Spawn a child described by `spec`, feed its stdin, and capture its streams
/// under the spec's cap and timeout. `run_captured` is the bash-shaped wrapper;
/// structured callers (JSON) use this directly for head capture, stdin, and
/// resource limits.
pub async fn run_child(spec: ChildRun<'_>) -> Result<ChildOutcome> {
    let mut cmd = TokioCommand::new(spec.program);
    cmd.args(spec.args);
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(if spec.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    match spec.env {
        ChildEnv::Toolchain => apply_toolchain_env(&mut cmd),
        ChildEnv::Empty => {
            cmd.env_clear();
        }
    }
    set_rlimits(&mut cmd, spec.cpu_secs, spec.memory_bytes);

    let mut child = cmd.spawn().map_err(|e| {
        anyhow!(
            "[{}_EXECUTION_FAILED] Failed to spawn {}: {}",
            spec.tool,
            spec.program.to_string_lossy(),
            e
        )
    })?;
    if let Some(payload) = spec.stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = payload.to_vec();
        // A separate task avoids deadlocking if the child writes output while
        // we are still writing a large envelope.
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(&data).await;
            let _ = stdin.shutdown().await;
        });
    }
    let out_reader = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("[{}_EXECUTION_FAILED] Failed to capture stdout", spec.tool))?;
    let err_reader = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("[{}_EXECUTION_FAILED] Failed to capture stderr", spec.tool))?;
    let cap = spec.cap;
    let out_state = Arc::new(Mutex::new(CaptureState::with_capacity(cap)));
    let err_state = Arc::new(Mutex::new(CaptureState::with_capacity(cap)));
    let out_task = tokio::spawn(read_capped(out_reader, cap, spec.keep, out_state.clone()));
    let err_task = tokio::spawn(read_capped(err_reader, cap, spec.keep, err_state.clone()));

    let wait_fut = child.wait();
    let status = match spec.timeout {
        None => wait_fut.await,
        Some(limit) => match tokio::time::timeout(limit, wait_fut).await {
            Ok(st) => st,
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                // Abort the readers instead of awaiting them: a background
                // grandchild may keep the pipes open, which would hang.
                out_task.abort();
                err_task.abort();
                return Ok(ChildOutcome::TimedOut);
            }
        },
    };
    let status =
        status.map_err(|e| anyhow!("[{}_EXECUTION_FAILED] Execution error: {}", spec.tool, e))?;

    // Drain both streams in parallel so a pipe held open by a background
    // grandchild costs at most one grace period, not two.
    let (out_res, err_res) = tokio::join!(
        drain_read(out_task, DRAIN_GRACE, out_state),
        drain_read(err_task, DRAIN_GRACE, err_state),
    );
    let (stdout, stdout_truncated, stdout_omitted) = out_res.context(format!(
        "[{}_EXECUTION_FAILED] stdout read failed",
        spec.tool
    ))?;
    let (stderr, stderr_truncated, stderr_omitted) = err_res.context(format!(
        "[{}_EXECUTION_FAILED] stderr read failed",
        spec.tool
    ))?;

    let (exit_code, signal) = report_status(&status);
    Ok(ChildOutcome::Exited(CapturedOutput {
        stdout: decode_stream(&stdout, stdout_truncated, spec.keep),
        stderr: decode_stream(&stderr, stderr_truncated, spec.keep),
        exit_code,
        signal,
        stdout_truncated,
        stderr_truncated,
        stdout_omitted,
        stderr_omitted,
    }))
}

/// Decode a captured stream to UTF-8. When a *tail* was kept, the first kept
/// byte may be a continuation byte whose lead byte was dropped; skip up to
/// three of them so a split char does not become a replacement character. A
/// head keeps the prefix intact, so it decodes as-is.
fn decode_stream(bytes: &[u8], truncated: bool, keep: Keep) -> String {
    let start = if truncated && keep == Keep::Tail {
        bytes
            .iter()
            .take(3)
            .take_while(|b| (**b & 0xC0) == 0x80)
            .count()
    } else {
        0
    };
    String::from_utf8_lossy(&bytes[start..]).to_string()
}

/// Best-effort resource limits for the child (Unix only). Failures are
/// ignored: the parent timeout and capture cap remain the hard bounds.
#[cfg(unix)]
fn set_rlimits(cmd: &mut TokioCommand, cpu_secs: Option<u64>, memory_bytes: Option<u64>) {
    use std::os::unix::process::CommandExt;
    if cpu_secs.is_none() && memory_bytes.is_none() {
        return;
    }
    // SAFETY: `setrlimit` is async-signal-safe and runs between fork and exec.
    unsafe {
        cmd.as_std_mut().pre_exec(move || {
            if let Some(secs) = cpu_secs {
                let lim = libc::rlimit {
                    rlim_cur: secs as libc::rlim_t,
                    rlim_max: secs as libc::rlim_t,
                };
                let _ = libc::setrlimit(libc::RLIMIT_CPU, &lim);
            }
            if let Some(bytes) = memory_bytes {
                let lim = libc::rlimit {
                    rlim_cur: bytes as libc::rlim_t,
                    rlim_max: bytes as libc::rlim_t,
                };
                // macOS does not enforce RLIMIT_AS reliably; RLIMIT_DATA is the
                // closest best-effort substitute.
                #[cfg(target_os = "macos")]
                let resource = libc::RLIMIT_DATA;
                #[cfg(not(target_os = "macos"))]
                let resource = libc::RLIMIT_AS;
                let _ = libc::setrlimit(resource, &lim);
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn set_rlimits(_cmd: &mut TokioCommand, _cpu_secs: Option<u64>, _memory_bytes: Option<u64>) {}

/// Read a stream keeping at most `cap` bytes (`0` = unlimited), writing into
/// shared `state` so a timed-out drain can still surface the partial output.
/// Tail keeps the most recent bytes; head keeps the first bytes and counts the
/// rest as omitted while still draining so the child cannot block on a full
/// pipe.
async fn read_capped<R: AsyncRead + Unpin>(
    mut r: R,
    cap: usize,
    keep: Keep,
    state: Arc<Mutex<CaptureState>>,
) -> std::io::Result<()> {
    let mut chunk = [0u8; 8192];
    loop {
        let n = r.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let mut s = state.lock().unwrap();
        match keep {
            Keep::Tail => {
                for &b in &chunk[..n] {
                    if cap > 0 && s.buf.len() == cap {
                        s.buf.pop_front();
                        s.truncated = true;
                        s.omitted += 1;
                    }
                    s.buf.push_back(b);
                }
            }
            Keep::Head => {
                if cap == 0 {
                    s.buf.extend(chunk[..n].iter().copied());
                } else {
                    let room = cap.saturating_sub(s.buf.len());
                    let take = room.min(n);
                    s.buf.extend(chunk[..take].iter().copied());
                    if take < n {
                        s.truncated = true;
                        s.omitted += (n - take) as u64;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Apply the minimal shell/build toolchain environment (bash). Only an
/// explicit allowlist is passed, so secrets (LLM_API_KEY / DB_AUTH_KEY, etc.)
/// are never inherited.
fn apply_toolchain_env(cmd: &mut TokioCommand) {
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    } else {
        cmd.env("PATH", "/usr/bin:/bin");
    }
    if let Ok(home) = std::env::var("HOME") {
        cmd.env("HOME", home); // HOME neutralization is a later stage
    }
    cmd.env("LANG", "C.UTF-8");
    for key in ["CARGO_HOME", "RUSTUP_HOME"] {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
}

/// Grace period for draining output after the child exits.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Drain a read task, aborting it after `grace` so a background grandchild
/// holding the pipe open cannot block the tool forever. Returns the bytes
/// read so far (partial when aborted), whether they are truncated, and the
/// omitted byte count.
async fn drain_read(
    mut task: tokio::task::JoinHandle<std::io::Result<()>>,
    grace: Duration,
    state: Arc<Mutex<CaptureState>>,
) -> std::io::Result<(Vec<u8>, bool, u64)> {
    match tokio::time::timeout(grace, &mut task).await {
        Ok(Ok(Ok(()))) => {
            let s = state.lock().unwrap();
            Ok((s.buf.iter().copied().collect(), s.truncated, s.omitted))
        }
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(e)) => Err(std::io::Error::other(e)),
        Err(_) => {
            task.abort();
            let mut s = state.lock().unwrap();
            // Surface the partial buffer instead of losing it, and count those
            // bytes as omitted (the unread pipe remainder is unknowable).
            let kept: Vec<u8> = s.buf.drain(..).collect();
            s.omitted += kept.len() as u64;
            Ok((kept, true, s.omitted))
        }
    }
}

/// Split an exit status into (exit_code, signal). Signal-killed processes
/// report exit_code 1 and the signal number separately.
fn report_status(status: &std::process::ExitStatus) -> (i32, Option<i32>) {
    match status.code() {
        Some(code) => (code, None),
        None => {
            #[cfg(unix)]
            {
                (1, status.signal())
            }
            #[cfg(not(unix))]
            {
                (1, None)
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/tools_process_test.rs"]
mod tests;
