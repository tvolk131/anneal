//! End-to-end tests for Anneal's split shared store (`store/` shared across
//! repositories, `local/` per repository), concurrent `LOCK_SH`/`LOCK_EX`
//! locking, bidirectional CoW cloning in `anneal-rustc-wrapper`, and warm-tree
//! expiry (`--warm-max-age-days`).

mod common;

use common::require_rustc_wrapper;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

fn anneal_with_shared_store(root: &Path, shared_store: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    // CI turns on clean macro verification, which bypasses the reuse under test.
    cmd.env_remove("CI")
        .env("ANNEAL_STORE_DIR", shared_store)
        .env("ANNEAL_RUSTC_WRAPPER", require_rustc_wrapper());
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

fn make_rust_repo(root: &Path, pkg: &str, bin_name: &str) {
    let ws = root.join(pkg);
    let dep_src = ws.join("vendor/shared_core/src");
    fs::create_dir_all(&dep_src).unwrap();
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::create_dir_all(ws.join(".cargo")).unwrap();

    fs::write(
        ws.join("vendor/shared_core/Cargo.toml"),
        "[package]\nname = \"shared_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dep_src.join("lib.rs"),
        "pub fn double(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("vendor/shared_core/.cargo-checksum.json"),
        r#"{"files":{}}"#,
    )
    .unwrap();
    fs::write(
        ws.join(".cargo/config.toml"),
        "[source.crates-io]\nreplace-with = \"vendored-sources\"\n\n\
         [source.vendored-sources]\ndirectory = \"vendor\"\n",
    )
    .unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{bin_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nshared_core = \"0.1.0\"\n"
        ),
    )
    .unwrap();
    fs::write(
        ws.join("src/main.rs"),
        format!("fn main() {{ println!(\"{bin_name}:{{}}\", shared_core::double(21)); }}\n"),
    )
    .unwrap();
    fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    generate_lockfile(&ws);
}

fn generate_lockfile(ws: &Path) {
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(ws)
        .output()
        .expect("cargo generate-lockfile");
    assert!(
        lock.status.success(),
        "cargo generate-lockfile failed:\n{}",
        String::from_utf8_lossy(&lock.stderr)
    );
}

