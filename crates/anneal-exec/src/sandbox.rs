//! The sandbox (§7.3, §7.4): OS isolation and environment hermeticity.
//!
//! Answers *what is the action allowed to do?* It builds the [`Command`] that the
//! executor spawns, applying the isolation appropriate to the action's
//! [`ExecutionMode`]. This is the only OS-specific module; it sits behind a `cfg`
//! seam (macOS `sandbox-exec`, Linux `bubblewrap` namespaces and bind mounts).
//!
//! ## What is enforced
//!
//! * **Environment hermeticity (all platforms, sealed & permeable):** the
//!   environment is cleared and reset to canonical, deterministic values (§7.4);
//!   only `env`-declared variables are added on top. There is no host passthrough.
//! * **Network denial (sealed):** Linux sealed actions get a private network
//!   namespace; macOS sealed actions use a `sandbox-exec` profile that denies network —
//!   **unless** the action carries the network capability (`Action::allows_network`),
//!   as a fixed-output fetch does (§FOD), where the output hash fences the impurity.
//! * **Strict filesystem visibility (Linux sealed):** `bubblewrap` exposes the
//!   prepared work tree, private `HOME`/`TMPDIR`, synthetic `/etc/passwd` and
//!   `/etc/group`, `/proc`, `/dev`, and declared toolchain roots only. Declared
//!   inputs are overmounted read-only inside `/work`. Linux sealed actions also drop
//!   effective capabilities, run in a new session, get a private `/dev/shm`, require
//!   a user namespace with a fixed uid/gid, and try to isolate cgroup namespaces when
//!   the host supports it.
//! * **Filesystem visibility (macOS sealed):** `sandbox-exec` applies a generated
//!   Seatbelt profile that denies network by default and denies undeclared host file
//!   reads/writes, while allowing the prepared sandbox, declared toolchains, and a
//!   small Darwin runtime surface. This is not Linux-style namespace isolation.
//!   `native` mode applies no isolation and inherits the host env.
//!
//! The concise rule-author contract is `docs/sandbox-contract.md`; this module owns
//! the local OS-specific implementation.

use std::collections::BTreeMap;
use std::io;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::SandboxError;
use anneal_action::{Action, ExecutionMode, LocalIpc};

#[cfg(target_os = "linux")]
use std::ffi::OsStr;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod overlay;
#[cfg(target_os = "linux")]
pub(crate) use overlay::host::writable_tree_overlay;

/// The enforcement grade this host's **sealed** backend delivers (DESIGN.md
/// §2.8). A platform fact, not an action property: Linux bubblewrap is
/// structural absence (and a missing/unusable bwrap fails the build rather
/// than degrading, so `Enforced` is accurate whenever a sealed action actually
/// runs); macOS Seatbelt is loud policy interception; the no-backend cfg
/// fallback applies no isolation at all.
pub(crate) fn sealed_enforcement_grade() -> crate::trust::EnforcementGrade {
    if cfg!(target_os = "linux") {
        crate::trust::EnforcementGrade::Enforced
    } else if cfg!(target_os = "macos") {
        crate::trust::EnforcementGrade::LoudBestEffort
    } else {
        crate::trust::EnforcementGrade::Unenforced
    }
}

/// Check availability of the configured sealed backend without executing a build.
pub fn probe_sandbox() -> Result<crate::EnforcementGrade, String> {
    #[cfg(target_os = "linux")]
    bwrap_program()
        .and_then(|p| ensure_bwrap_works(&p, false))
        .map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    if !Command::new("/usr/bin/sandbox-exec")
        .args([
            "-p",
            "(version 1)(allow default)(deny network*)",
            "/usr/bin/true",
        ])
        .status()
        .is_ok_and(|s| s.success())
    {
        return Err("Seatbelt sandbox-exec probe failed".into());
    }
    Ok(sealed_enforcement_grade())
}

/// Everything the sandbox needs that is not on the action itself.
pub(crate) struct SandboxSpec<'a> {
    pub command: &'a [String],
    pub mode: ExecutionMode,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub root: &'a Path,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub tree_mounts: &'a BTreeMap<PathBuf, PathBuf>,
    pub cwd: &'a Path,
    pub home: &'a Path,
    pub tmp: &'a Path,
    pub env: &'a BTreeMap<String, String>,
    /// Optional per-action `RUSTC_WRAPPER` compiler-cache session mount.
    pub rustc_cache: Option<&'a crate::rustc_cache::RustcCacheMount>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub artifact_mount: Option<crate::test_artifacts::Mount<'a>>,
}

/// Guest working directory as observed inside a sealed sandbox.
pub(crate) fn guest_cwd_for(root: &Path, cwd: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let rel = cwd.strip_prefix(root).unwrap_or_else(|_| Path::new(""));
        if rel.as_os_str().is_empty() {
            PathBuf::from(GUEST_ROOT)
        } else {
            Path::new(GUEST_ROOT).join(rel)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
    }
}

struct EnvPaths {
    cwd: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
}

#[cfg(target_os = "linux")]
const GUEST_ROOT: &str = "/work";
#[cfg(target_os = "linux")]
const GUEST_HOME: &str = "/home/anneal";
#[cfg(target_os = "linux")]
const GUEST_TMP: &str = "/tmp";
#[cfg(target_os = "linux")]
const SANDBOX_UID: &str = "1000";
#[cfg(target_os = "linux")]
const SANDBOX_GID: &str = "1000";

/// Keep any temporary bind sources alive until the child has finished.
pub(crate) struct PreparedCommand {
    pub cmd: Command,
    /// Synthetic account files and disk-backed overlay uppers (Linux).
    pub _accounts: Option<LaunchFiles>,
    pub _service_sock_dir: Option<tempfile::TempDir>,
    /// Short `TMPDIR` for tests on macOS.
    pub _tmp: Option<ShortTmp>,
}

/// A private directory with a short path. macOS limits Unix socket paths to
/// 104 bytes, and a `TMPDIR` below the store leaves too few of them for a
/// test's own names. Linux mounts its private directory at `/tmp` instead.
pub(crate) struct ShortTmp(PathBuf);

impl ShortTmp {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn create() -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(crate::process::diagnosis::MACOS_TMP_PREFIX)
            .tempdir_in("/private/tmp")?;
        Ok(ShortTmp(dir.keep()))
    }
}

impl Drop for ShortTmp {
    fn drop(&mut self) {
        // Tests can leave directories that they made read-only.
        let _ = anneal_store::remove_dir_all_resilient(&self.0);
    }
}

/// Host-side mount sources that must outlive the child. Dropped after the
/// child has exited, which removes them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct LaunchFiles {
    _etc: tempfile::TempDir,
    #[cfg(target_os = "linux")]
    _uppers: Option<overlay::host::Uppers>,
}

