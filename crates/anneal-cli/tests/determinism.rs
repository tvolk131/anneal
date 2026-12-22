//! Exercise policy selection across separate CLI processes and a shared store.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_EXECUTION_POLICY")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_HERMIT_BIN")
        .env_remove("ANNEAL_HERMIT_SHA256");
    cmd
}

fn report(cmd: &mut Command, code: i32) -> Value {
    let out = cmd.arg("--json").output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

#[test]
fn policy_partitions_cache_and_respects_declared_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(name="stamp", outs=["stamp.txt"], deterministic=True, env={"TZ":"Etc/GMT+2"},
        cmd="echo ${SOURCE_DATE_EPOCH-unset} $TZ $LC_ALL ${ZERO_AR_DATE-unset} > $(OUTS)")
"#,
    )
    .unwrap();
    let run = |policy: Option<&str>, extras: &[&str], hit: bool, name: &str| {
        let mut cmd = cli(root);
        if let Some(value) = policy {
            cmd.env("ANNEAL_EXECUTION_POLICY", value);
        }
        let dest = root.join("export.txt");
        let result = report(
            cmd.args(["build", "//:stamp", "--out"])
                .arg(&dest)
                .args(extras),
            0,
        );
        assert_eq!(result["execution_policy"], name, "{result}");
        assert_eq!(result["summary"]["local_hits"], u64::from(hit), "{result}");
        let output = fs::read_to_string(&dest).unwrap();
        fs::remove_file(dest).unwrap();
        output
    };
    let standard = run(None, &[], false, "standard");
    assert!(standard.starts_with("unset Etc/GMT+2 "), "{standard}");
    assert_eq!(
        run(Some("normalized"), &[], false, "normalized"),
        "946684800 Etc/GMT+2 C.UTF-8 1\n"
    );
    run(Some("normalized"), &[], true, "normalized");
    run(
        Some("normalized"),
        &["--recheck-cache"],
        false,
        "normalized",
    );
    assert_eq!(
        run(
            Some("normalized"),
            &["--execution-policy", "standard"],
            true,
            "standard"
        ),
        standard
    );
}

#[test]
fn invalid_policy_or_missing_hermit_fails_before_cache_hit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"genrule(name="ok", outs=["o"], cmd="echo ok > o", deterministic=True)"#,
    )
    .unwrap();
    report(cli(root).args(["build", "//:ok"]), 0);
    for policy in ["hermit", "unsupported"] {
        let actual = report(
            cli(root)
                .env("ANNEAL_EXECUTION_POLICY", policy)
                .args(["build", "//:ok"]),
            2,
        );
        assert!(
            actual["error"]["message"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains(policy),
            "{actual}"
        );
    }
}

#[test]
fn normalized_verification_is_separate_from_standard_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"command_test(name="ok",cmd="echo ok",deterministic=True)"#,
    )
    .unwrap();
    let run = |policy: &str| {
        let path = root.join(format!("{policy}.json"));
        let r = report(
            cli(root)
                .args([
                    "verify",
                    "--full",
                    "--execution-policy",
                    policy,
                    "--receipt",
                ])
                .arg(&path),
            0,
        );
        assert_eq!(r["execution_policy"], policy);
        let doc: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(doc["execution"]["execution_policy"], policy);
        (
            doc["execution"]["configuration"].clone(),
            r["inputs"].clone(),
        )
    };
    let standard = run("standard");
    let normalized = run("normalized");
    assert_ne!(standard.0, normalized.0);
    assert_ne!(standard.1, normalized.1);
}

#[test]
fn a_false_determinism_declaration_is_quarantined_on_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(name="nonce", outs=["nonce.txt"], toolchains=["python"], deterministic=True,
        cmd="python3 -I -c 'import os; print(os.urandom(32).hex())' > $(OUTS)")
"#,
    )
    .unwrap();
    let build = || {
        let mut cmd = cli(root);
        cmd.args(["build", "//:nonce"]);
        cmd
    };
    assert_eq!(report(&mut build(), 0)["summary"]["executed"], 1);
    assert_eq!(report(&mut build(), 0)["summary"]["local_hits"], 1);
    let conflict = report(build().arg("--recheck-cache"), 2);
    let error = conflict["error"]["message"].as_str().unwrap();
    assert!(
        error.contains("conflict") && error.contains("quarantin"),
        "{conflict}"
    );
    for _ in 0..2 {
        let result = report(&mut build(), 0);
        assert_eq!(result["summary"]["executed"], 1, "{result}");
    }
    let listing = report(cli(root).args(["cache", "quarantine"]), 0);
    let keys = listing["quarantined"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert!(error.contains(keys[0]["key"].as_str().unwrap()));
    // Quarantine applies to a single policy and action digest.
    let normalized = || report(build().args(["--execution-policy", "normalized"]), 0);
    assert_eq!(normalized()["summary"]["executed"], 1);
    assert_eq!(normalized()["summary"]["local_hits"], 1);
}

#[test]
#[ignore = "requires a pinned Hermit runtime and native Linux x86-64 tracing support"]
fn strict_hermit_smoke() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("BUILD"), r#"
genrule(name="probe", outs=["probe.out"], deterministic=True,
    cmd="set -eu; test ! -e /sys; { date -u +ts=%Y-%m-%dT%H:%M:%S; head -c 32 /dev/urandom | sha256sum; uname -n; echo $$; } > probe.out")
"#).unwrap();
    let run = |idx| {
        let dest = root.join(format!("probe-{idx}"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        let r = report(
            cmd.current_dir(root)
                .env("ANNEAL_STORE_DIR", "local")
                .env_remove("ANNEAL_REMOTE_CACHE")
                .args(["build", "//:probe", "--execution-policy", "hermit", "--out"])
                .arg(&dest),
            0,
        );
        assert_eq!(r["execution_policy"], "hermit");
        assert_eq!(r["summary"]["executed"], 1);
        let data = fs::read_to_string(dest).unwrap();
        assert!(data.starts_with("ts=2000-01-01T00:00:"), "{data}");
        assert_ne!(
            data.lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap(),
            anneal_core::Digest::of(b"").to_hex()
        );
        data
    };
    assert_eq!(run(1), run(2));
}