fn make_macro_repo(root: &Path) -> PathBuf {
    make_rust_repo(root, "app", "app");
    let workspace = root.join("app");
    let reader = workspace.join("vendor/reader");
    fs::create_dir_all(reader.join("src")).unwrap();
    fs::write(reader.join(".cargo-checksum.json"), r#"{"files":{}}"#).unwrap();
    fs::write(reader.join("Cargo.toml"),
        "[package]\nname = \"reader\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
    ).unwrap();
    fs::write(
        reader.join("src/lib.rs"),
        r#"
        #[proc_macro]
        pub fn schema(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            let value = std::fs::read_to_string(format!("{dir}/../../schema.txt")).unwrap();
            format!("{value:?}").parse().unwrap()
        }
    "#,
    )
    .unwrap();
    fs::write(workspace.join("vendor/shared_core/Cargo.toml"),
        "[package]\nname = \"shared_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nreader = \"0.1.0\"\n",
    ).unwrap();
    fs::write(
        workspace.join("vendor/shared_core/src/lib.rs"),
        "pub fn schema() -> &'static str { reader::schema!() }",
    )
    .unwrap();
    fs::write(
        workspace.join("src/main.rs"),
        r#"fn main() { println!("ran-{}", shared_core::schema()); }"#,
    )
    .unwrap();
    generate_lockfile(&workspace);
    workspace
}

#[test]
fn macro_dedup_compiles_before_sharing_and_respects_input_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("a");
    let second = tmp.path().join("b");
    let store = tmp.path().join("store");
    make_macro_repo(&first);
    make_macro_repo(&second);
    let build = |root: &Path, value: &str, edit: usize, enabled: bool| {
        let workspace = root.join("app");
        fs::write(workspace.join("schema.txt"), value).unwrap();
        // Force the outer action and the conservative macro context to change.
        fs::write(workspace.join("other.txt"), edit.to_string()).unwrap();
        let invoke = |operation| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_anneal"));
            command
                .env("ANNEAL_STORE_DIR", &store)
                .env("ANNEAL_RUSTC_WRAPPER", require_rustc_wrapper())
                .env("ANNEAL_RUSTC_CACHE", "1")
                .env(
                    "ANNEAL_DEDUP_MACRO_OUTPUTS",
                    if enabled { "1" } else { "0" },
                )
                .env("ANNEAL_RUSTC_CACHE_DEBUG", "1")
                .args(["--workspace-root"])
                .arg(root)
                .args([operation, "//app:ws[bin:app]", "--exec-mode", "incremental"]);
            if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
                command.env("ANNEAL_HOST_TOOLCHAINS", "1");
            }
            command.output().unwrap()
        };
        let output = invoke("build");
        assert!(output.status.success(), "{output:?}");
        let run = invoke("run");
        assert!(
            run.status.success()
                && String::from_utf8_lossy(&run.stdout).contains(&format!("ran-{value}")),
            "{run:?}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .any(|line| line.contains("op=skipped")
                    && line.contains("libshared_core-")
                    && line.contains(".rlib")),
            "expected a fresh macro consumer compile: {output:?}"
        );
        stdout.contains("rustc dedup:")
    };
    assert!(!build(&first, "first", 0, false));
    assert!(!build(&first, "first", 1, true));
    let supported =
        cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap() == cow_core::CloneKind::Cloned;
    assert_eq!(build(&second, "first", 2, true), supported);
    #[cfg(target_os = "macos")]
    {
        // Verify actual shared blocks across workspaces, independently of telemetry.
        let library = |root: &Path| {
            let mut dirs = vec![root.join(".anneal/local/warm")];
            while let Some(path) = dirs.pop() {
                for entry in fs::read_dir(path).unwrap() {
                    let entry = entry.unwrap();
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if entry.file_type().unwrap().is_dir() {
                        dirs.push(entry.path());
                    } else if name.starts_with("libshared_core-") && name.ends_with(".rlib") {
                        return entry.path();
                    }
                }
            }
            panic!("missing shared_core library under {}", root.display());
        };
        let a = library(&first);
        let b = library(&second);
        let (allocated, private, id) = cow_core::apfs_allocation(&a).unwrap();
        assert!(allocated > private);
        assert_eq!(id, cow_core::apfs_allocation(&b).unwrap().2);
        assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
    }
    build(&second, "second", 3, true);
    assert!(!build(&second, "first", 4, false));
}

