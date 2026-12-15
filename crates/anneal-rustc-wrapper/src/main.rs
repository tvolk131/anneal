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
//! - Any probe (`-vV`, `--print`), incremental (`-C incremental=...`), stdin,
//!   exotic `--emit`, untracked library search paths, or transport error fails open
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
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use anneal_core::{Digest, DigestHasher};
use serde::{Deserialize, Serialize};

const PROTOCOL_VERSION: &str = "anneal-rustc-cache-v3";
const MACRO_CONTEXT: &str = "ANNEAL_MACRO_CONTEXT";
const VENDOR_MACRO_CONTEXT: &str = "ANNEAL_VENDOR_MACRO_CONTEXT";
const NO_MACROS: &[u8] = b"\n# anneal:no-proc-macro-dependencies\n";
const PLACEHOLDER_CWD: &str = "__ANNEAL_CWD__";
const PLACEHOLDER_OUT_DIR: &str = "__ANNEAL_OUT_DIR__";

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Compile,
    Manifest {
        k1: String,
    },
    Fetch {
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        shared: BTreeMap<String, (String, u32)>,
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
    Skipped {
        artifacts: Vec<PathBuf>,
    },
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

mod test_runner;

fn main() {
    let mut args = env::args().skip(1);
    let Some(rustc) = args.next() else {
        eprintln!("anneal-rustc-wrapper: expected <rustc> [args...]");
        std::process::exit(2);
    };
    match rustc.as_str() {
        "--anneal-capture-test" => test_runner::run(true),
        "--anneal-run-test" => test_runner::run(false),
        _ => {}
    }
    let mut rustc_args: Vec<_> = args.collect();
    let code = env::var_os("ANNEAL_RUSTC_SANDBOX_ROOT")
        .and_then(|_| CwdAliases::detect())
        .and_then(|cwd| {
            let normalize = cwd.normalize_paths();
            if normalize
                && rustc_args
                    .iter()
                    .any(|arg| arg == "--emit" || arg.starts_with("--emit="))
            {
                rustc_args.insert(
                    0,
                    format!(
                        "--remap-path-prefix={}=/anneal-work",
                        cwd.sandbox_root.display()
                    ),
                );
            }
            let dep_info = cargo_dep_info(&rustc_args)?;
            Some(compile(&rustc, &rustc_args, cwd, normalize, &dep_info))
        })
        .unwrap_or_else(|| exec_passthrough(&rustc, &rustc_args));
    std::process::exit(code);
}

fn flag_values<'a>(args: &'a [String], flag: &'a str) -> impl Iterator<Item = &'a str> {
    args.iter().enumerate().filter_map(move |(index, arg)| {
        if arg == flag {
            args.get(index + 1).map(String::as_str)
        } else {
            let value = arg.strip_prefix(flag)?;
            if flag == "-C" {
                Some(value)
            } else {
                value.strip_prefix('=')
            }
        }
    })
}

fn may_supply_macros(spec: &str) -> bool {
    let Some((_, file)) = spec.split_once('=') else {
        return spec != "proc_macro";
    };
    let path = Path::new(file);
    if !matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("rlib" | "rmeta")
    ) {
        return true;
    }
    let Some(stem) = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_prefix("lib"))
    else {
        return true;
    };
    let dep_info = path.with_file_name(format!("{stem}.d"));
    let mut tail = [0; NO_MACROS.len()];
    fs::File::open(dep_info)
        .and_then(|mut file| {
            file.seek(SeekFrom::End(-(NO_MACROS.len() as i64)))?;
            file.read_exact(&mut tail)
        })
        .is_err()
        || tail != NO_MACROS
}

fn cargo_dep_info(args: &[String]) -> Option<PathBuf> {
    if !flag_values(args, "--emit").any(|value| value.split(',').any(|kind| kind == "dep-info")) {
        return None;
    }
    let dir = flag_values(args, "--out-dir").next()?;
    let name = flag_values(args, "--crate-name").next()?;
    let suffix = flag_values(args, "-C")
        .filter_map(|value| value.strip_prefix("extra-filename="))
        .last()
        .unwrap_or_default();
    if name.contains('/') || suffix.contains('/') {
        return None;
    }
    Some(Path::new(dir).join(format!("{name}{suffix}.d")))
}

