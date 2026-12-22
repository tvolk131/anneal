//! Failure explanations: evidence-backed chains, honest non-links, the opt-in
//! compact result and suggested next commands. Offline shell fixtures only,
//! plus the generated client example when its toolchains are on PATH.
mod common;
use common::{commit_seed as commit, write_file as put};

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

fn scratch() -> tempfile::TempDir {
    // The Linux CI container mounts the source checkout read-only.
    tempfile::tempdir().unwrap()
}

fn anneal(root: &Path, args: &[&str]) -> Output {
    common::workspace_command(root, "local")
        .args(args)
        .output()
        .unwrap()
}

fn json_run(root: &Path, args: &[&str], exit: i32) -> Value {
    let out = anneal(root, args);
    assert_eq!(out.status.code(), Some(exit), "{args:?}: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
}

/// schema.txt -> //api:api (types) -> //gen:client (client.txt) -> //web:test,
/// plus a required suite that reads nothing from the change and always fails.
fn chain_workspace(root: &Path) {
    put(root, "api/schema.txt", "title: str\n");
    put(
        root,
        "api/BUILD",
        r#"genrule(name="api", srcs=["schema.txt"], outs=["types"], cmd="cat schema.txt > types", deterministic=True)"#,
    );
    put(
        root,
        "gen/BUILD",
        r#"genrule(name="client", deps=["//api:api"], outs=["client.txt"], cmd="cat types > client.txt", deterministic=True)"#,
    );
    put(
        root,
        "web/BUILD",
        r#"command_test(name="test", deps=["//gen:client"], cmd="if grep -q int client.txt; then echo 'client.txt:1: error: title must be a string' >&2; exit 1; fi", deterministic=True)"#,
    );
    put(
        root,
        "other/BUILD",
        r#"command_test(name="unrelated", cmd="echo 'clock skew detected' >&2; exit 1")"#,
    );
    put(
        root,
        "anneal.toml",
        "[[verify.required]]\ntarget = \"//other:unrelated\"\nkind = \"test\"\n",
    );
    commit(root);
    put(root, "api/schema.txt", "title: int\n");
}

fn failure<'a>(failures: &'a Value, target: &str) -> &'a Value {
    failures
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["target"] == target)
        .unwrap_or_else(|| panic!("no failure for {target}: {failures:#}"))
}

fn targets(chain: &Value) -> Vec<&str> {
    chain
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["target"].as_str().unwrap())
        .collect()
}

#[test]
fn multi_hop_chain_is_traced_through_routed_artifacts() {
    let tmp = scratch();
    let root = tmp.path();
    chain_workspace(root);
    let report = json_run(root, &["verify", "--json", "--compact"], 1);
    let web = failure(&report["failures"], "//web:test");
    assert_eq!(web["evidence"], "generated_input", "{web:#}");
    assert_eq!(web["input_scan"], "complete");
    assert_eq!(web["changed_files"], json!(["api/schema.txt"]));
    assert_eq!(
        targets(&web["chain"]),
        ["//api:api", "//gen:client", "//web:test"]
    );
    let chain = web["chain"].as_array().unwrap();
    assert_eq!(chain[0]["reads"], "schema.txt");
    assert!(chain[0]["artifact"].is_null());
    assert_eq!(chain[0]["status"], "executed");
    for hop in &chain[1..] {
        assert_eq!(hop["artifact"]["digest"].as_str().unwrap().len(), 64);
    }
    assert_eq!(chain[1]["reads"], "types");
    assert_eq!(chain[2]["reads"], "client.txt");
    assert_eq!(chain[2]["status"], "failed");
    // Selection is reported separately from the data-flow evidence.
    assert_eq!(web["selected_by"]["reason"], "downstream");
    assert_eq!(
        web["selected_by"]["path"],
        json!(["//web:test", "//gen:client", "//api:api"])
    );
    assert!(web["diagnostic"]["message"]
        .as_str()
        .unwrap()
        .contains("title must be a string"));
}

