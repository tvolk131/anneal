//! Advisory classification of a failed action's output into likely sandbox
//! causes: an inaccessible input, a missing executable or native library,
//! denied network, or a write to a read-only location. Output with no such
//! evidence is an ordinary tool error and produces no finding.
//!
//! The classifier reads only the bounded output the tool already printed plus
//! the action's own declaration. It never reads host logs, never traces the
//! process and never grants an input, toolchain or capability: every
//! suggestion names a change the author makes in a BUILD file. Evidence is
//! quoted from the output (bounded, URL credentials redacted) and each finding
//! states whether it is `likely` or only `possible`, because the same errno
//! text can come from a typo, a missing host file or the sandbox itself.

use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind, ExecutionMode, LocalIpc};

const MAX_FINDINGS: usize = 8;
const MAX_EVIDENCE_LINES: usize = 3;
const MAX_EVIDENCE_BYTES: usize = 240;
const MAX_SUBJECT_BYTES: usize = 256;
const MAX_SCAN_LINES: usize = 2000;

/// Linux guest paths (see `sandbox.rs`).
const GUEST_ROOT: &str = "/work";
const GUEST_HOME: &str = "/home/anneal";
const GUEST_TMP: &str = "/tmp";

/// The probable sandbox cause of a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FailureKind {
    /// A file the action opened is not visible inside the sandbox.
    InaccessibleInput,
    /// A program could not be found or started.
    MissingExecutable,
    /// The dynamic loader could not open a shared library.
    MissingLibrary,
    /// Name resolution or a connection failed while network was denied.
    NetworkDenied,
    /// A write was refused because the location is read-only.
    ReadOnlyWrite,
}

impl FailureKind {
    /// Stable machine-readable code.
    pub fn code(self) -> &'static str {
        match self {
            FailureKind::InaccessibleInput => "sandbox_inaccessible_input",
            FailureKind::MissingExecutable => "sandbox_missing_executable",
            FailureKind::MissingLibrary => "sandbox_missing_library",
            FailureKind::NetworkDenied => "sandbox_network_denied",
            FailureKind::ReadOnlyWrite => "sandbox_read_only_write",
        }
    }

    fn label(self) -> &'static str {
        match self {
            FailureKind::InaccessibleInput => "inaccessible input",
            FailureKind::MissingExecutable => "missing executable",
            FailureKind::MissingLibrary => "missing native library",
            FailureKind::NetworkDenied => "denied network",
            FailureKind::ReadOnlyWrite => "read-only write",
        }
    }
}

/// How strongly the output supports the classification. Never `certain`:
/// the classifier sees text, not the kernel's decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Confidence {
    Likely,
    Possible,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Likely => "likely",
            Confidence::Possible => "possible",
        }
    }
}

/// Where a path printed by the tool lives relative to the sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// Inside the prepared action tree, relative to the working directory.
    /// May start with `..` when it reaches a sibling package.
    Tree(PathBuf),
    /// The private `HOME` or `TMPDIR`.
    Scratch,
    /// Under a declared toolchain root.
    Toolchain,
    /// An absolute host path the sandbox does not expose.
    Host,
}

/// One classified failure cause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub kind: FailureKind,
    pub confidence: Confidence,
    /// The path, program, library or host name, as printed by the tool.
    pub subject: Option<String>,
    pub place: Option<Place>,
    /// Safe workspace-relative path when the subject maps into the action tree.
    pub workspace_path: Option<String>,
    /// Whether the path is one of the action's declared inputs.
    pub declared_input: bool,
    /// Output lines that support the finding.
    pub evidence: Vec<String>,
    /// What the author can change. Never grants anything by itself.
    pub suggestion: String,
}

impl Finding {
    /// The first evidence line, for compact displays.
    pub fn primary_evidence(&self) -> &str {
        self.evidence.first().map_or("", String::as_str)
    }
}

/// The host this output came from. Seatbelt and bubblewrap fail with
/// different errno values for the same mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Other,
}

impl Platform {
    pub fn host() -> Self {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Other
        }
    }
}

/// Everything the classifier knows besides the output text.
pub struct Context<'a> {
    pub action: &'a Action,
    pub platform: Platform,
    /// Workspace package of the action's target, used to anchor paths.
    pub package: Option<&'a str>,
    /// Host path of the prepared sandbox root, when the caller still has it.
    pub sandbox_root: Option<&'a Path>,
    pub exit_code: Option<i32>,
    /// The checkout, when the caller has it: an undeclared path that exists
    /// there is a missing declaration rather than a typo.
    pub workspace_root: Option<&'a Path>,
    /// Whether an absolute host path exists. Metadata only: no content is
    /// read. Replaceable so tests do not depend on the host.
    pub host_path_exists: fn(&Path) -> bool,
}

fn host_path_exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

