//! Adversarial end-to-end checks for audited Cargo test checkpoints
//! (`reuse_test_dependencies = True`). Each scenario changes something the
//! retained Cargo state does not see directly and requires the warm run to
//! observe exactly what a cold build of the same sources would:
//!
//! - a dependency edit whose source mtime is backdated, behind a retained
//!   middle crate that compiled the edited value into its own code;
//! - an A -> B -> A revert through consecutive in-place checkpoint updates;
//! - an mtime-only rewrite, which must reuse unchanged compiled units;
//! - a build script output consumed two crates downstream;
//! - a workspace build script that generates into a sibling crate's `src/`
//!   from an undeclared `.rs` input. Cargo judges the retained sibling Fresh
//!   before the script runs, so only a post-compile audit can catch it.
//!
//! `ANNEAL_ARCHITECTURE_BIN` and `ANNEAL_ARCHITECTURE_WRAPPER` run the same
//! scenarios against another build, such as a frozen baseline.
//! `ANNEAL_ARCHITECTURE_LOG` appends one JSON line per step to that file.

mod common;
use common::write_path as write;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

fn wrapper_bin_path() -> PathBuf {
    std::env::var_os("ANNEAL_ARCHITECTURE_WRAPPER")
        .map_or_else(common::require_ancestor_wrapper, PathBuf::from)
}

