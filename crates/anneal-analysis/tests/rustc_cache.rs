//! End-to-end tests for Anneal's CAS- and remote-cache-backed `RUSTC_WRAPPER`
//! compiler cache (`anneal-rustc-wrapper` + `RustcCacheServer`).
//!
//! Proves:
//! 1. Two completely independent `cargo_workspace` targets (`//svc_a:ws` and
//!    `//svc_b:ws`) share compiled vendored dependency crates through Anneal's
//!    CAS in `ExecMode::Hermetic` (private `target/`, zero `.cargo-lock`
//!    serialization, full parallelism).
//! 2. Two-level `.d` dep-info keying catches edits to `mod` submodules and
//!    `include_str!` data files.
//! 3. Under Linux `Enforced` isolation, compiled crates promote to the remote
//!    cache and hydrate a brand-new cold executor even when the outer
//!    `cargo_workspace` action cache misses (e.g. a 1-line leaf edit or a
//!    different workspace).

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, ExecMode, Label, OptLevel, Platform};
use anneal_exec::{
    prime_snapshot, verify_correctness_neutral, Executor, LocalExecutor, RemoteCacheConfig,
};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn hermetic_debug_config() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            exec_mode: ExecMode::Hermetic,
            ..Default::default()
        },
    )
}

/// Ensure `anneal-rustc-wrapper` exists alongside test executables (in `target/<profile>/`).
fn wrapper_bin_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let mut cur = exe.parent();
    for _ in 0..5 {
        if let Some(dir) = cur {
            let candidate = dir.join("anneal-rustc-wrapper");
            if candidate.is_file() {
                return candidate;
            }
            cur = dir.parent();
        }
    }
    panic!(
        "anneal-rustc-wrapper binary missing above `{}` — run `cargo build -p anneal-rustc-wrapper` first",
        exe.display()
    );
}