impl<'a> Context<'a> {
    pub fn new(action: &'a Action) -> Self {
        Context {
            action,
            platform: Platform::host(),
            package: None,
            sandbox_root: None,
            exit_code: None,
            workspace_root: None,
            host_path_exists,
        }
    }

    /// The target label embedded in the action name, if any.
    pub fn target(&self) -> Option<&'a str> {
        target_of(self.action)
    }

    fn package(&self) -> Option<&str> {
        self.package.or_else(|| {
            let label = self.target()?.strip_prefix("//")?;
            Some(label.split_once(':').map_or(label, |(pkg, _)| pkg))
        })
    }

    fn anchor(&self) -> String {
        self.target()
            .map_or_else(|| format!("`{}`", self.action.name()), str::to_owned)
    }

    fn sealed(&self) -> bool {
        self.action.execution_mode() == ExecutionMode::Sealed
    }

    fn toolchain_names(&self) -> String {
        let names: Vec<&str> = self
            .action
            .toolchains()
            .keys()
            .map(String::as_str)
            .collect();
        if names.is_empty() {
            "none".into()
        } else {
            names.join(", ")
        }
    }
}

/// The target label embedded in an action name (`command_test //pkg:t`).
pub fn target_of(action: &Action) -> Option<&str> {
    action
        .name()
        .split_whitespace()
        .find(|word| word.starts_with("//") && word.len() > 2)
}

/// Classify a failed action's output. Empty means an ordinary tool error:
/// nothing in the output points at the sandbox boundary.
pub fn diagnose(ctx: &Context<'_>, output: &str) -> Vec<Finding> {
    if ctx.action.execution_mode() == ExecutionMode::Native {
        return Vec::new();
    }
    let cleaned = strip_ansi(output);
    // A previous rendering of these findings must not be classified again.
    let body = HINT_PREFIXES
        .iter()
        .filter_map(|p| cleaned.find(p))
        .min()
        .map_or(cleaned.as_str(), |at| &cleaned[..at]);
    let all: Vec<&str> = body.lines().collect();
    let lines = &all[all.len().saturating_sub(MAX_SCAN_LINES)..];
    let mut findings: Vec<Finding> = Vec::new();
    for idx in 0..lines.len() {
        let Some(finding) = classify_line(ctx, lines, idx) else {
            continue;
        };
        if let Some(existing) = findings
            .iter_mut()
            .find(|f| f.kind == finding.kind && f.subject == finding.subject)
        {
            existing.confidence = existing.confidence.min(finding.confidence);
            for line in finding.evidence {
                if existing.evidence.len() < MAX_EVIDENCE_LINES
                    && !existing.evidence.contains(&line)
                {
                    existing.evidence.push(line);
                }
            }
            continue;
        }
        if findings.len() < MAX_FINDINGS {
            findings.push(finding);
        }
    }
    // A path-less permission marker only matters when nothing better explains
    // the failure.
    if findings.iter().any(|f| f.subject.is_some()) {
        findings.retain(|f| f.subject.is_some() || f.kind != FailureKind::InaccessibleInput);
    }
    findings.sort_by_key(|f| f.confidence);
    findings
}

const HINT_PREFIXES: &[&str] = &[
    "hint: sealed action failed under",
    "hint: permeable action failed under",
];

/// Human-readable block appended to a failure report, or `None` for an
/// ordinary tool error.
pub fn render(ctx: &Context<'_>, grade: &str, findings: &[Finding]) -> Option<String> {
    if findings.is_empty() {
        return None;
    }
    let mode = if ctx.sealed() { "sealed" } else { "permeable" };
    let network = if ctx.action.allows_network() {
        "allowed"
    } else if ctx.sealed() {
        "denied"
    } else {
        "host"
    };
    let mut out = format!(
        "hint: {mode} action failed under `{grade}` sandbox (network: {network}, toolchains: \
         [{}]). The output suggests:",
        ctx.toolchain_names()
    );
    for f in findings {
        out.push_str(&format!(
            "\n  - {} {}{}: {}",
            f.confidence.as_str(),
            f.kind.label(),
            f.subject
                .as_deref()
                .map(|s| format!(" `{s}`"))
                .unwrap_or_default(),
            f.suggestion
        ));
        out.push_str(&format!("\n    evidence: {}", f.primary_evidence()));
    }
    out.push_str("\n  Anneal never widens a sandbox on its own; these are edits to the target's declaration.");
    Some(out)
}

fn classify_line(ctx: &Context<'_>, lines: &[&str], idx: usize) -> Option<Finding> {
    let line = lines[idx].trim();
    if line.is_empty() || line.len() > 4096 || is_noise(line) {
        return None;
    }
    missing_library(ctx, lines, idx, line)
        .or_else(|| missing_executable(ctx, lines, idx, line))
        .or_else(|| network(ctx, lines, idx, line))
        .or_else(|| errno_finding(ctx, line))
}

