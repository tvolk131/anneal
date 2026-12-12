//! `anneal-rustc-wrapper` — lightweight `RUSTC_WRAPPER` binary invoked by Cargo
//! inside Anneal sandboxes.
//!
//! Communicates exclusively over a per-action Unix domain socket
//! (`ANNEAL_RUSTC_CACHE_SOCK`) with the parent `anneal` executor, which owns
//! local CAS and remote cache access. The sandbox remains network-denied and
//! never touches `.anneal/` directly.
//!
//! ## Soundness & Fail-Open Rules
//!
//! - Any probe (`-vV`, `--print`), incremental (`CARGO_INCREMENTAL=1`), stdin,
//!   exotic `--emit`, in-cwd `-L native=` link, or transport error fails open
//!   to direct `rustc` execution.
//! - Two-level keying (`K1` primary invocation + `--extern` content hashes →
//!   manifest of `.d` dep-info paths → `K2` hashing every file `rustc` actually
//!   read) ensures edits to `mod` submodules, `include!`, `include_str!`, or
//!   `OUT_DIR` generated files always bust the cache.
//! - `rustc` `stderr`/`stdout` (including Cargo `--json=artifacts` pipelining
//!   messages) and `.d` dep-info files are captured with canonical placeholders
//!   and rewritten to the caller's live paths on cache hit.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anneal_core::{Digest, DigestHasher};
use serde::{Deserialize, Serialize};

const PROTOCOL_VERSION: &str = "anneal-rustc-cache-v1";
const PLACEHOLDER_CWD: &str = "__ANNEAL_CWD__";
const PLACEHOLDER_OUT_DIR: &str = "__ANNEAL_OUT_DIR__";

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Manifest {
        k1: String,
    },
    Fetch {
        k2: String,
        out_dir: String,
        cwd: String,
    },
    Store {
        k1: String,
        k2: String,
        dep_paths: Vec<String>,
        out_dir: String,
        cwd: String,
        files: Vec<String>,
        dep_info_file: String,
        stdout: String,
        stderr: String,
    },
    Skipped,
}

#[derive(Deserialize)]
struct ManifestResponse {
    ok: bool,
    #[serde(default)]
    dep_paths: Vec<String>,
}

#[derive(Deserialize)]
struct FetchResponse {
    ok: bool,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
}

#[derive(Deserialize)]
struct StoreResponse {
    #[allow(dead_code)]
    ok: bool,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("anneal-rustc-wrapper: expected <rustc> [args...]");
        std::process::exit(2);
    }
    let rustc = &args[0];
    let rustc_args = &args[1..];

    let code = match try_cached_compile(rustc, rustc_args) {
        Some(code) => code,
        None => exec_passthrough(rustc, rustc_args),
    };
    std::process::exit(code);
}

fn exec_passthrough(rustc: &str, rustc_args: &[String]) -> i32 {
    match Command::new(rustc).args(rustc_args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("anneal-rustc-wrapper: failed to run `{rustc}`: {e}");
            1
        }
    }
}

struct CwdAliases {
    canon: PathBuf,
    canon_str: String,
    pwd: Option<PathBuf>,
    pwd_str: Option<String>,
    /// The outer sandbox workspace root (e.g. `/work` on Linux, `<sandbox>/` on macOS).
    /// Cargo chdirs into `vendor/<crate>` when compiling dependencies, so `-L dependency=`
    /// and `--out-dir` live under `sandbox_root`, not `canon`!
    sandbox_root: PathBuf,
    sandbox_root_str: String,
}

impl CwdAliases {
    fn detect() -> Option<Self> {
        let canon = env::current_dir().ok()?;
        let canon = fs::canonicalize(&canon).unwrap_or(canon);
        let canon_str = canon.to_string_lossy().into_owned();
        let pwd = env::var_os("PWD")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p != &canon);
        let pwd_str = pwd.as_ref().map(|p| p.to_string_lossy().into_owned());
        let sandbox_root = env::var_os("ANNEAL_RUSTC_SANDBOX_ROOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .map(|p| fs::canonicalize(&p).unwrap_or(p))
            .unwrap_or_else(|| canon.clone());
        let sandbox_root_str = sandbox_root.to_string_lossy().into_owned();
        Some(CwdAliases {
            canon,
            canon_str,
            pwd,
            pwd_str,
            sandbox_root,
            sandbox_root_str,
        })
    }

