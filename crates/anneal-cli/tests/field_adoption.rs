//! Offline integration tests grounded in the 79-repo real-world field adoption study:
//! - Cargo workspace safety: do not auto-scaffold `.ncl` files inside Cargo workspace
//!   member crates or test/bench/fixture directories (prevents broken `exclude` entries)
//! - Python `testing/` convention: infer `pytest` when `pytest` is locked in `uv.lock`
//! - Unlocked `package.json`: surface concrete lockfile guidance in `init` and `doctor`
//!   (instead of silent skips / wrong next-step advice) while keeping workspace member
//!   noise suppressed
//! - Indirect watch-mode JS test scripts (`nr test:unit` -> `vitest --project unit`)
//!   are safely rejected while explicit one-shot overrides (`pnpm run test:vitest run`)
//!   remain accepted
//! - Active `ANNEAL_TOOLCHAIN_MANIFEST` pnpm version mismatch is surfaced read-only
//!   at `init` time without ever executing `pnpm`

mod common;
use common::assert_ok;

use common::write_file;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn anneal_cmd(root: &Path, args: &[&str]) -> Command {
    let mut cmd = common::anneal_local(root, args);
    cmd.env_remove("ANNEAL_REMOTE_CACHE");
    common::prefer_host_toolchains(&mut cmd);
    cmd
}

fn run_ok(root: &Path, args: &[&str]) -> String {
    let out = anneal_cmd(root, args).output().expect("run anneal");
    assert_ok(&out, &format!("anneal {}", args.join(" ")))
}

fn run_json(root: &Path, args: &[&str]) -> Value {
    let raw = run_ok(root, args);
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{raw}"))
}

#[test]
fn cargo_workspace_skips_member_and_fixture_nickel_files_while_keeping_standalone_configs() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Virtual Cargo workspace modeled on tweag/nickel and tweag/topiary:
    // - member crate `member-config` embeds a `.ncl` asset
    // - member crate `member-cli` has `.ncl` test fixtures and benchmarks
    // - sibling non-member `config/app.ncl` IS a standalone Nickel config
    write_file(
        root,
        "Cargo.toml",
        r#"[workspace]
resolver = "2"
members = ["member-config", "member-cli"]
"#,
    );
    write_file(
        root,
        "Cargo.lock",
        r#"version = 3

[[package]]
name = "member-config"
version = "0.1.0"

[[package]]
name = "member-cli"
version = "0.1.0"
dependencies = [
 "member-config",
]
"#,
    );
    write_file(
        root,
        "member-config/Cargo.toml",
        "[package]\nname = \"member-config\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "member-config/languages.ncl",
        "{ languages = [\"rust\"] }\n",
    );
    write_file(
        root,
        "member-config/src/lib.rs",
        "pub const LANGS: &str = include_str!(\"../languages.ncl\");\n",
    );
    write_file(
        root,
        "member-cli/Cargo.toml",
        "[package]\nname = \"member-cli\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmember-config = { path = \"../member-config\" }\n",
    );
    write_file(
        root,
        "member-cli/src/lib.rs",
        r#"pub fn has_rust() -> bool { member_config::LANGS.contains("rust") }
#[cfg(test)]
mod tests {
    #[test]
    fn embeds_member_nickel_and_fixture() {
        assert!(super::has_rust());
        let fixture = include_str!("../tests/samples/bad.ncl");
        assert!(fixture.contains("intentionally invalid"));
    }
}
"#,
    );
    write_file(
        root,
        "member-cli/tests/samples/bad.ncl",
        "intentionally invalid nickel syntax {{{\n",
    );
    write_file(root, "member-cli/benches/fold.ncl", "{ x = 1 }\n");
    write_file(root, "config/app.ncl", "{ service = \"api\", ok = true }\n");

    let prop = run_json(root, &["init", "--dry-run", "--json"]);
    let targets = prop["report"]["adopted_targets"].as_array().unwrap();
    let labels: Vec<&str> = targets.iter().filter_map(|t| t["label"].as_str()).collect();

    assert_eq!(
        labels.len(),
        2,
        "expected only root cargo_workspace and //config:app, got {labels:?}"
    );
    assert!(labels.contains(&"//config:app"), "{labels:?}");
    assert!(
        !labels.iter().any(|l| l.contains("member-config")
            || l.contains("member-cli")
            || l.contains("samples")
            || l.contains("benches")),
        "must not scaffold nickel_eval inside Cargo members or test/bench dirs: {labels:?}"
    );

    run_ok(root, &["init"]);
    assert!(root.join("BUILD").is_file());
    assert!(root.join("config/BUILD").is_file());
    assert!(!root.join("member-config/BUILD").exists());
    assert!(!root.join("member-cli/tests/samples/BUILD").exists());
    assert!(!root.join("member-cli/benches/BUILD").exists());

    let root_build = fs::read_to_string(root.join("BUILD")).unwrap();
    assert!(root_build.contains("\"config\""), "{root_build}");
    assert!(
        !root_build.contains("\"member-config\"") && !root_build.contains("\"member-cli"),
        "root cargo_workspace must not exclude its own member crates:\n{root_build}"
    );

    // Real offline verification of the scaffolded Cargo workspace succeeds because
    // member-config/languages.ncl and member-cli/tests/samples/bad.ncl remain included.
    let cargo_label = labels
        .iter()
        .find(|l| !l.starts_with("//config:"))
        .expect("cargo label");
    run_ok(root, &["verify", cargo_label]);
}

