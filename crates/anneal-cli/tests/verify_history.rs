//! Regression tests for verify, baseline, failures, retry, history, and status.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}"))
}

fn act(v: &Value, target: &str, code: &str, field: &str, want: &str) {
    let acts = v["actions"].as_array().unwrap();
    let a = acts
        .iter()
        .find(|a| a["action"].as_str().is_some_and(|s| s.contains(target)))
        .unwrap_or_else(|| panic!("missing {target} in {v}"));
    assert_eq!(a["code"], code, "{target}: {a}");
    assert_eq!(a[field], want, "{target}.{field}: {a}");
}

#[test]
fn verify_baseline_failures_retry_history_and_status() {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    let cmp = ["verify", "--full", "--compare", "baseline", "--json"];
    let pkg = |name: &str, exit: u8| {
        fs::create_dir_all(r.join(name)).unwrap();
        let rule = format!(r#"command_test(name="t", cmd="exit {exit}", deterministic=True)"#);
        fs::write(r.join(name).join("BUILD"), rule).unwrap();
    };
    let ro = |cmd| run(r, &[cmd, "--json"], 0);
    let step = |args: &[&str], code, len| {
        let v = run(r, args, code);
        assert_eq!(v["ok"], code == 0, "{args:?}: {v}");
        assert_eq!(v["actions"].as_array().unwrap().len(), len, "{args:?}: {v}");
        v
    };
    for (p, exit) in [("a", 1), ("b", 0), ("c", 0)] {
        pkg(p, exit);
    }
    let git = "git init -q -b main && git add -A && git -c user.email=t@a.dev \
               -c user.name=T -c commit.gpgsign=false commit -q -m init";
    let ok = Command::new("sh").current_dir(r).args(["-c", git]).status();
    assert!(ok.unwrap().success());

    // Fresh workspace: read-only history/status exit 0 without creating `.anneal`.
    assert!(ro("history")["runs"].as_array().unwrap().is_empty());
    assert!(ro("status")["run"].is_null() && !r.join(".anneal").exists());

    // Baseline records full verification even with a failing test; then add failure `b`.
    run(r, &["baseline", "create", "--json"], 1);
    pkg("b", 1);
    let v1 = step(&cmp, 1, 3);
    assert_eq!(v1["version"], 1);
    act(&v1, "//a:t", "test_failed", "comparison", "same_failure");
    act(&v1, "//b:t", "test_failed", "comparison", "new_failure");
    act(&v1, "//c:t", "ok", "cache", "local");
    let f1 = run(r, &["failures", "--new", "--json"], 0);
    let nf = f1["failures"].as_array().unwrap();
    assert!(nf.len() == 1 && nf[0]["action"].as_str().unwrap().contains("//b:t"));
    let (h1, s1) = (ro("history"), ro("status"));
    assert_eq!(ro("history"), h1);
    let r1 = h1["runs"].as_array().unwrap();
    assert!(!r1.is_empty() && s1["run"].is_object());

    // Restore `b` to its cached passing state; retry runs only failed steps bypassing cache.
    pkg("b", 0);
    let rt1 = step(&["retry", "--json"], 1, 2);
    act(&rt1, "//a:t", "test_failed", "cache", "none");
    act(&rt1, "//b:t", "ok", "cache", "none");
    // Baseline never excuses the prior failure even with zero new failures.
    let v2 = step(&cmp, 1, 3);
    act(&v2, "//a:t", "test_failed", "comparison", "same_failure");
    let f2 = run(r, &["failures", "--new", "--json"], 0);
    assert!(f2["failures"].as_array().unwrap().is_empty());
    // Fix `a`; retry runs only `a`, and verify classifies it as fixed.
    pkg("a", 0);
    let rt2 = step(&["retry", "--json"], 0, 1);
    act(&rt2, "//a:t", "ok", "cache", "none");
    act(&step(&cmp, 0, 3), "//a:t", "ok", "comparison", "fixed");

    // History is newest-first, status exposes the last run, and both are read-only.
    let (h2, s2) = (ro("history"), ro("status"));
    assert_eq!(ro("history"), h2);
    let r2 = h2["runs"].as_array().unwrap();
    assert!(r2.len() > r1.len() && r2[0] != r1[0]);
    assert_eq!(&r2[r2.len() - r1.len()..], r1.as_slice());
    assert_ne!(s2["run"], s1["run"]);
    let (last, top) = (s2["run"].as_object().unwrap(), r2[0].as_object().unwrap());
    assert!(last.iter().any(|(k, v)| top.get(k) == Some(v)));
    assert!(last.iter().all(|(k, v)| top.get(k).is_none_or(|x| x == v)));
}