/// Darwin's `xcrun` shims print a denied cache write on every launch under
/// Seatbelt without affecting the result.
fn is_noise(line: &str) -> bool {
    line.contains("couldn't create cache file") && line.contains("xcrun_db")
}

fn finding(
    kind: FailureKind,
    confidence: Confidence,
    subject: Option<String>,
    line: &str,
    suggestion: String,
) -> Finding {
    Finding {
        kind,
        confidence,
        subject,
        place: None,
        workspace_path: None,
        declared_input: false,
        evidence: vec![evidence(line)],
        suggestion,
    }
}

// ---------------------------------------------------------------- libraries

fn missing_library(ctx: &Context<'_>, lines: &[&str], idx: usize, line: &str) -> Option<Finding> {
    const SO: &str = ": cannot open shared object file";
    if let Some(at) = line.find(SO) {
        let subject = last_segment(&line[..at]).and_then(clean_subject)?;
        let likely = ctx.sealed() && ctx.platform == Platform::Linux;
        return Some(finding(
            FailureKind::MissingLibrary,
            if likely {
                Confidence::Likely
            } else {
                Confidence::Possible
            },
            Some(subject.clone()),
            line,
            format!(
                "the dynamic loader of {} could not open `{subject}`. Sealed actions see only \
                 declared toolchain roots, not host /lib, /usr/lib or /usr/local/lib. Declare a \
                 toolchain whose closure contains the library (toolchains: [{}]).",
                ctx.anchor(),
                ctx.toolchain_names()
            ),
        ));
    }
    let (_, rest) = line.split_once("Library not loaded: ")?;
    let subject = rest
        .split([',', ')', '\''])
        .next()
        .map(str::trim)
        .and_then(clean_subject)?;
    let reason = lines[idx + 1..]
        .iter()
        .take(3)
        .find(|l| l.trim_start().starts_with("Reason:"));
    let blocked = reason.is_some_and(|r| r.contains("sandbox blocked"));
    let mut f = finding(
        FailureKind::MissingLibrary,
        if blocked || ctx.sealed() {
            Confidence::Likely
        } else {
            Confidence::Possible
        },
        Some(subject.clone()),
        line,
        if blocked {
            format!(
                "dyld reports that the sandbox blocked opening `{subject}` for {}: the library \
                 exists on this host outside the readable roots. Declare a toolchain that \
                 provides it (toolchains: [{}]) instead of relying on a host install.",
                ctx.anchor(),
                ctx.toolchain_names()
            )
        } else {
            format!(
                "dyld could not load `{subject}` for {}, and it does not report a sandbox \
                 block, so the library is probably absent on this host too. Declare a \
                 toolchain that provides it (toolchains: [{}]).",
                ctx.anchor(),
                ctx.toolchain_names()
            )
        },
    );
    if let Some(reason) = reason {
        f.evidence.push(evidence(reason));
    }
    Some(f)
}

// -------------------------------------------------------------- executables

fn missing_executable(
    ctx: &Context<'_>,
    lines: &[&str],
    idx: usize,
    line: &str,
) -> Option<Finding> {
    let subject = executable_subject(ctx, lines, idx, line)?;
    let subject = clean_subject(subject.trim_matches(['\'', '"', '`']))?;
    let absolute = subject.starts_with('/');
    let place = subject.contains('/').then(|| place_of(ctx, &subject));
    let unrunnable = ctx.exit_code == Some(126);
    let provided = !absolute
        && ctx.action.toolchains().values().any(|tc| {
            tc.bin_dirs()
                .iter()
                .any(|dir| (ctx.host_path_exists)(&dir.join(&subject)))
        });
    let confidence = if provided || (!ctx.sealed() && absolute) {
        Confidence::Possible
    } else {
        Confidence::Likely
    };
    let suggestion = if unrunnable {
        format!(
            "{} found `{subject}` but could not execute it (exit 126). Declare it as an \
             executable input, or invoke it through its interpreter.",
            ctx.anchor()
        )
    } else if provided {
        format!(
            "`{subject}` exists in a declared toolchain of {}, so the program or its interpreter \
             (`#!` line or ELF loader) may be what is missing. Check that the toolchain closure \
             is complete.",
            ctx.anchor()
        )
    } else if let Some(Place::Tree(rel)) = &place {
        format!(
            "{} ran `{}`, which is not present in the action tree. Declare it as an input \
             (srcs, data or a dependency that builds it) and make sure it is executable.",
            ctx.anchor(),
            rel.display()
        )
    } else if absolute {
        format!(
            "{} ran `{subject}`, a path that is not part of the sandbox (its HOME and TMPDIR are \
             private). Executables must come from declared toolchain roots or declared inputs.",
            ctx.anchor()
        )
    } else {
        format!(
            "`{subject}` is not on the sandbox PATH of {}. Sealed and permeable actions only see \
             the bin directories of declared toolchains (toolchains: [{}]); host-only installs \
             such as Homebrew, /usr/local or ~/.cargo/bin are not visible. Declare a toolchain \
             that provides `{subject}`, or build it as a target and pass it as an input.",
            ctx.anchor(),
            ctx.toolchain_names()
        )
    };
    let mut f = finding(
        FailureKind::MissingExecutable,
        confidence,
        Some(subject),
        line,
        suggestion,
    );
    f.place = place;
    Some(f)
}