    fn strip_prefix<'a>(&self, p: &'a Path) -> Option<&'a Path> {
        if let Ok(rel) = p.strip_prefix(&self.canon) {
            return Some(rel);
        }
        if let Some(pwd) = &self.pwd {
            if let Ok(rel) = p.strip_prefix(pwd) {
                return Some(rel);
            }
        }
        None
    }

    fn strip_prefix_canonical(&self, p: &Path) -> Option<PathBuf> {
        if let Some(rel) = self.strip_prefix(p) {
            return Some(rel.to_path_buf());
        }
        if let Ok(c) = fs::canonicalize(p) {
            if let Some(rel) = self.strip_prefix(&c) {
                return Some(rel.to_path_buf());
            }
        }
        None
    }

    fn in_sandbox(&self, p: &Path) -> bool {
        if p.starts_with(&self.sandbox_root) || self.strip_prefix_canonical(p).is_some() {
            return true;
        }
        if let Ok(c) = fs::canonicalize(p) {
            return c.starts_with(&self.sandbox_root);
        }
        false
    }

    fn replace_in(&self, s: &str, replacement: &str) -> String {
        // Replace longer `canon` prefix first, then `sandbox_root` prefix.
        let mut out = s.replace(&self.canon_str, replacement);
        if let Some(pwd_str) = &self.pwd_str {
            if !pwd_str.is_empty() {
                out = out.replace(pwd_str, replacement);
            }
        }
        if !self.sandbox_root_str.is_empty() && self.sandbox_root_str != self.canon_str {
            out = out.replace(&self.sandbox_root_str, replacement);
        }
        out
    }
}

struct ParsedInvocation {
    out_dir: PathBuf,
    cwd: CwdAliases,
    out_dir_env: Option<PathBuf>,
    k1: String,
    expected_files: Vec<String>,
    dep_info_file: String,
    has_remap_cwd: bool,
    normalize_cwd_paths: bool,
}

