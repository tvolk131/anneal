//! End-to-end checks for the rustc compiler cache across worktrees that
//! share one store. Each step runs an oracle test that compares compiled
//! values with files read at run time, so a stale compiler output fails:
//!
//! - a vendored library that embeds `env!("OUT_DIR")` in its code. Its K2
//!   hashes the live sandbox path verbatim. A restored library from another
//!   sandbox would name a directory that no longer exists;
//! - a workspace build script that reads `tag.txt` and exports it through
//!   `cargo:rustc-env`;
//! - a workspace procedural macro that reads `macro-input.txt` without
//!   declaring it.
//!
//! On a byte-identical peer worktree, shareable units must hit and nothing
//! may be stored: entries keyed on a per-run sandbox path can never be read.
//!
//! `ANNEAL_VIRTUALIZATION_BIN` and `ANNEAL_VIRTUALIZATION_WRAPPER` run the
//! same scenario against another build. `ANNEAL_VIRTUALIZATION_LOG` appends
//! one JSON line per step to that file.

mod common;
use common::write_path as write;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn wrapper_bin_path() -> PathBuf {
    std::env::var_os("ANNEAL_VIRTUALIZATION_WRAPPER")
        .map_or_else(common::require_ancestor_wrapper, PathBuf::from)
}

fn run_anneal(root: &Path, store: &Path, args: &[&str]) -> Output {
    let bin = std::env::var_os("ANNEAL_VIRTUALIZATION_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_anneal").into());
    let mut cmd = Command::new(bin);
    cmd.env("ANNEAL_STORE_DIR", store)
        .env("ANNEAL_RUSTC_WRAPPER", wrapper_bin_path())
        .env_remove("ANNEAL_RUSTC_CACHE")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

const APP_TEST: &str = r#"
pub fn tag() -> &'static str { env!("TAG") }
pub fn macro_input() -> &'static str { probe_macro::input!() }

#[test]
fn check() {
    let read = |path: &str| std::fs::read_to_string(path).unwrap().trim().to_owned();
    assert_eq!(reg_plain::PLAIN, 7);
    assert_eq!(reg_env::VALUE, 41);
    // A library restored from another sandbox names that sandbox instead.
    assert!(
        reg_env::OUT_DIR.starts_with(env!("CARGO_MANIFEST_DIR")),
        "stale OUT_DIR {} outside {}",
        reg_env::OUT_DIR,
        env!("CARGO_MANIFEST_DIR")
    );
    assert!(std::path::Path::new(reg_env::OUT_DIR).join("value.rs").is_file());
    let tag_file = read(concat!(env!("CARGO_MANIFEST_DIR"), "/tag.txt"));
    assert_eq!(tag(), tag_file, "build script env");
    let macro_file = read(concat!(env!("CARGO_MANIFEST_DIR"), "/macro-input.txt"));
    assert_eq!(macro_input(), macro_file, "macro input");
}
"#;