fn executable_subject<'l>(
    ctx: &Context<'_>,
    lines: &[&'l str],
    idx: usize,
    line: &'l str,
) -> Option<&'l str> {
    if let Some(prefix) = line.strip_suffix(": command not found") {
        return last_segment(prefix);
    }
    if let Some((_, name)) = line.split_once("command not found: ") {
        return Some(name.trim());
    }
    if let Some(prefix) = line.strip_suffix(": not found") {
        // dash: `sh: 1: tool: not found`, `exec: tool: not found`.
        let segments: Vec<&str> = prefix.split(": ").collect();
        let shell = segments
            .first()
            .is_some_and(|s| is_shell(s) || *s == "exec");
        return (shell && segments.len() >= 2).then(|| segments[segments.len() - 1]);
    }
    if let Some(prefix) = line
        .strip_suffix(": cannot execute: required file not found")
        .or_else(|| line.strip_suffix(": required file not found"))
    {
        return last_segment(prefix);
    }
    for start in ["env: ", "/usr/bin/env: "] {
        if let Some(rest) = line.strip_prefix(start) {
            return rest.strip_suffix(": No such file or directory");
        }
    }
    for spawn in ["spawn ", "spawnSync "] {
        if let Some((_, rest)) = line.split_once(spawn) {
            if let Some(name) = rest.strip_suffix(" ENOENT") {
                return Some(name);
            }
        }
    }
    if let Some((_, rest)) = line.split_once("could not execute process `") {
        return rest.split([' ', '`']).next();
    }
    if let Some((_, rest)) = line.split_once("linker `") {
        let (name, tail) = rest.split_once('`')?;
        return tail.trim_start().starts_with("not found").then_some(name);
    }
    if let Some(rest) =
        line.strip_prefix("FileNotFoundError: [Errno 2] No such file or directory: ")
    {
        let spawned = lines[idx.saturating_sub(4)..idx]
            .iter()
            .any(|l| l.contains("_execute_child") || l.contains("subprocess.py"));
        return spawned.then_some(rest);
    }
    // `sh: ./tool: Permission denied` with exit 126: found but not runnable.
    if ctx.exit_code == Some(126) {
        if let Some(prefix) = line.strip_suffix(": Permission denied") {
            let segments: Vec<&str> = prefix.split(": ").collect();
            if segments.first().is_some_and(|s| is_shell(s)) && segments.len() >= 2 {
                return Some(segments[segments.len() - 1]);
            }
        }
    }
    None
}

fn is_shell(word: &str) -> bool {
    let name = word.rsplit('/').next().unwrap_or(word);
    matches!(name, "sh" | "bash" | "dash" | "zsh" | "ash")
}

// ------------------------------------------------------------------ network

const NETWORK_MARKERS: &[&str] = &[
    "could not resolve host",
    "couldn't resolve host",
    "temporary failure in name resolution",
    "name or service not known",
    "nodename nor servname provided",
    "no address associated with hostname",
    "failed to lookup address information",
    "failed to resolve '",
    "getaddrinfo enotfound",
    "getaddrinfo eai_again",
    "network is unreachable",
    "enetunreach",
    "dial tcp: lookup ",
];

/// `TMPDIR` of a macOS test is a directory with this prefix in `/private/tmp`.
pub(crate) const MACOS_TMP_PREFIX: &str = "anneal-tmp-";

fn network(ctx: &Context<'_>, lines: &[&str], idx: usize, line: &str) -> Option<Finding> {
    // With network allowed (or no isolation at all) a lookup failure is the
    // network's problem, not the sandbox's.
    if !ctx.sealed() || ctx.action.allows_network() {
        return None;
    }
    let lower = line.to_ascii_lowercase();
    let marker = NETWORK_MARKERS.iter().any(|m| lower.contains(m));
    // Seatbelt refuses `bind` and `connect` with a bare EPERM and no path.
    let eperm = lower.trim_end_matches(" (os error 1)");
    let socket_eperm = !marker
        && ctx.platform == Platform::MacOs
        && !line.contains(['/', '\'', '"'])
        && (["listen eperm", "bind eperm", "connect eperm"]
            .iter()
            .any(|m| lower.contains(m))
            || eperm.ends_with("operation not permitted")
                && lines[idx.saturating_sub(4)..idx].iter().any(|l| {
                    [
                        "bind",
                        "connect",
                        "getaddrinfo",
                        "listen",
                        "socket",
                        "urlopen",
                    ]
                    .iter()
                    .any(|w| l.contains(w))
                }));
    if !marker && !socket_eperm {
        return None;
    }
    let host = host_of(line).and_then(clean_subject);
    let what = host
        .as_deref()
        .map_or_else(|| "a network call".into(), |h| format!("`{h}`"));
    let loopback = matches!(
        ctx.action.local_ipc(),
        LocalIpc::PrivateLoopback | LocalIpc::HostLoopback
    );
    let localhost = if socket_eperm && ctx.action.is_test() && !loopback {
        "If the test only needs localhost, set test_network = \"loopback\" on the target. On \
         macOS its results are then not cached. Otherwise: "
    } else {
        ""
    };
    Some(finding(
        FailureKind::NetworkDenied,
        if marker {
            Confidence::Likely
        } else {
            Confidence::Possible
        },
        host.clone(),
        line,
        format!(
            "{} reached for {what}, but sealed actions run without network. {localhost}Fetch the \
             dependency ahead of time with a pinned fetch rule (sha256) and pass it as an \
             input, or vendor it in the workspace. Anneal does not enable network for a sealed \
             action.",
            ctx.anchor()
        ),
    ))
}