fn try_cached_compile(rustc: &str, rustc_args: &[String]) -> Option<i32> {
    let sock_path = env::var("ANNEAL_RUSTC_CACHE_SOCK")
        .ok()
        .filter(|s| !s.is_empty())?;
    let rustc_identity = env::var("ANNEAL_RUSTC_IDENTITY")
        .ok()
        .filter(|s| !s.is_empty())?;

    let parsed = match parse_invocation(rustc_args, &rustc_identity) {
        Some(p) => p,
        None => {
            let _ = send_skipped(&sock_path);
            return None;
        }
    };

    // Level 1: look up previously recorded dep-info path list for `k1`.
    if let Ok(manifest) = rpc_manifest(&sock_path, &parsed.k1) {
        if manifest.ok && !manifest.dep_paths.is_empty() {
            if let Some(k2) = compute_k2(
                &parsed.k1,
                &manifest.dep_paths,
                &parsed.cwd.canon,
                parsed.out_dir_env.as_deref(),
            ) {
                if let Ok(hit) = rpc_fetch(
                    &sock_path,
                    &k2,
                    &parsed.out_dir.to_string_lossy(),
                    &parsed.cwd.canon_str,
                ) {
                    if hit.ok {
                        if !hit.stdout.is_empty() {
                            let _ = io::stdout().write_all(hit.stdout.as_bytes());
                        }
                        if !hit.stderr.is_empty() {
                            let _ = io::stderr().write_all(hit.stderr.as_bytes());
                        }
                        return Some(0);
                    }
                }
            }
        }
    }

    // Cache miss: run real `rustc` (adding `--remap-path-prefix` for relocatable
    // vendored/Linux artifacts when safe and not already remapped).
    let mut cmd = Command::new(rustc);
    cmd.args(rustc_args);
    if parsed.normalize_cwd_paths && !parsed.has_remap_cwd {
        cmd.arg(format!(
            "--remap-path-prefix={}=/anneal-work",
            parsed.cwd.sandbox_root.display()
        ));
        if parsed.cwd.canon != parsed.cwd.sandbox_root {
            cmd.arg(format!(
                "--remap-path-prefix={}=/anneal-crate",
                parsed.cwd.canon.display()
            ));
        }
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = cmd.output().ok()?;
    let code = output.status.code().unwrap_or(1);

    // Replay rustc stdout/stderr verbatim to Cargo.
    if !output.stdout.is_empty() {
        let _ = io::stdout().write_all(&output.stdout);
    }
    if !output.stderr.is_empty() {
        let _ = io::stderr().write_all(&output.stderr);
    }

    if code != 0 {
        return Some(code);
    }

    // Best-effort store into parent CAS + remote cache; any anomaly fails open
    // without disturbing the already-succeeded compilation.
    let _ = store_compilation(
        &sock_path,
        &parsed,
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    );

    Some(0)
}

fn parse_invocation(args: &[String], rustc_identity: &str) -> Option<ParsedInvocation> {
    if env::var("CARGO_INCREMENTAL").ok().as_deref() == Some("1") {
        return None;
    }

    let cwd = CwdAliases::detect()?;
    let out_dir_env = env::var_os("OUT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").ok();

    // Determine whether cwd paths are safe to normalize across workspaces:
    // - Always true on Linux bwrap (fixed `/work` guest cwd)
    // - True on macOS for vendored crates (`CARGO_MANIFEST_DIR` under `<cwd>/vendor/`)
    // - False for non-vendored workspace crates on macOS (preserves real
    //   `env!("CARGO_MANIFEST_DIR")` for tests/macros reading workspace fixtures).
    let is_vendored = manifest_dir.as_deref().is_some_and(|m| {
        let mp = Path::new(m);
        let canon_m = fs::canonicalize(mp).unwrap_or_else(|_| mp.to_path_buf());
        canon_m
            .strip_prefix(&cwd.sandbox_root)
            .is_ok_and(|rel| rel.starts_with("vendor"))
            || m.contains("/vendor/")
    });
    let fixed_guest_root = cfg!(target_os = "linux") && cwd.sandbox_root == Path::new("/work");
    let normalize_cwd_paths = fixed_guest_root || is_vendored;

    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut emit_kinds: BTreeSet<String> = BTreeSet::new();
    let mut is_test = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut source_files: Vec<(String, Digest)> = Vec::new();
    let mut norm_args: Vec<String> = Vec::new();
    let mut has_remap_cwd = false;

    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-vV" | "-V" | "--version" | "--explain" | "-h" | "--help" => return None,
            "--print" => return None,
            s if s.starts_with("--print=") => return None,
            "-" => return None,
            "--test" => {
                is_test = true;
                norm_args.push("--test".to_owned());
            }
            "--crate-name" => {
                let val = args.get(i + 1)?.clone();
                crate_name = Some(val.clone());
                norm_args.push(format!("--crate-name={val}"));
                i += 1;
            }
            s if s.starts_with("--crate-name=") => {
                let val = s.strip_prefix("--crate-name=")?.to_owned();
                crate_name = Some(val.clone());
                norm_args.push(format!("--crate-name={val}"));
            }
            "--crate-type" => {
                let val = args.get(i + 1)?.clone();
                crate_types.push(val.clone());
                norm_args.push(format!("--crate-type={val}"));
                i += 1;
            }
            s if s.starts_with("--crate-type=") => {
                let val = s.strip_prefix("--crate-type=")?.to_owned();
                crate_types.push(val.clone());
                norm_args.push(format!("--crate-type={val}"));
            }
            "--out-dir" => {
                let val = args.get(i + 1)?;
                out_dir = Some(PathBuf::from(val));
                norm_args.push(format!("--out-dir={PLACEHOLDER_OUT_DIR}"));
                i += 1;
            }
            s if s.starts_with("--out-dir=") => {
                let val = s.strip_prefix("--out-dir=")?;
                out_dir = Some(PathBuf::from(val));
                norm_args.push(format!("--out-dir={PLACEHOLDER_OUT_DIR}"));
            }
            "-o" => {
                // Explicit single output path (not standard Cargo `--out-dir`).
                return None;
            }
            "--emit" => {
                let val = args.get(i + 1)?;
                parse_emit(val, &mut emit_kinds)?;
                norm_args.push(format!("--emit={val}"));
                i += 1;
            }
            s if s.starts_with("--emit=") => {
                let val = s.strip_prefix("--emit=")?;
                parse_emit(val, &mut emit_kinds)?;
                norm_args.push(format!("--emit={val}"));
            }
            "-C" => {
                let val = args.get(i + 1)?;
                handle_codegen_arg(
                    val,
                    &mut extra_filename,
                    &cwd,
                    normalize_cwd_paths,
                    &mut norm_args,
                )?;
                i += 1;
            }
            s if s.starts_with("-C") => {
                let val = &s[2..];
                handle_codegen_arg(
                    val,
                    &mut extra_filename,
                    &cwd,
                    normalize_cwd_paths,
                    &mut norm_args,
                )?;
            }
            "-L" => {
                let val = args.get(i + 1)?;
                handle_lib_search_arg(val, &cwd, normalize_cwd_paths, &mut norm_args)?;
                i += 1;
            }
            s if s.starts_with("-L") => {
                let val = &s[2..];
                handle_lib_search_arg(val, &cwd, normalize_cwd_paths, &mut norm_args)?;
            }
            "--extern" => {
                let val = args.get(i + 1)?;
                handle_extern_arg(val, &mut norm_args)?;
                i += 1;
            }
            s if s.starts_with("--extern=") => {
                let val = s.strip_prefix("--extern=")?;
                handle_extern_arg(val, &mut norm_args)?;
            }
            "--remap-path-prefix" => {
                let val = args.get(i + 1)?;
                if val.starts_with(&cwd.canon_str)
                    || cwd.pwd_str.as_deref().is_some_and(|p| val.starts_with(p))
                {
                    has_remap_cwd = true;
                }
                norm_args.push(format!(
                    "--remap-path-prefix={}",
                    normalize_arg_str(val, &cwd, normalize_cwd_paths)
                ));
                i += 1;
            }
            s if s.starts_with("--remap-path-prefix=") => {
                let val = s.strip_prefix("--remap-path-prefix=")?;
                if val.starts_with(&cwd.canon_str)
                    || cwd.pwd_str.as_deref().is_some_and(|p| val.starts_with(p))
                {
                    has_remap_cwd = true;
                }
                norm_args.push(format!(
                    "--remap-path-prefix={}",
                    normalize_arg_str(val, &cwd, normalize_cwd_paths)
                ));
            }
            // Two-token flags whose values are kept verbatim (normalized if needed).
            "--cfg" | "--check-cfg" | "--edition" | "--target" | "--cap-lints"
            | "--error-format" | "--json" | "--color" | "--sysroot" | "-W" | "-A" | "-D" | "-F"
            | "-l" | "-Z" | "-g" => {
                let val = args.get(i + 1)?;
                norm_args.push(format!(
                    "{arg}={}",
                    normalize_arg_str(val, &cwd, normalize_cwd_paths)
                ));
                i += 1;
            }
            s if !s.starts_with('-') && s.ends_with(".rs") => {
                let p = Path::new(s);
                let abs = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    cwd.canon.join(p)
                };
                let digest = hash_file(&abs).ok()?;
                let rel = cwd
                    .strip_prefix_canonical(&abs)
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| s.to_owned());
                source_files.push((rel.clone(), digest));
                norm_args.push(format!("SRC:{rel}"));
            }
            other => {
                norm_args.push(normalize_arg_str(other, &cwd, normalize_cwd_paths));
            }
        }
        i += 1;
    }

    // Pass through `--test` on macOS (non-fixed sandbox root) so integration tests
    // baking `CARGO_MANIFEST_DIR` / `CARGO_BIN_EXE_*` stay 100% live-sandbox scoped.
    if is_test && !fixed_guest_root {
        return None;
    }

    let crate_name = crate_name?;
    let out_dir = out_dir?;
    if source_files.is_empty() || !emit_kinds.contains("dep-info") {
        return None;
    }
    if crate_types.is_empty() {
        crate_types.push("bin".to_owned());
    }

    // Compute exact expected output filenames inside `--out-dir` so concurrent
    // Cargo rustc invocations into `target/debug/deps` never cross-capture files.
    let dep_info_file = format!("{crate_name}{extra_filename}.d");
    let mut expected_files = vec![dep_info_file.clone()];
    if emit_kinds.contains("metadata") {
        expected_files.push(format!("lib{crate_name}{extra_filename}.rmeta"));
    }
    if emit_kinds.contains("link") {
        for ct in &crate_types {
            let file = match ct.as_str() {
                "lib" | "rlib" => format!("lib{crate_name}{extra_filename}.rlib"),
                "proc-macro" | "dylib" | "cdylib" => {
                    let ext = if cfg!(target_os = "macos") {
                        "dylib"
                    } else {
                        "so"
                    };
                    format!("lib{crate_name}{extra_filename}.{ext}")
                }
                "staticlib" => format!("lib{crate_name}{extra_filename}.a"),
                "bin" => format!("{crate_name}{extra_filename}"),
                _ => return None,
            };
            if !expected_files.contains(&file) {
                expected_files.push(file);
            }
        }
    }
    expected_files.sort();

    // Compute K1 = hash(protocol, rustc_identity, host_os_arch, norm_args, source_files, rustc_env).
    let mut hasher = DigestHasher::new();
    hasher.update(PROTOCOL_VERSION.as_bytes());
    hasher.update(b"\0");
    hasher.update(rustc_identity.as_bytes());
    hasher.update(b"\0");
    hasher.update(format!("{}-{}", env::consts::OS, env::consts::ARCH).as_bytes());
    hasher.update(b"\0");
    hasher.update(if normalize_cwd_paths {
        b"norm1"
    } else {
        b"norm0"
    });
    hasher.update(b"\0");

    for a in &norm_args {
        hasher.update(a.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"---SRCS---\0");
    for (rel, d) in &source_files {
        hasher.update(rel.as_bytes());
        hasher.update(b"=");
        hasher.update(d.as_bytes());
        hasher.update(b"\0");
    }

    // Fold all rustc-visible environment variables using a denylist of ephemeral
    // session/launcher vars. Because Anneal's sandbox already strips the host
    // environment to a canonical baseline, hashing everything outside this small
    // denylist automatically keys `CARGO_PKG_*`, `CARGO_CFG_*`, `DEP_*`,
    // `cargo:rustc-env=CUSTOM_VAR=...`, and any explicit action `env` overrides.
    let mut env_pairs: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in env::vars() {
        if is_ignored_env_var(&k) {
            continue;
        }
        let val = normalize_arg_str(&v, &cwd, normalize_cwd_paths);
        env_pairs.insert(k, val);
    }
    hasher.update(b"---ENV---\0");
    for (k, v) in &env_pairs {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }

    // If `OUT_DIR` exists (from a `build.rs`), fold a content hash of every file
    // in `OUT_DIR` so generated code or cfg inputs always enter K1 cleanly.
    if let Some(od) = &out_dir_env {
        if od.is_dir() {
            let mut out_files = BTreeMap::new();
            collect_dir_hashes(od, od, &mut out_files).ok()?;
            hasher.update(b"---OUTDIR---\0");
            for (rel, d) in out_files {
                hasher.update(rel.as_bytes());
                hasher.update(b"=");
                hasher.update(d.as_bytes());
                hasher.update(b"\0");
            }
        }
    }

    Some(ParsedInvocation {
        out_dir,
        cwd,
        out_dir_env,
        k1: hasher.finalize().to_hex(),
        expected_files,
        dep_info_file,
        has_remap_cwd,
        normalize_cwd_paths,
    })
}

