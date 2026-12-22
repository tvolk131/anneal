//! End-to-end and differential CLI tests for probabilistic cache challenges
//! (`--cache-sample-percent`) and opt-in family quarantine (`--quarantine-family`).
//!
//! Covers:
//! - Sampled build cache bypass (`--cache-sample-percent 0` vs `100`) and conflict
//!   quarantine on a falsely-declared deterministic nonce action.
//! - Opt-in semantics: family quarantine is neither recorded nor enforced unless
//!   `--quarantine-family` is enabled.
//! - Wider family bypass across input edits, plus durability across `cache gc`.
//! - Isolation across execution policies (`standard` vs `normalized`), different
//!   commands/targets, and recovery when the buggy command is fixed.
//! - Differential warm vs cold edit correctness (genrule/test DAG and Cargo
//!   workspace) across same-length edits, backdated mtimes, mtime-only touches,
//!   breaking edits, reversions, and deletions.

mod common;
use common::{read_tree, run_json};

use common::write_file;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::Value;

fn anneal_cmd(root: &Path, xdg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    common::clear_inherited_anneal_env(&mut cmd);
    common::prefer_host_toolchains(&mut cmd);
    if let Some(wrapper) = common::rustc_wrapper() {
        cmd.env("ANNEAL_RUSTC_WRAPPER", wrapper);
    }
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("CI")
        .env("XDG_CONFIG_HOME", xdg);
    cmd
}

fn set_mtime(path: &Path, secs: u64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn apply_state(root: &Path, files: &BTreeMap<String, Vec<u8>>, mtimes: &BTreeMap<String, u64>) {
    fn prune(base: &Path, cur: &Path, keep: &BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(cur) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name();
            if cur == base && name == ".anneal" {
                continue;
            }
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                prune(base, &path, keep);
                let _ = fs::remove_dir(&path);
            } else if ft.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if !keep.contains_key(&rel) {
                    fs::remove_file(&path).unwrap();
                }
            }
        }
    }
    prune(root, root, files);

    for (rel, bytes) in files {
        write_file(root, rel, bytes);
        if let Some(&ts) = mtimes.get(rel) {
            set_mtime(&root.join(rel), ts);
        }
    }
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

#[test]
fn sampled_build_bypasses_cache_and_quarantines_nonce_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&xdg).unwrap();

    write_file(&root, "input.txt", b"seed=1\n");
    write_file(
        &root,
        "BUILD",
        br#"
genrule(
    name = "clean",
    srcs = ["input.txt"],
    outs = ["clean.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS)",
)
genrule(
    name = "nonce",
    srcs = ["input.txt"],
    outs = ["nonce.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS); od -An -tx1 -N16 /dev/urandom >> $(OUTS)",
)
"#,
    );

    // 1. Out-of-range sample percentage is rejected by CLI parsing.
    let bad = anneal_cmd(&root, &xdg)
        .args(["build", "//:clean", "--cache-sample-percent", "101"])
        .output()
        .unwrap();
    assert!(!bad.status.success(), "expected >100% to be rejected");

    // 2. Deterministic action: 0% hits cache, 100% bypasses cache and matches without conflict.
    let r1 = run_json(anneal_cmd(&root, &xdg).args(["build", "//:clean"]), 0);
    assert_eq!(r1["summary"]["executed"], 1, "{r1}");
    assert_eq!(r1["summary"]["local_hits"], 0, "{r1}");

    let r2 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:clean", "--cache-sample-percent", "0"]),
        0,
    );
    assert_eq!(r2["summary"]["local_hits"], 1, "{r2}");
    assert_eq!(r2["summary"]["executed"], 0, "{r2}");

    let r3 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:clean", "--cache-sample-percent", "100"]),
        0,
    );
    assert_eq!(
        r3["summary"]["executed"], 1,
        "100% sample must bypass cache: {r3}"
    );
    assert_eq!(r3["summary"]["local_hits"], 0, "{r3}");

    // Deterministic entry remains live after passing a sampled cold recheck.
    let r4 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:clean", "--cache-sample-percent", "0"]),
        0,
    );
    assert_eq!(r4["summary"]["local_hits"], 1, "{r4}");

    // 3. Falsely-declared deterministic nonce action: baseline caches, 100% sample
    //    bypasses cache, detects divergent outputs, and quarantines the exact key only.
    let n1 = run_json(anneal_cmd(&root, &xdg).args(["build", "//:nonce"]), 0);
    assert_eq!(n1["summary"]["executed"], 1, "{n1}");

    let n2 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--cache-sample-percent", "0"]),
        0,
    );
    assert_eq!(n2["summary"]["local_hits"], 1, "{n2}");

    let conflict = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--cache-sample-percent", "100"]),
        2,
    );
    let err_msg = conflict["error"]["message"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("conflict") && err_msg.contains("quarantin"),
        "expected conflict quarantine diagnostic: {conflict}"
    );

    let listing = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    let keys = listing["quarantined"].as_array().unwrap();
    let families = listing["families"].as_array().unwrap();
    assert_eq!(keys.len(), 1, "{listing}");
    assert!(
        families.is_empty(),
        "family quarantine must be opt-in only: {listing}"
    );
    let quarantined_key = keys[0]["key"].as_str().unwrap();
    assert!(is_hex64(quarantined_key), "{listing}");
    assert!(err_msg.contains(quarantined_key), "{err_msg}");

    // Subsequent builds for the quarantined key always run cold without caching.
    for _ in 0..2 {
        let rerun = run_json(anneal_cmd(&root, &xdg).args(["build", "//:nonce"]), 0);
        assert_eq!(rerun["summary"]["executed"], 1, "{rerun}");
        assert_eq!(rerun["summary"]["local_hits"], 0, "{rerun}");
    }
}

