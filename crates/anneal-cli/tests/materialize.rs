//! Subprocess-level CLI tests for `anneal materialize` (apply, `--check`,
//! `list`, `clean`, refusal safety, consumer-subgraph selection, tree outputs,
//! and alias rejection).

mod common;

use common::anneal;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn workspace(build: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let pkg = tmp.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("BUILD"), build).unwrap();
    tmp
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Anneal Test")
        .env("GIT_AUTHOR_EMAIL", "test@anneal.local")
        .env("GIT_COMMITTER_NAME", "Anneal Test")
        .env("GIT_COMMITTER_EMAIL", "test@anneal.local")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn materialize_writes_checks_lists_and_cleans_without_running_consumer() {
    // The consumer fails intentionally if executed: `anneal materialize //pkg:consumer`
    // must only execute the producer subgraph needed to materialize its routed inputs.
    let ws = workspace(
        r#"
genrule(
    name = "producer",
    outs = ["generated.txt"],
    cmd = "printf 'hello-from-producer\n' > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "consumer",
    deps = ["//pkg:producer"],
    outs = ["consumer.out"],
    cmd = "echo consumer-must-not-run >&2; exit 42",
)
"#,
    );

    let dest = ws.path().join("pkg/generated.txt");

    // Apply: runs only producer, writes generated.txt read-only.
    let out = anneal(ws.path(), &["materialize", "//pkg:consumer"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("wrote"), "stdout:\n{stdout}");
    assert!(
        !stdout.contains("consumer"),
        "consumer action must not run during materialize:\n{stdout}"
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "hello-from-producer\n");
    let mode = fs::metadata(&dest).unwrap().permissions().mode();
    assert_eq!(mode & 0o222, 0, "materialized file should be read-only");
    let mtime_before = fs::metadata(&dest).unwrap().modified().unwrap();

    // --check reports fresh and exits 0.
    let check = anneal(ws.path(), &["materialize", "//pkg:consumer", "--check"]);
    assert!(check.status.success());
    assert!(String::from_utf8_lossy(&check.stdout).contains("fresh"));

    // list reports intact.
    let list = anneal(ws.path(), &["materialize", "--list"]);
    assert!(list.status.success());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("intact"), "list:\n{list_out}");
    assert!(list_out.contains("pkg/generated.txt"), "list:\n{list_out}");

    // Re-applying is idempotent (`unchanged`) and preserves mtime.
    let again = anneal(ws.path(), &["materialize", "//pkg:consumer"]);
    assert!(again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("unchanged"),
        "stdout:\n{}",
        String::from_utf8_lossy(&again.stdout)
    );
    assert_eq!(
        fs::metadata(&dest).unwrap().modified().unwrap(),
        mtime_before,
        "idempotent re-apply must not bump mtime"
    );

    // Clean removes the materialized file and empties the manifest.
    let clean = anneal(ws.path(), &["materialize", "--clean", "//pkg:consumer"]);
    assert!(clean.status.success());
    assert!(String::from_utf8_lossy(&clean.stdout).contains("removed"));
    assert!(!dest.exists());

    let list_after = anneal(ws.path(), &["materialize", "--list"]);
    assert!(list_after.status.success());
    assert!(String::from_utf8_lossy(&list_after.stdout).contains("nothing materialized"));
}