fn parse_emit(spec: &str, out: &mut BTreeSet<String>) -> Option<()> {
    for part in spec.split(',') {
        // Reject custom `kind=path` emit overrides; Cargo uses plain kinds with `--out-dir`.
        if part.contains('=') {
            return None;
        }
        match part {
            "dep-info" | "metadata" | "link" => {
                out.insert(part.to_owned());
            }
            _ => return None,
        }
    }
    Some(())
}

fn handle_codegen_arg(
    val: &str,
    extra_filename: &mut String,
    cwd: &CwdAliases,
    normalize_cwd: bool,
    norm_args: &mut Vec<String>,
) -> Option<()> {
    if val.starts_with("incremental=") {
        return None;
    }
    if let Some(ef) = val.strip_prefix("extra-filename=") {
        *extra_filename = ef.to_owned();
    }
    norm_args.push(format!("-C{}", normalize_arg_str(val, cwd, normalize_cwd)));
    Some(())
}

fn handle_lib_search_arg(
    val: &str,
    cwd: &CwdAliases,
    normalize_cwd: bool,
    norm_args: &mut Vec<String>,
) -> Option<()> {
    let (kind, dir_str) = match val.split_once('=') {
        Some((k, d)) => (Some(k), d),
        None => (None, val),
    };
    let dir = Path::new(dir_str);
    let in_cwd = cwd.in_sandbox(dir) || !dir.is_absolute();
    if in_cwd {
        // Soundness guard: if a build.rs produced native C libraries inside the
        // sandbox (`-L native=...`), pass through so linked `.a`/`.so` bytes
        // can never be missed.
        if kind == Some("native") {
            return None;
        }
        let kind_label = kind.unwrap_or("all");
        if normalize_cwd {
            norm_args.push(format!("-L{kind_label}=<IN_CWD>"));
        } else {
            norm_args.push(format!("-L{val}"));
        }
    } else {
        // External toolchain / native_lib root (e.g. `/nix/store/...-zlib/lib`).
        norm_args.push(format!("-L{val}"));
    }
    Some(())
}

