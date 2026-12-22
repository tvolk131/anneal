//! End-to-end tests for read-only `anneal plan` through the real CLI.

mod common;
use common::{offline_anneal as anneal, strings};

use common::write_file;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn ok(root: &Path, args: &[&str]) -> String {
    common::success(anneal(root, args), args)
}

fn ok_json(root: &Path, args: &[&str]) -> Value {
    let raw = ok(root, args);
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{raw}"))
}

fn git_ok(root: &Path, args: &[&str]) -> String {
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
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    git_ok(tmp.path(), &["init", "-q", "-b", "main"]);
    tmp
}

fn suggestion_argvs(report: &Value) -> Vec<Vec<String>> {
    report["suggestions"]
        .as_array()
        .expect("expected suggestions array")
        .iter()
        .map(|s| strings(&s["argv"]))
        .collect()
}

#[test]
fn no_changes_reports_empty_plan_for_dirty_base_and_since() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "lib/BUILD",
        "genrule(name = \"lib\", outs = [\"out.txt\"], cmd = \"true\")\n",
    );
    write_file(
        root,
        "app/BUILD",
        "cargo_workspace(name = \"app\", data = [\"//lib:lib\"])\n",
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    for (args, expected_mode) in [
        (&["plan", "--json"][..], "dirty"),
        (&["plan", "--base", "main", "--json"][..], "base"),
        (&["plan", "--since", "HEAD", "--json"][..], "since"),
    ] {
        let report = ok_json(root, args);
        assert_eq!(report["version"], 1);
        assert_eq!(report["ok"], true);
        assert_eq!(report["mode"], expected_mode);
        assert_eq!(report["workspace_wide"], false);
        assert!(strings(&report["changed_files"]).is_empty());
        assert!(strings(&report["unowned"]).is_empty());
        assert!(strings(&report["targets"]).is_empty());
        assert!(report["affected"].as_array().unwrap().is_empty());
        assert!(report["suggestions"].as_array().unwrap().is_empty());
    }

    let human = ok(root, &["plan"]);
    assert!(human.contains("no changes"), "{human}");
    assert!(!root.join(".anneal").exists());
}

#[test]
fn dirty_mode_reports_modified_and_untracked_changes_without_writing_workspace() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "proto/BUILD",
        "genrule(name = \"gen\", srcs = [\"api.proto\"], outs = [\"api.rs\"], cmd = \"true\")\n",
    );
    write_file(root, "proto/api.proto", "syntax = \"proto3\";\n");
    write_file(
        root,
        "api/BUILD",
        "cargo_workspace(name = \"api\", data = [\"//proto:gen\"])\n",
    );
    write_file(
        root,
        "smoke/BUILD",
        "command_test(name = \"smoke\", deps = [\"//api:api\"], cmd = \"true\")\n",
    );
    write_file(
        root,
        "other/BUILD",
        "genrule(name = \"other\", outs = [\"o\"], cmd = \"true\")\n",
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    // Unstaged modification in `proto/`.
    write_file(root, "proto/api.proto", "syntax = \"proto3\"; // edited\n");
    let before_status = git_ok(root, &["status", "--porcelain"]);

    let report = ok_json(root, &["plan", "--json"]);
    assert_eq!(report["version"], 1);
    assert_eq!(report["ok"], true);
    assert_eq!(report["mode"], "dirty");
    assert_eq!(report["base"], "working tree");
    assert_eq!(report["workspace_wide"], false);
    assert_eq!(strings(&report["changed_files"]), vec!["proto/api.proto"]);
    assert_eq!(
        strings(&report["targets"]),
        vec!["//api:api", "//proto:gen", "//smoke:smoke"]
    );

    // Add a brand-new untracked file in `other/`.
    write_file(root, "other/new.txt", "untracked\n");
    let with_untracked = ok_json(root, &["plan", "--json"]);
    assert_eq!(
        strings(&with_untracked["changed_files"]),
        vec!["other/new.txt", "proto/api.proto"]
    );
    assert_eq!(
        strings(&with_untracked["targets"]),
        vec!["//api:api", "//other:other", "//proto:gen", "//smoke:smoke"]
    );

    // Read-only: no `.anneal/` created and working tree untouched (aside from our test edit).
    assert!(!root.join(".anneal").exists());
    fs::remove_file(root.join("other/new.txt")).unwrap();
    assert_eq!(git_ok(root, &["status", "--porcelain"]), before_status);
}