#[test]
fn family_quarantine_is_opt_in_only_bypasses_across_edits_and_survives_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&xdg).unwrap();

    write_file(&root, "input.txt", b"edit=v1\n");
    write_file(
        &root,
        "BUILD",
        br#"
genrule(
    name = "nonce",
    srcs = ["input.txt"],
    outs = ["nonce.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS); od -An -tx1 -N16 /dev/urandom >> $(OUTS)",
)
"#,
    );

    // Part A: Conflict WITHOUT `--quarantine-family` does NOT record a family marker.
    assert_eq!(
        run_json(anneal_cmd(&root, &xdg).args(["build", "//:nonce"]), 0)["summary"]["executed"],
        1
    );
    run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--cache-sample-percent", "100"]),
        2,
    );
    let listing_a = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    assert_eq!(listing_a["quarantined"].as_array().unwrap().len(), 1);
    assert!(
        listing_a["families"].as_array().unwrap().is_empty(),
        "conflict without --quarantine-family must not record family marker: {listing_a}"
    );

    // Edit input to v2: even WITH `--quarantine-family`, no family marker exists yet so v2 caches.
    write_file(&root, "input.txt", b"edit=v2\n");
    let v2_first = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--quarantine-family"]),
        0,
    );
    assert_eq!(v2_first["summary"]["executed"], 1, "{v2_first}");
    let v2_hit = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--quarantine-family"]),
        0,
    );
    assert_eq!(
        v2_hit["summary"]["local_hits"], 1,
        "v2 should still hit cache before any family marker is recorded: {v2_hit}"
    );

    // Part B: Challenge v2 WITH `--quarantine-family` -> records BOTH key and family marker.
    let v2_conflict = run_json(
        anneal_cmd(&root, &xdg).args([
            "build",
            "//:nonce",
            "--cache-sample-percent",
            "100",
            "--quarantine-family",
        ]),
        2,
    );
    let v2_err = v2_conflict["error"]["message"].as_str().unwrap_or("");
    assert!(v2_err.contains("conflict"), "{v2_conflict}");

    let listing_b = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    let keys_b = listing_b["quarantined"].as_array().unwrap();
    let families_b = listing_b["families"].as_array().unwrap();
    assert_eq!(keys_b.len(), 2, "{listing_b}");
    assert_eq!(families_b.len(), 1, "{listing_b}");
    let fam_hex = families_b[0]["family"].as_str().unwrap();
    let trigger_key = families_b[0]["key"].as_str().unwrap();
    assert!(is_hex64(fam_hex), "{listing_b}");
    assert!(is_hex64(trigger_key), "{listing_b}");
    assert!(
        v2_err.contains(trigger_key),
        "family marker should point to v2 triggering key: err={v2_err}, listing={listing_b}"
    );

    // Plain-text `anneal cache quarantine` also surfaces the family entry.
    let text_out = anneal_cmd(&root, &xdg)
        .args(["cache", "quarantine"])
        .output()
        .unwrap();
    assert!(text_out.status.success());
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text_stdout.contains(fam_hex) && text_stdout.contains(trigger_key),
        "plain listing missing family marker:\n{text_stdout}"
    );

    // Part C: Edit input to v3 (never-before-seen digest!).
    // WITH `--quarantine-family`, EVERY build bypasses cache reuse and refuses to publish.
    write_file(&root, "input.txt", b"edit=v3\n");
    for attempt in 0..2 {
        let res = run_json(
            anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--quarantine-family"]),
            0,
        );
        assert_eq!(
            res["summary"]["executed"], 1,
            "attempt {attempt}: family quarantine must bypass cache across input edits: {res}"
        );
        assert_eq!(res["summary"]["local_hits"], 0, "{res}");
    }

    // Part D: Opt-in only on respect! WITHOUT `--quarantine-family`, v3 caches normally.
    let v3_no_flag_1 = run_json(anneal_cmd(&root, &xdg).args(["build", "//:nonce"]), 0);
    assert_eq!(v3_no_flag_1["summary"]["executed"], 1, "{v3_no_flag_1}");
    let v3_no_flag_2 = run_json(anneal_cmd(&root, &xdg).args(["build", "//:nonce"]), 0);
    assert_eq!(
        v3_no_flag_2["summary"]["local_hits"], 1,
        "without --quarantine-family, broader markers must not be enforced: {v3_no_flag_2}"
    );

    // Re-enabling `--quarantine-family` immediately bypasses even the cached v3 entry.
    let v3_opted_in = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--quarantine-family"]),
        0,
    );
    assert_eq!(v3_opted_in["summary"]["executed"], 1, "{v3_opted_in}");
    assert_eq!(v3_opted_in["summary"]["local_hits"], 0, "{v3_opted_in}");

    // Part E: Family marker survives aggressive `cache gc`.
    let gc = anneal_cmd(&root, &xdg)
        .args(["cache", "gc", "--max-age-days", "0", "--max-bytes", "0"])
        .output()
        .unwrap();
    assert!(
        gc.status.success(),
        "cache gc failed: {}",
        String::from_utf8_lossy(&gc.stderr)
    );
    let after_gc = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    assert_eq!(
        after_gc["families"].as_array().unwrap().len(),
        1,
        "{after_gc}"
    );
    assert_eq!(after_gc["families"][0]["family"], fam_hex);

    // Edit input to v4 after GC: `--quarantine-family` still bypasses cache.
    write_file(&root, "input.txt", b"edit=v4\n");
    for _ in 0..2 {
        let res = run_json(
            anneal_cmd(&root, &xdg).args(["build", "//:nonce", "--quarantine-family"]),
            0,
        );
        assert_eq!(res["summary"]["executed"], 1, "{res}");
        assert_eq!(res["summary"]["local_hits"], 0, "{res}");
    }
}

