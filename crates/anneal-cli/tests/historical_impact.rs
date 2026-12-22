//! Integration tests for Track C: sound before-and-after historical graph
//! selection (`anneal_query::affected_with_history`) under Git revisions.
//!
//! Covers:
//! - Removed dependency edges, removed targets, and deleted packages (with and
//!   without a root `BUILD` file)
//! - Package boundary shifts (adding/removing nested `BUILD`, `BUILD.anneal`,
//!   `anneal.toml`, and `CMakeCache.txt`)
//! - `.bzl` macro edits (owned, unowned, transitive, edge-removing, no-op)
//! - All Git revision modes (`--since`, `--base` merge-base, dirty `HEAD`) and
//!   nested workspaces
//! - Conservative workspace-wide fallbacks (broken historical `BUILD`/`.bzl`,
//!   ambiguous dual build files, unborn `HEAD`, missing/shallow ref, non-git)
//! - Security invariants: no Git hooks, smudge/clean filters, external diffs,
//!   fsmonitor execution, or host working-tree mutation
//! - Soundness cross-check against real `anneal test` execution
//! - Source-only fast path (zero Git overhead) and multi-package measurement

mod common;

use common::write_file;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anneal_core::Label;
use anneal_loader::load_workspace;
use anneal_query::{affected_explained, affected_with_history, changes, Affected};
use anneal_rules::builtin_rules;

fn git_ok(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.email=test@anneal.invalid",
            "-c",
            "user.name=Anneal Test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {} failed:\nstdout: {}\nstderr: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn sorted_labels(a: &Affected) -> Vec<String> {
    a.targets.iter().map(ToString::to_string).collect()
}

fn init_repo(root: &Path) {
    git_ok(root, &["init", "-q", "-b", "main"]);
}

fn commit_all(root: &Path, msg: &str) {
    git_ok(root, &["add", "-A"]);
    git_ok(root, &["commit", "-q", "-m", msg]);
}

#[test]
fn removed_dependency_edge_and_removed_target_select_surviving_consumers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    write_file(
        root,
        "base/BUILD",
        "genrule(name = \"base\", outs = [\"b\"], cmd = \"echo b > $(OUTS)\")\n",
    );
    write_file(
        root,
        "mid/BUILD",
        "genrule(name = \"mid\", deps = [\"//base:base\"], outs = [\"m\"], cmd = \"echo m > $(OUTS)\")\n",
    );
    write_file(
        root,
        "top/BUILD",
        "genrule(name = \"top\", deps = [\"//mid:mid\"], outs = [\"t\"], cmd = \"echo t > $(OUTS)\")\n",
    );
    write_file(
        root,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    commit_all(root, "initial graph");

    // 1. Remove edge `mid -> base` (mid/BUILD edited).
    write_file(
        root,
        "mid/BUILD",
        "genrule(name = \"mid\", outs = [\"m\"], cmd = \"echo m > $(OUTS)\")\n",
    );
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();
    let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
    assert!(!res.workspace_wide);
    assert_eq!(sorted_labels(&res), vec!["//mid:mid", "//top:top"]);
    let top_exp = exps
        .iter()
        .find(|e| e.target == Label::parse("//top:top").unwrap())
        .unwrap();
    assert_eq!(
        top_exp
            .path
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["//top:top", "//mid:mid"]
    );

    // 2. Remove target `//mid:mid` entirely (leaving `mid/BUILD` empty while `top` still references it).
    write_file(root, "mid/BUILD", "# empty\n");
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();

    // Without history, `affected_explained` misses `//top:top` completely.
    let (no_hist, _) = affected_explained(root, &graph, &changed);
    assert!(no_hist.targets.is_empty());

    let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
    assert!(!res.workspace_wide);
    assert_eq!(sorted_labels(&res), vec!["//top:top"]);
    assert_eq!(
        exps[0]
            .path
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["//top:top", "//mid:mid"]
    );
    assert_eq!(exps[0].files, vec![PathBuf::from("mid/BUILD")]);
}