fn host_of(line: &str) -> Option<&str> {
    for marker in [
        "Could not resolve host: ",
        "getaddrinfo ENOTFOUND ",
        "getaddrinfo EAI_AGAIN ",
        "dial tcp: lookup ",
        "Failed to resolve '",
    ] {
        if let Some((_, rest)) = line.split_once(marker) {
            let host = rest
                .split([' ', ')', '\'', '"', ':', '/', ','])
                .next()
                .unwrap_or_default();
            let valid = !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b));
            return valid.then_some(host);
        }
    }
    None
}

// -------------------------------------------------------------- errno paths

#[derive(Clone, Copy, PartialEq, Eq)]
enum Errno {
    NoEnt,
    Access,
    Perm,
    ReadOnly,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    Unknown,
}

fn errno_of(lower: &str) -> Option<(Errno, usize, usize)> {
    const PHRASES: &[(&str, Errno)] = &[
        ("read-only file system", Errno::ReadOnly),
        ("no such file or directory", Errno::NoEnt),
        ("permission denied", Errno::Access),
        ("operation not permitted", Errno::Perm),
    ];
    PHRASES.iter().find_map(|(phrase, errno)| {
        let at = lower.find(phrase)?;
        Some((*errno, at, at + phrase.len()))
    })
}

fn errno_finding(ctx: &Context<'_>, line: &str) -> Option<Finding> {
    let lower = line.to_ascii_lowercase();
    let (errno, path) = match module_path(line) {
        Some(path) => (Errno::NoEnt, Some(path)),
        None => {
            let (errno, start, end) = errno_of(&lower)?;
            // Quoted errno text is an assertion or a log message, not a failure.
            if line[..start].ends_with(['\'', '"']) {
                return None;
            }
            (errno, path_near(line, start, end))
        }
    };
    let path = path.and_then(clean_subject).filter(|p| looks_like_path(p));
    let access = access_of(&lower, line);
    let Some(path) = path else {
        return pathless(ctx, line, errno);
    };
    let place = place_of(ctx, &path);
    let (declared, output) = match &place {
        Place::Tree(rel) => (is_declared(ctx.action, rel), is_output(ctx.action, rel)),
        _ => (false, false),
    };
    let workspace_path = match (&place, ctx.package()) {
        (Place::Tree(rel), Some(package)) => {
            workspace_path(package, ctx.action.working_directory(), rel)
        }
        _ => None,
    };
    let host_exists = matches!(place, Place::Host) && (ctx.host_path_exists)(Path::new(&path));
    let in_checkout = matches!(place, Place::Tree(_))
        && !declared
        && ctx
            .workspace_root
            .zip(workspace_path.as_deref())
            .is_some_and(|(root, ws)| root.join(ws).is_file());
    let mac = ctx.platform == Platform::MacOs;
    let linux = ctx.platform == Platform::Linux;
    let (kind, confidence) = match (errno, &place) {
        (Errno::ReadOnly, Place::Tree(_) | Place::Toolchain | Place::Host) => (
            FailureKind::ReadOnlyWrite,
            if ctx.sealed() {
                Confidence::Likely
            } else {
                Confidence::Possible
            },
        ),
        (Errno::NoEnt, _) if access == Access::Write => return None,
        (Errno::NoEnt, Place::Tree(_)) if declared || output => return None,
        (Errno::NoEnt, Place::Tree(_)) => (
            FailureKind::InaccessibleInput,
            if in_checkout {
                Confidence::Likely
            } else {
                Confidence::Possible
            },
        ),
        (Errno::NoEnt, Place::Host) if ctx.sealed() => (
            FailureKind::InaccessibleInput,
            if host_exists && linux {
                Confidence::Likely
            } else {
                Confidence::Possible
            },
        ),
        (Errno::Perm, Place::Host) if mac && ctx.sealed() => (
            if access == Access::Write {
                FailureKind::ReadOnlyWrite
            } else {
                FailureKind::InaccessibleInput
            },
            Confidence::Likely,
        ),
        (Errno::Perm | Errno::Access, Place::Host) if ctx.sealed() => (
            if access == Access::Write {
                FailureKind::ReadOnlyWrite
            } else {
                FailureKind::InaccessibleInput
            },
            Confidence::Possible,
        ),
        (Errno::Access | Errno::Perm, Place::Tree(_)) if declared && access != Access::Read => {
            (FailureKind::ReadOnlyWrite, Confidence::Likely)
        }
        (Errno::Access | Errno::Perm, Place::Toolchain) if access != Access::Read => {
            (FailureKind::ReadOnlyWrite, Confidence::Likely)
        }
        (Errno::Perm, Place::Tree(_)) if mac && ctx.sealed() && access == Access::Write => {
            (FailureKind::ReadOnlyWrite, Confidence::Possible)
        }
        _ => return None,
    };
    let suggestion = path_suggestion(
        ctx,
        kind,
        &path,
        &place,
        workspace_path.as_deref(),
        declared,
        host_exists || in_checkout,
    );
    let mut f = finding(kind, confidence, Some(path), line, suggestion);
    f.place = Some(place);
    f.workspace_path = workspace_path;
    f.declared_input = declared;
    Some(f)
}

