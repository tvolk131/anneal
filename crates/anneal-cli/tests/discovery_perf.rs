//! Regression and subprocess-budget tests for Track D discovery, Git batching,
//! freshness snapshots, and native coverage/suggestion paths.
//!
//! Verifies that performance optimizations preserve behavior across malformed
//! worktrees, deletions, renames, nested projects, ignore semantics, symlinks,
//! and multi-file coverage reports while cutting redundant Git subprocesses.

mod common;

use common::write_file;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn real_git() -> PathBuf {
    let out = Command::new("which")
        .arg("git")
        .output()
        .expect("locate git");
    assert!(out.status.success(), "git must be on PATH");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

fn git_ok(root: &Path, args: &[&str]) {
    let out = Command::new(real_git())
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {} failed:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git(root: &Path) {
    git_ok(root, &["init", "-q", "-b", "main"]);
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);
}

struct GitShim {
    _dir: tempfile::TempDir,
    shim_dir: PathBuf,
    log_path: PathBuf,
}

impl GitShim {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let shim_dir = dir.path().join("bin");
        fs::create_dir_all(&shim_dir).unwrap();
        let log_path = dir.path().join("git.log");
        let shim = shim_dir.join("git");
        let real = real_git();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log_path.display(),
            real.display()
        );
        fs::write(&shim, script).unwrap();
        let mut perms = fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&shim, perms).unwrap();
        Self {
            _dir: dir,
            shim_dir,
            log_path,
        }
    }

    fn run_anneal(&self, root: &Path, args: &[&str]) -> (Output, Vec<String>) {
        let _ = fs::remove_file(&self.log_path);
        let orig_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.shim_dir.clone()];
        paths.extend(std::env::split_paths(&orig_path));
        let joined = std::env::join_paths(paths).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .env("PATH", joined)
            .env("ANNEAL_STORE_DIR", "local")
            .env_remove("ANNEAL_REMOTE_CACHE")
            .arg("--workspace-root")
            .arg(root)
            .args(args)
            .output()
            .expect("run anneal");
        let calls = fs::read_to_string(&self.log_path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        (out, calls)
    }
}

fn parse_ok_json(out: &Output, label: &str) -> Value {
    assert!(
        out.status.success(),
        "{label} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{label}: invalid JSON ({e}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(val["version"], 1, "{val}");
    val
}

#[test]
fn audit_batches_check_ignore_across_many_materialized_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // 10 file routes (5 ignored, 5 unignored) + 2 directory routes (1 ignored, 1 unignored)
    // + 1 tracked generated destination.
    let mut gitignore = String::from(".anneal/\n");
    let mut gen_rules = String::new();
    let mut dep_entries = Vec::new();
    for i in 0..10 {
        gen_rules.push_str(&format!(
            "genrule(name = \"g{i}\", cmd = \"echo ok > $OUT\", outs = [\"f{i}.txt\"])\n"
        ));
        dep_entries.push(format!("\"//gen:g{i}\": \"gen/f{i}.txt\""));
        if i < 5 {
            gitignore.push_str(&format!("/app/gen/f{i}.txt\n"));
        }
    }
    gen_rules.push_str(
        "genrule(name = \"d0\", cmd = \"mkdir -p $OUT_DIR\", out_dirs = [\"dir0\"])\n\
         genrule(name = \"d1\", cmd = \"mkdir -p $OUT_DIR\", out_dirs = [\"dir1\"])\n\
         genrule(name = \"tr\", cmd = \"echo tracked > $OUT\", outs = [\"tracked.txt\"])\n",
    );
    dep_entries.push("\"//gen:d0\": \"gen/dir0\"".into());
    dep_entries.push("\"//gen:d1\": \"gen/dir1\"".into());
    dep_entries.push("\"//gen:tr\": \"gen/tracked.txt\"".into());
    gitignore.push_str("/app/gen/dir0/\n");

    write_file(root, ".gitignore", &gitignore);
    write_file(
        root,
        "anneal.toml",
        "[[materialize]]\ntarget = \"//app:app\"\n",
    );
    write_file(root, "gen/BUILD.anneal", &gen_rules);
    write_file(
        root,
        "app/BUILD.anneal",
        &format!(
            "genrule(\n  name = \"app\",\n  deps = {{\n    {}\n  }},\n  cmd = \"echo ok > $OUT\",\n  outs = [\"out.txt\"],\n)\n",
            dep_entries.join(",\n    ")
        ),
    );
    write_file(root, "app/gen/tracked.txt", "committed\n");
    init_git(root);

    let shim = GitShim::new();
    let (out, calls) = shim.run_anneal(root, &["audit", "--json"]);
    let report = parse_ok_json(&out, "audit --json");

    let check_ignore_calls: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("check-ignore"))
        .collect();
    assert!(
        check_ignore_calls.len() <= 2,
        "expected batched check-ignore (<= 2 calls), got {}: {calls:#?}",
        check_ignore_calls.len()
    );

    let facts = report["facts"].as_array().unwrap();
    let unignored: Vec<&str> = facts
        .iter()
        .filter(|f| f["code"] == "materialize_destination_unignored")
        .filter_map(|f| f["subject"].as_str())
        .collect();
    assert_eq!(
        unignored,
        vec![
            "app/gen/dir1",
            "app/gen/f5.txt",
            "app/gen/f6.txt",
            "app/gen/f7.txt",
            "app/gen/f8.txt",
            "app/gen/f9.txt",
        ],
        "expected exact unignored file and directory routes; facts={facts:#?}"
    );
    assert!(
        facts
            .iter()
            .any(|f| f["code"] == "declared_generated_committed"
                && f["subject"] == "app/gen/tracked.txt"),
        "expected tracked generated route to still be flagged; facts={facts:#?}"
    );
}

