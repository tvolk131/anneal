//! End-to-end Git source acquisition with a loopback archive mirror. The Git
//! repository never exists, so a successful build requires source replacement.
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use anneal_action::Action;
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, Digest, ExecMode, Label, Platform};
use anneal_exec::{ExecError, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

const FIRST: &str = "0123456789abcdef0123456789abcdef01234567";
const SECOND: &str = "fedcba9876543210fedcba9876543210fedcba98";
const SOURCE: &str = "git+https://example.invalid/helper?branch=release%2F1";

fn archive(dir: &str, value: u8) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let package = tmp.path().join(dir);
    fs::create_dir_all(package.join("src")).unwrap();
    fs::write(
        package.join("Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        package.join("src/lib.rs"),
        format!("pub const VALUE: u8 = {value};"),
    )
    .unwrap();
    let tar = Command::new("tar")
        .current_dir(tmp.path())
        .env("COPYFILE_DISABLE", "1")
        .args(["czf", "-", dir])
        .output()
        .unwrap();
    assert!(tar.status.success());
    tar.stdout
}

fn mirror(commit: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/archive/{commit}.tar.gz",
        listener.local_addr().unwrap()
    );
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        for line in BufReader::new(&stream).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body).unwrap();
    });
    url
}

fn fixture(
    root: &Path,
    exec: &LocalExecutor,
    commit: &str,
    pins: &str,
) -> Result<Vec<Action>, String> {
    let ws = root.join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join(".cargo")).unwrap();
    fs::write(
        ws.join(".cargo/config.toml"),
        "[env]\nREPO_VALUE = \"kept\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("BUILD"),
        format!("cargo_workspace(name = \"ws\", git_sources = {{{pins}}})\n"),
    )
    .unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
from_git = { package = "helper", git = "https://example.invalid/helper", branch = "release/1" }
from_registry = { package = "helper", version = "1" }
"#,
    )
    .unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        r#"
pub const VALUE: u8 = from_git::VALUE;
pub const SETTING: &str = env!("REPO_VALUE");
const _: () = assert!(from_registry::VALUE == 99 && from_git::VALUE != 99);
"#,
    )
    .unwrap();
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    // Keep the registry pin (including tar mtimes) constant across Git updates.
    static REGISTRY: OnceLock<Vec<u8>> = OnceLock::new();
    let checksum = exec
        .cas()
        .put(REGISTRY.get_or_init(|| archive("helper-1.0.0", 99)))
        .unwrap();
    fs::write(
        ws.join("Cargo.lock"),
        format!(
            r#"version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "helper 1.0.0 ({SOURCE})",
 "helper 1.0.0 ({registry})",
]

[[package]]
name = "helper"
version = "1.0.0"
source = "{SOURCE}#{commit}"

[[package]]
name = "helper"
version = "1.0.0"
source = "{registry}"
checksum = "{checksum}"
"#
        ),
    )
    .unwrap();

    let rules = builtin_rules();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    );
    let label = Label::parse("//ws:ws").unwrap();
    let graph = load_package(root, "ws", &rules).unwrap();
    let analyzed = Analyzer::new(&graph, &rules, &cfg, root, exec.cas())
        .with_executor(exec)
        .analyze(&label)
        .map_err(|e| e.to_string())?;
    Ok(demanded_actions(&analyzed, &label, false))
}

fn pin(commit: &str, url: &str, hash: &str) -> String {
    format!(r#""{SOURCE}#{commit}": {{"url": "{url}", "sha256": "{hash}"}}"#)
}

#[test]
fn locked_git_and_registry_packages_build_offline_and_repin() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let mut previous = None;
    for (commit, value) in [(FIRST, 1), (FIRST, 2), (SECOND, 3)] {
        let tar = archive(&format!("helper-{commit}"), value);
        let hash = Digest::of(&tar);
        let url = mirror(commit, tar);
        let actions = fixture(root, &exec, commit, &pin(commit, &url, &hash.to_hex())).unwrap();
        let fetch = actions
            .iter()
            .position(|a| a.fetch_url() == Some(&url))
            .unwrap();
        let build = actions
            .iter()
            .position(|a| a.name().starts_with("cargo_workspace build"))
            .unwrap();
        assert!(actions[fetch].command().is_empty());
        assert!(!actions[build].allows_network());
        assert!(actions[build]
            .command()
            .iter()
            .any(|arg| arg == "--offline"));
        assert!(actions[build].command().iter().any(|arg| arg == "--locked"));
        let results = exec.execute_graph(&actions).unwrap();
        for result in &results {
            assert!(result.success(), "{:?}", result.failure_output);
        }
        assert_eq!(results[fetch].outputs["crate"], hash);
        assert!(!results[build].cache_hit);
        let output = &results[build].outputs;
        assert!(!output.is_empty());
        let state = actions[build].state_owner().unwrap().key;
        if let Some((old, old_state)) = previous.replace((output.clone(), state)) {
            assert_ne!(&old, output, "repinning must change the compiled library");
            assert_ne!(
                old_state, state,
                "a changed Git pin needs fresh Cargo state"
            );
            let registry = actions
                .iter()
                .position(|a| a.name().ends_with("helper-1.0.0") && a.name().contains("unpack"))
                .unwrap();
            assert!(results[registry].cache_hit);
        }
        // The one-shot mirror has exited. Reuse both the archive and compiled output.
        let again = exec.execute_graph(&actions).unwrap();
        assert!(again[fetch].cache_hit && again[build].cache_hit);
    }
    assert!(!root.join("ws/vendor").exists());
}

#[test]
fn missing_or_inconsistent_pins_fail_during_analysis() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let url = format!("https://example.invalid/archive/{FIRST}.tar.gz");
    let hash = Digest::of(b"tar").to_hex();
    for (commit, pins, expected) in [
        (FIRST, String::new(), "missing archive pin"),
        (
            FIRST,
            format!("{}, {}", pin(FIRST, &url, &hash), pin(SECOND, &url, &hash)),
            "unused git_sources pin",
        ),
        (FIRST, pin(SECOND, &url, &hash), "missing archive pin"),
        (SECOND, pin(SECOND, &url, &hash), "full locked commit"),
        ("abcd", pin("abcd", &url, &hash), "40-hex Git commit"),
        (FIRST, pin(FIRST, &url, "abc"), "64-hex archive sha256"),
        (
            FIRST,
            format!(r#""{SOURCE}#{FIRST}": {{"url": "{url}"}}"#),
            "missing archive sha256",
        ),
    ] {
        let err = fixture(tmp.path(), &exec, commit, &pins).unwrap_err();
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn archive_digest_mismatch_fails_before_extraction() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let bad = b"unexpected bytes".to_vec();
    let actual = Digest::of(&bad);
    let url = mirror(FIRST, bad);
    let pins = pin(FIRST, &url, &Digest::of(b"expected").to_hex());
    let actions = fixture(tmp.path(), &exec, FIRST, &pins).unwrap();
    let err = exec.execute_graph(&actions).unwrap_err();
    assert!(
        matches!(err, ExecError::FixedOutputMismatch { .. }),
        "{err}"
    );
    assert!(!exec.cas().has(&actual));
}
