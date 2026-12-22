//! Production-path tests for macOS whole-directory APFS clone staging.
//!
//! Each test runs real sealed actions through `LocalExecutor`, so staging
//! goes through `staging::prepare_at` → `WorkspaceGuard::clone_tree_template`.
//! Controls run the identical action in a child copy of this test binary
//! with `ANNEAL_TREE_CLONE=0`, which forces the per-file path.
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anneal_action::{ExecutionMode, InputSource};
use anneal_core::Digest;
use anneal_exec::{Executor, LocalExecutor};

mod support;

const CONTROL_ENV: &str = "ANNEAL_APFS_CONTROL_OUT";

/// node_modules-style tree with pnpm `.pnpm` directory links, `.bin`
/// relative links, executables and an empty directory. Deterministic.
fn node_modules(root: &Path, files: usize) {
    let nm = root.join("node_modules");
    fs::create_dir_all(nm.join(".bin")).unwrap();
    fs::create_dir_all(nm.join("empty-pkg/lib")).unwrap();
    for i in 0..files {
        let pkg = format!("pkg{:02}", i % 24);
        let dir = nm.join(format!(".pnpm/{pkg}@1.0.0/node_modules/{pkg}/lib"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("m{i}.js")), format!("exports.v = {i};\n")).unwrap();
    }
    for p in 0..24.min(files) {
        let pkg = format!("pkg{p:02}");
        let real = nm.join(format!(".pnpm/{pkg}@1.0.0/node_modules/{pkg}"));
        fs::write(real.join("package.json"), format!("{{\"name\":\"{pkg}\"}}")).unwrap();
        let cli = real.join("cli.js");
        fs::write(&cli, format!("#!/bin/sh\necho {pkg}\n")).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(
            format!(".pnpm/{pkg}@1.0.0/node_modules/{pkg}"),
            nm.join(&pkg),
        )
        .unwrap();
        symlink(format!("../{pkg}/cli.js"), nm.join(".bin").join(&pkg)).unwrap();
    }
}

/// The action prints a normalized view of the staged tree and probes the
/// read-only/write semantics every staging path must share.
fn probe_script(tag: &str) -> String {
    format!(
        r#"set -e
cd deps
# {tag}
find . | LC_ALL=C sort | while IFS= read -r p; do
  if [ -L "$p" ]; then printf '%s l %s\n' "$p" "$(readlink "$p")";
  elif [ -d "$p" ]; then printf '%s d %s\n' "$p" "$(stat -f %Lp "$p")";
  else printf '%s f %s %s\n' "$p" "$(stat -f %Lp "$p")" "$(cksum < "$p")"; fi
done > ../listing.txt
{{
  sh node_modules/.bin/pkg03
  cat node_modules/pkg07/package.json; echo
  if (printf x >> node_modules/pkg01/package.json) 2>/dev/null; then echo input-writable; else echo input-readonly; fi
  if printf ok > node_modules/pkg01/new.js; then echo dir-writable; fi
  if ln node_modules/pkg02/package.json hard 2>/dev/null; then echo hardlink-ok; fi
  stat -f %l node_modules/pkg02/package.json
}} > ../probe.txt
"#
    )
}

fn run_probe(exec: &LocalExecutor, tree: Digest, tag: &str) -> (String, String) {
    let action = support::shell_action(format!("apfs-probe-{tag}"), probe_script(tag))
        .data_tree_input("deps", "deps", InputSource::Blob(tree))
        .output("listing", "listing.txt")
        .output("probe", "probe.txt")
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{tag}: {result:?}");
    let text = |name: &str| {
        let d = result.outputs[name];
        String::from_utf8(exec.cas().get(&d).unwrap().unwrap()).unwrap()
    };
    (text("listing"), text("probe"))
}

/// Sealed templates may contain read-only directories and immutable files.
struct Scratch(tempfile::TempDir);

impl Scratch {
    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = anneal_store::remove_dir_all_resilient(self.0.path());
    }
}

fn setup(files: usize) -> (Scratch, LocalExecutor, Digest) {
    let dir = Scratch(tempfile::tempdir().unwrap());
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let src = dir.path().join("src");
    node_modules(&src, files);
    let tree = anneal_snapshot::tree::capture(exec.cas(), &src).unwrap();
    (dir, exec, tree)
}

fn templates(exec: &LocalExecutor) -> PathBuf {
    exec.store().store_root().join("templates")
}

/// Run `test` in a child copy of this binary with per-file staging forced.
fn control(test: &str, out: &Path) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
            test,
        ])
        .env("ANNEAL_TREE_CLONE", "0")
        .env(CONTROL_ENV, out)
        .status()
        .unwrap();
    assert!(status.success(), "control child {test} failed");
}

#[test]
#[ignore = "control child; run by clone_staging_matches_per_file_control"]
fn per_file_control_child() {
    let Some(out) = std::env::var_os(CONTROL_ENV) else {
        return;
    };
    let (_dir, exec, tree) = setup(400);
    let (listing, probe) = run_probe(&exec, tree, "a");
    assert!(
        !templates(&exec).exists(),
        "ANNEAL_TREE_CLONE=0 must not build templates"
    );
    fs::write(out, format!("{listing}\n--\n{probe}")).unwrap();
}

