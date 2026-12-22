//! Structured collection of Cargo build and unit-test artifacts.
//!
//! A Cargo action opts in by running as
//! `sh -c <script> MARKER <request> [cargo <args>...]`, where the script runs
//! Cargo with `--message-format=json` and ignores the request. The marker and
//! request are part of the action's command, and therefore of its cache
//! identity. They never reach Cargo's or rustc's environment.
//!
//! The request lists workspace targets, each naming a declared output, never
//! a path. After Cargo exits successfully, the executor parses Cargo's
//! captured `compiler-artifact` records and copies each requested artifact to
//! its declared output:
//!
//! * a unit-test entry (`"test": true`, the default) takes the test harness
//!   `executable` of its `profile.test` unit;
//! * a build entry (`"test": false`) takes the `executable` of a binary, or
//!   the library file whose extension matches the declared output (`.rlib`,
//!   `.so`/`.dylib`, `.a`), of its ordinary build unit.
//!
//! Cargo decides where those files live (`deps/`, a per-unit build
//! directory, or an uplifted copy), so the contract does not depend on its
//! target-directory layout. When Cargo builds a library more than once (for
//! example as a build dependency with another profile) and reports an
//! uplifted copy at the declared output, that copy is the root unit and wins.
//! Any other duplicate is ambiguous: Cargo's messages do not say which unit
//! the workspace requested, so the action fails and names every candidate
//! with the features and profile Cargo reported for it.
//!
//! A delivered `.rlib` must stand alone. Under `-Z embed-metadata=no` rustc
//! leaves only a metadata stub in the rlib and writes the metadata to the
//! unit's `.rmeta` only. When Cargo reports an `.rmeta` for the unit, the
//! rlib's `lib.rmeta` archive member must contain it byte for byte. The check
//! reads the `ar` container, never rustc's metadata encoding.
//!
//! Every check fails closed: unparsable artifact records, missing or
//! ambiguous matches, a missing final `build-finished` record, paths outside
//! the sandbox `target` directory, and symlinks or special files on either
//! side. Cargo's stdout is not a trusted channel (procedural macros can write
//! to it), so a forged record can at most make a target ambiguous and fail
//! the action.
//!
//! On a Cargo failure the rendered compiler errors, any non-JSON stdout and
//! the tail of stderr become the action's failure report.

use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, ArtifactKind};
use serde_json::Value;

use crate::process::CommandOutput;

/// The `$0` an opted-in Cargo script runs under. Bump the version when the
/// command shape, request format or matching rules change.
pub const MARKER: &str = "anneal-cargo-artifacts-v3";

const LIB_KINDS: &[&str] = &["lib", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"];
const REPORT_DIAGNOSTIC_BYTES: usize = 12 * 1024;
const REPORT_STDERR_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Lib,
    Bin,
}

#[derive(Debug)]
struct Entry {
    package: String,
    target: String,
    kind: Kind,
    /// The unit-test harness (`profile.test`) or the ordinary build artifact.
    test: bool,
    /// Source path relative to the action's working directory.
    src: PathBuf,
    /// Declared output name the artifact is copied to.
    output: String,
}

/// The collection request carried by `command`, if it opted in.
fn request(command: &[String]) -> Option<Result<Vec<Entry>, String>> {
    match command {
        [sh, flag, _script, marker, spec, ..] if sh == "sh" && flag == "-c" && marker == MARKER => {
            Some(parse_request(spec))
        }
        _ => None,
    }
}

fn parse_request(spec: &str) -> Result<Vec<Entry>, String> {
    let value: Value =
        serde_json::from_str(spec).map_err(|e| format!("malformed artifact request: {e}"))?;
    let items = value
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or("artifact request must be a non-empty array")?;
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let field = |name: &str| {
            item.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("artifact request entry is missing {name:?}: {item}"))
        };
        let kind = match field("kind")?.as_str() {
            "lib" => Kind::Lib,
            "bin" => Kind::Bin,
            other => return Err(format!("unknown artifact kind {other:?}")),
        };
        let test = match item.get("test") {
            None => true,
            Some(Value::Bool(test)) => *test,
            Some(_) => {
                return Err(format!(
                    "artifact request field \"test\" is not a bool: {item}"
                ))
            }
        };
        let src = lexical(Path::new(&field("src")?))
            .ok_or_else(|| format!("unsafe source path in artifact request: {item}"))?;
        entries.push(Entry {
            package: field("package")?,
            target: field("target")?,
            kind,
            test,
            src,
            output: field("output")?,
        });
    }
    Ok(entries)
}

/// A request entry bound to its declared output.
struct Wanted<'a> {
    entry: &'a Entry,
    dest: &'a Path,
    executable: bool,
}

fn bind<'a>(action: &'a Action, entry: &'a Entry) -> Result<Wanted<'a>, String> {
    let dest = action.outputs().get(&entry.output).ok_or_else(|| {
        format!(
            "artifact request names undeclared output {:?}",
            entry.output
        )
    })?;
    if !is_plain_relative(dest) || !dest.starts_with("target") {
        return Err(format!("unsafe output path {}", dest.display()));
    }
    if !entry.test && entry.kind == Kind::Lib && dest.extension().is_none() {
        return Err(format!(
            "declared library output {} has no file extension to select from Cargo's files",
            dest.display()
        ));
    }
    Ok(Wanted {
        entry,
        dest,
        executable: action.output_kind(&entry.output) == ArtifactKind::Executable,
    })
}

/// Copy requested Cargo artifacts to their declared outputs, or turn the
/// result into an action failure. A no-op unless `command` opted in.
pub(crate) fn collect(
    action: &Action,
    command: &[String],
    root: &Path,
    cwd: &Path,
    output: &mut CommandOutput,
) {
    let Some(request) = request(command) else {
        return;
    };
    if output.exit_code != 0 {
        let report = failure_report(&output.stdout, &output.stderr);
        output.failure_output = Some(crate::process::with_sandbox_hint(
            action,
            root,
            output.exit_code,
            report,
        ));
        return;
    }
    let guest = crate::sandbox::guest_cwd_for(root, cwd);
    let result = request.and_then(|entries| {
        if action.execution_mode() == anneal_action::ExecutionMode::Native {
            // Native actions inherit stdio, so there is no message stream.
            return Err("Native actions do not capture Cargo's JSON messages".into());
        }
        let wanted = entries
            .iter()
            .map(|entry| bind(action, entry))
            .collect::<Result<Vec<_>, _>>()?;
        let prefixes = guest_prefixes(&guest, cwd);
        let found = resolve(&wanted, &output.stdout, &prefixes)?;
        for (want, src) in wanted.iter().zip(found) {
            deliver(cwd, want, &src)?;
        }
        Ok(())
    });
    if let Err(reason) = result {
        output.exit_code = 1;
        output.failure_output = Some(format!("Cargo artifacts could not be collected: {reason}"));
    }
}

/// Absolute prefixes under which the sandboxed Cargo may report paths in the
/// working directory: the guest path (`/work/...` on Linux, the canonical host
/// path on macOS) and the host path as staged.
fn guest_prefixes(guest: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut prefixes = vec![guest.to_path_buf()];
    for p in [
        cwd.to_path_buf(),
        std::fs::canonicalize(cwd).unwrap_or_default(),
    ] {
        if p.is_absolute() && !prefixes.contains(&p) {
            prefixes.push(p);
        }
    }
    prefixes
}

/// Map a path reported by Cargo to a plain path relative to the working
/// directory, or `None` when it lies elsewhere.
fn relative_to(path: &str, prefixes: &[PathBuf]) -> Option<PathBuf> {
    if path.contains('\0') {
        return None;
    }
    let path = Path::new(path);
    prefixes.iter().find_map(|prefix| {
        let rel = path.strip_prefix(prefix).ok()?;
        is_plain_relative(rel).then(|| rel.to_path_buf())
    })
}

/// Lexically resolve `.` and `..` in a relative path for comparison only,
/// never for file access. `None` if it is absolute or escapes upward.
fn lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    is_plain_relative(&out).then_some(out)
}

