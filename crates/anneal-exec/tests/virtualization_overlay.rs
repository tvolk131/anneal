//! Writable input isolation through the public executor, including hosts
//! that can only create private copies. The experimental overlay keeps its
//! upper on disk beside the sandbox root, so it needs a directory whose
//! filesystem accepts overlayfs uppers: Cargo's target temp directory, not
//! a container's overlayfs `/tmp`.
#![cfg(target_os = "linux")]

use anneal_action::{Action, CachePolicy, Toolchain};
use anneal_exec::{Executor, LocalExecutor};
use std::fs;
use std::path::Path;

#[test]
fn writable_dependency_tree_never_persists_guest_edits() {
    if std::process::Command::new("bwrap")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = tmp.path().join("state");
    let exec = LocalExecutor::new(&root).unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/input"), "original").unwrap();
    let digest = anneal_snapshot::tree::capture(exec.cas(), &src).unwrap();
    let lower = root.join(format!("store/trees/overlay-{digest}/root"));
    let runtime = Toolchain::new(
        "shell",
        "linux-sh",
        vec!["/usr/bin".into()],
        ["/usr", "/lib", "/lib64"]
            .into_iter()
            .map(Path::new)
            .filter(|p| p.exists())
            .map(Path::to_path_buf)
            .collect(),
    )
    .unwrap();
    let body = r#"set -eu
test "$(cat seed/sub/input)" = original
test ! -e seed/added
printf changed >seed/sub/input
mv seed/sub/input seed/added
test "$(cat seed/added)" = changed
if grep -q ' /work/seed .* - overlay ' /proc/self/mountinfo; then
    # A host directory upper (disk), never bubblewrap's unbounded tmpfs.
    grep ' /work/seed ' /proc/self/mountinfo | grep -q 'upperdir=/oldroot/' || exit 7
    printf overlay >out
else
    printf private >out
fi"#;
    for policy in [
        CachePolicy::Deterministic,
        CachePolicy::NonCacheable,
        CachePolicy::NonCacheable,
    ] {
        let mut action = Action::builder("write seed", ["/usr/bin/sh", "-c", body])
            .toolchain(runtime.clone())
            .cache_policy(policy)
            .writable_dependency_tree_input("seed", "seed", "producer", "tree")
            .env("ANNEAL_LINUX_WRITABLE_TREE_OVERLAY", "1")
            .output("result", "out")
            .build();
        action.resolve_outputs_with(|_, _| Some(digest)).unwrap();
        let result = exec.execute(&action).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        let kind = exec.cas().get(&result.outputs["result"]).unwrap().unwrap();
        if policy == CachePolicy::Deterministic {
            assert!(!lower.exists());
        }
        if lower.exists() {
            assert_eq!(kind, b"overlay");
            assert_eq!(fs::read(lower.join("sub/input")).unwrap(), b"original");
            assert!(!lower.join("added").exists());
        } else {
            assert_eq!(kind, b"private");
        }
        eprintln!(
            "writable tree on {policy:?} used {}",
            String::from_utf8_lossy(&kind)
        );
    }
    if std::env::var_os("ANNEAL_REQUIRE_TEST_OVERLAY").is_some() {
        assert!(lower.exists(), "the overlay probe failed");
    }
    // Uppers are removed when each launch ends; no debris beside sandboxes.
    let sandboxes = root.join("local/sandboxes");
    let debris: Vec<_> = fs::read_dir(&sandboxes)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".anneal-overlay-")
        })
        .collect();
    assert!(debris.is_empty(), "{debris:?}");
    assert_eq!(fs::read(src.join("sub/input")).unwrap(), b"original");
    anneal_snapshot::tree::verify_all_blobs(exec.cas(), &digest).unwrap();
}
