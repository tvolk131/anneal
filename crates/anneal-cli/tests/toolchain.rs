//! Dedicated tests for `anneal toolchain` discovery, planning, non-destructive
//! opt-in pinning, checksum enforcement, and trusted local provisioning.
//!
//! Uses `#[path = "../src/toolchain_cmd.rs"]` to exercise the full `Args` CLI
//! grammar and module behavior directly alongside end-to-end `CARGO_BIN_EXE_anneal`
//! offline verification.

#[allow(dead_code)] // The production dispatcher also serves init and CLI formatting.
#[path = "../src/toolchain_cmd.rs"]
mod toolchain_cmd;

mod common;

use common::write_file;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anneal_core::Digest;
use clap::{CommandFactory, Parser, Subcommand};
use serde_json::Value;

/// Serialize tests that temporarily modify process environment variables.
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Parser)]
struct TestCli {
    #[command(subcommand)]
    command: TestCommand,
}

#[derive(Subcommand)]
enum TestCommand {
    Toolchain(toolchain_cmd::Args),
}

fn parse_toolchain(args: &[&str]) -> Result<toolchain_cmd::Args, clap::Error> {
    let mut argv = vec!["anneal", "toolchain"];
    argv.extend_from_slice(args);
    let parsed = TestCli::try_parse_from(argv)?;
    let TestCommand::Toolchain(tc_args) = parsed.command;
    Ok(tc_args)
}