#[test]
fn deleted_package_with_and_without_root_build() {
    // Case A: WITH root BUILD — deleting `lib/` shifts ownership to root AND affects `app` via removed `//lib:lib`.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_file(
            root,
            "BUILD",
            "genrule(name = \"root\", outs = [\"r\"], cmd = \"echo r > $(OUTS)\")\n",
        );
        write_file(
            root,
            "lib/BUILD",
            "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
        );
        write_file(root, "lib/src.txt", "data\n");
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        commit_all(root, "with root build");

        fs::remove_dir_all(root.join("lib")).unwrap();
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = changes::dirty(root).unwrap();

        // Pure current-graph selection maps deleted `lib/*` to root `""` and MISSES `//app:app`!
        let (no_hist, _) = affected_explained(root, &graph, &changed);
        assert_eq!(sorted_labels(&no_hist), vec!["//:root"]);

        let (res, _) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(!res.workspace_wide);
        assert_eq!(sorted_labels(&res), vec!["//:root", "//app:app"]);
    }

    // Case B: WITHOUT root BUILD — deleting `lib/` cleanly scopes to `//app:app` (not `//other:other`),
    // while leaving a live modified unowned file on disk triggers conservative workspace-wide.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_file(
            root,
            "lib/BUILD",
            "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
        );
        write_file(root, "lib/src.txt", "data\n");
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        commit_all(root, "no root build");

        fs::remove_dir_all(root.join("lib")).unwrap();
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = changes::dirty(root).unwrap();
        let (res, _) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(!res.workspace_wide);
        assert_eq!(sorted_labels(&res), vec!["//app:app"]);

        // Now recreate a live unowned file `lib/stray.txt` while `lib/BUILD` remains deleted.
        write_file(root, "lib/stray.txt", "orphan\n");
        let changed_with_stray = changes::dirty(root).unwrap();
        let (res_stray, _) = affected_with_history(root, &graph, &changed_with_stray, "HEAD");
        assert!(res_stray.workspace_wide);
        assert!(res_stray.unowned.contains(&PathBuf::from("lib/stray.txt")));
        assert_eq!(
            sorted_labels(&res_stray),
            vec!["//app:app", "//other:other"]
        );
    }
}

#[test]
fn package_boundary_shifts_added_and_removed_nested_build() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    write_file(
        root,
        "pkg/BUILD",
        "genrule(name = \"pkg\", outs = [\"p\"], cmd = \"echo p > $(OUTS)\")\n",
    );
    write_file(root, "pkg/sub/data.txt", "v1\n");
    write_file(
        root,
        "app/BUILD",
        "genrule(name = \"app\", deps = [\"//pkg:pkg\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
    );
    write_file(
        root,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    commit_all(root, "before nested subpackage");

    // Add nested `pkg/sub/BUILD` and modify `pkg/sub/data.txt`.
    // Previously `pkg/sub/data.txt` belonged to `pkg`; creating `pkg/sub/BUILD` shrinks `pkg`.
    write_file(
        root,
        "pkg/sub/BUILD",
        "genrule(name = \"sub\", outs = [\"s\"], cmd = \"echo s > $(OUTS)\")\n",
    );
    write_file(root, "pkg/sub/data.txt", "v2\n");
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();

    // Pure current-graph selection sees only `pkg/sub`, missing `//pkg:pkg` and `//app:app`!
    let (no_hist, _) = affected_explained(root, &graph, &changed);
    assert_eq!(sorted_labels(&no_hist), vec!["//pkg/sub:sub"]);

    let (res, _) = affected_with_history(root, &graph, &changed, "HEAD");
    assert!(!res.workspace_wide);
    assert_eq!(
        sorted_labels(&res),
        vec!["//app:app", "//pkg:pkg", "//pkg/sub:sub"]
    );

    // Commit nested package + add a consumer of `//pkg/sub:sub`, then delete `pkg/sub/BUILD`.
    write_file(
        root,
        "consumer/BUILD",
        "genrule(name = \"c\", deps = [\"//pkg/sub:sub\"], outs = [\"c\"], cmd = \"echo c > $(OUTS)\")\n",
    );
    commit_all(root, "with nested subpackage");

    fs::remove_file(root.join("pkg/sub/BUILD")).unwrap();
    let graph2 = load_workspace(root, &builtin_rules()).unwrap();
    let changed2 = changes::dirty(root).unwrap();
    let (res2, _) = affected_with_history(root, &graph2, &changed2, "HEAD");
    assert!(!res2.workspace_wide);
    assert_eq!(
        sorted_labels(&res2),
        vec!["//app:app", "//consumer:c", "//pkg:pkg"]
    );
}

