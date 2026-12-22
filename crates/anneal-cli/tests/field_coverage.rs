//! Regression tests for verification completeness in `anneal audit` and
//! `anneal coverage`, derived from the real-upstream differential study in
//! `docs/benchmarks/field-coverage.md`.

mod common;
use common::offline_anneal as anneal;

use common::write_file;
use std::path::Path;

use serde_json::Value;

fn run_json(root: &Path, args: &[&str]) -> (i32, Value) {
    let out = anneal(root, args);
    let raw = String::from_utf8(out.stdout).expect("utf8 stdout");
    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for {args:?} ({e}):\nstdout:\n{raw}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(val["version"], 1, "{val}");
    (out.status.code().unwrap_or(-1), val)
}

fn ci_gap_evidence(report: &Value, subject: &str) -> Vec<String> {
    report["heuristics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "ci_workflow_gap" && f["subject"] == subject)
        .map(|f| {
            f["evidence"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn nested_standalone_cargo_crates_are_uncovered_while_workspace_members_stay_covered() {
    // 1. Single-package Cargo root must NOT sweep nested standalone crates.
    let single = common::workspace(&[
        (
            "Cargo.toml",
            "[package]\nname = \"libroot\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub fn ok() -> i32 { 1 }\n"),
        (
            "debug-tool/Cargo.toml",
            "[package]\nname = \"debug-tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("debug-tool/src/main.rs", "fn main() {}\n"),
        (
            "fuzz/Cargo.toml",
            "[package]\nname = \"fuzz\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("fuzz/fuzz_targets/parse.rs", "fn f() {}\n"),
        ("BUILD.anneal", "cargo_workspace(name = \"libroot\")\n"),
    ]);
    let root = single.path();

    let (code, cov) = run_json(root, &["coverage", "--json"]);
    assert_eq!(code, 0);
    let by_path: std::collections::BTreeMap<&str, &str> = cov["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["status"].as_str().unwrap()))
        .collect();
    assert_eq!(by_path.get("src/lib.rs"), Some(&"test"));
    assert_eq!(
        by_path.get("debug-tool/src/main.rs"),
        Some(&"uncovered"),
        "nested standalone crate must not be falsely covered: {by_path:?}"
    );
    assert_eq!(
        by_path.get("fuzz/fuzz_targets/parse.rs"),
        Some(&"uncovered"),
        "nested standalone fuzz crate must not be falsely covered: {by_path:?}"
    );

    // 2. Cargo [workspace] sweeps declared members, excludes non-members and [workspace].exclude.
    let ws = tempfile::tempdir().unwrap();
    let wroot = ws.path();
    write_file(
        wroot,
        "Cargo.toml",
        r#"
[workspace]
members = ["crates/*"]
exclude = ["crates/ignored"]
"#,
    );
    write_file(
        wroot,
        "crates/member/Cargo.toml",
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(wroot, "crates/member/src/lib.rs", "pub fn m() {}\n");
    write_file(
        wroot,
        "crates/ignored/Cargo.toml",
        "[package]\nname = \"ignored\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(wroot, "crates/ignored/src/lib.rs", "pub fn ig() {}\n");
    write_file(
        wroot,
        "standalone/Cargo.toml",
        "[package]\nname = \"standalone\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(wroot, "standalone/src/lib.rs", "pub fn s() {}\n");
    write_file(wroot, "BUILD.anneal", "cargo_workspace(name = \"ws\")\n");

    let (code, cov) = run_json(wroot, &["coverage", "--json"]);
    assert_eq!(code, 0);
    let by_path: std::collections::BTreeMap<&str, &str> = cov["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["status"].as_str().unwrap()))
        .collect();
    assert_eq!(by_path.get("crates/member/src/lib.rs"), Some(&"test"));
    assert_eq!(by_path.get("crates/ignored/src/lib.rs"), Some(&"uncovered"));
    assert_eq!(by_path.get("standalone/src/lib.rs"), Some(&"uncovered"));
}

#[test]
fn nested_standalone_js_packages_are_uncovered_unless_workspace_members() {
    let tmp = common::workspace(&[
        (
            "package.json",
            r#"{"name":"root","scripts":{"test":"node --test"}}"#,
        ),
        ("pnpm-workspace.yaml", "packages:\n  - 'packages/*'\n"),
        ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        ("packages/core/package.json", r#"{"name":"core"}"#),
        ("packages/core/index.ts", "export const ok = 1;\n"),
        ("canary/demo/package.json", r#"{"name":"demo"}"#),
        ("canary/demo/index.ts", "export const demo = 2;\n"),
        (
            "BUILD.anneal",
            r#"pnpm_workspace(name = "web", scripts = {"test": {"kind": "test"}})"#,
        ),
    ]);
    let root = tmp.path();

    let (code, cov) = run_json(root, &["coverage", "--json"]);
    assert_eq!(code, 0);
    let by_path: std::collections::BTreeMap<&str, &str> = cov["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["status"].as_str().unwrap()))
        .collect();
    assert_eq!(by_path.get("packages/core/index.ts"), Some(&"test"));
    assert_eq!(
        by_path.get("canary/demo/index.ts"),
        Some(&"uncovered"),
        "nested non-workspace JS package must not be falsely covered: {by_path:?}"
    );
}

#[test]
fn ci_workflow_follows_local_scripts_and_catches_filtered_pytest_false_green() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let marker = root.join("SCRIPT_WAS_EXECUTED");

    write_file(
        root,
        "backend/pyproject.toml",
        "[project]\nname = \"api\"\nversion = \"0.1.0\"\n[tool.pytest.ini_options]\ntestpaths = [\"app/tests\"]\n",
    );
    write_file(
        root,
        "backend/uv.lock",
        "version = 1\n[[package]]\nname = \"api\"\nsource = { editable = \".\" }\n",
    );
    write_file(root, "backend/app/main.py", "def app(): return 1\n");
    write_file(
        root,
        "backend/scripts/lint.sh",
        &format!(
            "#!/usr/bin/env bash\nset -e\ntouch {}\nmypy app\nruff check app\nruff format app --check\n",
            marker.display()
        ),
    );
    write_file(
        root,
        "backend/scripts/tests-start.sh",
        "#!/usr/bin/env bash\nset -e\npython app/tests_pre_start.py\nbash scripts/test.sh \"$@\"\n",
    );
    write_file(
        root,
        "backend/scripts/test.sh",
        "#!/usr/bin/env bash\nset -e\ncoverage run --source=app -m pytest\n",
    );
    write_file(
        root,
        "backend/BUILD",
        r#"
python_workspace(
    name = "api",
    srcs = ["app/main.py"],
    test = ["-m", "pytest", "-v", "app/tests/test_smoke.py"],
)
"#,
    );
    write_file(
        root,
        ".github/workflows/lint-backend.yml",
        r#"
jobs:
  lint:
    steps:
      - run: uv run bash scripts/lint.sh
        working-directory: backend
"#,
    );
    write_file(
        root,
        ".github/workflows/test-backend.yml",
        r#"
jobs:
  test:
    defaults:
      run:
        working-directory: backend
    steps:
      - run: uv run bash scripts/tests-start.sh "Coverage"
"#,
    );
    write_file(
        root,
        ".github/workflows/playwright.yml",
        r#"
jobs:
  e2e:
    steps:
      - run: docker compose run --rm playwright npx playwright test --shard=1/2
      - run: npx playwright merge-reports ./blob-reports
        working-directory: frontend
"#,
    );

    let (code, rep) = run_json(root, &["audit", "--json"]);
    assert_eq!(code, 0);
    assert!(!marker.exists(), "audit must never execute local scripts");

    let lint_ev = ci_gap_evidence(&rep, ".github/workflows/lint-backend.yml");
    assert!(
        lint_ev
            .iter()
            .any(|e| e.contains("backend") && e.contains("mypy")),
        "expected mypy gap from backend/scripts/lint.sh: {lint_ev:?}"
    );
    assert!(
        lint_ev
            .iter()
            .any(|e| e.contains("backend") && e.contains("ruff")),
        "expected ruff gap from backend/scripts/lint.sh: {lint_ev:?}"
    );

    let test_ev = ci_gap_evidence(&rep, ".github/workflows/test-backend.yml");
    assert!(
        test_ev
            .iter()
            .any(|e| e.contains("backend") && e.contains("pytest")),
        "filtered single-file pytest must NOT cover unfiltered CI pytest: {test_ev:?}"
    );

    let pw_ev = ci_gap_evidence(&rep, ".github/workflows/playwright.yml");
    assert_eq!(
        pw_ev.len(),
        1,
        "expected playwright test gap without merge-reports noise: {pw_ev:?}"
    );
    assert!(pw_ev[0].contains("playwright"), "{pw_ev:?}");

    // Upgrading backend/BUILD to unfiltered pytest closes test-backend.yml gap.
    write_file(
        root,
        "backend/BUILD",
        r#"
python_workspace(
    name = "api",
    srcs = ["app/main.py"],
    test = ["-m", "pytest", "-q"],
)
"#,
    );
    let (_, rep2) = run_json(root, &["audit", "--json"]);
    assert!(
        ci_gap_evidence(&rep2, ".github/workflows/test-backend.yml").is_empty(),
        "unfiltered pytest should close test-backend.yml gap: {:?}",
        ci_gap_evidence(&rep2, ".github/workflows/test-backend.yml")
    );
}

#[test]
fn ci_workflow_handles_multiline_quoted_features_make_cmake_meson_jlpm_and_scripts() {
    let tmp = common::workspace(&[
        ("src/lib.rs", "pub fn x() {}\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "BUILD.anneal",
            r#"
cargo_workspace(name = "demo")
cargo_workspace(name = "demo-std", features = ["std"])
"#,
        ),
        ("ci/test-complete", "#!/usr/bin/env sh\necho custom check\n"),
        ("tests/unicode_lint.sh", "#!/usr/bin/env bash\necho ok\n"),
        (
            "scripts/install-deps.sh",
            "#!/usr/bin/env bash\necho install\n",
        ),
        (
            ".github/workflows/ci.yml",
            r#"
jobs:
  verify:
    steps:
      - run: |
          cargo test \
            --all-features
      - run: cargo test --features "std alloc"
      - run: cargo miri setup
      - run: cargo miri test --token SECRET_TOKEN_123
      - run: cargo fuzz check
      - run: make clean; make -C tests test-frametest V=1
      - run: cmake --build build
      - run: >
          meson
          test
          -C builddir
      - run: |
          jlpm --immutable
          jlpm lint:check
          jlpm build
      - run: |
          cd tests
          cd ..
          bash ./tests/unicode_lint.sh
          ci/test-complete
          scripts/install-deps.sh
"#,
        ),
    ]);
    let root = tmp.path();

    let (code, rep) = run_json(root, &["audit", "--json"]);
    assert_eq!(code, 0);
    assert!(
        !rep.to_string().contains("SECRET_TOKEN_123"),
        "audit must never leak arbitrary CI flags or tokens"
    );
    let ev = ci_gap_evidence(&rep, ".github/workflows/ci.yml");
    let joined = ev.join("\n");
    assert!(
        joined.contains("cargo test --all-features"),
        "line continuation must preserve --all-features: {ev:?}"
    );
    assert!(
        joined.contains("cargo test --features alloc,std"),
        "quoted space-separated features must not drop alloc: {ev:?}"
    );
    assert!(joined.contains("cargo miri"), "expected cargo miri: {ev:?}");
    assert!(joined.contains("cargo fuzz"), "expected cargo fuzz: {ev:?}");
    assert!(
        joined.contains("in tests · make test-frametest"),
        "expected make -C tests test-frametest: {ev:?}"
    );
    assert!(
        !joined.contains("make clean"),
        "make clean must not be reported as a gap: {ev:?}"
    );
    assert!(
        joined.contains("cmake --build"),
        "expected cmake --build: {ev:?}"
    );
    assert!(
        joined.contains("meson test"),
        "expected folded meson test: {ev:?}"
    );
    assert!(
        joined.contains("jlpm run lint:check"),
        "expected jlpm lint:check: {ev:?}"
    );
    assert!(
        joined.contains("jlpm run build"),
        "expected jlpm build: {ev:?}"
    );
    assert!(
        !joined.contains("--immutable"),
        "jlpm --immutable must not be reported as a gap: {ev:?}"
    );
    assert!(
        joined.contains("in . · tests/unicode_lint.sh"),
        "expected cd .. resolution and local lint script: {ev:?}"
    );
    assert!(
        joined.contains("in . · ci/test-complete"),
        "expected local verification script ci/test-complete: {ev:?}"
    );
    assert!(
        !joined.contains("install-deps.sh"),
        "install helper script must not be flagged: {ev:?}"
    );
}

#[test]
fn command_test_substring_does_not_falsely_cover_js_scripts() {
    let tmp = common::workspace(&[
        (
            "package.json",
            r#"{"name":"pkg","scripts":{"test":"vitest run","build":"vite build"}}"#,
        ),
        ("package-lock.json", "{}\n"),
        (
            "BUILD.anneal",
            r#"command_test(name = "meta", srcs = ["package.json"], cmd = "test -f package.json && echo build_ok")"#,
        ),
    ]);
    let root = tmp.path();

    let (_, rep) = run_json(root, &["audit", "--json"]);
    let js_finding = rep["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "unmodeled_js_workspace")
        .expect("substring match in command_test must NOT hide unmodeled JS scripts");
    let ev = js_finding["evidence"].to_string();
    assert!(
        ev.contains("test") && ev.contains("build"),
        "expected both test and build unmodeled: {js_finding}"
    );

    // Real runner invocation (`npx vitest run`) covers `test`, leaving `build`.
    write_file(
        root,
        "BUILD.anneal",
        r#"command_test(name = "unit", srcs = ["package.json"], cmd = "npx vitest run")"#,
    );
    let (_, rep2) = run_json(root, &["audit", "--json"]);
    let js2 = rep2["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["code"] == "unmodeled_js_workspace")
        .expect("build script should still be unmodeled");
    let ev2 = js2["evidence"].to_string();
    assert!(
        !ev2.contains("test,") && ev2.contains("build"),
        "vitest should cover test while leaving build unmodeled: {js2}"
    );
}

#[test]
fn npm_script_inputs_only_reach_their_own_scripts_and_consumers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for file in ["gen.js", "lint.js", "test.js", "other.js"] {
        write_file(root, file, "// fixture\n");
    }
    write_file(
        root,
        "BUILD",
        r#"
npm_workspace(
    name = "client",
    scripts = {
        "generate": {"kind": "build", "inputs": ["gen.js"], "outputs": ["client.js"]},
        "typecheck": {"kind": "build", "inputs": ["lint.js"]},
        "test": {"kind": "test", "inputs": ["test.js"]},
    },
)
command_test(name = "integration", deps = ["//:client[generate]"], cmd = "test -f client.js")
npm_workspace(name = "other", node_modules = "//:client[env]", srcs = [], scripts = {"test": {"kind": "test"}})
"#,
    );
    let (_, report) = run_json(root, &["coverage", "--json"]);
    let files = &report["files"];
    let file = |path: &str| {
        files
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .unwrap()
    };
    assert_eq!(file("other.js")["status"], "uncovered");
    assert_eq!(file("lint.js")["status"], "check_only");
    assert_eq!(file("test.js")["tests"], serde_json::json!(["//:client"]));
    assert_eq!(
        file("gen.js")["tests"],
        serde_json::json!(["//:integration"])
    );
    let (_, report) = run_json(root, &["impact", "gen.js", "--json"]);
    assert!(report["affected"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["target"] == "//:client" && t["explicit_input"] == true));
}
