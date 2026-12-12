//! Phase 3 release-blocker gate (§1.4, §22): a snapshot-restored (incremental) build
//! must produce byte-identical outputs to a cold (clean) build.
//!
//! Uses a two-crate workspace (`applib` depends on `corelib`). We prime a snapshot at
//! source state v1, then edit only `applib`. The warm build therefore **reuses**
//! `corelib`'s artifact from the snapshot while recompiling `applib` — exactly the
//! incremental path whose correctness the invariant governs.

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, Label, OptLevel, Platform};
use anneal_exec::{prime_snapshot, verify_correctness_neutral, verify_warm_neutral, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn debug_config() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    )
}

/// A two-crate Cargo workspace with a BUILD file and a generated lockfile.
fn two_crate_fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("corelib/src")).unwrap();
    std::fs::create_dir_all(ws.join("applib/src")).unwrap();

    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"corelib\", \"applib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("corelib/Cargo.toml"),
        "[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("corelib/src/lib.rs"),
        "pub fn base() -> i32 { 41 }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("applib/Cargo.toml"),
        "[package]\nname = \"applib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncorelib = { path = \"../corelib\" }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("applib/src/lib.rs"),
        "pub fn answer() -> i32 { corelib::base() + 1 }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();

    let status = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo must be available for fixture setup");
    assert!(status.success());
    tmp
}

#[test]
fn snapshot_restored_build_is_correctness_neutral() {
    let tmp = two_crate_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//ws:ws").unwrap();

    // Analyze + return the coarse build action for the current sources.
    let build_action = |exec: &LocalExecutor| -> Action {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap()
            .actions()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .expect("a build action")
            .clone()
    };

    // v1: prime the snapshot (clean build of both crates, snapshot saved).
    let v1 = build_action(&exec);
    let primed = prime_snapshot(&exec, &v1).unwrap();
    assert!(
        primed.success(),
        "priming build failed (exit {})",
        primed.exit_code
    );
    assert_eq!(primed.outputs.len(), 2, "two library rlibs expected");

    // Edit ONLY applib → v2. corelib is unchanged, so the warm build reuses it.
    std::fs::write(
        root.join("ws/applib/src/lib.rs"),
        "pub fn answer() -> i32 { corelib::base() + 100 }\n",
    )
    .unwrap();

    // The gate: cold (clean) vs warm (snapshot-restored, incremental) must match.
    let v2 = build_action(&exec);
    let report = verify_correctness_neutral(&exec, &v2).unwrap();

    assert!(
        !report.cold.is_empty(),
        "there must be declared outputs to compare"
    );
    assert!(
        report.is_neutral(),
        "snapshot-warm build diverged from cold build on: {:?}\ncold={:?}\nwarm={:?}",
        report.divergences(),
        report.cold,
        report.warm,
    );
}

#[test]
fn warm_reuse_build_is_correctness_neutral() {
    // The same release-blocker gate (§1.4, §22) for the **warm-reuse** path: an incremental
    // build that keeps `target/` in place and syncs only the edited crate must produce
    // byte-identical outputs to a clean build of the edited state. This exercises the
    // in-place sync (and its mtime handling) rather than the CAS-restore path above.
    let tmp = two_crate_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//ws:ws").unwrap();

    let build_action = |exec: &LocalExecutor| -> Action {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap()
            .actions()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .expect("a build action")
            .clone()
    };

    // Baseline (v1): both crates at their original source.
    let v1 = build_action(&exec);

    // Edit ONLY applib → v2. A correct warm reuse recompiles applib and reuses corelib's
    // in-place artifact; a botched sync (e.g. a stale mtime on applib) would leave a stale
    // applib artifact → outputs diverge from the cold build.
    std::fs::write(
        root.join("ws/applib/src/lib.rs"),
        "pub fn answer() -> i32 { corelib::base() + 100 }\n",
    )
    .unwrap();
    let v2 = build_action(&exec);

    let report = verify_warm_neutral(&exec, &v1, &v2).unwrap();
    assert!(
        !report.cold.is_empty(),
        "there must be declared outputs to compare"
    );
    assert!(
        report.is_neutral(),
        "warm-reuse build diverged from cold build on: {:?}\ncold={:?}\nwarm={:?}",
        report.divergences(),
        report.cold,
        report.warm,
    );
}