fn handle_extern_arg(val: &str, norm_args: &mut Vec<String>) -> Option<()> {
    if let Some((lhs, path_str)) = val.split_once('=') {
        let digest = hash_file(Path::new(path_str)).ok()?;
        norm_args.push(format!("--extern={lhs}={}", digest.to_hex()));
    } else {
        norm_args.push(format!("--extern={val}"));
    }
    Some(())
}

fn normalize_arg_str(val: &str, cwd: &CwdAliases, normalize_cwd: bool) -> String {
    if normalize_cwd {
        cwd.replace_in(val, PLACEHOLDER_CWD)
    } else {
        val.to_owned()
    }
}

fn store_compilation(
    sock_path: &str,
    parsed: &ParsedInvocation,
    stdout: &str,
    stderr: &str,
) -> Option<()> {
    // Verify every expected output file exists and no `.dSYM` bundle was emitted
    // alongside a binary (macOS debug binaries).
    for f in &parsed.expected_files {
        let full = parsed.out_dir.join(f);
        if !full.is_file() {
            return None;
        }
        if parsed.out_dir.join(format!("{f}.dSYM")).exists() {
            return None;
        }
    }

    let dep_info_path = parsed.out_dir.join(&parsed.dep_info_file);
    let dep_text = fs::read_to_string(&dep_info_path).ok()?;
    let dep_paths = parse_dep_info_paths(&dep_text, &parsed.cwd, parsed.out_dir_env.as_deref())?;
    if dep_paths.is_empty() {
        return None;
    }

    let k2 = compute_k2(
        &parsed.k1,
        &dep_paths,
        &parsed.cwd.canon,
        parsed.out_dir_env.as_deref(),
    )?;

    let out_dir_str = parsed.out_dir.to_string_lossy().into_owned();
    let norm_stdout = parsed.cwd.replace_in(
        &stdout.replace(&out_dir_str, PLACEHOLDER_OUT_DIR),
        PLACEHOLDER_CWD,
    );
    let norm_stderr = parsed.cwd.replace_in(
        &stderr.replace(&out_dir_str, PLACEHOLDER_OUT_DIR),
        PLACEHOLDER_CWD,
    );

    let req = Request::Store {
        k1: parsed.k1.clone(),
        k2,
        dep_paths,
        out_dir: out_dir_str,
        cwd: parsed.cwd.canon_str.clone(),
        files: parsed.expected_files.clone(),
        dep_info_file: parsed.dep_info_file.clone(),
        stdout: norm_stdout,
        stderr: norm_stderr,
    };
    let _: StoreResponse = send_rpc(sock_path, &req).ok()?;
    Some(())
}