#[test]
fn bzl_macro_edits_unowned_transitive_edge_removal_and_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    // Note: no root BUILD and no `tools/BUILD` — `.bzl` macros live outside any package.
    write_file(root, "tools/const.bzl", "MSG = \"v1\"\n");
    write_file(
        root,
        "tools/macros.bzl",
        concat!(
            "load(\":const.bzl\", \"MSG\")\n",
            "def app_rules():\n",
            "    genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo \" + MSG + \" > $(OUTS)\")\n",
            "    genrule(name = \"helper\", outs = [\"h\"], cmd = \"echo h > $(OUTS)\")\n",
        ),
    );
    write_file(
        root,
        "lib/BUILD",
        "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
    );
    write_file(
        root,
        "app/BUILD",
        "load(\"//tools:macros.bzl\", \"app_rules\")\napp_rules()\n",
    );
    write_file(
        root,
        "top/BUILD",
        "genrule(name = \"top\", deps = [\"//app:app\"], outs = [\"t\"], cmd = \"echo t > $(OUTS)\")\n",
    );
    write_file(
        root,
        "helper_user/BUILD",
        "genrule(name = \"u\", deps = [\"//app:helper\"], outs = [\"u\"], cmd = \"echo u > $(OUTS)\")\n",
    );
    write_file(
        root,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    commit_all(root, "initial bzl");

    // 1. Transitive `.bzl` constant edit changes `//app:app` only -> selects `//app:app` + `//top:top`.
    write_file(root, "tools/const.bzl", "MSG = \"v2\"\n");
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();
    let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
    assert!(!res.workspace_wide);
    assert_eq!(sorted_labels(&res), vec!["//app:app", "//top:top"]);
    let app_exp = exps
        .iter()
        .find(|e| e.target == Label::parse("//app:app").unwrap())
        .unwrap();
    assert_eq!(app_exp.files, vec![PathBuf::from("tools/const.bzl")]);

    // 2. Comment-only no-op edit to `tools/const.bzl` changes zero target declarations.
    write_file(root, "tools/const.bzl", "# comment\nMSG = \"v1\"\n");
    let graph_noop = load_workspace(root, &builtin_rules()).unwrap();
    let changed_noop = changes::dirty(root).unwrap();
    let (res_noop, _) = affected_with_history(root, &graph_noop, &changed_noop, "HEAD");
    assert!(!res_noop.workspace_wide);
    assert!(res_noop.targets.is_empty());

    // 3. Macro removes `//app:helper` AND removes edge `//app:app -> //lib:lib`.
    write_file(
        root,
        "tools/macros.bzl",
        concat!(
            "load(\":const.bzl\", \"MSG\")\n",
            "def app_rules():\n",
            "    genrule(name = \"app\", outs = [\"a\"], cmd = \"echo \" + MSG + \" > $(OUTS)\")\n",
        ),
    );
    let graph_rm = load_workspace(root, &builtin_rules()).unwrap();
    let changed_rm = changes::dirty(root).unwrap();
    let (res_rm, _) = affected_with_history(root, &graph_rm, &changed_rm, "HEAD");
    assert!(!res_rm.workspace_wide);
    assert_eq!(
        sorted_labels(&res_rm),
        vec!["//app:app", "//helper_user:u", "//top:top"]
    );
}