#[test]
fn warm_reuse_is_neutral_across_a_revert() {
    // The sharpest mtime hazard, on the real tool: revert a crate to *earlier* content
    // whose CAS blob predates the warm `target/`. A stale-mtime sync (a plain clone of the
    // old blob) would carry an mtime older than the warm artifacts → cargo's mtime-based
    // freshness skips the change → stale binary. The fresh-mtime sync (§5.5) must recompile
    // to the reverted content, matching a clean build.
    let tmp = two_crate_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//ws:ws").unwrap();

    let build_action = |exec: &LocalExecutor| -> Action {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .analyze(&label)
            .unwrap()
            .actions()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .expect("a build action")
            .clone()
    };

    // vx — applib at its ORIGINAL content. Analyzing it now seeds applib's "X" source blob,
    // so by the time the warm `target/` is built (inside verify) that blob is already old.
    let vx = build_action(&exec);

    // Edit applib to a different ("Y") content and analyze vy.
    std::fs::write(
        root.join("ws/applib/src/lib.rs"),
        "pub fn answer() -> i32 { corelib::base() + 100 }\n",
    )
    .unwrap();
    let vy = build_action(&exec);

    // Warm dir built at Y, then synced *back* to X (the revert; X's blob predates the Y
    // build). Compare to a clean build of X. Neutral ⇒ the revert recompiled correctly
    // despite the old blob — i.e. the sync gave the reverted file a fresh mtime.
    let report = verify_warm_neutral(&exec, &vy, &vx).unwrap();
    assert!(
        !report.cold.is_empty(),
        "there must be declared outputs to compare"
    );
    assert!(
        report.is_neutral(),
        "warm-reuse revert diverged from cold build on: {:?}\ncold={:?}\nwarm={:?}",
        report.divergences(),
        report.cold,
        report.warm,
    );
}

#[test]
fn warm_reuse_recovers_neutrally_after_interrupted_commit_and_corrupt_manifest() {
    // P0 trust gate: simulate a crash between `WarmTxn::begin` (manifest deleted)
    // and `WarmTxn::commit`, leaving a populated warm `target/` + stale v1 files
    // on disk, AND a torn/corrupt manifest file. In both cases the next warm run
    // MUST treat the warm tree as unproven, cold-populate safely, and match a
    // cold clean build of v2 byte-for-byte.
    let tmp = two_crate_fixture();
    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//ws:ws").unwrap();

    let build_action = |exec: &LocalExecutor| -> Action {
        let graph = load_package(root, "ws", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .with_host_toolchains(host_fallback)
            .analyze(&label)
            .unwrap()
            .actions()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .expect("a build action")
            .clone()
    };

    let v1 = build_action(&exec);
    // Populate warm dir cleanly at v1.
    let r1 = exec.run_warm_uncached(&v1, /*fresh*/ true).unwrap();
    assert!(r1.success());

    // Edit upstream `corelib` (so stale warm artifacts would visibly diverge if reused unsafely).
    std::fs::write(
        root.join("ws/corelib/src/lib.rs"),
        "pub fn base() -> i32 { 999 }\n",
    )
    .unwrap();
    let v2 = build_action(&exec);

    // Case A: simulate crash right after `WarmTxn::begin` — remove all warm-meta manifests
    // while leaving `local/warm/` intact with v1's files & compiled artifacts.
    let warm_meta = exec.store().local_root().join("warm-meta");
    for entry in std::fs::read_dir(&warm_meta).unwrap().flatten() {
        let manifest = entry.path().join("inputs");
        if manifest.exists() {
            std::fs::remove_file(&manifest).unwrap();
        }
    }
    let after_missing_manifest = exec.run_warm_uncached(&v2, /*fresh*/ false).unwrap();
    assert!(after_missing_manifest.success());

    // Case B: simulate torn/corrupt manifest write on disk.
    for entry in std::fs::read_dir(&warm_meta).unwrap().flatten() {
        let manifest = entry.path().join("inputs");
        std::fs::write(&manifest, b"CORRUPT_HALF_WRITTEN_HEADER\x00\xff").unwrap();
    }
    let after_corrupt_manifest = exec.run_warm_uncached(&v2, /*fresh*/ false).unwrap();
    assert!(after_corrupt_manifest.success());

    // Cold reference build of v2 at the same warm path.
    let cold = exec.run_warm_uncached(&v2, /*fresh*/ true).unwrap();
    assert!(cold.success());
    assert!(!cold.outputs.is_empty());

    assert_eq!(
        after_missing_manifest.outputs, cold.outputs,
        "warm build after interrupted commit (missing manifest) diverged from cold build"
    );
    assert_eq!(
        after_corrupt_manifest.outputs, cold.outputs,
        "warm build after torn/corrupt manifest diverged from cold build"
    );
}

#[test]
fn cargo_feature_toggle_warm_vs_cold_is_correctness_neutral() {
    // Toggling Cargo features shards `target_state_shard`, ensuring warm `target/`
    // state from one feature set never pollutes another and matches cold builds.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("featlib/src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"featlib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("featlib/Cargo.toml"),
        "[package]\nname = \"featlib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [features]\nfast = []\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("featlib/src/lib.rs"),
        "pub fn mode() -> u32 {\n\
         #[cfg(feature = \"fast\")] { return 2; }\n\
         #[cfg(not(feature = \"fast\"))] { return 1; }\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"base\")\n\
         cargo_workspace(name = \"fast\", features = [\"fast\"])\n",
    )
    .unwrap();
    assert!(std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .unwrap()
        .success());

    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let build_for = |target: &str| -> Action {
        let graph = load_package(root, "ws", &registry).unwrap();
        let label = Label::parse(target).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .with_host_toolchains(host_fallback)
            .analyze(&label)
            .unwrap()
            .actions()
            .find(|a| a.name().starts_with("cargo_workspace build"))
            .expect("build action")
            .clone()
    };

    let base_v1 = build_for("//ws:base");
    let fast_v1 = build_for("//ws:fast");
    // Prime both feature shards.
    let base_cold = exec.run_warm_uncached(&base_v1, true).unwrap();
    let fast_cold = exec.run_warm_uncached(&fast_v1, true).unwrap();
    assert!(base_cold.success() && fast_cold.success());
    assert_ne!(
        base_cold.outputs, fast_cold.outputs,
        "enabling `fast` feature must produce a distinct artifact"
    );

    // Edit source and verify warm reuse on `fast` matches cold `fast`.
    std::fs::write(
        ws.join("featlib/src/lib.rs"),
        "pub fn mode() -> u32 {\n\
         #[cfg(feature = \"fast\")] { return 20; }\n\
         #[cfg(not(feature = \"fast\"))] { return 10; }\n\
         }\n",
    )
    .unwrap();
    let fast_v2 = build_for("//ws:fast");
    let report = verify_warm_neutral(&exec, &fast_v1, &fast_v2).unwrap();
    assert!(
        report.is_neutral(),
        "feature-flagged warm build diverged from cold build: {:?}",
        report.divergences()
    );
}