#[test]
fn python_uv_testing_directory_infers_pytest_and_covers_ci() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Modeled on pytest-dev/pluggy: pytest is locked in uv.lock and tests live in `testing/`.
    write_file(
        root,
        "pyproject.toml",
        r#"[project]
name = "demo-pluggy"
version = "0.1.0"
requires-python = ">=3.10"
"#,
    );
    write_file(
        root,
        "uv.lock",
        r#"version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "demo-pluggy"
version = "0.1.0"
source = { virtual = "." }

[[package]]
name = "pytest"
version = "8.3.0"
source = { registry = "https://pypi.org/simple" }
wheels = [
    { url = "https://files.pythonhosted.org/packages/pytest-8.3.0-py3-none-any.whl", hash = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" },
]
"#,
    );
    write_file(root, "src/demo_pluggy/__init__.py", "VALUE = 1\n");
    write_file(
        root,
        "testing/test_hooks.py",
        "import pytest\ndef test_ok(): assert True\n",
    );
    write_file(
        root,
        ".github/workflows/ci.yml",
        "jobs:\n  test:\n    steps:\n      - run: pytest\n",
    );

    let prop = run_json(root, &["init", "--dry-run", "--json"]);
    let build_file = prop["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "BUILD")
        .expect("planned BUILD");
    let content = build_file["content"].as_str().unwrap();
    assert!(
        content.contains(r#"test = ["-m", "pytest", "-q"]"#),
        "expected pytest inferred for testing/test_*.py:\n{content}"
    );
    assert!(content.contains("\"testing/test_hooks.py\""), "{content}");

    let ci_checks = prop["report"]["ci_checks"].as_array().unwrap();
    assert!(
        ci_checks
            .iter()
            .any(|c| c["command"] == "pytest" && c["covered_by_init"] == true),
        "expected pytest CI check covered: {ci_checks:?}"
    );

    run_ok(root, &["init"]);
    let desc = run_json(root, &["describe", "--json"]);
    let supports = desc["descriptions"][0]["supports"].as_array().unwrap();
    assert!(
        supports.iter().any(|s| s == "test"),
        "expected configured test support: {desc}"
    );
}

#[test]
fn unlocked_package_json_surfaces_lockfile_guidance_in_init_and_doctor() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Standalone unlocked Node package (modeled on expressjs/express, chalk/chalk).
    write_file(
        root,
        "package.json",
        r#"{"name": "demo-unlocked", "scripts": {"test": "node --test"}}"#,
    );

    let prop = run_json(root, &["init", "--dry-run", "--json"]);
    assert_eq!(prop["summary"]["creates_build"], false);
    let skipped = prop["report"]["skipped_projects"].as_array().unwrap();
    let root_skip = skipped
        .iter()
        .find(|p| p["dir"] == "." && p["manifest"] == "package.json")
        .expect("root package.json skipped entry");
    let reason = root_skip["reason"].as_str().unwrap();
    let next_step = root_skip["next_step"].as_str().unwrap();
    assert!(
        reason.contains("without a lockfile"),
        "expected lockfile explanation, got: {reason}"
    );
    assert!(
        next_step.contains("pnpm install") && next_step.contains("npm install --package-lock-only"),
        "expected lockfile generation next_step, got: {next_step}"
    );

    // Unconfigured `anneal doctor --json` must surface the lockfile warning too.
    let doc_out = anneal_cmd(root, &["doctor", "--json"])
        .output()
        .expect("run doctor");
    assert_eq!(doc_out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert!(
        doc["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("without a lockfile"))),
        "expected unconfigured doctor warning for unlocked package.json: {doc}"
    );

    // Meanwhile, members inside an enclosing skipped Yarn workspace stay suppressed.
    let ws_yarn = tempfile::tempdir().unwrap();
    write_file(
        ws_yarn.path(),
        "package.json",
        r#"{"name": "yarn-mono", "private": true, "workspaces": ["packages/*"]}"#,
    );
    write_file(ws_yarn.path(), "yarn.lock", "# yarn lockfile v1\n");
    write_file(
        ws_yarn.path(),
        "packages/a/package.json",
        r#"{"name": "@yarn-mono/a"}"#,
    );
    let yarn_prop = run_json(ws_yarn.path(), &["init", "--dry-run", "--json"]);
    let notes = yarn_prop["notes"].as_array().unwrap();
    assert!(
        !notes
            .iter()
            .any(|n| n.as_str().is_some_and(|s| s.contains("packages/a"))),
        "enclosing Yarn workspace member should not emit redundant unlocked note: {notes:?}"
    );
}

#[test]
fn delegated_watch_mode_vitest_is_rejected_and_oneshot_override_is_allowed() {
    // Case A: `vueuse` shape — `test` calls `nr test:unit --project=server` where
    // `test:unit` runs bare watch-mode `vitest --project unit`.
    let ws_a = tempfile::tempdir().unwrap();
    write_file(
        ws_a.path(),
        "package.json",
        r#"{
  "name": "delegated-watch",
  "scripts": {
    "typecheck": "node -e \"process.exit(0)\"",
    "test": "nr test:unit --project=server",
    "test:unit": "vitest --project unit"
  }
}"#,
    );
    write_file(
        ws_a.path(),
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    let prop_a = run_json(ws_a.path(), &["init", "--dry-run", "--json"]);
    let build_a = prop_a["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "BUILD")
        .expect("BUILD planned")["content"]
        .as_str()
        .unwrap();
    assert!(
        build_a.contains("\"typecheck\": {\"kind\": \"build\"}"),
        "{build_a}"
    );
    assert!(
        !build_a.contains("\"test\":") && !build_a.contains("\"test:unit\":"),
        "must not wire delegated watch-mode vitest:\n{build_a}"
    );

    // Case B: `pinia` shape — `test` calls `pnpm run test:vitest run` which
    // overrides bare `vitest --coverage` with explicit one-shot `run`.
    let ws_b = tempfile::tempdir().unwrap();
    write_file(
        ws_b.path(),
        "package.json",
        r#"{
  "name": "delegated-oneshot",
  "scripts": {
    "test": "pnpm run test:vitest run",
    "test:vitest": "vitest --coverage"
  }
}"#,
    );
    write_file(
        ws_b.path(),
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );
    let prop_b = run_json(ws_b.path(), &["init", "--dry-run", "--json"]);
    let build_b = prop_b["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "BUILD")
        .expect("BUILD planned")["content"]
        .as_str()
        .unwrap();
    assert!(
        build_b.contains("\"test\": {\"kind\": \"test\"}"),
        "explicit one-shot override should remain accepted:\n{build_b}"
    );
}

#[test]
fn init_surfaces_active_pnpm_version_mismatch_read_only() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();

    // Fake installed pnpm layout — non-executable file to prove init never executes it.
    let fake_tc = tempfile::tempdir().unwrap();
    write_file(fake_tc.path(), "installed/bin/pnpm", "never execute me\n");
    write_file(
        fake_tc.path(),
        "installed/package.json",
        r#"{"name": "pnpm", "version": "11.1.2"}"#,
    );
    let manifest_path = fake_tc.path().join("toolchains.json");
    fs::write(
        &manifest_path,
        serde_json::json!({
            "toolchains": {
                "node": {
                    "tools": {
                        "pnpm": fake_tc.path().join("installed/bin/pnpm")
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    write_file(
        root,
        "package.json",
        r#"{
  "name": "pinned-pnpm-app",
  "packageManager": "pnpm@12.29.0",
  "scripts": {
    "test": "node --test"
  }
}"#,
    );
    write_file(
        root,
        "pnpm-lock.yaml",
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    );

    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .env("ANNEAL_TOOLCHAIN_MANIFEST", &manifest_path)
        .arg("--workspace-root")
        .arg(root)
        .args(["init", "--dry-run", "--json"])
        .output()
        .expect("run anneal init");
    let raw = assert_ok(&out, "init --dry-run --json");
    let prop: Value = serde_json::from_str(&raw).unwrap();

    let gaps = prop["report"]["remaining_gaps"].as_array().unwrap();
    assert!(
        gaps.iter().any(|g| {
            g["category"] == "pnpm_version"
                && g["severity"] == "high"
                && g["summary"]
                    .as_str()
                    .is_some_and(|s| s.contains("pnpm@12.29.0") && s.contains("pnpm@11.1.2"))
        }),
        "expected high-severity pnpm_version mismatch gap in init report: {gaps:?}"
    );
    let next_steps = prop["report"]["next_steps"].as_array().unwrap();
    assert!(
        next_steps
            .iter()
            .any(|s| s.as_str().is_some_and(|t| t.contains("pnpm@12.29.0"))),
        "expected pnpm mismatch alignment in init next_steps: {next_steps:?}"
    );
}
