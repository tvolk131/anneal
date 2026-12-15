//! Exercise the public CLI across processes and real workspace/store locks.
use anneal_core::Digest;
use anneal_store::Store;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn cli(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .args(args)
        .arg("--json")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn json(out: Output, code: i32) -> Value {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let value: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(value["version"], 1);
    assert_eq!(value["ok"], code == 0);
    value
}

#[test]
fn failed_retry_ignores_cached_failure_and_skips_successes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let suite = |code| {
        fs::write(
            root.join("BUILD"),
            format!(
                r#"
command_test(name="good", cmd="exit 0", deterministic=True)
command_test(name="bad", cmd="echo 'test broken ... FAILED'; exit {code}", deterministic=True)
"#
            ),
        )
        .unwrap()
    };
    let run = |arg, code| json(cli(root, &["test", arg]).output().unwrap(), code);
    suite(1);
    assert_eq!(run("//...", 1)["actions"].as_array().unwrap().len(), 2);
    let retry = run("--failed", 1);
    assert_eq!(retry["actions"].as_array().unwrap().len(), 1);
    let bad = &retry["actions"][0];
    assert_eq!(bad["code"], "test_failed");
    assert_eq!(bad["cache"], "none");
    assert!(bad["action"].as_str().unwrap().contains(":bad"));
    suite(0);
    assert_eq!(run("--failed", 0)["actions"].as_array().unwrap().len(), 1);
    assert_eq!(run("--failed", 0)["actions"], serde_json::json!([]));
    let unsupported = json(cli(root, &["check", "//..."]).output().unwrap(), 2);
    assert_eq!(unsupported["error"]["code"], "command_failed");
}

fn package(root: &Path) {
    fs::write(root.join("BUILD"), "cargo_workspace(name = \"x\")\n").unwrap();
    // No explicit [workspace]. Cargo must not discover the enclosing host manifest.
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='x'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='x'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
}

#[test]
fn cargo_reads_staged_config_without_discovering_host_parents() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir_all(root.join(".cargo")).unwrap();
    package(&root);
    fs::create_dir(root.join(".git")).unwrap();
    fs::create_dir(tmp.path().join(".cargo")).unwrap();
    fs::write(tmp.path().join(".cargo/config"), "[invalid").unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[env]\nANNEAL_FIXTURE = 'staged'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"#[test] fn config() {
            assert_eq!(env!("ANNEAL_FIXTURE"), "staged");
            let cwd = std::env::current_dir().unwrap();
            assert!(!cwd.ancestors().any(|p| p.join(".git").exists()));
        }"#,
    )
    .unwrap();
    let report = json(
        cli(&root, &["test", "//:x[test:unit:x]"]).output().unwrap(),
        0,
    );
    assert!(report["actions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["cases"]["total"] == 1));
}

#[test]
fn doctor_check_and_diagnostics_for_standalone_cargo_package() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    package(root);
    let report = json(
        cli(root, &["doctor", "//:x"])
            .env("ANNEAL_MACHINE_JOBS", "1")
            .env("ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS", "7")
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(report["machine_jobs"], 1);
    assert!(!root.join(".anneal/local/.last-auto-warm-gc").exists());
    let check = |target, code| json(cli(root, &["check", target]).output().unwrap(), code);
    assert_eq!(check("//...", 0)["actions"][0]["cache"], "none");
    assert_eq!(check("//:x", 0)["actions"][0]["cache"], "local");
    fs::write(root.join("src/main.rs"), "fn main() { let _: bool = 42; }").unwrap();
    let failed = check("//:x", 1);
    let row = &failed["actions"][0];
    assert_eq!(row["code"], "action_failed");
    assert_eq!(row["location"]["file"], "src/main.rs", "{row}");
    assert_eq!(row["location"]["line"], 1);
    assert_eq!(row["diagnostics"][0]["code"], "E0308", "{row}");
    assert_eq!(row["diagnostics"][0]["location"], row["location"]);
    assert_eq!(failed["summary"]["executed"], 1);
}

fn until(child: &mut Child, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "child finished before reaching budget"
        );
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for child");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn finish(mut child: Child) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child blocked after permit release or on a cache hit");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    json(child.wait_with_output().unwrap(), 0)
}

