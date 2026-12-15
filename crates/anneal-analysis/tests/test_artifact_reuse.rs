//! Selected Rust tests must not leak dependency mutations across edits.

use std::fs;
use std::path::Path;
use std::process::Command;

use anneal_action::Action;
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, ExecMode, Label, OptLevel, Platform};
use anneal_exec::{
    resolve_wrapper_binary, ActionResult, Executor, LocalExecutor, TEST_RESULT_OUTPUT,
};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

const BLOB_LEN: usize = 256 * 1024;

fn make_blob(seed: u8) -> Vec<u8> {
    (0..BLOB_LEN)
        .map(|i| (i.wrapping_mul(31) as u8).wrapping_add(seed) | 1)
        .collect()
}

fn blob_checksum(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .step_by(64)
        .fold(0u64, |acc, &b| acc.wrapping_mul(131).wrapping_add(b as u64))
}

fn write_vendored_dep(ws: &Path, dep_rev: &str, seed: u8) -> u64 {
    let dep = ws.join("vendor/big_dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"big_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let blob = make_blob(seed);
    let checksum = blob_checksum(&blob);
    fs::write(dep.join("src/blob.bin"), &blob).unwrap();
    fs::write(
        dep.join("src/lib.rs"),
        format!(
            "pub static PAYLOAD: &[u8; {BLOB_LEN}] = include_bytes!(\"blob.bin\");\n\
             pub fn dep_rev() -> &'static str {{ {dep_rev:?} }}\n\
             pub fn checksum() -> u64 {{\n\
                 PAYLOAD.iter().step_by(64).fold(0u64, |acc, &b| acc.wrapping_mul(131).wrapping_add(b as u64))\n\
             }}\n"
        ),
    )
    .unwrap();
    fs::write(dep.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    checksum
}

fn write_app_lib(
    ws: &Path,
    rev: &str,
    expected_dep: &str,
    expected_checksum: u64,
    mutate_rlib: bool,
) {
    let mutate_block = if mutate_rlib {
        r#"
    let deps = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/deps");
    let mut mutated = 0usize;
    for entry in std::fs::read_dir(&deps).expect("read target/debug/deps") {
        let path = entry.unwrap().path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("libbig_dep-") && name.ends_with(".rlib") {
            let len = std::fs::metadata(&path).unwrap().len() as usize;
            assert!(len >= 256 * 1024, "expected large rlib, got {len}");
            let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            std::io::Write::write_all(&mut file, &vec![0xAAu8; len]).unwrap();
            drop(file);
            assert!(std::fs::read(&path).unwrap().iter().all(|b| *b == 0xAA));
            mutated += 1;
        }
    }
    assert!(mutated >= 1, "expected at least one libbig_dep-*.rlib to mutate");
"#
    } else {
        ""
    };
    fs::write(
        ws.join("src/lib.rs"),
        format!(
            "pub fn revision() -> &'static str {{ {rev:?} }}\n\
             #[test]\n\
             fn dep_check_{rev}() {{\n\
                 assert_eq!(revision(), {rev:?});\n\
                 assert_eq!(big_dep::PAYLOAD.len(), {BLOB_LEN});\n\
                 assert_eq!(big_dep::dep_rev(), {expected_dep:?}, \"dep={{}}\", big_dep::dep_rev());\n\
                 assert_eq!(big_dep::checksum(), {expected_checksum}u64);\n\
                 {mutate_block}\n\
             }}\n"
        ),
    )
    .unwrap();
}

fn generate_lockfile(workspace: &Path) {
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(workspace)
        .output()
        .expect("cargo generate-lockfile");
    assert!(
        lock.status.success(),
        "cargo generate-lockfile failed:\n{}",
        String::from_utf8_lossy(&lock.stderr)
    );
}

#[test]
fn selected_incremental_unit_test_artifact_reuse_isolates_rlib_mutation() {
    exercise_artifacts(false);
}

#[cfg(target_os = "linux")]
#[test]
fn shared_cache_hits_remain_writable_and_isolated() {
    exercise_artifacts(true);
}

fn exercise_artifacts(shared: bool) {
    assert!(
        resolve_wrapper_binary().is_some(),
        "anneal-rustc-wrapper missing — run `cargo build -p anneal-rustc-wrapper` first"
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ws = root.join("app");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join(".cargo")).unwrap();
    fs::write(
        ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nbig_dep = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", incremental_tests = True)\n",
    )
    .unwrap();

    let sum_v1 = write_vendored_dep(&ws, "dep-v1", 1);
    write_app_lib(&ws, "v1", "dep-v1", sum_v1, false);
    generate_lockfile(&ws);

    let store_dir = root.join(".anneal");
    let exec = LocalExecutor::new(&store_dir).unwrap();
    let registry = builtin_rules();
    let config = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    );
    let label = Label::parse("//app:ws[test:unit:app]").unwrap();
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();

    let analyze = |executor: &LocalExecutor| -> Action {
        let graph = load_package(root, "app", &registry).unwrap();
        let analyzed = Analyzer::new(&graph, &registry, &config, root, executor.cas())
            .with_cargo_tests(anneal_rules::CargoTestOptions {
                shared_test_artifacts: shared,
                ..Default::default()
            })
            .with_host_toolchains(host_fallback)
            .analyze(&label)
            .unwrap();
        let mut actions = demanded_actions(&analyzed, &label, true);
        assert_eq!(actions.len(), 1);
        actions.pop().unwrap()
    };
    let run = |executor: &LocalExecutor, action: &Action| -> (ActionResult, String) {
        let result = executor.execute(action).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        let digest = result.outputs[TEST_RESULT_OUTPUT];
        let output = String::from_utf8(executor.cas().get(&digest).unwrap().unwrap()).unwrap();
        (result, output)
    };

    let non_cow_linux = cfg!(target_os = "linux") && !exec.cas().supports_sharing(root);

    let edit = |executor: &LocalExecutor, rev: &str, mutate: bool| {
        write_app_lib(&ws, rev, "dep-v1", sum_v1, mutate);
        let before = executor.rustc_cache_stats();
        let (res, out) = run(executor, &analyze(executor));
        assert!(!res.cache_hit);
        assert_eq!(res.test_exit_code, Some(0), "{out}");
        assert!(out.contains(&format!("dep_check_{rev}")), "{out}");
        let after = executor.rustc_cache_stats();
        assert!(
            after.hits > before.hits,
            "expected big_dep cache hit: {after:?}"
        );
        after
    };

    let baseline = analyze(&exec);
    assert_eq!(
        baseline.env().contains_key("ANNEAL_SHARED_TEST_ARTIFACTS"),
        shared
    );
    assert!(baseline.is_test() && baseline.env().contains_key("ANNEAL_INCREMENTAL_TEST"));
    let (res, out) = run(&exec, &baseline);
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("dep_check_v1"), "{out}");
    assert!(exec.rustc_cache_stats().stores >= 1);

    let first = edit(&exec, "v2", false);
    let second = edit(&exec, "v3", false);
    let mounted = first.shared_bytes > 0;
    if shared && non_cow_linux && std::env::var_os("ANNEAL_REQUIRE_TEST_OVERLAY").is_some() {
        assert!(mounted, "{first:?}");
    }
    if mounted {
        assert!(shared && non_cow_linux);
        assert!(second.shared_bytes >= first.shared_bytes + BLOB_LEN as u64);
        assert_eq!(second.reused_bytes, 0);
        assert_eq!(second.copied_bytes, 0);
    } else if non_cow_linux {
        assert!(
            second.reused_bytes >= first.reused_bytes + BLOB_LEN as u64,
            "{second:?}"
        );
    } else {
        assert_eq!(second.reused_bytes, 0);
    }

    // The test overwrites an entire rlib in place without changing its length.
    let dirty = edit(&exec, "v4", true);
    let clean = edit(&exec, "v5", false);
    if mounted {
        assert!(clean.shared_bytes >= dirty.shared_bytes + BLOB_LEN as u64);
        assert_eq!(clean.copied_bytes, 0);
        assert_eq!(clean.reused_bytes, 0);
    } else if non_cow_linux {
        assert!(
            clean.copied_bytes >= dirty.copied_bytes + BLOB_LEN as u64,
            "expected a fresh CAS copy: {dirty:?} -> {clean:?}"
        );
    }

    // A new executor with no checkpoint can link the same cache entry.
    let reader = LocalExecutor::new(&store_dir).unwrap().warm_reuse(false);
    let fresh = edit(&reader, "v6", false);
    assert_eq!(fresh.stores, 0);
    assert_eq!(fresh.reused_bytes, 0);
    assert_eq!(fresh.shared_bytes, 0);

    // A changed dependency must immediately fail the old assertion.
    let sum_v2 = write_vendored_dep(&ws, "dep-v2", 2);
    assert_ne!(sum_v1, sum_v2);
    let (res, out) = run(&exec, &analyze(&exec));
    assert_ne!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("dep=dep-v2"), "{out}");
    assert!(exec.rustc_cache_stats().stores > clean.stores);

    write_app_lib(&ws, "v7", "dep-v2", sum_v2, false);
    let (res, out) = run(&exec, &analyze(&exec));
    assert!(!res.cache_hit);
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("dep_check_v7"), "{out}");
    assert!(exec.rustc_cache_stats().hits > clean.hits);
}
