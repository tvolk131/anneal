//! Error types for the execution kernel (`ExecError` and `SandboxError`).

use std::fmt;
use std::io;
use std::path::PathBuf;

use anneal_action::{ActionError, ExpectedHash};

use crate::trust::EnforcementGrade;

/// Failure executing an action. (Distinct from a *failed action*, which is a
/// successful execution with a non-zero exit code.)
#[derive(Debug)]
pub enum ExecError {
    /// A filesystem/CAS error during materialization, capture, or caching.
    Io(io::Error),
    /// A native fixed-output download definitively failed (transport, after
    /// retries, or a 4xx). Hash mismatches are `FixedOutputMismatch`, not this.
    Fetch {
        action: String,
        error: crate::fetch::FetchError,
    },
    /// The configured sandbox backend is missing or unusable.
    Sandbox(SandboxError),
    /// The command could not be spawned.
    Spawn(io::Error),
    /// A declared output was not produced.
    MissingOutput(String),
    VerificationFailed {
        action: String,
        reason: String,
    },
    /// An input referenced an action output that has not been produced (the producer
    /// did not run before this action, or the reference is dangling).
    UnresolvedInput {
        action: String,
        output: String,
    },
    /// The action exceeded its timeout and was killed.
    Timeout {
        timeout_ms: u64,
    },
    /// Execution was interrupted by a termination signal (`SIGINT`/`SIGTERM`).
    Cancelled,
    /// The action graph contains a dependency cycle, so no execution order exists.
    DependencyCycle,
    /// A fixed-output (FOD) action declared other than exactly one output. The pin is a
    /// single digest, so it pins a single artifact.
    FixedOutputArity {
        action: String,
        outputs: usize,
    },
    /// A fixed-output (FOD) action produced content whose digest did not match its pin —
    /// a corrupt download, a compromised mirror, or a moved artifact. Fails closed.
    FixedOutputMismatch {
        expected: ExpectedHash,
        actual: ExpectedHash,
    },
    /// The action contract is malformed and was rejected before materialization.
    InvalidAction(ActionError),
    /// A tool query exited nonzero. Queries provide analysis facts, so a failed
    /// query is a build error, never cached; the stderr tail is carried for the
    /// diagnostic.
    QueryFailed {
        name: String,
        exit_code: i32,
        stderr_tail: String,
    },
    /// The `require_enforced` floor is set and this platform's sealed sandbox
    /// delivers a weaker grade — fail loudly rather than degrade silently (§2.8).
    EnforcementBelowFloor {
        grade: EnforcementGrade,
    },
    /// The `require_enforced` floor is set, which forbids host-probed toolchains.
    HostToolchainUnderEnforcementFloor {
        toolchain: String,
    },
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecError::Io(e) => write!(f, "I/O error: {e}"),
            ExecError::Fetch { action, error } => {
                write!(f, "action {action:?}: {error}")
            }
            ExecError::Sandbox(e) => write!(f, "{e}"),
            ExecError::Spawn(e) => write!(f, "failed to spawn command: {e}"),
            ExecError::MissingOutput(name) => {
                write!(f, "action did not produce declared output {name:?}")
            }
            ExecError::VerificationFailed { action, reason } => {
                write!(f, "cannot verify {action:?}: {reason}")
            }
            ExecError::UnresolvedInput { action, output } => {
                write!(
                    f,
                    "input references unproduced output {output:?} of action {action:?}"
                )
            }
            ExecError::Timeout { timeout_ms } => {
                write!(f, "action exceeded its {timeout_ms}ms timeout")
            }
            ExecError::Cancelled => write!(f, "execution interrupted by signal"),
            ExecError::DependencyCycle => {
                write!(f, "action graph contains a dependency cycle")
            }
            ExecError::FixedOutputArity { action, outputs } => write!(
                f,
                "fixed-output action {action:?} must declare exactly one output, has {outputs}"
            ),
            ExecError::FixedOutputMismatch { expected, actual } => write!(
                f,
                "fixed-output hash mismatch: expected {}, fetched {}",
                expected.to_hex(),
                actual.to_hex()
            ),
            ExecError::InvalidAction(error) => write!(f, "invalid action: {error}"),
            ExecError::QueryFailed {
                name,
                exit_code,
                stderr_tail,
            } => write!(
                f,
                "query {name:?} exited with code {exit_code}: {stderr_tail}"
            ),
            ExecError::EnforcementBelowFloor { grade } => write!(
                f,
                "enforcement floor not met: this platform's sealed sandbox delivers \
                 `{grade}`, but `require_enforced` demands `enforced`; run on a \
                 Linux-namespace platform or drop the floor"
            ),
            ExecError::HostToolchainUnderEnforcementFloor { toolchain } => write!(
                f,
                "enforcement floor not met: toolchain `{toolchain}` is host-probed, \
                 which is forbidden under `--require-enforced`; pin it via \
                 `ANNEAL_TOOLCHAIN_MANIFEST` (Nix) or `anneal.toml` archive hashes"
            ),
        }
    }
}