#[test]
fn shared_budget_blocks_compilation_even_without_cache_but_admits_hits() {
    if anneal_exec::resolve_wrapper_binary().is_none() {
        eprintln!("build anneal-rustc-wrapper to exercise the compiler budget");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    fs::create_dir(&root).unwrap();
    package(&root);
    let store = tmp.path().join("store");
    let guard = Store::open_split(&store, tmp.path().join("control"))
        .unwrap()
        .lock()
        .unwrap();
    let claim = |kind| {
        guard.claim_producer(
            &Digest::of(format!("anneal-budget-v1:{kind}:0").as_bytes()),
            Duration::ZERO,
        )
    };
    let start = || {
        cli(&root, &["check", "//:x", "--machine-jobs", "1"])
            .env("ANNEAL_STORE_DIR", &store)
            .env("ANNEAL_RUSTC_CACHE", "0")
            .spawn()
            .unwrap()
    };
    let compiler = claim("rustc").unwrap();
    let mut child = start();
    until(&mut child, || {
        claim("action").is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none());
    drop(compiler);
    assert_eq!(finish(child)["actions"][0]["cache"], "none");
    let _action = claim("action").unwrap();
    let _compiler = claim("rustc").unwrap();
    assert_eq!(finish(start())["actions"][0]["cache"], "local");
}

#[test]
fn retry_does_not_report_success_when_only_a_build_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("BUILD"),
        r#"genrule(name="broken", outs=["out"], cmd="exit 1")"#,
    )
    .unwrap();
    json(cli(root, &["test", "//:broken"]).output().unwrap(), 1);
    let retry = json(cli(root, &["test", "--failed"]).output().unwrap(), 2);
    assert!(retry["error"]["message"]
        .as_str()
        .unwrap()
        .contains("without a retryable test"));
}

#[test]
fn doctor_flags_a_missing_wrapper_for_budgeted_cargo() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("app");
    fs::create_dir(&root).unwrap();
    package(&root);
    let standalone = tmp.path().join("anneal");
    fs::copy(env!("CARGO_BIN_EXE_anneal"), &standalone).unwrap();
    let output = Command::new(standalone)
        .current_dir(&root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_RUSTC_WRAPPER")
        .args(["doctor", "//:x", "--machine-jobs", "1", "--json"])
        .output()
        .unwrap();
    let report = json(output, 1);
    assert!(report["issues"]
        .to_string()
        .contains("anneal-rustc-wrapper"));
}

#[test]
fn a_failed_permit_cannot_poison_a_cargo_test_result() {
    if anneal_exec::resolve_wrapper_binary().is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    package(root);
    fs::write(
        root.join("src/main.rs"),
        "fn main() {}\n#[test] fn healthy() {}",
    )
    .unwrap();
    let slot = root
        .join(".anneal/store/claims")
        .join(Digest::of(b"anneal-budget-v1:rustc:0").to_hex());
    fs::create_dir_all(&slot).unwrap();
    let run = || {
        cli(root, &["test", "//:x[test:bin:x:x]", "--machine-jobs", "1"])
            .output()
            .unwrap()
    };
    let failed = run();
    assert!(!failed.status.success(), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stdout).contains("compiler permit"),
        "{failed:?}"
    );
    fs::remove_dir(&slot).unwrap();
    let recovered = json(run(), 0);
    assert_eq!(recovered["actions"][0]["test_exit"], 0);
    assert_eq!(recovered["actions"][0]["cache"], "none");
}

#[test]
fn scheduling_does_not_change_build_script_environment() {
    if anneal_exec::resolve_wrapper_binary().is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    package(root);
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
        let present = std::env::var_os("ANNEAL_RUSTC_SLOT_SOCK").is_some();
        println!("cargo:rustc-env=SLOT_PRESENT={present}");
    }"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { println!("{}", env!("SLOT_PRESENT")); }"#,
    )
    .unwrap();
    let run = |mode: &str, cache: &str, limit: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        cmd.current_dir(root)
            .env_remove("ANNEAL_REMOTE_CACHE")
            .env_remove("ANNEAL_MACHINE_JOBS")
            .env("ANNEAL_STORE_DIR", root.join(".anneal").join(mode))
            .env("ANNEAL_RUSTC_CACHE", cache)
            .args(["--exec-mode", "hermetic", "run", "//:x"]);
        if let Some(n) = limit {
            cmd.env("ANNEAL_MACHINE_JOBS", n);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .to_owned()
    };
    for cache in ["0", "1"] {
        let off = run(&format!("off-{cache}"), cache, None);
        assert!(["true", "false"].contains(&off.as_str()));
        assert_eq!(off, run(&format!("on-{cache}"), cache, Some("1")));
    }
}