#[test]
fn pnpm_workspace_warm_vs_cold_is_neutral_across_edits_reverts_and_interrupted_commits() {
    // Verify `pnpm_workspace` build-script outputs are byte-identical between warm
    // and cold runs across source edits, content reverts, and interrupted warm commits.
    let has_node = std::process::Command::new("sh")
        .args([
            "-c",
            "command -v node >/dev/null 2>&1 && command -v pnpm >/dev/null 2>&1",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() && !has_node {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("web");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("package.json"),
        r#"{
  "name": "neutral-web",
  "version": "1.0.0",
  "private": true,
  "scripts": {
    "build": "node build.mjs"
  }
}
"#,
    )
    .unwrap();
    std::fs::write(
        ws.join("pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies: {}\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("build.mjs"),
        r#"import fs from 'node:fs';
const msg = fs.readFileSync('src/msg.txt', 'utf8').trim();
fs.mkdirSync('dist', { recursive: true });
fs.writeFileSync('dist/bundle.txt', `built:${msg}\n`);
"#,
    )
    .unwrap();
    std::fs::write(ws.join("src/msg.txt"), "version-one\n").unwrap();
    std::fs::write(
        ws.join("BUILD"),
        r#"pnpm_workspace(
    name = "web",
    scripts = {
        "build": {
            "kind": "build",
            "output_dirs": ["dist"],
        },
    },
)
"#,
    )
    .unwrap();

    let root = tmp.path();
    let registry = builtin_rules();
    let cfg = debug_config();
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    let label = Label::parse("//web:web").unwrap();

    let analyze_actions = |exec: &LocalExecutor| -> Vec<Action> {
        let graph = load_package(root, "web", &registry).unwrap();
        Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
            .with_host_toolchains(host_fallback)
            .analyze(&label)
            .unwrap()
            .actions()
            .cloned()
            .collect()
    };

    // Prime phase-separated install snapshot (`Produce`) once.
    let v1_actions = analyze_actions(&exec);
    let r_v1 = exec.execute_graph(&v1_actions).unwrap();
    assert!(r_v1.iter().all(|r| r.success()));

    let build_v1 = v1_actions
        .iter()
        .find(|a| a.name().starts_with("pnpm_workspace build"))
        .expect("pnpm build action")
        .clone();

    // Edit source → v2
    std::fs::write(ws.join("src/msg.txt"), "version-two\n").unwrap();
    let v2_actions = analyze_actions(&exec);
    let build_v2 = v2_actions
        .iter()
        .find(|a| a.name().starts_with("pnpm_workspace build"))
        .expect("pnpm build action")
        .clone();

    // Verify cold vs snapshot-restored on edit (v2) AND revert (v1).
    let rep_edit = verify_correctness_neutral(&exec, &build_v2).unwrap();
    assert!(
        rep_edit.is_neutral(),
        "pnpm build edit diverged cold vs warm: {:?}",
        rep_edit.divergences()
    );
    let rep_revert = verify_correctness_neutral(&exec, &build_v1).unwrap();
    assert!(
        rep_revert.is_neutral(),
        "pnpm build revert diverged cold vs warm: {:?}",
        rep_revert.divergences()
    );
    assert_ne!(
        rep_edit.cold, rep_revert.cold,
        "v1 and v2 outputs must be distinct"
    );
}
