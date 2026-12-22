//! Offline cross-ecosystem regression tests for field verification optimizations:
//! - Parallel verified staging (`anneal-exec/src/staging.rs`)
//! - Parallel warm-tree sync (`anneal-exec/src/warm.rs`)
//! - Parallel freshness capture (`anneal-cli/src/freshness.rs`)
//! - Shallow directory fanout in `WarmManifest::private_inventory` (`anneal-store/src/warm.rs`)
//!
//! Covers JS, Python, Rust, and generic multi-file verification (fresh, repeat,
//! receipt freshness, focused edit, fault injection, and CAS corruption fail-closed).

mod common;
use common::has_tool;

use common::{anneal, write_file};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn init_git(root: &Path) {
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."][..],
        &["commit", "-q", "-m", "initial"][..],
    ] {
        let out = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "user.name=Anneal Test",
                "-c",
                "user.email=test@anneal.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "gc.auto=0",
            ])
            .args(args)
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn run_json(root: &Path, args: &[&str], expected_code: i32) -> Value {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.extend_from_slice(args);
    full.push("--json");
    let out = anneal(root, &full);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(expected_code),
        "anneal {args:?} expected exit {expected_code}, got {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON from anneal {args:?}: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    })
}

#[test]
fn generic_multifile_verify_preserves_hash_checks_freshness_and_catches_cas_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(root, ".gitignore", ".anneal/\n");
    let mut srcs = vec!["data/leaf.txt".to_owned()];
    write_file(root, "data/leaf.txt", "offset=7\n");
    for i in 0..96 {
        let rel = format!("data/g_{:02}/f_{i:03}.txt", i / 12);
        write_file(root, &rel, &format!("payload-{i:03}\n"));
        srcs.push(rel);
    }
    write_file(
        root,
        "scripts/check.sh",
        "#!/bin/sh\nset -eu\ngrep -qx 'offset=7' summary.txt\nprintf 'TAP version 13\\n1..1\\nok 1 - ok\\n'\n",
    );
    let srcs_str = srcs
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    write_file(
        root,
        "BUILD.anneal",
        &format!(
            "genrule(\n  name = \"bundle\",\n  srcs = [{srcs_str}],\n  cmd = \"grep -qx 'payload-050' data/g_04/f_050.txt && cat data/leaf.txt > summary.txt\",\n  outs = [\"summary.txt\"],\n  deterministic = True,\n)\n\
             command_test(\n  name = \"check\",\n  cmd = \"sh scripts/check.sh\",\n  srcs = [\"scripts/check.sh\"],\n  deps = {{\"//:bundle\": \"summary.txt\"}},\n  deterministic = True,\n)\n"
        ),
    );
    init_git(root);

    // 1. Fresh verify passes.
    let fresh = run_json(root, &["verify", "--full"], 0);
    assert_eq!(fresh["ok"], true, "{fresh}");
    assert_eq!(fresh["complete"], true, "{fresh}");

    // 2. Repeat verify with receipt reports current freshness and cache hits.
    let receipt_path = tmp.path().join("receipt.json");
    let rcpt_arg = receipt_path.to_str().unwrap();
    let repeat = run_json(root, &["verify", "--full", "--receipt", rcpt_arg], 0);
    assert_eq!(repeat["ok"], true, "{repeat}");
    let rcpt: Value = serde_json::from_str(&fs::read_to_string(&receipt_path).unwrap()).unwrap();
    assert_eq!(rcpt["freshness"]["state"], "current", "{rcpt}");

    // 3. Focused edit re-executes, catches fault, and recovers.
    write_file(root, "data/leaf.txt", "offset=7\n# edited\n");
    let edited = run_json(root, &["verify"], 0);
    assert_eq!(edited["ok"], true, "{edited}");

    write_file(root, "data/leaf.txt", "offset=999\n");
    let failed = run_json(root, &["verify"], 1);
    assert_eq!(failed["ok"], false, "{failed}");

    write_file(root, "data/leaf.txt", "offset=7\n");
    let recovered = run_json(root, &["verify"], 0);
    assert_eq!(recovered["ok"], true, "{recovered}");

    // 4. Freshness detects same-size edit, mode change, and deletion accurately.
    write_file(root, "data/g_03/f_040.txt", "payload-999\n");
    fs::set_permissions(
        root.join("scripts/check.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::remove_file(root.join("data/g_07/f_095.txt")).unwrap();
    let status = run_json(root, &["status"], 0);
    assert_eq!(status["freshness"]["state"], "stale", "{status}");
    assert_eq!(status["freshness"]["count"], 3, "{status}");

    // Restore files so the next test isolates CAS corruption.
    write_file(root, "data/g_03/f_040.txt", "payload-040\n");
    write_file(root, "data/g_07/f_095.txt", "payload-095\n");

    // 5. Corrupt a CAS object blob for one of the 96 files; force a miss on leaf.txt
    //    and verify parallel staging fails closed rather than serving corrupt bytes.
    let target_digest = anneal_core::Digest::of(b"payload-050\n").to_hex();
    let blob = root
        .join(".anneal/store/objects")
        .join(&target_digest[..2])
        .join(&target_digest[2..]);
    assert!(blob.is_file(), "expected CAS blob at {}", blob.display());
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&blob, b"CORRUPTED!!!").unwrap();

    write_file(root, "data/leaf.txt", "offset=7\n# force-stage\n");
    let corrupt_out = anneal(root, &["verify"]);
    // Source ingestion can heal the blob from the checkout before staging.
    // A successful verify must leave the exact, verified source bytes in CAS.
    if corrupt_out.status.success() {
        assert_eq!(fs::read(&blob).unwrap(), b"payload-050\n");
    } else {
        let diagnostic = String::from_utf8_lossy(&corrupt_out.stderr);
        assert!(
            diagnostic.contains("digest") || diagnostic.contains("corrupt"),
            "unexpected failure: {diagnostic}"
        );
    }
}

