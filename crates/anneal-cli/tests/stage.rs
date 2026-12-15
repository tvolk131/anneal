//! CLI coverage for the explicit producer → new analysis boundary.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

fn fixture(build: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    fs::create_dir(ws.path().join("app")).unwrap();
    fs::write(ws.path().join("app/BUILD"), build).unwrap();
    ws
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn anneal(root: &Path, args: &[&str], success: bool) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    let out = cmd
        .arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    let log = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.success(), success, "{args:?}\n{log}");
    if args == CHECK && log.contains("STALE") {
        assert_eq!(out.status.code(), Some(1), "{log}");
    }
    log
}

const STAGE: &[&str] = &["stage", "//app:generate"];
const CHECK: &[&str] = &["stage", "//app:generate", "--check"];

#[test]
fn cargo_analyzes_the_staged_manifest_and_lockfile_in_a_new_invocation() {
    let ws = fixture(
        r#"
genrule(
    name = "generate",
    srcs = ["manifest.in", "lock.in"],
    outs = ["Cargo.toml", "Cargo.lock"],
    cmd = "cat manifest.in > Cargo.toml && cat lock.in > Cargo.lock",
    deterministic = True,
)
cargo_workspace(name = "app")
"#,
    );
    let root = ws.path();
    let app = root.join("app");
    fs::create_dir(app.join("src")).unwrap();
    fs::write(app.join("src/lib.rs"), "pub fn app() {}\n").unwrap();
    let manifest = "[package]\nname = \"first\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let lock = "version = 4\n\n[[package]]\nname = \"first\"\nversion = \"0.1.0\"\n";
    fs::write(app.join("manifest.in"), manifest).unwrap();
    fs::write(app.join("lock.in"), lock).unwrap();

    assert!(anneal(root, CHECK, false).contains("STALE"));
    assert!(!app.join("Cargo.toml").exists());
    assert!(!app.join("Cargo.lock").exists());
    anneal(root, STAGE, true);
    assert!(anneal(root, CHECK, true).contains("fresh"));
    let dest = app.join("Cargo.toml");
    let meta = fs::metadata(&dest).unwrap();
    assert!(meta.permissions().readonly());
    assert!(anneal(root, STAGE, true).contains("unchanged"));
    assert_eq!(
        meta.modified().unwrap(),
        fs::metadata(&dest).unwrap().modified().unwrap()
    );
    anneal(root, &["check", "//app:app"], true);
    anneal(root, &["build", "//app:app[lib:first]"], true);

    // Changing the templates alone must never run the generator implicitly.
    fs::write(app.join("manifest.in"), manifest.replace("first", "second")).unwrap();
    fs::write(app.join("lock.in"), lock.replace("first", "second")).unwrap();
    assert!(anneal(root, CHECK, false).contains("STALE"));
    assert_eq!(fs::read_to_string(&dest).unwrap(), manifest);
    anneal(root, &["build", "//app:app[lib:second]"], false);
    anneal(root, STAGE, true);
    anneal(root, &["build", "//app:app[lib:second]"], true);
    assert_eq!(
        fs::read_to_string(app.join("Cargo.lock")).unwrap(),
        lock.replace("first", "second")
    );
}

#[test]
fn pnpm_installs_and_runs_a_script_from_staged_inputs() {
    let ws = fixture(
        r#"
genrule(
    name = "generate",
    srcs = ["package.in", "lock.in", "workspace.in", "member.in"],
    outs = ["package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml", "packages/ui/package.json"],
    cmd = "mkdir -p packages/ui && cat package.in > package.json && cat lock.in > pnpm-lock.yaml && cat workspace.in > pnpm-workspace.yaml && cat member.in > packages/ui/package.json",
)
pnpm_workspace(name = "app", scripts = {"build": {"kind": "build", "outputs": ["result.txt"]}})
"#,
    );
    let root = ws.path();
    fs::write(
        root.join("app/package.in"),
        r#"{"name":"app","version":"1.0.0","scripts":{"build":"cat packages/ui/package.json > result.txt"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("app/workspace.in"),
        "packages:\n  - 'packages/*'\n",
    )
    .unwrap();
    fs::write(
        root.join("app/member.in"),
        r#"{"name":"ui","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        root.join("app/lock.in"),
        r#"lockfileVersion: '9.0'

settings:
  autoInstallPeers: true
  excludeLinksFromLockfile: false

importers:

  .: {}

  packages/ui: {}
"#,
    )
    .unwrap();
    let build = &["build", "//app:app"];
    assert!(anneal(root, build, false).contains("package.json"));
    anneal(root, STAGE, true);
    anneal(root, build, true);
    anneal(root, CHECK, true);
}

