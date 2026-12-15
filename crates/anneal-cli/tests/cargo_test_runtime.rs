//! Regression tests comparing selected incremental debug Cargo tests against native `cargo`.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

const UNIT: (&str, &[&str]) = ("//app:ws[test:unit:pkg]", &["--lib"]);
const INTEG: (&str, &[&str]) = ("//app:ws[test:integration:pkg:cli]", &["--test", "cli"]);
const DROP: &str = "RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER RUSTFLAGS BUILD_TAG CFG_ENV RUNNER_TAG";

fn scrub(cmd: &mut Command, drop: impl Fn(&str) -> bool) {
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(&drop) {
            cmd.env_remove(k);
        }
    }
}

fn run_anneal(root: &Path, target: &str, case: Option<&str>, code: i32) -> Value {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    scrub(&mut cmd, |k| {
        k.starts_with("ANNEAL_") && k != "ANNEAL_TOOLCHAIN_MANIFEST" && k != "ANNEAL_RUSTC_WRAPPER"
    });
    let out = cmd
        .current_dir(root)
        .env_remove("CI")
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/personal"))
        .args(["test", target, "--exec-mode", "incremental"])
        .args(["--opt-level", "debug", "--json"])
        .args(case.into_iter().flat_map(|c| ["--case", c]))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert!(
        report["version"] == 1 && report["ok"] == (code == 0),
        "{report}"
    );
    let actions = report["actions"].as_array().unwrap();
    let mut rows = actions.iter().filter(|a| !a["test_exit"].is_null());
    let row = rows.next().unwrap_or_else(|| panic!("{report}")).clone();
    assert!(rows.next().is_none(), "{report}");
    row
}

fn compare(root: &Path, nt: &Path, target: (&str, &[&str]), case: Option<&str>, fail: bool) {
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    scrub(&mut cmd, |k| {
        (k.starts_with("CARGO_") && k != "CARGO_HOME") || DROP.split(' ').any(|d| d == k)
    });
    let out = cmd
        .current_dir(root.join("app"))
        .env("CARGO_TARGET_DIR", nt)
        .args(["test", "--offline", "--locked", "-p", "pkg"])
        .args(target.1)
        .args(case.into_iter().flat_map(|c| ["--", "--exact", c]))
        .output()
        .unwrap();
    assert_eq!(out.status.success(), !fail, "{out:?}");
    let row = run_anneal(root, target.0, case, i32::from(fail));
    if fail {
        assert_eq!(row["code"], "test_failed", "{row}");
        assert_eq!(row["failed_cases"][0]["name"], case.unwrap(), "{row}");
    } else {
        assert_eq!(row["test_exit"], 0, "{row}");
    }
}

fn lib_src(runner: Option<&str>, fail_extra: bool) -> String {
    let r = runner.map_or_else(|| "None".to_owned(), |t| format!("Some({t:?})"));
    let extra = if fail_extra {
        "#[test] fn exact_extra() { panic!(); }"
    } else {
        ""
    };
    format!(
        r#"use std::{{env, ffi::OsStr, fs}};
pub fn check_runtime() {{
    assert_eq!((env!("BUILD_TAG"), env::var("BUILD_TAG").unwrap().as_str()), ("from-build", "from-build"));
    assert_eq!((env::var("CARGO_PKG_NAME").unwrap().as_str(), env::var("CARGO_PKG_VERSION").unwrap().as_str()), ("pkg", "0.2.3"));
    assert_eq!((env::var("CFG_ENV").unwrap().as_str(), env::var("RUNNER_TAG").ok().as_deref()), ("from-cfg", {r}));
    let (c, m, d) = (fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap(), fs::canonicalize(env::var("CARGO_MANIFEST_DIR").unwrap()).unwrap(), fs::canonicalize(env::current_dir().unwrap()).unwrap());
    assert_eq!((&c, &m, d.file_name(), fs::read_to_string("fixture.txt").unwrap().as_str()), (&d, &d, Some(OsStr::new("pkg")), "fixture"));
}}
#[test] fn exact() {{ check_runtime(); }} #[test] fn second() {{ check_runtime(); }}
{extra}"#
    )
}