fn is_plain_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.as_os_str().as_bytes().contains(&0)
        && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The package name of a workspace member's Cargo package ID, in either the
/// stable (`path+file:///dir#name@1.0`, `path+file:///name#1.0`) or the legacy
/// (`name 1.0 (path+file:///dir)`) form. Non-path packages are never members.
fn member_name(id: &str) -> Option<&str> {
    if let Some((name, rest)) = id.split_once(' ') {
        let source = rest.split_once(" (")?.1.strip_suffix(')')?;
        return source.starts_with("path+file://").then_some(name);
    }
    if !id.starts_with("path+file://") {
        return None;
    }
    let (url, fragment) = id.rsplit_once('#')?;
    match fragment.split_once('@') {
        Some((name, _)) => Some(name),
        None => url
            .split(['?', '#'])
            .next()?
            .trim_end_matches('/')
            .rsplit('/')
            .next(),
    }
    .filter(|name| !name.is_empty())
}

struct Record<'a> {
    package: &'a str,
    target: &'a str,
    kinds: Vec<&'a str>,
    src: &'a str,
    test: bool,
    filenames: Vec<&'a str>,
    executable: Option<&'a str>,
    /// Features and profile as Cargo reported them, for diagnostics only.
    unit: String,
}

/// Parse one `compiler-artifact` record. Every field the matcher reads must
/// have the documented type; anything else is malformed.
fn artifact_record(value: &Value) -> Result<Record<'_>, String> {
    let bad = |what: &str| format!("malformed compiler-artifact record ({what}): {value}");
    let str_at = |ptr: &str| value.pointer(ptr).and_then(Value::as_str);
    let strings = |ptr: &str, what: &str| -> Result<Vec<&str>, String> {
        value
            .pointer(ptr)
            .and_then(Value::as_array)
            .ok_or_else(|| bad(what))?
            .iter()
            .map(|k| k.as_str().ok_or_else(|| bad(what)))
            .collect()
    };
    let executable = match value.get("executable") {
        Some(Value::String(path)) => Some(path.as_str()),
        Some(Value::Null) | None => None,
        Some(_) => return Err(bad("executable")),
    };
    Ok(Record {
        package: str_at("/package_id").ok_or_else(|| bad("package_id"))?,
        target: str_at("/target/name").ok_or_else(|| bad("target.name"))?,
        kinds: strings("/target/kind", "target.kind")?,
        src: str_at("/target/src_path").ok_or_else(|| bad("target.src_path"))?,
        test: value
            .pointer("/profile/test")
            .and_then(Value::as_bool)
            .ok_or_else(|| bad("profile.test"))?,
        filenames: strings("/filenames", "filenames")?,
        executable,
        unit: unit_summary(value),
    })
}

/// How Cargo configured a unit, to tell duplicate units apart in a failure.
/// Never used for matching, so fields of unexpected type are shown as is.
fn unit_summary(value: &Value) -> String {
    let show = |ptr: &str| match value.pointer(ptr) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "none".to_owned(),
        Some(other) => other.to_string(),
    };
    let features = match value.get("features").and_then(Value::as_array) {
        Some(list) => list
            .iter()
            .map(|f| f.as_str().map_or_else(|| f.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join(", "),
        None => "?".to_owned(),
    };
    format!(
        "features [{features}], opt-level {}, debuginfo {}",
        show("/profile/opt_level"),
        show("/profile/debuginfo")
    )
}

impl Entry {
    fn same_unit(&self, record: &Record<'_>) -> bool {
        member_name(record.package) == Some(self.package.as_str())
            && record.target == self.target
            && record.test == self.test
            && match self.kind {
                Kind::Bin => record.kinds == ["bin"],
                Kind::Lib => record.kinds.iter().any(|k| LIB_KINDS.contains(k)),
            }
    }

    fn describe(&self) -> String {
        let kind = match self.kind {
            Kind::Lib => "lib",
            Kind::Bin => "bin",
        };
        let profile = if self.test { "test " } else { "" };
        format!("{} {profile}{kind} {:?}", self.package, self.target)
    }
}

impl Wanted<'_> {
    /// A Rust library, whose metadata must travel with it.
    fn rlib(&self) -> bool {
        !self.entry.test
            && self.entry.kind == Kind::Lib
            && self.dest.extension().is_some_and(|ext| ext == "rlib")
    }

    /// The `.rmeta` files Cargo reported for a matching unit, if this entry
    /// delivers an rlib.
    fn metadata<'r>(&self, record: &Record<'r>) -> Vec<&'r str> {
        if !self.rlib() {
            return Vec::new();
        }
        record
            .filenames
            .iter()
            .copied()
            .filter(|file| {
                Path::new(file)
                    .extension()
                    .is_some_and(|ext| ext == "rmeta")
            })
            .collect()
    }

    /// The files of a matching unit that can satisfy this entry.
    fn files<'r>(&self, record: &Record<'r>) -> Vec<&'r str> {
        if self.entry.test || self.entry.kind == Kind::Bin {
            return record.executable.into_iter().collect();
        }
        let ext = self.dest.extension();
        record
            .filenames
            .iter()
            .copied()
            .filter(|file| Path::new(file).extension() == ext)
            .collect()
    }
}

/// A Cargo-reported file that can satisfy an entry, with the `.rmeta` files
/// Cargo reported for the same unit and how Cargo configured that unit.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hit {
    file: PathBuf,
    metadata: Vec<PathBuf>,
    unit: String,
}

/// The artifact chosen for one entry, and the metadata it must embed.
#[derive(Debug, PartialEq, Eq)]
struct Resolved {
    file: PathBuf,
    metadata: Vec<PathBuf>,
}

/// Resolve every entry to exactly one artifact, relative to the working
/// directory, from Cargo's JSON message stream.
fn resolve(
    wanted: &[Wanted<'_>],
    stdout: &[u8],
    prefixes: &[PathBuf],
) -> Result<Vec<Resolved>, String> {
    let mut found: Vec<Vec<Hit>> = vec![Vec::new(); wanted.len()];
    let mut finished = None;
    let mut after_finish = false;
    for line in stdout.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = match serde_json::from_slice(line) {
            Ok(value) => value,
            // Procedural macros may print to Cargo's stdout. Plain text is
            // ignored unless it could be a damaged Cargo message.
            Err(e) => {
                let text = String::from_utf8_lossy(line);
                if text.trim_start().starts_with('{')
                    || text.contains("compiler-artifact")
                    || text.contains("build-finished")
                {
                    return Err(format!("malformed Cargo message ({e}): {text}"));
                }
                continue;
            }
        };
        let Some(reason) = value.get("reason") else {
            continue;
        };
        if finished.is_some() {
            after_finish = true;
        }
        match reason.as_str() {
            Some("build-finished") => {
                if finished.is_some() {
                    return Err("Cargo reported more than one build-finished record".into());
                }
                finished = Some(value.get("success").and_then(Value::as_bool) == Some(true));
            }
            Some("compiler-artifact") => {
                let record = artifact_record(&value)?;
                for (want, hits) in wanted.iter().zip(found.iter_mut()) {
                    if !want.entry.same_unit(&record) {
                        continue;
                    }
                    let src = prefixes.iter().find_map(|prefix| {
                        lexical(Path::new(record.src).strip_prefix(prefix).ok()?)
                    });
                    if src.as_deref() != Some(want.entry.src.as_path()) {
                        return Err(format!(
                            "{} was built from unexpected source {:?} (expected {})",
                            want.entry.describe(),
                            record.src,
                            want.entry.src.display()
                        ));
                    }
                    let in_target = |file: &str| {
                        relative_to(file, prefixes)
                            .filter(|p| p.starts_with("target"))
                            .ok_or_else(|| {
                                format!(
                                    "artifact {file:?} for {} is outside the sandbox target directory",
                                    want.entry.output
                                )
                            })
                    };
                    let metadata = want
                        .metadata(&record)
                        .into_iter()
                        .map(in_target)
                        .collect::<Result<Vec<_>, _>>()?;
                    for file in want.files(&record) {
                        hits.push(Hit {
                            file: in_target(file)?,
                            metadata: metadata.clone(),
                            unit: record.unit.clone(),
                        });
                    }
                }
            }
            Some(_) => {}
            None => return Err(format!("malformed Cargo message reason: {value}")),
        }
    }
    match finished {
        Some(true) if !after_finish => {}
        Some(true) => return Err("Cargo messages followed build-finished".into()),
        Some(false) => return Err("Cargo reported an unsuccessful build".into()),
        None => return Err("Cargo output has no build-finished record".into()),
    }
    let mut resolved: Vec<Resolved> = Vec::with_capacity(wanted.len());
    for (want, hits) in wanted.iter().zip(found) {
        let mut files: Vec<&Path> = hits.iter().map(|hit| hit.file.as_path()).collect();
        files.sort();
        files.dedup();
        let file = match files.as_slice() {
            [file] => *file,
            [] => return Err(format!("no Cargo artifact for {}", want.entry.describe())),
            // Cargo copies only a root unit to the declared location.
            _ if !want.entry.test && files.contains(&want.dest) => want.dest,
            _ => return Err(ambiguous(want, &hits)),
        };
        if resolved.iter().any(|seen| seen.file == file) {
            return Err(format!(
                "artifact {} matches more than one requested target",
                file.display()
            ));
        }
        // Every record that named this file must agree with its contents.
        let mut metadata: Vec<PathBuf> = hits
            .iter()
            .filter(|hit| hit.file == file)
            .flat_map(|hit| hit.metadata.iter().cloned())
            .collect();
        metadata.sort();
        metadata.dedup();
        resolved.push(Resolved {
            file: file.to_path_buf(),
            metadata,
        });
    }
    Ok(resolved)
}