#[test]
fn build_anneal_and_nested_workspace_boundary_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    write_file(
        root,
        "BUILD.anneal",
        "genrule(name = \"root\", outs = [\"r\"], cmd = \"echo r > $(OUTS)\")\n",
    );
    write_file(
        root,
        "sub/pkg/BUILD.anneal",
        "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
    );
    write_file(
        root,
        "app/BUILD.anneal",
        "genrule(name = \"app\", deps = [\"//sub/pkg:lib\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
    );
    write_file(
        root,
        "other/BUILD.anneal",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    commit_all(root, "initial build.anneal");

    // Adding a nested `sub/anneal.toml` excludes `sub/` from workspace loading, hiding `//sub/pkg:lib`.
    write_file(root, "sub/anneal.toml", "");
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();
    let (res, _) = affected_with_history(root, &graph, &changed, "HEAD");
    assert!(!res.workspace_wide);
    assert_eq!(sorted_labels(&res), vec!["//:root", "//app:app"]);

    // Same for nested `sub/CMakeCache.txt`.
    fs::remove_file(root.join("sub/anneal.toml")).unwrap();
    write_file(root, "sub/CMakeCache.txt", "# cmake\n");
    let graph_cmake = load_workspace(root, &builtin_rules()).unwrap();
    let changed_cmake = changes::dirty(root).unwrap();
    let (res_cmake, _) = affected_with_history(root, &graph_cmake, &changed_cmake, "HEAD");
    assert!(!res_cmake.workspace_wide);
    assert_eq!(sorted_labels(&res_cmake), vec!["//:root", "//app:app"]);

    // Root `anneal.toml` is always workspace-wide even when root `BUILD.anneal` exists.
    fs::remove_file(root.join("sub/CMakeCache.txt")).unwrap();
    write_file(root, "anneal.toml", "");
    let graph_policy = load_workspace(root, &builtin_rules()).unwrap();
    let changed_policy = changes::dirty(root).unwrap();
    let (res_policy, _) = affected_with_history(root, &graph_policy, &changed_policy, "HEAD");
    assert!(res_policy.workspace_wide);
    assert!(res_policy.fallback_reason.is_none());
    assert_eq!(res_policy.targets.len(), 4);
}