fn workspace(runner: Option<&str>, fail_extra: bool) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    // Keep the host .cargo/config.toml out of Cargo's ancestor search
    // from the local store on macOS. Only staged config should be visible.
    let root = tmp.path().join("app");
    for dir in [".cargo", "pkg/src", "pkg/tests"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let cfg = match runner {
        Some(tag) => format!("[env]\nCFG_ENV = \"from-cfg\"\n[target.'cfg(unix)']\nrunner = [\"env\", \"RUNNER_TAG={tag}\"]\n"),
        None => "[env]\nCFG_ENV = \"from-cfg\"\n".into(),
    };
    let lib = lib_src(runner, fail_extra);
    let extra = if fail_extra {
        "#[test] fn bin_env_extra() { panic!(); }"
    } else {
        ""
    };
    let cli = format!(
        r#"#[test] fn bin_env() {{ pkg::check_runtime(); let o = std::process::Command::new(env!("CARGO_BIN_EXE_pkg")).output().unwrap(); assert!(o.status.success(), "{{o:?}}"); assert_eq!(String::from_utf8(o.stdout).unwrap().trim(), "pkg:0.2.3:from-build:from-cfg"); }}
{extra}"#
    );
    for (p, s) in [
        ("BUILD", "cargo_workspace(name = \"ws\", incremental_tests = True)\n"),
        ("Cargo.toml", "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n"),
        ("Cargo.lock", "version = 4\n[[package]]\nname = \"pkg\"\nversion = \"0.2.3\"\n"),
        (".cargo/config.toml", cfg.as_str()),
        ("pkg/Cargo.toml", "[package]\nname = \"pkg\"\nversion = \"0.2.3\"\nedition = \"2021\"\n"),
        ("pkg/fixture.txt", "fixture"),
        ("pkg/build.rs", "fn main() { println!(\"cargo:rerun-if-changed=build.rs\\ncargo:rustc-env=BUILD_TAG=from-build\"); }\n"),
        ("pkg/src/main.rs", "fn main() { println!(\"{}:{}:{}:{}\", env!(\"CARGO_PKG_NAME\"), env!(\"CARGO_PKG_VERSION\"), env!(\"BUILD_TAG\"), std::env::var(\"CFG_ENV\").unwrap()); }\n"),
        ("pkg/src/lib.rs", lib.as_str()),
        ("pkg/tests/cli.rs", cli.as_str()),
    ] {
        fs::write(root.join(p), s).unwrap();
    }
    tmp
}

#[test]
fn selected_incremental_tests_match_native_cargo_env_cwd_and_case_filter() {
    let (ws, nt) = (workspace(None, true), tempfile::tempdir().unwrap());
    let (r, t) = (ws.path(), nt.path());
    compare(r, t, UNIT, Some("exact"), false);
    compare(r, t, UNIT, Some("second"), false);
    compare(r, t, UNIT, Some("exact_extra"), true);
    compare(r, t, INTEG, Some("bin_env"), false);
    compare(r, t, INTEG, Some("bin_env_extra"), true);
}

#[test]
fn custom_cargo_runner_is_preserved_for_selected_incremental_tests() {
    let ws = workspace(Some("wrapped"), false);
    let nt = tempfile::tempdir().unwrap();
    let (r, t) = (ws.path(), nt.path());
    compare(r, t, UNIT, None, false);
    compare(r, t, UNIT, Some("exact"), false);
    compare(r, t, UNIT, Some("second"), false);
    compare(r, t, INTEG, Some("bin_env"), false);
    let edited = lib_src(Some("wrapped"), false) + "\n// edit\n";
    fs::write(r.join("app/pkg/src/lib.rs"), edited).unwrap();
    assert_eq!(run_anneal(r, UNIT.0, Some("exact"), 0)["test_exit"], 0);
}
