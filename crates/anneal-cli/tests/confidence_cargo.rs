//! Adversarial end-to-end checks for the selected-test dependency checkpoint
//! (`reuse_test_dependencies = True`) without Cargo-private layout knowledge.
//! See `docs/benchmarks/confidence-cargo.md`.
//!
//! The checkpoint now forces workspace build scripts to rerun only through
//! Cargo's documented mtime rule: each staged build-script source gets a time
//! newer than the checkpoint. Every step here is compared with a fresh plain
//! Cargo build of the same sources (the oracle), on the failing-test set.
//!
//! The workspace hides inputs from Cargo in every way the design must cover:
//! - `info`'s script declares only `build.rs` but reads `shared/version.rs`,
//!   a `.rs` file outside its package (the stamp ignores `.rs` edits);
//! - `table`'s script declares nothing and reads `shared/table.rs`, also
//!   outside its package;
//! - the proc macro `mac` reads the undeclared `macro_input.rs`;
//! - `core` <- three `mid*` crates <- `app` (selected), so every script output
//!   must reach dependents several levels up;
//! - a test overwrites a registry rlib and `info`'s `OUT_DIR`.
//!
//! Steps cover leaf edits, stale expectations, A -> B -> A reverts, backdated
//! same-length edits, a failed compile and its repair, an added conflicting
//! module path, and the poison above.
//!
//! `ANNEAL_CONFIDENCE_CARGO_BIN=<dir with cargo and rustc>` runs the same
//! sequence with another toolchain, for example rustup's 1.100 with Cargo's
//! newer build-dir layout.

mod common;
use common::write_path as write;

use common::require_ancestor_wrapper;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TESTS: [&str; 4] = ["version", "table", "macro_value", "poison"];
const MIDS: [&str; 3] = ["mid0", "mid1", "mid2"];

/// PATH with an optional alternative toolchain first.
fn path_env() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    match std::env::var_os("ANNEAL_CONFIDENCE_CARGO_BIN") {
        Some(bin) => {
            let mut dirs = vec![PathBuf::from(bin)];
            dirs.extend(std::env::split_paths(&path));
            std::env::join_paths(dirs).unwrap()
        }
        None => path,
    }
}