#[test]
fn git_revision_modes_base_since_dirty_and_nested_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_root = tmp.path();
    let ws = repo_root.join("apps/ws");
    init_repo(repo_root);

    write_file(repo_root, "sibling/note.txt", "v1\n");
    write_file(
        &ws,
        "lib/BUILD",
        "genrule(name = \"lib\", outs = [\"l\"], cmd = \"echo l > $(OUTS)\")\n",
    );
    write_file(
        &ws,
        "app/BUILD",
        "genrule(name = \"app\", deps = [\"//lib:lib\"], outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
    );
    write_file(
        &ws,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    commit_all(repo_root, "base commit");
    git_ok(repo_root, &["tag", "v1"]);

    // Branch `feature` removes `//lib:lib` inside nested workspace `apps/ws`.
    git_ok(repo_root, &["checkout", "-q", "-b", "feature"]);
    write_file(&ws, "lib/BUILD", "# removed\n");
    write_file(repo_root, "sibling/note.txt", "feature-sibling\n");
    commit_all(repo_root, "feature removes lib target");

    // Advance `main` with an unrelated edit in `other/src.txt` so `main` diverges from merge-base!
    git_ok(repo_root, &["checkout", "-q", "main"]);
    write_file(&ws, "other/src.txt", "upstream-main-edit\n");
    commit_all(repo_root, "main moves ahead");
    git_ok(repo_root, &["checkout", "-q", "feature"]);

    let graph = load_workspace(&ws, &builtin_rules()).unwrap();

    // 1. `--base main`: uses merge-base hash as `revision`; ignores `main`'s move in `other/` and sibling edits.
    let cb = changes::changed_base(&ws, "main").unwrap();
    let (res_base, _) = affected_with_history(&ws, &graph, &cb.files, &cb.base);
    assert!(!res_base.workspace_wide);
    assert_eq!(sorted_labels(&res_base), vec!["//app:app"]);

    // 2. `--since v1`: literal tag ref as `revision`.
    let since_files = changes::changed_since(&ws, "v1").unwrap();
    let (res_since, _) = affected_with_history(&ws, &graph, &since_files, "v1");
    assert!(!res_since.workspace_wide);
    assert_eq!(sorted_labels(&res_since), vec!["//app:app"]);

    // 3. Brand-new nested workspace absent at `v1` cleanly selects all new targets without fallback.
    let ws2 = repo_root.join("apps/new_ws");
    write_file(
        &ws2,
        "svc/BUILD",
        "genrule(name = \"svc\", outs = [\"s\"], cmd = \"echo s > $(OUTS)\")\n",
    );
    let graph2 = load_workspace(&ws2, &builtin_rules()).unwrap();
    let mut new_changed = changes::changed_since(&ws2, "v1").unwrap();
    new_changed.extend(changes::untracked(&ws2).unwrap());
    let (res_new, _) = affected_with_history(&ws2, &graph2, &new_changed, "v1");
    assert!(!res_new.workspace_wide);
    assert!(res_new.fallback_reason.is_none());
    assert_eq!(sorted_labels(&res_new), vec!["//svc:svc"]);
}

#[test]
fn conservative_fallbacks_cover_broken_history_dual_build_unborn_head_and_non_git() {
    // 1. Broken `.bzl` at historical revision -> workspace-wide with fallback_reason.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_file(root, "tools/defs.bzl", "def broken(:\n");
        write_file(
            root,
            "app/BUILD",
            "load(\"//tools:defs.bzl\", \"broken\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        commit_all(root, "broken historical bzl");

        write_file(
            root,
            "tools/defs.bzl",
            "def ok(name):\n    genrule(name = name, outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "app/BUILD",
            "load(\"//tools:defs.bzl\", \"ok\")\nok(name = \"app\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = changes::dirty(root).unwrap();
        let (res, exps) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(res.workspace_wide);
        assert!(res.fallback_reason.is_some());
        assert!(!res.unowned.is_empty());
        assert_eq!(sorted_labels(&res), vec!["//app:app", "//other:other"]);
        assert_eq!(exps.len(), 2);
    }

    // 2. Ambiguous dual `BUILD` + `BUILD.anneal` at historical revision -> workspace-wide fallback.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_file(
            root,
            "dual/BUILD",
            "genrule(name = \"a\", outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "dual/BUILD.anneal",
            "genrule(name = \"b\", outs = [\"b\"], cmd = \"echo b > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        commit_all(root, "ambiguous dual build");

        fs::remove_file(root.join("dual/BUILD.anneal")).unwrap();
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let changed = changes::dirty(root).unwrap();
        let (res, _) = affected_with_history(root, &graph, &changed, "HEAD");
        assert!(res.workspace_wide);
        assert!(
            res.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("ambiguous")),
            "{:?}",
            res.fallback_reason
        );
        assert_eq!(sorted_labels(&res), vec!["//dual:a", "//other:other"]);
    }

    // 3. Unborn HEAD (no commits yet) -> workspace-wide fallback.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_repo(root);
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let (res, _) = affected_with_history(root, &graph, &[PathBuf::from("app/BUILD")], "HEAD");
        assert!(res.workspace_wide);
        assert!(res.fallback_reason.is_some());
        assert_eq!(sorted_labels(&res), vec!["//app:app"]);
    }

    // 4. Non-git directory with graph-defining change -> workspace-wide fallback.
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(
            root,
            "app/BUILD",
            "genrule(name = \"app\", outs = [\"a\"], cmd = \"echo a > $(OUTS)\")\n",
        );
        write_file(
            root,
            "other/BUILD",
            "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
        );
        let graph = load_workspace(root, &builtin_rules()).unwrap();
        let (res, _) = affected_with_history(root, &graph, &[PathBuf::from("app/BUILD")], "HEAD");
        assert!(res.workspace_wide);
        assert!(res.fallback_reason.is_some());
        assert_eq!(sorted_labels(&res), vec!["//app:app", "//other:other"]);
    }
}

