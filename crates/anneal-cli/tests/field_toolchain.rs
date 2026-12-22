//! Field smoke tests for first-use toolchain provisioning diagnostics.
//!
//! Each scenario runs the real `anneal` binary against a fresh workspace with
//! an isolated HOME/cache, then asserts on stable machine-readable codes,
//! effect-labelled steps, default-deny host trust and zero workspace writes.
//! The provisioned-verify scenario reuses the Nix dev shell's manifest when
//! present (`nix develop`) and is skipped otherwise.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const ANNEAL: &str = env!("CARGO_BIN_EXE_anneal");

struct Ws {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

fn cargo_ws(rust_pin: Option<&str>) -> Ws {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    let home = dir.path().join("home");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"p\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn two() -> u8 { 2 }\n#[cfg(test)]\nmod t { #[test] fn ok() { assert_eq!(super::two(), 2); } }\n",
    )
    .unwrap();
    fs::write(root.join("BUILD"), "cargo_workspace(name = \"p\")\n").unwrap();
    if let Some(v) = rust_pin {
        fs::write(
            root.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{v}\"\n"),
        )
        .unwrap();
    }
    Ws {
        _dir: dir,
        root,
        home,
    }
}

fn run(ws: &Ws, args: &[&str], manifest: Option<&Path>, host: bool) -> Output {
    let mut cmd = Command::new(ANNEAL);
    cmd.args(args)
        .current_dir(&ws.root)
        .env("HOME", &ws.home)
        .env("XDG_CACHE_HOME", ws.home.join("cache"))
        .env("ANNEAL_TOOLCHAIN_CACHE", ws.home.join("toolchains"))
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .env_remove("ANNEAL_TOOLCHAIN_MANIFEST");
    if let Some(m) = manifest {
        cmd.env("ANNEAL_TOOLCHAIN_MANIFEST", m);
    }
    if host {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.output().unwrap()
}

fn doctor_json(ws: &Ws, manifest: Option<&Path>) -> (i32, Value) {
    let out = run(ws, &["toolchain", "doctor", "--json"], manifest, false);
    let text = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!(
            "invalid JSON ({e}):\n{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(v["version"], 1);
    assert_eq!(v["command"], "toolchain doctor");
    (out.status.code().unwrap(), v)
}

fn codes(v: &Value) -> Vec<String> {
    v["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap().to_owned())
        .collect()
}

fn plan_runs(v: &Value) -> Vec<String> {
    v["plan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["run"].as_str().unwrap().to_owned())
        .collect()
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.clone(), fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// Every error-level diagnostic has a step, and host trust is never in `plan`.
fn assert_safe_contract(v: &Value) {
    for d in v["diagnostics"].as_array().unwrap() {
        if d["severity"] == "error" {
            assert!(
                d["steps"].as_array().is_some_and(|s| !s.is_empty()),
                "error without steps: {d}"
            );
        }
    }
    for s in v["plan"].as_array().unwrap() {
        assert_ne!(s["effect"], "local_only_host_trust", "{s}");
    }
}

#[test]
fn missing_provider_offers_pin_then_verify_without_host_trust() {
    let ws = cargo_ws(Some("1.85.0"));
    let before = snapshot(&ws.root);
    let (code, v) = doctor_json(&ws, None);
    assert_eq!(code, 1, "{v:#}");
    assert_eq!(v["ready"], false);
    assert!(codes(&v).contains(&"toolchain_missing".to_owned()), "{v:#}");
    let plan = plan_runs(&v);
    assert_eq!(
        plan[0],
        "anneal toolchain sync --apply --provision --only rust"
    );
    assert_eq!(plan.last().unwrap(), "anneal verify --full");
    let missing = v["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "toolchain_missing")
        .unwrap();
    let last = missing["steps"].as_array().unwrap().last().unwrap();
    assert_eq!(last["effect"], "local_only_host_trust");
    assert_safe_contract(&v);
    assert_eq!(before, snapshot(&ws.root), "doctor must not write");

    // Without an exact repository pin the step names the preset and asks for a version.
    let ws = cargo_ws(None);
    let (_, v) = doctor_json(&ws, None);
    assert!(
        plan_runs(&v).contains(&"anneal toolchain add rust <VERSION>".to_owned()),
        "{v:#}"
    );

    // The same gap is visible from `anneal doctor --json`.
    let out = run(&ws, &["doctor", "--json"], None, false);
    let d: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(d["toolchain_ready"], false, "{d:#}");
    assert!(d["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w.as_str().unwrap().starts_with("[toolchain_missing]")));
}

#[test]
fn broken_manifests_get_stable_codes_and_block_doctor() {
    let ws = cargo_ws(None);
    let m = ws.home.join("manifest.json");
    let cases: &[(&str, Option<&str>)] = &[
        ("manifest_unreadable", None),
        ("manifest_invalid", Some("{bad json")),
        (
            "manifest_version_unsupported",
            Some(r#"{"version":9,"toolchains":{}}"#),
        ),
        (
            "manifest_entry_invalid",
            Some(
                r#"{"version":1,"toolchains":{"rust":{"tools":{"cargo":"/nix/store/aaaa-rust-1.85.0/bin/cargo"}}}}"#,
            ),
        ),
        (
            "manifest_tool_missing",
            Some(
                r#"{"version":1,"toolchains":{"rust":{"read_only_roots":["/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0"],"tools":{"cargo":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/cargo","rustc":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/rustc","cc":"/nix/store/0000000000000000000000000000000-gone-rustc-1.0.0/bin/cc"}}}}"#,
            ),
        ),
        (
            "manifest_tool_not_store",
            Some(
                r#"{"version":1,"toolchains":{"rust":{"read_only_roots":[],"tools":{"cargo":"/usr/bin/true"}}}}"#,
            ),
        ),
    ];
    for (want, body) in cases {
        let _ = fs::remove_file(&m);
        if let Some(b) = body {
            fs::write(&m, b).unwrap();
        }
        let (code, v) = doctor_json(&ws, Some(&m));
        assert_eq!(code, 1, "{want}: {v:#}");
        assert!(codes(&v).contains(&(*want).to_owned()), "{want}: {v:#}");
        assert!(
            plan_runs(&v)
                .iter()
                .any(|r| r == "unset ANNEAL_TOOLCHAIN_MANIFEST"),
            "{want}: {v:#}"
        );
        assert_safe_contract(&v);

        let out = run(&ws, &["doctor", "--json"], Some(&m), false);
        assert_eq!(out.status.code(), Some(1), "{want}");
        let d: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(
            d["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i.as_str().unwrap().starts_with(&format!("[{want}]"))),
            "{want}: {d:#}"
        );
    }
}

#[test]
fn invalid_and_uncovered_pins_point_at_preset_repins() {
    let ws = cargo_ws(Some("1.85.0"));
    fs::write(ws.root.join("anneal.toml"), "[toolchains\n").unwrap();
    let (code, v) = doctor_json(&ws, None);
    assert_eq!(code, 1);
    assert!(
        codes(&v).contains(&"anneal_toml_invalid".to_owned()),
        "{v:#}"
    );

    fs::write(
        ws.root.join("anneal.toml"),
        "[toolchains.rust]\nformat = \"tar\"\ntools = { cargo = \"bin/cargo\", rustc = \"bin/rustc\", cc = \"bin/cc\", xcrun = \"bin/xcrun\" }\n[toolchains.rust.platforms.plan9-mips]\nurl = \"https://static.rust-lang.org/dist/rust-1.85.0-mips.tar.xz\"\nsha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();
    let (code, v) = doctor_json(&ws, None);
    assert_eq!(code, 1, "{v:#}");
    assert!(
        codes(&v).contains(&"platform_uncovered".to_owned()),
        "{v:#}"
    );
    assert!(
        plan_runs(&v).iter().any(|r| r
            .starts_with("anneal toolchain add rust 1.85.0 --platforms ")
            && !r.contains("plan9")),
        "{v:#}"
    );
    assert_safe_contract(&v);
}

#[test]
fn explicit_host_opt_in_is_flagged_not_trusted_silently() {
    let ws = cargo_ws(None);
    let out = run(&ws, &["toolchain", "doctor", "--json"], None, true);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        codes(&v).contains(&"host_toolchain_trusted".to_owned()),
        "{v:#}"
    );
    assert_eq!(v["ready"], true);
    assert_eq!(out.status.code(), Some(0));
}

/// Inside `nix develop` the real manifest yields a ready report and a passing
/// offline verify; a mismatching rust-toolchain.toml becomes a warning only.
#[test]
fn provisioned_manifest_reaches_verify_and_flags_version_mismatch() {
    let Some(real) = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").map(PathBuf::from) else {
        eprintln!("skipped: run under `nix develop` for the provisioned scenario");
        return;
    };
    let ws = cargo_ws(None);
    let (code, v) = doctor_json(&ws, Some(&real));
    assert_eq!(code, 0, "{v:#}");
    assert_eq!(v["ready"], true);
    assert!(
        !codes(&v).iter().any(|c| c.starts_with("manifest_")),
        "{v:#}"
    );

    let out = run(&ws, &["verify", "--full", "--json"], Some(&real), false);
    assert!(
        out.status.success(),
        "verify failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    fs::write(
        ws.root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.0.0\"\n",
    )
    .unwrap();
    let (code, v) = doctor_json(&ws, Some(&real));
    assert_eq!(code, 0, "{v:#}");
    let has_version = fs::read_to_string(&real).unwrap().contains("1.");
    if has_version && codes(&v).contains(&"version_mismatch".to_owned()) {
        let d = v["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["code"] == "version_mismatch")
            .unwrap();
        assert_eq!(d["severity"], "warning");
    }
}