#[test]
fn family_quarantine_isolates_policies_different_commands_and_recovers_on_fix() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("ws");
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&xdg).unwrap();

    write_file(&root, "input.txt", b"shared-input-1\n");
    write_file(
        &root,
        "BUILD",
        br#"
genrule(
    name = "flaky",
    srcs = ["input.txt"],
    outs = ["flaky.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS); od -An -tx1 -N16 /dev/urandom >> $(OUTS)",
)
genrule(
    name = "sibling",
    srcs = ["input.txt"],
    outs = ["sibling.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS); echo stable-sibling >> $(OUTS)",
)
"#,
    );

    // Quarantine `//:flaky` family under `standard` policy.
    assert_eq!(
        run_json(
            anneal_cmd(&root, &xdg).args(["build", "//:flaky", "--quarantine-family"]),
            0
        )["summary"]["executed"],
        1
    );
    run_json(
        anneal_cmd(&root, &xdg).args([
            "build",
            "//:flaky",
            "--cache-sample-percent",
            "100",
            "--quarantine-family",
        ]),
        2,
    );
    let listing = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    assert_eq!(
        listing["families"].as_array().unwrap().len(),
        1,
        "{listing}"
    );

    // 1. Different command (`//:sibling`) under the same `standard` policy + `--quarantine-family`
    //    remains completely unaffected across input edits.
    for input in ["shared-input-1\n", "shared-input-2\n"] {
        write_file(&root, "input.txt", input.as_bytes());
        let first = run_json(
            anneal_cmd(&root, &xdg).args(["build", "//:sibling", "--quarantine-family"]),
            0,
        );
        assert_eq!(first["summary"]["executed"], 1, "{first}");
        let second = run_json(
            anneal_cmd(&root, &xdg).args(["build", "//:sibling", "--quarantine-family"]),
            0,
        );
        assert_eq!(
            second["summary"]["local_hits"], 1,
            "different command must not inherit family quarantine: {second}"
        );
    }

    // 2. Different execution policy (`normalized`) on the SAME target `//:flaky` with
    //    `--quarantine-family` has a distinct effective action / family digest and caches cleanly.
    let norm1 = run_json(
        anneal_cmd(&root, &xdg).args([
            "build",
            "//:flaky",
            "--execution-policy",
            "normalized",
            "--quarantine-family",
        ]),
        0,
    );
    assert_eq!(norm1["execution_policy"], "normalized");
    assert_eq!(norm1["summary"]["executed"], 1, "{norm1}");
    let norm2 = run_json(
        anneal_cmd(&root, &xdg).args([
            "build",
            "//:flaky",
            "--execution-policy",
            "normalized",
            "--quarantine-family",
        ]),
        0,
    );
    assert_eq!(
        norm2["summary"]["local_hits"], 1,
        "different execution policy must have an isolated family digest: {norm2}"
    );

    // Meanwhile `//:flaky` under `standard` policy + `--quarantine-family` still bypasses!
    let std_still_blocked = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:flaky", "--quarantine-family"]),
        0,
    );
    assert_eq!(std_still_blocked["summary"]["executed"], 1);
    assert_eq!(std_still_blocked["summary"]["local_hits"], 0);

    // 3. Recovery: fixing `//:flaky`'s command in BUILD changes its family digest so normal
    //    caching resumes immediately even with `--quarantine-family` enabled.
    write_file(
        &root,
        "BUILD",
        br#"
genrule(
    name = "flaky",
    srcs = ["input.txt"],
    outs = ["flaky.txt"],
    deterministic = True,
    cmd = "cat input.txt > $(OUTS); echo fixed-deterministic >> $(OUTS)",
)
"#,
    );
    let fixed1 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:flaky", "--quarantine-family"]),
        0,
    );
    assert_eq!(fixed1["summary"]["executed"], 1, "{fixed1}");
    let fixed2 = run_json(
        anneal_cmd(&root, &xdg).args(["build", "//:flaky", "--quarantine-family"]),
        0,
    );
    assert_eq!(
        fixed2["summary"]["local_hits"], 1,
        "fixing the command must produce a fresh unquarantined family: {fixed2}"
    );
    // And a 100% sampled recheck on the fixed command passes cleanly without adding any quarantine.
    let fixed_sampled = run_json(
        anneal_cmd(&root, &xdg).args([
            "build",
            "//:flaky",
            "--cache-sample-percent",
            "100",
            "--quarantine-family",
        ]),
        0,
    );
    assert_eq!(fixed_sampled["summary"]["executed"], 1, "{fixed_sampled}");
    let final_listing = run_json(anneal_cmd(&root, &xdg).args(["cache", "quarantine"]), 0);
    assert_eq!(
        final_listing["families"].as_array().unwrap().len(),
        1,
        "fixed command must not record a new family quarantine: {final_listing}"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct DagObservation {
    build_exit: i32,
    build_ok: bool,
    artifacts: BTreeMap<PathBuf, Vec<u8>>,
    test_exit: i32,
    test_ok: bool,
}

fn observe_dag(
    root: &Path,
    xdg: &Path,
    exec_mode: &str,
    extra_flags: &[&str],
) -> (DagObservation, Value, Value) {
    let out_tmp = tempfile::tempdir().unwrap();
    let export_dir = out_tmp.path().join("exported");

    let run_one = |args: &[&str]| -> (Output, Value) {
        let mut cmd = anneal_cmd(root, xdg);
        cmd.args(args)
            .args(["--exec-mode", exec_mode])
            .args(extra_flags)
            .arg("--json");
        let out = cmd.output().expect("run anneal");
        let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "JSON parse failed for {args:?}: {e}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            )
        });
        (out, json)
    };

    let (build_out, build_json) = run_one(&[
        "build",
        "//app:bundle",
        "--out",
        export_dir.to_str().unwrap(),
    ]);
    let artifacts = if build_out.status.success() {
        read_tree(&export_dir)
    } else {
        BTreeMap::new()
    };
    let (test_out, test_json) = run_one(&["test", "//app:check"]);
    let obs = DagObservation {
        build_exit: build_out.status.code().unwrap_or(-1),
        build_ok: build_json["ok"].as_bool().unwrap_or(false),
        artifacts,
        test_exit: test_out.status.code().unwrap_or(-1),
        test_ok: test_json["ok"].as_bool().unwrap_or(false),
    };
    (obs, build_json, test_json)
}

