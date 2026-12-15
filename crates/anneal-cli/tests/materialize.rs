//! Subprocess-level CLI tests for `anneal materialize` (apply, `--check`,
//! `list`, `clean`, refusal safety, consumer-subgraph selection, tree outputs,
//! and alias rejection).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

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
