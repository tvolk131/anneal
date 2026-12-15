//! Fetch mode (§FOD): a workspace with a committed `Cargo.lock` but **no** `vendor/`
//! builds by hash-pinned-fetching its crates.io dependencies — natively in the
//! executor (embedded Mozilla roots; no curl, no sandbox, no host trust
//! configuration) — and assembling a vendor tree in-sandbox. No pre-vendoring
//! required.
//!
//! These tests download from static.crates.io. The first is **gated, not
//! ignored**: it runs whenever `ANNEAL_NETWORK_TESTS=1` is set, so a networked
//! CI lane actually exercises fetch mode (it silently rotted once behind a
//! plain `#[ignore]`). The heavier transitive test stays `#[ignore]`d:
//!   ANNEAL_NETWORK_TESTS=1 cargo test -p anneal-analysis --test cargo_fetch
//!   cargo test -p anneal-analysis --test cargo_fetch -- --ignored

use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, Label, OptLevel, Platform};
use anneal_exec::LocalExecutor;
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

#[test]
fn fetch_mode_builds_a_registry_dep_offline() {
    // Network-gated rather than #[ignore]d — see the module docs.
    if std::env::var_os("ANNEAL_NETWORK_TESTS").is_none() {
        eprintln!("skipping: set ANNEAL_NETWORK_TESTS=1 to run network-gated fetch tests");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncfg-if = \"=1.0.0\"\n",
    )
    .unwrap();
    // Use cfg-if at item level so the dep is genuinely compiled and linked.
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "cfg_if::cfg_if! { if #[cfg(unix)] { pub fn platform() -> &'static str { \"unix\" } } \
         else { pub fn platform() -> &'static str { \"other\" } } }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    // Committed-lockfile case: generate Cargo.lock, and deliberately do NOT vendor.
    let ok = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo available")
        .success();
    assert!(ok, "cargo generate-lockfile failed");
    assert!(
        !ws.join("vendor").exists(),
        "this exercises the no-vendor fetch path"
    );

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&Label::parse("//ws:ws").unwrap())
        .unwrap();
    let actions: Vec<_> = g.actions().cloned().collect();

    // A target-scoped fixed-output fetch action must have been emitted for cfg-if.
    assert!(
        actions
            .iter()
            .any(|a| a.name() == "cargo_workspace fetch //ws:ws cfg-if-1.0.0"),
        "expected a target-scoped fetch action for cfg-if; got {:?}",
        actions.iter().map(|a| a.name()).collect::<Vec<_>>()
    );

    // Run the whole graph: fetch (network, hash-verified) → vendor-assemble → build offline.
    // (`results` is index-aligned with `actions`.)
    let results = exec.execute_graph(&actions).unwrap();
    assert!(
        results.iter().all(|r| r.success()),
        "every action (fetch + build) should succeed"
    );

    // The build produced the member's rlib (proving the offline build linked the
    // hash-pinned-fetched dependency).
    let build_idx = actions
        .iter()
        .position(|a| a.name().starts_with("cargo_workspace build"))
        .unwrap();
    assert!(
        results[build_idx]
            .outputs
            .keys()
            .any(|k| k.contains("libmylib.rlib")),
        "build should declare+capture libmylib.rlib; got {:?}",
        results[build_idx].outputs.keys().collect::<Vec<_>>()
    );
}