fn record_macro_dependencies(dep_info: &Path, context_key: Option<&str>) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().append(true).open(dep_info)?;
    let Some(key) = context_key else {
        return file.write_all(NO_MACROS);
    };
    let context = env::var(key)
        .ok()
        .filter(|value| Digest::from_hex(value).is_ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("invalid {key}")))?;
    writeln!(file, "\n# env-dep:{key}={context}")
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
    fn normalize_paths(&self) -> bool {
        (cfg!(target_os = "linux") && self.sandbox_root == Path::new("/work")) || self.vendored()
    }

    fn vendored(&self) -> bool {
        env::var_os("CARGO_MANIFEST_DIR")
            .and_then(|dir| fs::canonicalize(dir).ok())
            .is_some_and(|dir| dir.starts_with(self.sandbox_root.join("vendor")))
    }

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
}

fn cache_invocation(
    rustc_args: &[String],
    cwd: CwdAliases,
    normalize: bool,
    context_key: Option<&str>,
) -> Option<(String, ParsedInvocation)> {
    let sock_path = env::var("ANNEAL_RUSTC_CACHE_SOCK")
        .ok()
        .filter(|s| !s.is_empty())?;
    let rustc_identity = env::var("ANNEAL_RUSTC_IDENTITY")
        .ok()
        .filter(|s| !s.is_empty())?;

    if context_key.is_none() {
        let parsed = parse_invocation(rustc_args, &rustc_identity, cwd, normalize)?;
        return Some((sock_path, parsed));
    }

    // A consumer can invoke arbitrary proc macros, including re-exports.
    // Only opted-in dependency libraries get this additional cache path.
    // Build scripts still run, and workspace and test units always bypass it.
    if context_key != Some(VENDOR_MACRO_CONTEXT)
        || env::var("ANNEAL_TEST_VENDOR_LIBS").as_deref() != Ok("1")
        || env::var("ANNEAL_INCREMENTAL_TEST").as_deref() != Ok("1")
        || env::var_os("ANNEAL_VENDOR_MACRO_INPUTS").is_none()
        || !vendor_library(rustc_args)
    {
        return None;
    }
    let context = Digest::from_hex(&env::var(VENDOR_MACRO_CONTEXT).ok()?).ok()?;
    // No path normalization here. Macro output can embed absolute paths.
    let mut parsed = parse_invocation(rustc_args, &rustc_identity, cwd, false)?;
    let mut key = DigestHasher::new();
    key.update(parsed.k1.as_bytes());
    key.update(context.as_bytes());
    key.update(parsed.cwd.canon.as_os_str().as_encoded_bytes());
    key.update(&[0]);
    key.update(parsed.out_dir.as_os_str().as_encoded_bytes());
    parsed.k1 = format!("vendor-test:{}", key.finalize().to_hex());
    Some((sock_path, parsed))
}

fn vendor_library(args: &[String]) -> bool {
    !args.iter().any(|arg| arg == "--test")
        && matches!(
            flag_values(args, "--crate-type")
                .collect::<Vec<_>>()
                .as_slice(),
            ["lib" | "rlib"]
        )
}