#[test]
fn verify_vendor_macro_inputs_detects_an_omitted_file_before_running_the_binary() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let workspace = make_macro_repo(root);
    let declare = |files: &str| {
        fs::write(
            workspace.join("BUILD"),
            format!("cargo_workspace(name = \"ws\", vendor_proc_macro_inputs = [{files}])\n"),
        )
        .unwrap();
    };
    enum Mode {
        Ci,
        Flag,
        Session,
        Disabled,
    }
    let invoke = |subcommand: &str, mode: Mode| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anneal"));
        command
            .env("ANNEAL_STORE_DIR", "local")
            .env("ANNEAL_RUSTC_WRAPPER", require_rustc_wrapper())
            .env_remove("ANNEAL_VERIFY_MACRO_INPUTS")
            .env(
                "CI",
                if matches!(mode, Mode::Ci | Mode::Disabled) {
                    "true"
                } else {
                    "false"
                },
            )
            .arg("--workspace-root")
            .arg(root)
            .arg(subcommand)
            .arg("//app:ws[bin:app]");
        if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
            command.env("ANNEAL_HOST_TOOLCHAINS", "1");
        }
        if matches!(mode, Mode::Flag) {
            command.arg("--verify-macro-inputs");
        } else {
            command.args(["--exec-mode", "incremental"]);
        }
        match mode {
            Mode::Session => {
                command.env("ANNEAL_VERIFY_MACRO_INPUTS", "1");
            }
            Mode::Disabled => {
                command.env("ANNEAL_VERIFY_MACRO_INPUTS", "0");
            }
            _ => {}
        }
        command.output().unwrap()
    };
    let run = |value: &str, mode: Mode| {
        fs::write(workspace.join("schema.txt"), value).unwrap();
        invoke("run", mode)
    };
    let expect = |output: Output, value: &str| {
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("ran-{value}")),
            "{output:?}"
        );
    };
    declare("");
    let baseline = run("old", Mode::Ci);
    assert!(
        String::from_utf8_lossy(&baseline.stderr).contains("establishing clean baseline"),
        "{baseline:?}"
    );
    expect(baseline, "old");
    let failure = run("new", Mode::Ci);
    assert!(!failure.status.success(), "{failure:?}");
    let diagnostic = String::from_utf8_lossy(&failure.stderr);
    for expected in ["vendor_proc_macro_inputs", "schema.txt", "target/debug/app"] {
        assert!(diagnostic.contains(expected), "{failure:?}");
    }
    assert!(!String::from_utf8_lossy(&failure.stdout).contains("ran-"));
    expect(run("new", Mode::Disabled), "new");
    fs::write(workspace.join("schema.txt"), "previously-cached").unwrap();
    let unchecked = invoke("build", Mode::Disabled);
    assert!(unchecked.status.success(), "{unchecked:?}");
    let cached = invoke("run", Mode::Session);
    assert!(!cached.status.success(), "{cached:?}");
    assert!(
        String::from_utf8_lossy(&cached.stderr).contains("warm and clean builds differ"),
        "{cached:?}"
    );
    expect(invoke("run", Mode::Disabled), "previously-cached");
    fs::remove_file(workspace.join("schema.txt")).unwrap();
    let missing = invoke("run", Mode::Flag);
    assert!(!missing.status.success(), "{missing:?}");
    let diagnostic = String::from_utf8_lossy(&missing.stderr);
    assert!(
        diagnostic.contains("clean build exited") && diagnostic.contains("schema.txt"),
        "{missing:?}"
    );
    assert!(!String::from_utf8_lossy(&missing.stdout).contains("ran-"));
    declare("\"schema.txt\"");
    expect(run("fixed", Mode::Flag), "fixed");
    let fixed = run("changed", Mode::Flag);
    assert!(
        String::from_utf8_lossy(&fixed.stderr).contains("warm and clean outputs match"),
        "{fixed:?}"
    );
    expect(fixed, "changed");
}

#[test]
fn standalone_cli_without_wrapper_rebuilds_proc_macro_consumers() {
    let tmp = tempfile::tempdir().unwrap();
    let cli = tmp.path().join("anneal");
    fs::copy(env!("CARGO_BIN_EXE_anneal"), &cli).unwrap();
    let root = tmp.path().join("repo");
    make_rust_repo(&root, "app", "app");
    let workspace = root.join("app");
    let provider = workspace.join("vendor/shared_core");
    fs::write(provider.join("Cargo.toml"),
        "[package]\nname = \"shared_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nproc-macro = true\n",
    ).unwrap();
    fs::write(
        provider.join("src/lib.rs"),
        r#"
        #[proc_macro]
        pub fn schema(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
            let value = std::fs::read_to_string("schema.txt").unwrap();
            format!("{value:?}").parse().unwrap()
        }
    "#,
    )
    .unwrap();
    fs::write(
        workspace.join("src/main.rs"),
        r#"fn main() { println!("{}", shared_core::schema!()); }"#,
    )
    .unwrap();
    for value in ["before", "after"] {
        fs::write(workspace.join("schema.txt"), value).unwrap();
        let mut command = Command::new(&cli);
        if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
            command.env("ANNEAL_HOST_TOOLCHAINS", "1");
        }
        let result = command
            .env_remove("ANNEAL_RUSTC_WRAPPER")
            .env("ANNEAL_STORE_DIR", "local")
            .arg("--workspace-root")
            .arg(&root)
            .args(["run", "//app:ws[bin:app]", "--exec-mode", "incremental"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8_lossy(&result.stdout)
                .lines()
                .any(|line| line == value),
            "{result:?}"
        );
    }
}

