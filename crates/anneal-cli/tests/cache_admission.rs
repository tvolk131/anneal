//! The CLI must enforce evidence on both existing and new results.
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .args(args)
        .arg("--json")
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_EXECUTION_POLICY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
}

fn workspace() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("BUILD"),
        r#"
genrule(name="first",srcs=["input"],cmd="cat input > one",outs=["one"],deterministic=True)
genrule(name="second",deps=["//:first"],cmd="cat one > two",outs=["two"],deterministic=True)
genrule(name="opaque",cmd="echo stable > opaque",outs=["opaque"])
"#,
    )
    .unwrap();
    fs::write(temp.path().join("input"), "before").unwrap();
    temp
}

#[test]
fn strict_admission_requires_evidence_for_each_resolved_key_and_policy() {
    let t = workspace();
    let dir = t.path();
    let build = || {
        run(dir, &["build", "//:second"], 0)["summary"]["local_hits"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(build(), 0);
    assert_eq!(build(), 2);
    fs::write(
        dir.join("anneal.toml"),
        "[cache]\nlocal_assurance='validated'\nremote_assurance='controlled'\n",
    )
    .unwrap();
    assert_eq!(build(), 0);
    assert_eq!(build(), 0);
    run(
        dir,
        &["reproducibility", "check", "//:second", "--replicates", "3"],
        0,
    );
    assert_eq!(build(), 2);
    let explain = run(dir, &["explain", "//:second", "--trust"], 0);
    for row in explain["actions"].as_array().unwrap() {
        assert_eq!(row["trust"]["assurance"], "validated", "{explain}");
        assert_eq!(row["trust"]["remote_assurance"], "controlled");
    }
    for extra in [
        ["--local-assurance", "controlled"],
        ["--execution-policy", "normalized"],
    ] {
        assert_eq!(
            run(dir, &["build", "//:second", extra[0], extra[1]], 0)["summary"]["local_hits"],
            0
        );
    }
    fs::write(dir.join("input"), "edited").unwrap();
    assert_eq!(build(), 0);
    assert_eq!(build(), 0);
    run(dir, &["reproducibility", "check", "//:second"], 0);
    // The replay attests bytes. Its ephemeral caches are never imported.
    assert_eq!(build(), 0);
    assert_eq!(build(), 2);
}

#[test]
fn successful_check_cannot_opt_an_uncacheable_rule_into_reuse() {
    let t = workspace();
    let dir = t.path();
    run(dir, &["reproducibility", "check", "//:opaque"], 0);
    for _ in 0..2 {
        assert_eq!(
            run(dir, &["build", "//:opaque"], 0)["summary"]["executed"],
            1
        );
    }
    assert_eq!(
        run(dir, &["explain", "//:opaque", "--trust"], 0)["actions"][0]["trust"]["assurance"],
        "unclassified"
    );
}

#[test]
fn bad_settings_fail_before_a_hit_and_retention_remains_user_only() {
    let t = workspace();
    let dir = t.path();
    run(dir, &["build", "//:first"], 0);
    for field in [
        "local_assurance='trusted'",
        "sample_percent=101",
        "max_size='1B'",
    ] {
        fs::write(dir.join("anneal.toml"), format!("[cache]\n{field}\n")).unwrap();
        assert_eq!(run(dir, &["build", "//:first"], 2)["ok"], false);
    }
}

#[test]
fn a_reviewed_transform_and_a_shell_packager_get_different_grades() {
    let t = workspace();
    let root = t.path();
    fs::write(
        root.join("BUILD"),
        r#"
oci_image(name="oci",srcs=["input"],tag="test:v1")
tar_pkg(name="tar",srcs=["input"])
"#,
    )
    .unwrap();
    for (target, grade, hits) in [("//:oci", "controlled", 1), ("//:tar", "declared", 0)] {
        let build = || {
            run(
                root,
                &["build", target, "--local-assurance", "controlled"],
                0,
            )
        };
        build();
        assert_eq!(build()["summary"]["local_hits"], hits);
        assert_eq!(
            run(root, &["explain", target, "--trust"], 0)["actions"][0]["trust"]["assurance"],
            grade
        );
    }
}

#[test]
fn failed_replay_keeps_conflicts_and_never_attests_successful_siblings() {
    let t = workspace();
    let root = t.path();
    fs::write(root.join("BUILD"),r#"
genrule(name="stable",cmd="echo yes > stable",outs=["stable"],deterministic=True)
genrule(name="varies",cmd="head -c 32 /dev/urandom > nonce",outs=["nonce"],deterministic=True)
genrule(name="fails",cmd="exit 9",outs=["missing"],deterministic=True)
genrule(name="bundle",deps=["//:stable","//:varies","//:fails"],cmd="echo ok > bundle",outs=["bundle"],deterministic=True)
"#).unwrap();
    let v = run(root, &["reproducibility", "check", "//:bundle"], 2);
    assert_eq!(v["summary"]["failed"], 1, "{v}");
    assert_eq!(v["summary"]["recorded_conflicts"], 1, "{v}");
    assert_eq!(v["summary"]["attested"], 0, "{v}");
}

#[test]
fn replay_stages_regular_files_named_target_but_skips_nix_result_link() {
    let t = workspace();
    let root = t.path();
    fs::write(root.join("BUILD"), r#"genrule(name="copy",srcs=["target"],cmd="cat target > out",outs=["out"],deterministic=True)"#).unwrap();
    fs::write(root.join("target"), "data").unwrap();
    std::os::unix::fs::symlink("/nix/store/toolchains", root.join("result")).unwrap();
    let v = run(root, &["reproducibility", "check", "//:copy"], 0);
    assert_eq!(v["summary"]["attested"], 1, "{v}");
}

#[test]
fn source_reingestion_repairs_a_shared_input_and_output_without_false_quarantine() {
    let t = workspace();
    let root = t.path();
    run(root, &["reproducibility", "check", "//:first"], 0);
    let args = ["build", "//:first", "--local-assurance", "validated"];
    run(root, &args, 0);
    assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 1);
    let hash = anneal_core::Digest::of(b"before").to_hex();
    let blob = root
        .join(".anneal/store/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert_eq!(fs::read(&blob).unwrap(), b"before");
    for flags in [&args[..], &["build", "//:first", "--recheck-cache"][..]] {
        fs::write(&blob, b"tamper").unwrap();
        run(root, flags, 0);
        assert_eq!(fs::read(&blob).unwrap(), b"before");
        assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 1);
    }
}

#[test]
fn strict_admission_rechecks_tree_children_on_validated_hits() {
    let t = workspace();
    let root = t.path();
    fs::write(root.join("BUILD"),r#"genrule(name="tree",out_dirs=["dir"],cmd="mkdir -p dir && printf correct > dir/item",deterministic=True)"#).unwrap();
    run(root, &["reproducibility", "check", "//:tree"], 0);
    let args = ["build", "//:tree", "--local-assurance", "validated"];
    run(root, &args, 0);
    assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 1);
    let hash = anneal_core::Digest::of(b"correct").to_hex();
    let blob = root
        .join(".anneal/store/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    assert_eq!(fs::read(&blob).unwrap(), b"correct");
    fs::write(&blob, b"corrupt").unwrap();
    let report = run(root, &args, 0);
    assert_eq!(report["summary"]["executed"], 1, "{report}");
    assert_eq!(fs::read(&blob).unwrap(), b"correct");
    assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 1);
}

#[test]
fn every_admission_floor_recovers_a_corrupt_output_without_changing_the_build_key() {
    let t = workspace();
    let root = t.path();
    fs::write(root.join("BUILD"), r#"
genrule(name="gen",cmd="printf correct > data",outs=["data"],deterministic=True)
genrule(name="bundle",deps=["//:gen"],cmd="cat data data > result",outs=["result"],deterministic=True)
"#).unwrap();
    run(root, &["reproducibility", "check", "//:bundle"], 0);
    let hash = anneal_core::Digest::of(b"correct").to_hex();
    let blob = root
        .join(".anneal/store/objects")
        .join(&hash[..2])
        .join(&hash[2..]);
    for floor in ["declared", "validated"] {
        let args = ["build", "//:bundle", "--local-assurance", floor];
        run(root, &args, 0);
        assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 2);
        fs::write(&blob, b"corrupt").unwrap();
        let report = run(root, &args, 0);
        assert_eq!(report["summary"]["executed"], 1, "{report}");
        assert_eq!(report["summary"]["local_hits"], 1, "{report}");
        assert_eq!(fs::read(&blob).unwrap(), b"correct");
        assert_eq!(run(root, &args, 0)["summary"]["local_hits"], 2);
    }
}

#[test]
fn family_history_tracks_edits_but_never_validates_an_unseen_result() {
    let t = workspace();
    let root = t.path();
    let inspect = || {
        run(root, &["build", "//:first"], 0);
        run(root, &["explain", "//:first", "--trust"], 0)["actions"][0]["trust"].clone()
    };
    let check = || {
        run(
            root,
            &["reproducibility", "check", "//:first", "--replicates", "3"],
            0,
        )
    };
    check();
    let first = inspect();
    let p = &first["family_evidence"];
    assert_eq!(p["distinct_keys"], 1, "{p}");
    assert_eq!(p["replicates"], 3);
    assert_eq!(first["assurance"], "validated");
    fs::write(root.join("input"), "new data").unwrap();
    let changed = inspect();
    assert_eq!(changed["assurance"], "declared");
    assert_eq!(changed["family_evidence"]["family"], p["family"]);
    check();
    let second = inspect();
    assert_eq!(second["assurance"], "validated");
    assert_eq!(second["family_evidence"]["distinct_keys"], 2);
    assert_eq!(second["family_evidence"]["validations"], 2);
    assert_eq!(second["family_evidence"]["replicates"], 6);
    assert_eq!(second["family_evidence"]["machines"], 1);
    fs::write(root.join("BUILD"), r#"genrule(name="first",srcs=["input"],cmd="sort input > one",outs=["one"],deterministic=True)"#).unwrap();
    let other = inspect();
    assert_ne!(other["family_evidence"]["family"], p["family"]);
    assert_eq!(other["family_evidence"]["validations"], 0);
}

#[test]
fn portable_evidence_is_idempotent_and_does_not_grant_trust() {
    let source = workspace();
    let peer = workspace();
    let independent = tempfile::tempdir().unwrap();
    let summary = independent.path().join("history.txt");
    let path = summary.to_str().unwrap();
    run(source.path(), &["reproducibility", "check", "//:first"], 0);
    let report = run(source.path(), &["cache", "evidence"], 0);
    let family = report["families"][0]["family"].as_str().unwrap();
    let export = &["cache", "evidence", "--family", family, "--export", path];
    run(source.path(), export, 0);
    run(source.path(), export, 2);
    for _ in 0..2 {
        let imported = run(peer.path(), &["cache", "evidence", "--import", path], 0);
        assert_eq!(imported["families"], report["families"]);
        let build = run(
            peer.path(),
            &["build", "//:first", "--local-assurance", "validated"],
            0,
        );
        assert_eq!(build["summary"]["local_hits"], 0);
        let explanation = run(peer.path(), &["explain", "//:first", "--trust"], 0);
        assert_eq!(explanation["actions"][0]["trust"]["assurance"], "declared");
    }
    fs::write(&summary, "broken").unwrap();
    run(peer.path(), &["cache", "evidence", "--import", path], 2);
    assert_eq!(run(peer.path(), &["cache", "evidence"], 0), report);
}

#[test]
fn a_conflict_demotes_family_evidence_even_without_broad_quarantine() {
    let t = workspace();
    let root = t.path();
    fs::write(root.join("BUILD"), r#"
genrule(name="random",cmd="python3 -c 'import uuid; print(uuid.uuid4())' > out",outs=["out"],toolchains=["python"],deterministic=True)
"#).unwrap();
    run(root, &["reproducibility", "check", "//:random"], 1);
    let history = run(root, &["cache", "evidence"], 0);
    assert_eq!(history["families"][0]["stage"], "regressed", "{history}");
    assert_eq!(history["families"][0]["regressions"], 1);
    let quarantine = run(root, &["cache", "quarantine"], 0);
    assert_eq!(quarantine["families"], serde_json::json!([]));
}