/// Stresses the two assembly assumptions that the trivial cfg-if case can't: many real
/// crates with **transitive** deps, all assembled into vendor dirs we name
/// `<name>-<version>` (cargo vendor uses bare `<name>` for single-version crates — this
/// proves cargo reads identity from the inner Cargo.toml, not the folder name), each with
/// an **empty `files` map** in `.cargo-checksum.json` (cargo vendor writes the full
/// per-file map — this proves cargo accepts an empty one at build time).
#[test]
#[ignore = "network: downloads serde_json + its transitive deps from static.crates.io"]
fn fetch_mode_builds_a_transitive_dep_tree_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ws = root.join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde_json = \"1\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn to_json() -> String { serde_json::json!({\"a\": 1, \"b\": [2, 3]}).to_string() }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    let ok = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo available")
        .success();
    assert!(ok, "cargo generate-lockfile failed");
    assert!(!ws.join("vendor").exists());

    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&Label::parse("//ws:ws").unwrap())
        .unwrap();
    let actions: Vec<_> = g.actions().cloned().collect();

    // serde_json pulls several transitive deps (serde, itoa, ryu, …) → multiple fetches.
    let fetches = actions
        .iter()
        .filter(|a| a.name().starts_with("cargo_workspace fetch"))
        .count();
    assert!(
        fetches >= 3,
        "expected several transitive fetch actions, got {fetches}"
    );

    let results = exec.execute_graph(&actions).unwrap();
    assert!(
        results.iter().all(|r| r.success()),
        "every action (fetches + assemble + offline build) should succeed"
    );
    let build_idx = actions
        .iter()
        .position(|a| a.name().starts_with("cargo_workspace build"))
        .unwrap();
    assert!(results[build_idx]
        .outputs
        .keys()
        .any(|k| k.contains("libmylib.rlib")));
}

const SAMPLE_CFG_IF_LOCK: &str = r#"version = 3

[[package]]
name = "cfg-if"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "baf1de4339761588bc0619e3cbc0120ee582ebb74b53b4efbf79117bd2da40fd"

[[package]]
name = "mylib"
version = "0.1.0"
dependencies = ["cfg-if"]
"#;

#[test]
fn fetch_mode_preserves_repo_cargo_config_on_the_consumer() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
    std::fs::create_dir_all(ws.join(".cargo")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/Cargo.toml"),
        "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncfg-if = \"1.0.0\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("mylib/src/lib.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    std::fs::write(ws.join("Cargo.lock"), SAMPLE_CFG_IF_LOCK).unwrap();
    std::fs::write(
        ws.join(".cargo/config.toml"),
        "[env]\nREPO_SETTING = \"kept\"\n\n[build]\nrustflags = [\"--cfg\", \"repo_flag\"]\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    let graph = load_package(root, "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&Label::parse("//ws:ws").unwrap())
        .unwrap();

    let build = g
        .actions()
        .find(|a| a.name().starts_with("cargo_workspace build"))
        .expect("build action");
    let input = build
        .inputs()
        .get(".cargo/config.toml")
        .expect("merged config input");
    let anneal_action::InputSource::Blob(digest) = input.source else {
        panic!("expected blob input for merged cargo config");
    };
    let text = String::from_utf8(exec.cas().get(&digest).unwrap().unwrap()).unwrap();
    assert!(
        text.contains("REPO_SETTING = \"kept\""),
        "merged config must preserve [env]:\n{text}"
    );
    assert!(
        text.contains("repo_flag"),
        "merged config must preserve [build] rustflags:\n{text}"
    );
    assert!(
        text.contains("replace-with = \"vendored-sources\"")
            && text.contains("directory = \"vendor\""),
        "merged config must include vendored-sources replacement:\n{text}"
    );
}