/// Parse all prerequisite file paths from a rustc `.d` dep-info file, returning
/// canonicalized path descriptors (`cwd:<rel>` or `out_dir:<rel>`). Returns `None`
/// if any read file escapes both `cwd` and `out_dir_env` (soundness fail-safe).
fn parse_dep_info_paths(
    dep_text: &str,
    cwd: &CwdAliases,
    out_dir_env: Option<&Path>,
) -> Option<Vec<String>> {
    let mut paths = BTreeSet::new();
    for line in dep_text.lines() {
        let Some((_, rhs)) = line.split_once(": ") else {
            continue;
        };
        for raw_token in split_makefile_paths(rhs) {
            if raw_token.is_empty() {
                continue;
            }
            let p = Path::new(&raw_token);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.canon.join(p)
            };
            if let Some(od) = out_dir_env {
                if let Ok(rel) = abs.strip_prefix(od) {
                    paths.insert(format!(
                        "out_dir:{}",
                        rel.to_string_lossy().replace('\\', "/")
                    ));
                    continue;
                }
            }
            if let Some(rel) = cwd.strip_prefix_canonical(&abs) {
                paths.insert(format!("cwd:{}", rel.to_string_lossy().replace('\\', "/")));
                continue;
            }
            // Any read file outside cwd and OUT_DIR is unpinned by this wrapper -> skip caching.
            return None;
        }
    }
    Some(paths.into_iter().collect())
}