#[test]
fn git_base_uses_merge_base_and_since_uses_literal_ref() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "lib/BUILD",
        "genrule(name = \"lib\", srcs = [\"lib.txt\"], outs = [\"l\"], cmd = \"true\")\n",
    );
    write_file(root, "lib/lib.txt", "v1\n");
    write_file(
        root,
        "app/BUILD",
        "cargo_workspace(name = \"app\", data = [\"//lib:lib\"])\n",
    );
    write_file(
        root,
        "unrelated/BUILD",
        "genrule(name = \"unrelated\", srcs = [\"u.txt\"], outs = [\"u\"], cmd = \"true\")\n",
    );
    write_file(root, "unrelated/u.txt", "v1\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    // Feature branch edits `lib/lib.txt`.
    git_ok(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "lib/lib.txt", "v2\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "feature change"]);

    // Main advances independently in `unrelated/u.txt`.
    git_ok(root, &["checkout", "-q", "main"]);
    write_file(root, "unrelated/u.txt", "upstream\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "main advances"]);

    // Back on feature: `--base main` diffs from merge-base and ignores main's unrelated commit.
    git_ok(root, &["checkout", "-q", "feature"]);
    let base_report = ok_json(root, &["plan", "--base", "main", "--json"]);
    assert_eq!(base_report["mode"], "base");
    assert!(
        base_report["base"]
            .as_str()
            .unwrap()
            .starts_with("main (merge-base "),
        "{base_report}"
    );
    assert_eq!(strings(&base_report["changed_files"]), vec!["lib/lib.txt"]);
    assert_eq!(
        strings(&base_report["targets"]),
        vec!["//app:app", "//lib:lib"]
    );

    // `--since main` diffs literally against `main` tip and includes `unrelated/u.txt`.
    let since_report = ok_json(root, &["plan", "--since", "main", "--json"]);
    assert_eq!(since_report["mode"], "since");
    assert_eq!(since_report["base"], "main");
    assert_eq!(
        strings(&since_report["changed_files"]),
        vec!["lib/lib.txt", "unrelated/u.txt"]
    );
    assert_eq!(
        strings(&since_report["targets"]),
        vec!["//app:app", "//lib:lib", "//unrelated:unrelated"]
    );

    // `--base` and `--since` conflict.
    let conflict = anneal(root, &["plan", "--base", "main", "--since", "HEAD"]);
    assert!(!conflict.status.success());
    assert!(!root.join(".anneal").exists());
}

#[test]
fn dependency_chains_and_prioritized_suggestions_follow_supported_rules_and_attrs() {
    let repo = init_repo();
    let root = repo.path();

    write_file(
        root,
        "assets/BUILD",
        "filegroup(name = \"files\", srcs = [\"data.txt\"])\n",
    );
    write_file(root, "assets/data.txt", "v1\n");
    write_file(
        root,
        "proto/BUILD",
        "genrule(name = \"gen\", deps = [\"//assets:files\"], outs = [\"api.rs\"], cmd = \"true\")\n",
    );
    write_file(
        root,
        "api/BUILD",
        r#"
cargo_workspace(name = "api", data = ["//proto:gen"])
alias(name = "api_alias", actual = "//api:api")
"#,
    );
    write_file(
        root,
        "web/BUILD",
        r#"
pnpm_workspace(
    name = "web",
    data = ["//proto:gen"],
    scripts = {
        "typecheck": {"kind": "build"},
        "unit": {"kind": "test"},
        "bundle": {"kind": "build", "output_dirs": ["dist"]},
    },
)
"#,
    );
    write_file(
        root,
        "web_test/BUILD",
        r#"
pnpm_workspace(
    name = "web_test",
    data = ["//proto:gen"],
    scripts = {"unit": {"kind": "test"}},
)
"#,
    );
    write_file(
        root,
        "py/BUILD",
        r#"
python_workspace(
    name = "py",
    srcs = ["app.py"],
    deps = ["//proto:gen"],
    test = ["-m", "unittest"],
)
"#,
    );
    write_file(
        root,
        "smoke/BUILD",
        "command_test(name = \"smoke\", deps = [\"//api:api\"], cmd = \"true\")\n",
    );
    write_file(
        root,
        "pkg/BUILD",
        "tar_pkg(name = \"bundle\", deps = [\"//api:api\"])\n",
    );

    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    git_ok(root, &["checkout", "-q", "-b", "work"]);
    write_file(root, "assets/data.txt", "v2\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "edit assets"]);

    let raw_first = ok(root, &["plan", "--base", "main", "--json"]);
    let raw_second = ok(root, &["plan", "--base", "main", "--json"]);
    assert_eq!(raw_first, raw_second, "JSON output must be deterministic");

    let report: Value = serde_json::from_str(&raw_first).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["ok"], true);
    assert_eq!(report["workspace_wide"], false);
    assert_eq!(
        strings(&report["targets"]),
        vec![
            "//api:api",
            "//api:api_alias",
            "//assets:files",
            "//pkg:bundle",
            "//proto:gen",
            "//py:py",
            "//smoke:smoke",
            "//web:web",
            "//web_test:web_test",
        ]
    );

    let find_affected = |label: &str| -> &Value {
        report["affected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == label)
            .unwrap_or_else(|| panic!("missing affected target {label}"))
    };

    let assets = find_affected("//assets:files");
    assert_eq!(assets["kind"], "filegroup");
    assert_eq!(assets["reason"], "direct");
    assert_eq!(strings(&assets["path"]), vec!["//assets:files"]);
    assert_eq!(strings(&assets["files"]), vec!["assets/data.txt"]);
    assert!(strings(&assets["supports"]).is_empty());

    let smoke = find_affected("//smoke:smoke");
    assert_eq!(smoke["kind"], "command_test");
    assert_eq!(smoke["reason"], "dependency");
    assert_eq!(
        strings(&smoke["path"]),
        vec![
            "//smoke:smoke",
            "//api:api",
            "//proto:gen",
            "//assets:files"
        ]
    );
    assert_eq!(strings(&smoke["files"]), vec!["assets/data.txt"]);
    assert_eq!(strings(&smoke["supports"]), vec!["test"]);

    assert_eq!(
        strings(&find_affected("//api:api")["supports"]),
        vec!["check", "test", "build"]
    );
    assert_eq!(
        strings(&find_affected("//web:web")["supports"]),
        vec!["check", "test", "build"]
    );
    assert_eq!(
        strings(&find_affected("//web_test:web_test")["supports"]),
        vec!["test"]
    );
    assert_eq!(
        strings(&find_affected("//py:py")["supports"]),
        vec!["check", "test"]
    );
    assert_eq!(
        strings(&find_affected("//proto:gen")["supports"]),
        vec!["build"]
    );
    assert_eq!(
        strings(&find_affected("//pkg:bundle")["supports"]),
        vec!["build"]
    );

    let suggestions = report["suggestions"].as_array().unwrap();
    let commands: Vec<&str> = suggestions
        .iter()
        .map(|s| s["command"].as_str().unwrap())
        .collect();
    let kinds: Vec<&str> = suggestions
        .iter()
        .map(|s| s["kind"].as_str().unwrap())
        .collect();

    // Priority ranks are 1..=N and phases are strictly ordered check -> test -> build.
    for (idx, s) in suggestions.iter().enumerate() {
        assert_eq!(s["priority"], (idx + 1) as u64);
    }
    let rank = |k: &str| match k {
        "check" => 0,
        "test" => 1,
        "build" => 2,
        other => panic!("unexpected command kind {other}"),
    };
    for pair in kinds.windows(2) {
        assert!(rank(pair[0]) <= rank(pair[1]), "out of order: {kinds:?}");
    }

    // Aggregate `--base` test command appears before per-target tests.
    let base_test_pos = commands
        .iter()
        .position(|c| *c == "anneal test --base main")
        .expect("expected `anneal test --base main` suggestion");
    let first_single_test_pos = suggestions
        .iter()
        .position(|s| s["kind"] == "test" && s.get("target").is_some())
        .unwrap();
    assert!(base_test_pos < first_single_test_pos);

    // Unsupported commands and duplicate alias commands are omitted.
    assert!(!commands.contains(&"anneal check //assets:files"));
    assert!(!commands.contains(&"anneal build //assets:files"));
    assert!(!commands.contains(&"anneal check //proto:gen"));
    assert!(!commands.contains(&"anneal test //proto:gen"));
    assert!(!commands.contains(&"anneal check //smoke:smoke"));
    assert!(!commands.contains(&"anneal build //smoke:smoke"));
    assert!(!commands.contains(&"anneal check //web_test:web_test"));
    assert!(!commands.contains(&"anneal build //web_test:web_test"));
    assert!(!commands.contains(&"anneal build //py:py"));
    assert!(!commands.contains(&"anneal check //api:api_alias"));
    assert!(!commands.contains(&"anneal test //api:api_alias"));
    assert!(!commands.contains(&"anneal build //api:api_alias"));

    // Build-only targets (`//proto:gen` nearer than `//pkg:bundle`) come before
    // build suggestions for targets already covered by check/test.
    let proto_build = commands
        .iter()
        .position(|c| *c == "anneal build //proto:gen")
        .unwrap();
    let pkg_build = commands
        .iter()
        .position(|c| *c == "anneal build //pkg:bundle")
        .unwrap();
    let api_build = commands
        .iter()
        .position(|c| *c == "anneal build //api:api")
        .unwrap();
    assert!(
        proto_build < pkg_build && pkg_build < api_build,
        "{commands:?}"
    );

    // Human output includes changes, dependency chain arrow, and prioritized commands.
    let human = ok(root, &["plan", "--base", "main"]);
    assert!(human.contains("assets/data.txt"), "{human}");
    assert!(
        human.contains("//smoke:smoke → //api:api → //proto:gen → //assets:files"),
        "{human}"
    );
    assert!(human.contains("anneal check //api:api"), "{human}");
    assert!(human.contains("anneal test --base main"), "{human}");
    assert!(human.contains("anneal build //proto:gen"), "{human}");
    assert!(!root.join(".anneal").exists());
}

#[test]
fn unowned_change_triggers_workspace_wide_fallback() {
    let repo = init_repo();
    let root = repo.path();

    // No root BUILD file, so root-level files are unowned.
    write_file(root, "flake.nix", "{ description = \"v1\"; }\n");
    write_file(root, "api/BUILD", "cargo_workspace(name = \"api\")\n");
    write_file(
        root,
        "py/BUILD",
        "python_workspace(name = \"py\", srcs = [\"app.py\"], wheel = \"py-0.1.0-py3-none-any.whl\")\n",
    );
    write_file(
        root,
        "smoke/BUILD",
        "command_test(name = \"smoke\", cmd = \"true\")\n",
    );
    write_file(
        root,
        "cfg/BUILD",
        "nickel_eval(name = \"cfg\", src = \"config.ncl\")\n",
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    write_file(root, "flake.nix", "{ description = \"v2\"; }\n");

    let report = ok_json(root, &["plan", "--json"]);
    assert_eq!(report["version"], 1);
    assert_eq!(report["ok"], true);
    assert_eq!(report["workspace_wide"], true);
    assert_eq!(strings(&report["unowned"]), vec!["flake.nix"]);
    assert_eq!(
        strings(&report["targets"]),
        vec!["//api:api", "//cfg:cfg", "//py:py", "//smoke:smoke"]
    );

    for row in report["affected"].as_array().unwrap() {
        assert_eq!(row["reason"], "workspace_wide");
        assert!(strings(&row["path"]).is_empty());
        assert_eq!(strings(&row["files"]), vec!["flake.nix"]);
    }

    let commands: Vec<&str> = report["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["command"].as_str().unwrap())
        .collect();
    assert!(commands.contains(&"anneal check //..."), "{commands:?}");
    assert!(commands.contains(&"anneal test //..."), "{commands:?}");
    assert!(commands.contains(&"anneal build //..."), "{commands:?}");
    assert!(commands.contains(&"anneal build //py:py"), "{commands:?}");
    assert!(!commands.contains(&"anneal test //py:py"), "{commands:?}");
    assert!(commands.contains(&"anneal build //cfg:cfg"), "{commands:?}");

    let human = ok(root, &["plan"]);
    assert!(human.contains("workspace-wide fallback"), "{human}");
    assert!(human.contains("flake.nix"), "{human}");
    assert!(!root.join(".anneal").exists());
}

#[test]
fn alias_only_change_suggests_commands_for_the_alias_target() {
    let repo = init_repo();
    let root = repo.path();

    write_file(root, "lib/BUILD", "cargo_workspace(name = \"rust\")\n");
    write_file(
        root,
        "entry/BUILD",
        "alias(name = \"default\", actual = \"//lib:rust\")\n",
    );
    write_file(root, "entry/note.txt", "v1\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    write_file(root, "entry/note.txt", "v2\n");

    let report = ok_json(root, &["plan", "--json"]);
    assert_eq!(strings(&report["targets"]), vec!["//entry:default"]);
    let row = &report["affected"][0];
    assert_eq!(row["kind"], "alias");
    assert_eq!(row["reason"], "direct");
    assert_eq!(strings(&row["supports"]), vec!["check", "test", "build"]);

    let commands: Vec<&str> = report["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["command"].as_str().unwrap())
        .collect();
    assert_eq!(
        commands,
        vec![
            "anneal check //entry:default",
            "anneal test //entry:default",
            "anneal build //entry:default",
        ]
    );
    assert!(!root.join(".anneal").exists());
}

#[test]
fn moved_file_plans_and_shards_both_packages_without_running_an_unrelated_failure() {
    let tmp = init_repo();
    let root = tmp.path();
    for package in ["before", "after", "unrelated"] {
        let code = i32::from(package == "unrelated");
        write_file(
            root,
            &format!("{package}/BUILD"),
            &format!(r#"command_test(name="verify", cmd="exit {code}")"#),
        );
    }
    write_file(root, "before/input", "tracked");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "base"]);
    git_ok(root, &["mv", "before/input", "after/new file"]);
    let plan = ok_json(root, &["plan", "--base", "HEAD", "--json"]);
    let mut expected = strings(&plan["targets"]);
    expected.sort();
    assert_eq!(expected, ["//after:verify", "//before:verify"]);
    let mut seen = Vec::new();
    for spec in ["1/2", "2/2"] {
        let report = ok_json(root, &["test", "--base", "HEAD", "--shard", spec, "--json"]);
        let actions = report["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 1, "{report}");
        assert_eq!(actions[0]["test_exit"], 0);
        seen.push(
            actions[0]["action"]
                .as_str()
                .unwrap()
                .strip_prefix("command_test ")
                .unwrap()
                .to_owned(),
        );
    }
    seen.sort();
    assert_eq!(seen, expected);
}

#[test]
fn cargo_workspace_dirty_member_lib_suggests_unit_selector_first() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "BUILD", "cargo_workspace(name = \"app\")\n");
    write_file(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/sim\"]\n",
    );
    write_file(
        root,
        "crates/core/Cargo.toml",
        "[package]\nname = \"world-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "crates/core/src/lib.rs", "pub fn core() {}\n");
    write_file(
        root,
        "crates/sim/Cargo.toml",
        "[package]\nname = \"world-sim\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root,
        "crates/sim/src/lib.rs",
        "pub fn step() -> i32 { 1 }\n",
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    write_file(
        root,
        "crates/sim/src/lib.rs",
        "pub fn step() -> i32 { 2 }\n",
    );
    let before_status = git_ok(root, &["status", "--porcelain"]);

    let report = ok_json(root, &["plan", "--json"]);
    assert_eq!(report["ok"], true);
    assert_eq!(report["workspace_wide"], false);
    assert_eq!(strings(&report["targets"]), vec!["//:app"]);

    let suggestions = report["suggestions"].as_array().unwrap();
    for (idx, s) in suggestions.iter().enumerate() {
        assert_eq!(s["priority"], (idx + 1) as u64);
    }
    assert_eq!(suggestions[0]["kind"], "test");
    assert_eq!(
        suggestion_argvs(&report),
        vec![
            vec!["anneal", "test", "//:app[test:unit:world-sim]"],
            vec!["anneal", "check", "//:app"],
            vec!["anneal", "test", "//:app"],
            vec!["anneal", "build", "//:app"],
        ]
    );

    let human = ok(root, &["plan"]);
    assert!(human.contains("//:app[test:unit:world-sim]"), "{human}");
    assert!(!root.join(".anneal").exists());
    assert_eq!(git_ok(root, &["status", "--porcelain"]), before_status);
}

#[test]
fn cargo_workspace_skips_unit_selector_for_ineligible_members() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "BUILD", "cargo_workspace(name = \"app\")\n");
    write_file(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/excluded\", \"crates/no_lib\", \"crates/no_test\"]\nexclude = [\"crates/excluded\"]\n",
    );
    let write_pkg = |dir: &str, name: &str, extra: &str| {
        write_file(
            root,
            &format!("{dir}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}"
            ),
        );
    };
    write_pkg("crates/core", "world-core", "");
    write_file(root, "crates/core/src/lib.rs", "pub fn core() {}\n");
    write_pkg("crates/excluded", "world-excluded", "");
    write_file(root, "crates/excluded/src/lib.rs", "pub fn excluded() {}\n");
    write_pkg("crates/unlisted", "world-unlisted", "");
    write_file(root, "crates/unlisted/src/lib.rs", "pub fn unlisted() {}\n");
    write_pkg("crates/no_lib", "world-no-lib", "");
    write_file(
        root,
        "crates/no_lib/src/main.rs",
        "mod helper;\nfn main() { helper::helper(); }\n",
    );
    write_file(root, "crates/no_lib/src/helper.rs", "pub fn helper() {}\n");
    write_pkg("crates/no_test", "world-no-test", "\n[lib]\ntest = false\n");
    write_file(root, "crates/no_test/src/lib.rs", "pub fn no_test() {}\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "initial"]);

    for (case, rel) in [
        ("excluded", "crates/excluded/src/lib.rs"),
        ("unlisted", "crates/unlisted/src/lib.rs"),
        ("missing_lib", "crates/no_lib/src/helper.rs"),
        ("lib_test_false", "crates/no_test/src/lib.rs"),
    ] {
        write_file(root, rel, "// edited\n");
        let report = ok_json(root, &["plan", "--json"]);
        assert_eq!(strings(&report["targets"]), vec!["//:app"], "{case}");
        let mut expected = vec![
            vec!["anneal", "check", "//:app"],
            vec!["anneal", "test", "//:app"],
            vec!["anneal", "build", "//:app"],
        ];
        if case == "missing_lib" {
            // helper.rs belongs to a binary-only package.
            expected.insert(
                0,
                vec![
                    "anneal",
                    "test",
                    "//:app[test:bin:world-no-lib:world-no-lib]",
                ],
            );
        }
        assert_eq!(suggestion_argvs(&report), expected, "{case}");
        git_ok(root, &["checkout", "--", rel]);
    }

    assert!(!root.join(".anneal").exists());
}

#[test]
fn native_cargo_plan_tracks_consumers_and_preserves_managed_scope() {
    let tmp = init_repo();
    let root = tmp.path();
    write_file(
        root,
        "api/Cargo.toml",
        "[workspace]\nmembers=['lib','consumer']\n",
    );
    write_file(
        root,
        "api/lib/Cargo.toml",
        "[package]\nname='lib'\nversion='1.0.0'\n",
    );
    write_file(root, "api/lib/src/lib.rs", "");
    write_file(
        root,
        "api/consumer/Cargo.toml",
        "[package]\nname='consumer'\nversion='1.0.0'\n[dependencies]\nlib={path='../lib'}\n",
    );
    write_file(root, "api/consumer/tests/invoice.rs", "");
    write_file(root, "api/Cargo.lock", "version = 4\n");
    write_file(
        root,
        "other/Cargo.toml",
        "[package]\nname='other'\nversion='1.0.0'\n",
    );
    write_file(root, "other/src/lib.rs", "");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);

    let clean = ok_json(root, &["plan", "--json"]);
    assert_eq!(clean["native"].as_array().unwrap().len(), 2);
    assert_eq!(
        clean["native"],
        ok_json(root, &["describe", "--json"])["native"]
    );
    assert_eq!(clean["targets"], serde_json::json!([]));
    let file = "api/lib/src/lib.rs";
    write_file(root, file, "// changed");
    let dirty = ok_json(root, &["plan", "--json"]);
    assert_eq!(dirty["native"].as_array().unwrap().len(), 1);
    let project = &dirty["native"][0];
    assert_eq!(project["cwd"], "api");
    assert_eq!(
        project["tests"][0]["command"],
        "(cd api && cargo test --locked -p lib --lib)"
    );
    assert_eq!(
        strings(&project["tests"][1]["argv"]),
        ["cargo", "test", "--locked", "-p", "consumer", "--test", "invoice"]
    );
    assert_eq!(
        project["tests"][2]["command"],
        "(cd api && cargo test --locked --workspace)"
    );
    assert_eq!(
        dirty["native"],
        ok_json(root, &["tests-for", file, "--json"])["native"]
    );
    assert!(ok(root, &["plan"]).contains("consumer --test invoice"));
    git_ok(root, &["commit", "-qam", "edit"]);
    for flag in ["--base", "--since"] {
        assert_eq!(
            dirty["native"],
            ok_json(root, &["plan", flag, "HEAD~1", "--json"])["native"]
        );
    }
    assert_eq!(
        project["managed"]["preview"],
        "anneal init --dry-run --only api"
    );
    assert!(ok(root, &["init", "--dry-run", "--only", "api"]).contains("api/BUILD"));
    assert!(!root.join("api/BUILD").exists());
    assert!(!root.join("anneal.toml").exists());
    assert!(!root.join(".anneal").exists());
    assert!(git_ok(root, &["status", "--porcelain"]).is_empty());

    ok(root, &["init", "--only", "api"]);
    assert!(root.join("api/BUILD").is_file());
    assert!(!root.join("other/BUILD").exists());
    let configured = ok_json(root, &["describe", "--json"]);
    assert_eq!(
        configured["targets"][0],
        project["managed"]["proposed_target"]
    );
    assert!(configured.get("native").is_none());
    assert!(ok_json(root, &["plan", "--json"]).get("native").is_none());
}

#[test]
fn native_read_only_queries_keep_registry_python_and_project_scripts_separate() {
    let tmp = init_repo();
    let root = tmp.path();
    write_file(
        root,
        "py/pyproject.toml",
        "[project]\nname='lib'\n[tool.pytest.ini_options]\n",
    );
    write_file(
        root,
        "py/uv.lock",
        "[[package]]\nname='pytest'\nsource={registry='https://pypi.org/simple'}\n",
    );
    write_file(root, "py/tests/test_parse.py", "");
    write_file(
        root,
        "web/package.json",
        r#"{"name":"www","packageManager":"pnpm@9.12.3","scripts":{"test":"vitest","test-unit":"vitest --project unit","pretest":"touch RAN"}}"#,
    );
    write_file(root, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    write_file(root, "web/packages/ui/view.spec.ts", "");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);
    write_file(root, "py/tests/test_parse.py", "# change");
    write_file(root, "web/packages/ui/view.spec.ts", "// change");
    let report = ok_json(root, &["plan", "--json"]);
    let py = &report["native"][0];
    assert_eq!(py["cwd"], "py");
    assert!(py["managed"].is_null());
    assert!(py["notes"][0].as_str().unwrap().contains("registry"));
    assert!(py["tests"][0]["command"]
        .as_str()
        .unwrap()
        .contains("tests/test_parse.py"));
    let js = &report["native"][1];
    assert_eq!(js["cwd"], "web");
    // The native runner can add one-shot flags. Managed execution invokes
    // the declared script verbatim and must decline both watch defaults.
    assert!(js["managed"].is_null(), "{js}");
    let command = js["tests"][0]["command"].as_str().unwrap();
    assert!(
        command.contains("pnpm") && command.contains("view.spec.ts"),
        "{command}"
    );
    // Once there is an explicit one-shot fallback, restore the managed proposal.
    let pkg = root.join("web/package.json");
    let scripts = fs::read_to_string(&pkg).unwrap();
    fs::write(
        pkg,
        scripts.replace("vitest --project", "vitest run --project"),
    )
    .unwrap();
    let updated = ok_json(root, &["plan", "--json"]);
    assert_eq!(
        updated["native"][1]["managed"]["proposed_target"], "//web:www",
        "{updated}"
    );
    assert!(!root.join("web/RAN").exists());
    assert!(!root.join("anneal.toml").exists());
    assert!(!root.join(".anneal").exists());
}

#[test]
fn selective_setup_never_follows_links_or_initializes_workspace_members() {
    let tmp = init_repo();
    let root = tmp.path();
    let outside = tempfile::tempdir().unwrap();
    write_file(
        outside.path(),
        "Cargo.toml",
        "[package]\nname='external'\nversion='1.0.0'",
    );
    std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
    write_file(root, "Cargo.toml", "[workspace]\nmembers=['member']");
    write_file(
        root,
        "member/Cargo.toml",
        "[package]\nname='inner'\nversion='1.0.0'",
    );
    write_file(root, "nested/anneal.toml", "");
    write_file(
        root,
        "nested/Cargo.toml",
        "[package]\nname='hidden'\nversion='1.0.0'",
    );
    for dir in ["outside", "member", "nested", "../", "/tmp", "missing"] {
        assert!(
            !anneal(root, &["init", "--only", dir]).status.success(),
            "{dir}"
        );
    }
    assert!(!root.join("anneal.toml").exists());
    assert!(!outside.path().join("BUILD").exists());
    assert_eq!(
        ok_json(root, &["describe", "--json"])["native"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    ok(root, &["init", "--only", "."]);
    assert!(root.join("BUILD").is_file());
    assert!(!root.join("member/BUILD").exists());
}

#[test]
fn filename_matches_are_hints_and_never_replace_the_broader_suite() {
    let tmp = init_repo();
    let root = tmp.path();
    write_file(
        root,
        "pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths=['tests']",
    );
    write_file(root, "src/lib/types.py", "");
    write_file(root, "tests/test_types.py", "");
    write_file(root, "tests/test_basic.py", "");
    write_file(
        root,
        "web/package.json",
        r#"{"scripts":{"test":"vitest"},"packageManager":"pnpm@9.12.3"}"#,
    );
    write_file(root, "web/packages/shared/package.json", "{}");
    write_file(root, "web/packages/shared/src/dom.ts", "");
    write_file(root, "web/packages/shared/__tests__/bool.spec.ts", "");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);
    write_file(root, "src/lib/types.py", "# edit");
    write_file(root, "web/packages/shared/src/dom.ts", "// edit");
    let plan = ok_json(root, &["plan", "--json"]);
    let python = &plan["native"][0]["tests"];
    assert_eq!(strings(&python[0]["argv"]), ["pytest"]);
    assert_eq!(
        strings(&python[1]["argv"]),
        ["pytest", "tests/test_types.py"]
    );
    let web = &plan["native"][1]["tests"];
    assert_eq!(strings(&web[0]["argv"]), ["pnpm", "run", "test", "--run"]);
    assert!(web[1]["command"]
        .as_str()
        .unwrap()
        .contains("packages/shared/__tests__"));
    assert!(ok(root, &["plan"]).contains("may miss"));
}

#[test]
fn pytest_contexts_map_distinct_lines_and_keep_edited_tests() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "app/pyproject.toml",
        "[tool.pytest.ini_options]\ntestpaths=['tests']",
    );
    for file in [
        "src/types.py",
        "tests/test_basic.py",
        "tests/test_types.py",
        "tests/test_other.py",
    ] {
        write_file(root, &format!("app/{file}"), "");
    }
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "baseline"]);
    write_file(
        root,
        "app/coverage.json",
        r#"{
        "files": {
            "src/types.py": {"contexts":{
                "1":["","tests/test_basic.py::test_date[\u00a3]|run","tests/test_basic.py::test_other|setup"],
                "2":["tests/test_basic.py::test_date|run","tests/test_other.py::TestAPI::test_date|run"],
                "3":[""]
            }},
            "src/other.py":{"contexts":{"1":["tests/test_types.py::test_id|run"]}}
        }
    }"#,
    );
    write_file(root, "app/src/types.py", "# edited");
    let query = |n| {
        ok_json(
            root,
            &["tests-for", "app/src/types.py", "--line", n, "--json"],
        )
    };
    let one = query("1");
    let p = &one["native"][0];
    assert_eq!(p["coverage"]["line"], 1);
    assert_eq!(
        p["coverage"]["matches"],
        serde_json::json!([{"source":"src/types.py","test":"tests/test_basic.py","lines":1}])
    );
    assert_eq!(
        strings(&p["tests"][0]["argv"]),
        ["pytest", "tests/test_basic.py"]
    );
    assert_eq!(
        p["tests"][0]["command"],
        "(cd app && pytest tests/test_basic.py)"
    );
    assert_eq!(strings(&p["tests"][1]["argv"]), ["pytest"]);
    assert!(query("3")["native"][0]["coverage"].is_null());
    assert!(
        !anneal(root, &["tests-for", "app/src/types.py", "--line", "0"])
            .status
            .success()
    );
    let plan = ok_json(root, &["plan", "--json"]);
    let p = &plan["native"][0];
    assert_eq!(p["coverage"]["matches"][0]["lines"], 2);
    assert_eq!(
        strings(&p["tests"][0]["argv"]),
        ["pytest", "tests/test_basic.py", "tests/test_other.py"]
    );
    write_file(root, "app/tests/test_types.py", "# edit");
    let plan = ok_json(root, &["plan", "--since", "HEAD", "--json"]);
    assert_eq!(
        strings(&plan["native"][0]["tests"][0]["argv"]),
        [
            "pytest",
            "tests/test_basic.py",
            "tests/test_other.py",
            "tests/test_types.py"
        ]
    );
    assert!(ok(root, &["tests-for", "app/src/types.py", "--line", "1"])
        .contains("src/types.py:1  →  tests/test_basic.py  (1 line hit)"));
    assert!(!root.join(".anneal").exists());
    assert!(!root.join("app/.anneal").exists());
}

#[test]
fn lcov_links_consumers_across_packages_only_on_positive_hits() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "package.json",
        r#"{"scripts":{"test":"vitest","pretest":"touch RAN"}}"#,
    );
    let source = "packages/shared/src/types.ts";
    let test = "packages/render/__tests__/attrs.spec.ts";
    write_file(root, source, "");
    write_file(root, test, "");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "base"]);
    write_file(root, source, "// edited");
    let record = format!("TN:{test}\nSF:{source}\nDA:1,0\nDA:2,5,checksum\nend_of_record\n");
    write_file(
        root,
        "coverage/lcov.info",
        &format!("{record}{record}TN:\nSF:{source}\nDA:1,2\nend_of_record\n"),
    );
    let plan = ok_json(root, &["plan", "--base", "HEAD", "--json"]);
    let p = &plan["native"][0];
    assert_eq!(
        p["coverage"]["matches"],
        serde_json::json!([{"source":source,"test":test,"lines":1}])
    );
    assert_eq!(
        strings(&p["tests"][0]["argv"]),
        ["npm", "run", "test", "--", "--run", test]
    );
    assert_eq!(
        strings(&p["tests"][1]["argv"]),
        ["npm", "run", "test", "--", "--run"]
    );
    let missed = ok_json(root, &["tests-for", source, "--line", "1", "--json"]);
    assert!(missed["native"][0]["coverage"].is_null());
    assert!(ok(root, &["tests-for", source, "--line", "1"]).contains("No usable per-test coverage"));
    write_file(root, "unmapped.ts", "// new");
    let partial = ok_json(root, &["plan", "--json"]);
    assert_eq!(
        strings(&partial["native"][0]["tests"][0]["argv"]),
        ["npm", "run", "test", "--", "--run"]
    );
    assert_eq!(partial["native"][0]["coverage"], p["coverage"]);
    for bad in [
        record.replace("end_of_record", ""),
        record.replace(test, "../outside.test.ts"),
        record.replace(test, "gone.test.ts"),
        record.replace(test, "--watch.spec.ts"),
    ] {
        write_file(root, "coverage/lcov.info", &bad);
        assert!(ok_json(root, &["tests-for", source, "--json"])["native"][0]["coverage"].is_null());
    }
    assert!(!root.join("RAN").exists());
    assert!(!root.join(".anneal").exists());
}