/// `app` (tested) -> {`reg_plain`, `reg_env`, `probe-macro`}. Only
/// `reg_env` reads a compiler-observed environment value bound to the
/// sandbox path; `reg_plain` has no such input.
fn make_workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    let vendor = |name: &str, files: &[(&str, &str)]| {
        let dir = ws.join("vendor").join(name);
        write(
            &dir.join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        write(&dir.join(".cargo-checksum.json"), r#"{"files":{}}"#);
        for (path, body) in files {
            write(&dir.join(path), body);
        }
    };
    vendor(
        "reg_plain",
        &[("src/lib.rs", "pub const PLAIN: u32 = 7;\n")],
    );
    vendor(
        "reg_env",
        &[
            (
                "build.rs",
                "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                 std::fs::write(format!(\"{out}/value.rs\"), \"41\").unwrap();\n}\n",
            ),
            (
                "src/lib.rs",
                "pub const OUT_DIR: &str = env!(\"OUT_DIR\");\n\
                 pub const VALUE: u32 = include!(concat!(env!(\"OUT_DIR\"), \"/value.rs\"));\n",
            ),
        ],
    );
    write(
        &ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"probe-macro\"]\n\n\
         [package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nreg_plain = \"0.1.0\"\nreg_env = \"0.1.0\"\n\
         probe-macro = { path = \"probe-macro\" }\n",
    );
    write(&ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n");
    write(
        &ws.join("build.rs"),
        "fn main() {\n    println!(\"cargo:rerun-if-changed=tag.txt\");\n    \
         let tag = std::fs::read_to_string(\"tag.txt\").unwrap();\n    \
         println!(\"cargo:rustc-env=TAG={}\", tag.trim());\n}\n",
    );
    write(&ws.join("src/lib.rs"), APP_TEST);
    write(&ws.join("tag.txt"), "tag-1\n");
    write(&ws.join("macro-input.txt"), "macro-1\n");
    write(
        &ws.join("probe-macro/Cargo.toml"),
        "[package]\nname = \"probe-macro\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nproc-macro = true\n",
    );
    write(
        &ws.join("probe-macro/src/lib.rs"),
        r#"use proc_macro::TokenStream;

// Reads an input of the consuming crate that rustc never records.
#[proc_macro]
pub fn input(_: TokenStream) -> TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let text = std::fs::read_to_string(format!("{dir}/macro-input.txt")).unwrap();
    format!("{:?}", text.trim()).parse().unwrap()
}
"#,
    );
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&ws)
        .output()
        .expect("cargo generate-lockfile");
    assert!(
        lock.status.success(),
        "{}",
        String::from_utf8_lossy(&lock.stderr)
    );
    ws
}

fn invoke(root: &Path, store: &Path, step: &str) -> serde_json::Value {
    let output = run_anneal(
        root,
        store,
        &[
            "test",
            "//ws:ws[test:unit:app]",
            "--exec-mode",
            "incremental",
            "--case",
            "check",
            "--json",
            "-v",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    if let Some(log) = std::env::var_os("ANNEAL_VIRTUALIZATION_LOG") {
        use std::io::Write;
        let line = serde_json::json!({
            "test": std::thread::current().name(),
            "step": step,
            "exit": output.status.code(),
            "rustc": report["rustc"],
        });
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }
    assert_eq!(
        output.status.code(),
        Some(0),
        "{step}\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    report
}

fn counter(report: &serde_json::Value, name: &str) -> u64 {
    report["rustc"][name].as_u64().unwrap_or_default()
}

#[test]
fn peer_worktrees_reuse_shareable_units_and_never_store_dead_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let alpha = tmp.path().join("alpha");
    let bravo = tmp.path().join("bravo");
    let ws_alpha = make_workspace(&alpha);
    let ws_bravo = make_workspace(&bravo);

    let cold = invoke(&alpha, &store, "cold");
    assert!(counter(&cold, "stores") > 0, "{cold}");

    // Identical dependencies at a new path. A comment keeps the test action
    // itself from being reused, so Cargo runs: every shareable unit hits.
    write(
        &ws_bravo.join("src/lib.rs"),
        &format!("{APP_TEST}// peer\n"),
    );
    let peer = invoke(&bravo, &store, "peer");
    assert!(counter(&peer, "hits") >= 2, "{peer}");
    assert_eq!(counter(&peer, "stores"), 0, "{peer}");
    if cfg!(target_os = "macos") {
        // `reg_env` hashes this run's sandbox path, so it is compiled again.
        assert!(counter(&peer, "misses") >= 1, "{peer}");
    }

    // Hidden reads: a build script's exported env and an undeclared macro input.
    write(&ws_bravo.join("tag.txt"), "tag-2\n");
    invoke(&bravo, &store, "tag-edit");
    write(&ws_bravo.join("macro-input.txt"), "macro-2\n");
    invoke(&bravo, &store, "macro-edit");

    // Back in the first worktree, its own inputs still win.
    write(&ws_alpha.join("macro-input.txt"), "macro-3\n");
    let back = invoke(&alpha, &store, "original");
    assert_eq!(counter(&back, "stores"), 0, "{back}");
}
