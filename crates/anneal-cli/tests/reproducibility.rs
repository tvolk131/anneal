//! Public end-to-end tests for `anneal reproducibility <check|diagnose>`
//! across custom (`genrule`) and stock (`tar_pkg`, `oci_image`) build targets.

mod common;
use common::run_json;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_EXECUTION_POLICY")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_REMOTE_CACHE_TOKEN")
        .env_remove("ANNEAL_HERMIT_BIN")
        .env_remove("ANNEAL_HERMIT_SHA256");
    cmd
}

fn run_raw(cmd: &mut Command, expected_code: i32) -> Output {
    let out = cmd.output().expect("run anneal");
    assert_eq!(
        out.status.code(),
        Some(expected_code),
        "unexpected exit status.\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

#[test]
fn custom_genrule_check_matches_attests_and_reports_empirical_scope() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("input.txt"), "deterministic payload\n").unwrap();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "stable",
    srcs = ["input.txt"],
    outs = ["out.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS)",
)
"#,
    )
    .unwrap();

    let doc = run_json(
        cli(root).args(["reproducibility", "check", "//:stable", "--replicates", "3"]),
        0,
    );
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["mode"], "check");
    assert_eq!(doc["status"], "matched");
    assert_eq!(doc["target"], "//:stable");
    assert_eq!(doc["replicates_requested"], 3);
    assert_eq!(doc["replicates_completed"], 3);
    assert_eq!(doc["summary"]["total_actions"], 1);
    assert_eq!(doc["summary"]["matched"], 1);
    assert_eq!(doc["summary"]["conflicts"], 0);
    assert_eq!(doc["summary"]["key_drift"], 0);
    assert_eq!(doc["summary"]["missing_or_added"], 0);
    assert_eq!(doc["summary"]["eligible"], 1);
    assert_eq!(doc["summary"]["attested"], 1);
    assert_eq!(doc["summary"]["recorded_conflicts"], 0);
    assert!(doc["scope"]["note"]
        .as_str()
        .unwrap()
        .contains("do not prove universal determinism"));

    let action = &doc["actions"][0];
    assert_eq!(action["status"], "matched");
    assert_eq!(action["eligible"], true);
    assert_eq!(action["attested"], true);
    assert_eq!(action["conflict_recorded"], false);

    // Human-readable output also succeeds and surfaces empirical scope.
    let human = run_raw(cli(root).args(["reproducibility", "check", "//:stable"]), 0);
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("MATCHED"), "{stdout}");
    assert!(stdout.contains("Scope:"), "{stdout}");
    assert!(stdout.contains("[attested]"), "{stdout}");
}

#[test]
fn stock_rules_tar_pkg_and_oci_image_check_cleanly_under_perturbations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("alpha.txt"), "alpha content\n").unwrap();
    fs::write(root.join("beta.txt"), "beta content\n").unwrap();
    fs::write(
        root.join("BUILD"),
        r#"
tar_pkg(
    name = "bundle",
    srcs = ["alpha.txt", "beta.txt"],
    out = "bundle.tar.gz",
    compression = "gzip",
)

oci_image(
    name = "image",
    srcs = ["alpha.txt", "beta.txt"],
    out = "image.oci.tar",
)
"#,
    )
    .unwrap();

    for target in ["//:bundle", "//:image"] {
        let doc = run_json(cli(root).args(["reproducibility", "check", target]), 0);
        assert_eq!(doc["ok"], true, "{target}: {doc}");
        assert_eq!(doc["status"], "matched", "{target}: {doc}");
        assert_eq!(doc["summary"]["conflicts"], 0, "{target}: {doc}");
        assert_eq!(doc["summary"]["key_drift"], 0, "{target}: {doc}");
        assert!(
            doc["summary"]["matched"].as_u64().unwrap() >= 1,
            "{target}: {doc}"
        );
        assert!(
            doc["summary"]["attested"].as_u64().unwrap() >= 1,
            "{target}: {doc}"
        );
    }
}