#[test]
fn native_coverage_falls_back_on_bad_or_excessive_data_and_ignores_links() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "pyproject.toml", "[tool.pytest.ini_options]");
    write_file(root, "src/module.py", "");
    let report = |n| {
        let names: Vec<_> = (0..n)
            .map(|i| {
                let file = format!("tests/test_{i}.py");
                write_file(root, &file, "");
                format!("{file}::test|run")
            })
            .collect();
        serde_json::json!({"files":{"src/module.py":{"contexts":{"1":names}}}}).to_string()
    };
    let query = || ok_json(root, &["tests-for", "src/module.py", "--json"])["native"][0].clone();
    write_file(root, "coverage.json", &report(5));
    assert_eq!(strings(&query()["tests"][0]["argv"]), ["pytest"]);
    assert_eq!(query()["coverage"]["matches"].as_array().unwrap().len(), 5);
    for data in [
        report(65),
        report(1).replace("tests/", "../tests/"),
        "{".into(),
        r#"{"files":{"src/module.py":{"executed_lines":[1]}}}"#.into(),
    ] {
        write_file(root, "coverage.json", &data);
        assert!(query()["coverage"].is_null());
    }
    let path = root.join("coverage.json");
    fs::File::create(&path)
        .unwrap()
        .set_len((64 << 20) + 1)
        .unwrap();
    assert!(query()["coverage"].is_null());
    fs::remove_file(&path).unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_file(outside.path(), "coverage.json", &report(1));
    std::os::unix::fs::symlink(outside.path().join("coverage.json"), &path).unwrap();
    assert!(query()["coverage"].is_null());
    fs::remove_file(&path).unwrap();
    write_file(root, "coverage.json", &report(1));
    fs::remove_file(root.join("tests/test_0.py")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("coverage.json"),
        root.join("tests/test_0.py"),
    )
    .unwrap();
    assert!(query()["coverage"].is_null());
    write_file(
        root,
        "BUILD",
        "genrule(name='t', outs=['x'], cmd='touch x')",
    );
    assert!(ok_json(root, &["tests-for", "src/module.py", "--json"])
        .get("native")
        .is_none());
    assert!(
        !anneal(root, &["tests-for", "src/module.py", "--line", "1"])
            .status
            .success()
    );
}

