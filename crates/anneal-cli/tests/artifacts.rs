use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], exit: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_MACHINE_JOBS")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn successful_pattern_and_verify_keep_member_deltas_across_failures() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    run(root, &["inspect", "//:bundle"], 2);
    assert!(!root.join(".anneal").exists());
    let original = r#"
genrule(name="web",out_dirs=["dist"],cmd="mkdir -p dist && printf aa > dist/a && printf b > dist/b",deterministic=True)
tar_pkg(name="bundle",deps={"//:web":"web"},prefix="release")
"#;
    fs::write(root.join("BUILD"), original).unwrap();
    run(root, &["build", "//..."], 0);
    let list = run(root, &["outputs", "//:bundle"], 0);
    assert_eq!(list["outputs"][0]["path"], "bundle.tar.gz");
    assert!(list["outputs"][0]["bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        run(root, &["inspect", "//:web"], 0)["outputs"][0]["bytes"],
        3
    );
    let tar = run(root, &["inspect", "//:bundle", "--files"], 0);
    assert!(tar["outputs"][0]["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["path"] == "release/web/a" && e["bytes"] == 2));
    run(root, &["diff", "//:bundle"], 2);
    fs::write(
        root.join("BUILD"),
        original.replace("printf aa", "exit 1 && printf aa"),
    )
    .unwrap();
    run(root, &["build", "//:bundle"], 1);
    assert_eq!(list, run(root, &["outputs", "//:bundle"], 0));
    fs::write(
        root.join("BUILD"),
        original
            .replace("printf aa", "printf aaa")
            .replace("dist/b", "dist/c"),
    )
    .unwrap();
    run(root, &["verify", "--full"], 0);
    for (label, prefix) in [("//:web", ""), ("//:bundle", "release/web/")] {
        let diff = run(root, &["diff", label, "--against", "previous"], 0);
        let rows = diff["changes"].as_array().unwrap();
        for (name, change, delta) in [("a", "changed", 1), ("b", "removed", -1), ("c", "added", 1)]
        {
            assert!(
                rows.iter()
                    .any(|row| row["member"] == format!("{prefix}{name}")
                        && row["change"] == change
                        && row["bytes_delta"] == delta),
                "{diff}"
            );
        }
    }
    run(root, &["build", "//:bundle"], 0);
    assert!(run(root, &["diff", "//:bundle"], 0)["changes"]
        .as_array()
        .unwrap()
        .is_empty());
    fs::write(root.join("BUILD"), "broken (").unwrap();
    assert_eq!(
        run(root, &["inspect", "//:web"], 0)["outputs"][0]["bytes"],
        4
    );
}

#[test]
fn dropped_output_warns_and_failed_export_never_replaces_a_file() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("BUILD"),
        r#"genrule(name="g",outs=["one","two"],cmd="echo foo > one && echo bar > two")"#,
    )
    .unwrap();
    run(root, &["build", "//:g"], 0);
    fs::write(
        root.join("BUILD"),
        r#"genrule(name="g",outs=["one"],cmd="echo foo > one")"#,
    )
    .unwrap();
    fs::write(root.join("saved"), "keep").unwrap();
    run(root, &["build", "//:g", "--out", "saved"], 2);
    assert_eq!(fs::read_to_string(root.join("saved")).unwrap(), "keep");
    let report = run(root, &["verify", "//:g"], 0);
    assert!(report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "output_removed" && w["path"] == "two"));
    assert_eq!(
        run(root, &["diff", "//:g"], 0)["changes"][0]["change"],
        "removed"
    );
}

#[test]
fn wheel_and_test_discovery_follow_explicit_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let put = |name: &str, text: &str| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    put(
        "pyproject.toml",
        r#"[project]
name = "demo"
version = "1.0.0"
requires-python = ">=3.10"
[build-system]
requires = ["uv_build>=0.9,<0.12"]
build-backend = "uv_build"
"#,
    );
    put(
        "uv.lock",
        r#"version = 1
revision = 3
requires-python = ">=3.10"
[[package]]
name = "demo"
version = "1.0.0"
source = { editable = "." }
"#,
    );
    put("src/demo/__init__.py", "ANSWER = 42");
    put("src/demo/py.typed", "");
    put(
        "tests/test_first.py",
        "import unittest\nclass A(unittest.TestCase):\n    def test_ok(self): pass",
    );
    put("tests/test_more.py","import unittest, demo\nclass B(unittest.TestCase):\n    def test_answer(self): self.assertEqual(demo.ANSWER,42)");
    let build = r#"python_workspace(name="lib",srcs=["src/demo/__init__.py","tests/test_first.py"],test=["-m","unittest","discover","-s","tests"],wheel="demo-1.0.0-py3-none-any.whl")"#;
    put("BUILD", build);
    let verify = || run(root, &["verify", "--full"], 0);
    let cases = |report: &Value| {
        report["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|a| a["cases"]["total"].as_u64())
            .unwrap()
    };
    let before = verify();
    for target in ["//:lib", "//..."] {
        assert_eq!(
            run(root, &["test", target], 0)["warnings"],
            before["warnings"]
        );
    }
    assert_eq!(cases(&before), 1);
    for path in ["src/demo/py.typed", "tests/test_more.py"] {
        assert!(
            before["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["code"] == "undeclared_python_input" && w["path"] == path),
            "{before}"
        );
    }
    let marker = || {
        run(root, &["inspect", "//:lib", "--files"], 0)["outputs"][0]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "demo/py.typed")
    };
    assert!(!marker());
    put(
        "BUILD",
        &build.replace(
            "srcs=[",
            r#"srcs=["src/demo/py.typed","tests/test_more.py","#,
        ),
    );
    let after = verify();
    assert_eq!(cases(&after), 2);
    assert!(after["warnings"].as_array().unwrap().is_empty());
    assert!(marker());
    assert!(run(root, &["diff", "//:lib"], 0)["changes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["member"] == "demo/py.typed" && d["change"] == "added"));
}

#[test]
fn inspect_transitive_outputs_and_select_a_text_file_without_rebuilding() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(name="types",outs=["api.ts","empty"],cmd="echo 'type A = string' > api.ts && : > empty")
tar_pkg(name="release",deps=["//:types"])
"#,
    )
    .unwrap();
    run(root, &["build", "//:release"], 0);
    fs::write(root.join("BUILD"), "broken (").unwrap();
    run(root, &["inspect", "//:types", "--text"], 2);
    run(root, &["inspect", "//:types", "../api.ts", "--text"], 2);
    assert_eq!(
        run(root, &["inspect", "//:types", "api.ts", "--text"], 0)["text"],
        "type A = string\n"
    );
    assert_eq!(
        run(root, &["inspect", "//:types", "empty"], 0)["outputs"][0]["bytes"],
        0
    );
    run(root, &["inspect", "//:release", "--text"], 2);
}