#[test]
fn js_and_python_multifile_verify_fresh_repeat_edit_and_fault() {
    if !has_tool("node") || !has_tool("npm") || !has_tool("python3") || !has_tool("uv") {
        eprintln!("skipping js/python field_performance test: toolchains unavailable");
        return;
    }

    // JS npm_workspace with 80 modules
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(root, ".gitignore", ".anneal/\nnode_modules/\n");
        write_file(
            root,
            "BUILD.anneal",
            "npm_workspace(name = \"web\", scripts = {\"test\": {\"kind\": \"test\"}})\n",
        );
        write_file(
            root,
            "package.json",
            r#"{"name":"t-js","version":"1.0.0","private":true,"type":"module","scripts":{"test":"node --test --test-reporter=tap tests/app.test.mjs"}}"#,
        );
        write_file(
            root,
            "package-lock.json",
            r#"{"name":"t-js","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"t-js","version":"1.0.0"}}}"#,
        );
        for i in 0..80 {
            write_file(
                root,
                &format!("src/g_{:02}/m_{i:03}.mjs", i / 10),
                &format!("export const V_{i} = {i};\n"),
            );
        }
        write_file(root, "src/leaf.mjs", "export const X = 7;\n");
        write_file(
            root,
            "tests/app.test.mjs",
            "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { X } from '../src/leaf.mjs';\ntest('ok', () => assert.equal(X, 7));\n",
        );
        init_git(root);

        assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
        assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
        write_file(root, "src/leaf.mjs", "// edit\nexport const X = 7;\n");
        assert_eq!(run_json(root, &["verify"], 0)["ok"], true);
        write_file(root, "src/leaf.mjs", "export const X = 99;\n");
        assert_eq!(run_json(root, &["verify"], 1)["ok"], false);
        write_file(root, "src/leaf.mjs", "export const X = 7;\n");
        assert_eq!(run_json(root, &["verify"], 0)["ok"], true);
    }

    // Python python_workspace with 80 modules
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(root, ".gitignore", ".anneal/\n__pycache__/\n.venv/\n");
        write_file(
            root,
            "pyproject.toml",
            "[project]\nname = \"t-py\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n",
        );
        write_file(
            root,
            "uv.lock",
            "version = 1\nrevision = 3\nrequires-python = \">=3.10\"\n\n[[package]]\nname = \"t-py\"\nversion = \"0.1.0\"\nsource = { virtual = \".\" }\n",
        );
        let mut srcs = vec![
            "pkg/__init__.py".to_owned(),
            "pkg/leaf.py".to_owned(),
            "tests/__init__.py".to_owned(),
            "tests/test_app.py".to_owned(),
        ];
        write_file(root, "pkg/__init__.py", "");
        write_file(root, "tests/__init__.py", "");
        write_file(root, "pkg/leaf.py", "X = 7\n");
        for i in 0..80 {
            let rel = format!("pkg/m_{i:03}.py");
            write_file(root, &rel, &format!("V = {i}\n"));
            srcs.push(rel);
        }
        write_file(
            root,
            "tests/test_app.py",
            "import unittest\nfrom pkg.leaf import X\nclass T(unittest.TestCase):\n    def test_x(self): self.assertEqual(X, 7)\n",
        );
        let srcs_str = srcs
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(", ");
        write_file(
            root,
            "BUILD.anneal",
            &format!(
                "python_workspace(name = \"py\", srcs = [{srcs_str}], test = [\"-m\", \"unittest\", \"discover\", \"-s\", \"tests\", \"-v\"])\n"
            ),
        );
        init_git(root);

        assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
        assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
        write_file(root, "pkg/leaf.py", "# edit\nX = 7\n");
        assert_eq!(run_json(root, &["verify"], 0)["ok"], true);
        write_file(root, "pkg/leaf.py", "X = 99\n");
        assert_eq!(run_json(root, &["verify"], 1)["ok"], false);
        write_file(root, "pkg/leaf.py", "X = 7\n");
        assert_eq!(run_json(root, &["verify"], 0)["ok"], true);
    }
}

