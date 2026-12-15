//! Subprocess lifecycle, process-group isolation, signal cancellation, and
//! bounded failure diagnostics.

use std::io;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anneal_action::{Action, ExecutionMode};

use crate::error::ExecError;
use crate::sandbox::{self, SandboxSpec};

/// Set by [`install_signal_handlers`] upon receiving `SIGINT` or `SIGTERM`.
/// Checked by [`wait_with_timeout`] and the executor dispatch loop so in-flight
/// sandboxed process groups are terminated cleanly instead of orphaned.
static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Whether a termination signal (`SIGINT` / `SIGTERM`) has been received.
pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

/// Install `SIGINT` and `SIGTERM` handlers so Ctrl-C / container stop sets
/// [`is_cancelled`], causing in-flight action process groups to be killed
/// cleanly and the CLI to unwind and release its workspace lock.
pub fn install_signal_handlers() {
    #[cfg(unix)]
    {
        // SAFETY: `handle_termination_signal` only performs an atomic store,
        // which is async-signal-safe.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = handle_termination_signal as *const () as usize;
            libc::sigemptyset(&mut act.sa_mask);
            act.sa_flags = 0;
            libc::sigaction(libc::SIGINT, &act, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut());
        }
    }
}

/// Read a child pipe to EOF. Runs on its own thread so a process writing more
/// than a pipe buffer can't deadlock against `wait_with_timeout`.
pub(crate) fn drain(mut pipe: impl io::Read) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = pipe.read_to_end(&mut buf);
    buf
}

/// The last few lines of captured stderr, for the `QueryFailed` diagnostic.
pub(crate) fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(10);
    lines[start..].join("\n")
}

/// Captured output of a spawned command.
pub(crate) struct CommandOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub failure_output: Option<String>,
}

/// Spawn the sandboxed command and wait for it. stdout/stderr are piped and
/// drained on threads (the child's stdio is otherwise nulled — see
/// `apply_sandbox_process_hardening`); on a non-zero exit a bounded tail comes
/// back for the failure report. `Native` actions keep inherited stdio (§7.2:
/// run directly in the host context), so their failures carry no tail.
pub(crate) fn run_command(action: &Action, spec: &SandboxSpec) -> Result<CommandOutput, ExecError> {
    if is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let sandbox::PreparedCommand { mut cmd, _accounts } =
        sandbox::build_command(action, spec).map_err(ExecError::Sandbox)?;
    isolate_process_group(&mut cmd);
    if action.execution_mode() == ExecutionMode::Native {
        let mut child = cmd.spawn().map_err(ExecError::Spawn)?;
        let status = wait_with_timeout(&mut child, action.timeout_ms())?;
        return Ok(CommandOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout: Vec::new(),
            stderr: Vec::new(),
            failure_output: None,
        });
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(ExecError::Spawn)?;
    let stdout_pipe = child.stdout.take().expect("stdout was piped above");
    let stderr_pipe = child.stderr.take().expect("stderr was piped above");
    let stdout_thread = thread::spawn(move || drain(stdout_pipe));
    let stderr_thread = thread::spawn(move || drain(stderr_pipe));
    let status = wait_with_timeout(&mut child, action.timeout_ms())?;
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    let exit_code = status.code().unwrap_or(-1);
    let failure_output = (exit_code != 0 && !action.is_test()).then(|| {
        let mut tail = diagnostic_tail(&stderr, &stdout);
        if let Some(hint) = sandbox_denial_hint(action, &tail) {
            if !tail.is_empty() {
                tail.push('\n');
            }
            tail.push_str(&hint);
        }
        tail
    });
    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
        failure_output,
    })
}