fn run_ok(root: &Path, args: &[&str]) -> String {
    let parsed = parse_toolchain(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"));
    let (code, out) = toolchain_cmd::render_run(root, &parsed)
        .unwrap_or_else(|e| panic!("run {args:?} failed: {e}"));
    assert_eq!(code, 0, "expected exit 0 for {args:?}, output:\n{out}");
    out
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let out = run_ok(root, args);
    let val: Value =
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{out}"));
    assert_eq!(val["version"], 1, "{val}");
    assert_eq!(val["ok"], true, "{val}");
    val
}

fn run_err(root: &Path, args: &[&str]) -> String {
    let parsed = parse_toolchain(args).unwrap_or_else(|e| panic!("parse {args:?}: {e}"));
    toolchain_cmd::render_run(root, &parsed).expect_err(&format!("expected {args:?} to fail"))
}

/// Restores environment variables on drop so tests stay isolated.
struct EnvGuard {
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn new(keys: &[&str]) -> Self {
        let saved = keys
            .iter()
            .map(|k| ((*k).to_owned(), std::env::var(k).ok()))
            .collect();
        Self { saved }
    }

    fn set(&self, key: &str, val: &str) {
        std::env::set_var(key, val);
    }

    fn remove(&self, key: &str) {
        std::env::remove_var(key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

struct MockDistServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    requested_paths: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockDistServer {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let requested_paths = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_bg = Arc::clone(&hits);
        let paths_bg = Arc::clone(&requested_paths);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).is_err() {
                            continue;
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                        hits_bg.fetch_add(1, Ordering::Relaxed);
                        paths_bg.lock().unwrap().push(path.clone());

                        // Drain headers
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).unwrap_or(0) == 0
                                || h == "\r\n"
                                || h == "\n"
                            {
                                break;
                            }
                        }

                        if let Some(body) = files.get(&path) {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        } else {
                            let body = b"not found";
                            let header = format!(
                                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            hits,
            requested_paths,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }

    fn paths(&self) -> Vec<String> {
        self.requested_paths.lock().unwrap().clone()
    }
}

impl Drop for MockDistServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn current_host_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn make_fake_node_archive(ver: &str, plat: &str) -> Option<(String, Vec<u8>, String)> {
    let (suffix, ext) = match plat {
        "macos-aarch64" => ("darwin-arm64", "tar.gz"),
        "macos-x86_64" => ("darwin-x64", "tar.gz"),
        "linux-x86_64" => ("linux-x64", "tar.gz"),
        "linux-aarch64" => ("linux-arm64", "tar.gz"),
        _ => return None,
    };
    let tmp = tempfile::tempdir().unwrap();
    let prefix = format!("node-v{ver}-{suffix}");
    let bin_dir = tmp.path().join(&prefix).join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    for tool in ["node", "npm", "npx"] {
        let p = bin_dir.join(tool);
        fs::write(&p, format!("#!/bin/sh\necho fake-{tool}-{ver}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let archive_name = format!("{prefix}.{ext}");
    let archive_path = tmp.path().join(&archive_name);
    assert!(Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .args(["-C"])
        .arg(tmp.path())
        .arg(&prefix)
        .status()
        .unwrap()
        .success());
    let bytes = fs::read(&archive_path).unwrap();
    let hex = Digest::of(&bytes).to_hex();
    Some((archive_name, bytes, hex))
}

fn make_fake_uv_archive(plat: &str) -> Option<(String, Vec<u8>, String)> {
    let triple = match plat {
        "macos-aarch64" => "aarch64-apple-darwin",
        "macos-x86_64" => "x86_64-apple-darwin",
        "linux-x86_64" => "x86_64-unknown-linux-gnu",
        "linux-aarch64" => "aarch64-unknown-linux-gnu",
        _ => return None,
    };
    let tmp = tempfile::tempdir().unwrap();
    let prefix = format!("uv-{triple}");
    let dir = tmp.path().join(&prefix);
    fs::create_dir_all(&dir).unwrap();
    for tool in ["uv", "uvx"] {
        let p = dir.join(tool);
        fs::write(&p, format!("#!/bin/sh\necho fake-{tool}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let archive_name = format!("{prefix}.tar.gz");
    let archive_path = tmp.path().join(&archive_name);
    assert!(Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .args(["-C"])
        .arg(tmp.path())
        .arg(&prefix)
        .status()
        .unwrap()
        .success());
    let bytes = fs::read(&archive_path).unwrap();
    let hex = Digest::of(&bytes).to_hex();
    Some((archive_name, bytes, hex))
}

#[test]
fn cli_grammar_help_and_flag_conflicts_are_consistent() {
    use toolchain_cmd::ToolchainCommand;
    let status = parse_toolchain(&["status", "--json"]).unwrap();
    assert!(matches!(
        status.command,
        ToolchainCommand::Status { json: true, .. }
    ));

    let sync_default = parse_toolchain(&["sync"]).unwrap();
    assert!(matches!(
        sync_default.command,
        ToolchainCommand::Sync { json: false, .. }
    ));

    let sync_apply = parse_toolchain(&[
        "sync",
        "--apply",
        "--update",
        "--ignore-nix",
        "--provision",
        "--platforms",
        "macos-aarch64,linux-x86_64",
        "--only",
        "rust,node",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        sync_apply.command,
        ToolchainCommand::Sync { json: true, .. }
    ));

    // Conflicts & requirements
    assert!(parse_toolchain(&["sync", "--apply", "--dry-run"]).is_err());
    assert!(parse_toolchain(&["sync", "--provision"]).is_err());
    assert!(parse_toolchain(&["provision", "--apply", "--dry-run"]).is_err());

    let add_dry = parse_toolchain(&["add", "node", "22.14.0", "--dry-run", "--json"]).unwrap();
    assert!(matches!(
        add_dry.command,
        ToolchainCommand::Add { json: true, .. }
    ));
    let pin_dry = parse_toolchain(&[
        "pin",
        "mytool",
        "https://example.invalid/t.tar.gz",
        "--dry-run",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        pin_dry.command,
        ToolchainCommand::Pin { json: true, .. }
    ));

    // Help docs surface the dry-run planning workflow and docs/toolchains.md.
    let mut cmd = TestCli::command();
    let tc_cmd = cmd.find_subcommand_mut("toolchain").unwrap();
    let help = tc_cmd.render_long_help().to_string();
    assert!(help.contains("anneal toolchain status"), "{help}");
    assert!(help.contains("anneal toolchain sync"), "{help}");
    assert!(help.contains("anneal toolchain provision"), "{help}");
    assert!(help.contains("docs/toolchains.md"), "{help}");

    // Compile-time check that toolchain_cmd::run accepts owned and borrowed Args.
    let _owned = |r: &Path, a: toolchain_cmd::Args| toolchain_cmd::run(r, a);
    let _borrowed = |r: &Path, a: &toolchain_cmd::Args| toolchain_cmd::run(r, a);
}

#[test]
fn status_and_sync_discover_polyglot_repo_read_only_without_network_or_writes() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&["ANNEAL_TOOLCHAIN_MANIFEST", "ANNEAL_HOST_TOOLCHAINS"]);
    env.remove("ANNEAL_TOOLCHAIN_MANIFEST");
    env.remove("ANNEAL_HOST_TOOLCHAINS");

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Polyglot unconfigured repository with exact pins, floating pins, manual toolchains,
    // a nested anneal workspace (must be skipped), and a symlinked directory (must be skipped).
    write_file(
        root,
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.85.0\"\n",
    );

    write_file(
        root,
        "web/package.json",
        r#"{"name":"web","packageManager":"pnpm@10.6.0+sha512.abcdef"}"#,
    );
    write_file(root, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    write_file(root, ".node-version", "v22.14.0\n");

    write_file(
        root,
        "api/pyproject.toml",
        "[project]\nname = \"api\"\nrequires-python = \">=3.12\"\n\n[tool.uv]\nrequired-version = \"==0.6.6\"\n",
    );
    write_file(root, "api/uv.lock", "version = 1\n");

    write_file(
        root,
        "tools/go.mod",
        "module example.com/tools\n\ngo 1.24.0\ntoolchain go1.24.1\n",
    );
    write_file(root, "cfg/settings.ncl", "{ ok = true }\n");

    // Nested Anneal workspace must be ignored!
    write_file(root, "nested/anneal.toml", "[toolchains]\n");
    write_file(root, "nested/mise.toml", "[tools]\nnickel = \"1.99.0\"\n");

    // Symlinked directory outside workspace must never be followed!
    let outside = tempfile::tempdir().unwrap();
    write_file(
        outside.path(),
        "mise.toml",
        "[tools]\nnickel = \"1.88.0\"\n",
    );
    symlink(outside.path(), root.join("linked_dir")).unwrap();

    // 1. `toolchain status --json`
    let status = run_json(root, &["status", "--json"]);
    assert_eq!(status["command"], "toolchain status");
    assert_eq!(status["configured"], false);
    assert_eq!(status["providers"]["nix_manifest_set"], false);
    assert_eq!(status["providers"]["anneal_toml_exists"], false);
    assert_eq!(status["providers"]["explicit_host_opt_in"], false);

    let toolchains = status["toolchains"].as_array().unwrap();
    let names: Vec<&str> = toolchains
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["go", "nickel", "node", "pnpm", "python", "rust", "uv"],
        "{status}"
    );

    // Go prefers `toolchain go1.24.1` over `go 1.24.0`.
    let go = toolchains.iter().find(|t| t["name"] == "go").unwrap();
    assert_eq!(go["version_hints"][0]["exact_version"], "1.24.1");

    // Nickel has NO hint because nested workspace & symlinked dir were ignored!
    let nickel = toolchains.iter().find(|t| t["name"] == "nickel").unwrap();
    assert!(
        nickel.get("version_hints").is_none(),
        "nested/symlinked nickel hints leaked: {nickel}"
    );

    // pnpm_workspace honesty note is surfaced.
    let notes = status["notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap().contains("pnpm_workspace")),
        "{notes:?}"
    );

    // 2. `toolchain sync --json` (planning default — zero network, zero file writes!)
    let plan = run_json(root, &["sync", "--json"]);
    assert_eq!(plan["command"], "toolchain sync");
    assert_eq!(plan["mode"], "plan");
    assert_eq!(plan["applied"], false);
    assert!(
        !root.join("anneal.toml").exists(),
        "sync planning must not create anneal.toml"
    );
    assert!(
        !root.join(".anneal").exists(),
        "sync planning must not create .anneal/"
    );

    let planned: Vec<(&str, &str)> = plan["plan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap(), p["version"].as_str().unwrap()))
        .collect();
    assert_eq!(
        planned,
        vec![
            ("go", "1.24.1"),
            ("node", "22.14.0"),
            ("pnpm", "10.6.0"),
            ("rust", "1.85.0"),
            ("uv", "0.6.6"),
        ],
        "{plan}"
    );

    let manual: Vec<(&str, &str)> = plan["manual"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap(), m["code"].as_str().unwrap()))
        .collect();
    assert_eq!(
        manual,
        vec![
            ("nickel", "missing_version_hint"),
            ("python", "no_builtin_preset"),
        ],
        "{plan}"
    );

    // Human output also reminds the user of `--apply`.
    let human = run_ok(root, &["sync"]);
    assert!(human.contains("dry-run plan"), "{human}");
    assert!(human.contains("anneal toolchain sync --apply"), "{human}");
}

#[test]
fn sync_rejects_floating_and_conflicting_pins_and_discovers_build_toolchains() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&["ANNEAL_TOOLCHAIN_MANIFEST", "ANNEAL_HOST_TOOLCHAINS"]);
    env.remove("ANNEAL_TOOLCHAIN_MANIFEST");
    env.remove("ANNEAL_HOST_TOOLCHAINS");

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Floating Rust channel (`stable`), conflicting Node versions (20.19.0 vs 22.14.0),
    // floating uv constraint (`>=0.6`), and BUILD target declaring custom `protoc`.
    write_file(
        root,
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"stable\"\n",
    );
    write_file(root, ".node-version", "20.19.0\n");
    write_file(
        root,
        "mise.toml",
        "[tools]\nnode = \"22.14.0\"\nnickel = \"1.11.0\"\n",
    );
    write_file(
        root,
        "pyproject.toml",
        "[tool.uv]\nrequired-version = \">=0.6\"\n",
    );
    write_file(
        root,
        "BUILD.anneal",
        r#"
cargo_workspace(name = "ws", clippy = True, rustfmt = True, test_toolchains = ["git"])
genrule(
    name = "gen_proto",
    toolchains = ["protoc"],
    outs = ["out.txt"],
    cmd = "protoc --version > $(OUTS)",
    deterministic = True,
)
"#,
    );

    let plan = run_json(root, &["sync", "--json"]);
    assert_eq!(plan["plan"].as_array().unwrap().len(), 1, "{plan}");
    assert_eq!(plan["plan"][0]["name"], "nickel");
    assert_eq!(plan["plan"][0]["version"], "1.11.0");

    let manual: HashMap<&str, &str> = plan["manual"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["name"].as_str().unwrap(), m["code"].as_str().unwrap()))
        .collect();
    assert_eq!(manual.get("rust"), Some(&"floating_version"), "{plan}");
    assert_eq!(manual.get("node"), Some(&"conflicting_versions"), "{plan}");
    assert_eq!(manual.get("uv"), Some(&"floating_version"), "{plan}");
    assert_eq!(manual.get("protoc"), Some(&"no_builtin_preset"), "{plan}");

    for name in ["clippy", "rustfmt", "git"] {
        assert_eq!(manual.get(name), Some(&"no_builtin_preset"), "{plan}");
    }

    // `--only` rejects undiscovered names explicitly.
    let err = run_err(root, &["sync", "--only", "nonexistent"]);
    assert!(err.contains("not discovered"), "{err}");
}

#[test]
fn nix_manifest_tier_takes_precedence_and_ignore_nix_opt_in_plans_toml_pins() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&["ANNEAL_TOOLCHAIN_MANIFEST", "ANNEAL_HOST_TOOLCHAINS"]);
    env.remove("ANNEAL_HOST_TOOLCHAINS");

    let ws = common::workspace(&[
        (".node-version", "22.14.0\n"),
        ("package.json", r#"{"name":"app"}"#),
        ("package-lock.json", r#"{"lockfileVersion":3}"#),
    ]);
    let root = ws.path();

    let manifest_path = ws.path().join("nix-manifest.json");
    fs::write(
        &manifest_path,
        r#"{
  "version": 1,
  "toolchains": {
    "node": {
      "tools": {
        "node": "/nix/store/fake-node/bin/node",
        "npm": "/nix/store/fake-node/bin/npm"
      },
      "read_only_roots": ["/nix/store/fake-node"]
    }
  }
}"#,
    )
    .unwrap();
    env.set("ANNEAL_TOOLCHAIN_MANIFEST", manifest_path.to_str().unwrap());

    // Default sync skips `node` because Nix satisfies it.
    let default_plan = run_json(root, &["sync", "--json"]);
    assert!(default_plan["plan"].as_array().unwrap().is_empty());
    assert_eq!(default_plan["skipped"][0]["name"], "node");
    assert_eq!(default_plan["skipped"][0]["tier"], "nix");

    // Passing `--ignore-nix` plans pinning `node` into anneal.toml for non-Nix checkouts.
    let ignore_plan = run_json(root, &["sync", "--ignore-nix", "--json"]);
    assert_eq!(ignore_plan["plan"][0]["name"], "node");
    assert_eq!(ignore_plan["plan"][0]["version"], "22.14.0");
}

#[test]
fn sync_apply_is_non_destructive_enforces_checksums_and_refuses_symlinks() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&[
        "ANNEAL_TOOLCHAIN_MANIFEST",
        "ANNEAL_HOST_TOOLCHAINS",
        "ANNEAL_NODE_DIST_BASE",
        "ANNEAL_UV_DIST_BASE",
    ]);
    env.remove("ANNEAL_TOOLCHAIN_MANIFEST");
    env.remove("ANNEAL_HOST_TOOLCHAINS");

    let plat = current_host_platform();
    let Some((node_archive, node_bytes, node_hex)) = make_fake_node_archive("22.14.0", &plat)
    else {
        return;
    };
    let Some((uv_archive, uv_bytes, uv_hex)) = make_fake_uv_archive(&plat) else {
        return;
    };

    let shasums = format!("{node_hex}  {node_archive}\n").into_bytes();
    let uv_sha_sidecar = format!("{uv_hex}  {uv_archive}\n").into_bytes();

    let server = MockDistServer::start(HashMap::from([
        ("/v22.14.0/SHASUMS256.txt".to_owned(), shasums),
        (format!("/v22.14.0/{node_archive}"), node_bytes.clone()),
        (format!("/{uv_archive}.sha256"), uv_sha_sidecar),
        (format!("/{uv_archive}"), uv_bytes.clone()),
    ]));
    env.set("ANNEAL_NODE_DIST_BASE", &server.base_url);
    env.set("ANNEAL_UV_DIST_BASE", &server.base_url);

    // 1. Refuses symlinked anneal.toml BEFORE making any network request.
    let sym_ws = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    symlink(outside.path(), sym_ws.path().join("anneal.toml")).unwrap();
    write_file(sym_ws.path(), ".node-version", "22.14.0\n");

    let err = run_err(sym_ws.path(), &["sync", "--apply", "--platforms", &plat]);
    assert!(err.contains("symlink"), "{err}");
    assert_eq!(server.hits(), 0, "must fail before hitting network");
    assert!(fs::read(outside.path()).unwrap().is_empty());

    // 2. Non-destructive apply preserves existing sections and existing pins.
    let ws = common::workspace(&[
        (
            "anneal.toml",
            r#"[settings]
profile = "laptop"

[toolchains.custom]
root = "/opt/custom"
tools = { custom = "bin/custom" }
"#,
        ),
        (".node-version", "22.14.0\n"),
        (
            "pyproject.toml",
            "[tool.uv]\nrequired-version = \"==0.6.6\"\n",
        ),
    ]);
    let root = ws.path();

    let applied = run_json(root, &["sync", "--apply", "--platforms", &plat, "--json"]);
    assert_eq!(applied["mode"], "apply");
    assert_eq!(applied["applied"], true);
    let pinned_names: Vec<&str> = applied["pinned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(pinned_names, vec!["node", "uv"], "{applied}");

    let written = fs::read_to_string(root.join("anneal.toml")).unwrap();
    assert!(written.contains("profile = \"laptop\""), "{written}");
    assert!(written.contains("[toolchains.custom]"), "{written}");
    assert!(written.contains("[toolchains.node]"), "{written}");
    assert!(written.contains("[toolchains.uv]"), "{written}");
    assert!(written.contains(&node_hex), "{written}");
    assert!(written.contains(&uv_hex), "{written}");

    // Sync apply ONLY downloaded checksum manifests, never the full archives!
    let paths = server.paths();
    assert!(
        !paths.iter().any(|p| p.ends_with(".tar.gz")),
        "sync --apply without --provision must only fetch checksum manifests: {paths:?}"
    );

    // 3. Re-running `sync --apply` without `--update` preserves existing pins with zero network hits.
    let hits_before = server.hits();
    let rerun = run_json(root, &["sync", "--apply", "--platforms", &plat, "--json"]);
    assert!(rerun["pinned"].as_array().unwrap().is_empty(), "{rerun}");
    assert_eq!(
        server.hits(),
        hits_before,
        "re-run must be a zero-network no-op"
    );

    // 4. Missing checksum sidecar fails loudly and refuses speculative binary download!
    let bad_server = MockDistServer::start(HashMap::from([(format!("/{uv_archive}"), uv_bytes)]));
    env.set("ANNEAL_UV_DIST_BASE", &bad_server.base_url);
    let err = run_err(
        root,
        &[
            "sync",
            "--apply",
            "--update",
            "--only",
            "uv",
            "--platforms",
            &plat,
        ],
    );
    assert!(
        err.contains("refusing unverified archive download"),
        "{err}"
    );
    assert!(
        !bad_server.paths().iter().any(|p| p.ends_with(".tar.gz")),
        "must never fall back to downloading unverified archive: {:?}",
        bad_server.paths()
    );
}

#[test]
fn sync_apply_provision_and_offline_build_preserve_pinned_identity_without_host_fallback() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&[
        "ANNEAL_TOOLCHAIN_MANIFEST",
        "ANNEAL_HOST_TOOLCHAINS",
        "ANNEAL_NODE_DIST_BASE",
        "ANNEAL_TOOLCHAIN_CACHE",
    ]);
    env.remove("ANNEAL_TOOLCHAIN_MANIFEST");
    env.remove("ANNEAL_HOST_TOOLCHAINS");

    let plat = current_host_platform();
    let Some((node_archive, node_bytes, node_hex)) = make_fake_node_archive("22.14.0", &plat)
    else {
        return;
    };
    let shasums = format!("{node_hex}  {node_archive}\n").into_bytes();

    let server = MockDistServer::start(HashMap::from([
        ("/v22.14.0/SHASUMS256.txt".to_owned(), shasums),
        (format!("/v22.14.0/{node_archive}"), node_bytes),
    ]));
    let tc_cache = tempfile::tempdir().unwrap();
    env.set("ANNEAL_NODE_DIST_BASE", &server.base_url);
    env.set("ANNEAL_TOOLCHAIN_CACHE", tc_cache.path().to_str().unwrap());

    let ws = common::workspace(&[
        (".node-version", "22.14.0\n"),
        (
            "pkg/BUILD",
            r#"
genrule(
    name = "run_node",
    outs = ["ver.txt"],
    toolchains = ["node"],
    cmd = "node --version > $(OUTS)",
    deterministic = True,
)
"#,
        ),
    ]);
    let root = ws.path();

    // 1. Pin AND provision explicitly through Anneal's trusted toolchain machinery.
    let applied = run_json(
        root,
        &[
            "sync",
            "--apply",
            "--provision",
            "--platforms",
            &plat,
            "--json",
        ],
    );
    let prov = &applied["provisioned"][0];
    assert_eq!(prov["name"], "node", "{applied}");
    assert_eq!(prov["tier"], "pinned", "{applied}");
    assert_eq!(prov["already_cached"], false, "{applied}");
    let identity = prov["identity"].as_str().unwrap().to_owned();
    assert!(
        identity.starts_with(&format!("archive:{node_hex};platform={plat};")),
        "unexpected identity: {identity}"
    );
    assert!(
        !identity.contains(&root.display().to_string()),
        "pinned identity must remain portable across checkouts: {identity}"
    );
    assert!(
        !root.join(".anneal").exists(),
        "provisioning must not create or mutate workspace .anneal/"
    );

    // 2. Dry-run `provision` inspects local cache with zero network requests.
    let prov_plan = run_json(root, &["provision", "--json"]);
    assert_eq!(prov_plan["mode"], "plan");
    assert_eq!(prov_plan["items"][0]["name"], "node");
    assert_eq!(prov_plan["items"][0]["status"], "cached");
    assert_eq!(prov_plan["items"][0]["downloads"], 0);

    // 3. Shut down the HTTP server (100% offline!) and verify BOTH `provision --apply`
    //    and a real `anneal build //pkg:run_node` succeed with the identical pinned identity.
    drop(server);

    let offline_prov = run_json(root, &["provision", "--apply", "--json"]);
    assert_eq!(offline_prov["applied"], true);
    assert_eq!(offline_prov["provisioned"][0]["already_cached"], true);
    assert_eq!(offline_prov["provisioned"][0]["identity"], identity);

    let build = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .env("ANNEAL_TOOLCHAIN_CACHE", tc_cache.path())
        .arg("--workspace-root")
        .arg(root)
        .args(["build", "//pkg:run_node"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "offline build using provisioned toolchain failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    // 4. `provision --apply` strictly refuses unconfigured toolchains even if `provider = "host"`.
    let host_ws = tempfile::tempdir().unwrap();
    write_file(
        host_ws.path(),
        "anneal.toml",
        "[toolchains]\nprovider = \"host\"\n",
    );
    let err = run_err(host_ws.path(), &["provision", "--apply", "node"]);
    assert!(
        err.contains("not configured") && err.contains("implicit host fallback"),
        "{err}"
    );
}

#[test]
fn add_and_pin_support_dry_run_json_and_input_validation() {
    let _guard = ENV_LOCK.lock().unwrap();
    let env = EnvGuard::new(&["ANNEAL_NODE_DIST_BASE"]);

    let plat = current_host_platform();
    let Some((node_archive, node_bytes, node_hex)) = make_fake_node_archive("22.14.0", &plat)
    else {
        return;
    };
    let shasums = format!("{node_hex}  {node_archive}\n").into_bytes();
    let server = MockDistServer::start(HashMap::from([
        ("/v22.14.0/SHASUMS256.txt".to_owned(), shasums),
        (format!("/v22.14.0/{node_archive}"), node_bytes),
    ]));
    env.set("ANNEAL_NODE_DIST_BASE", &server.base_url);

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // `add --dry-run --json` does not write anneal.toml.
    let add_out = run_json(
        root,
        &[
            "add",
            "node",
            "22.14.0",
            "--platforms",
            &plat,
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(add_out["command"], "toolchain add");
    assert_eq!(add_out["dry_run"], true);
    assert_eq!(add_out["written"], false);
    assert!(!root.join("anneal.toml").exists());

    // `pin --dry-run --json` verifies hash without writing anneal.toml.
    let url = format!("{}/v22.14.0/{node_archive}", server.base_url);
    let pin_out = run_json(
        root,
        &[
            "pin",
            "custom_node",
            &url,
            "--sha256",
            &node_hex,
            "--tool",
            "node=bin/node",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(pin_out["command"], "toolchain pin");
    assert_eq!(pin_out["dry_run"], true);
    assert_eq!(pin_out["written"], false);
    assert_eq!(pin_out["sha256"], node_hex);
    assert!(!root.join("anneal.toml").exists());

    // Input validation rejects traversal versions, bad platforms, and non-HTTP URLs.
    assert!(run_err(root, &["add", "node", "../etc/passwd"]).contains("invalid toolchain version"));
    assert!(run_err(
        root,
        &["add", "node", "22.14.0", "--platforms", "plan9-mips"]
    )
    .contains("unsupported platform"));
    assert!(run_err(root, &["pin", "bad", "file:///etc/passwd"]).contains("non-HTTP(S) URL"));
}

#[test]
fn cli_binary_end_to_end_help_status_sync_provision_and_json_errors() {
    let plat = current_host_platform();
    let Some((node_archive, node_bytes, node_hex)) = make_fake_node_archive("22.14.0", &plat)
    else {
        return;
    };
    let shasums = format!("{node_hex}  {node_archive}\n").into_bytes();
    let server = MockDistServer::start(HashMap::from([
        ("/v22.14.0/SHASUMS256.txt".to_owned(), shasums),
        (format!("/v22.14.0/{node_archive}"), node_bytes),
    ]));
    let tc_cache = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    write_file(root, ".node-version", "22.14.0\n");

    let run_bin = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_anneal"))
            .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
            .env_remove("ANNEAL_HOST_TOOLCHAINS")
            .env("ANNEAL_NODE_DIST_BASE", &server.base_url)
            .env("ANNEAL_TOOLCHAIN_CACHE", tc_cache.path())
            .arg("--workspace-root")
            .arg(root)
            .args(args)
            .output()
            .expect("run anneal")
    };

    // 1. `--help`
    let help = run_bin(&["toolchain", "--help"]);
    assert!(help.status.success());
    let help_txt = String::from_utf8_lossy(&help.stdout);
    assert!(help_txt.contains("status"), "{help_txt}");
    assert!(help_txt.contains("sync"), "{help_txt}");
    assert!(help_txt.contains("provision"), "{help_txt}");

    // 2. `anneal toolchain status --json`
    let status = run_bin(&["toolchain", "status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let status_val: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status_val["version"], 1);
    assert_eq!(status_val["ok"], true);
    assert_eq!(status_val["command"], "toolchain status");

    // 3. `anneal toolchain sync --json` (planning default: no writes, no network)
    let plan = run_bin(&["toolchain", "sync", "--json"]);
    assert!(plan.status.success());
    let plan_val: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan_val["mode"], "plan");
    assert_eq!(plan_val["applied"], false);
    assert_eq!(server.hits(), 0);
    assert!(!root.join("anneal.toml").exists());

    // 4. `anneal toolchain sync --apply --provision --platforms <host> --json`
    let apply = run_bin(&[
        "toolchain",
        "sync",
        "--apply",
        "--provision",
        "--platforms",
        &plat,
        "--json",
    ]);
    assert!(
        apply.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let apply_val: Value = serde_json::from_slice(&apply.stdout).unwrap();
    assert_eq!(apply_val["applied"], true);
    assert_eq!(apply_val["pinned"][0]["name"], "node");
    assert_eq!(apply_val["provisioned"][0]["name"], "node");

    // 5. `anneal toolchain provision --json` reports cached
    let prov = run_bin(&["toolchain", "provision", "--json"]);
    assert!(prov.status.success());
    let prov_val: Value = serde_json::from_slice(&prov.stdout).unwrap();
    assert_eq!(prov_val["items"][0]["status"], "cached");

    // 6. Error in `--json` mode emits version 1 JSON error envelope with exit code 2.
    let bad = run_bin(&["toolchain", "sync", "--only", "unknown_tc", "--json"]);
    assert_eq!(bad.status.code(), Some(2));
    let bad_val: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert_eq!(bad_val["version"], 1);
    assert_eq!(bad_val["ok"], false);
    assert!(bad_val["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not discovered"));
}
