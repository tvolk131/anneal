//! Real-Cargo checks that a `cargo_workspace build` delivers libraries that
//! stand alone, and fails closed when Cargo's rlib holds only a metadata stub.
//!
//! These run the usual (Nix) toolchain. The nightly behaviour they guard
//! against (no rlib uplift, `-Z embed-metadata=no`) is probed against real
//! stable and nightly Cargo by `scripts/confidence-artifacts/probe.py`; see
//! `docs/benchmarks/confidence-artifacts.md`.

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, OptLevel, Platform};
use anneal_exec::{Executor, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn fixture(files: &[(&str, &str)]) -> (tempfile::TempDir, LocalExecutor, Action) {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    for (rel, body) in files {
        let path = ws.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::fs::write(
        ws.join("BUILD"),
        "cargo_workspace(name = \"ws\", doctests = False)\n",
    )
    .unwrap();
    let ok = std::process::Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(&ws)
        .status()
        .expect("cargo available")
        .success();
    assert!(ok, "cargo generate-lockfile failed");
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let registry = builtin_rules();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let label = anneal_core::Label::parse("//ws:ws").unwrap();
    let graph = load_package(tmp.path(), "ws", &registry).unwrap();
    let g = Analyzer::new(&graph, &registry, &cfg, tmp.path(), exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let build = anneal_analysis::demanded_actions(&g, &label, false)
        .into_iter()
        .find(|a| a.name().starts_with("cargo_workspace build"))
        .expect("a build action");
    (tmp, exec, build)
}

const LIB: (&str, &str) = (
    "core/Cargo.toml",
    "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
     [lib]\nname = \"core_lib\"\n\n[features]\nhost = []\n",
);
const LIB_SRC: (&str, &str) = (
    "core/src/lib.rs",
    "pub fn answer() -> u32 { if cfg!(feature = \"host\") { 7 } else { 42 } }\n",
);

/// The member library is also a build-dependency with another feature set,
/// so Cargo builds it twice. The build asks Cargo to embed metadata, the
/// usual Cargo accepts that, and the delivered rlib is the workspace's unit
/// and links on its own.
#[test]
fn delivered_rlibs_embed_metadata_and_stand_alone() {
    let (tmp, exec, build) = fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"2\"\n",
        ),
        LIB,
        LIB_SRC,
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\ncore-lib = { path = \"../core\" }\n\n\
             [build-dependencies]\ncore-lib = { path = \"../core\", features = [\"host\"] }\n",
        ),
        (
            "app/build.rs",
            "fn main() { println!(\"cargo:rustc-env=HOST_ANSWER={}\", core_lib::answer()); }\n",
        ),
        (
            "app/src/main.rs",
            "fn main() { println!(\"{} {}\", env!(\"HOST_ANSWER\"), core_lib::answer()); }\n",
        ),
    ]);
    let command = build.command();
    assert_eq!(command[3], anneal_exec::CARGO_UNIT_ARTIFACTS_MARKER);
    assert_eq!(
        command[5..9],
        ["cargo", "build", "--config", "unstable.embed-metadata=true"]
    );
    let result = exec.execute(&build).unwrap();
    assert!(result.success(), "{:?}", result.failure_output);
    let rlib = exec
        .cas()
        .get(&result.outputs["target/debug/libcore_lib.rlib"])
        .unwrap()
        .unwrap();

    // A consumer compiled against the delivered file alone sees the
    // workspace's feature set, not the build-dependency's.
    let dir = tmp.path().join("consumer");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("libcore_lib.rlib"), &rlib).unwrap();
    std::fs::write(
        dir.join("main.rs"),
        "fn main() { println!(\"{}\", core_lib::answer()); }\n",
    )
    .unwrap();
    let rustc = std::process::Command::new("rustc")
        .current_dir(&dir)
        .args(["--edition", "2021", "main.rs", "-o", "consumer", "--extern"])
        .arg(format!(
            "core_lib={}",
            dir.join("libcore_lib.rlib").display()
        ))
        .output()
        .unwrap();
    assert!(rustc.status.success(), "{rustc:?}");
    let run = std::process::Command::new(dir.join("consumer"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(run.stdout).unwrap(), "42\n");
}

/// A workspace whose own flags make rustc leave only a metadata stub in the
/// rlib (as nightly Cargo does by default) fails instead of delivering a
/// library no consumer can use. The usual Cargo still uplifts the stub, so
/// this also covers verification of an artifact already at its output.
#[test]
fn metadata_stub_rlibs_fail_closed() {
    let (_tmp, exec, build) = fixture(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\"]\nresolver = \"2\"\n",
        ),
        LIB,
        LIB_SRC,
        (
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-Zembed-metadata=no\"]\n\n[env]\nRUSTC_BOOTSTRAP = \"1\"\n",
        ),
    ]);
    let result = exec.execute(&build).unwrap();
    assert!(!result.success(), "a metadata stub was delivered");
    let report = result.failure_output.unwrap_or_default();
    for part in [
        "does not embed the crate metadata Cargo reported in",
        "libcore_lib",
        ".rmeta",
        "-Zembed-metadata=no",
    ] {
        assert!(report.contains(part), "{part:?} not in {report}");
    }
    assert!(result.outputs.is_empty());
}
