//! `anneal --infer`: manifest inference without writing BUILD files.
//!
//! Each test builds an independent workspace. Parity tests compare an inferred
//! workspace with a byte-identical copy on which `anneal init` wrote the starter
//! files, through the real CLI.

mod common;
use common::{text, write_file as put};

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn ok_json(root: &Path, args: &[&str]) -> (Value, String) {
    let out = anneal(root, args);
    assert!(out.status.success(), "{args:?}: {}", text(&out));
    let json = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{args:?}: invalid JSON ({e}): {}", text(&out)));
    (json, String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Cargo crate at the root, npm package in `web/`, uv-locked Python in `py/`.
/// Every starter runs offline with the pinned toolchains (no registry dependencies).
fn polyglot(root: &Path) {
    put(
        root,
        "Cargo.toml",
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    put(
        root,
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    );
    put(
        root,
        "src/lib.rs",
        "pub fn answer() -> u32 { 42 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn answer() {\n        assert_eq!(super::answer(), 42);\n    }\n}\n",
    );
    put(
        root,
        "web/package.json",
        r#"{"name":"web","version":"1.0.0","scripts":{"test":"node --test"}}"#,
    );
    put(
        root,
        "web/package-lock.json",
        r#"{"name":"web","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"web","version":"1.0.0"}}}"#,
    );
    put(
        root,
        "web/basic.test.js",
        "const test = require('node:test');\nconst assert = require('node:assert');\ntest('adds', () => assert.equal(1 + 1, 2));\n",
    );
    put(
        root,
        "py/pyproject.toml",
        "[project]\nname = \"pydemo\"\nversion = \"1.0.0\"\nrequires-python = \">=3.10\"\n",
    );
    put(
        root,
        "py/uv.lock",
        "version = 1\nrevision = 3\nrequires-python = \">=3.10\"\n\n[[package]]\nname = \"pydemo\"\nversion = \"1.0.0\"\nsource = { virtual = \".\" }\n",
    );
    put(root, "py/src/pydemo/__init__.py", "ANSWER = 42\n");
    put(
        root,
        "py/tests/test_demo.py",
        "import pydemo, unittest\n\n\nclass T(unittest.TestCase):\n    def test_answer(self):\n        self.assertEqual(pydemo.ANSWER, 42)\n",
    );
}

fn files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap().display().to_string();
            if rel == ".anneal" {
                continue; // local store and journal state, never the checkout
            }
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

fn copy_tree(from: &Path, to: &Path) {
    for rel in files(from) {
        let dest = to.join(&rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(from.join(&rel), dest).unwrap();
    }
}

/// `describe --json` target descriptions (kind, deps, supported commands, build file).
fn described(root: &Path, infer: bool) -> Vec<String> {
    let mut args = vec!["describe", "--json"];
    if infer {
        args.insert(0, "--infer");
    }
    let (json, _) = ok_json(root, &args);
    let mut out: Vec<String> = json["descriptions"]
        .as_array()
        .unwrap_or_else(|| panic!("describe --json has no descriptions: {json}"))
        .iter()
        .map(Value::to_string)
        .collect();
    out.sort();
    out
}

#[test]
fn inferred_describe_matches_init_written_graph_and_default_is_unchanged() {
    let inferred = tempfile::tempdir().unwrap();
    let explicit = tempfile::tempdir().unwrap();
    polyglot(inferred.path());
    copy_tree(inferred.path(), explicit.path());
    let before = files(inferred.path());

    let init = anneal(explicit.path(), &["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let explicit_graph = described(explicit.path(), false);
    assert_eq!(explicit_graph.len(), 3, "{explicit_graph:?}");

    assert_eq!(described(inferred.path(), true), explicit_graph);
    assert_eq!(
        files(inferred.path()),
        before,
        "--infer wrote to the checkout"
    );
    // Without the flag nothing is inferred.
    assert!(described(inferred.path(), false).is_empty());
}

#[test]
fn infer_plan_reports_inferred_packages_without_writing() {
    let ws = tempfile::tempdir().unwrap();
    polyglot(ws.path());
    let before = files(ws.path());
    let (plan, stderr) = ok_json(ws.path(), &["--infer", "plan", "--json"]);
    assert_eq!(plan["ok"], true, "{plan}");
    let inference = &plan["inference"];
    assert_eq!(inference["mode"], "strict", "{plan}");
    let mut packages: Vec<&str> = inference["inferred"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["package"].as_str().unwrap())
        .collect();
    packages.sort();
    assert_eq!(packages, ["", "py", "web"], "{plan}");
    assert!(inference["gaps"].as_array().unwrap().is_empty(), "{plan}");
    let plan_text = plan.to_string();
    for label in ["//:demo", "//web:web", "//py:pydemo"] {
        assert!(plan_text.contains(label), "{label} missing from {plan}");
    }
    assert!(
        stderr.contains("inferred in memory (no files written"),
        "{stderr}"
    );
    assert_eq!(files(ws.path()), before);
}

#[test]
fn strict_inference_refuses_unmodeled_manifests_and_partial_reports_them() {
    let ws = tempfile::tempdir().unwrap();
    polyglot(ws.path());
    put(ws.path(), "svc/go.mod", "module example.com/svc\n");
    put(
        ws.path(),
        "app/package.json",
        r#"{"name":"app","scripts":{"test":"node --test"}}"#,
    );

    let strict = anneal(ws.path(), &["--infer", "plan", "--json"]);
    assert_eq!(strict.status.code(), Some(2), "{}", text(&strict));
    let message = text(&strict);
    for needle in [
        "[unmodeled] svc/go.mod",
        "[refused] app/package.json",
        "--infer=partial",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }

    let (plan, stderr) = ok_json(ws.path(), &["--infer=partial", "plan", "--json"]);
    let gaps: Vec<&str> = plan["inference"]["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["path"].as_str().unwrap())
        .collect();
    assert!(
        gaps.contains(&"svc/go.mod") && gaps.contains(&"app/package.json"),
        "{plan}"
    );
    assert!(
        stderr.contains("gap(s) not covered by the graph"),
        "{stderr}"
    );
}

#[test]
fn explicit_build_wins_and_infer_flag_rejects_unsupported_commands() {
    let ws = tempfile::tempdir().unwrap();
    polyglot(ws.path());
    put(
        ws.path(),
        "web/BUILD",
        "filegroup(name = \"sources\", srcs = [\"basic.test.js\"])\n",
    );
    let graph = described(ws.path(), true).join("\n");
    assert!(graph.contains("//web:sources"), "{graph}");
    assert!(!graph.contains("//web:web"), "{graph}");
    assert!(
        graph.contains("//:demo") && graph.contains("//py:pydemo"),
        "{graph}"
    );

    let init = anneal(ws.path(), &["--infer", "init", "--dry-run"]);
    assert_eq!(init.status.code(), Some(2), "{}", text(&init));
    assert!(!ws.path().join("BUILD").exists());
}

#[test]
fn infer_verify_matches_explicit_verify_outcomes() {
    let inferred = tempfile::tempdir().unwrap();
    let explicit = tempfile::tempdir().unwrap();
    polyglot(inferred.path());
    copy_tree(inferred.path(), explicit.path());
    let before = files(inferred.path());
    let init = anneal(explicit.path(), &["init"]);
    assert!(init.status.success(), "{}", text(&init));

    // Same actions with the same outcomes and case counts (cache provenance aside).
    let outcomes = |json: &Value| -> Vec<String> {
        let mut out: Vec<String> = json["actions"]
            .as_array()
            .unwrap_or_else(|| panic!("verify --json has no actions: {json}"))
            .iter()
            .map(|a| format!("{} {} {}", a["action"], a["code"], a["cases"]))
            .collect();
        out.sort();
        out
    };
    let (explicit_run, _) = ok_json(explicit.path(), &["verify", "--full", "--json"]);
    let (inferred_run, _) = ok_json(inferred.path(), &["--infer", "verify", "--full", "--json"]);
    assert_eq!(outcomes(&inferred_run), outcomes(&explicit_run));
    assert!(outcomes(&inferred_run).len() >= 6, "{inferred_run}");
    assert_eq!(inferred_run["ok"], true);
    assert!(
        inferred_run["inference"]["inferred"].is_array(),
        "{inferred_run}"
    );
    assert_eq!(
        files(inferred.path()),
        before,
        "--infer verify wrote to the checkout"
    );
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=test@anneal.dev",
            "-c",
            "user.name=Anneal Test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", text(&out));
}

#[test]
fn infer_plan_scopes_source_edits_to_inferred_packages_and_widens_manifest_edits() {
    let ws = tempfile::tempdir().unwrap();
    polyglot(ws.path());
    git(ws.path(), &["init", "-q"]);
    git(ws.path(), &["add", "."]);
    git(ws.path(), &["commit", "-qm", "seed"]);

    // A source edit is owned by its inferred package: no workspace-wide fallback.
    put(ws.path(), "web/basic.test.js", "// edited\n");
    let (plan, _) = ok_json(ws.path(), &["--infer", "plan", "--base", "HEAD", "--json"]);
    assert_eq!(plan["workspace_wide"], false, "{plan}");
    assert_eq!(plan["targets"], serde_json::json!(["//web:web"]), "{plan}");

    // A manifest edit can change the inferred graph itself: select everything.
    git(ws.path(), &["checkout", "-q", "--", "."]);
    put(
        ws.path(),
        "py/pyproject.toml",
        "[project]\nname = \"pydemo\"\nversion = \"1.0.1\"\nrequires-python = \">=3.10\"\n",
    );
    let (plan, _) = ok_json(ws.path(), &["--infer", "plan", "--base", "HEAD", "--json"]);
    let mut targets: Vec<&str> = plan["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    targets.sort();
    assert_eq!(targets, ["//:demo", "//py:pydemo", "//web:web"], "{plan}");
}
