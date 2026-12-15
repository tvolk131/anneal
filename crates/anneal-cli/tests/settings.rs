//! Integration tests for `anneal config show` and the layered settings resolver.

use serde_json::{json, Value};
use std::{
    env, fs,
    path::PathBuf,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Env(TempDir);

impl Env {
    fn new() -> Self {
        let e = Self(tempfile::tempdir().unwrap());
        for d in ["ws", "home"] {
            fs::create_dir_all(e.p(d)).unwrap();
        }
        e
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.0.path().join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.p(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        for (k, _) in env::vars_os() {
            if k.to_str()
                .is_some_and(|s| s.starts_with("ANNEAL_") || s.starts_with("ACTIONS_") || s == "CI")
            {
                cmd.env_remove(k);
            }
        }
        cmd.current_dir(self.p("ws"))
            .env("HOME", self.p("home"))
            .env("XDG_CONFIG_HOME", self.p("xdg-cfg"))
            .env("XDG_CACHE_HOME", self.p("xdg-cache"))
            .envs(envs.iter().copied())
            .args(["config", "show", "--json", "--explain"])
            .args(args)
            .output()
            .unwrap()
    }

    fn check(&self, args: &[&str], envs: &[(&str, &str)], inc: bool, jobs: Option<u64>) {
        let out = self.run(args, envs);
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        let doc: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
        assert_eq!(val(&doc, "cargo.incremental_tests"), &json!(inc), "{doc}");
        if let Some(n) = jobs {
            assert_eq!(val(&doc, "execution.machine_jobs"), &json!(n), "{doc}");
        }
    }
}

fn val<'a>(doc: &'a Value, key: &str) -> &'a Value {
    let entry = doc["settings"]
        .get(key)
        .unwrap_or_else(|| panic!("missing {key}: {doc}"));
    assert!(
        entry["source"].as_str().is_some_and(|s| !s.is_empty()),
        "empty source for {key}: {doc}"
    );
    &entry["value"]
}

#[test]
fn defaults_and_layered_precedence() {
    let e = Env::new();
    e.check(&[], &[], false, None);
    assert!(!e.p("ws/.anneal").exists() && !e.p("xdg-cache").exists());

    let cfg =
        |inc, n| format!("[cargo]\nincremental_tests = {inc}\n[execution]\nmachine_jobs = {n}\n");
    e.write(
        "ws/anneal.toml",
        &format!("[toolchains]\nprovider = \"host\"\n{}", cfg(true, 1)),
    );
    e.check(&[], &[], true, Some(1));

    e.write("xdg-cfg/anneal/config.toml", &cfg(false, 2));
    e.check(&[], &[], false, Some(2));
    e.check(&[], &[("ANNEAL_INCREMENTAL_TESTS", "1")], true, Some(2));

    e.write("ws/.anneal/config.toml", &cfg(true, 4));
    e.check(&[], &[], true, Some(4));

    let env_off = [
        ("ANNEAL_INCREMENTAL_TESTS", "0"),
        ("ANNEAL_MACHINE_JOBS", "5"),
    ];
    e.check(&[], &env_off, false, Some(5));
    e.check(
        &["--incremental-tests", "true", "--machine-jobs", "3"],
        &env_off,
        true,
        Some(3),
    );
    e.check(
        &["--incremental-tests", "false"],
        &[("ANNEAL_INCREMENTAL_TESTS", "1")],
        false,
        Some(4),
    );
}

#[test]
fn policy_and_hermetic_mode_force_incremental_tests_off() {
    let e = Env::new();
    let on = "[cargo]\nincremental_tests = true\n";
    e.write("xdg-cfg/anneal/config.toml", on);
    e.write("ws/.anneal/config.toml", on);
    let env_on = [("ANNEAL_INCREMENTAL_TESTS", "1")];
    e.check(
        &["--exec-mode", "hermetic", "--incremental-tests", "true"],
        &env_on,
        false,
        None,
    );
    e.write(
        "ws/anneal.toml",
        "[policy]\nallow_incremental_tests = false\n",
    );
    e.check(&["--incremental-tests", "true"], &env_on, false, None);
}