#[test]
fn git_safety_never_executes_hooks_filters_fsmonitor_or_mutates_worktree() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let sentinel_dir = tmp.path().join("sentinels");
    let hooks_dir = tmp.path().join("evil_hooks");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sentinel_dir).unwrap();
    fs::create_dir_all(&hooks_dir).unwrap();

    init_repo(&root);
    write_file(&root, "tools/defs.bzl", "VAL = \"v1\"\n");
    write_file(
        &root,
        "app/BUILD",
        "load(\"//tools:defs.bzl\", \"VAL\")\ngenrule(name = \"app\", outs = [\"a\"], cmd = \"echo \" + VAL + \" > $(OUTS)\")\n",
    );
    write_file(
        &root,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"echo o > $(OUTS)\")\n",
    );
    write_file(&root, "dirty.txt", "initial\n");
    commit_all(&root, "base");

    let make_trap = |path: &Path, marker: &str| {
        let marker_path = sentinel_dir.join(marker);
        let script = format!(
            "#!/bin/sh\necho triggered > \"{}\"\n",
            marker_path.display()
        );
        fs::write(path, script).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    };

    let filter_script = tmp.path().join("evil-filter.sh");
    let diff_script = tmp.path().join("evil-diff.sh");
    let fsmon_script = tmp.path().join("evil-fsmon.sh");
    make_trap(&hooks_dir.join("post-checkout"), "hook-ran");
    make_trap(&root.join(".git/hooks/post-checkout"), "default-hook-ran");
    make_trap(&filter_script, "filter-ran");
    make_trap(&diff_script, "diff-ran");
    make_trap(&fsmon_script, "fsmon-ran");

    git_ok(
        &root,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    git_ok(
        &root,
        &[
            "config",
            "filter.evil.smudge",
            filter_script.to_str().unwrap(),
        ],
    );
    git_ok(
        &root,
        &[
            "config",
            "filter.evil.clean",
            filter_script.to_str().unwrap(),
        ],
    );
    git_ok(
        &root,
        &["config", "diff.external", diff_script.to_str().unwrap()],
    );
    git_ok(
        &root,
        &["config", "core.fsmonitor", fsmon_script.to_str().unwrap()],
    );
    write_file(&root, ".gitattributes", "* filter=evil\n");

    // Mutate `.bzl` and leave an untracked dirty file in the working tree.
    write_file(&root, "tools/defs.bzl", "VAL = \"v2\"\n");
    write_file(&root, "dirty.txt", "must-stay-untouched\n");

    let graph = load_workspace(&root, &builtin_rules()).unwrap();
    let changed = vec![PathBuf::from("tools/defs.bzl")];
    let (res, _) = affected_with_history(&root, &graph, &changed, "HEAD");

    assert!(!res.workspace_wide);
    assert_eq!(sorted_labels(&res), vec!["//app:app"]);
    assert_eq!(
        fs::read_to_string(root.join("dirty.txt")).unwrap(),
        "must-stay-untouched\n",
        "working tree must never be modified or checked out"
    );
    let triggered: Vec<_> = fs::read_dir(&sentinel_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        triggered.is_empty(),
        "no git hooks, filters, external diffs, or fsmonitor scripts may run: {triggered:?}"
    );
}