#[test]
fn refused_writes_leave_the_whole_set_untouched_and_orphans_are_guarded() {
    let ws = fixture(
        r#"
genrule(name = "generate", outs = ["Cargo.toml", "Cargo.lock"],
    cmd = "echo initial > Cargo.toml && echo lock > Cargo.lock")
"#,
    );
    let root = ws.path();
    let manifest = root.join("app/Cargo.toml");
    let lock = root.join("app/Cargo.lock");
    fs::write(&lock, "mine").unwrap();
    assert!(anneal(root, STAGE, false).contains("refused"));
    assert!(!manifest.exists());
    assert_eq!(fs::read_to_string(&lock).unwrap(), "mine");
    fs::remove_file(&lock).unwrap();
    anneal(root, STAGE, true);
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, "edited").unwrap();
    assert!(anneal(root, CHECK, false).contains("STALE"));
    assert!(anneal(root, STAGE, false).contains("edited"));

    fs::write(
        root.join("app/BUILD"),
        r#"genrule(name = "generate", outs = ["Cargo.toml"], cmd = "echo next > Cargo.toml")"#,
    )
    .unwrap();
    assert!(anneal(root, CHECK, false).contains("app/Cargo.lock"));
    assert!(anneal(root, STAGE, false).contains("edited"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), "initial\n");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "edited");
    fs::write(&lock, "lock\n").unwrap();
    assert!(anneal(root, STAGE, true).contains("pruned"));
    assert!(!lock.exists());
    assert_eq!(fs::read_to_string(&manifest).unwrap(), "next\n");
}

#[test]
fn failed_git_index_lookup_preserves_staged_files_and_intact_orphans() {
    let ws = fixture(
        r#"genrule(name = "generate", outs = ["Cargo.toml", "Cargo.lock"],
    cmd = "echo initial > Cargo.toml && echo lock > Cargo.lock")"#,
    );
    let root = ws.path();
    let app = root.join("app");
    let manifest = app.join("Cargo.toml");
    let lock = app.join("Cargo.lock");
    git(root, &["init", "-q"]);
    anneal(root, STAGE, true);
    fs::write(
        app.join("BUILD"),
        r#"genrule(name = "generate", outs = ["Cargo.toml"], cmd = "echo next > Cargo.toml")"#,
    )
    .unwrap();

    // Git can still discover this worktree, but ls-files cannot read its index.
    let index = root.join(".git/index");
    fs::write(&index, "corrupt").unwrap();
    for args in [CHECK, STAGE] {
        let log = anneal(root, args, false);
        assert!(log.contains("git ls-files"), "{log}");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), "initial\n");
        assert_eq!(fs::read_to_string(&lock).unwrap(), "lock\n");
    }

    fs::remove_file(index).unwrap();
    git(root, &["add", "-f", "app/Cargo.lock"]);
    assert!(anneal(root, STAGE, false).contains("tracked in git"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), "initial\n");
    assert_eq!(fs::read_to_string(&lock).unwrap(), "lock\n");
    git(root, &["rm", "--cached", "app/Cargo.lock"]);
    assert!(anneal(root, STAGE, true).contains("pruned"));
    assert!(!lock.exists());
    assert_eq!(fs::read_to_string(&manifest).unwrap(), "next\n");
}