fn anneal(root: &Path, store: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    // CI turns on clean macro verification, which bypasses the reuse under test.
    cmd.env_remove("CI")
        .env("ANNEAL_STORE_DIR", store)
        .env("ANNEAL_RUSTC_WRAPPER", require_ancestor_wrapper())
        .env("PATH", path_env());
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none()
        || std::env::var_os("ANNEAL_CONFIDENCE_CARGO_BIN").is_some()
    {
        cmd.env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
            .env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn cargo(dir: &Path, args: &[&str]) -> Output {
    Command::new("cargo")
        .args(args)
        .current_dir(dir)
        .env("PATH", path_env())
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env("CARGO_INCREMENTAL", "0")
        .output()
        .expect("run cargo")
}

fn cloned(tmp: &Path) -> bool {
    cow_core::probe_cow_support(tmp, tmp).unwrap() == cow_core::CloneKind::Cloned
}

fn package(name: &str, deps: &[&str]) -> String {
    let mut body = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n"
    );
    for dep in deps {
        if *dep == "reg_core" {
            body.push_str("reg_core = \"0.1.0\"\n");
        } else {
            body.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
        }
    }
    body
}

fn workspace(root: &Path) -> PathBuf {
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
    let mut members = vec!["mac", "info", "table", "core", "other", "app"];
    members.extend(MIDS);
    write(
        &ws.join("Cargo.toml"),
        &format!(
            "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
            members
                .iter()
                .map(|m| format!("\"crates/{m}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );
    write(
        &ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", incremental_tests = True, \
         vendor_proc_macro_inputs = [], reuse_test_dependencies = True)\n",
    );
    write(&ws.join("shared/version.rs"), "1");
    write(&ws.join("shared/table.rs"), "10");
    write(&ws.join("macro_input.rs"), "5");
    write(&ws.join("poison.rs"), "0");
    let c = ws.join("crates");
    write(
        &c.join("mac/Cargo.toml"),
        "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\n",
    );
    write(
        &c.join("mac/src/lib.rs"),
        r#"use proc_macro::TokenStream;
#[proc_macro]
pub fn value(_: TokenStream) -> TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    std::fs::read_to_string(format!("{dir}/../../macro_input.rs")).unwrap().parse().unwrap()
}
"#,
    );
    write(&c.join("info/Cargo.toml"), &package("info", &[]));
    write(
        &c.join("info/build.rs"),
        r#"use std::{env, fs, path::Path};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let v = fs::read_to_string("../../shared/version.rs").unwrap();
    let out = env::var("OUT_DIR").unwrap();
    let body = format!("pub const VERSION: u32 = {};", v.trim());
    fs::write(Path::new(&out).join("gen.rs"), body).unwrap();
}
"#,
    );
    write(
        &c.join("info/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n\
         pub const OUT: &str = env!(\"OUT_DIR\");\n",
    );
    write(&c.join("table/Cargo.toml"), &package("table", &[]));
    write(
        &c.join("table/build.rs"),
        r#"fn main() {
    let v = std::fs::read_to_string("../../shared/table.rs").unwrap();
    println!("cargo:rustc-env=TABLE={}", v.trim());
}
"#,
    );
    write(
        &c.join("table/src/lib.rs"),
        "pub const TABLE: &str = env!(\"TABLE\");\n",
    );
    write(
        &c.join("core/Cargo.toml"),
        &package("core", &["info", "mac"]),
    );
    write_core(&ws, 7);
    for (i, mid) in MIDS.iter().enumerate() {
        write(&c.join(mid).join("Cargo.toml"), &package(mid, &["core"]));
        write(
            &c.join(mid).join("src/lib.rs"),
            &format!("pub fn value() -> u32 {{ core::version() * 100 + core::BASE + {i} }}\n"),
        );
    }
    write(&c.join("other/Cargo.toml"), &package("other", &[]));
    write(&c.join("other/src/lib.rs"), "pub const OTHER: u32 = 1;\n");
    let mut deps = vec!["info", "table", "core", "reg_core"];
    deps.extend(MIDS);
    write(&c.join("app/Cargo.toml"), &package("app", &deps));
    write_app(&ws, Expect::default(), "cold");
    let lock = cargo(&ws, &["generate-lockfile", "--offline"]);
    assert!(lock.status.success(), "{lock:?}");
    ws
}

fn write_core(ws: &Path, base: u32) {
    write(
        &ws.join("crates/core/src/lib.rs"),
        &format!(
            "pub fn version() -> u32 {{ info::VERSION }}\n\
             pub const BASE: u32 = {base};\n\
             pub const MAC: u32 = mac::value!();\n"
        ),
    );
}

#[derive(Clone, Copy)]
struct Expect {
    version: u32,
    base: u32,
    table: u32,
    mac: u32,
}

impl Default for Expect {
    fn default() -> Self {
        Expect {
            version: 1,
            base: 7,
            table: 10,
            mac: 5,
        }
    }
}

fn write_app(ws: &Path, e: Expect, tag: &str) {
    let mids: String = MIDS
        .iter()
        .enumerate()
        .map(|(i, m)| {
            format!(
                "    assert_eq!({m}::value(), {} * 100 + {} + {i}, \"{m}\");\n",
                e.version, e.base
            )
        })
        .collect();
    write(
        &ws.join("crates/app/src/lib.rs"),
        &format!(
            r#"#[test]
fn version() {{
    assert_eq!(info::VERSION, {version}, "info");
{mids}}}
#[test]
fn table() {{ assert_eq!(table::TABLE, "{table}"); }}
#[test]
fn macro_value() {{ assert_eq!(core::MAC, {mac}); assert_eq!(reg_core::REG, 100); }}
#[test]
fn poison() {{
    let _ = "{tag}";
    let flag = concat!(env!("CARGO_MANIFEST_DIR"), "/../../poison.rs");
    if std::fs::read_to_string(flag).unwrap().trim() == "1" {{
        let _ = std::fs::write(format!("{{}}/gen.rs", info::OUT), "pub const VERSION: u32 = 999;");
        let deps = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/debug/deps");
        for entry in std::fs::read_dir(deps).into_iter().flatten().flatten() {{
            if entry.file_name().to_string_lossy().starts_with("libreg_core-") {{
                let _ = std::fs::write(entry.path(), "test mutation");
            }}
        }}
    }}
}}
"#,
            version = e.version,
            table = e.table,
            mac = e.mac,
        ),
    );
}

/// Failing tests, or `["<compile error>"]`.
fn verdict(text: &str, compiled: bool) -> Vec<String> {
    if !compiled {
        return vec!["<compile error>".into()];
    }
    TESTS
        .iter()
        .filter(|t| text.contains(&format!("test {t} ... FAILED")))
        .map(|t| t.to_string())
        .collect()
}

fn oracle(ws: &Path, scratch: &Path) -> Vec<String> {
    let copy = scratch.join("oracle");
    if copy.exists() {
        fs::remove_dir_all(&copy).unwrap();
    }
    let status = Command::new("cp")
        .arg("-R")
        .arg(ws)
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(copy.join("target"));
    let out = cargo(
        &copy,
        &["test", "-p", "app", "--offline", "--", "--test-threads=1"],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let compiled = !stderr.contains("could not compile");
    let result = verdict(&String::from_utf8_lossy(&out.stdout), compiled);
    fs::remove_dir_all(&copy).unwrap();
    result
}

struct Run {
    failed: Vec<String>,
    errors: String,
    state: String,
    fallback: Option<String>,
    hits: u64,
}

fn run(root: &Path, store: &Path) -> Run {
    let output = anneal(
        root,
        store,
        &[
            "test",
            "//ws:ws[test:unit:app]",
            "--exec-mode",
            "incremental",
            "--json",
            "-v",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{e}: {stdout}\n{}", String::from_utf8_lossy(&output.stderr)));
    let action = &report["actions"][0];
    assert_eq!(action["cache"], "none", "{report}");
    let text = format!("{stdout}{}", String::from_utf8_lossy(&output.stderr));
    let compiled = !text.contains("could not compile");
    let text = text.replace("\\n", "\n");
    let errors = text
        .lines()
        .filter(|l| l.contains("error"))
        .take(12)
        .collect::<Vec<_>>()
        .join("\n");
    Run {
        failed: verdict(&text, compiled),
        errors,
        state: action["cargo_test"]["state"]
            .as_str()
            .unwrap_or_default()
            .into(),
        fallback: action["cargo_test"]["fallback"].as_str().map(Into::into),
        hits: report["rustc"]["workspace_test_hits"].as_u64().unwrap_or(0),
    }
}

#[test]
fn hidden_build_script_and_macro_inputs_match_a_fresh_oracle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let ws = workspace(&root);
    let warm = if cloned(tmp.path()) {
        "dependencies"
    } else {
        "incremental"
    };
    let mut e = Expect::default();
    let mut log = Vec::new();
    let mut check = |step: &str, expect_state: Option<&str>| -> Run {
        let expected = oracle(&ws, &scratch);
        let got = run(&root, &store);
        log.push(format!(
            "{step}: state={} fallback={:?} hits={} failed={:?}",
            got.state, got.fallback, got.hits, got.failed
        ));
        assert_eq!(
            got.failed,
            expected,
            "{step}: anneal vs oracle\n{}\n{}",
            log.join("\n"),
            got.errors
        );
        if let Some(state) = expect_state {
            assert_eq!(got.state, state, "{step}\n{}", log.join("\n"));
        }
        assert_ne!(
            got.fallback.as_deref(),
            Some("unsupported Cargo dependency layout"),
            "{step}"
        );
        got
    };

    let cold = check("cold", Some("cold"));
    assert!(cold.failed.is_empty());
    write_app(&ws, e, "leaf");
    check("leaf edit", Some(warm));

    // `info` reads shared/version.rs without declaring it.
    write(&ws.join("shared/version.rs"), "2");
    write_app(&ws, e, "stale version");
    let stale = check("omitted script read, stale expectation", Some(warm));
    assert_eq!(stale.failed, ["version"]);
    e.version = 2;
    write_app(&ws, e, "version 2");
    check("omitted script read", Some(warm));
    write(&ws.join("shared/version.rs"), "1");
    e.version = 1;
    write_app(&ws, e, "version reverted");
    check("omitted script read reverted", Some(warm));

    // `table` has no directives and reads outside its package.
    write(&ws.join("shared/table.rs"), "20");
    write_app(&ws, e, "stale table");
    assert_eq!(check("outside read, stale", Some(warm)).failed, ["table"]);
    e.table = 20;
    write_app(&ws, e, "table 20");
    check("outside read", Some(warm));

    // The proc macro's undeclared input.
    write(&ws.join("macro_input.rs"), "6");
    write_app(&ws, e, "stale macro");
    assert_eq!(
        check("macro read, stale", Some(warm)).failed,
        ["macro_value"]
    );
    e.mac = 6;
    write_app(&ws, e, "macro 6");
    check("macro read", Some(warm));

    // A same-length edit an hour older than the checkpoint.
    let core = ws.join("crates/core/src/lib.rs");
    let before = fs::metadata(&core).unwrap().modified().unwrap();
    write_core(&ws, 8);
    fs::File::open(&core)
        .unwrap()
        .set_modified(before - std::time::Duration::from_secs(3600))
        .unwrap();
    e.base = 8;
    write_app(&ws, e, "backdated");
    check("backdated dependency edit", Some(warm));

    // A failed compile cannot publish state. Without a clone, the old
    // checkpoint was consumed by the transaction that failed.
    let repair = if warm == "dependencies" { warm } else { "cold" };
    write(
        &core,
        "pub fn version() -> u32 { info::VERSION }\npub const BASE: u32 = ;\n",
    );
    write_app(&ws, e, "failing");
    check("failed compile", None);
    write_core(&ws, 8);
    write_app(&ws, e, "repaired");
    check("repair", Some(repair));

    // The test poisons OUT_DIR and a registry rlib in the private target.
    write(&ws.join("poison.rs"), "1");
    write_app(&ws, e, "poison armed");
    check("poison armed", Some(warm));
    write(&ws.join("poison.rs"), "0");
    write_app(&ws, e, "poison disarmed");
    check("after poison", Some(warm));

    // A second path for an existing module (E0761), then its resolution.
    write(
        &ws.join("crates/other/src/lib.rs"),
        "mod inner;\npub const OTHER: u32 = inner::X;\n",
    );
    write(
        &ws.join("crates/other/src/inner.rs"),
        "pub const X: u32 = 3;\n",
    );
    write_app(&ws, e, "module added");
    check("added module", Some(warm));
    write(
        &ws.join("crates/core/src/extra.rs"),
        "pub const Y: u32 = 1;\n",
    );
    write(
        &ws.join("crates/core/src/extra/mod.rs"),
        "pub const Y: u32 = 2;\n",
    );
    write(
        &core,
        "mod extra;\npub fn version() -> u32 { info::VERSION }\n\
         pub const BASE: u32 = 8 + extra::Y - 1;\npub const MAC: u32 = mac::value!();\n",
    );
    check("conflicting module paths", None);
    fs::remove_file(ws.join("crates/core/src/extra/mod.rs")).unwrap();
    check("conflict resolved", Some(repair));

    // Finally an omitted read after all of the above.
    write(&ws.join("shared/version.rs"), "3");
    e.version = 3;
    write_app(&ws, e, "version 3");
    let last = check("omitted script read after additions", Some(warm));
    eprintln!("{}", log.join("\n"));
    if warm == "dependencies" && std::env::var_os("ANNEAL_CONFIDENCE_CARGO_BIN").is_none() {
        // Cargo reran both scripts and rebuilt their dependents; unchanged
        // libraries came back from the compiler cache (an undeclared host
        // toolchain has no cache key, so it recompiles them instead).
        assert!(last.hits > 0, "{}", log.join("\n"));
    }
}