#[test]
fn differential_warm_and_cold_edit_correctness_under_sampling_and_family_quarantine() {
    let make_state = |input_txt: &str, extra_txt: Option<&str>| {
        let mut files = BTreeMap::new();
        let (base_srcs, base_cmd) = if extra_txt.is_some() {
            (
                "[\"input.txt\", \"extra.txt\"]",
                "cat input.txt extra.txt > $(OUTS)",
            )
        } else {
            ("[\"input.txt\"]", "cat input.txt > $(OUTS)")
        };
        files.insert(
            "base/BUILD".to_owned(),
            format!(
                "genrule(name = \"base\", srcs = {base_srcs}, outs = [\"base.out\"], cmd = \"{base_cmd}\", deterministic = True)\n"
            )
            .into_bytes(),
        );
        files.insert("base/input.txt".to_owned(), input_txt.as_bytes().to_vec());
        if let Some(extra) = extra_txt {
            files.insert("base/extra.txt".to_owned(), extra.as_bytes().to_vec());
        }
        files.insert(
            "app/BUILD".to_owned(),
            concat!(
                "genrule(\n",
                "    name = \"bundle\",\n",
                "    deps = [\"//base:base\"],\n",
                "    outs = [\"bundle.txt\"],\n",
                "    cmd = \"cat $(SRCS) > $(OUTS)\",\n",
                "    deterministic = True,\n",
                ")\n",
                "command_test(\n",
                "    name = \"check\",\n",
                "    deps = [\"//app:bundle\"],\n",
                "    cmd = \"! grep -q BROKEN $(SRCS)\",\n",
                "    deterministic = True,\n",
                ")\n",
            )
            .as_bytes()
            .to_vec(),
        );
        files
    };

    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_warm_0 = sandbox.path().join("warm_sample_0");
    let ws_warm_100 = sandbox.path().join("warm_sample_100");
    let ws_cold_100 = sandbox.path().join("cold_sample_100");
    for d in [&xdg, &ws_warm_0, &ws_warm_100, &ws_cold_100] {
        fs::create_dir_all(d).unwrap();
    }

    type Step = (
        &'static str,
        BTreeMap<String, Vec<u8>>,
        BTreeMap<String, u64>,
        bool,
    );
    let steps: Vec<Step> = vec![
        (
            "step0_initial",
            make_state("alpha=001\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_100)]),
            true,
        ),
        (
            "step1_same_length_edit",
            make_state("alpha=002\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_200)]),
            true,
        ),
        (
            // Same byte length AND mtime rewound before step1.
            "step2_same_length_backdated_mtime",
            make_state("alpha=003\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 915_148_800)]),
            true,
        ),
        (
            // Unchanged bytes, far-future mtime touch.
            "step3_mtime_only_touch",
            make_state("alpha=003\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 1_800_000_000)]),
            true,
        ),
        (
            // Breaking edit with backdated mtime: build succeeds, test must fail.
            "step4_breaking_edit",
            make_state("BROKEN=99\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 915_148_800)]),
            false,
        ),
        (
            // Revert to exact step0 bytes with a new mtime.
            "step5_revert_to_step0",
            make_state("alpha=001\n", Some("extra=A\n")),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_999)]),
            true,
        ),
        (
            // Delete extra.txt + update BUILD.
            "step6_delete_extra_input",
            make_state("alpha=001\n", None),
            BTreeMap::new(),
            true,
        ),
    ];

    let mut step0_artifacts = None;
    for (name, files, mtimes, expect_pass) in &steps {
        // Brand-new clean hermetic ground-truth oracle for every step.
        let clean_tmp = tempfile::tempdir().unwrap();
        apply_state(clean_tmp.path(), files, mtimes);
        let (oracle, _, _) = observe_dag(clean_tmp.path(), &xdg, "hermetic", &[]);
        assert_eq!(oracle.test_ok, *expect_pass, "{name}: oracle mismatch");
        if *name == "step0_initial" {
            step0_artifacts = Some(oracle.artifacts.clone());
        }
        if *name == "step5_revert_to_step0" {
            assert_eq!(Some(&oracle.artifacts), step0_artifacts.as_ref());
        }

        // Regime 1: Incremental warm with 0% sample + family quarantine enabled.
        apply_state(&ws_warm_0, files, mtimes);
        let (obs_w0, build_w0, _) = observe_dag(
            &ws_warm_0,
            &xdg,
            "incremental",
            &["--cache-sample-percent", "0", "--quarantine-family"],
        );
        assert_eq!(obs_w0, oracle, "{name}: warm 0% diverged from clean oracle");
        if *name == "step3_mtime_only_touch" || *name == "step5_revert_to_step0" {
            assert!(
                build_w0["summary"]["local_hits"].as_u64().unwrap_or(0) >= 2,
                "{name}: expected cache hits under 0% sample: {build_w0}"
            );
        }

        // Regime 2: Incremental warm with 100% cold challenge sampling + family quarantine.
        apply_state(&ws_warm_100, files, mtimes);
        let (obs_w100, build_w100, _) = observe_dag(
            &ws_warm_100,
            &xdg,
            "incremental",
            &["--cache-sample-percent", "100", "--quarantine-family"],
        );
        assert_eq!(
            obs_w100, oracle,
            "{name}: warm 100% sampled diverged from clean oracle"
        );
        if *name == "step3_mtime_only_touch" || *name == "step5_revert_to_step0" {
            assert_eq!(
                build_w100["summary"]["local_hits"], 0,
                "{name}: 100% sample must bypass cached builds and recheck cold: {build_w100}"
            );
            assert!(
                build_w100["summary"]["executed"].as_u64().unwrap_or(0) >= 2,
                "{name}: expected cold re-execution under 100% sample: {build_w100}"
            );
        }

        // Regime 3: Cold hermetic with 100% cold challenge sampling + family quarantine.
        apply_state(&ws_cold_100, files, mtimes);
        let (obs_c100, build_c100, _) = observe_dag(
            &ws_cold_100,
            &xdg,
            "hermetic",
            &["--cache-sample-percent", "100", "--quarantine-family"],
        );
        assert_eq!(
            obs_c100, oracle,
            "{name}: cold 100% sampled diverged from clean oracle"
        );
        if *name == "step3_mtime_only_touch" || *name == "step5_revert_to_step0" {
            assert_eq!(build_c100["summary"]["local_hits"], 0, "{build_c100}");
        }
    }

    // No deterministic workspace should have recorded any key or family quarantine.
    for ws in [&ws_warm_0, &ws_warm_100, &ws_cold_100] {
        let q = run_json(anneal_cmd(ws, &xdg).args(["cache", "quarantine"]), 0);
        assert!(q["quarantined"].as_array().unwrap().is_empty(), "{q}");
        assert!(q["families"].as_array().unwrap().is_empty(), "{q}");
    }
}

#[test]
fn differential_cargo_warm_and_cold_edits_with_family_quarantine_opt_in() {
    let make_cargo_state = |val: i32, data: &str, expect_val: i32| {
        let mut files = BTreeMap::new();
        files.insert(
            "BUILD".to_owned(),
            b"cargo_workspace(name = \"ws\", incremental_tests = True)\n".to_vec(),
        );
        files.insert(
            "Cargo.toml".to_owned(),
            b"[workspace]\nmembers = [\"corelib\", \"app\"]\nresolver = \"2\"\n".to_vec(),
        );
        files.insert(
            "Cargo.lock".to_owned(),
            concat!(
                "version = 4\n",
                "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"corelib\"]\n",
                "[[package]]\nname = \"corelib\"\nversion = \"0.1.0\"\n",
            )
            .as_bytes()
            .to_vec(),
        );
        files.insert(
            "corelib/Cargo.toml".to_owned(),
            b"[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_vec(),
        );
        files.insert(
            "corelib/src/lib.rs".to_owned(),
            format!("pub fn value() -> i32 {{ {val:02} }}\n").into_bytes(),
        );
        files.insert(
            "app/Cargo.toml".to_owned(),
            concat!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\ncorelib = { path = \"../corelib\" }\n",
            )
            .as_bytes()
            .to_vec(),
        );
        files.insert("app/data.txt".to_owned(), data.as_bytes().to_vec());
        files.insert(
            "app/build.rs".to_owned(),
            b"fn main() { println!(\"cargo:rerun-if-changed=data.txt\"); }\n".to_vec(),
        );
        files.insert(
            "app/src/main.rs".to_owned(),
            format!(
                concat!(
                    "const DATA: &str = include_str!(\"../data.txt\");\n",
                    "fn main() {{ println!(\"val={{}} data={{}}\", corelib::value(), DATA.trim()); }}\n",
                    "#[test] fn check_value() {{ assert_eq!(corelib::value(), {expect_val:02}); }}\n",
                ),
                expect_val = expect_val,
            )
            .into_bytes(),
        );
        files
    };

    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_warm = sandbox.path().join("cargo_warm");
    let ws_cold = sandbox.path().join("cargo_cold");
    for d in [&xdg, &ws_warm, &ws_cold] {
        fs::create_dir_all(d).unwrap();
    }

    let run_cargo = |root: &Path, exec_mode: &str, extras: &[&str]| -> (i32, String, i32, bool) {
        let bin_out = anneal_cmd(root, &xdg)
            .args(["run", "//:ws[bin:app]", "--exec-mode", exec_mode])
            .args(extras)
            .output()
            .expect("anneal run");
        let bin_stdout = String::from_utf8_lossy(&bin_out.stdout)
            .lines()
            .filter(|line| line.starts_with("val="))
            .collect::<Vec<_>>()
            .join("\n");
        let test_out = anneal_cmd(root, &xdg)
            .args(["test", "//:ws", "--exec-mode", exec_mode])
            .args(extras)
            .arg("--json")
            .output()
            .expect("anneal test");
        let test_json: Value = serde_json::from_slice(&test_out.stdout).unwrap_or_else(|e| {
            panic!(
                "test JSON parse failed: {e}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&test_out.stdout),
                String::from_utf8_lossy(&test_out.stderr),
            )
        });
        (
            bin_out.status.code().unwrap_or(-1),
            bin_stdout,
            test_out.status.code().unwrap_or(-1),
            test_json["ok"].as_bool().unwrap_or(false),
        )
    };

    let steps = vec![
        (
            "cargo_step0_initial",
            make_cargo_state(10, "v1\n", 10),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 1_700_000_100)]),
            "val=10 data=v1",
            true,
        ),
        (
            "cargo_step1_same_len_edit_backdated_mtime",
            make_cargo_state(20, "v1\n", 20),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 915_148_800)]),
            "val=20 data=v1",
            true,
        ),
        (
            "cargo_step2_include_str_edit_backdated_mtime",
            make_cargo_state(20, "v2\n", 20),
            BTreeMap::from([("app/data.txt".to_owned(), 915_148_800)]),
            "val=20 data=v2",
            true,
        ),
        (
            "cargo_step3_failing_test_edit",
            make_cargo_state(99, "v2\n", 20),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 915_148_800)]),
            "val=99 data=v2",
            false,
        ),
        (
            "cargo_step4_revert_to_step0",
            make_cargo_state(10, "v1\n", 10),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 1_700_000_999)]),
            "val=10 data=v1",
            true,
        ),
    ];

    for (name, files, mtimes, expected_stdout, expected_pass) in &steps {
        let clean_tmp = tempfile::tempdir().unwrap();
        apply_state(clean_tmp.path(), files, mtimes);
        let oracle = run_cargo(clean_tmp.path(), "hermetic", &[]);
        assert_eq!(oracle.0, 0, "{name}: oracle run failed");
        assert_eq!(oracle.1, *expected_stdout, "{name}: oracle stdout mismatch");
        assert_eq!(oracle.3, *expected_pass, "{name}: oracle test_ok mismatch");

        // Warm incremental regime with family quarantine opted in.
        apply_state(&ws_warm, files, mtimes);
        let warm = run_cargo(
            &ws_warm,
            "incremental",
            &["--cache-sample-percent", "0", "--quarantine-family"],
        );
        assert_eq!(
            warm, oracle,
            "{name}: warm Cargo diverged from clean oracle"
        );

        // Cold hermetic regime with family quarantine opted in.
        apply_state(&ws_cold, files, mtimes);
        let cold = run_cargo(
            &ws_cold,
            "hermetic",
            &["--cache-sample-percent", "0", "--quarantine-family"],
        );
        assert_eq!(
            cold, oracle,
            "{name}: cold Cargo diverged from clean oracle"
        );
    }

    for ws in [&ws_warm, &ws_cold] {
        let q = run_json(anneal_cmd(ws, &xdg).args(["cache", "quarantine"]), 0);
        assert!(q["quarantined"].as_array().unwrap().is_empty(), "{q}");
        assert!(q["families"].as_array().unwrap().is_empty(), "{q}");
    }
}