#[test]
fn separate_repos_share_rustc_crates_via_cow_and_prune_warm_without_evicting_shared_cas() {
    let _ = require_rustc_wrapper();
    let tmp = tempfile::tempdir().unwrap();
    let shared_store = tmp.path().join("shared-store");
    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");
    make_rust_repo(&repo_a, "svc_a", "app_a");
    make_rust_repo(&repo_b, "svc_b", "app_b");

    // 1. Build Repo A in Incremental mode (creates per-repo warm target/ in
    //    `repo_a/.anneal/local/warm/` and CoW-clones `shared_core` into `shared-store`).
    let a1 = anneal_with_shared_store(
        &repo_a,
        &shared_store,
        &["build", "//svc_a:ws", "--exec-mode", "incremental"],
    );
    assert!(
        a1.status.success(),
        "repo_a build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&a1.stdout),
        String::from_utf8_lossy(&a1.stderr)
    );
    assert!(
        !repo_a.join(".anneal/store").exists(),
        "split store must not create repo-local .anneal/store"
    );
    assert!(repo_a.join(".anneal/local/warm").exists());

    // 2. Build completely separate Repo B in Incremental mode: its `shared_core`
    //    dependency MUST hit the shared store via `anneal-rustc-wrapper` (and CoW-clone on APFS).
    let b1 = anneal_with_shared_store(
        &repo_b,
        &shared_store,
        &["build", "//svc_b:ws", "--exec-mode", "incremental"],
    );
    let b1_out = String::from_utf8_lossy(&b1.stdout);
    assert!(
        b1.status.success(),
        "repo_b build failed:\nstdout:\n{b1_out}\nstderr:\n{}",
        String::from_utf8_lossy(&b1.stderr)
    );
    assert!(
        compiler_hits(&b1_out) > 0,
        "expected cross-repo rustc cache hit in repo_b; stdout:\n{b1_out}"
    );
    if cfg!(target_os = "macos") {
        assert!(
            b1_out.contains("CoW clone(s)"),
            "expected APFS CoW clones in repo_b; stdout:\n{b1_out}"
        );
    }

    // 3. `anneal cache stats` reports both the shared store and repo-local warm trees.
    let stats = anneal_with_shared_store(&repo_a, &shared_store, &["cache", "stats"]);
    let stats_out = String::from_utf8_lossy(&stats.stdout);
    assert!(stats.status.success());
    assert!(
        stats_out.contains("(shared)") && stats_out.contains("anneal local:"),
        "expected split store stats output; stdout:\n{stats_out}"
    );

    assert!(!stats_out.contains("disk scan"));
    let scan = anneal_with_shared_store(&repo_a, &shared_store, &["cache", "stats", "--physical"]);
    let text = String::from_utf8_lossy(&scan.stdout);
    assert!(
        scan.status.success() && text.contains("hard links counted once"),
        "{scan:?}"
    );
    if cfg!(target_os = "macos") {
        assert!(
            text.contains("APFS estimate") && text.contains("store/warm overlap"),
            "{text}"
        );
    } else {
        assert!(text.contains("physical    unknown"), "{text}");
    }

    // 4. `anneal cache gc --warm-max-age-days 0` frees Repo A's local warm tree
    //    WITHOUT evicting the shared CAS crates!
    let gc = anneal_with_shared_store(
        &repo_a,
        &shared_store,
        &["cache", "gc", "--warm-max-age-days", "0"],
    );
    let gc_out = String::from_utf8_lossy(&gc.stdout);
    assert!(
        gc.status.success(),
        "gc failed:\nstdout:\n{gc_out}\nstderr:\n{}",
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(
        gc_out.contains("1 warm tree(s)"),
        "expected 1 warm tree removed; stdout:\n{gc_out}"
    );
    assert!(
        gc_out.contains("0 action(s)"),
        "warm-only expiry must keep shared store actions intact; stdout:\n{gc_out}"
    );

    // 5. After editing Repo A's main.rs (outer action cache misses, warm dir was pruned),
    //    `shared_core` STILL hits the shared CAS via `anneal-rustc-wrapper`!
    fs::write(
        repo_a.join("svc_a/src/main.rs"),
        "fn main() { println!(\"app_a_v2:{}\", shared_core::double(21)); }\n",
    )
    .unwrap();
    let a2 = anneal_with_shared_store(
        &repo_a,
        &shared_store,
        &["build", "//svc_a:ws", "--exec-mode", "incremental"],
    );
    let a2_out = String::from_utf8_lossy(&a2.stdout);
    assert!(
        a2.status.success(),
        "repo_a rebuild failed:\nstdout:\n{a2_out}\nstderr:\n{}",
        String::from_utf8_lossy(&a2.stderr)
    );
    assert!(
        compiler_hits(&a2_out) > 0,
        "expected instant rustc cache recovery after warm-dir prune; stdout:\n{a2_out}"
    );
}

#[test]
fn separate_repos_build_concurrently_on_shared_store_lock_sh() {
    let tmp = tempfile::tempdir().unwrap();
    let shared_store = tmp.path().join("shared-store");
    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");
    for (repo, tag) in [(&repo_a, "alpha"), (&repo_b, "beta")] {
        fs::create_dir_all(repo.join("pkg")).unwrap();
        fs::write(
            repo.join("pkg/BUILD"),
            format!(
                "genrule(\n\
                 \x20   name = \"gen\",\n\
                 \x20   outs = [\"out.txt\"],\n\
                 \x20   cmd = \"sleep 0.2 && echo {tag} > $(OUTS)\",\n\
                 \x20   deterministic = True,\n\
                 )\n"
            ),
        )
        .unwrap();
    }

    let s1 = shared_store.clone();
    let s2 = shared_store.clone();
    let ra = repo_a.clone();
    let rb = repo_b.clone();
    let t1 = thread::spawn(move || anneal_with_shared_store(&ra, &s1, &["build", "//pkg:gen"]));
    let t2 = thread::spawn(move || anneal_with_shared_store(&rb, &s2, &["build", "//pkg:gen"]));

    let o1 = t1.join().unwrap();
    let o2 = t2.join().unwrap();
    assert!(
        o1.status.success(),
        "repo_a failed:\n{}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "repo_b failed:\n{}",
        String::from_utf8_lossy(&o2.stderr)
    );
}

fn compiler_hits(stdout: &str) -> usize {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("rustc cache: "))
        .and_then(|line| line.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

#[test]
fn concurrent_rustc_misses_recheck_each_workspaces_own_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("store");
    let mut jobs = Vec::new();
    for i in 0..4 {
        let root = tmp.path().join(format!("repo{i}"));
        let bin = format!("app{i}");
        make_rust_repo(&root, "app", &bin);
        // All four wrappers see the same primary source and flags. Only the
        // second-level dep-info hash can distinguish the two include files.
        let src = root.join("app/vendor/shared_core/src");
        fs::write(
            src.join("lib.rs"),
            "pub fn double(x: i32) -> i32 { x * include!(\"factor.rs\") }\n",
        )
        .unwrap();
        let factor = 2 + (i % 2);
        fs::write(src.join("factor.rs"), factor.to_string()).unwrap();
        jobs.push((root, bin, factor));
    }
    let handles: Vec<_> = jobs
        .into_iter()
        .map(|(root, bin, factor)| {
            let shared = shared.clone();
            thread::spawn(move || {
                let build = anneal_with_shared_store(&root, &shared, &["build", "//app:ws"]);
                assert!(build.status.success(), "{build:?}");
                let run = anneal_with_shared_store(&root, &shared, &["run", "//app:ws", "--"]);
                assert!(run.status.success(), "{run:?}");
                let expected = format!("{bin}:{}", factor * 21);
                assert!(
                    String::from_utf8_lossy(&run.stdout)
                        .lines()
                        .any(|s| s == expected),
                    "{run:?}"
                );
                compiler_hits(&String::from_utf8_lossy(&build.stdout))
            })
        })
        .collect();
    let hits: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(
        hits, 2,
        "each distinct include file should compile exactly once"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn mach_o_debug_results_stay_in_their_checkout_while_portable_builds_share() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("store");
    let a = tmp.path().join("copy-a");
    let b = tmp.path().join("copy-b");
    for repo in [&a, &b] {
        make_rust_repo(repo, "svc", "app");
    }
    let build = |root: &Path, debug: &str| {
        if root.join("app").exists() {
            fs::remove_file(root.join("app")).unwrap();
        }
        let result = anneal_with_shared_store(
            root,
            &shared,
            &[
                "--debug-info",
                debug,
                "build",
                "//svc:ws[bin:app]",
                "--json",
                "--out",
                root.join("app").to_str().unwrap(),
            ],
        );
        assert!(result.status.success(), "{result:?}");
        let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        report["summary"]["executed"].as_u64().unwrap()
    };
    assert!(build(&a, "full") > 0);
    let original = fs::read(a.join("app")).unwrap();
    assert!(build(&b, "full") > 0);
    let peer = fs::read(b.join("app")).unwrap();
    let path = a.canonicalize().unwrap();
    let needle = path.as_os_str().as_encoded_bytes();
    assert!(!peer.windows(needle.len()).any(|w| w == needle));
    assert_eq!(build(&a, "full"), 0);
    assert_eq!(fs::read(a.join("app")).unwrap(), original);
    assert!(build(&a, "none") > 0);
    assert_eq!(build(&b, "none"), 0);
    assert_eq!(
        fs::read(a.join("app")).unwrap(),
        fs::read(b.join("app")).unwrap()
    );
}

#[test]
fn selected_test_reuses_only_audited_registry_dependencies() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    make_rust_repo(&root, "app", "app");
    let app = root.join("app");
    fs::write(
        app.join("BUILD"),
        r#"cargo_workspace(name="ws", incremental_tests=True,
        vendor_proc_macro_inputs=["hidden.rs"], reuse_test_dependencies=True)"#,
    )
    .unwrap();
    // Neither script tells Cargo about its extra input. Only the registry
    // script needs a declaration: workspace scripts must run on every edit.
    for (dir, input) in [("", "value.rs"), ("vendor/shared_core", "../../hidden.rs")] {
        fs::write(
            app.join(dir).join("build.rs"),
            format!(
                r#"fn main() {{
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=VALUE={{}}", std::fs::read_to_string("{input}").unwrap());
        }}"#
            ),
        )
        .unwrap();
    }
    fs::write(
        app.join("vendor/shared_core/src/lib.rs"),
        r#"pub const READ: &str = env!("VALUE");"#,
    )
    .unwrap();
    fs::write(
        app.join("src/main.rs"),
        r#"
        fn main() {}
        #[test] fn edited() {
            assert_eq!(env!("VALUE"), "1", "workspace script");
            assert_eq!(shared_core::READ, "A", "registry script");
            for entry in std::fs::read_dir("target/debug/deps").unwrap().flatten() {
                if entry.file_name().to_string_lossy().starts_with("libshared_core-") {
                    std::fs::write(entry.path(), "test mutation").unwrap();
                }
            }
        }
    "#,
    )
    .unwrap();
    let invoke = |value: &str, hidden: &str, case: bool, failure: Option<&str>| {
        fs::write(app.join("value.rs"), value).unwrap();
        fs::write(app.join("hidden.rs"), hidden).unwrap();
        let mut args = vec![
            "test",
            "//app:ws[test:bin:app:app]",
            "--exec-mode",
            "incremental",
            "--json",
            "-v",
        ];
        if case {
            args.extend(["--case", "edited"]);
        }
        let output = anneal_with_shared_store(&root, &store, &args);
        assert_eq!(
            output.status.code(),
            Some(i32::from(failure.is_some())),
            "{output:?}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let test = &report["actions"][0];
        assert_eq!(test["cache"], "none", "{report}");
        if let Some(needle) = failure {
            assert!(
                test["message"].as_str().unwrap().contains(needle),
                "{report}"
            );
        }
        if value == "2" {
            // Cargo reruns the script and the wrapper reuses its executable.
            assert_eq!(report["rustc"]["workspace_test_hits"], 1, "{report}");
        }
        test["cargo_test"]["state"].as_str().unwrap().to_owned()
    };
    let cloned =
        cow_core::probe_cow_support(tmp.path(), tmp.path()).unwrap() == cow_core::CloneKind::Cloned;
    let edited = if cloned {
        "dependencies"
    } else {
        "incremental"
    };
    assert_eq!(invoke("1", "A", false, None), "cold");
    assert_eq!(invoke("2", "A", true, Some("workspace script")), edited);
    // Revert the bytes and switch the case filter to avoid a verdict hit.
    assert_eq!(invoke("1", "A", true, None), edited);
    assert_eq!(invoke("1", "B", true, Some("registry script")), "cold");
}