#[test]
fn plan_cuts_rev_parse_and_preserves_deletions_nested_worktrees_and_malformed_git() {
    let tmp = common::workspace(&[
        (
            "pkg/BUILD.anneal",
            "filegroup(name = \"s\", srcs = [\"a.txt\", \"b.txt\"])\n",
        ),
        ("pkg/a.txt", "a1\n"),
        ("pkg/b.txt", "b1\n"),
        ("pkg/del.txt", "gone\n"),
    ]);
    let root = tmp.path();
    init_git(root);

    let shim = GitShim::new();

    // 1. Clean repo root: zero `rev-parse --show-prefix` subprocesses.
    let (out, calls) = shim.run_anneal(root, &["plan", "--json"]);
    let clean = parse_ok_json(&out, "plan clean");
    assert_eq!(clean["changed_files"].as_array().unwrap().len(), 0);
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "clean plan should not spawn git rev-parse: {calls:#?}"
    );

    // 2. Dirty repo root with edit, deletion, rename, and untracked file.
    write_file(root, "pkg/a.txt", "a2\n");
    fs::remove_file(root.join("pkg/del.txt")).unwrap();
    git_ok(root, &["mv", "pkg/b.txt", "pkg/b_renamed.txt"]);
    write_file(root, "pkg/new.txt", "new\n");

    let (out, calls) = shim.run_anneal(root, &["plan", "--json"]);
    let dirty = parse_ok_json(&out, "plan dirty");
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "standard repo root dirty plan should not spawn git rev-parse: {calls:#?}"
    );
    let changed: Vec<&str> = dirty["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "pkg/a.txt",
        "pkg/b.txt",
        "pkg/b_renamed.txt",
        "pkg/del.txt",
        "pkg/new.txt",
    ] {
        assert!(
            changed.contains(&expected),
            "missing {expected} in {changed:?}"
        );
    }

    // 3. `--since HEAD` and `--base HEAD` use `git diff --relative` (no `rev-parse`).
    let (out, calls) = shim.run_anneal(root, &["plan", "--since", "HEAD", "--json"]);
    let since = parse_ok_json(&out, "plan --since HEAD");
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "plan --since should not spawn git rev-parse: {calls:#?}"
    );
    let since_files: Vec<&str> = since["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(since_files.contains(&"pkg/del.txt"), "{since_files:?}");
    assert!(since_files.contains(&"pkg/b.txt"), "{since_files:?}");
    assert!(
        since_files.contains(&"pkg/b_renamed.txt"),
        "{since_files:?}"
    );

    let (out, calls) = shim.run_anneal(root, &["plan", "--base", "main", "--json"]);
    let base = parse_ok_json(&out, "plan --base main");
    assert!(
        !calls.iter().any(|c| c.contains("rev-parse")),
        "plan --base should not spawn git rev-parse: {calls:#?}"
    );
    assert_eq!(base["changed_files"], since["changed_files"]);

    // 4. Nested workspace inside a larger git repo: rebase paths, drop siblings, keep deletions.
    let nested_tmp = tempfile::tempdir().unwrap();
    let repo = nested_tmp.path();
    write_file(
        repo,
        "apps/ws/pkg/BUILD.anneal",
        "filegroup(name = \"s\", srcs = [\"x.txt\"])\n",
    );
    write_file(repo, "apps/ws/pkg/x.txt", "1\n");
    write_file(repo, "apps/ws/pkg/drop.txt", "d\n");
    write_file(repo, "sibling/other.txt", "s1\n");
    init_git(repo);

    write_file(repo, "apps/ws/pkg/x.txt", "2\n");
    fs::remove_file(repo.join("apps/ws/pkg/drop.txt")).unwrap();
    write_file(repo, "sibling/other.txt", "s2\n");
    write_file(repo, "sibling/untracked.txt", "u\n");

    let ws = repo.join("apps/ws");
    for args in [
        &["plan", "--json"][..],
        &["plan", "--since", "HEAD", "--json"][..],
        &["plan", "--base", "main", "--json"][..],
    ] {
        let (out, _) = shim.run_anneal(&ws, args);
        let rep = parse_ok_json(&out, &format!("nested {args:?}"));
        let files: Vec<&str> = rep["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(files, vec!["pkg/drop.txt", "pkg/x.txt"], "nested {args:?}");
    }

    // 5. Linked worktree (`git worktree add`).
    let wt_parent = tempfile::tempdir().unwrap();
    let wt = wt_parent.path().join("linked");
    git_ok(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().unwrap(),
        ],
    );
    write_file(&wt, "apps/ws/pkg/x.txt", "wt\n");
    let (out, _) = shim.run_anneal(&wt.join("apps/ws"), &["plan", "--json"]);
    let wt_rep = parse_ok_json(&out, "linked worktree plan");
    assert_eq!(wt_rep["changed_files"], serde_json::json!(["pkg/x.txt"]));
    git_ok(
        repo,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );

    // 6. Malformed worktree (broken `.git` file): plan must fail cleanly, audit degrades safely.
    let broken_tmp = tempfile::tempdir().unwrap();
    let broken = broken_tmp.path();
    write_file(
        broken,
        ".git",
        "gitdir: /nonexistent/anneal/broken/gitdir\n",
    );
    write_file(broken, "src/lib.rs", "pub fn f() {}\n");

    let (out, _) = shim.run_anneal(broken, &["plan", "--json"]);
    assert!(
        !out.status.success(),
        "malformed worktree must not silently succeed in plan: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (out, _) = shim.run_anneal(broken, &["audit", "--json"]);
    let broken_audit = parse_ok_json(&out, "malformed worktree audit");
    assert_eq!(broken_audit["summary"]["git_repo"], false);
}

#[test]
fn audit_and_coverage_preserve_ignore_semantics_nested_projects_and_symlinks() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\nCargo.lock\nignored_src/\n"),
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", "pub fn ok() {}\n"),
        ("nested/anneal.toml", "[toolchains]\n"),
        ("nested/src/deep.rs", "pub fn nested() {}\n"),
    ]);
    let root = tmp.path();
    init_git(root);

    // Untracked ignored source vs untracked unignored source.
    write_file(root, "ignored_src/skip.rs", "pub fn skip() {}\n");
    write_file(root, "src/extra.rs", "pub fn extra() {}\n");
    symlink(root.join("src/lib.rs"), root.join("src/link.rs")).unwrap();

    let shim = GitShim::new();
    let (out, _) = shim.run_anneal(root, &["audit", "--json"]);
    let audit = parse_ok_json(&out, "audit ignore semantics");
    assert!(
        audit["facts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["code"] == "ignored_cargo_lock" && f["subject"] == "Cargo.lock"),
        "ignored Cargo.lock must still be flagged even when absent on disk: {audit:#?}"
    );
    assert!(
        audit["scan"]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|n| n.contains("symlink")),
        "symlink must be skipped and noted: {audit:#?}"
    );

    let (out, _) = shim.run_anneal(root, &["coverage", "--json"]);
    let cov = parse_ok_json(&out, "coverage ignore semantics");
    let paths: Vec<&str> = cov["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert!(paths.contains(&"src/lib.rs"), "{paths:?}");
    assert!(paths.contains(&"src/extra.rs"), "{paths:?}");
    assert!(!paths.contains(&"ignored_src/skip.rs"), "{paths:?}");
    assert!(!paths.contains(&"nested/src/deep.rs"), "{paths:?}");
    assert!(!paths.contains(&"src/link.rs"), "{paths:?}");
}