pub(crate) fn build_command(
    action: &Action,
    spec: &SandboxSpec,
) -> Result<PreparedCommand, SandboxError> {
    if action.local_ipc() != LocalIpc::None && spec.mode != ExecutionMode::Sealed {
        return Err(SandboxError::IsolatedLoopbackUnavailable {
            reason: format!(
                "action requires isolated local IPC (`{:?}`), which is only permitted in \
                 `sealed` execution mode (refusing to fall back to unisolated host networking)",
                action.local_ipc()
            ),
        });
    }

    let short_tmp =
        (cfg!(target_os = "macos") && action.is_test() && spec.mode == ExecutionMode::Sealed)
            .then(ShortTmp::create)
            .transpose()
            .map_err(|e| SandboxError::ServiceIpcSetupFailed {
                message: e.to_string(),
            })?;
    let spec = &SandboxSpec {
        tmp: short_tmp.as_ref().map_or(spec.tmp, |tmp| tmp.0.as_path()),
        ..*spec
    };

    #[cfg(target_os = "linux")]
    let (mut cmd, accounts, service_sock_dir, service_sock_env) = wrap(action, spec)?;
    #[cfg(target_os = "macos")]
    let (mut cmd, accounts, service_sock_dir, service_sock_env) = {
        let (cmd, service_sock_dir, service_sock_env) = wrap(action, spec)?;
        (cmd, None, service_sock_dir, service_sock_env)
    };
    #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
    let (mut cmd, accounts, service_sock_dir, service_sock_env) = {
        if action.local_ipc() != LocalIpc::None {
            return Err(SandboxError::IsolatedLoopbackUnavailable {
                reason:
                    "this platform has no sealed sandbox backend capable of isolating service IPC"
                        .to_owned(),
            });
        }
        (wrap(action, spec)?, None, None, None)
    };

    match spec.mode {
        ExecutionMode::Sealed | ExecutionMode::Permeable => {
            apply_canonical_env(&mut cmd, spec, env_paths(spec), service_sock_env.as_deref());
            apply_sandbox_process_hardening(&mut cmd)?;
        }
        // Native runs directly with the inherited host environment (§7.2).
        ExecutionMode::Native => {}
    }

    Ok(PreparedCommand {
        cmd,
        _accounts: accounts,
        _service_sock_dir: service_sock_dir,
        _tmp: short_tmp,
    })
}

fn apply_sandbox_process_hardening(cmd: &mut Command) -> Result<(), SandboxError> {
    // Default stdio is fully nulled (no host terminal leaks into the action).
    // The executor re-pipes stdout/stderr to fresh pipes for failure
    // diagnostics (`run_command`) — equally hermetic; stdin stays null.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        let fds = inherited_fds_to_cloexec()?;
        unsafe {
            cmd.pre_exec(move || mark_fds_cloexec(&fds));
        }
    }

    Ok(())
}

#[cfg(unix)]
fn inherited_fds_to_cloexec() -> Result<Vec<RawFd>, SandboxError> {
    let mut fds = Vec::new();
    for entry in std::fs::read_dir(fd_directory()).map_err(process_hardening_error)? {
        let entry = entry.map_err(process_hardening_error)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(fd) = name.parse::<RawFd>() else {
            continue;
        };
        if fd > libc::STDERR_FILENO {
            fds.push(fd);
        }
    }
    fds.sort_unstable();
    fds.dedup();
    Ok(fds)
}

#[cfg(unix)]
fn fd_directory() -> &'static Path {
    if cfg!(target_os = "linux") {
        Path::new("/proc/self/fd")
    } else {
        Path::new("/dev/fd")
    }
}

#[cfg(unix)]
fn mark_fds_cloexec(fds: &[RawFd]) -> io::Result<()> {
    for &fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(error);
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn process_hardening_error(error: io::Error) -> SandboxError {
    SandboxError::ProcessHardeningFailed {
        message: error.to_string(),
    }
}

/// Choose the program to actually launch, wrapping in the OS isolation layer for
/// sealed mode where available.
#[cfg(target_os = "macos")]
fn wrap(
    action: &Action,
    spec: &SandboxSpec,
) -> Result<(Command, Option<tempfile::TempDir>, Option<PathBuf>), SandboxError> {
    let argv = spec.command;
    let program = &argv[0];
    let args = &argv[1..];

    let mut service_sock_dir = None;
    let mut service_sock_env = None;

    let mut cmd = match spec.mode {
        ExecutionMode::Sealed => {
            match action.local_ipc() {
                LocalIpc::None => {}
                LocalIpc::UnixSockets | LocalIpc::HostLoopback => {
                    let dir = tempfile::Builder::new()
                        .prefix("asvc-")
                        .tempdir_in("/tmp")
                        .map_err(|e| SandboxError::ServiceIpcSetupFailed {
                            message: e.to_string(),
                        })?;
                    let canonical =
                        std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_owned());
                    service_sock_env = Some(canonical);
                    service_sock_dir = Some(dir);
                }
                LocalIpc::PrivateLoopback => {
                    return Err(SandboxError::IsolatedLoopbackUnavailable {
                        reason: "macOS Seatbelt does not provide a private network namespace; \
                                 isolated TCP loopback requires Linux (`bwrap --unshare-net`). \
                                 Use Unix domain socket transport (`network = \"unix\"`) for \
                                 portable macOS+Linux isolated services, or run on Linux \
                                 (e.g. `scripts/test-linux-sandbox-docker.sh`)."
                            .to_owned(),
                    });
                }
            }
            let profile = macos_profile(action, spec, service_sock_dir.as_ref().map(|d| d.path()))
                .map_err(process_hardening_error)?;
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.arg("-p").arg(profile).arg("--").arg(program).args(args);
            cmd
        }
        ExecutionMode::Permeable | ExecutionMode::Native => {
            let mut cmd = Command::new(program);
            cmd.args(args);
            cmd
        }
    };
    cmd.current_dir(spec.cwd);
    Ok((cmd, service_sock_dir, service_sock_env))
}