#[test]
fn two_cargo_workspaces_sharing_a_crate_get_distinct_fetch_names_and_same_cache_key() {
    let tmp = tempfile::tempdir().unwrap();
    for pkg in ["a", "b"] {
        let ws = tmp.path().join(pkg);
        std::fs::create_dir_all(ws.join("mylib/src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"mylib\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("mylib/Cargo.toml"),
            "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\ncfg-if = \"1.0.0\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("mylib/src/lib.rs"),
            "pub fn ok() -> bool { true }\n",
        )
        .unwrap();
        std::fs::write(ws.join("Cargo.lock"), SAMPLE_CFG_IF_LOCK).unwrap();
        std::fs::write(
            ws.join("BUILD"),
            format!("cargo_workspace(name = \"{pkg}\")\n"),
        )
        .unwrap();
    }
    std::fs::write(
        tmp.path().join("BUILD"),
        "genrule(name = \"both\", deps = [\"//a:a\", \"//b:b\"], outs = [\"ok.txt\"], cmd = \"echo ok > $(OUTS)\")\n",
    )
    .unwrap();

    let root = tmp.path();
    let registry = builtin_rules();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    let graph =
        anneal_loader::load_closure(root, &Label::parse("//:both").unwrap(), &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&Label::parse("//:both").unwrap())
        .unwrap();

    let fetch_a = g
        .actions()
        .find(|a| a.name() == "cargo_workspace fetch //a:a cfg-if-1.0.0")
        .expect("fetch action for //a:a");
    let fetch_b = g
        .actions()
        .find(|a| a.name() == "cargo_workspace fetch //b:b cfg-if-1.0.0")
        .expect("fetch action for //b:b");
    assert_ne!(fetch_a.name(), fetch_b.name());
    assert_eq!(
        anneal_action::action_digest(fetch_a),
        anneal_action::action_digest(fetch_b),
        "distinctly-named fetch actions for the same crate must share the same FOD cache key"
    );
    let unpack_key = |pkg: &str| {
        let mut unpack = g
            .actions()
            .find(|a| a.name() == format!("cargo_workspace unpack //{pkg}:{pkg} cfg-if-1.0.0"))
            .unwrap()
            .clone();
        assert_eq!(unpack.inputs().len(), 1);
        unpack
            .resolve_outputs_with(|_, _| Some(anneal_core::Digest::of(b"same archive")))
            .unwrap();
        anneal_action::action_digest(&unpack)
    };
    assert_eq!(unpack_key("a"), unpack_key("b"));
}

fn seed_crate_archive(
    root: &std::path::Path,
    exec: &LocalExecutor,
    name: &str,
    patch: u8,
) -> anneal_core::Digest {
    let base = format!("{name}-1.0.{patch}");
    let dir = root.join(&base);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = {name:?}\nversion = \"1.0.{patch}\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        format!("pub const VALUE: u8 = {patch}; // {name}\n"),
    )
    .unwrap();
    let tar = std::process::Command::new("tar")
        .current_dir(root)
        .env("COPYFILE_DISABLE", "1")
        .args(["czf", "-", &base])
        .output()
        .unwrap();
    assert!(tar.status.success());
    exec.cas().put(&tar.stdout).unwrap()
}

fn write_two_dep_lock(
    ws: &std::path::Path,
    left: anneal_core::Digest,
    patch: u8,
    right: anneal_core::Digest,
) {
    std::fs::write(
        ws.join("Cargo.lock"),
        format!(
            r#"version = 4
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["left", "right"]
[[package]]
name = "left"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{left}"
[[package]]
name = "right"
version = "1.0.{patch}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{right}"
"#
        ),
    )
    .unwrap();
}

/// Seed the fixed-output cache so the real scheduler, tar, and offline Cargo
/// run even in lanes without registry access.
#[test]
fn package_trees_reuse_unchanged_pins_and_recover_independently() {
    use anneal_core::Digest;
    use std::fs;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap().jobs(4);
    let left = seed_crate_archive(root, &exec, "left", 0);
    let first = seed_crate_archive(root, &exec, "right", 0);
    let second = seed_crate_archive(root, &exec, "right", 1);
    let broken = exec.cas().put(b"truncated archive").unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join(".cargo")).unwrap();
    fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