/// A permission or read-only marker with no recoverable path.
fn pathless(ctx: &Context<'_>, line: &str, errno: Errno) -> Option<Finding> {
    if errno == Errno::NoEnt || !ctx.sealed() {
        return None;
    }
    let (kind, what) = match errno {
        Errno::ReadOnly => (
            FailureKind::ReadOnlyWrite,
            "a write hit a read-only location",
        ),
        _ if line.contains("Current directory is invalid") => (
            FailureKind::InaccessibleInput,
            "the working directory or one of its parents could not be read",
        ),
        _ => (
            FailureKind::InaccessibleInput,
            "a file or socket access was refused",
        ),
    };
    Some(finding(
        kind,
        Confidence::Possible,
        None,
        line,
        format!(
            "{what} in {}, but the output does not name the path. Rerun the tool with more \
             verbose output to see which path it opened; sealed actions see only declared \
             inputs, declared toolchains and a private HOME/TMPDIR.",
            ctx.anchor()
        ),
    ))
}

fn path_suggestion(
    ctx: &Context<'_>,
    kind: FailureKind,
    path: &str,
    place: &Place,
    workspace: Option<&str>,
    declared: bool,
    exists: bool,
) -> String {
    let target = ctx.anchor();
    match (kind, place) {
        (FailureKind::ReadOnlyWrite, Place::Tree(_)) if declared => format!(
            "`{}` is a declared input of {target}, and inputs are read-only. Write results to a \
             declared output, or copy the file to $TMPDIR before changing it.",
            workspace.unwrap_or(path)
        ),
        (FailureKind::ReadOnlyWrite, Place::Toolchain) => format!(
            "`{path}` is inside a declared toolchain, which is mounted read-only for {target}. \
             Point the tool's cache or state at $HOME or $TMPDIR."
        ),
        (FailureKind::ReadOnlyWrite, _) => format!(
            "{target} wrote to `{path}`, outside the writable action tree, $HOME and $TMPDIR. \
             Write to a declared output or to $TMPDIR."
        ),
        (FailureKind::InaccessibleInput, Place::Tree(rel)) => {
            let shown = workspace.unwrap_or(path);
            let sibling = rel.components().next() == Some(Component::ParentDir);
            let mut text = if exists {
                format!(
                    "{target} opened `{shown}`, which exists in the checkout but is not a \
                     declared input. Add it to srcs or data of {target}; if another target \
                     produces it, depend on that target through deps or data."
                )
            } else {
                format!(
                    "{target} opened `{shown}`, which is not a declared input. If it is a \
                     source file, add it to srcs or data of {target}; if another target \
                     produces it, depend on that target through deps or data."
                )
            };
            if sibling {
                text.push_str(" Paths in another package must reach the action through a target in that package.");
            }
            if !exists {
                text.push_str(" Also check the spelling and working directory: a typo produces the same error.");
            }
            text
        }
        (FailureKind::InaccessibleInput, _) => {
            let mut text = format!(
                "{target} opened the host path `{path}`. Sealed actions only see the action \
                 tree, a private HOME/TMPDIR and declared toolchain roots. Copy the file into \
                 the workspace and declare it, or provide it through a declared toolchain."
            );
            if !exists {
                text.push_str(
                    " The path does not exist on this host either, so it may simply be wrong.",
                );
            }
            text
        }
        _ => String::new(),
    }
}