#[test]
fn case_is_exact_and_survives_failure_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    package(root);
    let src = |body: &str| {
        fs::write(
            root.join("src/main.rs"),
            format!(
                r#"
fn main() {{}}
mod tests {{
    #[test] fn chosen() {{ {body} }}
    #[test] fn chosen_longer() {{ panic!() }}
    #[test] #[ignore] fn skipped() {{}}
    #[test] #[should_panic] fn expected_panic() {{ panic!() }}
}}
"#
            ),
        )
        .unwrap()
    };
    src("panic!()");
    let run = |name, code| {
        json(
            cli(root, &["test", "//:x[test:bin:x:x]", "--case", name])
                .output()
                .unwrap(),
            code,
        )
    };
    let failed = run("tests::chosen", 1);
    assert_eq!(
        failed["actions"][0]["failed_cases"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    src("");
    json(cli(root, &["test", "--failed"]).output().unwrap(), 0);
    run("tests::chosen", 0);
    run("tests::expected_panic", 0);
    for name in ["tests::skipped", "chosen", "not_found"] {
        assert!(run(name, 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("confirm execution"));
    }
    json(cli(root, &["test", "//:x"]).output().unwrap(), 1);
}

#[test]
fn shards_partition_tests_preserve_prerequisites_and_emit_timings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(name="g", outs=["data"], cmd="echo ready > $(OUTS)")
genrule(name="compile_only", outs=["other"], cmd="echo ok > $(OUTS)")
command_test(name="a", deps=["//:g"], cmd="test -s $(SRCS)")
command_test(name="b", deps=["//:g"], cmd="exit 1")
command_test(name="c", deps=["//:g"], cmd="test -s $(SRCS)")
"#,
    )
    .unwrap();
    let run = |args: &[&str], code| json(cli(root, args).output().unwrap(), code);
    let original = run(&["test", "//...", "--write-timings", "durations.json"], 1);
    let file = root.join("durations.json");
    let timings: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(timings.as_object().unwrap().len(), 3, "{original}");
    let mut seen = std::collections::BTreeSet::new();
    let mut failures = 0;
    for index in 1..=3 {
        let out = cli(
            root,
            &[
                "test",
                "//...",
                "--shard",
                &format!("{index}/3"),
                "--timings",
                "durations.json",
            ],
        )
        .output()
        .unwrap();
        let code = out.status.code().unwrap();
        assert!(code == 0 || code == 1, "{out:?}");
        failures += code;
        let data = json(out, code);
        let actions = data["actions"].as_array().unwrap();
        assert_eq!(actions.len(), if index == 1 { 3 } else { 2 }, "{data}");
        for action in actions {
            if !action["test_exit"].is_null() {
                assert!(seen.insert(action["action"].as_str().unwrap().to_owned()));
            }
        }
    }
    assert_eq!(failures, 1);
    assert_eq!(seen.len(), 3);
    assert_eq!(
        run(&["test", "//...", "--shard", "4/4"], 0)["actions"],
        serde_json::json!([])
    );
    run(&["test", "//...", "--shard", "0/1"], 2);
    fs::write(&file, "preserve").unwrap();
    run(&["test", "//...", "--write-timings", "durations.json"], 2);
    assert_eq!(fs::read_to_string(file).unwrap(), "preserve");
}

#[test]
fn simultaneous_stateless_actions_share_one_success_but_never_a_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let shared = tmp.path().join("store");
    for (success, cacheable) in [(true, true), (false, true), (true, false)] {
        let mut children = Vec::new();
        for name in ["alpha", "beta", "gamma"] {
            let root = tmp.path().join(name);
            fs::create_dir_all(&root).unwrap();
            let cmd = if success {
                "echo ok > output"
            } else {
                "exit 1"
            };
            let deterministic = if cacheable { "True" } else { "False" };
            fs::write(root.join("BUILD"),format!(r#"genrule(name="g", outs=["output"], deterministic={deterministic}, cmd="sleep 0.3; {cmd}")"#)).unwrap();
            children.push(
                cli(&root, &["build", "//:g"])
                    .env("ANNEAL_STORE_DIR", &shared)
                    .spawn()
                    .unwrap(),
            );
        }
        let hits = children
            .into_iter()
            .map(|c| json(c.wait_with_output().unwrap(), i32::from(!success)))
            .filter(|j| j["actions"][0]["cache"] == "local")
            .count();
        assert_eq!(hits, if success && cacheable { 2 } else { 0 });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn private_test_target_cannot_dirty_a_committed_build_or_restore_on_drift() {
    if anneal_exec::resolve_wrapper_binary().is_none() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    package(root);
    fs::write(
        root.join("BUILD"),
        "cargo_workspace(name='x',warm_tests=True)",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
fn main() {}
#[test] fn seeded() {
    assert_eq!(std::fs::read_to_string("target/marker").unwrap(),"original");
    std::fs::write("target/marker","changed").unwrap();
    std::fs::write("leak","oops").unwrap();
}
#[test] fn clean() { assert!(!std::path::Path::new("target/marker").exists()); }
"#,
    )
    .unwrap();
    let run = |args: &[&str]| {
        json(
            cli(root, args)
                .args(["--exec-mode", "incremental"])
                .output()
                .unwrap(),
            0,
        )
    };
    run(&["build", "//:x"]);
    let warm = fs::read_dir(root.join(".anneal/local/warm"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.join("target/debug/x").is_file())
        .unwrap();
    let marker = warm.join("target/marker");
    fs::write(&marker, "original").unwrap();
    run(&["test", "//:x[test:bin:x:x]", "--case", "seeded"]);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "original");
    assert!(!warm.join("leak").exists());
    fs::write(root.join("new_input.txt"), "different").unwrap();
    run(&["test", "//:x[test:bin:x:x]", "--case", "clean"]);
    assert_eq!(fs::read_to_string(marker).unwrap(), "original");
}