fn compile(
    rustc: &str,
    rustc_args: &[String],
    cwd: CwdAliases,
    normalize: bool,
    dep_info: &Path,
) -> i32 {
    let context_key = flag_values(rustc_args, "--extern")
        .any(may_supply_macros)
        .then(|| {
            if env::var_os(VENDOR_MACRO_CONTEXT).is_some()
                && env::var_os("CARGO_PRIMARY_PACKAGE").is_none()
                && cwd.vendored()
            {
                VENDOR_MACRO_CONTEXT
            } else {
                MACRO_CONTEXT
            }
        });
    let cache = cache_invocation(rustc_args, cwd, normalize, context_key);
    // Keep a miss socket alive through compilation AND publication. It is
    // close-on-exec, so even an interrupted wrapper releases its claim.
    let _claim = match cache
        .as_ref()
        .and_then(|(socket, parsed)| fetch_compilation(socket, parsed))
    {
        Some(Lookup::Hit(hit)) => {
            let _ = io::stdout().write_all(hit.stdout.as_bytes());
            let _ = io::stderr().write_all(hit.stderr.as_bytes());
            return 0;
        }
        Some(Lookup::Miss(connection)) => Some(connection),
        None => None,
    };
    // Only a real compilation consumes a slot. Wait for cache lookups and
    // producer claims first so another producer can always finish.
    let permit = if let Ok(path) = env::var("ANNEAL_RUSTC_SLOT_SOCK") {
        match send_rpc::<StoreResponse>(&path, &Request::Compile) {
            Ok((reply, socket)) if reply.ok => Some(socket),
            _ => {
                eprintln!("anneal-rustc-wrapper: could not acquire a compiler permit");
                return 1;
            }
        }
    } else {
        None
    };
    let output = match Command::new(rustc)
        .env_remove("ANNEAL_RUSTC_SLOT_SOCK")
        .args(rustc_args)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("anneal-rustc-wrapper: failed to run `{rustc}`: {error}");
            return 1;
        }
    };
    drop(permit);
    if output.status.success() {
        if let Err(error) = record_macro_dependencies(dep_info, context_key) {
            eprintln!(
                "anneal-rustc-wrapper: cannot record macro dependencies in {}: {error}",
                dep_info.display()
            );
            return 1;
        }
    }
    if cache.is_none() {
        if let Ok(socket) = env::var("ANNEAL_RUSTC_CACHE_SOCK") {
            let artifacts = if output.status.success() && context_key.is_some() {
                library_outputs(rustc_args, dep_info)
            } else {
                Vec::new()
            };
            // Wait until the parent has queued the paths before Cargo exits.
            let _ = send_rpc::<StoreResponse>(&socket, &Request::Skipped { artifacts });
        }
    }
    let _ = io::stdout().write_all(&output.stdout);
    let _ = io::stderr().write_all(&output.stderr);
    if !output.status.success() {
        return output.status.code().unwrap_or(1);
    }
    if let Some((socket, parsed)) = cache {
        let _ = store_compilation(
            &socket,
            &parsed,
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        );
    }
    0
}

enum Lookup {
    Hit(FetchResponse),
    Miss(UnixStream),
}

fn fetch_compilation(sock_path: &str, parsed: &ParsedInvocation) -> Option<Lookup> {
    let (manifest, connection) = rpc_manifest(sock_path, &parsed.k1).ok()?;
    if !manifest.ok || manifest.dep_paths.is_empty() {
        return Some(Lookup::Miss(connection));
    }
    drop(connection);
    // A shared K1 only supplies paths. Every waiter hashes its own files
    // and environment before it can reuse a peer's K2 result.
    let key = compute_k2(
        &parsed.k1,
        &manifest.dep_paths,
        &parsed.cwd.canon,
        parsed.out_dir_env.as_deref(),
    )?;
    let (hit, connection) = rpc_fetch(
        sock_path,
        &key,
        &parsed.out_dir.to_string_lossy(),
        &parsed.cwd.canon_str,
        &parsed.expected_files,
    )
    .ok()?;
    Some(if hit.ok {
        Lookup::Hit(hit)
    } else {
        Lookup::Miss(connection)
    })
}

