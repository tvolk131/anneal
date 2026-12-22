//! Change-scoped verification must agree with clean full verification.
//!
//! Each case commits a workspace that verifies cleanly, applies an edit and
//! then checks three properties against a fresh, per-case store:
//!
//! 1. verdict: if `verify --full` fails, `verify --since/--base` must not exit 0;
//! 2. failures: every target failing under full verification is selected by
//!    `affected` (unless the selection is workspace-wide);
//! 3. action keys: every target with an action that re-executed after the edit
//!    (its key changed; all fixture actions are deterministic and cached at the
//!    ref) is selected.
//!
//! Set `ANNEAL_SELECTION_BIN` to check another binary (for example the frozen
//! baseline) instead of the one Cargo built.
//!
//! Fixtures are POSIX-only except the reported nested-BUILD Cargo repro. The
//! broader catalog and the seeded random harness live in
//! `scripts/confidence-selection/run.py`; results are in
//! `docs/benchmarks/confidence-selection.md`.
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const TEST_CMD: &str = "cat $(SRCS) </dev/null > .all && ! grep -qx BAD .all";
const GEN_CMD: &str = "cat $(SRCS) </dev/null | grep -v '^#' > $(OUTS) || true";

fn list(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| format!("\"{s}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

fn deps(deps: &[(&str, &str)]) -> String {
    if deps.is_empty() {
        return String::new();
    }
    let body: Vec<String> = deps
        .iter()
        .map(|(l, p)| format!("\"{l}\": \"{p}\""))
        .collect();
    format!(", deps = {{{}}}", body.join(", "))
}

fn test(name: &str, srcs: &[&str], dep: &[(&str, &str)]) -> String {
    format!(
        "command_test(name = \"{name}\", srcs = {}{}, cmd = \"{TEST_CMD}\", deterministic = True)\n",
        list(srcs),
        deps(dep)
    )
}

fn gen(name: &str, srcs: &[&str], dep: &[(&str, &str)]) -> String {
    format!(
        "genrule(name = \"{name}\", srcs = {}{}, outs = [\"{name}.out\"], cmd = \"{GEN_CMD}\", deterministic = True)\n",
        list(srcs),
        deps(dep)
    )
}

fn rust_lib(expected: u32) -> String {
    format!(
        "pub fn f() -> u32 {{ 1 }}\n#[cfg(test)]\nmod t {{\n    #[test]\n    fn ok() {{\n        assert_eq!(super::f(), {expected});\n    }}\n}}\n"
    )
}

struct Ws {
    tmp: tempfile::TempDir,
}

struct Run {
    code: i32,
    json: Value,
}

impl Ws {
    fn new(files: &[(&str, &str)]) -> Self {
        Self::with_links(files, &[])
    }

    /// Like [`Ws::new`], plus `(link, target)` symlinks committed in the ref state.
    fn with_links(files: &[(&str, &str)], links: &[(&str, &str)]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Ws { tmp };
        fs::create_dir_all(ws.root()).unwrap();
        ws.put(".gitignore", ".anneal/\ntarget/\n");
        for (path, text) in files {
            ws.put(path, text);
        }
        for (link, target) in links {
            std::os::unix::fs::symlink(target, ws.root().join(link)).unwrap();
        }
        ws.git(&["init", "-q", "-b", "main"]);
        let top = ws.git(&["rev-parse", "--show-toplevel"]);
        assert_eq!(
            fs::canonicalize(top.trim()).unwrap(),
            fs::canonicalize(ws.root()).unwrap(),
            "fixture must be its own Git repository"
        );
        ws.commit("ref");
        let warm = ws.anneal(&["verify", "--full"]);
        assert_eq!(warm.code, 0, "ref state must verify: {}", warm.json);
        ws
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("ws")
    }

    fn put(&self, path: &str, text: &str) {
        let p = self.root().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn append(&self, path: &str, text: &str) {
        let old = fs::read_to_string(self.root().join(path)).unwrap();
        self.put(path, &(old + text));
    }

    fn env(&self, cmd: &mut Command) {
        cmd.current_dir(self.root())
            .env("ANNEAL_STORE_DIR", self.tmp.path().join("store"))
            .env("XDG_CONFIG_HOME", self.tmp.path().join("xdg"))
            .env("GIT_CEILING_DIRECTORIES", self.tmp.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("CARGO_NET_OFFLINE", "true")
            .env_remove("ANNEAL_REMOTE_CACHE")
            .env_remove("ANNEAL_MACHINE_JOBS")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
            cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
        }
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        self.env(&mut cmd);
        let out = cmd
            .args([
                "-c",
                "user.name=Selection",
                "-c",
                "user.email=selection@anneal.invalid",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }

    fn anneal(&self, args: &[&str]) -> Run {
        let mut cmd = Command::new(anneal_bin());
        self.env(&mut cmd);
        let out = cmd.args(args).arg("--json").output().unwrap();
        let json = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        Run {
            code: out.status.code().unwrap_or(-1),
            json,
        }
    }

    /// Run the three oracles for a scope (`["--since", "HEAD"]`, `["--base", "main"]`).
    fn assert_scope_matches_full(&self, scope: &[&str], full_fails: bool) {
        let mut affected_args = vec!["affected"];
        affected_args.extend_from_slice(scope);
        let mut cmd = Command::new(anneal_bin());
        self.env(&mut cmd);
        let out = cmd
            .args(&affected_args)
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "affected: {out:?}");
        let affected: Value = serde_json::from_slice(&out.stdout).unwrap();
        let selected = strings(&affected["targets"]);
        let wide = affected["workspace_wide"].as_bool().unwrap_or(false);

        let mut verify_args = vec!["verify"];
        verify_args.extend_from_slice(scope);
        let scoped = self.anneal(&verify_args);
        let full = self.anneal(&["verify", "--full"]);
        assert_eq!(
            full.code != 0,
            full_fails,
            "fixture: unexpected full verdict {}",
            full.json
        );

        let failing = action_targets(&full.json, |a| a["code"] != "ok");
        let rekeyed: BTreeSet<String> = action_targets(&scoped.json, |a| a["cache"] == "none")
            .union(&action_targets(&full.json, |a| a["cache"] == "none"))
            .cloned()
            .collect();
        let context = format!(
            "changed {}; selected {selected:?} (workspace_wide {wide}); full failures \
             {failing:?}; re-keyed {rekeyed:?}; scoped exit {} full exit {}",
            affected["changed_files"], scoped.code, full.code
        );
        if full_fails {
            assert_ne!(
                scoped.code, 0,
                "unsafe pass: scoped verify passed while full failed: {context}"
            );
        }
        if !wide {
            let missed: Vec<_> = failing.difference(&selected).collect();
            assert!(
                missed.is_empty(),
                "failing targets not selected {missed:?}: {context}"
            );
            let missed: Vec<_> = rekeyed.difference(&selected).collect();
            assert!(
                missed.is_empty(),
                "re-keyed targets not selected {missed:?}: {context}"
            );
        }
    }
}

fn anneal_bin() -> PathBuf {
    std::env::var_os("ANNEAL_SELECTION_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_anneal")))
}

fn strings(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn action_targets(report: &Value, keep: impl Fn(&Value) -> bool) -> BTreeSet<String> {
    report["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| keep(a))
        .filter_map(|a| {
            a["action"]
                .as_str()?
                .split_whitespace()
                .find(|t| t.starts_with("//"))
        })
        .map(str::to_owned)
        .collect()
}

const SINCE_HEAD: &[&str] = &["--since", "HEAD"];

// --- sources reached across a nested BUILD (finding F1) --------------------

#[test]
fn nested_build_cargo_member_edit_selects_root_workspace() {
    let w = Ws::new(&[
        ("BUILD", "cargo_workspace(name = \"ws\")\n"),
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/foo\"]\nresolver = \"2\"\n"),
        (
            "Cargo.lock",
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"foo\"\nversion = \"0.1.0\"\n",
        ),
        (
            "crates/foo/Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("crates/foo/src/lib.rs", &rust_lib(1)),
        ("crates/foo/BUILD", "command_test(name = \"docs\", cmd = \"echo ok\")\n"),
    ]);
    w.put("crates/foo/src/lib.rs", &rust_lib(2));
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn cross_package_srcs_select_declaring_target() {
    let w = Ws::new(&[
        ("BUILD", &test("root_t", &["sub/data.txt"], &[])),
        ("sub/BUILD", &test("sub_t", &[], &[])),
        ("sub/data.txt", "ok\n"),
    ]);
    w.put("sub/data.txt", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn cross_package_generator_srcs_select_generator_and_consumers() {
    let w = Ws::new(&[
        ("BUILD", &gen("schema", &["api/schema.txt"], &[])),
        ("api/BUILD", &test("lint", &[], &[])),
        ("api/schema.txt", "ok\n"),
        (
            "app/BUILD",
            &test("app_t", &[], &[("//:schema", "in/schema.txt")]),
        ),
    ]);
    w.append("api/schema.txt", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn cross_package_filegroup_selects_consumers() {
    let w = Ws::new(&[
        (
            "BUILD",
            "filegroup(name = \"assets\", srcs = [\"web/logo.txt\"])\n",
        ),
        ("web/BUILD", &test("web_t", &[], &[])),
        ("web/logo.txt", "ok\n"),
        (
            "pkg/BUILD",
            &test("pkg_t", &[], &[("//:assets", "in/logo.txt")]),
        ),
    ]);
    w.put("web/logo.txt", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

// --- inputs whose edits do not appear under the declaring package ---------

#[test]
fn symlinked_source_into_other_package_selects_declaring_target() {
    let w = Ws::with_links(
        &[
            ("p/BUILD", &test("p_t", &["link.txt"], &[])),
            ("q/BUILD", &test("q_t", &[], &[])),
            ("q/real.txt", "ok\n"),
        ],
        &[("p/link.txt", "../q/real.txt")],
    );
    w.put("q/real.txt", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn gitignored_declared_input_edit_is_not_silently_skipped() {
    let w = Ws::new(&[
        (".gitignore", ".anneal/\ntarget/\nlocal.cfg\n"),
        ("BUILD", &test("root_t", &["local.cfg"], &[])),
        ("local.cfg", "ok\n"),
    ]);
    w.put("local.cfg", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

// --- regression guards that hold on the baseline ---------------------------

#[test]
fn generator_chain_and_comment_cutoff() {
    let w = Ws::new(&[
        ("a/BUILD", &gen("g", &["in.txt"], &[])),
        ("a/in.txt", "ok\n"),
        ("b/BUILD", &gen("h", &[], &[("//a:g", "g.txt")])),
        ("c/BUILD", &test("c_t", &[], &[("//b:h", "h.txt")])),
    ]);
    w.append("a/in.txt", "# comment only\n");
    w.assert_scope_matches_full(SINCE_HEAD, false);
    w.append("a/in.txt", "BAD\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn nested_package_boundary_changes_in_history_and_worktree() {
    let w = Ws::new(&[
        ("BUILD", &test("root_t", &["lib/x.txt"], &[])),
        ("lib/x.txt", "ok\n"),
    ]);
    w.put("lib/BUILD", &test("lib_t", &[], &[]));
    w.commit("add nested package");
    w.append("lib/x.txt", "BAD\n");
    w.commit("break");
    w.assert_scope_matches_full(&["--since", "HEAD~2"], true);
}

#[test]
fn removed_nested_build_and_rename_into_parent() {
    let w = Ws::new(&[
        ("a/BUILD", &test("a_t", &["top.txt"], &[])),
        ("a/top.txt", "ok\n"),
        ("a/sub/BUILD", &test("sub_t", &["f.txt"], &[])),
        ("a/sub/f.txt", "ok\n"),
    ]);
    fs::remove_file(w.root().join("a/sub/BUILD")).unwrap();
    w.git(&["mv", "a/sub/f.txt", "a/g.txt"]);
    w.append("a/g.txt", "BAD\n");
    w.put("a/BUILD", &test("a_t", &["top.txt", "g.txt"], &[]));
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn transitive_bzl_load_from_nested_package() {
    let w = Ws::new(&[
        ("BUILD", "load(\"//:defs.bzl\", \"mk\")\nmk(\"root_t\")\n"),
        (
            "defs.bzl",
            "load(\"//lib:inner.bzl\", \"CMD\")\ndef mk(name):\n    command_test(name = name, cmd = CMD, deterministic = True)\n",
        ),
        ("lib/BUILD", &test("lib_t", &[], &[])),
        ("lib/inner.bzl", "CMD = \"true\"\n"),
    ]);
    w.put("lib/inner.bzl", "CMD = \"false\"\n");
    w.assert_scope_matches_full(SINCE_HEAD, true);
}

#[test]
fn merge_base_ignores_main_and_reverted_history() {
    let w = Ws::new(&[
        ("p/BUILD", &test("p_t", &["a.txt"], &[])),
        ("p/a.txt", "ok\n"),
        ("q/BUILD", &test("q_t", &["b.txt"], &[])),
        ("q/b.txt", "ok\n"),
    ]);
    w.git(&["checkout", "-q", "-b", "feature"]);
    w.append("p/a.txt", "BAD\n");
    w.commit("break p");
    w.git(&["checkout", "-q", "main"]);
    w.append("q/b.txt", "main moves\n");
    w.commit("main");
    w.git(&["checkout", "-q", "feature"]);
    w.assert_scope_matches_full(&["--base", "main"], true);
    w.put("p/a.txt", "ok\n");
    w.commit("revert p");
    w.append("q/b.txt", "BAD\n");
    w.commit("break q");
    w.assert_scope_matches_full(&["--since", "HEAD~3"], true);
}

#[test]
fn deleted_declared_source_fails_both_scopes() {
    let w = Ws::new(&[
        ("p/BUILD", &test("p_t", &["a.txt", "b.txt"], &[])),
        ("p/a.txt", "ok\n"),
        ("p/b.txt", "ok\n"),
    ]);
    fs::remove_file(w.root().join("p/b.txt")).unwrap();
    let scoped = w.anneal(&["verify", "--since", "HEAD"]);
    let full = w.anneal(&["verify", "--full"]);
    assert_ne!(full.code, 0, "{}", full.json);
    assert_ne!(
        scoped.code, 0,
        "unsafe pass after deleting a declared source"
    );
}
