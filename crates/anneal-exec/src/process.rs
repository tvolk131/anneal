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

pub mod diagnosis;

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
pub(crate) fn run_command(
    action: &Action,
    spec: &SandboxSpec,
    #[cfg(target_os = "macos")] cargo_stdin: Option<std::fs::File>,
) -> Result<CommandOutput, ExecError> {
    if is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let sandbox::PreparedCommand {
        mut cmd,
        _accounts,
        _service_sock_dir,
        _tmp,
    } = sandbox::build_command(action, spec).map_err(ExecError::Sandbox)?;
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

    #[cfg(target_os = "macos")]
    if let Some(stdin) = cargo_stdin {
        cmd.stdin(stdin);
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
        with_sandbox_hint(
            action,
            spec.root,
            exit_code,
            diagnostic_tail(&stderr, &stdout),
        )
    });
    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
        failure_output,
    })
}

/// Ordinary failures and Cargo's rendered diagnostics use the same path
/// mapping and exit status to distinguish isolation errors from tool errors.
pub(crate) fn with_sandbox_hint(
    action: &Action,
    root: &std::path::Path,
    exit_code: i32,
    mut report: String,
) -> String {
    let mut ctx = diagnosis::Context::new(action);
    ctx.sandbox_root = Some(root);
    ctx.exit_code = Some(exit_code);
    let findings = diagnosis::diagnose(&ctx, &report);
    let grade = sandbox::sealed_enforcement_grade();
    let grade = if ctx.action.execution_mode() == ExecutionMode::Sealed {
        grade.as_str()
    } else {
        "unenforced"
    };
    if let Some(hint) = diagnosis::render(&ctx, grade, &findings) {
        if !report.is_empty() {
            report.push('\n');
        }
        report.push_str(&hint);
    }
    report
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
/// Sends `SIGTERM` first with a short grace window so in-sandbox supervisors
/// can tear down child services cleanly, then escalates to `SIGKILL`.
fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: killing the negative PGID targets the process group
            // created by `isolate_process_group`.
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            let grace = Instant::now() + Duration::from_millis(200);
            while Instant::now() < grace {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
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

/// Keep stderr first in the budget, then use the remaining space for
/// stdout. Wrappers such as pnpm can write a banner to stderr while the
/// compiler writes all actionable errors to stdout. Stream ordering is
/// synthetic because the pipes are drained independently.
fn diagnostic_tail(stderr: &[u8], stdout: &[u8]) -> String {
    // Never decode an entire build log to retain a small suffix. Leave one
    // extra byte so an overlong final line still gets a truncation marker.
    fn suffix(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(DIAG_TAIL_BYTES + 1)..])
    }
    let stderr = suffix(stderr);
    let stdout = suffix(stdout);
    let mut lines: Vec<_> = stderr
        .lines()
        .rev()
        .chain(stdout.lines().rev())
        .take(DIAG_TAIL_LINES)
        .collect();
    lines.reverse();
    let mut tail = lines.join("\n");
    if tail.len() > DIAG_TAIL_BYTES {
        const MARKER: &str = "[... truncated ...]";
        let cut = tail.len() + MARKER.len() - DIAG_TAIL_BYTES;
        // Keep the *end* (errors conclude the output), on a char boundary.
        let boundary = (cut..tail.len())
            .find(|&i| tail.is_char_boundary(i))
            .unwrap_or(tail.len());
        tail = format!("{MARKER}{}", &tail[boundary..]);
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

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[test]
    fn compiler_output_uses_the_remaining_stderr_budget() {
        assert_eq!(diagnostic_tail(b"banner\n", b"error\n"), "error\nbanner");
        assert_eq!(diagnostic_tail(b"", b"error\n"), "error");
        let long = "π".repeat(DIAG_TAIL_BYTES);
        let tail = diagnostic_tail(b"stderr", long.as_bytes());
        assert!(tail.len() <= DIAG_TAIL_BYTES);
        assert!(tail.ends_with("π\nstderr"));
        let lines = "stderr\n".repeat(DIAG_TAIL_LINES);
        assert_eq!(
            diagnostic_tail(lines.as_bytes(), b"stdout"),
            lines.trim_end()
        );
    }
}