/// Classify the access direction from the tool's wording.
fn access_of(lower: &str, line: &str) -> Access {
    const WRITES: &[&str] = &[
        "cannot create",
        "cannot touch",
        "touch: ",
        "cannot make directory",
        "cannot remove",
        "cannot move",
        "writefile",
        "mkdir",
        "rename",
        "unlink",
        "copyfile",
        "failed to write",
        "failed to create",
        "could not create",
        "couldn't create",
        "unable to create",
        "unable to write",
    ];
    const READS: &[&str] = &[
        "cat: ",
        "cannot open",
        "can't open",
        "cannot access",
        "cannot stat",
        "readfile",
        "failed to read",
        "failed to open",
        "unable to access",
        "unable to read",
    ];
    if WRITES.iter().any(|w| lower.contains(w)) {
        return Access::Write;
    }
    if READS.iter().any(|r| lower.contains(r)) {
        return Access::Read;
    }
    // `sh: path: Permission denied` is an output redirection.
    let mut segments = line.split(": ");
    if segments.next().is_some_and(is_shell) {
        return Access::Write;
    }
    Access::Unknown
}

/// The path the errno message refers to: Node and Python quote it after the
/// message, coreutils and shells print it before.
fn path_near(line: &str, start: usize, end: usize) -> Option<&str> {
    // Node: `ENOENT: ..., open 'p'`; Python: `[Errno 2] ...: 'p'`.
    let suffix = line[end..].trim_start();
    if suffix.starts_with([':', ',']) {
        if let Some(quoted) = first_quoted(suffix) {
            return Some(quoted);
        }
    }
    let prefix = line[..start].trim_end().trim_end_matches([':', '(', ' ']);
    let prefix = prefix
        .strip_suffix("[Errno 2]")
        .or_else(|| prefix.strip_suffix("[Errno 13]"))
        .or_else(|| prefix.strip_suffix("[Errno 1]"))
        .or_else(|| prefix.strip_suffix("[Errno 30]"))
        .map_or(prefix, |p| p.trim_end_matches([':', ' ']));
    if let Some(quoted) = last_quoted(prefix) {
        return Some(quoted);
    }
    let segments: Vec<&str> = prefix.split(": ").collect();
    if segments.len() < 2 {
        return None;
    }
    let mut last = segments[segments.len() - 1].trim();
    for verb in [
        "cannot create directory ",
        "cannot create ",
        "cannot open ",
        "can't open ",
        "cannot access ",
        "cannot stat ",
        "cannot touch ",
        "cannot remove ",
    ] {
        if let Some(rest) = last.strip_prefix(verb) {
            last = rest;
        }
    }
    let plausible = !last.contains(char::is_whitespace) || last.starts_with('/');
    (plausible && !last.is_empty() && !last.starts_with('[')).then_some(last)
}

fn first_quoted(s: &str) -> Option<&str> {
    let (open, q) = s
        .char_indices()
        .find(|(_, c)| matches!(c, '\'' | '"' | '`'))?;
    let rest = &s[open + 1..];
    let close = rest.find(q)?;
    Some(&rest[..close])
}

fn last_quoted(s: &str) -> Option<&str> {
    let (close, q) = s
        .char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '\'' | '"' | '`'))?;
    let head = &s[..close];
    let open = head.rfind(q)?;
    Some(&head[open + 1..])
}

/// Node reports a missing entry script or relative module by path.
fn module_path(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("Error: Cannot find module '")
        .or_else(|| line.strip_prefix("Error [ERR_MODULE_NOT_FOUND]: Cannot find module '"))?;
    let path = &rest[..rest.find('\'')?];
    ["/", "./", "../"]
        .iter()
        .any(|p| path.starts_with(p))
        .then_some(path)
}

/// Reject words and sentences that merely sit next to an errno message.
fn looks_like_path(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_alphanumeric())
        && !s.contains(['!', '<', '>', '|', ';', '*', '?', '"', '='])
        && (!s.contains(char::is_whitespace) || s.starts_with('/'))
        && !s.starts_with('-')
}

fn last_segment(prefix: &str) -> Option<&str> {
    let segment = prefix.rsplit(": ").next()?.trim();
    (!segment.is_empty()).then_some(segment)
}

fn clean_subject(s: &str) -> Option<String> {
    let s = s.trim().trim_matches(['\'', '"', '`']);
    if s.is_empty()
        || s.len() > MAX_SUBJECT_BYTES
        || s.chars().any(char::is_control)
        || s.contains("://")
    {
        return None;
    }
    Some(s.to_owned())
}

// ------------------------------------------------------------- path mapping