#[test]
fn partial_adoption_plan_surfaces_fastapi_native_commands_by_scope() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "backend/pyproject.toml",
        "[project]\nname = \"app\"\n[dependency-groups]\ndev = [\"pytest>=8.0\"]\n",
    );
    write_file(
        root,
        "backend/uv.lock",
        "[[package]]\nname = \"fastapi\"\nsource = { registry = \"https://pypi.org/simple\" }\n",
    );
    write_file(root, "backend/app/models.py", "class Item: pass\n");
    write_file(root, "backend/tests/test_models.py", "def test_m(): pass\n");
    write_file(
        root,
        "backend/BUILD",
        r#"genrule(name="schema", srcs=["app/models.py"], outs=["schema.json"], cmd="echo '{}' > $(OUTS)")
command_test(name="schema_check", deps=["//backend:schema"], cmd="true")
"#,
    );
    write_file(
        root,
        "frontend/package.json",
        r#"{"name":"frontend","scripts":{"dev":"vite","build":"tsc -b && vite build","prebuild":"touch RAN"}}"#,
    );
    write_file(root, "frontend/package-lock.json", "{}");
    write_file(root, "frontend/src/App.tsx", "export const App = 1;\n");
    write_file(
        root,
        "frontend/BUILD",
        r#"command_test(name="client_check", srcs=["src/App.tsx"], deps=["//backend:schema"], cmd="true")
"#,
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);

    // Clean tree plan shows full-scope uncovered native projects.
    let clean = ok_json(root, &["plan", "--json"]);
    let clean_native = clean["native"].as_array().unwrap();
    assert_eq!(clean_native.len(), 2, "{clean}");
    assert_eq!(clean_native[0]["scope"], "full");
    assert_eq!(clean_native[0]["manifest"], "backend/pyproject.toml");
    assert_eq!(clean_native[1]["manifest"], "frontend/package.json");
    assert_eq!(
        clean_native[1]["tests"][0]["command"],
        "(cd frontend && npm run build)"
    );

    // Editing only frontend surfaces only frontend's native command alongside managed plan.
    write_file(root, "frontend/src/App.tsx", "export const App = 2;\n");
    let fe_plan = ok_json(root, &["plan", "--json"]);
    assert_eq!(
        strings(&fe_plan["targets"]),
        vec!["//frontend:client_check"]
    );
    let fe_native = fe_plan["native"].as_array().unwrap();
    assert_eq!(fe_native.len(), 1, "{fe_plan}");
    assert_eq!(fe_native[0]["manifest"], "frontend/package.json");
    assert_eq!(fe_native[0]["scope"], "affected");
    let fe_human = ok(root, &["plan"]);
    assert!(
        fe_human.contains("anneal test //frontend:client_check"),
        "{fe_human}"
    );
    assert!(
        fe_human.contains("(cd frontend && npm run build)"),
        "{fe_human}"
    );
    assert!(
        fe_human.contains("unless covered by custom checks"),
        "{fe_human}"
    );
    git_ok(root, &["checkout", "--", "frontend/src/App.tsx"]);

    // Editing backend affects //frontend:client_check transitively, so both appear.
    write_file(root, "backend/app/models.py", "class Item: x = 1\n");
    let be_plan = ok_json(root, &["plan", "--json"]);
    let be_native = be_plan["native"].as_array().unwrap();
    assert_eq!(be_native.len(), 2, "{be_plan}");
    assert_eq!(be_native[0]["manifest"], "backend/pyproject.toml");
    assert_eq!(
        be_native[0]["tests"][0]["command"],
        "(cd backend && pytest)"
    );
    assert_eq!(
        be_native[0]["tests"][1]["command"],
        "(cd backend && pytest tests/test_models.py)"
    );
    assert_eq!(be_native[1]["manifest"], "frontend/package.json");

    assert!(!root.join("frontend/RAN").exists());
    assert!(!root.join(".anneal").exists());
}