#[test]
fn rust_multicrate_verify_fresh_repeat_quick_edit_and_fault() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\ntarget/\n"),
        ("BUILD.anneal", "cargo_workspace(name = \"ws\")\n"),
    ]);
    let root = tmp.path();
    let mut members = Vec::new();
    for ci in 0..6 {
        let name = format!("c{ci:02}");
        members.push(format!("\"crates/{name}\""));
        write_file(
            root,
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        );
        let mut mods = String::new();
        for mi in 0..12 {
            mods.push_str(&format!("pub mod m{mi:02};\n"));
            write_file(
                root,
                &format!("crates/{name}/src/m{mi:02}.rs"),
                &format!("pub const V: usize = {ci}{mi};\n"),
            );
        }
        write_file(root, &format!("crates/{name}/src/lib.rs"), &mods);
    }
    members.push("\"crates/app\"".to_owned());
    write_file(
        root,
        "Cargo.toml",
        &format!(
            "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
            members.join(", ")
        ),
    );
    write_file(
        root,
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nc00 = { path = \"../c00\" }\n",
    );
    write_file(root, "crates/app/src/leaf.rs", "pub const X: usize = 7;\n");
    write_file(
        root,
        "crates/app/src/lib.rs",
        "pub mod leaf;\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn ok() { assert_eq!(crate::leaf::X, 7); assert_eq!(c00::m00::V, 0); }\n}\n",
    );
    let lock = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .expect("cargo available");
    assert!(lock.status.success());
    init_git(root);

    assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
    assert_eq!(run_json(root, &["verify", "--full"], 0)["ok"], true);
    write_file(
        root,
        "crates/app/src/leaf.rs",
        "// edit\npub const X: usize = 7;\n",
    );
    assert_eq!(run_json(root, &["verify", "--quick"], 0)["ok"], true);
    write_file(root, "crates/app/src/leaf.rs", "pub const X: usize = 99;\n");
    assert_eq!(run_json(root, &["verify", "--quick"], 1)["ok"], false);
    write_file(root, "crates/app/src/leaf.rs", "pub const X: usize = 7;\n");
    assert_eq!(run_json(root, &["verify", "--quick"], 0)["ok"], true);
}