/// If a failed `Sealed` action's stderr/stdout shows common sandbox isolation
/// failure markers (permission denial, missing tool/path, or blocked network),
/// return an actionable hint naming the action's declared sandbox contract.
fn sandbox_denial_hint(action: &Action, output: &str) -> Option<String> {
    if action.execution_mode() != ExecutionMode::Sealed {
        return None;
    }
    let lower = output.to_ascii_lowercase();
    let denial_markers = [
        "operation not permitted",
        "permission denied",
        "read-only file system",
        "no such file or directory",
        "command not found",
        "not found",
        "could not resolve host",
        "network is unreachable",
        "temporary failure in name resolution",
        "failed to lookup address",
    ];
    if !denial_markers.iter().any(|m| lower.contains(m)) {
        return None;
    }
    let grade = sandbox::sealed_enforcement_grade();
    let net = if action.allows_network() {
        "allowed"
    } else {
        "denied"
    };
    let toolchains: Vec<&str> = action.toolchains().keys().map(String::as_str).collect();
    let tc_desc = if toolchains.is_empty() {
        "none".to_owned()
    } else {
        toolchains.join(", ")
    };
    Some(format!(
        "hint: sealed action failed under `{grade}` sandbox (network: {net}, inputs: {}, toolchains: [{tc_desc}]). \
         If a file, binary, or network call was blocked, check declared inputs/toolchains or network/execution mode.",
        action.inputs().len()
    ))
}

/// Place the spawned child in its own Unix process group so timeout or signal
/// cancellation can terminate the entire subprocess tree (`killpg`) without
/// leaving orphaned grandchildren (e.g. `cargo` / `rustc` / `bwrap` children).
#[cfg(unix)]
pub(crate) fn isolate_process_group(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn isolate_process_group(_cmd: &mut std::process::Command) {}

/// Terminate a child process and its entire Unix process group, then reap it.
fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: killing the negative PGID targets the process group
            // created by `isolate_process_group`.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// How much of a failed action's output the result carries: enough for a
/// compiler error with context (rustc/cargo diagnostics span dozens of lines —
/// the 10-line query `tail` is too tight), bounded so a pathological line
/// cannot bloat the report.
const DIAG_TAIL_LINES: usize = 40;
const DIAG_TAIL_BYTES: usize = 16 * 1024;

/// The last [`DIAG_TAIL_LINES`] lines of stderr — or of stdout when stderr is
/// empty (some tools report errors there) — capped at [`DIAG_TAIL_BYTES`].
fn diagnostic_tail(stderr: &[u8], stdout: &[u8]) -> String {
    let source = if stderr.is_empty() { stdout } else { stderr };
    let text = String::from_utf8_lossy(source);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(DIAG_TAIL_LINES);
    let mut tail = lines[start..].join("\n");
    if tail.len() > DIAG_TAIL_BYTES {
        let cut = tail.len() - DIAG_TAIL_BYTES;
        // Keep the *end* (errors conclude the output), on a char boundary.
        let boundary = (cut..tail.len())
            .find(|&i| tail.is_char_boundary(i))
            .unwrap_or(tail.len());
        tail = format!("[... truncated ...]{}", &tail[boundary..]);
    }
    tail
}

/// Execute an explicitly opted-in, uncached host check with cancellation
/// and process-group cleanup. The caller controls the environment and stdio.
pub fn run_host_check(
    command: &mut std::process::Command,
    timeout_ms: u64,
) -> Result<ExitStatus, ExecError> {
    if is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    isolate_process_group(command);
    let mut child = command.spawn().map_err(ExecError::Io)?;
    wait_with_timeout(&mut child, timeout_ms)
}

pub(crate) fn wait_with_timeout(
    child: &mut Child,
    timeout_ms: u64,
) -> Result<ExitStatus, ExecError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(status) = child.try_wait().map_err(ExecError::Io)? {
            return Ok(status);
        }
        if is_cancelled() {
            kill_child_tree(child);
            return Err(ExecError::Cancelled);
        }
        if Instant::now() >= deadline {
            kill_child_tree(child);
            return Err(ExecError::Timeout { timeout_ms });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
