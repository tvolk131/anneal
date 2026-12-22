//! Integration tests for Track B stronger verification:
//! - portable JSON verification receipts (`verify --receipt PATH`)
//! - baseline-relative no-new-gaps policy (`--no-new-gaps`, `--baseline-receipt`)
//! - per-test identity loss & new-skip tracking (including strict downgrade on equal counts)
//! - fail-closed handling of missing/malformed comparison evidence and unsafe writes
//! - freshness and clean handoff semantics without leaking secrets
mod common;
use common::write_file as put;

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::Path;
use std::process::Command;

fn commit(root: &Path) {
    let status = Command::new("sh")
        .current_dir(root)
        .args([
            "-c",
            "git init -q -b main && git add -A && \
             git -c user.email=t@a.dev -c user.name=T -c commit.gpgsign=false commit -q -m init",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

fn run_json(root: &Path, args: &[&str], expected_code: i32) -> Value {
    common::run_json(
        Command::new(env!("CARGO_BIN_EXE_anneal"))
            .current_dir(root)
            .env("ANNEAL_STORE_DIR", "local")
            .env_remove("ANNEAL_REMOTE_CACHE")
            .args(args),
        expected_code,
    )
}

fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn libtest_cmd(cases: &[(&str, &str)], extra_line: Option<&str>) -> String {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut lines = Vec::new();
    if let Some(extra) = extra_line {
        lines.push(extra.to_owned());
    }
    lines.push(format!("running {} tests", cases.len()));
    for (name, outcome) in cases {
        match *outcome {
            "ok" => passed += 1,
            "FAILED" => failed += 1,
            "ignored" => ignored += 1,
            other => panic!("unexpected libtest outcome {other}"),
        }
        lines.push(format!("test {name} ... {outcome}"));
    }
    let status = if failed == 0 { "ok" } else { "FAILED" };
    lines.push(format!(
        "test result: {status}. {passed} passed; {failed} failed; {ignored} ignored; 0 measured; 0 filtered out; finished in 0.01s"
    ));
    let body = lines.join("\n");
    format!("printf '%s\\n' '{}'", body.replace('\'', "'\\''"))
}

#[test]
fn receipt_captures_execution_metadata_freshness_handoff_and_rejects_unsafe_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let out_dir = tmp.path().join("receipts");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&out_dir).unwrap();

    put(&root, ".gitignore", ".anneal/\n");
    put(&root, "app.py", "print('ok')\n");
    let cmd = libtest_cmd(
        &[("auth::login", "ok"), ("auth::logout", "ok")],
        Some("SECRET_STDOUT_DO_NOT_LEAK=hunter2"),
    );
    put(
        &root,
        "BUILD",
        &format!(r#"command_test(name="suite", srcs=["app.py"], cmd={cmd:?})"#),
    );
    commit(&root);

    // A local baseline can also be shared without repeating the full run.
    let baseline_path = out_dir.join("baseline.json");
    let path = baseline_path.to_str().unwrap();
    let baseline = run_json(&root, &["baseline", "create", "--receipt", path], 0);
    assert_eq!(baseline["receipt"], path);
    assert_eq!(read_json(&baseline_path)["verdict"]["mode"], "baseline");
    let compared = run_json(&root, &["verify", "--full", "--baseline-receipt", path], 0);
    assert_eq!(compared["ok"], true);

    // 1. Clean full verification receipt for handoff.
    let full_receipt = out_dir.join("full.json");
    let full_str = full_receipt.to_str().unwrap();
    let report = run_json(&root, &["verify", "--full", "--receipt", full_str], 0);
    assert_eq!(report["ok"], true);
    assert_eq!(report["complete"], true);
    assert_eq!(report["receipt"], full_str);

    let receipt_raw = fs::read_to_string(&full_receipt).unwrap();
    assert!(
        !receipt_raw.contains("SECRET_STDOUT_DO_NOT_LEAK"),
        "receipt must never include raw tool output"
    );
    assert!(
        !receipt_raw.contains(root.to_str().unwrap()),
        "portable receipt must not embed local absolute workspace path"
    );
    let receipt: Value = serde_json::from_str(&receipt_raw).unwrap();
    assert_eq!(receipt["version"], 1);
    assert_eq!(receipt["kind"], "verification_receipt");
    assert_eq!(receipt["verdict"]["ok"], true);
    assert_eq!(receipt["verdict"]["complete"], true);
    assert_eq!(receipt["verdict"]["managed_ok"], true);
    assert_eq!(receipt["verdict"]["policy"], "default");
    assert_eq!(receipt["verdict"]["mode"], "full");
    assert!(
        receipt["execution"]["configuration"]
            .as_str()
            .unwrap()
            .len()
            >= 16
    );
    assert!(receipt["execution"]["inputs"].as_str().unwrap().len() >= 16);
    assert!(receipt["execution"]["platform"].is_string());
    assert!(receipt["execution"]["exec_mode"].is_string());
    assert_eq!(
        receipt["execution"]["trust_summary"]["native_checks_executed"],
        false
    );
    assert!(!receipt["execution"]["trust_summary"]["isolation_modes"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(receipt["freshness"]["state"], "current");
    assert_eq!(receipt["freshness"]["git_dirty"], false);
    assert!(receipt["freshness"]["git_head"].as_str().unwrap().len() >= 40);
    assert!(receipt["freshness"]["snapshot_digest"].is_string());
    assert_eq!(receipt["gaps"]["kind"], "declared_static_paths");
    assert_eq!(receipt["gaps"]["scan_truncated"], false);
    assert_eq!(receipt["gaps"]["coverage"]["uncovered"], 0);
    assert_eq!(receipt["summary"]["actions"], 1);
    assert_eq!(
        receipt["actions"][0]["identities"]["passed"],
        json!(["auth::login", "auth::logout"])
    );
    assert!(receipt["actions"][0]["identities_digest"].is_string());

    // 2. Refuse unsafe writes: existing file, symlink destination, and directory path.
    let existing_before = receipt_raw.clone();
    let overwrite_err = run_json(&root, &["verify", "--full", "--receipt", full_str], 2);
    assert!(overwrite_err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("already exists"));
    assert_eq!(fs::read_to_string(&full_receipt).unwrap(), existing_before);

    let victim = out_dir.join("victim.txt");
    fs::write(&victim, "keep-me").unwrap();
    let link_dest = out_dir.join("link-receipt.json");
    symlink(&victim, &link_dest).unwrap();
    let link_err = run_json(
        &root,
        &["verify", "--full", "--receipt", link_dest.to_str().unwrap()],
        2,
    );
    assert!(link_err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("already exists"));
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");

    let dir_err = run_json(
        &root,
        &["verify", "--full", "--receipt", out_dir.to_str().unwrap()],
        2,
    );
    assert!(dir_err["error"]["message"].is_string());

    // 3. Clean tree without --full produces an honest non-complete receipt.
    let clean_receipt = out_dir.join("clean.json");
    run_json(
        &root,
        &["verify", "--receipt", clean_receipt.to_str().unwrap()],
        0,
    );
    let clean = read_json(&clean_receipt);
    assert_eq!(clean["verdict"]["ok"], true);
    assert_eq!(clean["verdict"]["complete"], false);
    assert_eq!(clean["freshness"]["state"], "current");
    assert_eq!(clean["freshness"]["git_dirty"], false);
    assert_eq!(clean["summary"]["actions"], 0);
    // Clean empty receipt must fail closed if passed as a baseline receipt.
    let clean_as_base = run_json(
        &root,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            clean_receipt.to_str().unwrap(),
        ],
        2,
    );
    assert!(clean_as_base["error"]["message"]
        .as_str()
        .unwrap()
        .contains("full or baseline"));

    // 4. Dirty tree discloses git_dirty = true while freshness matches run snapshot.
    put(&root, "app.py", "print('edited')\n");
    let dirty_receipt = out_dir.join("dirty.json");
    run_json(
        &root,
        &["verify", "--receipt", dirty_receipt.to_str().unwrap()],
        0,
    );
    let dirty = read_json(&dirty_receipt);
    assert_eq!(dirty["verdict"]["ok"], true);
    assert_eq!(dirty["verdict"]["complete"], true);
    assert_eq!(dirty["freshness"]["state"], "current");
    assert_eq!(dirty["freshness"]["git_dirty"], true);

    // 5. Native check mutating a workspace file marks the receipt stale and records host execution.
    put(&root, "mutate.sh", "#!/bin/sh\necho mutated >> app.py\n");
    fs::set_permissions(root.join("mutate.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    put(
        &root,
        "anneal.toml",
        "[[verify.native]]\nname='mutator'\ncwd='.'\nargv=['./mutate.sh']\n",
    );
    let native_receipt = out_dir.join("native.json");
    run_json(
        &root,
        &[
            "verify",
            "--with-native",
            "--receipt",
            native_receipt.to_str().unwrap(),
        ],
        0,
    );
    let native_doc = read_json(&native_receipt);
    assert_eq!(native_doc["verdict"]["ok"], true);
    assert_eq!(
        native_doc["execution"]["trust_summary"]["native_checks_executed"],
        true
    );
    assert_eq!(native_doc["freshness"]["state"], "stale");
    assert!(native_doc["freshness"]["changed_count"].as_u64().unwrap() >= 1);

    // 6. Outside Git: freshness is honestly unknown.
    let nongit = tmp.path().join("nongit");
    fs::create_dir_all(&nongit).unwrap();
    put(
        &nongit,
        "BUILD",
        r#"command_test(name="t", cmd="echo '1 passed in 0.01s'")"#,
    );
    let nongit_receipt = out_dir.join("nongit.json");
    run_json(
        &nongit,
        &[
            "verify",
            "--full",
            "--receipt",
            nongit_receipt.to_str().unwrap(),
        ],
        0,
    );
    let nongit_doc = read_json(&nongit_receipt);
    assert_eq!(nongit_doc["freshness"]["state"], "unknown");
    assert!(nongit_doc["freshness"]["git_head"].is_null());
    assert!(nongit_doc["freshness"]["git_dirty"].is_null());
}

#[test]
fn strict_downgrades_on_equal_counts_for_missing_identity_new_skip_and_lost_names() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let set_cmd = |cmd: &str| {
        put(
            root,
            "BUILD",
            &format!(r#"command_test(name="suite", cmd={cmd:?})"#),
        );
    };

    // Establish initial strict passing run with two named tests.
    set_cmd(&libtest_cmd(
        &[("auth::login", "ok"), ("auth::logout", "ok")],
        None,
    ));
    let initial = run_json(root, &["verify", "--full", "--strict"], 0);
    assert_eq!(initial["ok"], true);
    assert_eq!(initial["complete"], true);

    // Scenario A: Equal executed count (2 == 2), but `auth::logout` was replaced by `auth::dummy`.
    set_cmd(&libtest_cmd(
        &[("auth::login", "ok"), ("auth::dummy", "ok")],
        None,
    ));
    let replaced = run_json(root, &["verify", "--full", "--strict"], 1);
    assert_eq!(replaced["ok"], false);
    assert_eq!(replaced["complete"], false);
    let warnings = replaced["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == "lost_test_identities" && w["cases"] == json!(["auth::logout"])),
        "expected lost_test_identities warning: {replaced}"
    );
    assert!(
        replaced["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "lost_test_identities"),
        "expected strict blocker for lost_test_identities: {replaced}"
    );
    assert_eq!(
        run_json(root, &["failures"], 0)["failures"][0]["code"],
        "lost_test_identities"
    );

    // Scenario B: Equal executed count (2 == 2), but `auth::logout` is newly skipped while a new test passes.
    set_cmd(&libtest_cmd(
        &[
            ("auth::login", "ok"),
            ("auth::logout", "ignored"),
            ("auth::extra", "ok"),
        ],
        None,
    ));
    let skipped = run_json(root, &["verify", "--full", "--strict"], 1);
    assert_eq!(skipped["ok"], false);
    assert_eq!(skipped["complete"], false);
    assert!(
        skipped["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "new_skipped_tests" && w["cases"] == json!(["auth::logout"])),
        "expected new_skipped_tests warning: {skipped}"
    );
    assert!(
        skipped["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "new_skipped_tests"),
        "expected strict blocker for new_skipped_tests: {skipped}"
    );

    // Scenario C: Equal executed count (2 == 2), but runner stops exposing individual test names.
    set_cmd("echo '2 passed in 0.01s'");
    let opaque = run_json(root, &["verify", "--full", "--strict"], 1);
    assert_eq!(opaque["ok"], false);
    assert_eq!(opaque["complete"], false);
    assert!(
        opaque["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "lost_test_identities"
                && w["reason"] == "identities_unavailable"),
        "expected lost_test_identities (identities_unavailable): {opaque}"
    );
    assert!(
        opaque["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == "lost_test_identities"),
        "expected strict blocker when names disappear: {opaque}"
    );

    // Restoring both original tests recovers strict pass.
    set_cmd(&libtest_cmd(
        &[("auth::login", "ok"), ("auth::logout", "ok")],
        None,
    ));
    assert_eq!(
        run_json(root, &["verify", "--full", "--strict"], 0)["ok"],
        true
    );

    // Non-strict verify still warns on equal-count identity loss without failing.
    set_cmd(&libtest_cmd(
        &[("auth::login", "ok"), ("auth::dummy", "ok")],
        None,
    ));
    let advisory = run_json(root, &["verify", "--full"], 0);
    assert_eq!(advisory["ok"], true);
    assert!(advisory["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "lost_test_identities"));
}

#[test]
fn baseline_relative_no_new_gaps_local_and_portable_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let repo1 = tmp.path().join("repo1");
    let repo2 = tmp.path().join("repo2");
    let receipts = tmp.path().join("receipts");
    fs::create_dir_all(&repo1).unwrap();
    fs::create_dir_all(&repo2).unwrap();
    fs::create_dir_all(&receipts).unwrap();

    let pytest_ok = "printf '%s\\n' \
        'tests/test_app.py::test_one PASSED [ 50%]' \
        'tests/test_app.py::test_two PASSED [100%]' \
        '=== 2 passed in 0.02s ==='";
    let setup_repo = |root: &Path| {
        put(root, ".gitignore", ".anneal/\n");
        put(root, "covered.py", "X = 1\n");
        put(root, "legacy/old.py", "LEGACY = True\n");
        put(
            root,
            "BUILD",
            &format!(r#"command_test(name="suite", srcs=["covered.py"], cmd={pytest_ok:?})"#),
        );
        commit(root);
    };
    setup_repo(&repo1);
    setup_repo(&repo2);

    // Absolute strict fails because of pre-existing `legacy/old.py`.
    let strict_fail = run_json(&repo1, &["verify", "--full", "--strict"], 1);
    assert!(strict_fail["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["code"] == "uncovered_sources"));

    // Record both local baseline and portable baseline receipt.
    run_json(&repo1, &["baseline", "create"], 0);
    let base_receipt = receipts.join("base.json");
    let base_str = base_receipt.to_str().unwrap();
    run_json(&repo1, &["verify", "--full", "--receipt", base_str], 0);

    // Local --no-new-gaps passes while honestly disclosing the 1 pre-existing gap.
    let local_ok = run_json(&repo1, &["verify", "--full", "--no-new-gaps"], 0);
    assert_eq!(local_ok["ok"], true);
    assert_eq!(local_ok["no_new_gaps"], true);
    assert_eq!(local_ok["baseline_gaps"], 1);

    // Portable handoff in a separate checkout (no local `.anneal/` baseline!) passes.
    let head_receipt = receipts.join("head.json");
    let portable_ok = run_json(
        &repo2,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            base_str,
            "--receipt",
            head_receipt.to_str().unwrap(),
        ],
        0,
    );
    assert_eq!(portable_ok["ok"], true);
    assert_eq!(portable_ok["baseline_gaps"], 1);
    let head_doc = read_json(&head_receipt);
    assert_eq!(head_doc["verdict"]["policy"], "no_new_gaps");
    assert_eq!(
        head_doc["verdict"]["compared_to"]["source"],
        "baseline_receipt"
    );
    assert_eq!(head_doc["baseline_gaps"], 1);

    // Adding a NEW uncovered file in the SAME directory `legacy/new.py` must fail both locally and portably.
    put(&repo1, "legacy/new.py", "NEW_UNCOVERED = 1\n");
    put(&repo2, "legacy/new.py", "NEW_UNCOVERED = 1\n");

    let local_new_gap = run_json(&repo1, &["verify", "--full", "--no-new-gaps"], 1);
    assert_eq!(local_new_gap["ok"], false);
    assert_eq!(local_new_gap["complete"], false);
    assert_eq!(
        local_new_gap["blockers"],
        json!([{"code": "uncovered_sources", "subject": "legacy/new.py"}])
    );

    let portable_new_gap = run_json(
        &repo2,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            base_str,
        ],
        1,
    );
    assert_eq!(
        portable_new_gap["blockers"],
        json!([{"code": "uncovered_sources", "subject": "legacy/new.py"}])
    );

    // Clean up `legacy/new.py` and test equal-count new-skip regression against portable receipt.
    fs::remove_file(repo2.join("legacy/new.py")).unwrap();
    let pytest_skipped = "printf '%s\\n' \
        'tests/test_app.py::test_one PASSED [ 33%]' \
        'tests/test_app.py::test_two SKIPPED (wip) [ 66%]' \
        'tests/test_app.py::test_three PASSED [100%]' \
        '=== 2 passed, 1 skipped in 0.02s ==='";
    put(
        &repo2,
        "BUILD",
        &format!(r#"command_test(name="suite", srcs=["covered.py"], cmd={pytest_skipped:?})"#),
    );
    let portable_skip = run_json(
        &repo2,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            base_str,
        ],
        1,
    );
    assert_eq!(portable_skip["ok"], false);
    assert!(portable_skip["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["code"] == "new_skipped_tests"));

    // Config policy `[verify] no_new_gaps = true` works and cannot be combined with `strict = true`.
    fs::remove_file(repo1.join("legacy/new.py")).unwrap();
    put(&repo1, "anneal.toml", "[verify]\nno_new_gaps = true\n");
    assert_eq!(
        run_json(&repo1, &["verify", "--full"], 0)["no_new_gaps"],
        true
    );

    put(
        &repo1,
        "anneal.toml",
        "[verify]\nstrict = true\nno_new_gaps = true\n",
    );
    assert!(
        run_json(&repo1, &["verify", "--full"], 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot both be true")
    );

    // CLI `--no-new-gaps` cannot weaken `[verify] strict = true`.
    put(&repo1, "anneal.toml", "[verify]\nstrict = true\n");
    assert!(
        run_json(&repo1, &["verify", "--full", "--no-new-gaps"], 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot weaken")
    );
}

#[test]
fn fail_closed_on_missing_or_malformed_comparison_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let bad = tmp.path().join("bad");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&bad).unwrap();

    put(&root, ".gitignore", ".anneal/\n");
    let cmd = libtest_cmd(&[("a::one", "ok")], None);
    put(
        &root,
        "BUILD",
        &format!(r#"command_test(name="t", cmd={cmd:?})"#),
    );
    commit(&root);

    // 1. Local --no-new-gaps without baseline fails closed.
    assert!(
        run_json(&root, &["verify", "--full", "--no-new-gaps"], 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no baseline")
    );

    // 2. Local baseline stripped of `gaps` (simulating an older journal) fails closed.
    run_json(&root, &["baseline", "create"], 0);
    let journal_path = root.join(".anneal/local/verification-v1.json");
    let mut journal: Value = read_json(&journal_path);
    journal["baseline"].as_object_mut().unwrap().remove("gaps");
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(
        run_json(&root, &["verify", "--full", "--no-new-gaps"], 2)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("lacks gap evidence")
    );

    // Create a valid full baseline receipt to mutate for negative cases.
    let valid = bad.join("valid.json");
    run_json(
        &root,
        &["verify", "--full", "--receipt", valid.to_str().unwrap()],
        0,
    );
    let valid_doc = read_json(&valid);

    let check_bad_receipt = |name: &str, doc: Value, expected_code: i32| -> Value {
        let p = bad.join(name);
        fs::write(&p, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
        run_json(
            &root,
            &[
                "verify",
                "--full",
                "--no-new-gaps",
                "--baseline-receipt",
                p.to_str().unwrap(),
            ],
            expected_code,
        )
    };

    // Missing file and directory path.
    run_json(
        &root,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            bad.join("missing.json").to_str().unwrap(),
        ],
        2,
    );
    run_json(
        &root,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            bad.to_str().unwrap(),
        ],
        2,
    );

    // Malformed JSON.
    let broken = bad.join("broken.json");
    fs::write(&broken, "{not valid json").unwrap();
    run_json(
        &root,
        &[
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            broken.to_str().unwrap(),
        ],
        2,
    );

    // Wrong version, wrong kind, unknown field, tampered digest, duplicate action, missing gaps.
    let mut v = valid_doc.clone();
    v["version"] = json!(99);
    check_bad_receipt("bad-version.json", v, 2);

    let mut v = valid_doc.clone();
    v["kind"] = json!("other_document");
    check_bad_receipt("bad-kind.json", v, 2);

    let mut v = valid_doc.clone();
    v["unexpected_extra"] = json!(true);
    check_bad_receipt("extra-field.json", v, 2);

    let mut v = valid_doc.clone();
    v["actions"][0]["identities_digest"] = json!("0".repeat(64));
    check_bad_receipt("bad-digest.json", v, 2);

    let mut v = valid_doc.clone();
    let dup_row = v["actions"][0].clone();
    v["actions"].as_array_mut().unwrap().push(dup_row);
    v["summary"]["actions"] = json!(2);
    check_bad_receipt("dup-action.json", v, 2);

    let mut v = valid_doc.clone();
    v.as_object_mut().unwrap().remove("gaps");
    check_bad_receipt("missing-gaps.json", v, 2);

    // Truncated baseline scan fails closed with scan_truncated blocker (exit 1).
    let mut v = valid_doc.clone();
    v["gaps"]["scan_truncated"] = json!(true);
    let truncated_res = check_bad_receipt("truncated-scan.json", v, 1);
    assert_eq!(truncated_res["ok"], false);
    assert!(truncated_res["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["code"] == "scan_truncated"));

    // Mismatched execution configuration fails closed (exit 2).
    let mismatch = run_json(
        &root,
        &[
            "--exec-mode",
            "hermetic",
            "verify",
            "--full",
            "--no-new-gaps",
            "--baseline-receipt",
            valid.to_str().unwrap(),
        ],
        2,
    );
    assert!(mismatch["error"]["message"]
        .as_str()
        .unwrap()
        .contains("verification settings differ"));
}

#[test]
fn case_name_secrets_are_redacted_while_preserving_identity_loss_detection() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let receipt_path = tmp.path().join("secret-redacted.json");
    fs::create_dir_all(&root).unwrap();

    let secret_case = "tests::auth[token=SUPER_SECRET_TOKEN_999]";
    let url_case = "tests::fetch[https://alice:hunter2@internal.example/api]";
    let cmd1 = libtest_cmd(&[(secret_case, "ok"), (url_case, "ok")], None);
    put(
        &root,
        "BUILD",
        &format!(r#"command_test(name="t", cmd={cmd1:?})"#),
    );

    run_json(
        &root,
        &[
            "verify",
            "--full",
            "--strict",
            "--receipt",
            receipt_path.to_str().unwrap(),
        ],
        0,
    );

    let receipt_raw = fs::read_to_string(&receipt_path).unwrap();
    let journal_raw = fs::read_to_string(root.join(".anneal/local/verification-v1.json")).unwrap();
    for raw in [&receipt_raw, &journal_raw] {
        assert!(!raw.contains("SUPER_SECRET_TOKEN_999"));
        assert!(!raw.contains("hunter2"));
        assert!(raw.contains("<redacted-"));
    }

    // Replacing the redacted test while keeping equal count still triggers strict downgrade!
    let cmd2 = libtest_cmd(&[(secret_case, "ok"), ("tests::other", "ok")], None);
    put(
        &root,
        "BUILD",
        &format!(r#"command_test(name="t", cmd={cmd2:?})"#),
    );
    let downgrade = run_json(&root, &["verify", "--full", "--strict"], 1);
    assert_eq!(downgrade["ok"], false);
    assert!(downgrade["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["code"] == "lost_test_identities"));
    assert!(!downgrade.to_string().contains("hunter2"));
}
