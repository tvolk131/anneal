use serde_json::Value;
use std::{fs, process::Command};

#[test]
fn offline_reference_even_with_broken_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("anneal.toml"), "broken [").unwrap();
    fs::write(
        root.join("BUILD"),
        r#"python_workspace(name="py", wheel=True)"#,
    )
    .unwrap();
    let run = |args: &[&str], code| {
        let output = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .args(args)
            .arg("--json")
            .current_dir(root)
            .env(
                "XDG_CONFIG_HOME",
                root.canonicalize().unwrap().join("config"),
            )
            .env("ANNEAL_REMOTE_CACHE_TOKEN", "private-reference-marker")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("private-reference-marker"));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let rules = run(&["rules"], 0);
    assert_eq!(
        rules["rules"].as_array().unwrap().len(),
        anneal_rules::builtin_rules().kinds().count()
    );
    let py = run(&["rules", "python_workspace", "--examples"], 0);
    assert!(py["rules"][0]["example"]
        .as_str()
        .unwrap()
        .contains("wheel"));
    assert!(py["rules"][0]["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["name"] == "wheel" && a["type"] == "string" && a["required"] == false));
    assert!(run(&["rules", "missing"], 2)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("anneal rules"));
    let paths = run(&["config", "paths"], 0);
    assert_eq!(paths["files"][0]["exists"], true);
    assert_eq!(
        paths["files"][1]["path"],
        root.canonicalize()
            .unwrap()
            .join("config/anneal/config.toml")
            .to_str()
            .unwrap()
    );
    assert_eq!(paths["files"][2]["exists"], false);
    assert!(run(&["describe"], 2)["error"]["message"]
        .as_str()
        .unwrap()
        .contains("anneal rules python_workspace --examples"));
    assert!(!root.join(".anneal").exists());
}