fn run_anneal(root: &Path, store: &Path, args: &[&str]) -> Output {
    let bin = std::env::var_os("ANNEAL_ARCHITECTURE_BIN")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_anneal").into());
    let mut cmd = Command::new(bin);
    // CI turns on clean macro verification, which bypasses the reuse under test.
    cmd.env_remove("CI")
        .env("ANNEAL_STORE_DIR", store)
        .env("ANNEAL_RUSTC_WRAPPER", wrapper_bin_path());
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn set_mtime(path: &Path, time: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

fn generated(value: &str) -> String {
    format!("pub const CODEGEN: &str = {value:?};\n")
}

/// `ws-app` (selected) -> `ws-mid` -> `ws-core` -> {`ws-gen`, `ws-codegen`}
/// plus a vendored registry crate. `ws-mid` compiles `ws-core` and `ws-gen`
/// values into its own code, so a retained `ws-mid` would be observably
/// stale. `ws-codegen`'s build script rewrites `ws-core/src/generated.rs`.
fn make_workspace(root: &Path) -> PathBuf {
    let ws = root.join("ws");
    write(
        &ws.join("vendor/reg_core/Cargo.toml"),
        "[package]\nname = \"reg_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("vendor/reg_core/src/lib.rs"),
        "pub const REG: u32 = 100;\n",
    );
    write(
        &ws.join("vendor/reg_core/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    );
    write(
        &ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    );
    write(
        &ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/ws-gen\", \"crates/ws-codegen\", \
         \"crates/ws-core\", \"crates/ws-mid\", \"crates/ws-app\"]\n",
    );
    write(
        &ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", incremental_tests = True, \
         vendor_proc_macro_inputs = [], reuse_test_dependencies = True)\n",
    );
    // Undeclared `.rs` inputs read only by workspace build scripts.
    write(&ws.join("gen_input.rs"), "gen-1");
    write(&ws.join("codegen_input.rs"), "cg-1");
    write(
        &ws.join("crates/ws-gen/Cargo.toml"),
        "[package]\nname = \"ws-gen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("crates/ws-gen/build.rs"),
        r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let value = fs::read_to_string("../../gen_input.rs").unwrap();
    fs::write(out.join("gen.rs"), format!("{value:?}")).unwrap();
}
"#,
    );
    write(
        &ws.join("crates/ws-gen/src/lib.rs"),
        "pub const GEN: &str = include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n",
    );
    // Generates outside `OUT_DIR`, rewriting only when the bytes differ.
    write(
        &ws.join("crates/ws-codegen/Cargo.toml"),
        "[package]\nname = \"ws-codegen\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &ws.join("crates/ws-codegen/build.rs"),
        r#"use std::fs;
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let value = fs::read_to_string("../../codegen_input.rs").unwrap();
    let body = format!("pub const CODEGEN: &str = {value:?};\n");
    let path = "../ws-core/src/generated.rs";
    if fs::read_to_string(path).ok().as_deref() != Some(body.as_str()) {
        // Staged sources are read-only. Replace the file, as a determined
        // generator could, rather than writing through it.
        let tmp = "../ws-core/src/generated.rs.tmp";
        fs::write(tmp, body).unwrap();
        fs::rename(tmp, path).unwrap();
    }
}
"#,
    );
    write(&ws.join("crates/ws-codegen/src/lib.rs"), "");
    write(
        &ws.join("crates/ws-core/Cargo.toml"),
        "[package]\nname = \"ws-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nreg_core = \"0.1.0\"\nws-gen = { path = \"../ws-gen\" }\n\
         ws-codegen = { path = \"../ws-codegen\" }\n",
    );
    write(
        &ws.join("crates/ws-core/src/generated.rs"),
        &generated("cg-1"),
    );
    write_core(&ws, 1);
    write(
        &ws.join("crates/ws-mid/Cargo.toml"),
        "[package]\nname = \"ws-mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-core = { path = \"../ws-core\" }\nws-gen = { path = \"../ws-gen\" }\n",
    );
    // Codegen in `ws-mid` itself: a stale `ws-mid` rlib returns old values.
    write(
        &ws.join("crates/ws-mid/src/lib.rs"),
        "#[inline(never)]\npub fn mid() -> u32 { ws_core::CORE + 1 }\n\
         pub static MID_GEN: &str = ws_gen::GEN;\n\
         #[inline(never)]\npub fn mid_gen() -> String { format!(\"{}+{}\", MID_GEN, ws_core::CORE) }\n\
         #[inline(never)]\npub fn codegen() -> String { ws_core::CODEGEN.to_owned() }\n",
    );
    write(
        &ws.join("crates/ws-app/Cargo.toml"),
        "[package]\nname = \"ws-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nws-mid = { path = \"../ws-mid\" }\n",
    );
    write_app(&ws, 2, "gen-1+1", "cg-1", "leaf-1");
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

fn write_core(ws: &Path, value: u32) {
    write(
        &ws.join("crates/ws-core/src/lib.rs"),
        &format!(
            "pub const CORE: u32 = {value};\npub const REG: u32 = reg_core::REG;\n\
             include!(\"generated.rs\");\n"
        ),
    );
}

fn write_app(ws: &Path, mid: u32, gen: &str, codegen: &str, tag: &str) {
    write(
        &ws.join("crates/ws-app/src/lib.rs"),
        &format!(
            r#"#[test]
fn check() {{
    assert_eq!(ws_mid::mid(), {mid}, "mid-value");
    assert_eq!(ws_mid::mid_gen(), {gen:?}, "gen-value");
    assert_eq!(ws_mid::codegen(), {codegen:?}, "codegen-value");
    let _ = "{tag}";
}}
"#
        ),
    );
}

struct Harness {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    ws: PathBuf,
    cloned: bool,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        let store = tmp.path().join("store");
        let ws = make_workspace(&root);
        let cloned = cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap()
            == cow_core::CloneKind::Cloned;
        Self {
            _tmp: tmp,
            root,
            store,
            ws,
            cloned,
        }
    }

    fn warm_state(&self) -> &'static str {
        if self.cloned {
            "dependencies"
        } else {
            "incremental"
        }
    }

    fn invoke(&self, step: &str, expect_fail: Option<&str>) -> serde_json::Value {
        let output = run_anneal(
            &self.root,
            &self.store,
            &[
                "test",
                "//ws:ws[test:unit:ws-app]",
                "--exec-mode",
                "incremental",
                "--case",
                "check",
                "--json",
                "-v",
            ],
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(log) = std::env::var_os("ANNEAL_ARCHITECTURE_LOG") {
            use std::io::Write;
            let report: serde_json::Value =
                serde_json::from_slice(&output.stdout).unwrap_or_default();
            let line = serde_json::json!({
                "test": std::thread::current().name(),
                "step": step,
                "exit": output.status.code(),
                "cargo_test": report["actions"][0]["cargo_test"],
                "workspace_test_hits": report["rustc"]["workspace_test_hits"],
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
            Some(i32::from(expect_fail.is_some())),
            "{step}: expect_fail={expect_fail:?}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["actions"][0]["cache"], "none", "{step}: {report}");
        if let Some(needle) = expect_fail {
            assert!(
                stdout.contains(needle),
                "{step}: expected `{needle}` in {report}"
            );
        }
        report
    }
}

fn state(report: &serde_json::Value) -> &str {
    report["actions"][0]["cargo_test"]["state"]
        .as_str()
        .unwrap_or_default()
}

#[test]
fn retained_dependents_never_hide_backdated_edits_or_reverts() {
    let h = Harness::new();
    let warm = h.warm_state();
    let core_src = h.ws.join("crates/ws-core/src/lib.rs");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);

    let cold = h.invoke("cold", None);
    assert_eq!(state(&cold), "cold");

    // A leaf edit reuses two script executables and four library units via the wrapper.
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "leaf-2");
    let leaf = h.invoke("leaf", None);
    assert_eq!(state(&leaf), warm, "{leaf}");
    if h.cloned {
        assert_eq!(leaf["rustc"]["workspace_test_hits"], 6, "{leaf}");
    }

    // Edit `ws-core` with an mtime far older than every retained output.
    // `ws-mid` sources are unchanged, yet its compiled value must change.
    write_core(&h.ws, 7);
    set_mtime(&core_src, old);
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "stale-expectation");
    let stale = h.invoke("backdated edit, stale expectation", Some("mid-value"));
    assert_eq!(state(&stale), warm, "{stale}");
    write_app(&h.ws, 8, "gen-1+7", "cg-1", "backdated");
    let fresh = h.invoke("backdated edit", None);
    assert_eq!(state(&fresh), warm, "{fresh}");

    // Revert to the original bytes and original-looking mtime (A -> B -> A).
    write_core(&h.ws, 1);
    set_mtime(&core_src, old);
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "reverted");
    let reverted = h.invoke("revert", None);
    assert_eq!(state(&reverted), warm, "{reverted}");

    // An mtime-only rewrite of unchanged bytes keeps the same six cache hits.
    write_core(&h.ws, 1);
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "touched");
    let touched = h.invoke("touch", None);
    assert_eq!(state(&touched), warm, "{touched}");
    if h.cloned {
        assert_eq!(touched["rustc"]["workspace_test_hits"], 6, "{touched}");
    }

    // Build script output consumed two crates downstream.
    write(&h.ws.join("gen_input.rs"), "gen-2");
    write_app(&h.ws, 2, "gen-2+1", "cg-1", "generated");
    let generated = h.invoke("build script edit", None);
    assert_eq!(state(&generated), warm, "{generated}");
    write_app(&h.ws, 2, "gen-2+1", "cg-1", "generated-again");
    let again = h.invoke("after build script edit", None);
    assert_eq!(state(&again), warm, "{again}");
    if h.cloned {
        assert_eq!(again["rustc"]["workspace_test_hits"], 6, "{again}");
    }
}