#[cfg(target_os = "macos")]
fn macos_profile(
    action: &Action,
    spec: &SandboxSpec,
    service_sock_dir: Option<&Path>,
) -> io::Result<String> {
    let mut read_paths = Vec::new();
    let mut write_paths = Vec::new();

    // The dynamic loader and /bin/sh read the root directory itself; this does not
    // grant recursive host reads.
    read_paths.push(PathBuf::from("/"));

    for path in [
        "/System",
        "/Library",
        "/usr/lib",
        "/usr/share",
        "/private/var/db",
        "/private/var/select",
        // Apple's LibreSSL reads /private/etc/ssl/openssl.cnf at library init
        // (and ignores OPENSSL_CONF), so anything linking system libcurl —
        // rustup-distributed cargo, git — aborts without it. Same near-constant
        // Darwin runtime class as /private/var/select above.
        "/private/etc/ssl",
        "/Library/Apple/usr/libexec/oah",
        "/System/Library/Apple/usr/libexec/oah",
        "/System/Library/LaunchDaemons/com.apple.oahd.plist",
        "/Library/Apple/System/Library/LaunchDaemons/com.apple.oahd.plist",
    ] {
        push_existing_path(&mut read_paths, Path::new(path));
    }

    push_path_and_canonical(&mut read_paths, spec.root);
    push_path_and_canonical(&mut write_paths, spec.root);
    push_path_and_canonical(&mut read_paths, spec.home);
    push_path_and_canonical(&mut write_paths, spec.home);
    push_path_and_canonical(&mut read_paths, spec.tmp);
    push_path_and_canonical(&mut write_paths, spec.tmp);
    if let Some(sock_dir) = service_sock_dir {
        push_path_and_canonical(&mut read_paths, sock_dir);
        push_path_and_canonical(&mut write_paths, sock_dir);
    }

    for toolchain in action.toolchains().values() {
        for root in toolchain.read_only_roots() {
            push_path_and_canonical(&mut read_paths, root);
        }
    }

    if let Some(rc) = spec.rustc_cache {
        push_path_and_canonical(&mut read_paths, &rc.wrapper_host_path);
        for library in rc.runtime_closure.iter() {
            push_path_and_canonical(&mut read_paths, library);
        }
    }

    let mut profile = String::from(
        r#"(version 1)
(deny default)
(deny file-write-setugid)
(allow process*)
(allow sysctl-read)
(allow ipc-posix*)
(allow ipc-sysv*)
(allow system-socket)
(allow signal (target same-sandbox))
(allow mach-lookup)
(allow file-read-metadata (subpath "/"))
(allow file*
       (literal "/dev/null")
       (literal "/dev/random")
       (literal "/dev/stderr")
       (literal "/dev/stdin")
       (literal "/dev/stdout")
       (literal "/dev/tty")
       (literal "/dev/urandom")
       (literal "/dev/zero")
       (literal "/dev/dtracehelper")
       (subpath "/dev/fd"))
(allow file*
       (literal "/dev/ptmx")
       (regex #"^/dev/pty[a-z]+")
       (regex #"^/dev/ttys[0-9]+"))
"#,
    );

    if action.allows_network() {
        profile.push_str(
            r#"(allow network*)
(allow file-read-metadata
       (literal "/etc")
       (literal "/etc/hosts")
       (literal "/etc/resolv.conf")
       (literal "/private/etc")
       (literal "/private/etc/hosts")
       (literal "/private/etc/resolv.conf")
       (literal "/private/var/run/resolv.conf"))
(allow file-read*
       (literal "/private/etc/hosts")
       (literal "/private/var/run/resolv.conf"))
"#,
        );
    }

    if action.local_ipc() == LocalIpc::HostLoopback {
        // Seatbelt's `localhost` covers every address of this machine, not
        // only 127.0.0.1 and ::1. Name lookup of `localhost` reads the hosts
        // file. Other names still need the denied resolver socket.
        profile.push_str(
            r#"(allow network-bind network-inbound (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
(allow file-read* (literal "/etc/hosts") (literal "/private/etc/hosts"))
"#,
        );
    }

    {
        // Scope Unix domain sockets strictly to this action's private
        // directories, matching Linux, where a sealed action's namespaces hide
        // the host's sockets. All IP/TCP/UDP and all Unix sockets outside
        // these private subtrees remain denied.
        let mut unix_subpaths = Vec::new();
        push_path_and_canonical(&mut unix_subpaths, spec.root);
        push_path_and_canonical(&mut unix_subpaths, spec.home);
        push_path_and_canonical(&mut unix_subpaths, spec.tmp);
        if let Some(sock_dir) = service_sock_dir {
            push_path_and_canonical(&mut unix_subpaths, sock_dir);
        }
        for (op, end) in [
            ("network-bind", "local"),
            ("network-inbound", "local"),
            ("network-outbound", "remote"),
        ] {
            profile.push_str("(allow ");
            profile.push_str(op);
            for p in &unix_subpaths {
                profile.push_str("\n       (");
                profile.push_str(end);
                profile.push_str(" unix-socket (subpath ");
                profile.push_str(&sbpl_string(p));
                profile.push_str("))");
            }
            profile.push_str(")\n");
        }
    }

    if let Some(socket) = spec.rustc_cache.and_then(|mount| mount.socket.as_ref()) {
        let mut sock_literals = Vec::new();
        push_path_and_canonical(&mut sock_literals, &socket.host);
        profile.push_str("(allow network-outbound");
        for p in &sock_literals {
            profile.push_str("\n       (remote unix-socket (path-literal ");
            profile.push_str(&sbpl_string(p));
            profile.push_str("))");
        }
        profile.push_str(")\n(allow file-read* file-write*");
        for p in &sock_literals {
            profile.push_str("\n       (literal ");
            profile.push_str(&sbpl_string(p));
            profile.push(')');
        }
        profile.push_str(")\n");
    }

    append_path_rule(&mut profile, "file-read*", &read_paths);
    append_path_rule(&mut profile, "file-write*", &write_paths);
    if crate::test_vendor::enabled(action) {
        let vendor = spec.cwd.canonicalize()?.join("vendor");
        profile.push_str(&format!(
            "(deny file-write* (subpath {}))\n",
            sbpl_string(&vendor)
        ));
    }
    // A local store puts the sandbox under the checkout. Tools that walk
    // ancestors must not discover the host Git repository or Cargo config
    // through the general metadata allowance. Keep staged paths visible.
    let root = std::fs::canonicalize(spec.root).unwrap_or_else(|_| spec.root.to_owned());
    let mut markers = vec![".git"];
    if action.toolchains().contains_key("rust") {
        markers.extend(["Cargo.toml", ".cargo/config", ".cargo/config.toml"]);
    }
    profile.push_str("(deny file-read-metadata (with errno ENOENT)");
    for parent in root.ancestors().skip(1) {
        for name in &markers {
            profile.push_str(" (literal ");
            profile.push_str(&sbpl_string(&parent.join(name)));
            profile.push(')');
        }
    }
    profile.push_str(")\n");
    Ok(profile)
}

#[cfg(target_os = "macos")]
fn push_existing_path(paths: &mut Vec<PathBuf>, path: &Path) {
    if path.exists() {
        push_path_and_canonical(paths, path);
    }
}

#[cfg(target_os = "macos")]
fn push_path_and_canonical(paths: &mut Vec<PathBuf>, path: &Path) {
    push_unique_path(paths, path.to_path_buf());
    if let Ok(canonical) = std::fs::canonicalize(path) {
        push_unique_path(paths, canonical);
    }
}

#[cfg(target_os = "macos")]
fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

#[cfg(target_os = "macos")]
fn append_path_rule(profile: &mut String, operation: &str, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    profile.push_str("(allow ");
    profile.push_str(operation);
    for path in paths {
        profile.push('\n');
        if path == Path::new("/") {
            profile.push_str("       (literal ");
        } else {
            profile.push_str("       (subpath ");
        }
        profile.push_str(&sbpl_string(path));
        profile.push(')');
    }
    profile.push_str(")\n");
}

#[cfg(target_os = "macos")]
fn sbpl_string(path: &Path) -> String {
    let mut out = String::from("\"");
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Plan the read-only input binds (see `sandbox/overlay.rs` for the
/// contract). Writable inputs, outputs and state paths stay writable; tree
/// mounts are placed afterwards.
#[cfg(target_os = "linux")]
fn plan_binds(
    action: &Action,
    spec: &SandboxSpec,
    other_args: usize,
) -> Result<overlay::Plan, SandboxError> {
    let request = overlay::Request {
        read_only: action
            .inputs()
            .values()
            .filter(|i| !i.writable && !crate::staging::mount_tree(action, i))
            .map(|i| i.path.as_path())
            .collect(),
        writes: action
            .outputs()
            .values()
            .chain(action.states().iter().flat_map(|s| &s.paths))
            .chain(
                action
                    .inputs()
                    .values()
                    .filter(|i| i.writable)
                    .map(|i| &i.path),
            )
            .map(PathBuf::as_path)
            .collect(),
        mounts: spec
            .tree_mounts
            .keys()
            .chain(
                action
                    .inputs()
                    .values()
                    .filter(|i| crate::staging::mount_tree(action, i))
                    .map(|i| &i.path),
            )
            .map(PathBuf::as_path)
            .collect(),
        other_args,
        group: action
            .env()
            .get(overlay::GROUP_INPUTS_ENV)
            .map(String::as_str)
            == Some("1"),
    };
    // Directories under an immutable view must already exist as real
    // directories. Never follow a symlink into the host for a writable bind.
    overlay::plan(&request, &mut |rel| {
        overlay::host::create_real_dir(spec.cwd, rel).is_ok()
    })
    .map_err(|o| SandboxError::TooManyReadOnlyMounts {
        directory: o.directory,
        inputs: o.inputs,
        limit: overlay::BWRAP_MAX_ARGS,
    })
}

#[cfg(target_os = "linux")]
type LinuxCommand = (
    Command,
    Option<LaunchFiles>,
    Option<tempfile::TempDir>,
    Option<PathBuf>,
);

#[cfg(target_os = "linux")]
fn wrap(action: &Action, spec: &SandboxSpec) -> Result<LinuxCommand, SandboxError> {
    let argv = spec.command;
    let program = &argv[0];
    let args = &argv[1..];

    let mut accounts = None;
    let mut uppers: Option<overlay::host::Uppers> = None;
    let mut service_sock_env = None;
    let cmd = match spec.mode {
        ExecutionMode::Sealed => {
            let bwrap = bwrap_program()?;
            ensure_bwrap_works(&bwrap, action.allows_network())?;
            let include_hosts = matches!(
                action.local_ipc(),
                LocalIpc::PrivateLoopback | LocalIpc::HostLoopback
            );
            let synthetic_etc = accounts
                .insert(prepare_synthetic_etc(include_hosts)?)
                .path();
            if action.local_ipc() != LocalIpc::None {
                let host_sock_dir = spec.tmp.join("asvc");
                std::fs::create_dir_all(&host_sock_dir).map_err(|e| {
                    SandboxError::ServiceIpcSetupFailed {
                        message: e.to_string(),
                    }
                })?;
                service_sock_env = Some(PathBuf::from(GUEST_TMP).join("asvc"));
            }
            let mut cmd = Command::new(bwrap);
            bwrap_isolation_args(&mut cmd, "anneal", action.allows_network());

            cmd.arg("--dir")
                .arg(GUEST_ROOT)
                .arg("--bind")
                .arg(spec.root)
                .arg(GUEST_ROOT)
                .arg("--dir")
                .arg("/home")
                .arg("--dir")
                .arg(GUEST_HOME)
                .arg("--bind")
                .arg(spec.home)
                .arg(GUEST_HOME)
                .arg("--dir")
                .arg(GUEST_TMP)
                .arg("--bind")
                .arg(spec.tmp)
                .arg(GUEST_TMP);

            cmd.arg("--dir")
                .arg("/etc")
                .arg("--ro-bind")
                .arg(synthetic_etc.join("passwd"))
                .arg("/etc/passwd")
                .arg("--ro-bind")
                .arg(synthetic_etc.join("group"))
                .arg("/etc/group");
            if include_hosts {
                cmd.arg("--ro-bind")
                    .arg(synthetic_etc.join("hosts"))
                    .arg("/etc/hosts");
            }

            // Toolchains often share closure paths (glibc, zlib, ...). Bind
            // each distinct root once and skip roots inside another declared
            // root: the guest sees the same host files at the same paths,
            // with fewer mounts and arguments. Every later bind rescans the
            // mount table, so this also cheapens per-input binds.
            let mut parents = std::collections::BTreeSet::new();
            for root in distinct_roots(
                action
                    .toolchains()
                    .values()
                    .flat_map(|t| t.read_only_roots()),
            ) {
                for dir in parent_dirs(root) {
                    if parents.insert(dir.clone()) {
                        cmd.arg("--dir").arg(dir);
                    }
                }
                cmd.arg("--ro-bind").arg(root).arg(root);
            }

            // Wheel executables such as Ruff request the system ELF loader by
            // absolute path. Only alias a loader in the Python Nix closure.
            // Its declared path is also part of the action environment and key.
            if let (Some(python), Some(loader)) = (
                action.toolchains().get("python"),
                action.env().get("ANNEAL_PYTHON_ELF_INTERPRETER"),
            ) {
                let loader = Path::new(loader);
                let guest = match std::env::consts::ARCH {
                    "aarch64" => Some("/lib/ld-linux-aarch64.so.1"),
                    "x86_64" => Some("/lib64/ld-linux-x86-64.so.2"),
                    _ => None,
                };
                if let Some(guest) = guest.map(Path::new) {
                    if !python.is_host_probed()
                        && loader.starts_with("/nix/store")
                        && loader.file_name() == guest.file_name()
                        && !loader
                            .components()
                            .any(|c| c == std::path::Component::ParentDir)
                        && python
                            .read_only_roots()
                            .iter()
                            .any(|r| loader.starts_with(r))
                        && loader.is_file()
                    {
                        cmd.arg("--dir")
                            .arg(guest.parent().unwrap())
                            .arg("--symlink")
                            .arg(loader)
                            .arg(guest);
                    }
                }
            }

            // Node uses /bin/sh for child_process.exec, and checked-in CLIs
            // commonly use #!/usr/bin/env node. Expose only the tools in
            // the declared Nix runtime, never the host directories.
            // PostgreSQL initdb also uses /bin/sh through popen to check
            // the adjacent postgres executable. It needs no env alias.
            if let Some(runtime) = action.nix_shell_runtime() {
                for (tool, dir) in [("env", "/usr/bin"), ("sh", "/bin")] {
                    if tool == "env" && action.node_shebang_runtime().is_none() {
                        continue;
                    }
                    if let Some(path) = runtime
                        .bin_dirs()
                        .iter()
                        .filter(|bin| runtime.read_only_roots().iter().any(|r| bin.starts_with(r)))
                        .map(|bin| bin.join(tool))
                        .find(|path| path.is_file())
                    {
                        cmd.args(["--dir", dir, "--symlink"])
                            .arg(path)
                            .arg(Path::new(dir).join(tool));
                    }
                }
            }

            use crate::test_artifacts::{Mount, GUEST_VIEW};
            match spec.artifact_mount {
                Some(Mount::Compile(dir)) => {
                    cmd.arg("--ro-bind").arg(dir).arg(GUEST_VIEW);
                }
                Some(Mount::Test(dir)) => {
                    cmd.arg("--overlay-src")
                        .arg(dir)
                        .arg("--tmp-overlay")
                        .arg(GUEST_VIEW);
                }
                None => {}
            }

            if let Some(rc) = spec.rustc_cache {
                // Mount wrapper binary read-only and the single Unix socket into `/tmp`.
                cmd.arg("--ro-bind")
                    .arg(&rc.wrapper_host_path)
                    .arg(&rc.wrapper_guest_path);
                if let Some(socket) = &rc.socket {
                    cmd.arg("--bind").arg(&socket.host).arg(&socket.guest);
                }
                // Ensure the dynamic linker can load `anneal-rustc-wrapper` even when
                // the workspace uses a Nix-only toolchain manifest.
                let already_mounted = |p: &Path| {
                    action
                        .toolchains()
                        .values()
                        .flat_map(|t| t.read_only_roots())
                        .any(|r| r == p)
                };
                // Nix-built wrappers can accompany independently pinned Cargo.
                // Expose only the files needed by the wrapper's loader.
                for library in rc.runtime_closure.iter() {
                    if !action
                        .toolchains()
                        .values()
                        .flat_map(|t| t.read_only_roots())
                        .any(|root| library.starts_with(root))
                    {
                        add_parent_dirs(&mut cmd, library);
                        cmd.arg("--ro-bind").arg(library).arg(library);
                    }
                }
                for sys in [
                    "/lib",
                    "/lib64",
                    "/usr/lib",
                    "/usr/lib64",
                    "/etc/ld.so.cache",
                ] {
                    let p = Path::new(sys);
                    if p.exists() && !already_mounted(p) {
                        add_parent_dirs(&mut cmd, p);
                        cmd.arg("--ro-bind").arg(p).arg(p);
                    }
                }
            }

            let cwd = guest_cwd(spec);
            let join = |base: &Path, rel: &Path| {
                if rel.as_os_str().is_empty() {
                    base.to_path_buf()
                } else {
                    base.join(rel)
                }
            };
            // Include every toolchain bind, the nine trailing bwrap arguments
            // and each tree mount: a read-only bind takes three arguments,
            // `--overlay-src SRC --overlay UPPER WORK DEST` six.
            let tree_args: usize = spec
                .tree_mounts
                .keys()
                .map(|path| match overlay::host::writable_input(action, path) {
                    Some(_) => 6,
                    None => 3,
                })
                .sum();
            let other_args = cmd.get_args().len() + 9 + argv.len() + tree_args;
            for bind in plan_binds(action, spec, other_args)?.binds {
                cmd.arg(match bind.access {
                    overlay::Access::ReadOnly => "--ro-bind",
                    overlay::Access::Writable => "--bind",
                })
                .arg(join(spec.cwd, &bind.path))
                .arg(join(&cwd, &bind.path));
            }
            for (path, source) in spec.tree_mounts {
                if overlay::host::writable_input(action, path).is_some() {
                    // Experimental (`overlay::host::writable_tree_overlay`):
                    // writes land in a per-launch disk upper beside the
                    // sandbox root, never in `source` and never in RAM.
                    // Without overlay support the launch fails; a writable
                    // input is never silently mounted read-only, nor a store
                    // path writable.
                    let uppers = match &mut uppers {
                        Some(uppers) => uppers,
                        None => uppers.insert(overlay_uppers(spec.root)?),
                    };
                    let (upper, work) = uppers
                        .add(source)
                        .map_err(|e| overlay_unavailable(spec.root, &e.to_string()))?;
                    cmd.arg("--overlay-src")
                        .arg(source)
                        .arg("--overlay")
                        .arg(upper)
                        .arg(work)
                        .arg(cwd.join(path));
                } else {
                    cmd.arg("--ro-bind").arg(source).arg(cwd.join(path));
                }
            }

            cmd.arg("--proc")
                .arg("/proc")
                .arg("--dev")
                .arg("/dev")
                .arg("--tmpfs")
                .arg("/dev/shm")
                .arg("--chdir")
                .arg(guest_cwd(spec))
                .arg("--")
                .arg(program)
                .args(args);
            cmd
        }
        ExecutionMode::Permeable | ExecutionMode::Native => {
            let mut cmd = Command::new(program);
            cmd.args(args).current_dir(spec.cwd);
            cmd
        }
    };
    let files = accounts.map(|etc| LaunchFiles {
        _etc: etc,
        _uppers: uppers,
    });
    Ok((cmd, files, None, service_sock_env))
}

/// Disk-backed overlay uppers for a sandbox at `root`: a hidden sibling of
/// the root, so the guest never sees it and store recovery sweeps it after a
/// crash. Staging only routes a tree here after a successful probe; this
/// rechecks the actual directory and fails the launch rather than fall back
/// to an unbounded RAM upper.
#[cfg(target_os = "linux")]
fn overlay_uppers(root: &Path) -> Result<overlay::host::Uppers, SandboxError> {
    let parent = root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| overlay_unavailable(root, "the sandbox root has no parent directory"))?;
    if !overlay::host::overlay_supported(parent) {
        return Err(overlay_unavailable(
            root,
            "its parent directory cannot hold an overlayfs upper",
        ));
    }
    overlay::host::Uppers::create_in(parent).map_err(|e| overlay_unavailable(root, &e.to_string()))
}

#[cfg(target_os = "linux")]
fn overlay_unavailable(root: &Path, reason: &str) -> SandboxError {
    SandboxError::BubblewrapProbeFailed {
        program: bwrap_program().unwrap_or_else(|_| PathBuf::from("bwrap")),
        status: None,
        stderr: format!(
            "writable tree overlay ({}=1) for sandbox `{}`: {reason}",
            overlay::WRITABLE_OVERLAY_ENV,
            root.display()
        ),
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
fn wrap(_action: &Action, spec: &SandboxSpec) -> Result<Command, SandboxError> {
    let mut cmd = Command::new(&spec.command[0]);
    cmd.args(&spec.command[1..]).current_dir(spec.cwd);
    Ok(cmd)
}

#[cfg(target_os = "linux")]
fn prepare_synthetic_etc(include_hosts: bool) -> Result<tempfile::TempDir, SandboxError> {
    // Never put read-only backing files inside the persistent work tree.
    // An unprivileged host cannot rewrite or clean up a 0555 directory.
    let etc = tempfile::tempdir().map_err(synthetic_etc_error)?;
    let passwd = etc.path().join("passwd");
    let group = etc.path().join("group");
    std::fs::write(
        &passwd,
        format!("anneal:x:{SANDBOX_UID}:{SANDBOX_GID}:Anneal Sandbox:{GUEST_HOME}:/bin/sh\n"),
    )
    .map_err(synthetic_etc_error)?;
    std::fs::write(&group, format!("anneal:x:{SANDBOX_GID}:\n")).map_err(synthetic_etc_error)?;
    set_permissions(&passwd, 0o444)?;
    set_permissions(&group, 0o444)?;
    if include_hosts {
        let hosts = etc.path().join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n::1 localhost\n")
            .map_err(synthetic_etc_error)?;
        set_permissions(&hosts, 0o444)?;
    }
    Ok(etc)
}

#[cfg(target_os = "linux")]
fn set_permissions(path: &Path, mode: u32) -> Result<(), SandboxError> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(synthetic_etc_error)
}

#[cfg(target_os = "linux")]
fn synthetic_etc_error(error: io::Error) -> SandboxError {
    SandboxError::SyntheticEtcFailed {
        message: error.to_string(),
    }
}

#[cfg(target_os = "linux")]
fn bwrap_program() -> Result<PathBuf, SandboxError> {
    bwrap_program_from_path(std::env::var_os("PATH").as_deref())
}

#[cfg(target_os = "linux")]
fn bwrap_program_from_path(path: Option<&OsStr>) -> Result<PathBuf, SandboxError> {
    path.and_then(|path| {
        std::env::split_paths(path)
            .map(|dir| dir.join("bwrap"))
            .find(|path| is_executable_file(path))
    })
    .and_then(|path| std::fs::canonicalize(&path).ok().or(Some(path)))
    .ok_or(SandboxError::BubblewrapNotFound)
}

#[cfg(target_os = "linux")]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn ensure_bwrap_works(program: &Path, network_allowed: bool) -> Result<(), SandboxError> {
    use std::sync::OnceLock;

    static STRICT_PROBE: OnceLock<Result<(), SandboxError>> = OnceLock::new();
    static NETWORK_ALLOWED_PROBE: OnceLock<Result<(), SandboxError>> = OnceLock::new();

    let probe = if network_allowed {
        &NETWORK_ALLOWED_PROBE
    } else {
        &STRICT_PROBE
    };
    probe
        .get_or_init(|| probe_bwrap(program, network_allowed))
        .clone()
}

/// Check the actual backing filesystem and bubblewrap installation before
/// committing to guest symlinks. Older kernels and bubblewrap builds simply
/// keep using the existing private checkpoint implementation.
pub(crate) fn test_artifact_view(root: &Path) -> Option<tempfile::TempDir> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        None
    }
    #[cfg(target_os = "linux")]
    {
        let dir = tempfile::Builder::new()
            .prefix("compiler-view-")
            .tempdir_in(root)
            .ok()?;
        let program = bwrap_program().ok()?;
        let output = Command::new(&program)
            .args([
                "--die-with-parent",
                "--unshare-user",
                "--uid",
                SANDBOX_UID,
                "--gid",
                SANDBOX_GID,
                "--cap-drop",
                "ALL",
                "--ro-bind",
                "/",
                "/",
                "--overlay-src",
            ])
            .arg(dir.path())
            .args(["--tmp-overlay", "/tmp", "--"])
            .arg(&program)
            .arg("--version")
            .output()
            .ok()?;
        output.status.success().then_some(dir)
    }
}

/// The namespace, identity and capability isolation shared by sandboxed runs
/// and the `bwrap` capability probe, so the probe exercises exactly the
/// isolation a real run requests.
#[cfg(target_os = "linux")]
fn bwrap_isolation_args(cmd: &mut Command, hostname: &str, network_allowed: bool) {
    cmd.arg("--die-with-parent")
        .arg("--unshare-pid")
        .arg("--unshare-ipc")
        .arg("--unshare-uts")
        .arg("--unshare-cgroup-try")
        .arg("--unshare-user")
        .arg("--uid")
        .arg(SANDBOX_UID)
        .arg("--gid")
        .arg(SANDBOX_GID)
        .arg("--new-session")
        .arg("--cap-drop")
        .arg("ALL")
        .arg("--hostname")
        .arg(hostname);
    if !network_allowed {
        cmd.arg("--unshare-net");
    }
}

#[cfg(target_os = "linux")]
fn probe_bwrap(program: &Path, network_allowed: bool) -> Result<(), SandboxError> {
    let mut cmd = Command::new(program);
    bwrap_isolation_args(&mut cmd, "anneal-probe", network_allowed);
    cmd.arg("--ro-bind")
        .arg("/")
        .arg("/")
        .arg("--")
        .arg(program)
        .arg("--version");

    let output = cmd
        .output()
        .map_err(|error| SandboxError::BubblewrapProbeFailed {
            program: program.to_path_buf(),
            status: None,
            stderr: error.to_string(),
        })?;
    if output.status.success() {
        return Ok(());
    }
    Err(SandboxError::BubblewrapProbeFailed {
        program: program.to_path_buf(),
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

/// Distinct toolchain roots without any root nested in another. Sorted
/// component-wise, an ancestor directly precedes all of its descendants.
#[cfg(target_os = "linux")]
fn distinct_roots<'a>(roots: impl Iterator<Item = &'a PathBuf>) -> Vec<&'a Path> {
    let sorted: std::collections::BTreeSet<&Path> = roots.map(PathBuf::as_path).collect();
    let mut kept: Vec<&Path> = Vec::with_capacity(sorted.len());
    for root in sorted {
        if !kept.last().is_some_and(|outer| root.starts_with(outer)) {
            kept.push(root);
        }
    }
    kept
}

#[cfg(target_os = "linux")]
fn add_parent_dirs(cmd: &mut Command, path: &Path) {
    for dir in parent_dirs(path) {
        cmd.arg("--dir").arg(dir);
    }
}

/// Ancestors of `path` that bubblewrap must create before binding it.
#[cfg(target_os = "linux")]
fn parent_dirs(path: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = PathBuf::from("/");
    for component in path.components().skip(1) {
        cur.push(component.as_os_str());
        if cur == path {
            break;
        }
        if matches!(
            cur.to_str(),
            Some("/tmp" | "/work" | "/home" | "/usr" | "/bin" | "/sbin" | "/lib" | "/lib64")
        ) {
            continue;
        }
        dirs.push(cur.clone());
    }
    dirs
}

fn env_paths(spec: &SandboxSpec) -> EnvPaths {
    #[cfg(target_os = "linux")]
    if spec.mode == ExecutionMode::Sealed {
        return EnvPaths {
            cwd: guest_cwd(spec),
            home: PathBuf::from(GUEST_HOME),
            tmp: PathBuf::from(GUEST_TMP),
        };
    }

    EnvPaths {
        cwd: spec.cwd.to_path_buf(),
        home: spec.home.to_path_buf(),
        tmp: spec.tmp.to_path_buf(),
    }
}

#[cfg(target_os = "linux")]
fn guest_cwd(spec: &SandboxSpec) -> PathBuf {
    let rel = spec
        .cwd
        .strip_prefix(spec.root)
        .unwrap_or_else(|_| Path::new(""));
    if rel.as_os_str().is_empty() {
        PathBuf::from(GUEST_ROOT)
    } else {
        Path::new(GUEST_ROOT).join(rel)
    }
}

/// Clear the environment and set canonical, deterministic values (§7.4), then layer
/// the action's declared `env` on top.
fn apply_canonical_env(
    cmd: &mut Command,
    spec: &SandboxSpec,
    paths: EnvPaths,
    service_sock_dir: Option<&Path>,
) {
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    cmd.env("LANG", "C.UTF-8");
    cmd.env("LC_ALL", "C.UTF-8");
    cmd.env("TZ", "UTC");
    cmd.env("TERM", "dumb");
    cmd.env("USER", "anneal");
    cmd.env("HOSTNAME", "anneal");
    cmd.env("SHELL", "/bin/sh");
    cmd.env("HOME", paths.home);
    cmd.env("TMPDIR", paths.tmp);
    cmd.env("PWD", paths.cwd);

    for (key, value) in spec.env {
        cmd.env(key, value);
    }
    if let Some(sock_dir) = service_sock_dir {
        cmd.env("ANNEAL_SERVICE_SOCK_DIR", sock_dir);
    }

    if let Some(rc) = spec.rustc_cache {
        cmd.env("RUSTC_WRAPPER", &rc.wrapper_guest_path);
        cmd.env_remove("ANNEAL_RUSTC_CACHE_SOCK");
        cmd.env_remove("ANNEAL_RUSTC_SLOT_SOCK");
        if let Some(socket) = &rc.socket {
            if socket.allow_cache {
                cmd.env("ANNEAL_RUSTC_CACHE_SOCK", &socket.guest);
            }
            // Cargo, build scripts and tests see the same environment with or
            // without a budget. Only the server knows the scheduling policy.
            cmd.env("ANNEAL_RUSTC_SLOT_SOCK", &socket.guest);
        }
        cmd.env("ANNEAL_RUSTC_SANDBOX_ROOT", &rc.sandbox_root_guest);
        cmd.env("ANNEAL_RUSTC_IDENTITY", &rc.rustc_identity);
        cmd.env("ANNEAL_COMPILER_CONTEXT", &rc.compiler_context);
        cmd.env("ANNEAL_MACRO_CONTEXT", &rc.macro_context);
        if let Some(context) = &rc.vendor_macro_context {
            cmd.env("ANNEAL_VENDOR_MACRO_CONTEXT", context);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn shared_library_is_read_only_for_compilation_and_private_for_each_test() {
        use crate::test_artifacts::Mount;
        let tmp = tempfile::tempdir().unwrap();
        let Some(view) = test_artifact_view(tmp.path()) else {
            assert!(std::env::var_os("ANNEAL_REQUIRE_TEST_OVERLAY").is_none());
            return;
        };
        if !Path::new("/usr/bin/sh").is_file() {
            return;
        }
        let library = view.path().join("lib.rlib");
        std::fs::write(&library, "original\n").unwrap();
        let run = |mount, script: &str| {
            let roots = ["/usr", "/lib", "/lib64"]
                .map(PathBuf::from)
                .into_iter()
                .filter(|p| p.exists())
                .collect();
            let runtime =
                anneal_action::Toolchain::new("sh", "system", vec!["/usr/bin".into()], roots)
                    .unwrap();
            let action = Action::builder("view", ["/usr/bin/sh", "-ec", script])
                .toolchain(runtime)
                .build();
            let work = tempfile::tempdir_in(tmp.path()).unwrap();
            let spec = SandboxSpec {
                command: action.command(),
                mode: ExecutionMode::Sealed,
                root: work.path(),
                cwd: work.path(),
                home: work.path(),
                tmp: work.path(),
                env: action.env(),
                tree_mounts: &BTreeMap::new(),
                rustc_cache: None,
                artifact_mount: Some(mount),
            };
            let output = crate::process::run_command(
                &action,
                &spec,
                #[cfg(target_os = "macos")]
                None,
            )
            .unwrap();
            assert_eq!(output.exit_code, 0, "{:?}", output.failure_output);
            assert_eq!(std::fs::read_to_string(&library).unwrap(), "original\n");
        };
        run(
            Mount::Compile(view.path()),
            r#"
            read value < /.anneal-test-deps/lib.rlib
            test "$value" = original
            if (echo changed > /.anneal-test-deps/lib.rlib); then exit 1; fi
        "#,
        );
        for _ in 0..2 {
            run(
                Mount::Test(view.path()),
                r#"
                read value < /.anneal-test-deps/lib.rlib
                test "$value" = original
                echo changed > /.anneal-test-deps/lib.rlib
                read value < /.anneal-test-deps/lib.rlib
                test "$value" = changed
            "#,
            );
        }
    }

    /// A scratch directory whose filesystem can hold a disk overlay upper:
    /// the system temp directory, else beside the test binary (a Docker
    /// container's root filesystem is itself overlayfs).
    fn overlay_scratch() -> Option<tempfile::TempDir> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        [Some(std::env::temp_dir()), exe_dir]
            .into_iter()
            .flatten()
            .find_map(|dir| {
                let tmp = tempfile::tempdir_in(dir).ok()?;
                overlay::host::overlay_supported(tmp.path()).then_some(tmp)
            })
    }

    fn sibling_uppers(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(".anneal-overlay-"))
            })
            .collect()
    }

    /// Experimental writable-tree overlay (`overlay::host::writable_tree_overlay`):
    /// writes, creates, deletes and file renames work and vanish; the lower is
    /// never written. The upper is a host directory beside the sandbox root,
    /// not RAM, and is removed after each launch even when the guest made
    /// directories unreadable. Pins the two known gaps: renaming a lower
    /// directory fails with `EXDEV`, and copy-up keeps a read-only lower
    /// file's mode.
    #[test]
    fn writable_tree_overlay_is_private_disposable_and_pins_its_gaps() {
        let Some(tmp) = overlay_scratch().filter(|_| Path::new("/usr/bin/sh").is_file()) else {
            assert!(std::env::var_os("ANNEAL_REQUIRE_TEST_OVERLAY").is_none());
            return;
        };
        let lower = tmp.path().join("lower");
        std::fs::create_dir_all(lower.join("dir")).unwrap();
        std::fs::write(lower.join("a.txt"), "lower\n").unwrap();
        std::fs::write(lower.join("dir/b.txt"), "b\n").unwrap();
        std::fs::write(lower.join("ro.txt"), "ro\n").unwrap();
        std::fs::set_permissions(lower.join("ro.txt"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        std::fs::set_permissions(&lower, std::fs::Permissions::from_mode(0o750)).unwrap();
        let snapshot = |root: &Path| {
            let mut entries = Vec::new();
            for entry in walk(root) {
                let meta = std::fs::symlink_metadata(&entry).unwrap();
                let body = if meta.is_file() {
                    std::fs::read(&entry).unwrap()
                } else {
                    Vec::new()
                };
                entries.push((entry, meta.permissions().mode(), body));
            }
            entries
        };
        let before = snapshot(&lower);
        let perl = ["/usr/bin/perl", "/bin/perl"]
            .into_iter()
            .find(|p| Path::new(p).is_file());
        let rename_dir = match perl {
            // `mv` copies on EXDEV; rename(2) itself must fail.
            Some(perl) => format!(
                "if {perl} -e 'rename(\"tree/dir\", \"tree/dir2\") or exit 1'; then exit 3; fi"
            ),
            None => String::new(),
        };
        let script = format!(
            r#"
            read -r v < tree/a.txt; test "$v" = lower
            echo changed > tree/a.txt; read -r v < tree/a.txt; test "$v" = changed
            echo new > tree/new.txt
            mv tree/a.txt tree/moved.txt; test ! -e tree/a.txt
            rm tree/dir/b.txt
            mkdir tree/fresh; mv tree/fresh tree/fresh2
            if (echo x > tree/ro.txt) 2>/dev/null; then exit 4; fi
            {rename_dir}
            # The merged root looks like the lower root.
            test "$(stat -c %a tree)" = 750
            # Writes go to a host directory (disk), not bubblewrap's tmpfs.
            # An overlay reports its upper's filesystem size. Mount options
            # name the upper differently across bubblewrap versions.
            grep -q " $PWD/tree .* - overlay " /proc/self/mountinfo || exit 5
            test "$(stat -f -c %b:%S tree)" = "$(stat -f -c %b:%S .)" || exit 6
            test "$(stat -f -c %b:%S tree)" != "$(stat -f -c %b:%S /)" || exit 7
            dd if=/dev/zero of=tree/big bs=1048576 count=8 2>/dev/null
            # Cleanup must survive directories the guest locked.
            mkdir -p tree/locked/deep; echo x > tree/locked/deep/f
            chmod 000 tree/locked/deep tree/locked
            "#
        );
        let roots = ["/usr", "/lib", "/lib64"]
            .map(PathBuf::from)
            .into_iter()
            .filter(|p| p.exists())
            .collect();
        let runtime =
            anneal_action::Toolchain::new("sh", "system", vec!["/usr/bin".into()], roots).unwrap();
        let action = Action::builder("overlay", ["/usr/bin/sh", "-ec", script.as_str()])
            .toolchain(runtime.clone())
            .env(overlay::WRITABLE_OVERLAY_ENV, "1")
            .writable_dependency_tree_input("tree", "tree", "producer", "out")
            .build();
        let input = action.inputs().values().next().unwrap();
        assert!(overlay::host::writable_tree_overlay(
            &action,
            input,
            tmp.path()
        ));
        let unkeyed = Action::builder("overlay", ["/usr/bin/sh"])
            .toolchain(runtime)
            .writable_dependency_tree_input("tree", "tree", "producer", "out")
            .build();
        let input = unkeyed.inputs().values().next().unwrap();
        assert!(!overlay::host::writable_tree_overlay(
            &unkeyed,
            input,
            tmp.path()
        ));

        for _ in 0..2 {
            let work = tempfile::tempdir_in(tmp.path()).unwrap();
            let mounts = BTreeMap::from([(PathBuf::from("tree"), lower.clone())]);
            let spec = SandboxSpec {
                command: action.command(),
                mode: ExecutionMode::Sealed,
                root: work.path(),
                cwd: work.path(),
                home: work.path(),
                tmp: work.path(),
                env: action.env(),
                tree_mounts: &mounts,
                rustc_cache: None,
                artifact_mount: None,
            };
            let output = crate::process::run_command(&action, &spec).unwrap();
            assert_eq!(output.exit_code, 0, "{:?}", output.failure_output);
            assert_eq!(snapshot(&lower), before);
            assert_eq!(sibling_uppers(tmp.path()), Vec::<PathBuf>::new());
            assert!(!work.path().join("tree").join("big").exists());
        }
    }

    /// The sandbox never falls back to an unbounded RAM upper: a sandbox
    /// whose parent cannot hold an overlay upper fails before launch.
    #[test]
    fn writable_tree_overlay_without_a_disk_upper_fails_before_launch() {
        let message = match overlay_uppers(Path::new("/proc/anneal/root")) {
            Ok(_) => panic!("procfs cannot hold an overlay upper"),
            Err(error) => error.to_string(),
        };
        assert!(message.contains(overlay::WRITABLE_OVERLAY_ENV), "{message}");
    }

    #[test]
    fn toolchain_roots_are_bound_once_and_never_inside_another_root() {
        let roots: Vec<PathBuf> = [
            "/nix/store/b-zlib",
            "/nix/store/a-glibc",
            "/usr/lib",
            "/nix/store/a-glibc",
            "/usr",
            "/usr-local",
            "/usr/lib/x",
        ]
        .map(PathBuf::from)
        .into();
        assert_eq!(
            distinct_roots(roots.iter()),
            [
                "/nix/store/a-glibc",
                "/nix/store/b-zlib",
                "/usr",
                "/usr-local"
            ]
            .map(Path::new)
        );
    }

    /// Two toolchains that share closure roots get one mount per distinct
    /// root, and a root inside another root is not mounted separately.
    #[test]
    fn shared_toolchain_roots_mount_once_with_the_same_view() {
        if !Path::new("/usr/bin/sh").is_file() || bwrap_program().is_err() {
            return;
        }
        let existing = |paths: &[&str]| -> Vec<PathBuf> {
            paths
                .iter()
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .collect()
        };
        let a = anneal_action::Toolchain::new(
            "a",
            "system-a",
            vec!["/usr/bin".into()],
            existing(&["/usr", "/lib", "/lib64"]),
        )
        .unwrap();
        let b = anneal_action::Toolchain::new(
            "b",
            "system-b",
            vec!["/usr/bin".into()],
            existing(&["/usr", "/usr/bin", "/lib"]),
        )
        .unwrap();
        let script = r#"
            test "$(grep -c ' /usr ' /proc/self/mountinfo)" = 1
            test "$(grep -c ' /lib ' /proc/self/mountinfo)" = 1
            test "$(grep -c ' /usr/bin ' /proc/self/mountinfo)" = 0
            test -x /usr/bin/sh
            if (: > /usr/bin/anneal-probe) 2>/dev/null; then exit 3; fi
        "#;
        let action = Action::builder("roots", ["/usr/bin/sh", "-ec", script])
            .toolchain(a)
            .toolchain(b)
            .build();
        let work = tempfile::tempdir().unwrap();
        let spec = SandboxSpec {
            command: action.command(),
            mode: ExecutionMode::Sealed,
            root: work.path(),
            cwd: work.path(),
            home: work.path(),
            tmp: work.path(),
            env: action.env(),
            tree_mounts: &BTreeMap::new(),
            rustc_cache: None,
            artifact_mount: None,
        };
        let output = crate::process::run_command(&action, &spec).unwrap();
        assert_eq!(output.exit_code, 0, "{:?}", output.failure_output);
    }

    #[test]
    fn overlay_uppers_are_removed_even_when_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower");
        std::fs::create_dir(&lower).unwrap();
        let mut uppers = overlay::host::Uppers::create_in(tmp.path()).unwrap();
        let (upper, work) = uppers.add(&lower).unwrap();
        let locked = upper.join("a/b");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("f"), "x").unwrap();
        std::fs::create_dir(work.join("work")).unwrap();
        for dir in [locked.as_path(), &upper.join("a"), &work.join("work")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let dir = uppers.path().to_path_buf();
        drop(uppers);
        assert!(!dir.exists());
    }

    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = vec![root.to_path_buf()];
        let mut i = 0;
        while i < out.len() {
            if out[i].is_dir() && !out[i].is_symlink() {
                let mut children: Vec<_> = std::fs::read_dir(&out[i])
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                children.sort();
                out.extend(children);
            }
            i += 1;
        }
        out
    }

    #[test]
    fn bwrap_resolver_requires_an_executable_on_path() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            bwrap_program_from_path(Some(dir.path().as_os_str())).unwrap_err(),
            SandboxError::BubblewrapNotFound
        );

        let bwrap = dir.path().join("bwrap");
        std::fs::write(&bwrap, b"not executable").unwrap();
        std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            bwrap_program_from_path(Some(dir.path().as_os_str())).unwrap_err(),
            SandboxError::BubblewrapNotFound
        );

        std::fs::set_permissions(&bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            bwrap_program_from_path(Some(dir.path().as_os_str())).unwrap(),
            bwrap
        );
    }
}