fn split_makefile_paths(rhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' || next == '\\' {
                    cur.push(next);
                    chars.next();
                    continue;
                }
            }
            cur.push(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn compute_k2(
    k1: &str,
    dep_paths: &[String],
    cwd: &Path,
    out_dir_env: Option<&Path>,
) -> Option<String> {
    let mut hasher = DigestHasher::new();
    hasher.update(b"anneal-rustc-k2-v1\0");
    hasher.update(k1.as_bytes());
    hasher.update(b"\0");
    for desc in dep_paths {
        let full = if let Some(rel) = desc.strip_prefix("cwd:") {
            cwd.join(rel)
        } else {
            let rel = desc.strip_prefix("out_dir:")?;
            out_dir_env?.join(rel)
        };
        let d = hash_file(&full).ok()?;
        hasher.update(desc.as_bytes());
        hasher.update(b"=");
        hasher.update(d.as_bytes());
        hasher.update(b"\0");
    }
    Some(hasher.finalize().to_hex())
}

fn hash_file(path: &Path) -> io::Result<Digest> {
    let mut file = fs::File::open(path)?;
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn collect_dir_hashes(
    base: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, Digest>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p)?;
        if meta.file_type().is_dir() {
            collect_dir_hashes(base, &p, out)?;
        } else if meta.file_type().is_file() {
            let rel = p
                .strip_prefix(base)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, hash_file(&p)?);
        }
    }
    Ok(())
}