#[test]
fn nondeterministic_genrule_records_quarantine_and_emits_bounded_diagnose_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "nondet",
    outs = ["out.txt"],
    deterministic = True,
    cmd = "printf 'header\nnonce=%s\nfooter\n' \"$(od -An -tx1 -N16 /dev/urandom | tr -d ' \\n')\" > $(OUTS)",
)
"#,
    )
    .unwrap();

    // `check` exits 1, records quarantine, and does not emit preview diffs.
    let check_doc = run_json(cli(root).args(["reproducibility", "check", "//:nondet"]), 1);
    assert_eq!(check_doc["ok"], false);
    assert_eq!(check_doc["status"], "diverged");
    assert_eq!(check_doc["summary"]["conflicts"], 1);
    assert_eq!(check_doc["summary"]["recorded_conflicts"], 1);
    assert_eq!(check_doc["summary"]["attested"], 0);

    let act = &check_doc["actions"][0];
    assert_eq!(act["status"], "conflict");
    assert_eq!(act["conflict_recorded"], true);
    assert_eq!(act["changed_paths"], serde_json::json!(["out.txt"]));
    assert!(act.get("diffs").is_none());

    // The invoking store must now have a durable quarantine record for the action key.
    let quarantined = run_json(cli(root).args(["cache", "quarantine"]), 0);
    let keys = quarantined["quarantined"].as_array().unwrap();
    assert_eq!(keys.len(), 1, "{quarantined}");
    assert_eq!(keys[0]["key"], act["key"]);

    // `diagnose` emits bounded unified text diffs for small text outputs.
    let diag_doc = run_json(
        cli(root).args([
            "reproducibility",
            "diagnose",
            "//:nondet",
            "--max-diff-lines",
            "10",
        ]),
        1,
    );
    assert_eq!(diag_doc["ok"], false);
    assert_eq!(diag_doc["mode"], "diagnose");
    assert_eq!(diag_doc["status"], "diverged");
    let diffs = diag_doc["actions"][0]["diffs"].as_array().unwrap();
    assert_eq!(diffs.len(), 1, "{diag_doc}");
    assert_eq!(diffs[0]["path"], "out.txt");
    assert_eq!(diffs[0]["kind"], "text_diff");
    let lines = diffs[0]["lines"].as_array().unwrap();
    assert!(lines.len() <= 10, "{diffs:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.as_str().unwrap().starts_with("-nonce=")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.as_str().unwrap().starts_with("+nonce=")),
        "{lines:?}"
    );

    // Human-readable `diagnose` shows CONFLICT, changed paths, diff, and hint.
    let human = run_raw(
        cli(root).args(["reproducibility", "diagnose", "//:nondet"]),
        1,
    );
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("CONFLICT"), "{stdout}");
    assert!(stdout.contains("changed paths: out.txt"), "{stdout}");
    assert!(stdout.contains("diff out.txt"), "{stdout}");
    assert!(stdout.contains("hint:"), "{stdout}");
}

#[test]
fn multi_action_dag_distinguishes_upstream_conflict_from_downstream_key_drift() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "producer",
    outs = ["stamp.txt"],
    deterministic = True,
    cmd = "printf 'id=%s\n' \"$(od -An -tx1 -N12 /dev/urandom | tr -d ' \\n')\" > $(OUTS)",
)

tar_pkg(
    name = "consumer",
    deps = ["//:producer"],
    out = "consumer.tar.gz",
    compression = "gzip",
)
"#,
    )
    .unwrap();

    let doc = run_json(
        cli(root).args(["reproducibility", "diagnose", "//:consumer"]),
        1,
    );
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["status"], "diverged");
    assert_eq!(doc["summary"]["total_actions"], 2);
    assert_eq!(doc["summary"]["conflicts"], 1);
    assert_eq!(doc["summary"]["key_drift"], 1);
    assert_eq!(doc["summary"]["recorded_conflicts"], 1);
    assert_eq!(doc["summary"]["attested"], 0);

    let actions = doc["actions"].as_array().unwrap();
    let prod = actions
        .iter()
        .find(|a| a["status"] == "conflict")
        .expect("producer conflict");
    let cons = actions
        .iter()
        .find(|a| a["status"] == "key_drift")
        .expect("consumer key_drift");

    assert_eq!(prod["conflict_recorded"], true);
    assert_eq!(cons["conflict_recorded"], false);
    assert_eq!(cons["key_drift"], true);
    assert_eq!(cons["distinct_keys"].as_array().unwrap().len(), 2);
    assert!(
        cons["hint"]
            .as_str()
            .unwrap()
            .contains(prod["name"].as_str().unwrap()),
        "consumer hint should cite upstream producer conflict: {cons}"
    );
}