/// Populate a vendored crates.io package (`shared_math` and `shared_fmt`) inside `ws/vendor/`.
fn write_vendored_deps(ws: &Path, sub_val: &str, data_val: &str) {
    let math_src = ws.join("vendor/shared_math/src");
    fs::create_dir_all(&math_src).unwrap();
    fs::write(
        ws.join("vendor/shared_math/Cargo.toml"),
        "[package]\nname = \"shared_math\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        math_src.join("lib.rs"),
        "mod sub;\n\
         const TAG: &str = include_str!(\"data.txt\");\n\
         pub fn compute(x: i32) -> i32 { x + sub::offset() }\n\
         pub fn tag() -> &'static str { TAG.trim() }\n",
    )
    .unwrap();
    fs::write(
        math_src.join("sub.rs"),
        format!("pub fn offset() -> i32 {{ {sub_val} }}\n"),
    )
    .unwrap();
    fs::write(math_src.join("data.txt"), format!("{data_val}\n")).unwrap();
    fs::write(
        ws.join("vendor/shared_math/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    )
    .unwrap();

    let fmt_src = ws.join("vendor/shared_fmt/src");
    fs::create_dir_all(&fmt_src).unwrap();
    fs::write(
        ws.join("vendor/shared_fmt/Cargo.toml"),
        "[package]\nname = \"shared_fmt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nshared_math = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        fmt_src.join("lib.rs"),
        "pub fn render(label: &str, n: i32) -> String {\n\
             format!(\"{label}:{}:{}\", shared_math::tag(), shared_math::compute(n))\n\
         }\n",
    )
    .unwrap();
    fs::write(
        ws.join("vendor/shared_fmt/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    )
    .unwrap();

    fs::create_dir_all(ws.join(".cargo")).unwrap();
    fs::write(
        ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();
}

/// Create a standalone vendored Cargo workspace `pkg_name` with binary `bin_name`.
fn make_vendored_service_workspace(
    root: &Path,
    pkg_name: &str,
    bin_name: &str,
    sub_val: &str,
    data_val: &str,
) {
    let ws = root.join(pkg_name);
    fs::create_dir_all(ws.join("src")).unwrap();
    write_vendored_deps(&ws, sub_val, data_val);

    fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{bin_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nshared_fmt = \"0.1.0\"\n"
        ),
    )
    .unwrap();
    fs::write(
        ws.join("src/main.rs"),
        format!(
            "fn main() {{\n\
                 println!(\"{{}}\", shared_fmt::render(\"{bin_name}\", 10));\n\
             }}\n"
        ),
    )
    .unwrap();
    fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    generate_lockfile(&ws);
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

fn build_workspace_bin(
    exec: &LocalExecutor,
    root: &Path,
    pkg: &str,
    bin_name: &str,
) -> (anneal_core::Digest, Vec<u8>) {
    let registry = builtin_rules();
    let graph = load_package(root, pkg, &registry).unwrap();
    let cfg = hermetic_debug_config();
    let label = Label::parse(&format!("//{pkg}:ws")).unwrap();
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();
    let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_host_toolchains(host_fallback)
        .analyze(&label)
        .unwrap();
    let actions = anneal_analysis::demanded_actions(&analyzed, &label, false);
    let results = exec.execute_graph(&actions).unwrap();
    for (a, r) in actions.iter().zip(&results) {
        assert!(
            r.success(),
            "action `{}` failed: {:?}",
            a.name(),
            r.failure_output
        );
    }
    let build_idx = actions
        .iter()
        .position(|a| a.name().starts_with("cargo_workspace build"))
        .expect("build action");
    let out_key = format!("target/debug/{bin_name}");
    let digest = *results[build_idx]
        .outputs
        .get(&out_key)
        .unwrap_or_else(|| panic!("missing output {out_key}"));
    let bytes = exec.cas().get(&digest).unwrap().unwrap();
    (digest, bytes)
}

fn run_binary_bytes(bytes: &[u8]) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    fs::write(&bin, bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A concurrent fork in another test can briefly inherit fs::write's
    // descriptor until exec closes it. Only retry a refused spawn, never a
    // binary that actually ran (its output is the correctness check).
    let mut command = Command::new(&bin);
    let mut result = command.output();
    for delay_ms in [1, 2, 4, 8, 16, 32] {
        if !matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy) {
            break;
        }
        thread::sleep(Duration::from_millis(delay_ms));
        result = command.output();
    }
    let out = result.expect("exec built binary");
    assert!(
        out.status.success(),
        "binary failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn crates_io_graph_matches_clean_builds_across_edits_revert_and_snapshot_restore() {
    if std::env::var("ANNEAL_NETWORK_TESTS").as_deref() != Ok("1") {
        eprintln!("skipping: set ANNEAL_NETWORK_TESTS=1 to fetch the pinned crates.io graph");
        return;
    }
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let workspace = root.join("ws");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cargo-external");
    fs::create_dir_all(workspace.join("src")).unwrap();
    for file in [
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        "src/lib.rs",
        "src/main.rs",
    ] {
        fs::copy(fixture.join(file), workspace.join(file)).unwrap();
    }
    fs::write(
        workspace.join("BUILD"),
        "cargo_workspace(name = \"ws\", vendor_proc_macro_inputs = [])\n",
    )
    .unwrap();
    let exec = LocalExecutor::new(root.join(".anneal"))
        .unwrap()
        .record_timings();
    let registry = builtin_rules();
    let label = Label::parse("//ws:ws").unwrap();
    let config = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let analyze = |revision: &str, name: &str| {
        fs::write(workspace.join("revision.txt"), revision).unwrap();
        fs::write(workspace.join("entry.toml"), format!("name = \"{name}\"\n")).unwrap();
        let graph = load_package(root, "ws", &registry).unwrap();
        let analyzed = Analyzer::new(&graph, &registry, &config, root, exec.cas())
            .analyze(&label)
            .unwrap();
        anneal_analysis::demanded_actions(&analyzed, &label, false)
    };
    let initial = analyze("1", "alpha");
    let build = initial
        .iter()
        .position(|action| action.name().starts_with("cargo_workspace build"))
        .unwrap();
    let fetches = initial
        .iter()
        .filter(|action| action.fetch_url().is_some())
        .count();
    assert_eq!(fetches, 34);
    let results = exec.execute_graph(&initial).unwrap();
    for (action, result) in initial.iter().zip(&results) {
        assert!(
            result.success(),
            "{}: {:?}",
            action.name(),
            result.failure_output
        );
    }
    let primed = exec.rustc_cache_stats();
    eprintln!("{fetches} crates.io packages, populated: {primed:?}");
    assert!(
        primed.stores >= 20,
        "compiler cache did not populate: {primed:?}"
    );
    let graph = load_package(root, "ws", &registry).unwrap();
    let analyzed = Analyzer::new(&graph, &registry, &config, root, exec.cas())
        .analyze(&label)
        .unwrap();
    // Direct warm runs bypass the scheduler. Resolve their immutable package
    // inputs against this fixture's unchanged lockfile, just as the graph did.
    let resolved = |mut action: anneal_action::Action| {
        action
            .resolve_outputs_with(|producer, name| {
                initial
                    .iter()
                    .zip(&results)
                    .find(|(a, _)| a.name() == producer)
                    .and_then(|(_, r)| r.outputs.get(name).copied())
            })
            .unwrap();
        action
    };
    let tests = analyzed
        .actions()
        .find(|action| action.name().starts_with("cargo_workspace test-compile"))
        .unwrap();
    let tests = &resolved(tests.clone());
    exec.take_timings();
    let compiled = exec.run_warm_uncached(tests, false).unwrap();
    assert!(compiled.success(), "{:?}", compiled.failure_output);
    let after_tests = exec.rustc_cache_stats();
    assert!(after_tests.skipped - primed.skipped <= 2);
    let rebuilt = exec
        .run_warm_uncached(&resolved(initial[build].clone()), false)
        .unwrap();
    assert!(rebuilt.success(), "{:?}", rebuilt.failure_output);
    assert_eq!(rebuilt.outputs, results[build].outputs);
    assert_eq!(
        exec.rustc_cache_stats(),
        after_tests,
        "switching back to build recompiled unchanged dependencies"
    );
    eprintln!("build to tests and back: {:?}", exec.take_timings());
    let mut states = Vec::new();
    exec.take_timings();
    for (revision, name) in [
        ("1", "alpha"),
        ("2", "alpha"),
        ("2", "bravo"),
        ("1", "alpha"),
    ] {
        let action = analyze(revision, name)
            .into_iter()
            .find(|action| action.name() == initial[build].name())
            .unwrap();
        let action = resolved(action);
        let before = exec.rustc_cache_stats();
        let result = exec.run_warm_uncached(&action, false).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        assert_eq!(result.outputs.len(), 2);
        let binary = exec
            .cas()
            .get(&result.outputs["target/debug/report"])
            .unwrap()
            .unwrap();
        let digest = anneal_core::Digest::of(name.as_bytes()).to_hex();
        assert_eq!(
            run_binary_bytes(&binary),
            format!("{revision}:{{\"name\":\"{name}\"}}:{digest}")
        );
        eprintln!(
            "warm {revision}/{name}: {:?}, {:?}",
            exec.rustc_cache_stats(),
            exec.take_timings()
        );
        // Any input change recompiles this package's build script, library
        // and binary. Nothing vendored may join them.
        let after = exec.rustc_cache_stats();
        assert!(
            after.skipped - before.skipped <= 3,
            "an unrelated edit rebuilt vendored macro consumers: {before:?} -> {after:?}"
        );
        assert_eq!(
            after.misses, before.misses,
            "an edit rebuilt vendored crates"
        );
        states.push((action, result.outputs));
    }
    assert_eq!(states[0].1, results[build].outputs);
    assert_eq!(states[0].1, states[3].1);
    let before = exec.rustc_cache_stats();
    let snapshot = prime_snapshot(&exec, &states[0].0).unwrap();
    assert!(snapshot.success(), "{:?}", snapshot.failure_output);
    let hits = exec.rustc_cache_stats().hits - before.hits;
    eprintln!("cross-sandbox hits: {hits}");
    assert!(
        hits >= 20,
        "expected cross-sandbox dependency reuse, got {hits} hits"
    );
    let report = verify_correctness_neutral(&exec, &states[1].0).unwrap();
    for outputs in [&report.cold, &report.warm] {
        let binary = exec
            .cas()
            .get(&outputs["target/debug/report"])
            .unwrap()
            .unwrap();
        assert!(
            run_binary_bytes(&binary).starts_with("2:"),
            "stale generated revision after snapshot restore"
        );
    }
    assert!(
        report.is_neutral(),
        "snapshot mismatch: {:?}",
        report.divergences()
    );
    for (action, outputs) in &states[..3] {
        let before = exec.rustc_cache_stats();
        let cold = exec.run_warm_uncached(action, true).unwrap();
        assert!(cold.success(), "{:?}", cold.failure_output);
        assert_eq!(
            exec.rustc_cache_stats(),
            before,
            "cold build used the compiler cache"
        );
        assert_eq!(&cold.outputs, outputs);
    }
    let cold_tests = exec.run_warm_uncached(tests, true).unwrap();
    assert!(cold_tests.success(), "{:?}", cold_tests.failure_output);
    assert_eq!(compiled.outputs, cold_tests.outputs);
    let verified = exec
        .verify_macro_inputs(true)
        .execute(&states[1].0)
        .unwrap();
    assert!(!verified.cache_hit);
    assert_eq!(verified.outputs, states[1].1);
}

#[test]
fn cross_workspace_vendored_crates_hit_rustc_cache_in_hermetic_mode() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Two completely independent Cargo workspaces (`//svc_a:ws` and `//svc_b:ws`)
    // that happen to share two vendored dependency crates (`shared_math`, `shared_fmt`).
    make_vendored_service_workspace(root, "svc_a", "service_a", "5", "alpha");
    make_vendored_service_workspace(root, "svc_b", "service_b", "5", "alpha");

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    // 1. Build `//svc_a:ws` cold in Hermetic mode: compiles & stores shared_math + shared_fmt.
    let (_da, bytes_a) = build_workspace_bin(&exec, root, "svc_a", "service_a");
    assert_eq!(run_binary_bytes(&bytes_a), "service_a:alpha:15");
    let after_a = exec.rustc_cache_stats();
    assert!(
        after_a.stores >= 2,
        "expected >= 2 crate compilations stored by svc_a, got {after_a:?}"
    );

    // 2. Build `//svc_b:ws` cold in Hermetic mode (separate workspace, empty private `target/`):
    //    `shared_math` and `shared_fmt` MUST hit the rustc cache from `svc_a`!
    let (_db, bytes_b) = build_workspace_bin(&exec, root, "svc_b", "service_b");
    assert_eq!(run_binary_bytes(&bytes_b), "service_b:alpha:15");
    let after_b = exec.rustc_cache_stats();
    assert!(
        after_b.hits >= 2,
        "expected >= 2 cross-workspace rustc cache hits on svc_b, got {after_b:?}"
    );

    // 3. Correctness check against cache-disabled build in a fresh store.
    let cold_store = tempfile::tempdir().unwrap();
    let cold_exec = LocalExecutor::new(cold_store.path().join(".anneal"))
        .unwrap()
        .rustc_cache(false);
    let (_db_cold, bytes_b_cold) = build_workspace_bin(&cold_exec, root, "svc_b", "service_b");
    assert_eq!(cold_exec.rustc_cache_stats(), Default::default());
    assert_eq!(run_binary_bytes(&bytes_b_cold), "service_b:alpha:15");
}

#[test]
fn proc_macro_direct_reads_follow_edits_and_reverts() {
    check_macro_reuse(false, true, "");
}

#[test]
fn proc_macro_reexport_reads_follow_edits_and_reverts() {
    check_macro_reuse(true, true, "");
}

#[test]
fn proc_macro_reexport_warm_fingerprints_without_compiler_cache() {
    check_macro_reuse(true, false, "");
}

#[test]
fn proc_macro_vendor_declaration_keeps_local_reexports_fully_tracked() {
    check_macro_reuse(true, true, ", vendor_proc_macro_inputs = []");
}

#[test]
fn explicit_macro_inputs_skip_unrelated_edits_and_track_reexports() {
    check_macro_reuse(true, true, r#", proc_macro_inputs = ["schema.txt"]"#);
}

#[test]
fn clean_verification_rejects_missing_workspace_macro_reads() {
    check_macro_reuse(true, true, ", proc_macro_inputs = []");
}

fn check_macro_reuse(reexport: bool, compiler_cache: bool, policy: &str) {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let workspace = root.join("app");
    let macros = workspace.join("macros");
    fs::create_dir_all(macros.join("src")).unwrap();
    fs::write(
        macros.join("Cargo.toml"),
        "[package]\nname = \"reader\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
    ).unwrap();
    fs::write(
        macros.join("src/lib.rs"),
        r#"
        use proc_macro::TokenStream;
        #[proc_macro]
        pub fn read_schema(_: TokenStream) -> TokenStream {
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let value = std::fs::read_to_string(format!("{dir}/schema.txt")).unwrap();
            let prefix = std::env::var("SCHEMA_PREFIX").unwrap();
            format!("{:?}", prefix + &value).parse().unwrap()
        }
    "#,
    )
    .unwrap();
    let dependency = if reexport {
        let facade = workspace.join("facade");
        fs::create_dir_all(facade.join("src")).unwrap();
        fs::write(facade.join("Cargo.toml"),
            "[package]\nname = \"facade\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nreader = { path = \"../macros\" }\n",
        ).unwrap();
        fs::write(facade.join("src/lib.rs"), "pub use reader::read_schema;").unwrap();
        "facade"
    } else {
        "macros"
    };
    fs::create_dir_all(workspace.join("src")).unwrap();
    let package = if reexport { "facade" } else { "reader" };
    fs::write(workspace.join("Cargo.toml"), format!(
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\napi = {{ package = \"{package}\", path = \"{dependency}\" }}\n"
    )).unwrap();
    fs::write(
        workspace.join("src/main.rs"),
        r#"fn main() { println!("{}", api::read_schema!()); }"#,
    )
    .unwrap();
    generate_lockfile(&workspace);
    let exec = LocalExecutor::new(root.join(".anneal"))
        .unwrap()
        .rustc_cache(compiler_cache);
    let registry = builtin_rules();
    let config = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let analyze = |value: &str, prefix: &str| {
        fs::write(
            workspace.join("BUILD"),
            format!("cargo_workspace(name = \"ws\", env = {{\"SCHEMA_PREFIX\": \"{prefix}\"}}{policy})\n"),
        )
        .unwrap();
        fs::write(workspace.join("schema.txt"), value).unwrap();
        let graph = load_package(root, "app", &registry).unwrap();
        Analyzer::new(&graph, &registry, &config, root, exec.cas())
            .with_host_toolchains(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none())
            .analyze(&Label::parse("//app:ws").unwrap())
            .unwrap()
            .actions()
            .find(|action| action.name().starts_with("cargo_workspace build"))
            .unwrap()
            .clone()
    };
    let old = analyze("old", "");
    fs::write(workspace.join("README.md"), "notes").unwrap();
    let unrelated = analyze("old", "");
    let new = analyze("new", "");
    if policy == ", proc_macro_inputs = []" {
        let verifying = exec.verify_macro_inputs(true);
        assert!(verifying.execute(&old).unwrap().success());
        let error = verifying.execute(&new).unwrap_err().to_string();
        assert!(
            error.contains("schema.txt") && error.contains("Check proc_macro_inputs"),
            "{error}"
        );
        return;
    }
    let env_edit = analyze("new", "env-");
    let run = |action, fresh| {
        let result = exec.run_warm_uncached(action, fresh).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        let binary = exec
            .cas()
            .get(&result.outputs["target/debug/app"])
            .unwrap()
            .unwrap();
        (run_binary_bytes(&binary), result.outputs)
    };
    assert_eq!(run(&old, false).0, "old");
    let initial = exec.rustc_cache_stats();
    assert_eq!(run(&old, false).0, "old");
    assert_eq!(
        exec.rustc_cache_stats(),
        initial,
        "unchanged macro consumers rebuilt"
    );
    if policy.starts_with(", proc_macro_inputs") {
        assert_eq!(run(&unrelated, false).0, "old");
        assert_eq!(
            exec.rustc_cache_stats(),
            initial,
            "unrelated edit launched rustc"
        );
    }
    let edited = run(&new, false);
    assert_eq!(edited.0, "new", "warm edit: {:?}", exec.rustc_cache_stats());
    if compiler_cache {
        let stats = exec.rustc_cache_stats();
        assert!(stats.skipped > initial.skipped);
        assert_eq!(stats.stores, initial.stores);
        assert_eq!(stats.hits, initial.hits);
    }
    let prefixed = run(&env_edit, false);
    assert_eq!(prefixed.0, "env-new");
    let reverted = run(&old, false);
    assert_eq!(reverted.0, "old");
    assert_eq!(edited, run(&new, true));
    assert_eq!(prefixed, run(&env_edit, true));
    assert_eq!(reverted, run(&old, true));
    assert!(prime_snapshot(&exec, &old).unwrap().success());
    let report = verify_correctness_neutral(&exec, &new).unwrap();
    assert!(report.is_neutral(), "snapshot: {:?}", report.divergences());
}

#[test]
fn proc_macro_vendored_consumer_reads_current_workspace_and_environment() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    for (service, value) in [("one", "red"), ("two", "sky")] {
        make_vendored_service_workspace(root, service, service, "5", "alpha");
        let workspace = root.join(service);
        let reader = workspace.join("vendor/reader");
        fs::create_dir_all(reader.join("src")).unwrap();
        fs::write(reader.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
        fs::write(reader.join("Cargo.toml"),
            "[package]\nname = \"reader\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
        ).unwrap();
        fs::write(
            reader.join("src/lib.rs"),
            r#"
            use proc_macro::TokenStream;
            #[proc_macro]
            pub fn expand(_: TokenStream) -> TokenStream {
                let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                let value = std::fs::read_to_string(format!("{dir}/../../schema.txt")).unwrap();
                format!("({value:?}, {dir:?})").parse().unwrap()
            }
        "#,
        )
        .unwrap();
        fs::write(workspace.join("vendor/shared_fmt/Cargo.toml"),
            "[package]\nname = \"shared_fmt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nreader = \"0.1.0\"\n",
        ).unwrap();
        fs::write(
            workspace.join("vendor/shared_fmt/src/lib.rs"),
            "pub fn expanded() -> (&'static str, &'static str) { reader::expand!() }",
        )
        .unwrap();
        fs::write(
            workspace.join("src/main.rs"),
            r#"fn main() {
            let (value, dir) = shared_fmt::expanded();
            assert_eq!(dir, concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/shared_fmt"));
            println!("{value}");
        }"#,
        )
        .unwrap();
        fs::write(workspace.join("schema.txt"), value).unwrap();
        generate_lockfile(&workspace);
        let (_, bytes) = build_workspace_bin(&exec, root, service, service);
        assert_eq!(run_binary_bytes(&bytes), value);
    }
    assert!(
        exec.rustc_cache_stats().hits > 0,
        "macro provider should be reusable"
    );
    let registry = builtin_rules();
    let config = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let analyze = |value: &str, note: &str| {
        fs::write(root.join("one/schema.txt"), value).unwrap();
        fs::write(root.join("one/note.txt"), note).unwrap();
        let graph = load_package(root, "one", &registry).unwrap();
        Analyzer::new(&graph, &registry, &config, root, exec.cas())
            .with_host_toolchains(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none())
            .analyze(&Label::parse("//one:ws").unwrap())
            .unwrap()
            .actions()
            .find(|action| action.name().starts_with("cargo_workspace build"))
            .unwrap()
            .clone()
    };
    let run = |action: &anneal_action::Action, fresh, expected: &str| {
        let result = exec.run_warm_uncached(action, fresh).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        let binary = exec
            .cas()
            .get(&result.outputs["target/debug/one"])
            .unwrap()
            .unwrap();
        assert_eq!(run_binary_bytes(&binary), expected);
        result.outputs
    };
    for value in ["one", "two", "one"] {
        run(&analyze(value, "original"), false, value);
    }
    fs::write(
        root.join("one/BUILD"),
        "cargo_workspace(name = \"ws\", vendor_proc_macro_inputs = [\"schema.txt\"])\n",
    )
    .unwrap();
    let baseline = analyze("one", "original");
    let unrelated = analyze("one", "changed");
    let edited = analyze("two", "changed");
    let original = run(&baseline, false, "one");
    let before = exec.rustc_cache_stats();
    assert_eq!(run(&unrelated, false, "one"), original);
    assert_eq!(
        exec.rustc_cache_stats().skipped - before.skipped,
        1,
        "only the local consumer should recompile"
    );
    let updated = run(&edited, false, "two");
    assert_eq!(run(&baseline, false, "one"), original);
    assert_eq!(run(&edited, true, "two"), updated);
    assert_eq!(run(&baseline, true, "one"), original);
    assert!(prime_snapshot(&exec, &baseline).unwrap().success());
    assert!(verify_correctness_neutral(&exec, &edited)
        .unwrap()
        .is_neutral());
    fs::write(root.join("one/BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    run(&analyze("three", "changed"), false, "three");
}

#[test]
fn incremental_unit_test_vendor_macro_persistence_tracks_declared_env_and_hidden_reads() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    make_vendored_service_workspace(root, "app", "app", "5", "alpha");
    let workspace = root.join("app");
    let reader = workspace.join("vendor/reader");
    fs::create_dir_all(reader.join("src")).unwrap();
    fs::write(reader.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(
        reader.join("Cargo.toml"),
        "[package]\nname = \"reader\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\n",
    )
    .unwrap();
    fs::write(
        reader.join("src/lib.rs"),
        r#"
        use proc_macro::TokenStream;
        #[proc_macro]
        pub fn expand(_: TokenStream) -> TokenStream {
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let schema = std::fs::read_to_string(format!("{dir}/../../schema.rs")).unwrap();
            let hidden = std::fs::read_to_string(format!("{dir}/../../hidden.rs")).unwrap();
            let prefix = std::env::var("MACRO_PREFIX").unwrap();
            format!("{:?}", format!("{prefix}:{}:{}", schema.trim(), hidden.trim()))
                .parse()
                .unwrap()
        }
        "#,
    )
    .unwrap();
    fs::write(
        workspace.join("vendor/shared_fmt/Cargo.toml"),
        "[package]\nname = \"shared_fmt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nreader = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        workspace.join("vendor/shared_fmt/src/lib.rs"),
        "pub fn expanded() -> &'static str { reader::expand!() }\n",
    )
    .unwrap();
    fs::write(
        workspace.join("src/main.rs"),
        "fn main() { println!(\"{}\", shared_fmt::expanded()); }\n",
    )
    .unwrap();
    let write_build = |prefix: &str, vendor_inputs: Option<&str>| {
        let policy = vendor_inputs
            .map(|list| format!(", vendor_proc_macro_inputs = {list}"))
            .unwrap_or_default();
        fs::write(
            workspace.join("BUILD"),
            format!(
                "cargo_workspace(name = \"ws\", incremental_tests = True, \
                 env = {{\"MACRO_PREFIX\": \"{prefix}\"}}{policy})\n"
            ),
        )
        .unwrap();
    };
    let write_lib = |rev: &str, expected: &str| {
        fs::write(
            workspace.join("src/lib.rs"),
            format!(
                "pub fn revision() -> &'static str {{ {rev:?} }}\n\
                 #[test]\n\
                 fn macro_check_{rev}() {{\n\
                     assert_eq!(revision(), {rev:?});\n\
                     assert_eq!(\n\
                         shared_fmt::expanded(),\n\
                         {expected:?},\n\
                         \"macro={{}}\",\n\
                         shared_fmt::expanded(),\n\
                     );\n\
                 }}\n"
            ),
        )
        .unwrap();
    };
    fs::write(workspace.join("schema.rs"), "s1\n").unwrap();
    fs::write(workspace.join("hidden.rs"), "h1\n").unwrap();
    write_lib("v1", "p1:s1:h1");
    write_build("p1", Some(r#"["schema.rs", "hidden.rs"]"#));
    generate_lockfile(&workspace);

    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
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
    let analyze = |executor: &LocalExecutor| {
        let graph = load_package(root, "app", &registry).unwrap();
        let analyzed = Analyzer::new(&graph, &registry, &config, root, executor.cas())
            .with_host_toolchains(host_fallback)
            .analyze(&label)
            .unwrap();
        let mut actions = anneal_analysis::demanded_actions(&analyzed, &label, true);
        assert_eq!(actions.len(), 1);
        actions.pop().unwrap()
    };
    let run = |executor: &LocalExecutor, action: &anneal_action::Action| {
        let result = executor.execute(action).unwrap();
        assert!(result.success(), "{:?}", result.failure_output);
        let digest = result.outputs[anneal_exec::TEST_RESULT_OUTPUT];
        let output = String::from_utf8(executor.cas().get(&digest).unwrap().unwrap()).unwrap();
        (result, output)
    };
    let run_cold = || {
        let cold_store = tempfile::tempdir().unwrap();
        let cold_exec = LocalExecutor::new(cold_store.path().join(".anneal"))
            .unwrap()
            .rustc_cache(false)
            .warm_reuse(false);
        let action = analyze(&cold_exec);
        let (res, out) = run(&cold_exec, &action);
        assert_eq!(cold_exec.rustc_cache_stats(), Default::default());
        (res, out)
    };

    // Baseline selected debug unit test with explicit vendor_proc_macro_inputs.
    let baseline = analyze(&exec);
    assert!(baseline.is_test());
    assert_eq!(
        baseline
            .env()
            .get("ANNEAL_INCREMENTAL_TEST")
            .map(String::as_str),
        Some("1")
    );
    assert!(baseline.env().contains_key("ANNEAL_VENDOR_MACRO_INPUTS"));
    let (res, out) = run(&exec, &baseline);
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("macro_check_v1"), "{out}");

    // Unrelated workspace .rs edit still compiles and runs the asserted test.
    let before_rs_edit = exec.rustc_cache_stats();
    write_lib("v2", "p1:s1:h1");
    let (res, out) = run(&exec, &analyze(&exec));
    assert!(!res.cache_hit);
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("macro_check_v2"), "{out}");
    assert!(exec.rustc_cache_stats().vendor_test_hits > before_rs_edit.vendor_test_hits);

    // Declared file edit refreshes vendored macro expansion; failing assertion reflects it.
    fs::write(workspace.join("schema.rs"), "s2\n").unwrap();
    let (res, out) = run(&exec, &analyze(&exec));
    assert_ne!(
        res.test_exit_code,
        Some(0),
        "stale macro after declared file edit: {out}"
    );
    assert!(out.contains("macro=p1:s2:h1"), "{out}");
    let (cold_res, cold_out) = run_cold();
    assert_eq!(cold_res.test_exit_code, res.test_exit_code, "{cold_out}");
    assert!(cold_out.contains("macro=p1:s2:h1"), "{cold_out}");

    write_lib("v2", "p1:s2:h1");
    let (res, out) = run(&exec, &analyze(&exec));
    assert_eq!(res.test_exit_code, Some(0), "{out}");

    // Environment change refreshes vendored macro expansion.
    write_build("p2", Some(r#"["schema.rs", "hidden.rs"]"#));
    let (res, out) = run(&exec, &analyze(&exec));
    assert_ne!(
        res.test_exit_code,
        Some(0),
        "stale macro after env edit: {out}"
    );
    assert!(out.contains("macro=p2:s2:h1"), "{out}");

    write_lib("v2", "p2:s2:h1");
    let (res, out) = run(&exec, &analyze(&exec));
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    let (cold_res, cold_out) = run_cold();
    assert_eq!(cold_res.test_exit_code, Some(0), "{cold_out}");
    assert!(cold_out.contains("macro_check_v2"), "{cold_out}");

    // Without vendor_proc_macro_inputs, full tracking catches undeclared hidden reads.
    write_build("p2", None);
    let undeclared = analyze(&exec);
    assert!(!undeclared.env().contains_key("ANNEAL_VENDOR_MACRO_INPUTS"));
    let (res, out) = run(&exec, &undeclared);
    assert_eq!(res.test_exit_code, Some(0), "{out}");

    fs::write(workspace.join("hidden.rs"), "h2\n").unwrap();
    let (res, out) = run(&exec, &analyze(&exec));
    assert_ne!(
        res.test_exit_code,
        Some(0),
        "undeclared hidden read missed: {out}"
    );
    assert!(out.contains("macro=p2:s2:h2"), "{out}");

    write_lib("v3", "p2:s2:h2");
    let (res, out) = run(&exec, &analyze(&exec));
    assert_eq!(res.test_exit_code, Some(0), "{out}");
    assert!(out.contains("macro_check_v3"), "{out}");
    let (cold_res, cold_out) = run_cold();
    assert_eq!(cold_res.test_exit_code, Some(0), "{cold_out}");
    assert!(cold_out.contains("macro_check_v3"), "{cold_out}");
}

#[test]
fn vendored_env_macro_never_replays_another_sandbox_path() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    for service in ["first", "second"] {
        make_vendored_service_workspace(root, service, service, "5", "alpha");
        let workspace = root.join(service);
        fs::write(
            workspace.join("vendor/shared_fmt/src/lib.rs"),
            r#"pub fn manifest() -> &'static str { env!("CARGO_MANIFEST_DIR") }"#,
        )
        .unwrap();
        fs::write(
            workspace.join("src/main.rs"),
            r#"fn main() {
                let expected = concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/shared_fmt");
                assert_eq!(shared_fmt::manifest(), expected);
                println!("current");
            }"#,
        )
        .unwrap();
        let (_, binary) = build_workspace_bin(&exec, root, service, service);
        assert_eq!(run_binary_bytes(&binary), "current");
    }
    assert!(exec.rustc_cache_stats().hits > 0);
}

#[test]
fn unqualified_link_search_never_reuses_a_changed_native_archive() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();
    for (service, offset) in [("first", 3), ("second", 9)] {
        make_vendored_service_workspace(root, service, service, "5", "alpha");
        let dep = root.join(service).join("vendor/shared_math");
        fs::write(dep.join("build.rs"), r#"fn main() {
            println!("cargo:rustc-link-search={}/native", std::env::var("CARGO_MANIFEST_DIR").unwrap());
            println!("cargo:rustc-link-lib=static=offset");
        }"#).unwrap();
        fs::write(
            dep.join("src/lib.rs"),
            r#"
            extern "C" { fn offset() -> i32; }
            pub fn compute(value: i32) -> i32 { value + unsafe { offset() } }
            pub fn tag() -> &'static str { "native" }
        "#,
        )
        .unwrap();
        fs::create_dir(dep.join("native")).unwrap();
        fs::write(
            root.join("offset.c"),
            format!("int offset(void) {{ return {offset}; }}"),
        )
        .unwrap();
        assert!(Command::new("cc")
            .current_dir(root)
            .args(["-c", "offset.c", "-o", "offset.o"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("ar")
            .current_dir(root)
            .arg("rcs")
            .arg(dep.join("native/liboffset.a"))
            .arg("offset.o")
            .status()
            .unwrap()
            .success());
        let (_, binary) = build_workspace_bin(&exec, root, service, service);
        assert_eq!(
            run_binary_bytes(&binary),
            format!("{service}:native:{}", 10 + offset)
        );
    }
}

#[test]
fn dep_info_invalidation_catches_submodule_and_include_str_edits() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    make_vendored_service_workspace(root, "svc", "svc_bin", "5", "v1");
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let (_, b1) = build_workspace_bin(&exec, root, "svc", "svc_bin");
    assert_eq!(run_binary_bytes(&b1), "svc_bin:v1:15");

    // Edit ONLY `mod sub` (`sub.rs`), leaving `lib.rs` untouched!
    fs::write(
        root.join("svc/vendor/shared_math/src/sub.rs"),
        "pub fn offset() -> i32 { 100 }\n",
    )
    .unwrap();
    let (_, b2) = build_workspace_bin(&exec, root, "svc", "svc_bin");
    assert_eq!(
        run_binary_bytes(&b2),
        "svc_bin:v1:110",
        "editing mod submodule must invalidate K2 dep-info cache key"
    );

    // Edit ONLY `include_str!("data.txt")`, leaving all `.rs` files untouched!
    fs::write(root.join("svc/vendor/shared_math/src/data.txt"), "v2\n").unwrap();
    let (_, b3) = build_workspace_bin(&exec, root, "svc", "svc_bin");
    assert_eq!(
        run_binary_bytes(&b3),
        "svc_bin:v2:110",
        "editing include_str! file must invalidate K2 dep-info cache key"
    );
}

#[test]
fn custom_rustc_env_from_build_script_invalidates_rustc_cache() {
    let _ = wrapper_bin_path();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let make_tagged_ws = |pkg: &str, bin: &str, tag: &str| {
        let ws = root.join(pkg);
        let dep_dir = ws.join("vendor/tagged_dep");
        fs::create_dir_all(dep_dir.join("src")).unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join(".cargo")).unwrap();
        fs::write(
            dep_dir.join("Cargo.toml"),
            "[package]\nname = \"tagged_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            dep_dir.join("build.rs"),
            "fn main() {\n\
                 println!(\"cargo:rerun-if-changed=build_tag.txt\");\n\
                 let tag = std::fs::read_to_string(\"build_tag.txt\").unwrap();\n\
                 println!(\"cargo:rustc-env=CUSTOM_BUILD_TAG={}\", tag.trim());\n\
             }\n",
        )
        .unwrap();
        fs::write(dep_dir.join("build_tag.txt"), format!("{tag}\n")).unwrap();
        fs::write(
            dep_dir.join("src/lib.rs"),
            "pub fn build_tag() -> &'static str { env!(\"CUSTOM_BUILD_TAG\") }\n",
        )
        .unwrap();
        fs::write(dep_dir.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
        fs::write(
            ws.join(".cargo/config.toml"),
            "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
             [source.vendored-sources]\ndirectory = \"vendor\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{bin}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\ntagged_dep = \"0.1.0\"\n"
            ),
        )
        .unwrap();
        fs::write(
            ws.join("src/main.rs"),
            format!("fn main() {{ println!(\"{bin}:{{}}\", tagged_dep::build_tag()); }}\n"),
        )
        .unwrap();
        fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
        let lock = Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&ws)
            .output()
            .expect("cargo generate-lockfile");
        assert!(
            lock.status.success(),
            "cargo generate-lockfile failed:\n{}",
            String::from_utf8_lossy(&lock.stderr)
        );
    };

    make_tagged_ws("svc_a", "app_a", "rev-1");
    make_tagged_ws("svc_b", "app_b", "rev-1");
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    // 1. Cold build of svc_a stores `tagged_dep` compiled with CUSTOM_BUILD_TAG=rev-1.
    let (_, b1) = build_workspace_bin(&exec, root, "svc_a", "app_a");
    assert_eq!(run_binary_bytes(&b1), "app_a:rev-1");

    // 2. Edit ONLY `build_tag.txt` -> `build.rs` emits CUSTOM_BUILD_TAG=rev-2 while
    //    `lib.rs` and `OUT_DIR` are unchanged. Denylist env keying must bust K1!
    fs::write(
        root.join("svc_a/vendor/tagged_dep/build_tag.txt"),
        "rev-2\n",
    )
    .unwrap();
    let (_, b2) = build_workspace_bin(&exec, root, "svc_a", "app_a");
    assert_eq!(
        run_binary_bytes(&b2),
        "app_a:rev-2",
        "cargo:rustc-env=CUSTOM_BUILD_TAG change must invalidate rustc cache key"
    );

    // 3. Independent workspace `svc_b` with CUSTOM_BUILD_TAG=rev-1 still hits the
    //    earlier cached compilation from step 1!
    let hits_before = exec.rustc_cache_stats().hits;
    let (_, b3) = build_workspace_bin(&exec, root, "svc_b", "app_b");
    assert_eq!(run_binary_bytes(&b3), "app_b:rev-1");
    let hits_after = exec.rustc_cache_stats().hits;
    assert!(
        hits_after > hits_before,
        "expected cross-workspace hit on tagged_dep for matching CUSTOM_BUILD_TAG (before={hits_before}, after={hits_after})"
    );
}

// Minimal loopback HTTP CAS server for testing cross-machine remote rustc cache hits.
struct LoopbackCache {
    base_url: String,
    objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackCache {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let objects: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let obs = Arc::clone(&objects);
        let sd = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_http(&mut stream, &obs);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        LoopbackCache {
            base_url: format!("http://{addr}"),
            objects,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for LoopbackCache {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_http(stream: &mut std::net::TcpStream, objects: &Mutex<HashMap<String, Vec<u8>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").to_owned();
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let t = line.trim();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; len];
    if len > 0 {
        let _ = reader.read_exact(&mut body);
    }
    match method {
        "PUT" => {
            objects.lock().unwrap().insert(path, body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
        "HEAD" => {
            let exists = objects.lock().unwrap().contains_key(&path);
            let status = if exists { "200 OK" } else { "404 Not Found" };
            let _ = stream.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
        }
        "GET" => match objects.lock().unwrap().get(&path).cloned() {
            Some(bytes) => {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(&bytes);
            }
            None => {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        },
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
    let _ = stream.flush();
}

#[cfg(target_os = "linux")]
fn write_linux_non_host_anneal_toml(root: &Path) {
    // Declare the container's Rust toolchain as an explicit Tier 2 local root so
    // `is_host_probed()` is false and Linux `bwrap` (`Enforced`) promotes compiled
    // crates to `CacheTier::Promotable` without requiring Nix inside Docker.
    let which = |bin: &str| -> PathBuf {
        let out = Command::new("sh")
            .args(["-c", &format!("command -v {bin}")])
            .output()
            .expect("which");
        assert!(out.status.success(), "{bin} not found");
        let p = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        fs::canonicalize(&p).unwrap_or(p)
    };
    let cargo_bin = which("cargo");
    let rustc_bin = which("rustc");
    let rust_root = cargo_bin
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/usr"))
        .to_path_buf();
    let mut env_lines = String::new();
    for var in ["RUSTUP_HOME", "RUSTUP_TOOLCHAIN"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                env_lines.push_str(&format!("{var} = {:?}\n", v));
            }
        }
    }
    let mut ro_roots = vec![
        "/bin",
        "/usr/bin",
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
        "/usr/libexec",
        "/etc/alternatives",
        "/etc/ld.so.cache",
    ]
    .into_iter()
    .filter(|p| Path::new(p).exists())
    .map(|p| format!("{p:?}"))
    .collect::<Vec<_>>();
    if let Ok(rh) = std::env::var("RUSTUP_HOME") {
        if Path::new(&rh).exists() {
            ro_roots.push(format!("{rh:?}"));
        }
    }
    let toml = format!(
        "[toolchains.rust]\n\
         root = {:?}\n\
         host_abi = \"rust-linker\"\n\
         read_only_roots = [{}]\n\
         [toolchains.rust.tools]\n\
         cargo = {:?}\n\
         rustc = {:?}\n\
         [toolchains.rust.env]\n\
         {env_lines}",
        rust_root,
        ro_roots.join(", "),
        cargo_bin,
        rustc_bin,
    );
    fs::write(root.join("anneal.toml"), toml).unwrap();
}

#[test]
fn cross_machine_remote_rustc_cache_hydrates_cold_executor_on_different_workspace() {
    // Under Linux Enforced + non-host toolchain, compiled crates promote to the
    // remote cache and hydrate a completely cold second executor building a
    // DIFFERENT Cargo workspace (`svc_b` reusing `svc_a`'s vendored deps!).
    // On macOS (`LoudBestEffort`), entries stay Local by trust policy.
    let _ = wrapper_bin_path();
    let server = LoopbackCache::start();
    let tmp1 = tempfile::tempdir().unwrap();
    let tmp2 = tempfile::tempdir().unwrap();
    make_vendored_service_workspace(tmp1.path(), "svc_a", "service_a", "7", "remote");
    make_vendored_service_workspace(tmp2.path(), "svc_b", "service_b", "7", "remote");

    #[cfg(target_os = "linux")]
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        write_linux_non_host_anneal_toml(tmp1.path());
        write_linux_non_host_anneal_toml(tmp2.path());
    }

    let exec1 = LocalExecutor::new(tmp1.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));
    let (_, ba) = build_workspace_bin(&exec1, tmp1.path(), "svc_a", "service_a");
    assert_eq!(run_binary_bytes(&ba), "service_a:remote:17");

    let exec2 = LocalExecutor::new(tmp2.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));
    let (_, bb) = build_workspace_bin(&exec2, tmp2.path(), "svc_b", "service_b");
    assert_eq!(run_binary_bytes(&bb), "service_b:remote:17");

    if cfg!(target_os = "linux") {
        let s2 = exec2.rustc_cache_stats();
        assert!(
            s2.remote_hits >= 2,
            "expected >= 2 remote rustc cache hits on cold Enforced Linux executor, got {s2:?}"
        );
    } else {
        // Under LoudBestEffort (macOS), trust gate keeps rustc cache entries
        // strictly local (zero remote uploads).
        assert_eq!(
            server.objects.lock().unwrap().len(),
            0,
            "non-Enforced rustc cache entries must never upload to remote cache"
        );
    }
}
