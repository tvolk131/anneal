//! Exercise the entire pinned source → Cargo → service → test path, then
//! change the local adapter and check that plain affected verification fails.
mod common;
use common::{commit_seed as commit, local_json as run, write_file as put};

use serde_json::Value;
use std::fs;
use std::path::Path;

#[test]
fn github_library_runs_as_a_private_service_and_catches_a_regression() {
    if std::env::var("ANNEAL_NETWORK_TESTS").as_deref() != Ok("1") {
        eprintln!("set ANNEAL_NETWORK_TESTS=1 to fetch the pinned GitHub archive");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/pinned-search");
    for name in [
        "search.lock",
        "search.rs",
        "check.py",
        "BUILD.anneal",
        "anneal.toml",
    ] {
        fs::copy(example.join(name), root.join(name)).unwrap();
    }
    put(root, ".gitignore", ".anneal/\n");
    commit(root);
    let check = |r: &Value, failed: bool| {
        assert_eq!(r["ok"], !failed);
        assert_eq!(r["complete"], true);
        let test = r["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["action"] == "command_test //:integration")
            .unwrap();
        assert_eq!(test["cache"], "none");
        assert_eq!(test["cases"]["total"], 1);
        assert_eq!(test["cases"]["failed"], usize::from(failed));
        assert!(!root.join("src").exists());
        assert!(!root.join("Cargo.toml").exists());
    };
    let initial = run(root, &["verify", "--full"], 0);
    check(&initial, false);
    assert_eq!(
        initial["scope"]["input_groups"],
        serde_json::json!(["//:matcher"])
    );
    let adapter = fs::read_to_string(root.join("search.rs")).unwrap();
    put(
        root,
        "search.rs",
        &adapter.replace("\"pear\"", "\"banana\""),
    );
    let red = run(root, &["verify"], 1);
    check(&red, true);
    assert_eq!(red["mode"], "affected");
    put(root, "search.rs", &adapter);
    let recovery = run(root, &["verify", "//:integration"], 0);
    check(&recovery, false);
    assert_eq!(recovery["summary"]["executed"], 1);
}