#[test]
fn materialize_refuses_untracked_preexisting_file_and_user_edits_until_forced() {
    let ws = workspace(
        r#"
genrule(
    name = "producer",
    outs = ["gen.txt"],
    cmd = "printf 'v1\n' > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "consumer",
    deps = ["//pkg:producer"],
    outs = ["out.txt"],
    cmd = "cat gen.txt > $(OUTS)",
)
"#,
    );

    let dest = ws.path().join("pkg/gen.txt");
    fs::write(&dest, "hand-written\n").unwrap();

    // Pre-existing file not in manifest: refused without --force.
    let refused = anneal(ws.path(), &["materialize", "//pkg:consumer"]);
    assert!(!refused.status.success(), "must refuse pre-existing file");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("refused"),
        "stderr:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "hand-written\n");

    // --force overwrites it and records it in the manifest.
    let forced = anneal(ws.path(), &["materialize", "//pkg:consumer", "--force"]);
    assert!(
        forced.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "v1\n");

    // Simulate user editing the materialized file.
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&dest, "user-edited\n").unwrap();

    // --check reports STALE (non-zero), list reports EDITED.
    let check = anneal(ws.path(), &["materialize", "//pkg:consumer", "--check"]);
    assert!(!check.status.success());
    assert!(String::from_utf8_lossy(&check.stdout).contains("STALE"));

    let list = anneal(ws.path(), &["materialize", "--list"]);
    assert!(String::from_utf8_lossy(&list.stdout).contains("EDITED"));

    // Clean refuses to delete an edited file without --force.
    let clean_refused = anneal(ws.path(), &["materialize", "--clean"]);
    assert!(!clean_refused.status.success());
    assert!(String::from_utf8_lossy(&clean_refused.stderr).contains("kept"));
    assert!(dest.exists());

    // Clean with --force removes it.
    let clean_forced = anneal(ws.path(), &["materialize", "--clean", "--force"]);
    assert!(clean_forced.status.success());
    assert!(!dest.exists());
}

#[test]
fn materialize_refuses_git_tracked_destination_unless_forced() {
    let ws = workspace(
        r#"
genrule(
    name = "producer",
    outs = ["tracked.txt"],
    cmd = "printf 'generated\n' > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "consumer",
    deps = ["//pkg:producer"],
    outs = ["out.txt"],
    cmd = "cat tracked.txt > $(OUTS)",
)
"#,
    );

    let dest = ws.path().join("pkg/tracked.txt");
    fs::write(&dest, "committed-source\n").unwrap();

    git(ws.path(), &["init"]);
    git(ws.path(), &["add", "pkg/BUILD", "pkg/tracked.txt"]);
    git(ws.path(), &["commit", "-m", "initial"]);

    // Must refuse because destination is git-tracked.
    let refused = anneal(ws.path(), &["materialize", "//pkg:consumer"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("tracked in git"),
        "stderr:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "committed-source\n");

    // --force overrides the git-tracked refusal.
    let forced = anneal(ws.path(), &["materialize", "//pkg:consumer", "--force"]);
    assert!(
        forced.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), "generated\n");
}

#[test]
fn materialize_checks_the_index_before_replacing_or_cleaning_orphans() {
    let build = |name: &str| {
        format!(
            r#"
genrule(name = "producer", outs = ["{name}"], cmd = "echo gen > {name}")
genrule(name = "consumer", deps = ["//pkg:producer"], outs = ["unused"], cmd = "exit 1")
"#
        )
    };
    let ws = workspace(&build("old.txt"));
    let root = ws.path();
    let apply = &["materialize", "//pkg:consumer"];
    let clean = &["materialize", "--clean"];
    git(root, &["init"]);
    assert!(anneal(root, apply).status.success());
    fs::write(root.join("pkg/BUILD"), build("new.txt")).unwrap();
    let old = root.join("pkg/old.txt");
    let new = root.join("pkg/new.txt");
    let expect_refusal = |message: &str| {
        for args in [apply, clean] {
            let out = anneal(root, args);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && stderr.contains(message),
                "{args:?}: {stderr}"
            );
            assert_eq!(fs::read_to_string(&old).unwrap(), "gen\n");
            assert!(!new.exists());
        }
    };

    let index = root.join(".git/index");
    fs::write(&index, "corrupt").unwrap();
    expect_refusal("git ls-files");
    fs::remove_file(index).unwrap();
    git(root, &["add", "-f", "pkg/old.txt"]);
    expect_refusal("tracked in git");
    git(root, &["rm", "--cached", "pkg/old.txt"]);
    assert!(anneal(root, apply).status.success());
    assert!(!old.exists());
    assert_eq!(fs::read_to_string(new).unwrap(), "gen\n");
}