left = "1"
right = "1"
"#,
    )
    .unwrap();
    // A build script sees real package files, but cannot modify or add to a
    // shared mount. Exercise this in the actual Cargo sandbox.
    fs::write(
        ws.join("build.rs"),
        r#"fn main() {
        #[cfg(target_os = "linux")]
        {
            let root = std::path::Path::new("vendor/left-1.0.0");
            assert!(root.join("Cargo.toml").is_file());
            assert!(std::fs::write(root.join("Cargo.toml"), "changed").is_err());
            assert!(std::fs::write(root.join("extra"), "changed").is_err());
            assert!(std::fs::create_dir("vendor/undeclared").is_err());
            assert_eq!(std::fs::read_dir("vendor").unwrap().count(), 2);
        }
    }"#,
    )
    .unwrap();

    let registry = builtin_rules();
    let cfg = Configuration::new(Platform::new("host", "host"), AxisValues::default());
    let label = Label::parse("//ws:ws").unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        r#"
        pub const VALUE: u8 = left::VALUE + right::VALUE;
        pub const SETTING: &str = env!("SETTING");
    "#,
    )
    .unwrap();
    let mut previous = None;
    let mut run = |patch: u8, right: Digest, setting: &str| {
        fs::write(
            ws.join(".cargo/config.toml"),
            format!("[env]\nSETTING = {setting:?}\n"),
        )
        .unwrap();
        write_two_dep_lock(&ws, left, patch, right);
        let graph = load_package(root, "ws", &registry).unwrap();
        let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap();
        let actions = anneal_analysis::demanded_actions(&analyzed, &label, false);
        let results = exec.execute_graph(&actions).unwrap();
        let find = |prefix: &str| {
            &results[actions
                .iter()
                .position(|a| a.name().starts_with(prefix))
                .unwrap()]
        };
        let a = find("cargo_workspace unpack //ws:ws left-");
        let b = find("cargo_workspace unpack //ws:ws right-");
        let build = find("cargo_workspace build");
        assert!(a.success(), "{:?}", a.failure_output);
        if right == broken {
            assert!(!b.success() && b.outputs.is_empty());
            assert!(build
                .skipped_dependency
                .as_deref()
                .unwrap()
                .contains("unpack"));
        } else {
            for r in &results {
                assert!(r.success(), "{:?}", r.failure_output);
            }
            if !build.cache_hit {
                if let Some(previous) = previous.replace(build.outputs.clone()) {
                    assert_ne!(
                        previous, build.outputs,
                        "config and pin edits must affect the library"
                    );
                }
                // Compare each new result with Cargo at the same sandbox path,
                // without a target tree or compiler-cache access.
                let mut clean = actions
                    .iter()
                    .find(|a| a.name().starts_with("cargo_workspace build"))
                    .unwrap()
                    .clone();
                clean
                    .resolve_outputs_with(|producer, name| {
                        find(producer).outputs.get(name).copied()
                    })
                    .unwrap();
                let rebuilt = exec.run_warm_uncached(&clean, true).unwrap();
                assert!(rebuilt.success(), "{:?}", rebuilt.failure_output);
                assert_eq!(build.outputs, rebuilt.outputs);
            }
        }
        (a.cache_hit, b.cache_hit, build.cache_hit)
    };
    assert_eq!(run(0, broken, "a"), (false, false, false));
    assert_eq!(run(0, broken, "a"), (true, false, false));
    assert_eq!(run(0, first, "a"), (true, false, false));
    assert_eq!(run(0, first, "b"), (true, true, false));
    assert_eq!(run(1, second, "b"), (true, false, false));
    assert_eq!(run(1, second, "b"), (true, true, true));
    let child = Digest::of(b"pub const VALUE: u8 = 0; // left\n");
    assert!(exec.cas().remove_blob(&child).unwrap());
    assert_eq!(run(1, second, "b"), (false, true, true));
    assert!(exec.cas().has(&child));
    assert!(!ws.join("vendor").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn package_trees_warm_tests_reuse_mac_vendor() {
    use anneal_core::{Digest, ExecMode};
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap().jobs(4);
    let left = seed_crate_archive(root, &exec, "left", 0);
    let first = seed_crate_archive(root, &exec, "right", 0);
    let second = seed_crate_archive(root, &exec, "right", 1);

    let ws = root.join("ws");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", warm_tests = True)\n",
    )
    .unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nleft = \"1\"\nright = \"1\"\n",
    )
    .unwrap();

    let registry = builtin_rules();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    );
    let label = Label::parse("//ws:ws[test:unit:app]").unwrap();

    let run =
        |run_id: u32, patch: u8, right: Digest, expected_sum: u8, expected_ino: Option<u64>| {
            write_two_dep_lock(&ws, left, patch, right);
            fs::write(
                ws.join("src/lib.rs"),
                format!(
                    r#"
pub const RUN: u32 = {run_id};
pub const SUM: u8 = left::VALUE + right::VALUE;

#[cfg(test)]
mod tests {{
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    #[test]
    fn vendor_isolation_and_reuse() {{
        assert_eq!(super::RUN, {run_id});
        assert_eq!(super::SUM, {expected_sum});
        assert_eq!(fs::read_dir("vendor").unwrap().count(), 2);
        assert!(Path::new("vendor/right-1.0.{patch}").is_dir());
        let expected_ino: Option<u64> = {expected_ino:?};
        if let Some(ino) = expected_ino {{
            assert_eq!(
                fs::metadata("vendor/left-1.0.0/src/lib.rs").unwrap().ino(),
                ino
            );
        }}
        for err in [
            fs::write("vendor/left-1.0.0/Cargo.toml", "changed").unwrap_err(),
            fs::write("vendor/left-1.0.0/extra", "changed").unwrap_err(),
            fs::create_dir("vendor/undeclared").unwrap_err(),
        ] {{
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        }}
        assert!(!Path::new("target/test-leak").exists());
        assert!(!Path::new("scratch-leak").exists());
        fs::create_dir_all("target").unwrap();
        fs::write("target/test-leak", "leaked").unwrap();
        fs::write("scratch-leak", "leaked").unwrap();
    }}
}}
"#
                ),
            )
            .unwrap();

            let graph = load_package(root, "ws", &registry).unwrap();
            let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
                .analyze(&label)
                .unwrap();
            let actions = anneal_analysis::demanded_actions(&analyzed, &label, true);
            let test_idx = actions
                .iter()
                .position(|a| a.is_test())
                .expect("test action");
            let test_action = &actions[test_idx];
            assert!(test_action.states().is_empty());
            assert_eq!(
                test_action
                    .env()
                    .get("ANNEAL_TEST_VENDOR")
                    .map(String::as_str),
                Some("1")
            );
            let results = exec.execute_graph(&actions).unwrap();
            for r in &results {
                assert!(r.success(), "{:?}", r.failure_output);
            }
            let test = &results[test_idx];
            assert_eq!(
                test.test_exit_code,
                Some(0),
                "{}",
                String::from_utf8_lossy(
                    &exec
                        .cas()
                        .get(&test.outputs[anneal_exec::TEST_RESULT_OUTPUT])
                        .unwrap()
                        .unwrap()
                )
            );
            assert!(
                !results[test_idx].cache_hit,
                "changed source must execute test"
            );
        };

    let cached_vendor = || {
        let mut slots: Vec<_> = fs::read_dir(root.join(".anneal/local/warm"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.join("vendor").is_dir())
            .collect();
        assert_eq!(slots.len(), 1, "expected one warm vendor slot: {slots:?}");
        let slot = slots.pop().unwrap();
        let entries: Vec<_> = fs::read_dir(&slot)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["vendor"]);
        slot.join("vendor")
    };

    // 1. Cold run populates .anneal/local/warm/<key>/vendor.
    run(1, 0, first, 0, None);
    let vendor = cached_vendor();
    let cached_left = vendor.join("left-1.0.0/src/lib.rs");
    let ino1 = fs::metadata(&cached_left).unwrap().ino();

    // 2. Changed source reuses the exact same vendor inode, stays read-only in
    //    Seatbelt, and sees no target/scratch leaked from run 1.
    run(2, 0, first, 0, Some(ino1));
    assert_eq!(fs::metadata(&cached_left).unwrap().ino(), ino1);

    // 3. A same-length edit with restored mode and mtime changes ctime.
    let modified = fs::metadata(&cached_left).unwrap().modified().unwrap();
    fs::set_permissions(&cached_left, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&cached_left, "pub const VALUE: u8 = 9; // left\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&cached_left)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::set_permissions(&cached_left, fs::Permissions::from_mode(0o444)).unwrap();
    run(3, 0, first, 0, None);
    assert_eq!(
        fs::read_to_string(&cached_left).unwrap(),
        "pub const VALUE: u8 = 0; // left\n"
    );

    // 4. Repinning right replaces the cached vendor tree and tests against 1.0.1.
    run(4, 1, second, 1, None);
    assert!(vendor.join("right-1.0.1").is_dir());
    assert!(!vendor.join("right-1.0.0").exists());
    assert!(!ws.join("vendor").exists());
}