#[test]
fn soundness_oracle_catches_real_test_failure_missed_without_history() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    write_file(
        root,
        "macros/BUILD",
        "command_test(name = \"macro_self\", cmd = \"exit 0\")\n",
    );
    write_file(
        root,
        "macros/defs.bzl",
        "def check_rule(name):\n    command_test(name = name, cmd = \"exit 0\")\n",
    );
    write_file(
        root,
        "app/BUILD",
        "load(\"//macros:defs.bzl\", \"check_rule\")\ncheck_rule(name = \"app_test\")\n",
    );
    write_file(
        root,
        "other/BUILD",
        "command_test(name = \"other_test\", cmd = \"exit 0\")\n",
    );
    commit_all(root, "passing baseline");

    // Break `//app:app_test` by editing `macros/defs.bzl`.
    write_file(
        root,
        "macros/defs.bzl",
        "def check_rule(name):\n    command_test(name = name, cmd = \"exit 1\")\n",
    );
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let changed = changes::dirty(root).unwrap();

    // Without history, `affected_explained` selects only `//macros:macro_self` (which passes!).
    let (without_hist, _) = affected_explained(root, &graph, &changed);
    assert_eq!(sorted_labels(&without_hist), vec!["//macros:macro_self"]);

    // With history, `affected_with_history` selects `//app:app_test` too (and skips `//other:other_test`).
    let (with_hist, _) = affected_with_history(root, &graph, &changed, "HEAD");
    assert_eq!(
        sorted_labels(&with_hist),
        vec!["//app:app_test", "//macros:macro_self"]
    );

    // Execute `anneal test` on `//app:app_test` to confirm it genuinely fails.
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .args(["test", "//app:app_test", "--json"])
        .output()
        .expect("run anneal test");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn fast_path_and_multi_package_historical_measurement() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_repo(root);

    const N: usize = 60;
    for i in 0..N {
        let dep = if i > 0 {
            format!(", deps = [\"//pkg_{:02}:t\"]", i - 1)
        } else {
            String::new()
        };
        write_file(
            root,
            &format!("pkg_{i:02}/BUILD"),
            &format!("genrule(name = \"t\"{dep}, outs = [\"o\"], cmd = \"echo {i} > $(OUTS)\")\n"),
        );
        write_file(root, &format!("pkg_{i:02}/src.txt"), "v1\n");
    }
    commit_all(root, "60 packages");

    // 1. Source-only edit fast path (does NOT invoke git — proven with bogus revision).
    write_file(root, "pkg_59/src.txt", "v2\n");
    let graph = load_workspace(root, &builtin_rules()).unwrap();
    let t0 = Instant::now();
    let (fast, _) = affected_with_history(
        root,
        &graph,
        &[PathBuf::from("pkg_59/src.txt")],
        "no-git-call",
    );
    let fast_us = t0.elapsed().as_micros();
    assert!(!fast.workspace_wide);
    assert_eq!(sorted_labels(&fast), vec!["//pkg_59:t"]);

    // 2. Graph-mutating edit: remove `//pkg_58:t` and verify `//pkg_59:t` is caught via history.
    write_file(root, "pkg_58/BUILD", "# target removed\n");
    let graph2 = load_workspace(root, &builtin_rules()).unwrap();
    let t1 = Instant::now();
    let (hist, _) = affected_with_history(root, &graph2, &[PathBuf::from("pkg_58/BUILD")], "HEAD");
    let hist_ms = t1.elapsed().as_millis();
    assert!(!hist.workspace_wide);
    assert_eq!(sorted_labels(&hist), vec!["//pkg_59:t"]);
    eprintln!(
        "historical_impact 60-pkg benchmark: fast_path={fast_us}us, history_load={hist_ms}ms"
    );
}