fn send_rpc<Resp: for<'de> Deserialize<'de>>(sock_path: &str, req: &Request) -> io::Result<Resp> {
    let mut stream = UnixStream::connect(sock_path)?;
    let mut payload = serde_json::to_vec(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    serde_json::from_str(&line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn rpc_manifest(sock_path: &str, k1: &str) -> io::Result<ManifestResponse> {
    send_rpc(sock_path, &Request::Manifest { k1: k1.to_owned() })
}

fn rpc_fetch(sock_path: &str, k2: &str, out_dir: &str, cwd: &str) -> io::Result<FetchResponse> {
    send_rpc(
        sock_path,
        &Request::Fetch {
            k2: k2.to_owned(),
            out_dir: out_dir.to_owned(),
            cwd: cwd.to_owned(),
        },
    )
}

fn send_skipped(sock_path: &str) -> io::Result<()> {
    let mut stream = UnixStream::connect(sock_path)?;
    let mut payload = serde_json::to_vec(&Request::Skipped)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()
}

/// Environment variables that are ephemeral, launcher-specific, or already
/// captured by `ANNEAL_RUSTC_IDENTITY` / normalized `--extern` inputs, and
/// therefore excluded from `K1` so independent workspaces and sandboxes hit
/// the same cache key.
fn is_ignored_env_var(key: &str) -> bool {
    matches!(
        key,
        // Ephemeral shell / sandbox paths & launcher plumbing.
        "PWD"
            | "OLDPWD"
            | "SHLVL"
            | "_"
            | "HOME"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "PATH"
            // Dynamic loader paths set by Cargo to `<sandbox>/target/.../deps`.
            // Proc-macro / dylib dependencies are content-hashed via `--extern`.
            | "LD_LIBRARY_PATH"
            | "DYLD_LIBRARY_PATH"
            | "DYLD_FALLBACK_LIBRARY_PATH"
            | "DYLD_FRAMEWORK_PATH"
            | "DYLD_FALLBACK_FRAMEWORK_PATH"
            // Toolchain paths (already covered by `ANNEAL_RUSTC_IDENTITY`) and
            // wrapper session plumbing.
            | "RUSTC"
            | "RUSTDOC"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "RUSTC_LINKER"
            | "ANNEAL_RUSTC_CACHE_SOCK"
            | "ANNEAL_RUSTC_SANDBOX_ROOT"
            | "ANNEAL_RUSTC_IDENTITY"
            | "ANNEAL_RUSTC_CACHE_DEBUG"
            | "ANNEAL_RUSTC_CACHE"
            // Cargo jobserver / ephemeral UX & workspace-dir plumbing.
            | "CARGO"
            | "CARGO_HOME"
            | "CARGO_TARGET_DIR"
            | "CARGO_MAKEFLAGS"
            | "MAKEFLAGS"
            | "CARGO_BUILD_JOBS"
            | "CARGO_TERM_COLOR"
            | "CARGO_TERM_VERBOSE"
            | "CARGO_TERM_PROGRESS_WHEN"
            | "CARGO_INCREMENTAL"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_denylist_ignores_ephemeral_vars_and_keeps_custom_rustc_env() {
        assert!(is_ignored_env_var("ANNEAL_RUSTC_CACHE_SOCK"));
        assert!(is_ignored_env_var("CARGO_MAKEFLAGS"));
        assert!(is_ignored_env_var("DYLD_FALLBACK_LIBRARY_PATH"));
        assert!(is_ignored_env_var("LD_LIBRARY_PATH"));
        assert!(is_ignored_env_var("TMPDIR"));

        assert!(!is_ignored_env_var("CUSTOM_BUILD_TAG"));
        assert!(!is_ignored_env_var("GIT_SHA"));
        assert!(!is_ignored_env_var("CARGO_PKG_VERSION"));
        assert!(!is_ignored_env_var("DEP_FOO_ROOT"));
        assert!(!is_ignored_env_var("OUT_DIR"));
    }

    #[test]
    fn parses_makefile_dep_info_with_escaped_spaces() {
        let cwd = CwdAliases {
            canon: PathBuf::from("/work"),
            canon_str: "/work".to_owned(),
            pwd: None,
            pwd_str: None,
            sandbox_root: PathBuf::from("/work"),
            sandbox_root_str: "/work".to_owned(),
        };
        let text = "/work/target/debug/deps/libfoo-123.rlib: /work/vendor/foo/src/lib.rs /work/vendor/foo/src/my\\ file.rs\n\
                    /work/vendor/foo/src/lib.rs:\n";
        let paths = parse_dep_info_paths(text, &cwd, None).unwrap();
        assert_eq!(
            paths,
            vec![
                "cwd:vendor/foo/src/lib.rs".to_owned(),
                "cwd:vendor/foo/src/my file.rs".to_owned(),
            ]
        );
    }

    #[test]
    fn rejects_dep_info_escaping_cwd() {
        let cwd = CwdAliases {
            canon: PathBuf::from("/work"),
            canon_str: "/work".to_owned(),
            pwd: None,
            pwd_str: None,
            sandbox_root: PathBuf::from("/work"),
            sandbox_root_str: "/work".to_owned(),
        };
        let text = "/work/target/debug/deps/libfoo.rlib: /etc/hosts\n";
        assert!(parse_dep_info_paths(text, &cwd, None).is_none());
    }
}