#[test]
fn managed_workspace_coverage_suppresses_duplicate_native_commands_in_plan() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "rust/BUILD", "cargo_workspace(name = \"rust\")\n");
    write_file(
        root,
        "rust/Cargo.toml",
        "[package]\nname = \"rust\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(root, "rust/src/lib.rs", "pub fn ok() {}\n");

    write_file(
        root,
        "py/BUILD",
        "python_workspace(name = \"py\", srcs = [\"app.py\"], test = [\"pytest\"])\n",
    );
    write_file(
        root,
        "py/pyproject.toml",
        "[project]\nname = \"py\"\n[tool.pytest.ini_options]\n",
    );
    write_file(root, "py/app.py", "x = 1\n");

    write_file(
        root,
        "web/BUILD",
        "pnpm_workspace(name = \"web\", scripts = {\"test\": {\"kind\": \"test\"}, \"typecheck\": {\"kind\": \"build\"}, \"build\": {\"kind\": \"build\", \"output_dirs\": [\"dist\"]}})\n",
    );
    write_file(
        root,
        "web/package.json",
        r#"{"name":"web","packageManager":"pnpm@9.12.3","scripts":{"test":"vitest","typecheck":"tsc --noEmit","build":"vite build"}}"#,
    );
    write_file(root, "web/pnpm-lock.yaml", "lockfileVersion: '9.0'\n");
    write_file(root, "web/src/index.ts", "export const a = 1;\n");

    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);

    // All three workspaces have genuine managed test coverage -> stay quiet.
    assert!(ok_json(root, &["plan", "--json"]).get("native").is_none());
    assert!(!ok(root, &["plan"]).contains("Native project commands"));

    write_file(root, "rust/src/lib.rs", "pub fn ok() { let _ = 1; }\n");
    write_file(root, "py/app.py", "x = 2\n");
    write_file(root, "web/src/index.ts", "export const a = 2;\n");
    assert!(ok_json(root, &["plan", "--json"]).get("native").is_none());

    // A managed test does not cover a separate typecheck script.
    write_file(
        root,
        "web/BUILD",
        r#"pnpm_workspace(name="web", scripts={"test": {"kind":"test"}})"#,
    );
    let plan = ok_json(root, &["plan", "--json"]);
    assert_eq!(
        plan["native"][0]["tests"][0]["command"],
        "(cd web && pnpm run typecheck)"
    );

    // Dropping managed test coverage from py and web surfaces only uncovered commands.
    write_file(
        root,
        "py/BUILD",
        "python_workspace(name = \"py\", srcs = [\"app.py\"], wheel = \"py-0.1.0-py3-none-any.whl\")\n",
    );
    write_file(
        root,
        "web/BUILD",
        "pnpm_workspace(name = \"web\", scripts = {\"typecheck\": {\"kind\": \"build\"}})\n",
    );
    let partial = ok_json(root, &["plan", "--json"]);
    let native = partial["native"].as_array().unwrap();
    assert_eq!(native.len(), 2, "{partial}");
    assert_eq!(native[0]["manifest"], "py/pyproject.toml");
    assert_eq!(native[0]["tests"][0]["command"], "(cd py && pytest)");
    assert_eq!(native[1]["manifest"], "web/package.json");
    let web_cmds: Vec<&str> = native[1]["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["command"].as_str().unwrap())
        .collect();
    assert!(web_cmds.iter().any(|c| c.contains("pnpm run test")));
    assert!(!web_cmds.iter().any(|c| c.contains("typecheck")));
    assert!(!root.join(".anneal").exists());
}