#[test]
fn unrelated_failure_is_not_attributed_to_the_edit() {
    let tmp = scratch();
    let root = tmp.path();
    chain_workspace(root);
    let report = json_run(root, &["verify", "--json", "--compact"], 1);
    let other = failure(&report["failures"], "//other:unrelated");
    assert_eq!(other["evidence"], "selection_only", "{other:#}");
    assert_eq!(other["selected_by"]["reason"], "required");
    assert!(other.get("chain").is_none());
    assert!(other.get("changed_files").is_none());
    assert!(other["diagnostic"]["message"]
        .as_str()
        .unwrap()
        .contains("clock skew"));
    assert!(other["next"].as_array().unwrap().contains(&json!([
        "anneal",
        "why-not",
        "//other:unrelated"
    ])));

    // A workspace-wide fallback is conservative selection, not a cause.
    put(root, "README", "unowned edit");
    let wide = json_run(root, &["verify", "--json", "--compact"], 1);
    let other = failure(&wide["failures"], "//other:unrelated");
    assert_eq!(other["evidence"], "selection_only");
    assert_eq!(other["selected_by"]["reason"], "unowned_change");
    assert_eq!(other["selected_by"]["files"], json!(["README"]));
    // The genuine data-flow chain survives the wider selection.
    let web = failure(&wide["failures"], "//web:test");
    assert_eq!(web["evidence"], "generated_input");
    assert_eq!(web["changed_files"], json!(["api/schema.txt"]));
}

#[test]
fn producer_failure_reads_the_change_directly_and_blocks_consumers() {
    let tmp = scratch();
    let root = tmp.path();
    put(root, "api/gen.sh", "cat schema.txt\n");
    put(root, "api/schema.txt", "ok\n");
    put(
        root,
        "api/BUILD",
        r#"genrule(name="api", srcs=["gen.sh", "schema.txt"], outs=["types"], cmd="sh gen.sh > types", deterministic=True)"#,
    );
    put(
        root,
        "web/BUILD",
        r#"command_test(name="test", deps=["//api:api"], cmd="test -s types", deterministic=True)"#,
    );
    commit(root);
    put(
        root,
        "api/gen.sh",
        "echo 'gen.sh: line 1: unsupported field' >&2; exit 3\n",
    );
    let report = json_run(root, &["verify", "--json", "--compact"], 1);
    assert_eq!(report["failures"].as_array().unwrap().len(), 1);
    let api = failure(&report["failures"], "//api:api");
    assert_eq!(api["evidence"], "direct_input", "{api:#}");
    assert_eq!(api["changed_files"], json!(["api/gen.sh"]));
    assert_eq!(api["chain"][0]["reads"], "gen.sh");
    assert_eq!(api["blocked"], 1);
    assert_eq!(api["selected_by"]["reason"], "changed_package");
    assert_eq!(report["counts"]["blocked"], 1);
}

#[test]
fn compact_result_is_opt_in_and_full_report_keeps_v1_defaults() {
    let tmp = scratch();
    let root = tmp.path();
    chain_workspace(root);
    let full = json_run(root, &["verify", "--json"], 1);
    assert_eq!(full["version"], 1);
    for key in ["failure_explanations", "next", "format", "failures"] {
        assert!(full.get(key).is_none(), "default report gained {key}");
    }
    assert!(full["actions"].is_array() && full["scope"].is_object());

    let explained = json_run(root, &["verify", "--json", "--explain"], 1);
    assert_eq!(
        explained["failure_explanations"].as_array().unwrap().len(),
        2
    );
    assert!(explained["next"].is_array());

    let compact = json_run(root, &["verify", "--json", "--compact"], 1);
    assert_eq!(compact["version"], 1);
    assert_eq!(compact["format"], "compact");
    assert_eq!(compact["command"], "verify");
    assert_eq!(compact["ok"], false);
    assert_eq!(compact["mode"], "affected");
    assert_eq!(compact["counts"]["failed"], 2);
    assert!(compact.get("actions").is_none());
    let keys: Vec<_> = compact.as_object().unwrap().keys().cloned().collect();
    for key in ["counts", "failures", "next", "ok", "complete", "selection"] {
        assert!(keys.iter().any(|k| k == key), "{key} missing: {keys:?}");
    }
    let bytes = serde_json::to_vec(&compact).unwrap().len();
    let full_bytes = serde_json::to_vec(&full).unwrap().len();
    assert!(bytes < full_bytes, "compact {bytes} >= full {full_bytes}");

    // --compact requires --json and leaves the human output alone.
    assert_eq!(
        anneal(root, &["verify", "--compact"]).status.code(),
        Some(2)
    );
}

