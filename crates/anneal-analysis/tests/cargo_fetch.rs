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
fn fetch_mode_preserves_repo_cargo_config_in_merged_vendor_input() {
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

    let vendor = g
        .actions()
        .find(|a| a.name().starts_with("cargo_workspace vendor"))
        .expect("vendor action");
    let input = vendor
        .inputs()
        .get(".anneal-cargo/config.toml")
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
}