#[test]
fn setuptools_nested_tests_are_visible_beside_custom_checks() {
    let repo = init_repo();
    let root = repo.path();
    write_file(
        root,
        "python/widgets/BUILD.anneal",
        r#"command_test(name = "drift", cmd = "true")"#,
    );
    write_file(
        root,
        "python/widgets/pyproject.toml",
        "[build-system]\nbuild-backend='setuptools.build_meta'\n",
    );
    write_file(
        root,
        "python/widgets/setup.cfg",
        "[options.extras_require]\ntest =\n  pytest-cov\n  pytest>=3.6.0\n",
    );
    write_file(
        root,
        "python/widgets/widgets/tests/test_widget.py",
        "def test_peer(): pass\n",
    );
    write_file(
        root,
        "python/widgets/widgets/widget.py",
        "VERSION = '2.1'\n",
    );
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "initial"]);
    write_file(
        root,
        "python/widgets/widgets/widget.py",
        "VERSION = '2.2'\n",
    );
    let plan = ok_json(root, &["plan", "--json"]);
    assert_eq!(plan["targets"][0], "//python/widgets:drift");
    let tests = &plan["native"][0]["tests"];
    assert_eq!(tests[0]["command"], "(cd python/widgets && pytest)");
    assert_eq!(
        tests[1]["command"],
        "(cd python/widgets && pytest widgets/tests/test_widget.py)"
    );
    write_file(
        root,
        "python/widgets/setup.cfg",
        "[options.extras_require]\ntest = pytest-cov\n",
    );
    assert!(ok_json(root, &["plan", "--json"]).get("native").is_none());
}

#[test]
fn unavailable_historical_graph_is_explained_consistently_across_commands() {
    let repo = init_repo();
    let root = repo.path();
    write_file(root, "a/BUILD", "old_unavailable_rule(name='a')\n");
    write_file(root, "b/BUILD", "command_test(name='b', cmd='true')\n");
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-qm", "previous build rules"]);
    write_file(root, "a/BUILD", "command_test(name='a', cmd='true')\n");
    let affected = ok_json(root, &["affected", "--since", "HEAD", "--format", "json"]);
    let plan = ok_json(root, &["plan", "--base", "HEAD", "--json"]);
    let why = ok(root, &["why", "//b:b", "--since", "HEAD"]);
    assert!(why.contains("workspace-wide"), "{why}");
    assert!(!root.join(".anneal").exists());
    let verified = ok_json(root, &["verify", "--explain", "--json"]);
    for scope in [&affected, &plan, &verified["scope"]] {
        assert_eq!(scope["workspace_wide"], true, "{scope}");
        assert!(scope["fallback_reason"].is_string(), "{scope}");
        assert_eq!(strings(&scope["targets"]), ["//a:a", "//b:b"], "{scope}");
    }
}