#[test]
fn next_commands_are_runnable_and_ordered() {
    let tmp = scratch();
    let root = tmp.path();
    chain_workspace(root);
    let report = json_run(
        root,
        &["verify", "--base", "HEAD", "--json", "--compact"],
        1,
    );
    let next = report["next"].as_array().unwrap();
    let web = failure(&report["failures"], "//web:test");
    // Inspect the nearest producer's recorded output, then rerun the step.
    assert_eq!(
        web["next"],
        json!([
            ["anneal", "inspect", "//gen:client"],
            ["anneal", "test", "//web:test"]
        ])
    );
    let other = failure(&report["failures"], "//other:unrelated");
    assert!(other["next"].as_array().unwrap().contains(&json!([
        "anneal",
        "why-not",
        "//other:unrelated",
        "--base",
        "HEAD"
    ])));
    assert_eq!(next.last().unwrap(), &json!(["anneal", "retry"]));
    assert_eq!(
        next.iter()
            .filter(|c| *c == &json!(["anneal", "retry"]))
            .count(),
        1
    );

    // Every suggested anneal command parses and the read-only ones succeed.
    let inspect = anneal(root, &["inspect", "//gen:client", "--json"]);
    assert_eq!(inspect.status.code(), Some(0), "{inspect:?}");
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("client.txt"));
    let why = json_run(
        root,
        &["why-not", "//other:unrelated", "--base", "HEAD", "--json"],
        0,
    );
    assert_eq!(why["reason"], "required");

    // Human output keeps the existing lines and adds the chain and next steps.
    // Producers are cache hits on this repeat run, and the chain says so.
    let out = anneal(root, &["verify"]);
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("  FAIL  "), "{text}");
    assert!(
        text.contains(
            "why    api/schema.txt -> //api:api (cached) -> types -> //gen:client (cached) -> client.txt -> //web:test (failed)"
        ),
        "{text}"
    );
    assert!(text.contains("why    no changed file reaches this action's inputs"));
    assert!(text.contains("selected by [[verify.required]]"));
    assert!(text.contains("error  client.txt:1"), "{text}");
    assert!(text.contains("Retry failed managed steps with anneal retry."));
    assert!(
        text.contains("Next:\n  anneal inspect //gen:client\n"),
        "{text}"
    );
}

#[test]
fn full_and_retry_runs_do_not_invent_a_change_link() {
    let tmp = scratch();
    let root = tmp.path();
    chain_workspace(root);
    let full = json_run(root, &["verify", "--full", "--json", "--compact"], 1);
    let web = failure(&full["failures"], "//web:test");
    assert_eq!(web["evidence"], "no_change_set");
    assert_eq!(web["selected_by"]["reason"], "full_workspace");
    assert!(web.get("chain").is_none());
    let explained = json_run(root, &["retry", "--json"], 1);
    assert!(explained.get("failure_explanations").is_none());
    let retry = json_run(root, &["retry", "--json", "--compact"], 1);
    assert_eq!(retry["command"], "retry");
    assert_eq!(retry["format"], "compact");
    assert_eq!(retry["mode"], "retry");
    let web = failure(&retry["failures"], "//web:test");
    assert_eq!(web["evidence"], "no_change_set");
    assert!(web.get("chain").is_none());
    assert_eq!(anneal(root, &["retry", "--compact"]).status.code(), Some(2));
}

fn on_path(tool: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file()))
        .unwrap_or(false)
}

#[test]
fn generated_client_example_explains_schema_to_decoder_failure() {
    if !["python3", "uv", "node", "npm"].iter().all(|t| on_path(t)) {
        eprintln!("skipping: python3, uv, node and npm are required");
        return;
    }
    let tmp = scratch();
    let root = tmp.path();
    let example: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/api-client");
    for path in [
        ".gitignore",
        "anneal.toml",
        "api/BUILD.anneal",
        "api/schema.py",
        "api/pyproject.toml",
        "api/uv.lock",
        "codegen/BUILD.anneal",
        "codegen/generate.mjs",
        "codegen/package-lock.json",
        "codegen/package.json",
        "web/BUILD.anneal",
        "web/item.test.mjs",
        "web/package-lock.json",
        "web/package.json",
    ] {
        put(root, path, &fs::read_to_string(example.join(path)).unwrap());
    }
    commit(root);
    let schema = fs::read_to_string(root.join("api/schema.py")).unwrap();
    put(
        root,
        "api/schema.py",
        &schema.replace("title: str", "title: int"),
    );
    let report = json_run(root, &["verify", "--json", "--compact"], 1);
    let web = failure(&report["failures"], "//web:app");
    assert_eq!(web["evidence"], "generated_input", "{web:#}");
    assert_eq!(web["changed_files"], json!(["api/schema.py"]));
    let chain = targets(&web["chain"]);
    assert_eq!(chain.first(), Some(&"//api:schema"), "{chain:?}");
    assert!(chain.contains(&"//codegen:client"), "{chain:?}");
    assert_eq!(chain.last(), Some(&"//web:app"));
    assert_eq!(web["selected_by"]["reason"], "downstream");
}