#[test]
fn materialize_rejects_alias_targets_with_actionable_hint() {
    let ws = workspace(
        r#"
genrule(
    name = "producer",
    outs = ["gen.txt"],
    cmd = "printf 'hi\n' > $(OUTS)",
    deterministic = True,
)

genrule(
    name = "consumer",
    deps = ["//pkg:producer"],
    outs = ["out.txt"],
    cmd = "cat gen.txt > $(OUTS)",
)

alias(
    name = "consumer_alias",
    actual = "//pkg:consumer",
)
"#,
    );

    let out = anneal(ws.path(), &["materialize", "//pkg:consumer_alias"]);
    assert!(!out.status.success(), "alias must be explicitly rejected");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is an alias") && stderr.contains("//pkg:consumer"),
        "expected actionable alias message, got stderr:\n{stderr}"
    );
}

#[test]
fn materialize_expands_and_cleans_tree_artifacts() {
    let ws = workspace(
        r#"
genrule(
    name = "producer",
    out_dirs = ["dist"],
    cmd = "mkdir -p dist/sub && printf 'a' > dist/a.txt && printf 'b' > dist/sub/b.txt",
    deterministic = True,
)

genrule(
    name = "consumer",
    deps = ["//pkg:producer"],
    outs = ["out.txt"],
    cmd = "cat dist/a.txt dist/sub/b.txt > $(OUTS)",
)
"#,
    );

    let out = anneal(ws.path(), &["materialize", "//pkg:consumer"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("pkg/dist/a.txt")).unwrap(),
        "a"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("pkg/dist/sub/b.txt")).unwrap(),
        "b"
    );

    let clean = anneal(ws.path(), &["materialize", "--clean", "//pkg:consumer"]);
    assert!(clean.status.success());
    assert!(!ws.path().join("pkg/dist/a.txt").exists());
    assert!(!ws.path().join("pkg/dist/sub/b.txt").exists());
}

fn tracked_copies() -> tempfile::TempDir {
    let ws = workspace(
        r#"
genrule(name = "py", srcs = ["version"], outs = ["x.py"], cmd = "cat version > x.py")
genrule(name = "ts", srcs = ["version"], outs = ["x.ts"], cmd = "cat version > x.ts")
genrule(name = "copies", deps = {"//pkg:py": "out/a.py", "//pkg:ts": "out/b.ts"},
        outs = ["result"], cmd = "exit 42")
"#,
    );
    let root = ws.path();
    fs::create_dir(root.join("pkg/out")).unwrap();
    for file in ["pkg/out/a.py", "pkg/out/b.ts"] {
        fs::write(root.join(file), "old").unwrap();
    }
    fs::write(root.join("pkg/version"), "new").unwrap();
    fs::write(
        root.join("anneal.toml"),
        r#"
[[materialize]]
target = "//pkg:copies"
tracked = ["pkg/out/a.py", "pkg/out/b.ts"]
"#,
    )
    .unwrap();
    git(root, &["init"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);
    ws
}

#[test]
fn refresh_tracked_copies_leaves_them_writable_visible_and_outside_cleanup() {
    let ws = tracked_copies();
    let root = ws.path();
    let check = &["materialize", "--check"];
    let refresh = &["materialize", "--refresh"];
    let a = root.join("pkg/out/a.py");
    let b = root.join("pkg/out/b.ts");
    let mode = fs::metadata(&a).unwrap().permissions().mode();
    assert_eq!(anneal(root, check).status.code(), Some(1));
    assert_eq!(fs::read_to_string(&a).unwrap(), "old");
    assert!(!anneal(root, &["materialize", "//pkg:copies"])
        .status
        .success());
    let out = anneal(root, refresh);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&a).unwrap(), "new");
    assert_eq!(fs::read_to_string(&b).unwrap(), "new");
    assert_eq!(fs::metadata(&a).unwrap().permissions().mode(), mode);
    let mtime = fs::metadata(&a).unwrap().modified().unwrap();
    assert!(anneal(root, check).status.success());
    assert!(anneal(root, refresh).status.success());
    assert_eq!(fs::metadata(&a).unwrap().modified().unwrap(), mtime);
    assert!(anneal(root, &["materialize", "--clean"]).status.success());
    assert!(a.exists() && b.exists());
    git(root, &["diff", "--cached", "--exit-code"]);
    fs::write(root.join("pkg/version"), "next").unwrap();
    assert!(!anneal(root, refresh).status.success());
    assert_eq!(fs::read_to_string(&a).unwrap(), "new");
}

