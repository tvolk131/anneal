//! Offline integration tests for first-use onboarding, honest readiness,
//! pnpm/lockfile/uv-wheel blocker diagnostics, and safety invariants.
//!
//! Safety invariants asserted throughout:
//! - Intentional opt-in: read-only commands (`init --dry-run`, `doctor`,
//!   `toolchain doctor`) never write files, never run project scripts, and never
//!   execute discovered tools.
//! - No false readiness: `verify_ready` is `false` whenever lockfiles, toolchains,
//!   or pnpm versions block verification.
//! - No unsolicited host trust: `provider = "host"` is never enabled implicitly
//!   and `local_only_host_trust` never appears in `toolchain doctor`'s safe `plan`.

mod common;

use common::write_file;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const ANNEAL: &str = env!("CARGO_BIN_EXE_anneal");

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let p = entry.unwrap().path();
            if p.file_name().and_then(|s| s.to_str()) == Some(".anneal") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.clone(), fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn run_anneal(
    root: &Path,
    store: &Path,
    home: &Path,
    manifest: Option<&Path>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(ANNEAL);
    cmd.env("ANNEAL_STORE_DIR", store)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("ANNEAL_TOOLCHAIN_CACHE", home.join("toolchains"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .env_remove("ANNEAL_TOOLCHAIN_MANIFEST");
    if let Some(m) = manifest {
        cmd.env("ANNEAL_TOOLCHAIN_MANIFEST", m);
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn parse_json(out: &Output, ctx: &str) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "{ctx}: invalid JSON ({e}):\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn assert_ok_json(out: &Output, ctx: &str) -> Value {
    assert!(
        out.status.success(),
        "{ctx} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_json(out, ctx)
}

#[test]
fn pnpm_version_mismatch_surfaces_in_toolchain_doctor_doctor_and_init_without_execution() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Non-executable fake Nix pnpm/node layout — proves zero execution of discovered tools.
    let fake_tc = tmp.path().join("fake-tc");
    write_file(&fake_tc, "installed/bin/node", "never execute node\n");
    write_file(&fake_tc, "installed/bin/npm", "never execute npm\n");
    write_file(&fake_tc, "installed/bin/pnpm", "never execute pnpm\n");
    write_file(
        &fake_tc,
        "installed/package.json",
        r#"{"name": "pnpm", "version": "11.1.2"}"#,
    );
    let manifest = fake_tc.join("manifest.json");
    fs::write(
        &manifest,
        serde_json::json!({
            "version": 1,
            "toolchains": {
                "node": {
                    "read_only_roots": [fake_tc.join("installed")],
                    "tools": {
                        "node": fake_tc.join("installed/bin/node"),
                        "npm": fake_tc.join("installed/bin/npm"),
                        "pnpm": fake_tc.join("installed/bin/pnpm")
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Modeled on ofetch / antfu-ni / vueuse:
    // - root pins pnpm@10.20.0
    // - test/fixtures/old/package.json pins pnpm@8 (must NOT trigger false conflict)
    // - examples/sub/package.json pins pnpm@9.0.0 without its own lockfile (must NOT conflict)
    write_file(
        &root,
        "package.json",
        r#"{
  "name": "demo-pnpm",
  "packageManager": "pnpm@10.20.0",
  "scripts": {
    "test": "node --test"
  }
}"#,
    );
    write_file(
        &root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    write_file(
        &root,
        "test/fixtures/old/package.json",
        r#"{"name": "fixture", "packageManager": "pnpm@8"}"#,
    );
    write_file(
        &root,
        "examples/sub/package.json",
        r#"{"name": "example", "packageManager": "pnpm@9.0.0"}"#,
    );

    let before = snapshot_tree(&root);

    // 1. `anneal init --dry-run --json`
    let prop = assert_ok_json(
        &run_anneal(
            &root,
            &store,
            &home,
            Some(&manifest),
            &["init", "--dry-run", "--json"],
        ),
        "init --dry-run --json",
    );
    assert_eq!(prop["report"]["verify_ready"], false, "{prop:#}");
    let gaps = prop["report"]["remaining_gaps"].as_array().unwrap();
    assert!(
        gaps.iter().any(|g| g["category"] == "pnpm_version"
            && g["summary"].as_str().unwrap().contains("pnpm@10.20.0")
            && g["action"].as_str().unwrap().contains("node")),
        "expected pnpm_version gap referencing node toolchain: {gaps:#?}"
    );
    assert!(
        !gaps.iter().any(|g| g["category"] == "toolchain"
            && g["summary"].as_str().unwrap().contains("Conflicting")),
        "fixture/example packageManager pins must not create false conflicts: {gaps:#?}"
    );
    let pnpm_hint = prop["toolchains"]["hints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["preset"] == "pnpm")
        .expect("pnpm hint");
    assert!(
        !pnpm_hint["command"]
            .as_str()
            .unwrap()
            .contains("anneal toolchain add pnpm"),
        "pnpm_workspace hint must not mislead user into standalone `anneal toolchain add pnpm`: {pnpm_hint:#}"
    );

    // 2. `anneal toolchain doctor --json` detects `pnpm_version_mismatch` without false conflicts.
    let td_out = run_anneal(
        &root,
        &store,
        &home,
        Some(&manifest),
        &["toolchain", "doctor", "--json"],
    );
    let td = parse_json(&td_out, "toolchain doctor");
    let diags = td["diagnostics"].as_array().unwrap();
    assert!(
        diags.iter().any(|d| d["code"] == "pnpm_version_mismatch"
            && d["message"].as_str().unwrap().contains("pnpm@10.20.0")
            && d["message"].as_str().unwrap().contains("pnpm@11.1.2")),
        "expected pnpm_version_mismatch in toolchain doctor: {td:#}"
    );
    assert!(
        !diags.iter().any(|d| d["code"] == "version_hints_conflict"),
        "fixture/example pins must not cause version_hints_conflict: {td:#}"
    );
    for step in td["plan"].as_array().unwrap() {
        assert_ne!(step["effect"], "local_only_host_trust", "{step}");
    }

    // 3. Pre-init `anneal doctor --json` also surfaces `pnpm_version_mismatch` and writes nothing.
    let pre_doc = parse_json(
        &run_anneal(&root, &store, &home, Some(&manifest), &["doctor", "--json"]),
        "pre-init doctor",
    );
    assert_eq!(pre_doc["verify_ready"], false, "{pre_doc:#}");
    assert!(
        pre_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "pnpm_version_mismatch"),
        "expected pre-init doctor blocker for pnpm mismatch: {pre_doc:#}"
    );
    assert_eq!(
        before,
        snapshot_tree(&root),
        "read-only checks must not write"
    );

    // 4. Post-init `anneal doctor --json`: `verify_ready == false`, blocker present,
    //    alignment step precedes `anneal verify`, and `anneal.toml` never enables host trust.
    let init_out = run_anneal(&root, &store, &home, Some(&manifest), &["init"]);
    assert!(init_out.status.success(), "{init_out:?}");
    let toml_text = fs::read_to_string(root.join("anneal.toml")).unwrap();
    assert!(
        !toml_text.lines().any(|l| l.trim() == "provider = \"host\""),
        "init must never uncomment provider = \"host\":\n{toml_text}"
    );
    assert!(
        !toml_text.contains("anneal toolchain add pnpm 10.20.0"),
        "anneal.toml must not advise standalone `anneal toolchain add pnpm` for pnpm_workspace:\n{toml_text}"
    );

    let post_doc = parse_json(
        &run_anneal(&root, &store, &home, Some(&manifest), &["doctor", "--json"]),
        "post-init doctor",
    );
    assert_eq!(post_doc["verify_ready"], false, "{post_doc:#}");
    assert!(
        post_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "pnpm_version_mismatch"),
        "expected post-init doctor pnpm_version_mismatch blocker: {post_doc:#}"
    );
    let steps: Vec<&str> = post_doc["next_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let align_count = steps.iter().filter(|s| s.contains("pnpm@10.20.0")).count();
    assert_eq!(
        align_count, 1,
        "pnpm alignment guidance should not be duplicated in doctor next_steps: {steps:#?}"
    );
    let align_pos = steps
        .iter()
        .position(|s| s.contains("pnpm@10.20.0"))
        .expect("alignment step in doctor next_steps");
    let verify_pos = steps
        .iter()
        .position(|s| s.starts_with("Run ") && s.contains("anneal verify"))
        .expect("verify step in doctor next_steps");
    assert!(
        align_pos < verify_pos,
        "pnpm alignment must come before verify: {steps:#?}"
    );
}

#[test]
fn pinned_node_without_pnpm_diagnoses_node_missing_pnpm_without_infinite_loop() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();

    write_file(
        &root,
        "BUILD",
        "pnpm_workspace(name = \"web\", scripts = {\"test\": {\"kind\": \"test\"}})\n",
    );
    write_file(&root, "package.json", r#"{"name": "web"}"#);
    write_file(
        &root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    write_file(&root, ".node-version", "22.14.0\n");
    write_file(
        &root,
        "anneal.toml",
        r#"[toolchains.node]
format = "tar"
tools = { node = "bin/node", npm = "bin/npm", npx = "bin/npx" }
url = "https://nodejs.org/dist/v22.14.0/node-v22.14.0-darwin-arm64.tar.gz"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
"#,
    );

    let td_out = run_anneal(
        &root,
        &store,
        &home,
        None,
        &["toolchain", "doctor", "--json"],
    );
    assert_eq!(td_out.status.code(), Some(1));
    let td = parse_json(&td_out, "toolchain doctor");
    assert_eq!(td["ready"], false, "{td:#}");
    let diags = td["diagnostics"].as_array().unwrap();
    assert!(
        diags.iter().any(|d| d["code"] == "node_missing_pnpm"),
        "expected node_missing_pnpm diagnostic: {td:#}"
    );
    let plan: Vec<&str> = td["plan"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["run"].as_str())
        .collect();
    assert!(
        !plan
            .iter()
            .any(|cmd| cmd.starts_with("anneal toolchain add node")
                || cmd.starts_with("anneal toolchain sync --apply")),
        "must not loop user back into `anneal toolchain add node` which omits pnpm: {plan:#?}"
    );
    for s in td["plan"].as_array().unwrap() {
        assert_ne!(s["effect"], "local_only_host_trust", "{s}");
    }

    let doc = parse_json(
        &run_anneal(&root, &store, &home, None, &["doctor", "--json"]),
        "doctor",
    );
    assert_eq!(doc["verify_ready"], false, "{doc:#}");
    assert!(
        doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "node_missing_pnpm"),
        "expected doctor blocker node_missing_pnpm: {doc:#}"
    );
}

#[test]
fn absent_lockfiles_and_gitignore_traps_surface_ordered_steps_across_ecosystems() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let manifest = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").map(PathBuf::from);

    // A. Rust library missing Cargo.lock with Cargo.lock in .gitignore
    let rust_ws = tmp.path().join("rust-lib");
    write_file(&rust_ws, ".gitignore", "target/\n/Cargo.lock\n");
    write_file(
        &rust_ws,
        "Cargo.toml",
        "[package]\nname = \"demo-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(&rust_ws, "src/lib.rs", "pub fn one() -> u8 { 1 }\n");

    let pre_doc = parse_json(
        &run_anneal(
            &rust_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["doctor", "--json"],
        ),
        "rust pre-init doctor",
    );
    assert_eq!(pre_doc["verify_ready"], false, "{pre_doc:#}");
    assert!(
        pre_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "cargo_missing_lockfile"),
        "{pre_doc:#}"
    );

    assert!(
        run_anneal(&rust_ws, &store, &home, manifest.as_deref(), &["init"])
            .status
            .success()
    );
    let post_doc = assert_ok_json(
        &run_anneal(
            &rust_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["doctor", "--json"],
        ),
        "rust post-init doctor",
    );
    assert_eq!(post_doc["ok"], true);
    assert_eq!(post_doc["verify_ready"], false, "{post_doc:#}");
    assert!(
        post_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "cargo_missing_lockfile"),
        "{post_doc:#}"
    );
    let steps: Vec<&str> = post_doc["next_steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let lock_pos = steps
        .iter()
        .position(|s| s.contains("cargo generate-lockfile") && s.contains(".gitignore"))
        .expect("cargo generate-lockfile + .gitignore in doctor next_steps");
    let verify_pos = steps
        .iter()
        .position(|s| {
            s.starts_with("Run first managed verification:") && s.contains("anneal verify")
        })
        .expect("verify step");
    assert!(lock_pos < verify_pos, "{steps:#?}");

    // B. Unlocked Node package with wildcard `*-lock.*` in `.gitignore`
    let node_ws = tmp.path().join("node-unlocked");
    write_file(&node_ws, ".gitignore", "node_modules/\n*-lock.*\n");
    write_file(
        &node_ws,
        "package.json",
        r#"{"name": "kleur-like", "scripts": {"test": "node --test"}}"#,
    );
    let node_init = assert_ok_json(
        &run_anneal(
            &node_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["init", "--dry-run", "--json"],
        ),
        "node unlocked init",
    );
    assert_eq!(node_init["report"]["verify_ready"], false);
    let node_steps = node_init["report"]["next_steps"].to_string();
    assert!(
        node_steps.contains("npm install --package-lock-only") && node_steps.contains(".gitignore"),
        "expected lockfile + .gitignore next_step elevated when creates_build=false: {node_steps}"
    );
    let human_init = run_anneal(
        &node_ws,
        &store,
        &home,
        manifest.as_deref(),
        &["init", "--dry-run"],
    );
    let human_stdout = String::from_utf8_lossy(&human_init.stdout);
    assert!(
        human_stdout.contains("next steps:")
            && human_stdout.contains("npm install --package-lock-only"),
        "human init --dry-run must print next steps even when creates_build=false:\n{human_stdout}"
    );
    let node_doc = parse_json(
        &run_anneal(
            &node_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["doctor", "--json"],
        ),
        "node unlocked doctor",
    );
    assert_eq!(node_doc["verify_ready"], false);
    assert!(
        node_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "unconfigured_missing_lockfile"),
        "{node_doc:#}"
    );

    // C. Unlocked Python repo with `uv.lock` in `.gitignore`
    let py_ws = tmp.path().join("py-unlocked");
    write_file(&py_ws, ".gitignore", "__pycache__/\nuv.lock\n");
    write_file(
        &py_ws,
        "pyproject.toml",
        "[project]\nname = \"sqlite-like\"\nversion = \"0.1.0\"\n",
    );
    let py_init = assert_ok_json(
        &run_anneal(
            &py_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["init", "--dry-run", "--json"],
        ),
        "python unlocked init",
    );
    assert_eq!(py_init["report"]["verify_ready"], false);
    let py_steps = py_init["report"]["next_steps"].to_string();
    assert!(
        py_steps.contains("uv lock") && py_steps.contains(".gitignore"),
        "expected uv lock + .gitignore in python next_steps: {py_steps}"
    );
    let py_td = assert_ok_json(
        &run_anneal(
            &py_ws,
            &store,
            &home,
            manifest.as_deref(),
            &["toolchain", "doctor", "--json"],
        ),
        "python unlocked toolchain doctor",
    );
    assert!(
        py_td["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "uv_lock_missing"),
        "expected uv_lock_missing instead of no_targets: {py_td:#}"
    );
}

#[test]
fn skipped_pnpm_root_suppresses_member_noise_and_guides_oneshot_test_script() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Modeled on trpc/trpc: root has pnpm-lock.yaml + pnpm-workspace.yaml,
    // but only bare watch-mode `vitest`, plus unlocked `examples/*` members.
    write_file(
        &root,
        "package.json",
        r#"{"name": "trpc-like", "scripts": {"test": "vitest"}}"#,
    );
    write_file(
        &root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    write_file(
        &root,
        "pnpm-workspace.yaml",
        "packages:\n  - 'packages/*'\n  - 'examples/*'\n",
    );
    write_file(
        &root,
        "examples/demo/package.json",
        r#"{"name": "demo-example"}"#,
    );

    let prop = assert_ok_json(
        &run_anneal(&root, &store, &home, None, &["init", "--dry-run", "--json"]),
        "trpc-like init",
    );
    let notes = prop["notes"].as_array().unwrap();
    assert!(
        !notes
            .iter()
            .any(|n| n.as_str().unwrap().contains("examples/demo")),
        "enclosing skipped pnpm workspace member must not emit spurious lockfile noise: {notes:#?}"
    );
    let next_steps = prop["report"]["next_steps"].to_string();
    assert!(
        next_steps.contains("vitest run"),
        "expected concrete one-shot vitest guidance in next_steps: {next_steps}"
    );

    let doc = parse_json(
        &run_anneal(&root, &store, &home, None, &["doctor", "--json"]),
        "trpc-like doctor",
    );
    assert!(
        doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "unconfigured_watch_mode_script"),
        "{doc:#}"
    );
}

#[test]
fn python_uv_lock_reports_all_sdist_git_and_missing_wheel_blockers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Modeled on mcp-python-sdk / litestar: multiple blockers in one uv.lock.
    write_file(
        &root,
        "pyproject.toml",
        "[project]\nname = \"multi-block\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &root,
        "uv.lock",
        r#"version = 1
revision = 3

[[package]]
name = "multi-block"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "forbiddenfruit"
version = "0.1.4"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://files.pythonhosted.org/forbiddenfruit-0.1.4.tar.gz", hash = "sha256:0000000000000000000000000000000000000000000000000000000000000000" }

[[package]]
name = "strict-no-cover"
version = "0.1.1"
source = { git = "https://github.com/pydantic/strict-no-cover#7fc59da2" }

[[package]]
name = "local-dep"
version = "0.1.0"
source = { path = "vendor/local_dep-0.1.0-py3-none-any.whl" }
"#,
    );

    let prop = assert_ok_json(
        &run_anneal(&root, &store, &home, None, &["init", "--dry-run", "--json"]),
        "multi-block python init",
    );
    assert_eq!(prop["report"]["verify_ready"], false);
    let all_notes = prop["notes"].to_string();
    assert!(
        all_notes.contains("forbiddenfruit")
            && all_notes.contains("strict-no-cover")
            && all_notes.contains("vendor/local_dep-0.1.0-py3-none-any.whl"),
        "all uv.lock blockers must be surfaced together instead of stopping at the first: {all_notes}"
    );

    let doc = parse_json(
        &run_anneal(&root, &store, &home, None, &["doctor", "--json"]),
        "multi-block python doctor",
    );
    assert_eq!(doc["verify_ready"], false);
    assert!(
        doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "unconfigured_python_unsupported_lock"),
        "{doc:#}"
    );
}

#[test]
fn honest_readiness_and_major_nvmrc_check_without_unsolicited_host_trust() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // 1. Major-only `.nvmrc` (`24`) vs Nix Node `22.x` triggers `version_mismatch`.
    if let Some(real_manifest) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").map(PathBuf::from) {
        let nvm_ws = tmp.path().join("nvm-major");
        write_file(&nvm_ws, ".nvmrc", "24\n");
        write_file(&nvm_ws, "package.json", r#"{"name": "nvm-demo"}"#);
        write_file(
            &nvm_ws,
            "package-lock.json",
            r#"{"name":"nvm-demo","lockfileVersion":3,"packages":{"":{"name":"nvm-demo"}}}"#,
        );
        let td = assert_ok_json(
            &run_anneal(
                &nvm_ws,
                &store,
                &home,
                Some(&real_manifest),
                &["toolchain", "doctor", "--json"],
            ),
            "nvmrc major check",
        );
        if fs::read_to_string(&real_manifest)
            .unwrap()
            .contains("nodejs-22.")
        {
            assert!(
                td["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["code"] == "version_mismatch" && d["toolchain"] == "node"),
                "expected major-only .nvmrc mismatch against Nix Node 22: {td:#}"
            );
        }
    }

    // 2. Valid Rust project with Cargo.lock:
    //    - WITHOUT any toolchain provider -> `verify_ready == false` in both init & doctor!
    //    - WITH real Nix manifest -> `verify_ready == true` and real `verify` passes!
    let ws = tmp.path().join("ready-rust");
    write_file(
        &ws,
        "Cargo.toml",
        "[package]\nname = \"honest-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &ws,
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"honest-demo\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &ws,
        "src/lib.rs",
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::add(2, 3), 5); } }\n",
    );

    let unprov_init = assert_ok_json(
        &run_anneal(&ws, &store, &home, None, &["init", "--dry-run", "--json"]),
        "unprovisioned init",
    );
    assert_eq!(
        unprov_init["report"]["verify_ready"], false,
        "must not claim verify_ready without a toolchain provider: {unprov_init:#}"
    );
    assert_eq!(unprov_init["report"]["dir_scan_truncated"], false);
    assert_eq!(unprov_init["report"]["import_scan_truncated"], false);

    assert!(run_anneal(&ws, &store, &home, None, &["init"])
        .status
        .success());
    let unprov_doc = assert_ok_json(
        &run_anneal(&ws, &store, &home, None, &["doctor", "--json"]),
        "unprovisioned doctor",
    );
    assert_eq!(unprov_doc["verify_ready"], false, "{unprov_doc:#}");
    assert_eq!(unprov_doc["toolchain_ready"], false, "{unprov_doc:#}");
    assert!(
        unprov_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "toolchain_missing"),
        "{unprov_doc:#}"
    );

    if let Some(real_manifest) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").map(PathBuf::from) {
        let prov_doc = assert_ok_json(
            &run_anneal(
                &ws,
                &store,
                &home,
                Some(&real_manifest),
                &["doctor", "--json"],
            ),
            "provisioned doctor",
        );
        assert_eq!(prov_doc["ok"], true, "{prov_doc:#}");
        assert_eq!(prov_doc["verify_ready"], true, "{prov_doc:#}");
        assert!(
            prov_doc["blockers"].as_array().unwrap().is_empty(),
            "{prov_doc:#}"
        );

        let verify = assert_ok_json(
            &run_anneal(
                &ws,
                &store,
                &home,
                Some(&real_manifest),
                &["verify", "--full", "--json"],
            ),
            "provisioned verify",
        );
        assert_eq!(verify["ok"], true, "{verify:#}");
        assert_eq!(verify["complete"], true, "{verify:#}");
        let non_skipped: u64 = verify["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.get("cases"))
            .map(|c| c["total"].as_u64().unwrap_or(0) - c["skipped"].as_u64().unwrap_or(0))
            .sum();
        assert!(
            non_skipped > 0,
            "expected nonempty executed suite: {verify:#}"
        );
    }
}

#[test]
fn nested_docs_pnpm_pin_ignored_and_npmrc_guidance_elevated() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Non-executable fake Nix pnpm/node layout (pnpm@11.1.2).
    let fake_tc = tmp.path().join("fake-tc");
    write_file(&fake_tc, "installed/bin/node", "never execute node\n");
    write_file(&fake_tc, "installed/bin/npm", "never execute npm\n");
    write_file(&fake_tc, "installed/bin/pnpm", "never execute pnpm\n");
    write_file(
        &fake_tc,
        "installed/package.json",
        r#"{"name": "pnpm", "version": "11.1.2"}"#,
    );
    let manifest = fake_tc.join("manifest.json");
    fs::write(
        &manifest,
        serde_json::json!({
            "version": 1,
            "toolchains": {
                "node": {
                    "read_only_roots": [fake_tc.join("installed")],
                    "tools": {
                        "node": fake_tc.join("installed/bin/node"),
                        "npm": fake_tc.join("installed/bin/npm"),
                        "pnpm": fake_tc.join("installed/bin/pnpm")
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // 1. Modeled on h3: root has pnpm-lock.yaml without packageManager; nested docs/ pins pnpm@11.22.0.
    let h3_ws = tmp.path().join("h3-like");
    write_file(
        &h3_ws,
        "package.json",
        r#"{"name": "h3-like", "scripts": {"test": "node --test"}}"#,
    );
    write_file(
        &h3_ws,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    write_file(
        &h3_ws,
        "docs/package.json",
        r#"{"name": "h3-docs", "packageManager": "pnpm@11.22.0"}"#,
    );

    assert!(
        run_anneal(&h3_ws, &store, &home, Some(&manifest), &["init"])
            .status
            .success()
    );
    let h3_doc = parse_json(
        &run_anneal(
            &h3_ws,
            &store,
            &home,
            Some(&manifest),
            &["doctor", "--json"],
        ),
        "h3-like doctor",
    );
    assert!(
        !h3_doc["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "pnpm_version_mismatch"),
        "nested docs/ packageManager under ancestor pnpm-lock.yaml must not falsely block: {h3_doc:#}"
    );
    let h3_td = parse_json(
        &run_anneal(
            &h3_ws,
            &store,
            &home,
            Some(&manifest),
            &["toolchain", "doctor", "--json"],
        ),
        "h3-like toolchain doctor",
    );
    assert!(
        !h3_td["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "pnpm_version_mismatch"),
        "nested docs/ pin must not trigger pnpm_version_mismatch: {h3_td:#}"
    );
    if let Some(real_manifest) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").map(PathBuf::from) {
        let real_doc = assert_ok_json(
            &run_anneal(
                &h3_ws,
                &store,
                &home,
                Some(&real_manifest),
                &["doctor", "--json"],
            ),
            "h3-like doctor (real Nix manifest)",
        );
        assert_eq!(real_doc["verify_ready"], true, "{real_doc:#}");
        assert!(
            real_doc["blockers"].as_array().unwrap().is_empty(),
            "{real_doc:#}"
        );
    }

    // 2. Modeled on axios: root has package.json + package-lock.json + .npmrc.
    let axios_ws = tmp.path().join("axios-like");
    write_file(
        &axios_ws,
        "package.json",
        r#"{"name": "axios-like", "scripts": {"test": "node --test"}}"#,
    );
    write_file(
        &axios_ws,
        "package-lock.json",
        r#"{"name":"axios-like","lockfileVersion":3,"packages":{"":{"name":"axios-like"}}}"#,
    );
    write_file(
        &axios_ws,
        ".npmrc",
        "registry=https://registry.npmjs.org/\n",
    );

    let ax_init = assert_ok_json(
        &run_anneal(
            &axios_ws,
            &store,
            &home,
            Some(&manifest),
            &["init", "--dry-run", "--json"],
        ),
        "axios-like init",
    );
    assert_eq!(ax_init["summary"]["creates_build"], false);
    let ax_steps = ax_init["report"]["next_steps"].to_string();
    assert!(
        ax_steps.contains(".npmrc"),
        "expected concrete .npmrc guidance in report.next_steps: {ax_steps}"
    );
}