#[test]
fn selected_test_workspace_cache_checks_modules_and_build_script_includes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let store = tmp.path().join("store");
    make_rust_repo(&root, "app", "app");
    let app = root.join("app");
    fs::write(
        app.join("BUILD"),
        r#"cargo_workspace(name="ws", incremental_tests=True,
        vendor_proc_macro_inputs=[], reuse_test_dependencies=True)"#,
    )
    .unwrap();
    fs::write(
        app.join("build.rs"),
        r#"fn main() {
        println!("cargo:rustc-env=VALUE={}", include_str!("script.rs"));
    }"#,
    )
    .unwrap();
    fs::write(app.join("script.rs"), "1").unwrap();
    fs::write(app.join("src/lib.rs"), "mod inner; pub use inner::VALUE;").unwrap();
    let module = app.join("src/inner.rs");
    fs::write(&module, "pub const VALUE: u8 = 1;").unwrap();
    let invoke = |n, error: Option<&str>| {
        fs::write(
            app.join("src/main.rs"),
            format!(
                r#"fn main() {{}}
            #[test] fn check() {{
                assert_eq!(env!("VALUE"), "1", "included script {n}");
                assert_eq!(app::VALUE, 1, "library module {n}");
            }}"#
            ),
        )
        .unwrap();
        let output = anneal_with_shared_store(
            &root,
            &store,
            &[
                "test",
                "//app:ws[test:bin:app:app]",
                "--exec-mode",
                "incremental",
                "--json",
                "-v",
            ],
        );
        assert_eq!(output.status.success(), error.is_none(), "{output:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        if let Some(needle) = error {
            assert!(report.to_string().contains(needle), "{report}");
        }
        report
    };
    invoke(1, None);
    let reused = invoke(2, None);
    // Both the script executable and the library come from the wrapper.
    assert_eq!(reused["rustc"]["workspace_test_hits"], 2, "{reused}");
    let verified = anneal_with_shared_store(
        &root,
        &store,
        &[
            "test",
            "//app:ws[test:bin:app:app]",
            "--exec-mode",
            "incremental",
            "--verify-macro-inputs",
            "--json",
        ],
    );
    assert!(verified.status.success(), "{verified:?}");
    let report: serde_json::Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(report["rustc"]["hits"], 0, "{report}");
    assert_eq!(report["actions"][0]["cache"], "none", "{report}");
    fs::write(&module, "pub const VALUE: u8 = 2;").unwrap();
    invoke(3, Some("library module 3"));
    fs::write(&module, "pub const VALUE: u8 = 1;").unwrap();
    invoke(4, None);
    fs::write(app.join("script.rs"), "2").unwrap();
    invoke(5, Some("included script 5"));
    fs::create_dir(app.join("src/inner")).unwrap();
    fs::copy(&module, app.join("src/inner/mod.rs")).unwrap();
    invoke(6, Some("E0761"));
}