#[test]
fn refresh_checks_every_destination_before_publishing_any() {
    let ws = tracked_copies();
    let root = ws.path();
    let b = root.join("pkg/out/b.ts");
    let refuse = || {
        let out = anneal(root, &["materialize", "--refresh", "//pkg:copies"]);
        assert!(!out.status.success(), "{out:?}");
        assert_eq!(
            fs::read_to_string(root.join("pkg/out/a.py")).unwrap(),
            "old"
        );
    };
    fs::write(&b, "local").unwrap();
    refuse();
    git(
        root,
        &["update-index", "--assume-unchanged", "pkg/out/b.ts"],
    );
    refuse();
    git(
        root,
        &["update-index", "--no-assume-unchanged", "pkg/out/b.ts"],
    );
    git(root, &["add", "pkg/out/b.ts"]);
    fs::write(&b, "old").unwrap();
    refuse();
    git(root, &["reset", "--", "pkg/out/b.ts"]);
    fs::remove_file(&b).unwrap();
    refuse();
    std::os::unix::fs::symlink("a.py", &b).unwrap();
    refuse();
    fs::remove_file(&b).unwrap();
    fs::write(&b, "old").unwrap();
    for list in [
        r#""pkg/out/a.py""#,
        r#""pkg/out/a.py","pkg/out/a.py""#,
        r#""../escape""#,
    ] {
        fs::write(
            root.join("anneal.toml"),
            format!("[[materialize]]\ntarget = \"//pkg:copies\"\ntracked = [{list}]\n"),
        )
        .unwrap();
        refuse();
    }
    assert!(!anneal(root, &["materialize", "--refresh", "//pkg:py"])
        .status
        .success());
    assert!(!anneal(root, &["materialize", "--refresh", "--force"])
        .status
        .success());
}

#[test]
fn configured_bootstrap_checks_and_prepares_all_native_consumers() {
    let ws = workspace(
        r#"
genrule(name = "py", outs = ["app.py"], cmd = "echo pass > app.py")
genrule(name = "ts", outs = ["app.ts"], cmd = "echo ok > app.ts")
genrule(name = "api", deps = ["//pkg:py"], outs = ["unused"], cmd = "exit 1")
genrule(name = "web", deps = ["//pkg:ts"], outs = ["unused2"], cmd = "exit 1")
"#,
    );
    let root = ws.path();
    fs::write(
        root.join("anneal.toml"),
        r#"
[[materialize]]
target = "//pkg:api"
[[materialize]]
target = "//pkg:web"
"#,
    )
    .unwrap();
    let describe = anneal(root, &["describe", "//pkg:api"]);
    assert!(String::from_utf8_lossy(&describe.stdout)
        .contains("anneal materialize //pkg:api --refresh"));
    let out = anneal(root, &["materialize", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout)
            .matches("STALE")
            .count(),
        2
    );
    assert!(anneal(root, &["materialize", "--refresh"]).status.success());
    assert!(anneal(root, &["materialize", "--check"]).status.success());
    assert!(root.join("pkg/app.py").exists() && root.join("pkg/app.ts").exists());
}