fn parse_invocation(
    args: &[String],
    rustc_identity: &str,
    cwd: CwdAliases,
    normalize_cwd_paths: bool,
) -> Option<ParsedInvocation> {
    // In the selected-test profile Cargo still builds registry dependencies
    // without incremental state. handle_codegen_arg rejects every invocation
    // that actually has an incremental directory.
    if env::var("CARGO_INCREMENTAL").ok().as_deref() == Some("1")
        && env::var("ANNEAL_INCREMENTAL_TEST").ok().as_deref() != Some("1")
    {
        return None;
    }

    let out_dir_env = env::var_os("OUT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let fixed_guest_root = cfg!(target_os = "linux") && cwd.sandbox_root == Path::new("/work");

    let mut crate_name: Option<String> = None;
    let mut extra_filename = String::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut emit_kinds: BTreeSet<String> = BTreeSet::new();
    let mut is_test = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut source_files: Vec<(String, Digest)> = Vec::new();
    let mut norm_args: Vec<String> = Vec::new();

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
                norm_args.push(format!(
                    "--remap-path-prefix={}",
                    normalize_arg_str(val, &cwd, normalize_cwd_paths)
                ));
                i += 1;
            }
            s if s.starts_with("--remap-path-prefix=") => {
                let val = s.strip_prefix("--remap-path-prefix=")?;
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
    hasher.update(
        cwd.canon
            .strip_prefix(&cwd.sandbox_root)
            .ok()?
            .as_os_str()
            .as_encoded_bytes(),
    );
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
    let (kind, path) = match val.split_once('=') {
        Some((kind @ ("dependency" | "native" | "framework" | "crate" | "all"), path)) => {
            (kind, path)
        }
        _ => ("all", val),
    };
    let dir = Path::new(path);
    if kind != "dependency" && (!dir.is_absolute() || cwd.in_sandbox(dir)) {
        return None;
    }
    norm_args.push(format!("-L{}", normalize_arg_str(val, cwd, normalize_cwd)));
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
    let _: (StoreResponse, _) = send_rpc(sock_path, &req).ok()?;
    Some(())
}

/// Parse all prerequisite file paths from a rustc `.d` dep-info file, returning
/// canonicalized paths and compiler-observed `env:<name>` dependencies. Returns `None`
/// if any read file escapes both `cwd` and `out_dir_env` (soundness fail-safe).
fn parse_dep_info_paths(
    dep_text: &str,
    cwd: &CwdAliases,
    out_dir_env: Option<&Path>,
) -> Option<Vec<String>> {
    let mut paths = BTreeSet::new();
    for line in dep_text.lines() {
        if let Some(dependency) = line.strip_prefix("# env-dep:") {
            let name = dependency.split('=').next()?;
            if name.is_empty() || name.contains(['\\', '\0']) {
                return None;
            }
            paths.insert(format!("env:{name}"));
            continue;
        }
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
    hasher.update(b"anneal-rustc-k2-v2\0");
    hasher.update(k1.as_bytes());
    hasher.update(b"\0");
    for desc in dep_paths {
        hasher.update(desc.as_bytes());
        hasher.update(b"=");
        if let Some(name) = desc.strip_prefix("env:") {
            if name.is_empty() || name.contains(['=', '\0']) {
                return None;
            }
            if let Some(value) = env::var_os(name) {
                hasher.update(Digest::of(value.as_encoded_bytes()).as_bytes());
            } else {
                hasher.update(b"unset");
            }
            hasher.update(b"\0");
            continue;
        }
        let full = if let Some(rel) = desc.strip_prefix("cwd:") {
            cwd.join(rel)
        } else {
            let rel = desc.strip_prefix("out_dir:")?;
            out_dir_env?.join(rel)
        };
        let d = hash_file(&full).ok()?;
        hasher.update(d.as_bytes());
        hasher.update(b"\0");
    }
    let hex = hasher.finalize().to_hex();
    Some(if k1.starts_with("vendor-test:") {
        format!("vendor-test:{hex}")
    } else {
        hex
    })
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

fn send_rpc<Resp: for<'de> Deserialize<'de>>(
    sock_path: &str,
    req: &Request,
) -> io::Result<(Resp, UnixStream)> {
    let mut stream = UnixStream::connect(sock_path)?;
    let mut payload = serde_json::to_vec(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let response = serde_json::from_str(&line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok((response, reader.into_inner()))
}

fn rpc_manifest(sock_path: &str, k1: &str) -> io::Result<(ManifestResponse, UnixStream)> {
    send_rpc(sock_path, &Request::Manifest { k1: k1.to_owned() })
}

fn rpc_fetch(
    sock_path: &str,
    k2: &str,
    out_dir: &str,
    cwd: &str,
    expected_files: &[String],
) -> io::Result<(FetchResponse, UnixStream)> {
    // Cargo can ask for a previously restored output twice because the
    // shared inode retains its original mtime. Only the guest can see
    // whether its private overlay still contains the expected bytes.
    let mut shared = BTreeMap::new();
    if cfg!(target_os = "linux") && env::var("ANNEAL_SHARED_TEST_ARTIFACTS").as_deref() == Ok("1") {
        for name in expected_files {
            let path = Path::new("/.anneal-test-deps").join(name);
            use std::os::unix::fs::PermissionsExt;
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if meta.is_file() {
                if let Ok(digest) = hash_file(&path) {
                    shared.insert(
                        name.clone(),
                        (digest.to_hex(), meta.permissions().mode() & 0o7777),
                    );
                }
            }
        }
    }
    send_rpc(
        sock_path,
        &Request::Fetch {
            shared,
            k2: k2.to_owned(),
            out_dir: out_dir.to_owned(),
            cwd: cwd.to_owned(),
        },
    )
}

/// Only report standard library outputs for the invocation that just ran.
/// The parent independently checks target ownership and path shape.
fn library_outputs(args: &[String], dep_info: &Path) -> Vec<PathBuf> {
    if !flag_values(args, "--crate-type").any(|kind| matches!(kind, "lib" | "rlib")) {
        return Vec::new();
    }
    let Some(stem) = dep_info.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    flag_values(args, "--emit")
        .flat_map(|kinds| kinds.split(','))
        .filter_map(|kind| match kind {
            "link" => Some("rlib"),
            "metadata" => Some("rmeta"),
            _ => None,
        })
        .map(|ext| dep_info.with_file_name(format!("lib{stem}.{ext}")))
        .collect()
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
            | "ANNEAL_RUSTC_SLOT_SOCK"
            | "ANNEAL_RUSTC_SANDBOX_ROOT"
            | "ANNEAL_RUSTC_IDENTITY"
            | MACRO_CONTEXT
            | VENDOR_MACRO_CONTEXT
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
    fn cache_only_single_library_vendor_units() {
        for (args, allowed) in [
            ("--crate-type lib", true),
            ("--crate-type=rlib", true),
            ("--crate-type lib --test", false),
            ("--crate-type bin", false),
            ("--crate-type proc-macro", false),
            ("--crate-type lib,cdylib", false),
            ("--crate-type lib --crate-type dylib", false),
            ("", false),
        ] {
            assert_eq!(
                vendor_library(
                    &args
                        .split_whitespace()
                        .map(String::from)
                        .collect::<Vec<_>>()
                ),
                allowed,
                "{args}"
            );
        }
    }

    #[test]
    fn cargo_macro_flags_support_joined_and_split_values() {
        for flags in [
            "--crate-name app --out-dir deps --emit dep-info,link -C extra-filename=-hash --extern alias=libreader.so",
            "--crate-name=app --out-dir=deps --emit=dep-info,metadata -Cextra-filename=-hash --extern=alias=libreader.dylib",
        ] {
            let args: Vec<_> = flags.split_whitespace().map(str::to_owned).collect();
            assert_eq!(cargo_dep_info(&args), Some(PathBuf::from("deps/app-hash.d")));
            assert!(flag_values(&args, "--extern").any(may_supply_macros));
        }
        assert!(!may_supply_macros("proc_macro"));
        assert!(may_supply_macros("unknown"));
        assert!(may_supply_macros("facade=missing/libfacade.rmeta"));
        assert!(may_supply_macros("facade=missing/libfacade.rlib"));
    }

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
                    /work/vendor/foo/src/lib.rs:\n\
                    # env-dep:CARGO_MANIFEST_DIR=/work/vendor/foo\n\
                    # env-dep:OPTIONAL\n\
                    # env-dep:VALUE=hello: world=1\n";
        let paths = parse_dep_info_paths(text, &cwd, None).unwrap();
        assert_eq!(
            paths,
            vec![
                "cwd:vendor/foo/src/lib.rs".to_owned(),
                "cwd:vendor/foo/src/my file.rs".to_owned(),
                "env:CARGO_MANIFEST_DIR".to_owned(),
                "env:OPTIONAL".to_owned(),
                "env:VALUE".to_owned(),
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