impl From<io::Error> for ExecError {
    fn from(e: io::Error) -> Self {
        ExecError::Io(e)
    }
}

impl std::error::Error for ExecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ExecError::Io(e) | ExecError::Spawn(e) => Some(e),
            ExecError::Sandbox(e) => Some(e),
            ExecError::InvalidAction(e) => Some(e),
            _ => None,
        }
    }
}

/// Failure setting up the OS sandbox backend before the action command starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// Read-only mounts exceed bubblewrap's argument budget. Grouping their
    /// directory would prevent a declared write.
    TooManyReadOnlyMounts {
        directory: PathBuf,
        inputs: usize,
        limit: usize,
    },
    /// Linux sealed execution needs `bwrap` to be installed on the host.
    BubblewrapNotFound,
    /// `bwrap` was present, but a small namespace self-test failed.
    BubblewrapProbeFailed {
        program: PathBuf,
        status: Option<i32>,
        stderr: String,
    },
    /// Linux sealed execution could not prepare synthetic account files.
    SyntheticEtcFailed { message: String },
    /// The child process could not be prepared with sealed/permeable fd hardening.
    ProcessHardeningFailed { message: String },
    /// The action requires isolated local IPC (e.g. private TCP loopback or sealed
    /// Unix sockets), which cannot be provided safely without falling back to host networking.
    IsolatedLoopbackUnavailable { reason: String },
    /// Preparing the private per-action service socket directory failed.
    ServiceIpcSetupFailed { message: String },
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SandboxError::TooManyReadOnlyMounts { directory, inputs, limit } => write!(
                f,
                "cannot seal {} read-only inputs under `{}` within the bubblewrap limit of {}. Group inputs in a tree or move writable paths to a separate directory",
                inputs, directory.display(), limit
            ),
            SandboxError::BubblewrapNotFound => write!(
                f,
                "sealed Linux execution requires bubblewrap (`bwrap`) on PATH"
            ),
            SandboxError::BubblewrapProbeFailed {
                program,
                status,
                stderr,
            } => {
                let status = status
                    .map(|code| format!("exit status {code}"))
                    .unwrap_or_else(|| "no exit status".to_owned());
                if stderr.is_empty() {
                    write!(
                        f,
                        "bubblewrap at `{}` failed the sandbox self-test ({status})",
                        program.display()
                    )
                } else {
                    write!(
                        f,
                        "bubblewrap at `{}` failed the sandbox self-test ({status}): {}",
                        program.display(),
                        stderr
                    )
                }
            }
            SandboxError::SyntheticEtcFailed { message } => {
                write!(f, "failed to prepare synthetic sandbox /etc: {message}")
            }
            SandboxError::ProcessHardeningFailed { message } => {
                write!(
                    f,
                    "failed to prepare sandboxed process file descriptors: {message}"
                )
            }
            SandboxError::IsolatedLoopbackUnavailable { reason } => {
                write!(f, "isolated service networking unavailable: {reason}")
            }
            SandboxError::ServiceIpcSetupFailed { message } => {
                write!(
                    f,
                    "failed to prepare private sandbox service socket directory: {message}"
                )
            }
        }
    }
}

impl std::error::Error for SandboxError {}
