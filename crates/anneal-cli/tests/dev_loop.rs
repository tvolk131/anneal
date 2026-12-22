//! Local watch and disposable service clients exercise the installed CLI.
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_HOST_TOOLCHAINS");
    cmd
}

#[test]
fn service_session_probes_readiness_accepts_a_client_and_propagates_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let build = r#"service(
    name="db",
    cmd="exec python3 -I -c 'import socket, os, time; s = socket.socket(socket.AF_UNIX); s.bind(os.environ[\"ANNEAL_SERVICE_SOCK\"]); s.listen(); time.sleep(60)'",
    toolchains=["python"],
    readiness={"kind":"unix_socket"},
)
alias(name="server", actual="//:db")
filegroup(name="other", srcs=["input"])
"#;
    fs::write(root.join("BUILD"), build).unwrap();
    fs::write(root.join("input"), "example\n").unwrap();
    for (args, expected, text) in [
        (vec!["dev", "//:server"], 0, "ready: db"),
        (
            vec![
                "dev",
                "//:db",
                "--src",
                "input",
                "--cmd",
                r#"test -S "$ANNEAL_SERVICE_DB_SOCK" && cat input"#,
            ],
            0,
            "example",
        ),
        (
            vec!["dev", "//:db", "--cmd", "echo broken; exit 5"],
            1,
            "broken",
        ),
        (vec!["dev", "//:other"], 2, "must provide a service"),
    ] {
        let out = cli(root).args(args).output().unwrap();
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(expected), "{output}");
        assert!(output.contains(text), "{output}");
    }
    assert_eq!(fs::read_to_string(root.join("BUILD")).unwrap(), build);
    assert!(!root.join(".anneal-services").exists());
}

#[test]
fn watch_detects_same_length_edits_and_reverts_ignoring_private_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    fs::write(
        root.join("BUILD"),
        r#"command_test(name="check", srcs=["input"], deterministic=True, cmd="grep yes input")"#,
    )
    .unwrap();
    fs::write(root.join("input"), "yes").unwrap();
    let out = tempfile::NamedTempFile::new().unwrap();
    let mut child = cli(root)
        .args([
            "watch",
            "//:check",
            "--interval-ms",
            "100",
            "--max-runs",
            "3",
            "--json",
        ])
        .stdout(Stdio::from(out.reopen().unwrap()))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let lines = loop {
        let data = fs::read_to_string(out.path()).unwrap();
        let lines: Vec<_> = data
            .lines()
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
            .collect();
        if child.try_wait().unwrap().is_some() {
            break lines;
        }
        if start.elapsed() > Duration::from_secs(35) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("stalled after {data}");
        }
        if let Some(s) = match lines.len() {
            1 => Some("bad"),
            2 => Some("yes"),
            _ => None,
        } {
            if fs::read_to_string(root.join("input")).unwrap() != s {
                fs::write(root.join("replacement"), s).unwrap();
                fs::rename(root.join("replacement"), root.join("input")).unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(child.wait().unwrap().success(), "{lines:?}");
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[1]["ok"], false);
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["summary"]["local_hits"], 1);
}

#[test]
fn verify_populates_the_load_cache_and_read_only_queries_leave_it_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let build = root.join("BUILD");
    let cache = root.join(".anneal/local/load-cache/v1.bin");
    fs::write(&build, "command_test(name='a',cmd='true')").unwrap();
    let result = cli(root).args(["verify", "--full"]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let before = fs::read(&cache).unwrap();
    fs::write(&build, "command_test(name='b',cmd='true')").unwrap();
    let result = cli(root).args(["describe", "//:b"]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(&cache).unwrap(), before);
    let result = cli(root).args(["verify", "//:b"]).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_ne!(fs::read(&cache).unwrap(), before);
}

#[test]
fn exact_case_is_forwarded_only_to_the_supervised_cargo_client() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("BUILD"), r#"
service(name="ready", cmd="touch ready && sleep 60", readiness={"kind":"file","path":"ready"}, export_env={"ACTIVE":"yes"})
cargo_workspace(name="client",services=["//:ready"])
"#).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='client'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname='client'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
#[test] fn selected() { assert_eq!(std::env::var("ACTIVE").unwrap(), "yes"); }
#[test] fn unrelated() { panic!("must be filtered out"); }
"#,
    )
    .unwrap();
    let result = cli(root)
        .args([
            "test",
            "//:client[test:unit:client]",
            "--case",
            "selected",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let data: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(data["ok"], true, "{data}");
}