#[test]
fn no_debug_cargo_library_replays_across_fresh_sandbox_paths() {
    let root = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    write_file(
        root.path(),
        "BUILD.anneal",
        b"cargo_workspace(name = \"lib\")\n",
    );
    write_file(
        root.path(),
        "Cargo.toml",
        b"[package]\nname = \"path_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        root.path(),
        "Cargo.lock",
        b"version = 3\n\n[[package]]\nname = \"path_probe\"\nversion = \"0.1.0\"\n",
    );
    // Source locations are present in a Rust archive even without DWARF.
    write_file(
        root.path(),
        "src/lib.rs",
        b"#[inline]\npub fn value(values: &[u32]) -> u32 { values[0] }\n",
    );
    // A standalone CLI build may lack the wrapper. In that case the
    // remapping contract is unavailable and both requests must run cold.
    if cfg!(target_os = "macos") && anneal_exec::resolve_wrapper_binary().is_none() {
        for _ in 0..2 {
            let report = run_json(
                anneal_cmd(root.path(), xdg.path()).args([
                    "--exec-mode",
                    "hermetic",
                    "--debug-info",
                    "none",
                    "build",
                    "//:lib",
                ]),
                0,
            );
            assert_eq!(report["summary"]["executed"], 1, "{report}");
        }
        return;
    }
    let report = run_json(
        anneal_cmd(root.path(), xdg.path()).args([
            "--exec-mode",
            "hermetic",
            "--debug-info",
            "none",
            "reproducibility",
            "check",
            "//:lib",
            "--replicates",
            "2",
        ]),
        0,
    );
    assert_eq!(report["summary"]["conflicts"], 0);
    assert!(
        report["summary"]["attested"].as_u64().unwrap() >= 1,
        "{report}"
    );
}