#[test]
fn native_coverage_streaming_and_workspace_inheritance_work_on_large_reports() {
    // 1. Python streaming coverage.json with many untouched files.
    let py_tmp = tempfile::tempdir().unwrap();
    let py = py_tmp.path();
    write_file(
        py,
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n",
    );
    write_file(py, "src/pkg/calc.py", "def add(a, b):\n    return a + b\n");
    write_file(py, "tests/test_calc.py", "def test_add(): pass\n");
    write_file(py, "tests/test_special.py", "def test_special(): pass\n");

    let mut files_json = String::from("{\"files\":{");
    for i in 0..250 {
        files_json.push_str(&format!(
            "\"src/pkg/unused_{i}.py\":{{\"contexts\":{{\"1\":[\"tests/test_calc.py::test_add\"]}}}},"
        ));
    }
    files_json.push_str(
        "\"src/pkg/calc.py\":{\"contexts\":{\"2\":[\"tests/test_special.py::test_special\"]}}}}",
    );
    write_file(py, "coverage.json", &files_json);

    let shim = GitShim::new();
    let (out, _) = shim.run_anneal(
        py,
        &["tests-for", "src/pkg/calc.py", "--line", "2", "--json"],
    );
    let rep = parse_ok_json(&out, "python tests-for line 2");
    let argv = &rep["native"][0]["tests"][0]["argv"];
    assert_eq!(
        argv,
        &serde_json::json!(["pytest", "tests/test_special.py"])
    );

    // 2. JS monorepo workspace manager inheritance + multi-file lcov.info.
    let js_tmp = tempfile::tempdir().unwrap();
    let js = js_tmp.path();
    write_file(js, "package.json", r#"{"workspaces":["packages/*"]}"#);
    write_file(js, "yarn.lock", "");
    write_file(
        js,
        "packages/app/package.json",
        r#"{"scripts":{"test":"vitest"}}"#,
    );
    write_file(js, "packages/app/src/math.ts", "export const x = 1;\n");
    write_file(js, "packages/app/src/custom.spec.ts", "");
    let mut lcov = String::new();
    for i in 0..250 {
        lcov.push_str(&format!(
            "TN:src/custom.spec.ts\nSF:src/unused_{i}.ts\nDA:1,1\nDA:2,1\nend_of_record\n"
        ));
    }
    lcov.push_str("TN:src/custom.spec.ts\nSF:src/math.ts\nDA:1,1\nend_of_record\n");
    write_file(js, "packages/app/coverage/lcov.info", &lcov);

    let (out, _) = shim.run_anneal(
        js,
        &[
            "tests-for",
            "packages/app/src/math.ts",
            "--line",
            "1",
            "--json",
        ],
    );
    let js_rep = parse_ok_json(&out, "js tests-for line 1");
    let app_proj = js_rep["native"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["manifest"] == "packages/app/package.json")
        .unwrap_or_else(|| panic!("missing packages/app/package.json in {js_rep:#?}"));
    let js_argv = &app_proj["tests"][0]["argv"];
    assert_eq!(
        js_argv,
        &serde_json::json!(["yarn", "run", "test", "--run", "src/custom.spec.ts"]),
        "{app_proj:#?}"
    );
}

#[test]
fn freshness_parallel_capture_detects_edits_deletions_and_skips_git_outside_repo() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\n"),
        (
            "BUILD.anneal",
            "command_test(name = \"ok\", cmd = \"true\", srcs = [\"files/f000.txt\"])\n",
        ),
    ]);
    let root = tmp.path();
    // Create 160 files so capture exercises the parallel hashing path (>= 128).
    for i in 0..160 {
        write_file(
            root,
            &format!("files/f{i:03}.txt"),
            &format!("payload-{i}\n"),
        );
    }
    write_file(root, "files/run.sh", "#!/bin/sh\necho ok\n");
    let mut perms = fs::metadata(root.join("files/run.sh"))
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(root.join("files/run.sh"), perms).unwrap();
    symlink("f000.txt", root.join("files/link.txt")).unwrap();
    init_git(root);

    let shim = GitShim::new();
    let (out, _) = shim.run_anneal(root, &["verify", "//:ok", "--json"]);
    parse_ok_json(&out, "verify //:ok");

    let (out, _) = shim.run_anneal(root, &["status", "--json"]);
    let st = parse_ok_json(&out, "status current");
    assert_eq!(st["freshness"]["state"], "current", "{st}");

    // Edit one file and delete another.
    write_file(root, "files/f142.txt", "changed\n");
    fs::remove_file(root.join("files/f017.txt")).unwrap();

    let (out, _) = shim.run_anneal(root, &["status", "--json"]);
    let st2 = parse_ok_json(&out, "status stale");
    assert_eq!(st2["freshness"]["state"], "stale", "{st2}");
    assert_eq!(st2["freshness"]["count"], 2, "{st2}");
    let changed: Vec<&str> = st2["freshness"]["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(changed, vec!["files/f017.txt", "files/f142.txt"]);

    // Outside any git repository, freshness must not spawn `git ls-files`.
    let nogit_tmp = tempfile::tempdir().unwrap();
    let nogit = nogit_tmp.path();
    write_file(
        nogit,
        "BUILD.anneal",
        "command_test(name = \"ok\", cmd = \"true\")\n",
    );
    let (out, calls) = shim.run_anneal(nogit, &["verify", "//:ok", "--json"]);
    parse_ok_json(&out, "non-git verify");
    assert!(
        !calls.iter().any(|c| c.contains("ls-files")),
        "freshness should not spawn git ls-files outside a git worktree: {calls:#?}"
    );
}