#[test]
fn build_scripts_generating_into_retained_sources_are_never_stale() {
    let h = Harness::new();
    let warm = h.warm_state();
    let cold = h.invoke("cold", None);
    assert_eq!(state(&cold), "cold");
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "leaf-2");
    let leaf = h.invoke("leaf", None);
    assert_eq!(state(&leaf), warm, "{leaf}");

    // `ws-core` sources are unchanged in the worktree, but the script now
    // writes different bytes into `ws-core/src/generated.rs` during Cargo.
    write(&h.ws.join("codegen_input.rs"), "cg-2");
    write_app(&h.ws, 2, "gen-1+1", "cg-2", "codegen");
    // Linux binds source inputs read-only. There the build script
    // must fail visibly, even when a prior checkpoint exists.
    let blocked =
        cfg!(target_os = "linux").then_some("failed to run custom build command for `ws-codegen");
    let codegen = h.invoke("codegen edit", blocked);
    assert_eq!(state(&codegen), warm, "{codegen}");
    if blocked.is_none() && warm == "dependencies" {
        assert_eq!(
            codegen["actions"][0]["cargo_test"]["fallback"],
            "staged inputs changed or could not be verified"
        );
    }
    write_app(&h.ws, 2, "gen-1+1", "cg-2", "codegen-again");
    let again = h.invoke("after codegen edit", blocked);
    // Source rewrites prevent saving a linked target. A failed compile on
    // a non-cloning filesystem consumes the incremental checkpoint as well.
    let recovery = match (blocked, h.cloned) {
        (Some(_), false) => "cold",
        (Some(_), true) => warm,
        (None, _) => "incremental",
    };
    assert_eq!(state(&again), recovery, "{again}");

    // Back to bytes that match the worktree: no rewrite, no extra rebuild.
    write(&h.ws.join("codegen_input.rs"), "cg-1");
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "codegen-reverted");
    let reverted = h.invoke("codegen revert", None);
    assert_eq!(state(&reverted), recovery, "{reverted}");
    write_app(&h.ws, 2, "gen-1+1", "cg-1", "codegen-settled");
    let settled = h.invoke("codegen settled", None);
    assert_eq!(state(&settled), warm, "{settled}");
    if h.cloned {
        assert_eq!(settled["rustc"]["workspace_test_hits"], 6, "{settled}");
    }
}