#[test]
fn stage_and_materialize_cannot_claim_each_others_files() {
    let ws = fixture(
        r#"
genrule(name = "generate", outs = ["Cargo.lock"], cmd = "echo lock > Cargo.lock")
genrule(name = "other", outs = ["Cargo.lock"], cmd = "echo lock > Cargo.lock")
genrule(name = "consume", deps = ["//app:generate"], outs = ["unused"], cmd = "exit 1")
"#,
    );
    let root = ws.path();
    anneal(root, &["materialize", "//app:consume"], true);
    assert!(anneal(root, STAGE, false).contains("owned by anneal materialize"));
    anneal(root, &["materialize", "--clean"], true);
    anneal(root, STAGE, true);
    assert!(anneal(root, &["stage", "//app:other"], false).contains("already staged"));
    assert!(
        anneal(root, &["materialize", "//app:consume", "--force"], false)
            .contains("owned by anneal stage")
    );
    anneal(root, &["materialize", "--clean"], true);
    anneal(root, CHECK, true);
}

#[test]
fn refuses_tracked_destinations_and_symlinks() {
    let ws = fixture(
        r#"genrule(name = "generate", outs = ["sub/Cargo.lock"], cmd = "mkdir -p sub && echo generated > sub/Cargo.lock")"#,
    );
    let root = ws.path();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), root.join("app/sub")).unwrap();
    assert!(anneal(root, STAGE, false).contains("symlink"));
    assert!(!outside.path().join("Cargo.lock").exists());
    fs::remove_file(root.join("app/sub")).unwrap();
    fs::create_dir(root.join("app/sub")).unwrap();
    let lock = root.join("app/sub/Cargo.lock");
    symlink(outside.path().join("Cargo.lock"), &lock).unwrap();
    assert!(anneal(root, STAGE, false).contains("symlink"));
    fs::remove_file(&lock).unwrap();
    fs::write(&lock, "git").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "-f", "app/sub/Cargo.lock"]);
    assert!(anneal(root, STAGE, false).contains("tracked in git"));
    assert_eq!(fs::read_to_string(lock).unwrap(), "git");
}

#[test]
fn identical_unowned_bytes_are_not_adopted_and_failed_producers_publish_nothing() {
    let ws = fixture(
        r#"genrule(name = "generate", outs = ["Cargo.lock"], cmd = "echo lock > Cargo.lock")"#,
    );
    let root = ws.path();
    let lock = root.join("app/Cargo.lock");
    fs::write(&lock, "lock\n").unwrap();
    assert!(anneal(root, CHECK, false).contains("STALE"));
    assert!(anneal(root, STAGE, false).contains("refused"));
    fs::remove_file(&lock).unwrap();
    anneal(root, STAGE, true);
    fs::write(
        root.join("app/BUILD"),
        r#"genrule(name = "generate", outs = ["Cargo.lock"], cmd = "echo broken > Cargo.lock && exit 1")"#,
    ).unwrap();
    assert!(anneal(root, STAGE, false).contains("stage FAILED"));
    assert_eq!(fs::read_to_string(lock).unwrap(), "lock\n");
}

#[test]
fn stage_rejects_non_manifest_outputs_sources_and_aliases() {
    let ws = fixture(
        r#"
genrule(name = "generate", outs = ["Cargo.lock", "other"], cmd = "touch Cargo.lock other")
filegroup(name = "source", srcs = ["package.json"])
alias(name = "indirect", actual = "//app:generate")
"#,
    );
    let root = ws.path();
    fs::write(root.join("app/package.json"), "{}").unwrap();
    assert!(anneal(root, STAGE, false).contains("manifests"));
    assert!(!root.join("app/Cargo.lock").exists());
    assert!(anneal(root, &["stage", "//app:source"], false).contains("generated regular files"));
    assert!(
        anneal(root, &["stage", "//app:indirect"], false).contains("anneal stage //app:generate")
    );
}