#[test]
fn owners_reports_the_input_chain_and_refresh_without_executing() {
    let ws = workspace(
        r#"
filegroup(name = "schema", srcs = ["version.json"])
genrule(name = "generator", srcs = ["generate.py"], deps = ["//pkg:schema"],
        outs = ["bindings"], cmd = "exit 1")
genrule(name = "client", deps = {"//pkg:generator": "src/protocol.ts"},
        outs = ["result"], cmd = "exit 1")
"#,
    );
    let root = ws.path();
    fs::write(
        root.join("anneal.toml"),
        r#"
[[materialize]]
target = "//pkg:client"
tracked = ["pkg/src/protocol.ts"]
"#,
    )
    .unwrap();
    for command in ["owners", "tests-for"] {
        let output = anneal(root, &[command, "pkg/src/protocol.ts", "--json"]);
        assert!(output.status.success(), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let route = &json["generated_inputs"][0];
        assert_eq!(route["producer"], "//pkg:generator");
        assert_eq!(
            route["declared_sources"],
            serde_json::json!(["pkg/generate.py", "pkg/version.json"])
        );
        assert_eq!(route["check"], "anneal materialize //pkg:client --check");
        assert_eq!(
            route["refresh"],
            "anneal materialize //pkg:client --refresh"
        );
    }
    assert!(!root.join(".anneal").exists());
}

#[test]
fn cleanup_cannot_follow_a_replaced_directory() {
    let ws = workspace(
        r#"
genrule(name = "gen", outs = ["v"], cmd = "echo value > v")
genrule(name = "consumer", deps = {"//pkg:gen": "out/v"}, outs = ["unused"], cmd = "exit 1")
"#,
    );
    let root = ws.path();
    assert!(anneal(root, &["materialize", "//pkg:consumer"])
        .status
        .success());
    let out = root.join("pkg/out");
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("v");
    fs::rename(out.join("v"), &external).unwrap();
    fs::remove_dir(&out).unwrap();
    std::os::unix::fs::symlink(outside.path(), &out).unwrap();
    for args in [
        &["materialize", "--clean"][..],
        &["materialize", "--clean", "--force"],
        &["materialize", "//pkg:consumer", "--force"],
    ] {
        assert!(!anneal(root, args).status.success());
        assert!(external.exists());
    }
}

#[test]
fn setup_keeps_generated_inputs_out_of_git_and_managed_builds_independent() {
    let ws = workspace(
        r#"
genrule(name="config", srcs=["value"], outs=["result"], cmd="cat value > result", deterministic=True)
command_test(name="uses_config", srcs=["value"], deps={"//pkg:config":"native/config"}, cmd="test $(cat value) = $(cat native/config)")
"#,
    );
    let root = ws.path();
    fs::write(root.join("pkg/value"), "first").unwrap();
    fs::write(
        root.join("anneal.toml"),
        r#"
[[materialize]]
target = "//pkg:uses_config"
[[setup.install]]
cwd = "pkg"
argv = ["sh", "-c", "cat native/config > installed"]
"#,
    )
    .unwrap();
    fs::write(root.join(".gitignore"), ".anneal/\n/pkg/installed\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "initial"]);
    let native = root.join("pkg/native/config");
    let installed = root.join("pkg/installed");
    let verify = || {
        let out = anneal(root, &["verify", "--full"]);
        assert!(out.status.success(), "{out:?}");
    };
    verify();
    assert!(!native.exists() && !installed.exists());
    let refusal = anneal(root, &["setup", "--install"]);
    assert!(!refusal.status.success() && !native.exists() && !installed.exists());
    assert!(String::from_utf8_lossy(&refusal.stderr).contains(".gitignore"));
    fs::write(
        root.join(".gitignore"),
        ".anneal/\n/pkg/native/config\n/pkg/installed\n",
    )
    .unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-qm", "ignore native copies"]);
    assert_eq!(anneal(root, &["setup", "--check"]).status.code(), Some(1));
    assert!(!native.exists());
    assert!(anneal(root, &["setup"]).status.success());
    assert_eq!(fs::read_to_string(&native).unwrap(), "first");
    let time = fs::metadata(&native).unwrap().modified().unwrap();
    assert!(anneal(root, &["setup"]).status.success());
    assert_eq!(time, fs::metadata(&native).unwrap().modified().unwrap());
    assert!(!installed.exists());
    fs::write(root.join("pkg/value"), "second").unwrap();
    verify();
    assert_eq!(fs::read_to_string(&native).unwrap(), "first");
    assert_eq!(anneal(root, &["setup", "--check"]).status.code(), Some(1));
    assert!(!installed.exists());
    assert!(anneal(root, &["setup", "--install"]).status.success());
    assert_eq!(fs::read_to_string(&installed).unwrap(), "second");
    assert!(anneal(root, &["setup", "--check"]).status.success());
    let status = Command::new("git")
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(status.stdout).unwrap(), " M pkg/value\n");
    fs::remove_file(&native).unwrap();
    fs::write(&native, "user change").unwrap();
    // The test still consumes the generator output. Verification additionally
    // reports the hand-edited checkout copy, without replacing it.
    assert!(anneal(root, &["test", "//pkg:uses_config"])
        .status
        .success());
    let edited = anneal(root, &["verify", "--full"]);
    assert_eq!(edited.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&edited.stdout).contains("edited_generated"));
    assert_eq!(anneal(root, &["setup", "--check"]).status.code(), Some(1));
    let refusal = anneal(root, &["setup", "--install"]);
    assert!(!refusal.status.success());
    assert!(String::from_utf8_lossy(&refusal.stderr)
        .contains("anneal materialize //pkg:uses_config --force"));
    assert_eq!(fs::read_to_string(&native).unwrap(), "user change");
    assert_eq!(fs::read_to_string(&installed).unwrap(), "second");
}

