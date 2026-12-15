//! Standalone explanation and inline build reporting through the real CLI.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn anneal(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

fn ok(root: &Path, args: &[&str]) -> String {
    let out = anneal(root, args);
    assert!(out.status.success(), "{args:?} failed: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn explains_the_recorded_build_without_loading_or_modifying_the_workspace() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let missing = anneal(root, &["explain", "//pkg"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("anneal build //pkg:pkg"));
    assert!(!root.join(".anneal").exists());

    let pkg = root.join("pkg");
    fs::create_dir(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
genrule(name = "pkg", srcs = ["msg.txt"], outs = ["out"],
        cmd = "cat $(SRCS) > $(OUTS)", deterministic = True)
"#,
    )
    .unwrap();
    fs::write(pkg.join("msg.txt"), "one").unwrap();
    ok(root, &["build", "//pkg"]);
    let first = ok(root, &["explain", "//pkg:pkg", "--json"]);
    // Reading local history should work even without CI cache credentials.
    assert_eq!(
        ok(
            root,
            &["explain", "//pkg:pkg", "--json", "--remote-cache", "gha"]
        ),
        first
    );
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["ok"], true);
    assert_eq!(first["has_baseline"], false);
    assert_eq!(first["actions"][0]["outcome"], "executed");
    assert!(first["actions"][0].get("trust").is_none());
    assert!(first["actions"][0].get("inputs").is_none());

    let second = ok(root, &["build", "//pkg:pkg", "--explain"]);
    assert!(
        second.contains("local cache hit, action key unchanged"),
        "{second}"
    );
    fs::write(pkg.join("msg.txt"), "two").unwrap();
    let changed = ok(root, &["build", "--explain", "//pkg"]);
    assert!(changed.contains("changed file msg.txt"), "{changed}");
    let report = ok(root, &["explain", "//pkg", "--trust", "--json"]);
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let action = &json["actions"][0];
    assert_eq!(action["comparison"], "changed");
    assert_eq!(action["changes"][0]["input"], "file msg.txt");
    assert!(action["trust"]["provenance"]["tier"].is_string());

    fs::write(pkg.join("BUILD"), "invalid(").unwrap();
    assert!(!anneal(root, &["build", "//pkg"]).status.success());
    assert_eq!(ok(root, &["explain", "//pkg", "--trust", "--json"]), report);
    assert!(ok(root, &["explain", "//pkg", "--trust"]).contains("grade="));
}
