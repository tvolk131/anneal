//! Advisory script probes keep the original sandbox boundary intact.
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let s = String::from_utf8(out.stdout).unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{s} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!s.contains("private-value"), "{s}");
    serde_json::from_str(&s).unwrap()
}

#[test]
fn advisory_probe_keeps_inputs_sealed_and_reports_only_keys_and_relative_paths() {
    for (file, tool, cmd, script) in [
        (
            "test.py",
            "python",
            "python3 -I test.py",
            r#"
import os, subprocess
print(os.environ["SAMPLE"])
assert open("data").read() == "hi"
subprocess.run(["cat", "data"], check=True)
open("missing").read()
"#,
        ),
        (
            "test.cjs",
            "node",
            "node test.cjs",
            r#"
const fs = require("node:fs");
console.log(process.env.SAMPLE);
if(fs.readFileSync("data", "utf8") !== "hi") throw Error("mismatch");
require("node:child_process").execFileSync("cat", ["data"]);
fs.readFileSync("missing");
"#,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(file), script).unwrap();
        fs::write(root.join("data"), "hi").unwrap();
        fs::write(root.join("unused"), "other").unwrap();
        fs::write(root.join("missing"), "exists on host").unwrap();
        let build = |files: &str| {
            format!(
                r#"command_test(name="check", srcs=["{file}", "data", "unused"{files}], toolchains=["{tool}"], cmd="{cmd}", env={{"SAMPLE":"private-value"}}, deterministic=True)"#
            )
        };
        fs::write(root.join("BUILD"), build("")).unwrap();
        let args = ["sense", "//:check"];
        let data = run(root, &args, 1);
        assert_eq!(data["advisory"], true);
        assert_eq!(data["ok"], false);
        assert_eq!(data["undeclared_reads"], json!(["missing"]), "{data}");
        assert_eq!(data["unobserved_inputs"], json!(["unused"]), "{data}");
        let events = &data["observations"];
        assert!(
            events["environment"]
                .as_array()
                .unwrap()
                .contains(&json!("SAMPLE")),
            "{data}"
        );
        assert!(
            events["tools"].as_array().unwrap().contains(&json!("cat")),
            "{data}"
        );
        fs::write(root.join("BUILD"), build(", \"missing\"")).unwrap();
        let check = ["verify", "//:check"];
        assert_eq!(run(root, &check, 0)["summary"]["executed"], 1);
        let data = run(root, &args, 0);
        assert_eq!(data["ok"], true);
        assert_eq!(data["undeclared_reads"], json!([]), "{data}");
        assert_eq!(run(root, &check, 0)["summary"]["local_hits"], 1);
    }
}

#[test]
fn rejects_compound_shell_commands() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(
        tmp.path().join("BUILD"),
        r#"command_test(name="check", cmd="python3 check.py || true")"#,
    )
    .unwrap();
    let data = run(tmp.path(), &["sense", "//:check"], 2);
    assert!(data.to_string().contains("single literal"), "{data}");
}