/// Map a path printed inside the sandbox to the action tree, its scratch
/// space, a toolchain, or the host.
pub fn place_of(ctx: &Context<'_>, path: &str) -> Place {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Place::Tree(normalize(p));
    }
    let toolchain = ctx
        .action
        .toolchains()
        .values()
        .flat_map(|tc| tc.read_only_roots().iter().chain(tc.bin_dirs()))
        .any(|root| p.starts_with(root));
    if toolchain {
        return Place::Toolchain;
    }
    let wd = ctx.action.working_directory();
    let from_root = |rel: &Path| -> Option<Place> {
        let mut first = rel.components();
        if matches!(
            first.next(),
            Some(Component::Normal(n)) if n == ".home" || n == ".tmp"
        ) {
            return Some(Place::Scratch);
        }
        if first_is_parent(rel) {
            return None;
        }
        Some(Place::Tree(relative_to_wd(rel, wd)?))
    };
    if ctx.platform == Platform::Linux {
        if let Some(place) = p.strip_prefix(GUEST_ROOT).ok().and_then(from_root) {
            return place;
        }
        if [GUEST_HOME, GUEST_TMP, "/dev/shm"]
            .iter()
            .any(|dir| p.starts_with(dir))
        {
            return Place::Scratch;
        }
    }
    let mac_tmp = ["/private/tmp", "/tmp"].iter().any(|dir| {
        p.strip_prefix(dir).is_ok_and(|rel| {
            rel.components()
                .next()
                .and_then(|first| first.as_os_str().to_str())
                .is_some_and(|name| name.starts_with(MACOS_TMP_PREFIX))
        })
    });
    if ctx.platform == Platform::MacOs && mac_tmp {
        return Place::Scratch;
    }
    if let Some(root) = ctx.sandbox_root {
        let canonical = root.canonicalize().ok();
        for root in std::iter::once(root).chain(canonical.as_deref()) {
            if let Ok(rel) = p.strip_prefix(root) {
                if let Some(place) = from_root(rel) {
                    return place;
                }
            }
        }
    } else if let Some(rel) = after_sandboxes_dir(p) {
        // Without the root, recognise the store's `sandboxes/<name>/` layout.
        if let Some(place) = from_root(&rel) {
            return place;
        }
    }
    Place::Host
}

fn first_is_parent(p: &Path) -> bool {
    p.components().next() == Some(Component::ParentDir)
}

fn after_sandboxes_dir(p: &Path) -> Option<PathBuf> {
    let parts: Vec<Component> = p.components().collect();
    let at = parts
        .iter()
        .position(|c| matches!(c, Component::Normal(n) if *n == "sandboxes"))?;
    // `sandboxes/<name>/<rest>`
    (parts.len() > at + 2).then(|| parts[at + 2..].iter().collect())
}

fn relative_to_wd(rel_to_root: &Path, wd: &Path) -> Option<PathBuf> {
    let wd = normalize(wd);
    if wd.as_os_str().is_empty() {
        return Some(normalize(rel_to_root));
    }
    match rel_to_root.strip_prefix(&wd) {
        Ok(inner) => Some(normalize(inner)),
        Err(_) => {
            let ups = wd.components().count();
            let mut out = PathBuf::new();
            for _ in 0..ups {
                out.push("..");
            }
            Some(normalize(&out.join(rel_to_root)))
        }
    }
}

/// Lexically resolve `.` and inner `..`; leading `..` are kept.
fn normalize(p: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.last(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push(c);
                }
            }
            other => out.push(other),
        }
    }
    out.iter().collect()
}

fn is_declared(action: &Action, rel: &Path) -> bool {
    action.inputs().values().any(|input| {
        input.path == rel || (input.kind == ArtifactKind::Tree && rel.starts_with(&input.path))
    })
}

fn is_output(action: &Action, rel: &Path) -> bool {
    action.outputs().values().any(|out| rel.starts_with(out))
}

/// `package/working_directory/rel`, resolved, or `None` when it escapes the
/// workspace or is not a plain relative path.
pub fn workspace_path(package: &str, wd: &Path, rel: &Path) -> Option<String> {
    let joined = Path::new(package).join(wd).join(rel);
    let mut out: Vec<&std::ffi::OsStr> = Vec::new();
    for c in joined.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop()?;
            }
            _ => return None,
        }
    }
    let text = out
        .iter()
        .map(|n| n.to_str())
        .collect::<Option<Vec<_>>>()?
        .join("/");
    (!text.is_empty() && !text.contains(['?', '#', '='])).then_some(text)
}

// ------------------------------------------------------------------ helpers

fn evidence(line: &str) -> String {
    let line = redact_userinfo(line.trim());
    if line.len() <= MAX_EVIDENCE_BYTES {
        return line;
    }
    let mut cut = MAX_EVIDENCE_BYTES;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &line[..cut])
}

/// `scheme://user:token@host` -> `scheme://***@host`.
fn redact_userinfo(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let authority_end = tail.find(['/', ' ', '\'', '"', ')']).unwrap_or(tail.len());
        if let Some(userinfo) = tail[..authority_end].rfind('@') {
            out.push_str("***");
            rest = &tail[userinfo..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Strip ANSI CSI and OSC sequences.
fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                        if c == '\x1b' {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests;