#[test]
fn non_cacheable_genrule_matches_without_attestation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "uncached",
    outs = ["out.txt"],
    cmd = "echo stable-text > $(OUTS)",
)
"#,
    )
    .unwrap();

    let doc = run_json(
        cli(root).args(["reproducibility", "check", "//:uncached"]),
        0,
    );
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["status"], "matched");
    assert_eq!(doc["summary"]["matched"], 1);
    assert_eq!(doc["summary"]["eligible"], 0);
    assert_eq!(doc["summary"]["attested"], 0);
    assert_eq!(doc["actions"][0]["eligible"], false);
    assert_eq!(doc["actions"][0]["attested"], false);
}

#[test]
fn global_execution_policy_propagates_to_replicates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "epoch",
    outs = ["epoch.txt"],
    deterministic = True,
    cmd = "if [ -n \"${SOURCE_DATE_EPOCH:-}\" ]; then echo \"$SOURCE_DATE_EPOCH\" > $(OUTS); else od -An -tx1 -N12 /dev/urandom | tr -d ' \\n' > $(OUTS); fi",
)
"#,
    )
    .unwrap();

    // Under standard policy, SOURCE_DATE_EPOCH is unset -> diverges (exit 1).
    let std_doc = run_json(
        cli(root).args([
            "reproducibility",
            "check",
            "//:epoch",
            "--execution-policy",
            "standard",
        ]),
        1,
    );
    assert_eq!(std_doc["status"], "diverged");
    assert_eq!(std_doc["summary"]["conflicts"], 1);

    // Under normalized policy, SOURCE_DATE_EPOCH is fixed -> matches (exit 0).
    let norm_doc = run_json(
        cli(root).args([
            "reproducibility",
            "check",
            "//:epoch",
            "--execution-policy",
            "normalized",
        ]),
        0,
    );
    assert_eq!(norm_doc["ok"], true);
    assert_eq!(norm_doc["status"], "matched");
    assert_eq!(norm_doc["summary"]["attested"], 1);
}

#[test]
fn usage_and_build_errors_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "broken",
    outs = ["out.txt"],
    deterministic = True,
    cmd = "echo failing >&2; exit 1",
)
"#,
    )
    .unwrap();

    // Multi-target pattern rejected with exit 2.
    let pattern_doc = run_json(cli(root).args(["reproducibility", "check", "//..."]), 2);
    assert_eq!(pattern_doc["ok"], false);
    assert_eq!(pattern_doc["error"]["code"], "usage_error");

    // Replicate count outside 2..=16 rejected by CLI parser with exit 2.
    run_raw(
        cli(root).args(["reproducibility", "check", "//:broken", "--replicates", "1"]),
        2,
    );
    run_raw(
        cli(root).args([
            "reproducibility",
            "check",
            "//:broken",
            "--replicates",
            "17",
        ]),
        2,
    );

    // Missing target rejected with exit 2.
    run_raw(cli(root).args(["reproducibility", "check"]), 2);

    // Unknown target fails with exit 2.
    let missing_doc = run_json(
        cli(root).args(["reproducibility", "check", "//:missing"]),
        2,
    );
    assert_eq!(missing_doc["ok"], false);
    assert_eq!(missing_doc["error"]["code"], "build_failed");

    // Failing action fails with exit 2 and never attests.
    let broken_doc = run_json(cli(root).args(["reproducibility", "check", "//:broken"]), 2);
    assert_eq!(broken_doc["ok"], false);
    assert_eq!(broken_doc["error"]["code"], "build_failed");
    assert_eq!(broken_doc["summary"]["attested"], 0);
}

#[test]
fn check_bypasses_warm_invoking_store_and_attests_matching_cached_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("data.txt"), "cached baseline\n").unwrap();
    fs::write(
        root.join("BUILD"),
        r#"
genrule(
    name = "cached",
    srcs = ["data.txt"],
    outs = ["out.txt"],
    deterministic = True,
    cmd = "cat data.txt > $(OUTS)",
)
"#,
    )
    .unwrap();

    // Populate the invoking store first.
    let first_build = run_json(cli(root).args(["build", "//:cached"]), 0);
    assert_eq!(first_build["summary"]["executed"], 1);
    let second_build = run_json(cli(root).args(["build", "//:cached"]), 0);
    assert_eq!(second_build["summary"]["local_hits"], 1);

    // Reproducibility check must still run cold replicates (never fail with unexpected reuse)
    // and cleanly attest the matching target.
    let check_doc = run_json(cli(root).args(["reproducibility", "check", "//:cached"]), 0);
    assert_eq!(check_doc["ok"], true);
    assert_eq!(check_doc["status"], "matched");
    assert_eq!(check_doc["summary"]["attested"], 1);
}