#[test]
fn no_credential_leaks_no_store_creation_and_strict_user_toml() {
    let e = Env::new();
    let store = e.p("store");
    let secrets = ["secret-remote-tok", "secret-gha-tok", "secret-srv-tok"];
    let out = e.run(
        &[],
        &[
            ("ANNEAL_STORE_DIR", store.to_str().unwrap()),
            ("ANNEAL_REMOTE_CACHE", "https://cache.example.invalid"),
            ("ANNEAL_REMOTE_CACHE_TOKEN", secrets[0]),
            ("ACTIONS_RUNTIME_TOKEN", secrets[1]),
            ("ANNEAL_CACHE_SERVER_TOKEN", secrets[2]),
        ],
    );
    assert!(out.status.success(), "{out:?}");
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    for s in secrets {
        assert!(!text.contains(s), "leaked {s}: {text}");
    }
    assert!(
        !store.exists()
            && !e.p("ws/.anneal").exists()
            && !e.p("xdg-cache").exists()
            && fs::read_dir(e.p("home")).unwrap().next().is_none()
    );

    for bad in [
        "[cargo\nincremental_tests = true\n",
        "[cargo]\nincremental_tests = \"yes\"\n",
        "[cargo]\nunknown_key = true\n",
        "[unknown]\nfoo = 1\n",
    ] {
        e.write("xdg-cfg/anneal/config.toml", bad);
        assert!(
            !e.run(&[], &[]).status.success(),
            "accepted invalid TOML: {bad:?}"
        );
    }
}

#[test]
fn independent_platform_flags_and_personal_retention() {
    let e = Env::new();
    let cache = "[cache]\nmax_size='20GiB'\ntest_max_size='3GiB'\nwarm_max_age='7d'\n";
    for path in ["ws/anneal.toml", "ws/.anneal/config.toml"] {
        e.write(path, cache);
        assert!(!e.run(&[], &[]).status.success());
        e.write(path, "");
    }
    e.write("xdg-cfg/anneal/config.toml", cache);
    e.write(
        "ws/.anneal/config.toml",
        "[cargo]\nwarm_tests=true\nseed_test_target=false\n",
    );
    let out = e.run(&[], &[]);
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "cargo.reuse_vendor"), true);
    assert_eq!(val(&doc, "cargo.seed_test_target"), false);
    assert_eq!(val(&doc, "cache.test_max_size"), "3GiB");
    let out = e.run(
        &[
            "--auto-gc-test-max-bytes",
            "5GiB",
            "--reuse-vendor",
            "false",
        ],
        &[("ANNEAL_AUTO_GC_TEST_MAX_BYTES", "4GiB")],
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "cache.test_max_size"), "5GiB");
    assert_eq!(val(&doc, "cargo.reuse_vendor"), false);
    assert!(!e
        .run(&["--auto-gc-test-max-bytes", "0"], &[])
        .status
        .success());
}

#[test]
fn auto_fills_only_unset_choices_respects_ci_and_never_enables_seeding() {
    let e = Env::new();
    e.write(
        "xdg-cfg/anneal/config.toml",
        "[performance]\nprofile='auto'\n[execution]\nmachine_jobs=1\n",
    );
    let out = e.run(&[], &[("CI", "true")]);
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "performance.profile"), "auto");
    assert_eq!(val(&doc, "execution.jobs"), 1);
    assert_eq!(val(&doc, "cargo.incremental_tests"), false);
    assert_eq!(val(&doc, "cargo.reuse_vendor"), false);
    assert_eq!(val(&doc, "cargo.seed_test_target"), false);
    assert_eq!(val(&doc, "cargo.shared_test_artifacts"), false);
    assert!(doc["settings"]["execution.jobs"]["source"]
        .as_str()
        .unwrap()
        .contains("CPUs"));
    e.write(
        "ws/.anneal/config.toml",
        "[cargo]\nincremental_tests=true\n",
    );
    e.check(&[], &[], true, Some(1));
    e.write(
        "ws/anneal.toml",
        "[policy]\nallow_incremental_tests=false\n",
    );
    e.check(&[], &[], false, Some(1));
    let out = e.run(
        &["--performance-profile", "manual"],
        &[("ANNEAL_PERFORMANCE_PROFILE", "auto")],
    );
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "performance.profile"), "manual");
    assert_eq!(val(&doc, "execution.jobs"), &Value::Null);
    assert!(!e.p("ws/.anneal/local").exists());
}