/// Cargo built the target as several units and copied none of them to the
/// declared output. Its messages do not identify the unit the workspace
/// requested, and features or profile settings alone cannot tell it apart
/// without repeating Cargo's resolution, so nothing is chosen.
fn ambiguous(want: &Wanted<'_>, hits: &[Hit]) -> String {
    let mut lines: Vec<String> = hits
        .iter()
        .map(|hit| format!("  {} ({})", hit.file.display(), hit.unit))
        .collect();
    lines.sort();
    lines.dedup();
    format!(
        "ambiguous Cargo artifacts for {what}: Cargo built it as more than one unit, \
         copied none of them to {dest}, and did not report which unit the workspace \
         requested, so Anneal does not pick one:\n{units}\n\
         This happens when the library is also a build-dependency or a procedural \
         macro's dependency with other features or profile settings, on a Cargo that \
         no longer copies libraries to target/<profile>/. Enable the same features on \
         every dependency entry for {package} so that Cargo can build it once (a \
         build-override profile that changes its settings also splits it).",
        what = want.entry.describe(),
        dest = want.dest.display(),
        units = lines.join("\n"),
        package = want.entry.package,
    )
}

/// Both paths are relative to the sandbox. The compiler can create and
/// replace entries here, so use the same pinned opens as the rustc cache.
/// An artifact Cargo already wrote at the declared output is only verified.
fn deliver(root: &Path, want: &Wanted<'_>, src: &Resolved) -> Result<(), String> {
    let dest = want.dest;
    let io_error = |e: io::Error| {
        format!(
            "copying {} to {} for {}: {e}",
            src.file.display(),
            dest.display(),
            want.entry.output
        )
    };
    let mut from = open_beneath(root, &src.file).map_err(io_error)?;
    for rmeta in &src.metadata {
        let embedded = open_beneath(root, rmeta)
            .and_then(|mut rmeta| embeds_metadata(&mut from, &mut rmeta))
            .map_err(|e| {
                format!(
                    "checking {} against {} for {}: {e}",
                    src.file.display(),
                    rmeta.display(),
                    want.entry.output
                )
            })?;
        if !embedded {
            return Err(format!(
                "{} for {} does not embed the crate metadata Cargo reported in {}, so \
                 {} would not be usable as a library on its own (rustc leaves only a \
                 metadata stub in an rlib under -Z embed-metadata=no). The build asks \
                 Cargo to embed metadata; remove any rustflags that pass \
                 -Zembed-metadata=no.",
                src.file.display(),
                want.entry.describe(),
                rmeta.display(),
                dest.display()
            ));
        }
        from.seek(SeekFrom::Start(0)).map_err(io_error)?;
    }
    if src.file == dest {
        return Ok(());
    }
    let mode = if want.executable {
        0o755
    } else {
        from.metadata().map_err(io_error)?.permissions().mode() & 0o777
    };
    let mut to = parent_beneath(root, dest, true)
        .and_then(|dir| dir.replace(file_name(dest)?))
        .map_err(io_error)?;
    io::copy(&mut from, &mut to).map_err(io_error)?;
    to.set_permissions(std::fs::Permissions::from_mode(mode))
        .map_err(io_error)?;
    Ok(())
}

fn file_name(path: &Path) -> io::Result<&std::ffi::OsStr> {
    path.file_name()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

fn parent_beneath(
    root: &Path,
    path: &Path,
    create: bool,
) -> io::Result<crate::sandbox_files::Directory> {
    crate::sandbox_files::Directory::beneath(
        root,
        path.parent().ok_or(io::ErrorKind::InvalidInput)?,
        create,
    )
}

fn open_beneath(root: &Path, path: &Path) -> io::Result<std::fs::File> {
    parent_beneath(root, path, false)?.read(file_name(path)?)
}

/// rustc stores a library's metadata in the `lib.rmeta` member of its rlib,
/// wrapped in an object file. Report whether that member contains the
/// separately emitted `.rmeta` verbatim. Only the `ar` container (GNU or BSD
/// names) is parsed; an rlib that is not an archive or lacks the member is
/// an error rather than a pass.
fn embeds_metadata(rlib: &mut std::fs::File, rmeta: &mut std::fs::File) -> io::Result<bool> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    let mut wanted = Vec::new();
    rmeta.read_to_end(&mut wanted)?;
    if wanted.is_empty() {
        return Err(invalid("the .rmeta file is empty"));
    }
    let len = rlib.metadata()?.len();
    let mut magic = [0u8; 8];
    rlib.read_exact(&mut magic)
        .map_err(|_| invalid("not an ar archive"))?;
    if &magic != b"!<arch>\n" {
        return Err(invalid("not an ar archive"));
    }
    let mut pos = 8u64;
    loop {
        let mut header = [0u8; 60];
        match rlib.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(invalid("the rlib has no lib.rmeta member"))
            }
            Err(e) => return Err(e),
        }
        if &header[58..] != b"`\n" {
            return Err(invalid("malformed ar member header"));
        }
        let size: u64 = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|s| s.trim_end().parse().ok())
            .filter(|&size| pos + 60 + size <= len)
            .ok_or_else(|| invalid("malformed ar member size"))?;
        let raw = std::str::from_utf8(&header[..16])
            .map_err(|_| invalid("malformed ar member name"))?
            .trim_end();
        // BSD stores long names at the start of the member data.
        let (name, skip) = match raw.strip_prefix("#1/") {
            Some(n) => {
                let n: u64 = n.parse().map_err(|_| invalid("malformed ar member name"))?;
                if n > size {
                    return Err(invalid("malformed ar member name"));
                }
                let mut name = vec![0u8; n as usize];
                rlib.read_exact(&mut name)?;
                let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
                name.truncate(end);
                (String::from_utf8_lossy(&name).into_owned(), n)
            }
            // GNU terminates short names with '/'.
            None => (raw.strip_suffix('/').unwrap_or(raw).to_owned(), 0),
        };
        if name == "lib.rmeta" {
            let mut member = Vec::new();
            rlib.take(size - skip).read_to_end(&mut member)?;
            let probe = &wanted[..wanted.len().min(16)];
            return Ok(member.len() >= wanted.len()
                && (0..=member.len() - wanted.len()).any(|at| {
                    member[at..].starts_with(probe) && member[at..].starts_with(&wanted)
                }));
        }
        pos += 60 + size + (size & 1);
        rlib.seek(SeekFrom::Start(pos))?;
    }
}