#[test]
fn native_setup_skips_legacy_tracked_groups() {
    let ws = tracked_copies();
    let root = ws.path();
    for args in [&["setup"][..], &["setup", "--check"]] {
        assert!(anneal(root, args).status.success());
        assert_eq!(
            fs::read_to_string(root.join("pkg/out/a.py")).unwrap(),
            "old"
        );
    }
    assert_eq!(
        anneal(root, &["materialize", "--check"]).status.code(),
        Some(1)
    );
}

#[test]
fn setup_requires_explicit_host_opt_in_and_stops_on_install_failure() {
    let ws = workspace("");
    let root = ws.path();
    let config = root.join("anneal.toml");
    fs::write(
        &config,
        r#"
[[setup.install]]
cwd = "pkg"
argv = ["sh", "-c", "echo ran > first; exit 7"]
[[setup.install]]
cwd = "."
argv = ["touch", "second"]
"#,
    )
    .unwrap();
    for args in [&["setup"][..], &["setup", "--check"]] {
        assert!(anneal(root, args).status.success());
    }
    assert!(!anneal(root, &["setup", "--check", "--install"])
        .status
        .success());
    assert!(!root.join("pkg/first").exists());
    assert!(!anneal(root, &["setup", "--install"]).status.success());
    assert!(root.join("pkg/first").exists());
    assert!(!root.join("second").exists());
    std::os::unix::fs::symlink("pkg", root.join("link")).unwrap();
    for cwd in ["link", "pkg/..", "/"] {
        fs::write(
            &config,
            format!("[[setup.install]]\ncwd = {cwd:?}\nargv = [\"true\"]\n"),
        )
        .unwrap();
        assert!(!anneal(root, &["setup", "--install"]).status.success());
    }
}