#[test]
fn clone_staging_matches_per_file_control() {
    let (dir, exec, tree) = setup(400);
    let (listing, probe) = run_probe(&exec, tree, "a");
    let template = templates(&exec).join(tree.to_hex()).join("root");
    assert!(
        template.is_dir(),
        "a large sealed tree input must stage from a template"
    );

    let out = dir.path().join("control.txt");
    control("per_file_control_child", &out);
    let expected = fs::read_to_string(out).unwrap();
    assert_eq!(format!("{listing}\n--\n{probe}"), expected);
    assert!(probe.contains("echo pkg03") || probe.starts_with("pkg03"));
    assert!(probe.contains("input-readonly"), "{probe}");
    assert!(probe.contains("dir-writable"), "{probe}");
    assert!(listing.contains("./node_modules/.bin/pkg03 l ../pkg03/cli.js"));
    assert!(listing.contains("./node_modules/empty-pkg/lib d "));
}

#[test]
fn template_survives_action_writes_and_host_mutation_is_invalidated() {
    let (_dir, exec, tree) = setup(300);
    let (listing, probe) = run_probe(&exec, tree, "first");
    let template = templates(&exec).join(tree.to_hex()).join("root");
    let pkg = template.join("node_modules/.pnpm/pkg04@1.0.0/node_modules/pkg04");

    // A native action can reach anything the user can. It still only
    // mutates its own clone: chmod, rewrite, delete and add.
    let script = "set -e; cd deps/node_modules; chmod u+w pkg04/package.json; \
                  printf evil > pkg04/package.json; rm -rf .pnpm/pkg05@1.0.0; \
                  printf x > pkg04/added.js; printf done > ../../out.txt";
    let native = support::shell_action("apfs-native-writer", script)
        .data_tree_input("deps", "deps", InputSource::Blob(tree))
        .mode(ExecutionMode::Native)
        .output("out", "out.txt")
        .build();
    assert!(exec.execute(&native).unwrap().success());
    assert_eq!(
        fs::read(pkg.join("package.json")).unwrap(),
        b"{\"name\":\"pkg04\"}"
    );
    assert!(!pkg.join("added.js").exists());
    assert_eq!(
        run_probe(&exec, tree, "second"),
        (listing.clone(), probe.clone())
    );

    // Host mutation of the template: content rewritten with mode and mtime
    // restored. The next action must not see it, and the template is
    // replaced from the CAS.
    let file = pkg.join("package.json");
    let mtime = fs::metadata(&file).unwrap().modified().unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&file, b"{\"name\":\"EVIL4\"}").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::File::open(&file).unwrap().set_modified(mtime).unwrap();
    assert_eq!(run_probe(&exec, tree, "third"), (listing, probe));
    assert_eq!(fs::read(&file).unwrap(), b"{\"name\":\"pkg04\"}");
    let stale = fs::read_dir(templates(&exec))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".stale-")
        })
        .count();
    assert_eq!(stale, 1);
}

#[test]
fn small_and_unsafe_trees_keep_per_file_staging() {
    let (dir, exec, small) = setup(20);
    run_probe(&exec, small, "small");
    assert!(!templates(&exec).exists());

    let src = dir.path().join("abs");
    node_modules(&src, 400);
    symlink("/etc/hosts", src.join("node_modules/hosts")).unwrap();
    let tree = anneal_snapshot::tree::capture(exec.cas(), &src).unwrap();
    let action = support::shell_action("apfs-abs-link", "readlink deps/node_modules/hosts > o")
        .data_tree_input("deps", "deps", InputSource::Blob(tree))
        .output("o", "o")
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(
        exec.cas().get(&result.outputs["o"]).unwrap().unwrap(),
        b"/etc/hosts\n"
    );
    assert!(!templates(&exec).exists());
}

/// End-to-end timing of a sealed action whose only real work is staging a
/// large tree. Prints JSON lines. Run with `--ignored --nocapture`; set
/// `ANNEAL_BENCH_FILES` and `ANNEAL_BENCH_ROUNDS` to change the shape.
#[test]
#[ignore = "benchmark"]
fn bench_end_to_end_staging() {
    let files = std::env::var("ANNEAL_BENCH_FILES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);
    let rounds = std::env::var("ANNEAL_BENCH_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);
    let strategy = if std::env::var_os("ANNEAL_TREE_CLONE").is_some() {
        "per_file"
    } else {
        "template_clone"
    };
    let (_dir, exec, tree) = setup(files);
    for round in 0..=rounds {
        let action = support::shell_action(
            format!("apfs-bench-{round}"),
            format!("cat deps/node_modules/pkg01/package.json > o; echo {round} >> o"),
        )
        .data_tree_input("deps", "deps", InputSource::Blob(tree))
        .output("o", "o")
        .build();
        let started = Instant::now();
        let result = exec.execute(&action).unwrap();
        let wall = started.elapsed().as_secs_f64();
        assert!(result.success());
        // Round 0 includes the template build (or the cold CAS read).
        // Quarantined templates would mean a rebuild hid inside a round.
        let stale = fs::read_dir(templates(&exec)).map_or(0, |rd| {
            rd.filter(|e| {
                e.as_ref()
                    .is_ok_and(|e| e.file_name().to_string_lossy().starts_with(".stale-"))
            })
            .count()
        });
        println!(
            "{{\"files\":{files},\"strategy\":\"{strategy}\",\"round\":{round},\"wall_s\":{wall:.4},\"stale_templates\":{stale}}}"
        );
    }
}