#[test]
fn agents_profile_keeps_explicit_choices_and_workspace_policy() {
    let e = Env::new();
    e.write(
        "ws/anneal.toml",
        "[policy]\nallow_incremental_tests=false\n",
    );
    e.write(
        "xdg-cfg/anneal/config.toml",
        "[performance]\nprofile='agents'\n",
    );
    let out = e.run(&[], &[]);
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "performance.profile"), "agents");
    assert_eq!(val(&doc, "cargo.incremental_tests"), false);
    assert!(doc["settings"]["execution.jobs"]["source"]
        .as_str()
        .unwrap()
        .starts_with("agents,"));
    let out = e.run(
        &[
            "--performance-profile",
            "agents",
            "--machine-jobs",
            "8",
            "--jobs",
            "7",
        ],
        &[("ANNEAL_PERFORMANCE_PROFILE", "manual")],
    );
    assert!(out.status.success(), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val(&doc, "execution.machine_jobs"), 8);
    assert_eq!(val(&doc, "execution.jobs"), 7);
    assert_eq!(val(&doc, "performance.profile"), "agents");
}

#[test]
fn shared_test_artifacts_precedence_profiles_and_disallows() {
    let e = Env::new();
    let key = "cargo.shared_test_artifacts";
    let setting = |args: &[&str], envs: &[(&str, &str)]| -> Value {
        let out = e.run(args, envs);
        assert!(out.status.success(), "{args:?} failed: {out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        doc["settings"][key].clone()
    };

    assert_eq!(
        setting(&[], &[]),
        json!({"value":false, "source":"default"})
    );
    for profile in ["auto", "agents"] {
        assert_eq!(
            setting(
                &["--warm-tests", "true", "--performance-profile", profile],
                &[]
            )["value"],
            false
        );
    }

    for (file, expected) in [
        ("ws/anneal.toml", true),
        ("xdg-cfg/anneal/config.toml", false),
        ("ws/.anneal/config.toml", true),
    ] {
        e.write(
            file,
            &format!("[cargo]\nshared_test_artifacts = {expected}\n"),
        );
        assert_eq!(setting(&[], &[])["value"], expected);
    }
    let var = "ANNEAL_SHARED_TEST_ARTIFACTS";
    let flag = "--shared-test-artifacts";
    assert_eq!(
        setting(&[], &[(var, "0")]),
        json!({"value":false,"source":var})
    );
    for (cli, env) in [("true", "0"), ("false", "1")] {
        assert_eq!(
            setting(&[flag, cli], &[(var, env)]),
            json!({"value":cli=="true","source":flag})
        );
    }
    assert!(!e.run(&[], &[(var, "yes")]).status.success());

    for (option, value, source) in [
        ("--exec-mode", "hermetic", "hermetic execution"),
        ("--opt-level", "release", "release profile"),
    ] {
        assert_eq!(
            setting(&[option, value, flag, "true"], &[]),
            json!({"value":false,"source":source})
        );
    }
    e.write(
        "ws/anneal.toml",
        "[policy]\nallow_incremental_tests = false\n",
    );
    assert_eq!(
        setting(&[flag, "true"], &[]),
        json!({"value":false,"source":"anneal.toml policy"})
    );
    e.write(
        "xdg-cfg/anneal/config.toml",
        "[cargo]\nshared_test_artifacts = 'yes'\n",
    );
    assert!(!e.run(&[], &[]).status.success());
}
