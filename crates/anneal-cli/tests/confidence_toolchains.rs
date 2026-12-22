//! Toolchain correctness checks that do not need a real compiler.
//!
//! * A local root's identity follows library-only replacement (same path,
//!   same tool executables), through the real CLI.
//! * The `rust-linker` host ABI records the linker and SDK builds.
//! * `anneal toolchain doctor` agrees with the resolver about the tools the
//!   `rust-linker` ABI supplies, so a freshly synced preset is not reported
//!   as missing `xcrun` on macOS.
//!
//! The end-to-end differential checks against native Cargo live in
//! `scripts/confidence-toolchains/confidence.py`.

#[allow(dead_code)] // The production dispatcher also serves init and CLI formatting.
#[path = "../src/toolchain_cmd.rs"]
mod toolchain_cmd;

mod common;
use common::write_file as write;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use clap::{Parser, Subcommand};
use serde_json::Value;

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Parser)]
struct TestCli {
    #[command(subcommand)]
    command: TestCommand,
}

#[derive(Subcommand)]
enum TestCommand {
    Toolchain(toolchain_cmd::Args),
}

fn host_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Run the real CLI with no Nix manifest and no host toolchains.
fn anneal(root: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .arg("--workspace-root")
        .arg(root)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join(".home"))
        .env("ANNEAL_TOOLCHAIN_CACHE", root.join(".toolchains"))
        .current_dir(root)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn provisioned_identity(root: &Path) -> String {
    let (code, stdout, stderr) = anneal(
        root,
        &["toolchain", "provision", "--apply", "rust", "--json"],
    );
    assert_eq!(code, 0, "provision failed:\n{stdout}\n{stderr}");
    let doc: Value = serde_json::from_str(&stdout).unwrap();
    doc["provisioned"][0]["identity"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// A sysroot laid out like a rustup toolchain. Nothing in it is executed.
fn fake_sysroot(root: &Path) {
    let triple = "host-triple";
    write(root, "bin/rustc", "#!/bin/sh\n");
    write(root, "bin/cargo", "#!/bin/sh\n");
    write(root, "lib/librustc_driver-0123456789abcdef.so", "driver");
    write(
        root,
        &format!("lib/rustlib/{triple}/lib/libstd-0123456789abcdef.rlib"),
        "std v1",
    );
    write(
        root,
        &format!("lib/rustlib/{triple}/bin/gcc-ld/ld.lld"),
        "lld",
    );
}

#[test]
fn local_root_identity_follows_library_only_replacement_through_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let sysroot = dir.path().join("sysroot");
    fake_sysroot(&sysroot);
    write(
        &ws,
        "anneal.toml",
        &format!(
            "[toolchains.rust]\nroot = {:?}\nhost_abi = \"rust-linker\"\n\
             [toolchains.rust.tools]\ncargo = \"bin/cargo\"\nrustc = \"bin/rustc\"\n",
            sysroot.display().to_string()
        ),
    );
    let first = provisioned_identity(&ws);
    assert_eq!(first, provisioned_identity(&ws), "identity must be stable");
    assert!(first.contains(";tree="), "{first}");
    assert!(first.contains(";host_abi=rust-linker"), "{first}");
    let abi = if cfg!(target_os = "macos") {
        ";abi_sdk="
    } else {
        ";abi_cc="
    };
    assert!(first.contains(abi), "{first}");

    // Same path and name, new contents: a library-only toolchain update.
    let std = sysroot.join("lib/rustlib/host-triple/lib/libstd-0123456789abcdef.rlib");
    let staged = sysroot.join("staged");
    fs::write(&staged, "std v2").unwrap();
    fs::rename(&staged, &std).unwrap();
    let after_std = provisioned_identity(&ws);
    assert_ne!(first, after_std, "std rlib replaced in place");

    // A replaced bundled linker is a different toolchain too.
    write(
        &sysroot,
        "lib/rustlib/host-triple/bin/gcc-ld/ld.lld",
        "lld v2",
    );
    assert_ne!(after_std, provisioned_identity(&ws), "gcc-ld replaced");

    // The tool executables were never touched.
    assert_eq!(
        fs::read_to_string(sysroot.join("bin/rustc")).unwrap(),
        "#!/bin/sh\n"
    );
}

fn doctor_json(root: &Path) -> Value {
    let argv = ["anneal", "toolchain", "doctor", "--json"];
    let TestCommand::Toolchain(args) = TestCli::try_parse_from(argv).unwrap().command;
    let (_, out) = toolchain_cmd::render_run(root, &args).unwrap();
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
}

#[test]
fn doctor_accepts_the_sdk_locator_supplied_by_rust_linker() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let saved: Vec<_> = ["ANNEAL_TOOLCHAIN_MANIFEST", "ANNEAL_HOST_TOOLCHAINS"]
        .iter()
        .map(|k| (*k, std::env::var_os(k)))
        .collect();
    for (key, _) in &saved {
        std::env::remove_var(key);
    }
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    write(ws, "BUILD", "cargo_workspace(name = \"ws\")\n");
    write(ws, "Cargo.toml", "[workspace]\nmembers = []\n");
    write(
        ws,
        "rust-toolchain.toml",
        "[toolchain]\nchannel = \"1.99.1\"\n",
    );
    // Exactly what `anneal toolchain add rust 1.99.1` writes: `tools` names
    // cargo and rustc only; `cc` and (macOS) `xcrun` come from the ABI.
    let platform = host_platform();
    let mut config = String::from("[toolchains.rust]\nhost_abi = \"rust-linker\"\n");
    for component in ["rustc", "cargo"] {
        config.push_str(&format!(
            "\n[[toolchains.rust.platforms.{platform}.components]]\nsubdir = \"{component}\"\n\
             url = \"https://example.invalid/{component}.tar.xz\"\nsha256 = \"{}\"\n",
            "0".repeat(64)
        ));
    }
    config.push_str("\n[toolchains.rust.tools]\ncargo = \"bin/cargo\"\nrustc = \"bin/rustc\"\n");
    write(ws, "anneal.toml", &config);

    let doc = doctor_json(ws);
    for (key, value) in saved {
        if let Some(value) = value {
            std::env::set_var(key, value);
        }
    }
    let rust: Vec<&Value> = doc["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["toolchain"] == "rust")
        .collect();
    let codes: Vec<&str> = rust.iter().filter_map(|d| d["code"].as_str()).collect();
    assert!(codes.contains(&"toolchain_not_provisioned"), "{rust:#?}");
    assert!(
        !codes.contains(&"pinned_tools_missing"),
        "doctor contradicts the resolver: {rust:#?}"
    );
    for diagnostic in &rust {
        assert_ne!(diagnostic["severity"], "error", "{diagnostic:#?}");
    }
}