#[test]
fn a_nested_workspace_wrapper_receives_rustc_and_tracks_its_own_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let store = tmp.path().join("store");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"#![allow(unexpected_cfgs)]
        #[cfg(changed_wrapper)] compile_error!("changed wrapper was executed");"#,
    )
    .unwrap();
    generate_lockfile(&root);
    // A tree preserves executable mode and the script uses the sandbox's sh.
    fs::write(root.join("BUILD"), r##"
genrule(name="tools", srcs=["wrapper.in"], out_dirs=["tools"],
        cmd="mkdir -p tools && echo \"#!$(command -v sh)\" > tools/compiler && cat wrapper.in >> tools/compiler && chmod +x tools/compiler",
        deterministic=True)
cargo_workspace(name="probe", data={"//:tools":"tools"},
                env={"RUSTC_WORKSPACE_WRAPPER":"./tools/compiler"})
"##).unwrap();
    let build = |script: &str| {
        fs::write(root.join("wrapper.in"), script).unwrap();
        let out = anneal_with_shared_store(
            &root,
            &store,
            &[
                "--exec-mode",
                "hermetic",
                "--debug-info",
                "none",
                "build",
                "//:probe",
                "--json",
            ],
        );
        let report: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        assert_eq!(report["rustc"]["hits"], 0, "{report}");
        assert_eq!(report["rustc"]["stores"], 0, "{report}");
        (out.status.success(), report)
    };
    let (ok, before) = build(r#"exec "$@""#);
    assert!(ok, "{before}");
    let (ok, after) = build(r#"exec "$@" --cfg changed_wrapper"#);
    assert!(
        !ok && after.to_string().contains("changed wrapper was executed"),
        "{after}"
    );
}