/// Readable failure report: rendered compiler errors and plain stdout text
/// from the start (the first error is usually the cause), then the end of
/// stderr (Cargo's summary).
fn failure_report(stdout: &[u8], stderr: &[u8]) -> String {
    let mut diagnostics = String::new();
    for line in stdout.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(line) {
            Ok(value) if value.get("reason").is_some() => {
                let error = value
                    .pointer("/message/level")
                    .and_then(Value::as_str)
                    .is_some_and(|level| level.starts_with("error"));
                if let (Some("compiler-message"), true, Some(rendered)) = (
                    value.get("reason").and_then(Value::as_str),
                    error,
                    value.pointer("/message/rendered").and_then(Value::as_str),
                ) {
                    diagnostics.push_str(rendered.trim_end());
                    diagnostics.push('\n');
                }
            }
            _ => {
                diagnostics.push_str(&String::from_utf8_lossy(line));
                diagnostics.push('\n');
            }
        }
    }
    let mut report = head(&diagnostics, REPORT_DIAGNOSTIC_BYTES);
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = tail(stderr.trim_end(), REPORT_STDERR_BYTES);
    if !stderr.is_empty() {
        if !report.is_empty() && !report.ends_with('\n') {
            report.push('\n');
        }
        report.push_str(&stderr);
    }
    report.trim_end().to_owned()
}

fn head(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let cut = (0..=max)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    format!("{}\n[... truncated ...]\n", &text[..cut])
}

fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let start = text.len() - max;
    let cut = (start..text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(text.len());
    format!("[... truncated ...]{}", &text[cut..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const GUEST: &str = "/work/ws";

    fn prefixes() -> Vec<PathBuf> {
        vec![PathBuf::from(GUEST)]
    }

    fn entry(package: &str, target: &str, kind: Kind, src: &str, output: &str) -> Entry {
        Entry {
            package: package.into(),
            target: target.into(),
            kind,
            test: true,
            src: src.into(),
            output: output.into(),
        }
    }

    fn build_entry(package: &str, target: &str, kind: Kind, src: &str, output: &str) -> Entry {
        Entry {
            test: false,
            ..entry(package, target, kind, src, output)
        }
    }

    /// Bind entries to destinations as `bind` would: the output name doubles
    /// as the declared path.
    fn wanted(entries: &[Entry]) -> Vec<Wanted<'_>> {
        entries
            .iter()
            .map(|entry| Wanted {
                entry,
                dest: Path::new(&entry.output),
                executable: entry.kind == Kind::Bin || entry.test,
            })
            .collect()
    }

    fn resolve_all(entries: &[Entry], stdout: &[u8]) -> Result<Vec<PathBuf>, String> {
        resolve(&wanted(entries), stdout, &prefixes())
            .map(|found| found.into_iter().map(|r| r.file).collect())
    }

    fn artifact(id: &str, name: &str, kind: &[&str], src: &str, exe: Option<&str>) -> String {
        serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": id,
            "manifest_path": format!("{GUEST}/Cargo.toml"),
            "target": {"kind": kind, "crate_types": kind, "name": name,
                       "src_path": format!("{GUEST}/{src}"), "test": true},
            "profile": {"test": exe.is_some()},
            "filenames": exe.map(|e| vec![format!("{GUEST}/{e}")]).unwrap_or_default(),
            "executable": exe.map(|e| format!("{GUEST}/{e}")),
            "fresh": false,
        })
        .to_string()
    }

    /// An ordinary (non-test) build record reporting `files` and, for a
    /// binary, its executable.
    fn built(id: &str, name: &str, kind: &[&str], src: &str, files: &[&str]) -> String {
        let bin = kind == ["bin"];
        serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": id,
            "manifest_path": format!("{GUEST}/Cargo.toml"),
            "target": {"kind": kind, "crate_types": kind, "name": name,
                       "src_path": format!("{GUEST}/{src}"), "test": true},
            "profile": {"test": false},
            "filenames": files.iter().map(|f| format!("{GUEST}/{f}")).collect::<Vec<_>>(),
            "executable": bin.then(|| format!("{GUEST}/{}", files[0])),
            "fresh": true,
        })
        .to_string()
    }

    const FINISHED: &str = r#"{"reason":"build-finished","success":true}"#;

    fn stream(lines: &[String]) -> Vec<u8> {
        let mut out = lines.join("\n");
        out.push('\n');
        out.push_str(FINISHED);
        out.push('\n');
        out.into_bytes()
    }

    #[test]
    fn package_ids_in_every_cargo_format() {
        assert_eq!(
            member_name("path+file:///w/crates/a#foo@0.1.0"),
            Some("foo")
        );
        assert_eq!(member_name("path+file:///w/foo#0.1.0"), Some("foo"));
        assert_eq!(
            member_name("path+file:///w/a%20b#foo-bar@1.0.0"),
            Some("foo-bar")
        );
        assert_eq!(member_name("foo 0.1.0 (path+file:///w/foo)"), Some("foo"));
        assert_eq!(
            member_name("registry+https://github.com/rust-lang/crates.io-index#foo@1.0.0"),
            None
        );
        assert_eq!(
            member_name("foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"),
            None
        );
        assert_eq!(member_name("garbage"), None);
    }

    #[test]
    fn same_named_package_lib_and_bin_resolve_by_kind() {
        let id = "path+file:///work/ws/foo#0.1.0";
        let out = stream(&[
            // A non-test build of the same lib must be ignored.
            artifact(id, "foo", &["lib"], "foo/src/lib.rs", None),
            artifact(
                id,
                "foo",
                &["lib"],
                "foo/src/lib.rs",
                Some("target/debug/deps/foo-1"),
            ),
            artifact(
                id,
                "foo",
                &["bin"],
                "foo/src/main.rs",
                Some("target/debug/deps/foo-2"),
            ),
        ]);
        let entries = [
            entry("foo", "foo", Kind::Bin, "foo/src/main.rs", "bin"),
            entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", "lib"),
        ];
        let found = resolve_all(&entries, &out).unwrap();
        assert_eq!(
            found,
            [
                PathBuf::from("target/debug/deps/foo-2"),
                PathBuf::from("target/debug/deps/foo-1")
            ]
        );
    }

    #[test]
    fn json_escapes_in_names_and_paths_are_decoded() {
        let id = "path+file:///work/ws/a%22b#weird@0.1.0";
        let src = "a\"b/src/we\\ird \"bin\".rs";
        let out = stream(&[artifact(
            id,
            "we\"ird",
            &["bin"],
            src,
            Some("target/debug/deps/we_ird-1"),
        )]);
        assert!(out.windows(2).any(|w| w == b"\\\""), "fixture must escape");
        let entries = [entry("weird", "we\"ird", Kind::Bin, src, "bin")];
        assert_eq!(
            resolve_all(&entries, &out).unwrap(),
            [PathBuf::from("target/debug/deps/we_ird-1")]
        );
    }

    /// Stable Cargo uplifts root libraries; nightly reports them in a
    /// per-unit build directory. Either way the reported file is used, and
    /// the library file is chosen by the declared output's extension.
    #[test]
    fn build_artifacts_follow_cargo_reported_files_in_any_layout() {
        let id = "path+file:///work/ws/core#0.1.0";
        let entries = [
            build_entry(
                "core",
                "core",
                Kind::Lib,
                "core/src/lib.rs",
                "target/debug/libcore.rlib",
            ),
            build_entry(
                "core",
                "core",
                Kind::Lib,
                "core/src/lib.rs",
                "target/debug/libcore.so",
            ),
            build_entry(
                "core",
                "tool",
                Kind::Bin,
                "core/src/main.rs",
                "target/debug/tool",
            ),
        ];
        for (rlib, so, bin) in [
            (
                "target/debug/libcore.rlib",
                "target/debug/libcore.so",
                "target/debug/tool",
            ),
            (
                "target/debug/build/core/0f/out/libcore-0f.rlib",
                "target/debug/libcore.so",
                "target/debug/tool",
            ),
            (
                "target/debug/deps/libcore-1.rlib",
                "target/debug/deps/libcore-1.so",
                "target/debug/deps/tool-2",
            ),
        ] {
            let rmeta = "target/debug/deps/libcore-1.rmeta";
            let out = stream(&[
                // Unit-test records of the same targets never match.
                artifact(id, "core", &["lib"], "core/src/lib.rs", Some("target/t-1")),
                artifact(id, "tool", &["bin"], "core/src/main.rs", Some("target/t-2")),
                built(
                    id,
                    "core",
                    &["rlib", "cdylib"],
                    "core/src/lib.rs",
                    &[rmeta, rlib, so],
                ),
                built(id, "tool", &["bin"], "core/src/main.rs", &[bin]),
            ]);
            assert_eq!(
                resolve_all(&entries, &out).unwrap(),
                [PathBuf::from(rlib), PathBuf::from(so), PathBuf::from(bin)]
            );
        }
    }

    /// A library also built as a build dependency (another profile or
    /// feature set) has two units. Cargo's uplifted copy at the declared
    /// output identifies the root; without one the match is ambiguous.
    #[test]
    fn duplicate_build_units_resolve_only_through_cargo_uplift() {
        let id = "path+file:///work/ws/core#0.1.0";
        let entries = [build_entry(
            "core",
            "core",
            Kind::Lib,
            "core/src/lib.rs",
            "target/debug/libcore.rlib",
        )];
        let host = built(
            id,
            "core",
            &["lib"],
            "core/src/lib.rs",
            &["target/debug/deps/libcore-host.rlib"],
        );
        let root = built(
            id,
            "core",
            &["lib"],
            "core/src/lib.rs",
            &["target/debug/libcore.rlib"],
        );
        assert_eq!(
            resolve_all(&entries, &stream(&[host.clone(), root])).unwrap(),
            [PathBuf::from("target/debug/libcore.rlib")]
        );
        let unlifted = built(
            id,
            "core",
            &["lib"],
            "core/src/lib.rs",
            &["target/debug/build/core/1a/out/libcore-1a.rlib"],
        );
        let err = resolve_all(&entries, &stream(&[host, unlifted])).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
    }

    #[test]
    fn forged_duplicate_record_is_ambiguous() {
        let id = "path+file:///work/ws/foo#0.1.0";
        let real = artifact(
            id,
            "foo",
            &["lib"],
            "foo/src/lib.rs",
            Some("target/debug/deps/foo-1"),
        );
        let forged = artifact(id, "foo", &["lib"], "foo/src/lib.rs", Some("target/evil"));
        let entries = [entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", "lib")];
        let err = resolve_all(&entries, &stream(&[forged, real])).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");

        // A forged test record naming the declared output never wins.
        let dest = "target/anneal-tests/foo/test-bin";
        let entries = [entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", dest)];
        let real = artifact(
            id,
            "foo",
            &["lib"],
            "foo/src/lib.rs",
            Some("target/d/foo-1"),
        );
        let forged = artifact(id, "foo", &["lib"], "foo/src/lib.rs", Some(dest));
        let err = resolve_all(&entries, &stream(&[real, forged])).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
    }

    #[test]
    fn forged_paths_outside_the_target_directory_are_rejected() {
        let id = "path+file:///work/ws/foo#0.1.0";
        let entries = [entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", "lib")];
        let libs = [build_entry(
            "foo",
            "foo",
            Kind::Lib,
            "foo/src/lib.rs",
            "target/debug/libfoo.rlib",
        )];
        for exe in [
            "/etc/passwd",
            "/work/ws/target/../../etc/passwd",
            "/work/ws/src/x",
        ] {
            let mut record: Value = serde_json::from_str(&artifact(
                id,
                "foo",
                &["lib"],
                "foo/src/lib.rs",
                Some("target/x"),
            ))
            .unwrap();
            record["executable"] = Value::from(exe);
            let err = resolve_all(&entries, &stream(&[record.to_string()])).unwrap_err();
            assert!(err.contains("outside"), "{exe}: {err}");

            let lib = format!("{exe}.rlib");
            let mut record: Value = serde_json::from_str(&built(
                id,
                "foo",
                &["lib"],
                "foo/src/lib.rs",
                &["target/x.rlib"],
            ))
            .unwrap();
            record["filenames"] = serde_json::json!([lib]);
            let err = resolve_all(&libs, &stream(&[record.to_string()])).unwrap_err();
            assert!(err.contains("outside"), "{lib}: {err}");
        }
    }

    #[test]
    fn malformed_missing_or_unfinished_streams_fail_closed() {
        let id = "path+file:///work/ws/foo#0.1.0";
        let entries = [entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", "lib")];
        let good = artifact(
            id,
            "foo",
            &["lib"],
            "foo/src/lib.rs",
            Some("target/debug/deps/foo-1"),
        );

        // Truncated record.
        let damaged = &good[..good.len() / 2];
        let err = resolve_all(&entries, &stream(&[damaged.to_owned()])).unwrap_err();
        assert!(err.contains("malformed"), "{err}");

        // Wrongly typed fields.
        for (field, value) in [
            ("/profile/test", Value::from("yes")),
            ("/filenames", Value::from("target/x")),
            ("/filenames", serde_json::json!([1])),
        ] {
            let mut wrong: Value = serde_json::from_str(&good).unwrap();
            *wrong.pointer_mut(field).unwrap() = value;
            let err = resolve_all(&entries, &stream(&[wrong.to_string()])).unwrap_err();
            assert!(err.contains("malformed"), "{field}: {err}");
        }

        // No build-finished record.
        let err = resolve_all(&entries, format!("{good}\n").as_bytes()).unwrap_err();
        assert!(err.contains("build-finished"), "{err}");

        // A second (forged) build-finished.
        let mut twice = stream(std::slice::from_ref(&good));
        twice.extend_from_slice(FINISHED.as_bytes());
        assert!(resolve_all(&entries, &twice).is_err());

        // Records after build-finished.
        let mut late = stream(&[]);
        late.extend_from_slice(good.as_bytes());
        assert!(resolve_all(&entries, &late).is_err());

        // Missing target.
        let err = resolve_all(&entries, &stream(&[])).unwrap_err();
        assert!(err.contains("no Cargo artifact"), "{err}");

        // A registry package with the same name never matches.
        let registry = artifact(
            "registry+https://github.com/rust-lang/crates.io-index#foo@1.0.0",
            "foo",
            &["lib"],
            "foo/src/lib.rs",
            Some("target/debug/deps/foo-9"),
        );
        let err = resolve_all(&entries, &stream(&[registry])).unwrap_err();
        assert!(err.contains("no Cargo artifact"), "{err}");

        // A library unit without a file of the declared kind.
        let libs = [build_entry(
            "foo",
            "foo",
            Kind::Lib,
            "foo/src/lib.rs",
            "target/debug/libfoo.a",
        )];
        let rlib_only = built(
            id,
            "foo",
            &["lib"],
            "foo/src/lib.rs",
            &["target/debug/libfoo.rlib"],
        );
        let err = resolve_all(&libs, &stream(&[rlib_only])).unwrap_err();
        assert!(err.contains("no Cargo artifact"), "{err}");

        // Plain text from a procedural macro is tolerated.
        let noisy = stream(&["hello from a macro".into(), good]);
        assert!(resolve_all(&entries, &noisy).is_ok());
    }

    #[test]
    fn unexpected_source_for_a_requested_target_fails() {
        let id = "path+file:///work/ws/foo#0.1.0";
        let entries = [entry("foo", "foo", Kind::Lib, "foo/src/lib.rs", "lib")];
        let other = artifact(
            id,
            "foo",
            &["lib"],
            "foo/src/other.rs",
            Some("target/d/foo-1"),
        );
        let err = resolve_all(&entries, &stream(&[other])).unwrap_err();
        assert!(err.contains("unexpected source"), "{err}");
    }

    #[test]
    fn requests_are_validated() {
        assert!(request(&["cargo".into(), "test".into()]).is_none());
        let cmd = |spec: &str| -> Vec<String> {
            vec![
                "sh".into(),
                "-c".into(),
                "true".into(),
                MARKER.into(),
                spec.into(),
            ]
        };
        assert!(request(&cmd("[]")).unwrap().is_err());
        assert!(request(&cmd("{")).unwrap().is_err());
        for src in ["../x.rs", "/abs/x.rs", "a/../../x.rs", ""] {
            let spec = serde_json::json!([
                {"package":"a","target":"a","kind":"lib","src":src,"output":"o"}
            ]);
            assert!(request(&cmd(&spec.to_string())).unwrap().is_err(), "{src}");
        }
        let dotted = r#"[{"package":"a","target":"a","kind":"lib","src":"a/./x/../src/lib.rs","output":"o"}]"#;
        let entries = request(&cmd(dotted)).unwrap().unwrap();
        assert_eq!(entries[0].src, Path::new("a/src/lib.rs"));
        assert!(entries[0].test);
        let ok = r#"[{"package":"a","target":"a","kind":"bin","src":"src/main.rs","output":"o"}]"#;
        assert_eq!(request(&cmd(ok)).unwrap().unwrap().len(), 1);
        let build = r#"[{"package":"a","target":"a","kind":"bin","src":"src/main.rs","output":"o","test":false}]"#;
        assert!(!request(&cmd(build)).unwrap().unwrap()[0].test);
        let bad = r#"[{"package":"a","target":"a","kind":"bin","src":"src/main.rs","output":"o","test":"no"}]"#;
        assert!(request(&cmd(bad)).unwrap().is_err());
        // The Cargo command may follow the request.
        let mut with_cargo = cmd(ok);
        with_cargo.extend(["cargo".into(), "build".into()]);
        assert!(request(&with_cargo).unwrap().is_ok());
        // An older marker is not this collector's request.
        let mut old = cmd(ok);
        old[3] = "anneal-cargo-unit-artifacts-v1".into();
        assert!(request(&old).is_none());
    }

    fn action_in(mode: anneal_action::ExecutionMode, spec: &str) -> Action {
        Action::builder(
            "compile",
            ["sh", "-c", "true", MARKER, spec]
                .map(String::from)
                .to_vec(),
        )
        .mode(mode)
        .toolchain(
            anneal_action::Toolchain::new("sh", "test", vec!["/bin".into()], vec!["/bin".into()])
                .unwrap(),
        )
        .output_executable("unit:foo", "target/anneal-tests/foo/test-bin")
        .output("lib:foo", "target/debug/libfoo.rlib")
        .output("bare", "target/debug/libfoo")
        .build()
    }

    fn compile_action(spec: &str) -> Action {
        action_in(anneal_action::ExecutionMode::Permeable, spec)
    }

    const SPEC: &str =
        r#"[{"package":"foo","target":"foo","kind":"lib","src":"src/lib.rs","output":"unit:foo"}]"#;
    const BUILD_SPEC: &str = r#"[{"package":"foo","target":"foo","kind":"lib","src":"src/lib.rs","output":"lib:foo","test":false}]"#;

    fn host_record(cwd: &Path, test: bool, file: &str) -> String {
        let rec = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file://{}#foo@0.1.0", cwd.display()),
            "target": {"kind": ["lib"], "name": "foo",
                       "src_path": cwd.join("src/lib.rs")},
            "profile": {"test": test},
            "filenames": [cwd.join(file)],
            "executable": test.then(|| cwd.join(file)),
        });
        format!("{rec}\n{FINISHED}\n")
    }

    fn host_stream(cwd: &Path, exe: &str) -> Vec<u8> {
        host_record(cwd, true, exe).into_bytes()
    }

    fn run_spec(cwd: &Path, spec: &str, stdout: Vec<u8>, exit_code: i32) -> CommandOutput {
        let action = compile_action(spec);
        let mut out = CommandOutput {
            exit_code,
            stdout,
            stderr: b"error: could not compile `foo`".to_vec(),
            failure_output: None,
        };
        collect(&action, action.command(), cwd, cwd, &mut out);
        out
    }

    fn run(cwd: &Path, stdout: Vec<u8>, exit_code: i32) -> CommandOutput {
        run_spec(cwd, SPEC, stdout, exit_code)
    }

    #[test]
    fn copies_the_executable_to_the_declared_output() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(cwd.join("target/debug/deps")).unwrap();
        std::fs::write(cwd.join("target/debug/deps/foo-1"), b"ELF").unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/debug/deps/foo-1"), 0);
        assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
        let dest = cwd.join("target/anneal-tests/foo/test-bin");
        assert_eq!(std::fs::read(&dest).unwrap(), b"ELF");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn copies_a_library_that_cargo_did_not_uplift() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let built = "target/debug/build/foo/0f/out/libfoo-0f.rlib";
        std::fs::create_dir_all(cwd.join(built).parent().unwrap()).unwrap();
        std::fs::write(cwd.join(built), b"rlib").unwrap();
        std::fs::set_permissions(cwd.join(built), std::fs::Permissions::from_mode(0o644)).unwrap();
        let stdout = host_record(&cwd, false, built).into_bytes();
        let out = run_spec(&cwd, BUILD_SPEC, stdout, 0);
        assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
        let dest = cwd.join("target/debug/libfoo.rlib");
        assert_eq!(std::fs::read(&dest).unwrap(), b"rlib");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o644
        );

        // An uplifted library is already in place: verified, never rewritten.
        std::fs::remove_file(cwd.join(built)).unwrap();
        std::fs::write(&dest, b"uplifted").unwrap();
        let stdout = host_record(&cwd, false, "target/debug/libfoo.rlib").into_bytes();
        let out = run_spec(&cwd, BUILD_SPEC, stdout, 0);
        assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
        assert_eq!(std::fs::read(&dest).unwrap(), b"uplifted");

        // ... unless it is a symlink.
        std::fs::remove_file(&dest).unwrap();
        std::fs::write(tmp.path().join("secret.rlib"), b"secret").unwrap();
        symlink(tmp.path().join("secret.rlib"), &dest).unwrap();
        let stdout = host_record(&cwd, false, "target/debug/libfoo.rlib").into_bytes();
        let out = run_spec(&cwd, BUILD_SPEC, stdout, 0);
        assert_ne!(out.exit_code, 0);
    }

    #[test]
    fn library_outputs_need_an_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let spec = BUILD_SPEC.replace("lib:foo", "bare");
        let stdout = host_record(&cwd, false, "target/debug/libfoo").into_bytes();
        let out = run_spec(&cwd, &spec, stdout, 0);
        assert_ne!(out.exit_code, 0);
        assert!(out.failure_output.unwrap().contains("no file extension"));
    }

    #[test]
    fn never_writes_through_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        std::fs::create_dir_all(cwd.join("target/debug/deps")).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        std::fs::write(cwd.join("target/debug/deps/foo-1"), b"ELF").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("victim"), b"keep").unwrap();

        // A planted directory symlink on the output path fails the action.
        symlink(&outside, cwd.join("target/anneal-tests")).unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/debug/deps/foo-1"), 0);
        assert_ne!(out.exit_code, 0);
        assert!(std::fs::read_dir(&outside).unwrap().count() == 1);

        // A planted file symlink is replaced, never followed.
        std::fs::remove_file(cwd.join("target/anneal-tests")).unwrap();
        std::fs::create_dir_all(cwd.join("target/anneal-tests/foo")).unwrap();
        symlink(
            outside.join("victim"),
            cwd.join("target/anneal-tests/foo/test-bin"),
        )
        .unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/debug/deps/foo-1"), 0);
        assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
        assert_eq!(std::fs::read(outside.join("victim")).unwrap(), b"keep");
        let dest = cwd.join("target/anneal-tests/foo/test-bin");
        assert!(std::fs::symlink_metadata(&dest).unwrap().is_file());
    }

    #[test]
    fn never_reads_through_symlinks_or_special_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("ws");
        std::fs::create_dir_all(cwd.join("target/debug")).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        std::fs::write(tmp.path().join("secret"), b"secret").unwrap();
        symlink(tmp.path().join("secret"), cwd.join("target/debug/foo-1")).unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/debug/foo-1"), 0);
        assert_ne!(out.exit_code, 0);
        assert!(!cwd.join("target/anneal-tests").exists());

        // A symlinked directory component.
        std::fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        std::fs::write(tmp.path().join("elsewhere/foo-1"), b"secret").unwrap();
        symlink(tmp.path().join("elsewhere"), cwd.join("target/deps")).unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/deps/foo-1"), 0);
        assert_ne!(out.exit_code, 0);

        // A directory instead of a file.
        std::fs::create_dir_all(cwd.join("target/dir")).unwrap();
        let out = run(&cwd, host_stream(&cwd, "target/dir"), 0);
        assert_ne!(out.exit_code, 0);
    }

    #[test]
    fn cargo_failure_keeps_the_unrunnable_program_hint() {
        let tmp = tempfile::tempdir().unwrap();
        let action = action_in(anneal_action::ExecutionMode::Sealed, BUILD_SPEC);
        let mut out = CommandOutput {
            exit_code: 126,
            stdout: Vec::new(),
            stderr: b"/bin/sh: 1: ./gen.sh: Permission denied".to_vec(),
            failure_output: None,
        };
        collect(&action, action.command(), tmp.path(), tmp.path(), &mut out);
        let report = out.failure_output.unwrap();
        assert!(report.contains("missing executable"), "{report}");
    }

    #[test]
    fn cargo_denial_keeps_sandbox_guidance() {
        let tmp = tempfile::tempdir().unwrap();
        for spec in [SPEC, BUILD_SPEC] {
            let action = action_in(anneal_action::ExecutionMode::Sealed, spec);
            let mut out = CommandOutput {
                exit_code: 101,
                stdout: b"permission denied".to_vec(),
                stderr: Vec::new(),
                failure_output: None,
            };
            collect(&action, action.command(), tmp.path(), tmp.path(), &mut out);
            let report = out.failure_output.unwrap();
            assert!(report.contains("permission denied"), "{report}");
            assert!(report.contains("hint: sealed action"), "{report}");
        }
    }

    #[test]
    fn cargo_failure_keeps_rendered_errors_and_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let warning = serde_json::json!({"reason":"compiler-message","message":{
            "level":"warning","rendered":"warning: unused variable"}});
        let error = serde_json::json!({"reason":"compiler-message","message":{
            "level":"error","rendered":"error[E0308]: mismatched types\n --> src/lib.rs:1:1\n"}});
        let stdout = format!(
            "{warning}\nplain macro output\n{error}\n{{\"reason\":\"build-finished\",\"success\":false}}\n"
        );
        for spec in [SPEC, BUILD_SPEC] {
            let out = run_spec(&cwd, spec, stdout.clone().into_bytes(), 101);
            assert_eq!(out.exit_code, 101);
            let report = out.failure_output.unwrap();
            assert!(
                report.contains("error[E0308]: mismatched types\n --> src/lib.rs:1:1"),
                "{report}"
            );
            assert!(report.contains("plain macro output"), "{report}");
            assert!(report.contains("could not compile `foo`"), "{report}");
            assert!(!report.contains("unused variable"), "{report}");
            assert!(!report.contains("\"reason\""), "{report}");
            assert!(!cwd.join("target/anneal-tests").exists());
            assert!(!cwd.join("target/debug").exists());
        }
    }

    #[test]
    fn undeclared_outputs_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(cwd.join("target/debug")).unwrap();
        std::fs::write(cwd.join("target/debug/foo-1"), b"ELF").unwrap();
        let spec = SPEC.replace("unit:foo", "nope");
        let action = compile_action(&spec);
        let mut out = CommandOutput {
            exit_code: 0,
            stdout: host_stream(&cwd, "target/debug/foo-1"),
            stderr: Vec::new(),
            failure_output: None,
        };
        collect(&action, action.command(), &cwd, &cwd, &mut out);
        assert_ne!(out.exit_code, 0);
        assert!(out.failure_output.unwrap().contains("undeclared output"));
    }

    #[test]
    fn native_actions_have_no_message_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(cwd.join("target/debug")).unwrap();
        std::fs::write(cwd.join("target/debug/foo-1"), b"ELF").unwrap();
        let action = action_in(anneal_action::ExecutionMode::Native, SPEC);
        let mut out = CommandOutput {
            exit_code: 0,
            stdout: host_stream(&cwd, "target/debug/foo-1"),
            stderr: Vec::new(),
            failure_output: None,
        };
        collect(&action, action.command(), &cwd, &cwd, &mut out);
        assert_ne!(out.exit_code, 0);
        assert!(!cwd.join("target/anneal-tests").exists());
    }

    /// Real nightly records (Cargo 1.102, 2026-12): a member library that is
    /// also a build-dependency with other features, two units, no uplift.
    fn nightly_unit(features: &[&str], debuginfo: Value, hash: &str) -> String {
        serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": "path+file:///work/ws/shared#0.1.0",
            "manifest_path": format!("{GUEST}/shared/Cargo.toml"),
            "target": {"kind": ["lib"], "crate_types": ["lib"], "name": "shared",
                       "src_path": format!("{GUEST}/shared/src/lib.rs"), "test": true},
            "profile": {"opt_level": "0", "debuginfo": debuginfo, "debug_assertions": true,
                        "overflow_checks": true, "test": false},
            "features": features,
            "filenames": [
                format!("{GUEST}/target/debug/build/shared/{hash}/out/libshared-{hash}.rlib"),
                format!("{GUEST}/target/debug/build/shared/{hash}/out/libshared-{hash}.rmeta"),
            ],
            "executable": null,
            "fresh": false,
        })
        .to_string()
    }

    #[test]
    fn ambiguous_duplicates_name_each_unit_and_are_never_picked() {
        let entries = [build_entry(
            "shared",
            "shared",
            Kind::Lib,
            "shared/src/lib.rs",
            "target/debug/libshared.rlib",
        )];
        let root = nightly_unit(&["extra"], "line-tables-only".into(), "48cf");
        let host = nightly_unit(&[], 0.into(), "19c5");
        for order in [[&root, &host], [&host, &root]] {
            let out = stream(&[order[0].clone(), order[1].clone()]);
            let err = resolve_all(&entries, &out).unwrap_err();
            for part in [
                "ambiguous Cargo artifacts for shared lib \"shared\"",
                "does not pick one",
                "target/debug/build/shared/48cf/out/libshared-48cf.rlib (features [extra], \
                 opt-level 0, debuginfo line-tables-only)",
                "target/debug/build/shared/19c5/out/libshared-19c5.rlib (features [], \
                 opt-level 0, debuginfo 0)",
                "Enable the same features on every dependency entry for shared",
            ] {
                assert!(err.contains(part), "{part:?} not in {err}");
            }
        }
        // A single unit resolves, with the metadata Cargo reported beside it.
        let found = resolve(&wanted(&entries), &stream(&[root]), &prefixes()).unwrap();
        assert_eq!(
            found,
            [Resolved {
                file: "target/debug/build/shared/48cf/out/libshared-48cf.rlib".into(),
                metadata: vec!["target/debug/build/shared/48cf/out/libshared-48cf.rmeta".into()],
            }]
        );
        // Binaries, tests and other library kinds carry no metadata check.
        let so = [build_entry(
            "shared",
            "shared",
            Kind::Lib,
            "shared/src/lib.rs",
            "target/debug/libshared.rmeta",
        )];
        let found = resolve(
            &wanted(&so),
            &stream(&[nightly_unit(&[], 0.into(), "1")]),
            &prefixes(),
        );
        assert!(found.unwrap()[0].metadata.is_empty());
    }

    /// With an uplift, only the root unit's metadata is checked, never that
    /// of the build-dependency unit.
    #[test]
    fn uplifted_root_keeps_only_its_own_metadata() {
        let id = "path+file:///work/ws/core#0.1.0";
        let entries = [build_entry(
            "core",
            "core",
            Kind::Lib,
            "core/src/lib.rs",
            "target/debug/libcore.rlib",
        )];
        let host = built(
            id,
            "core",
            &["lib"],
            "core/src/lib.rs",
            &[
                "target/debug/build/core/1a/out/libcore-1a.rlib",
                "target/debug/build/core/1a/out/libcore-1a.rmeta",
            ],
        );
        let root = built(
            id,
            "core",
            &["lib"],
            "core/src/lib.rs",
            &[
                "target/debug/libcore.rlib",
                "target/debug/build/core/2b/out/libcore-2b.rmeta",
            ],
        );
        let found = resolve(&wanted(&entries), &stream(&[host, root]), &prefixes()).unwrap();
        assert_eq!(
            found,
            [Resolved {
                file: "target/debug/libcore.rlib".into(),
                metadata: vec!["target/debug/build/core/2b/out/libcore-2b.rmeta".into()],
            }]
        );
    }

    /// An `ar` archive in GNU (`name/`) or BSD (`#1/len`) member naming.
    fn archive(bsd: bool, members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        for (name, body) in members {
            let (field, prefix): (String, Vec<u8>) = if bsd {
                let mut padded = name.as_bytes().to_vec();
                padded.resize(name.len().div_ceil(8) * 8, 0);
                (format!("#1/{}", padded.len()), padded)
            } else {
                assert!(name.len() < 16, "GNU long names need a // table");
                (format!("{name}/"), Vec::new())
            };
            let size = prefix.len() + body.len();
            out.extend(
                format!(
                    "{field:<16}{:<12}{:<6}{:<6}{:<8}{size:<10}`\n",
                    0, 0, 0, 644
                )
                .as_bytes(),
            );
            out.extend(&prefix);
            out.extend(*body);
            if size % 2 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    const RMETA: &[u8] = b"rust\0\0\0\x0c full crate metadata, odd length";

    fn rlib(bsd: bool, embedded: &[u8]) -> Vec<u8> {
        let wrapped = [
            b"\xcf\xfa\xed\xfe object header ".as_slice(),
            embedded,
            b" trailer",
        ]
        .concat();
        archive(
            bsd,
            &[
                ("__.SYMDEF", b"symbols"),
                (
                    if bsd {
                        "a-long-codegen-unit.rcgu.o"
                    } else {
                        "cgu.rcgu.o"
                    },
                    b"code",
                ),
                ("lib.rmeta", &wrapped),
            ],
        )
    }

    fn lib_record(cwd: &Path, files: &[&str]) -> Vec<u8> {
        let rec = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file://{}#foo@0.1.0", cwd.display()),
            "target": {"kind": ["lib"], "name": "foo", "src_path": cwd.join("src/lib.rs")},
            "profile": {"test": false},
            "features": [],
            "filenames": files.iter().map(|f| cwd.join(f)).collect::<Vec<_>>(),
            "executable": null,
        });
        format!("{rec}\n{FINISHED}\n").into_bytes()
    }

    #[test]
    fn delivered_rlibs_must_embed_the_metadata_cargo_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let out_dir = cwd.join("target/debug/build/foo/0f/out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let built = "target/debug/build/foo/0f/out/libfoo-0f.rlib";
        let rmeta = "target/debug/build/foo/0f/out/libfoo-0f.rmeta";
        std::fs::write(cwd.join(rmeta), RMETA).unwrap();
        let dest = cwd.join("target/debug/libfoo.rlib");
        let deliver_with = |body: &[u8], files: &[&str]| {
            let _ = std::fs::remove_file(&dest);
            std::fs::write(cwd.join(built), body).unwrap();
            run_spec(&cwd, BUILD_SPEC, lib_record(&cwd, files), 0)
        };

        // A complete rlib in either archive dialect is delivered whole.
        for bsd in [false, true] {
            let full = rlib(bsd, RMETA);
            let out = deliver_with(&full, &[built, rmeta]);
            assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
            assert_eq!(std::fs::read(&dest).unwrap(), full);
        }

        // A metadata stub, or a member holding only part of it, is refused.
        for bsd in [false, true] {
            for embedded in [&b"rust\0\0\0\x0c stub"[..], &RMETA[..RMETA.len() - 1]] {
                let out = deliver_with(&rlib(bsd, embedded), &[built, rmeta]);
                assert_ne!(out.exit_code, 0);
                let report = out.failure_output.unwrap();
                assert!(
                    report.contains("does not embed the crate metadata"),
                    "{report}"
                );
                assert!(report.contains(rmeta), "{report}");
                assert!(!dest.exists());
            }
        }

        // Anything that is not a readable archive with a lib.rmeta member.
        let no_member = archive(false, &[("foo.rcgu.o", RMETA)]);
        let full = rlib(false, RMETA);
        let truncated = full[..full.len() - 5].to_vec();
        for (body, reason) in [
            (&b"not an archive"[..], "not an ar archive"),
            (&no_member, "no lib.rmeta member"),
            (&truncated, "malformed ar member size"),
        ] {
            let out = deliver_with(body, &[built, rmeta]);
            assert_ne!(out.exit_code, 0);
            let report = out.failure_output.unwrap();
            assert!(report.contains(reason), "{reason:?} not in {report}");
        }

        // A forged record that pairs the rlib with another unit's metadata
        // can only fail the action.
        let other = "target/debug/build/foo/1a/out/libfoo-1a.rmeta";
        std::fs::create_dir_all(cwd.join(other).parent().unwrap()).unwrap();
        std::fs::write(cwd.join(other), b"rust\0\0\0\x0c other unit").unwrap();
        let mut stdout = lib_record(&cwd, &[built, rmeta]);
        let forged = lib_record(&cwd, &[built, other]);
        stdout.splice(
            0..0,
            forged[..forged.len() - FINISHED.len() - 1].iter().copied(),
        );
        std::fs::write(cwd.join(built), rlib(false, RMETA)).unwrap();
        let out = run_spec(&cwd, BUILD_SPEC, stdout, 0);
        assert_ne!(out.exit_code, 0);
        assert!(out.failure_output.unwrap().contains(other));

        // A symlinked .rmeta is never read.
        std::fs::remove_file(cwd.join(rmeta)).unwrap();
        std::fs::write(tmp.path().join("elsewhere.rmeta"), RMETA).unwrap();
        symlink(tmp.path().join("elsewhere.rmeta"), cwd.join(rmeta)).unwrap();
        let out = deliver_with(&rlib(false, RMETA), &[built, rmeta]);
        assert_ne!(out.exit_code, 0);
        assert!(!dest.exists());
    }

    /// An rlib Cargo already wrote at the declared output is verified in
    /// place, like any other.
    #[test]
    fn uplifted_rlibs_are_verified_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().canonicalize().unwrap();
        let rmeta = "target/debug/deps/libfoo-1.rmeta";
        std::fs::create_dir_all(cwd.join("target/debug/deps")).unwrap();
        std::fs::write(cwd.join(rmeta), RMETA).unwrap();
        let dest = "target/debug/libfoo.rlib";
        std::fs::write(cwd.join(dest), rlib(true, RMETA)).unwrap();
        let out = run_spec(&cwd, BUILD_SPEC, lib_record(&cwd, &[dest, rmeta]), 0);
        assert_eq!(out.exit_code, 0, "{:?}", out.failure_output);
        std::fs::write(cwd.join(dest), rlib(true, b"rust stub")).unwrap();
        let out = run_spec(&cwd, BUILD_SPEC, lib_record(&cwd, &[dest, rmeta]), 0);
        assert_ne!(out.exit_code, 0);
    }
}
