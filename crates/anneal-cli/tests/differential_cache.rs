//! Differential correctness tests for Track C:
//! Clean hermetic vs Incremental warm vs Shared store vs Remote HTTP cache.
//!
//! For every mutation step (initial state, same-length content edits, backdated
//! and frozen mtime timestamp tricks, mtime-only touches, breaking test edits,
//! reversions back to earlier states, file/test deletions, upstream fixed-output
//! swaps, namespace isolation, read-only remote cache, and corrupted remote blob
//! rejection), asserts that:
//! - exit status and JSON `ok` match the clean hermetic ground-truth oracle,
//! - per-test `test_exit` outcomes match the clean oracle,
//! - materialized artifact trees are byte-for-byte identical to the clean oracle,
//! - executed binary stdout matches the clean oracle,
//! - cache hits genuinely occur on shared/reverted/remote states and NEVER serve
//!   stale artifacts or stale passing test results after edits or timestamp tricks.

mod common;
use common::read_tree;

use common::write_file;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, SystemTime};

use anneal_core::Digest;
use serde_json::Value;

fn anneal_cmd(root: &Path, xdg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    common::clear_inherited_anneal_env(&mut cmd);
    common::prefer_host_toolchains(&mut cmd);
    if let Some(wrapper) = common::rustc_wrapper() {
        cmd.env("ANNEAL_RUSTC_WRAPPER", wrapper);
    }
    cmd.current_dir(root)
        .env_remove("CI")
        .env("XDG_CONFIG_HOME", xdg);
    cmd
}

/// Tiny loopback HTTP/1.1 static file server for `http_file` targets.
struct FileServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FileServer {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let path = req
                                .lines()
                                .next()
                                .and_then(|l| l.split_whitespace().nth(1))
                                .unwrap_or("/");
                            if let Some(body) = files.get(path) {
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(body);
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Live `anneal cache serve` process with RAII cleanup.
struct RemoteCacheServer {
    url: String,
    token: String,
    dir: PathBuf,
    _tmp: tempfile::TempDir,
    child: Child,
}

impl RemoteCacheServer {
    fn start(token: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("remote-cache");
        fs::create_dir_all(&dir).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_anneal"))
            .args([
                "cache",
                "serve",
                "--bind",
                "127.0.0.1:0",
                "--dir",
                dir.to_str().unwrap(),
                "--bearer-token",
                token,
                "--max-bytes",
                "64M",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn anneal cache serve");

        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).expect("read listen URL");
        let url = line
            .split_whitespace()
            .find(|tok| tok.starts_with("http://127.0.0.1:"))
            .unwrap_or_else(|| panic!("expected listening URL in: {line:?}"))
            .to_owned();

        Self {
            url,
            token: token.to_owned(),
            dir,
            _tmp: tmp,
            child,
        }
    }
}

impl Drop for RemoteCacheServer {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = self.child.wait();
    }
}

/// Set a file's mtime to a specific Unix timestamp (seconds since epoch).
fn set_mtime(path: &Path, secs: u64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// Snapshot all regular files recursively under `dir` as relative path -> raw bytes.
/// Sync a declarative workspace file map onto `root`, removing deleted files
/// (never touching `.anneal/`) and applying optional per-file mtime overrides.
fn apply_state(root: &Path, files: &BTreeMap<String, Vec<u8>>, mtimes: &BTreeMap<String, u64>) {
    // Delete files present on disk (outside `.anneal/`) that are no longer in `files`.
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

#[derive(Debug, PartialEq, Eq)]
struct BuildTestObservation {
    build_exit: i32,
    build_ok: bool,
    artifacts: BTreeMap<PathBuf, Vec<u8>>,
    test_exit: i32,
    test_ok: bool,
    test_action_exits: Vec<(String, Option<i64>)>,
}

struct RegimeConfig<'a> {
    store_dir: &'a str,
    exec_mode: &'a str,
    remote: Option<(&'a str, &'a str, &'a str, bool)>, // (url, token, namespace, read_only)
}

fn run_json(root: &Path, xdg: &Path, cfg: &RegimeConfig<'_>, args: &[&str]) -> (Output, Value) {
    let mut cmd = anneal_cmd(root, xdg);
    cmd.env("ANNEAL_STORE_DIR", cfg.store_dir).args(args).args([
        "--exec-mode",
        cfg.exec_mode,
        "--json",
    ]);
    if let Some((url, token, ns, read_only)) = cfg.remote {
        cmd.args(["--remote-cache", url, "--remote-cache-namespace", ns])
            .env("ANNEAL_REMOTE_CACHE_TOKEN", token);
        if read_only {
            cmd.arg("--remote-cache-read-only");
        }
    }
    let out = cmd.output().expect("run anneal");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON for {args:?}: {e}\nstatus: {:?}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
    });
    (out, json)
}

fn observe_build_and_test(
    root: &Path,
    xdg: &Path,
    cfg: &RegimeConfig<'_>,
    build_target: &str,
    test_target: &str,
) -> (BuildTestObservation, Value, Value) {
    let out_tmp = tempfile::tempdir().unwrap();
    let export_dir = out_tmp.path().join("exported");
    let (build_out, build_json) = run_json(
        root,
        xdg,
        cfg,
        &["build", build_target, "--out", export_dir.to_str().unwrap()],
    );
    let artifacts = if build_out.status.success() {
        read_tree(&export_dir)
    } else {
        BTreeMap::new()
    };

    let (test_out, test_json) = run_json(root, xdg, cfg, &["test", test_target]);
    let mut test_action_exits: Vec<(String, Option<i64>)> = test_json["actions"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter(|a| !a["test_exit"].is_null())
        .map(|a| {
            (
                a["action"].as_str().unwrap_or("").to_owned(),
                a["test_exit"].as_i64(),
            )
        })
        .collect();
    test_action_exits.sort();

    let obs = BuildTestObservation {
        build_exit: build_out.status.code().unwrap_or(-1),
        build_ok: build_json["ok"].as_bool().unwrap_or(false),
        artifacts,
        test_exit: test_out.status.code().unwrap_or(-1),
        test_ok: test_json["ok"].as_bool().unwrap_or(false),
        test_action_exits,
    };
    (obs, build_json, test_json)
}

fn cache_field(report: &Value, action_substr: &str) -> Option<String> {
    report["actions"]
        .as_array()?
        .iter()
        .find(|a| {
            a["action"]
                .as_str()
                .is_some_and(|name| name.contains(action_substr))
        })
        .and_then(|a| a["cache"].as_str())
        .map(ToOwned::to_owned)
}

#[test]
fn differential_genrule_and_test_dag_across_edits_reversions_deletions_and_timestamps() {
    // Upstream HTTP file server serving two pinned assets for remote-promotable FOD testing.
    let asset_v1 = b"asset-payload-v1\n".to_vec();
    let asset_v2 = b"asset-payload-v2\n".to_vec();
    let sha_v1 = Digest::of(&asset_v1).to_hex();
    let sha_v2 = Digest::of(&asset_v2).to_hex();
    let mut http_files = HashMap::new();
    http_files.insert("/v1.txt".to_owned(), asset_v1);
    http_files.insert("/v2.txt".to_owned(), asset_v2);
    let upstream = FileServer::start(http_files);
    let remote = RemoteCacheServer::start("diff-token");

    let make_state = |input_txt: &str, extra_txt: Option<&str>, use_v2_asset: bool| {
        let mut files = BTreeMap::new();
        let (asset_path, asset_sha) = if use_v2_asset {
            ("/v2.txt", sha_v2.as_str())
        } else {
            ("/v1.txt", sha_v1.as_str())
        };
        files.insert(
            "asset/BUILD".to_owned(),
            format!(
                "http_file(name = \"data\", url = \"{}{asset_path}\", sha256 = \"{asset_sha}\")\n",
                upstream.base_url
            )
            .into_bytes(),
        );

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
                "    deps = [\"//base:base\", \"//asset:data\"],\n",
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

    // Persistent workspaces for incremental, shared (A + B), and remote regimes.
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_inc = sandbox.path().join("inc");
    let ws_shared_a = sandbox.path().join("shared_a");
    let ws_shared_b = sandbox.path().join("shared_b");
    let shared_store = sandbox.path().join("shared_store");
    let ws_remote = sandbox.path().join("remote_ws");
    for d in [
        &xdg,
        &ws_inc,
        &ws_shared_a,
        &ws_shared_b,
        &shared_store,
        &ws_remote,
    ] {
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
            make_state("alpha=001\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_100)]),
            true,
        ),
        (
            "step1_same_length_edit",
            make_state("alpha=002\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_200)]),
            true,
        ),
        (
            // Same byte length (10 bytes) AND mtime frozen/rewound BEFORE step1!
            "step2_same_length_edit_backdated_mtime",
            make_state("alpha=003\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 915_148_800)]), // 1999-01-01
            true,
        ),
        (
            // Identical content bytes to step2, mtime bumped far forward.
            "step3_mtime_only_touch_unchanged_bytes",
            make_state("alpha=003\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 1_800_000_000)]),
            true,
        ),
        (
            // Breaking edit: build still succeeds, test MUST fail across all regimes.
            "step4_breaking_edit_test_fails",
            make_state("BROKEN=99\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 915_148_800)]),
            false,
        ),
        (
            // Reversion back to exact step0 bytes (with a different mtime!).
            "step5_revert_to_step0",
            make_state("alpha=001\n", Some("extra=A\n"), false),
            BTreeMap::from([("base/input.txt".to_owned(), 1_700_000_999)]),
            true,
        ),
        (
            // Deletion of `base/extra.txt` + updated BUILD.
            "step6_delete_extra_input",
            make_state("alpha=001\n", None, false),
            BTreeMap::new(),
            true,
        ),
        (
            // Upstream fixed-output swap to v2 asset.
            "step7_swap_upstream_http_file_v2",
            make_state("alpha=001\n", None, true),
            BTreeMap::new(),
            true,
        ),
        (
            // Revert upstream fixed-output back to v1 asset (must hit remote cache!).
            "step8_revert_upstream_http_file_v1",
            make_state("alpha=001\n", None, false),
            BTreeMap::new(),
            true,
        ),
    ];

    let shared_store_str = shared_store.to_str().unwrap();
    let cfg_clean = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: None,
    };
    let cfg_inc = RegimeConfig {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };
    let cfg_shared = RegimeConfig {
        store_dir: shared_store_str,
        exec_mode: "incremental",
        remote: None,
    };
    let cfg_remote = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "diff-ns", false)),
    };

    let mut step0_clean_artifacts = None;

    for (name, files, mtimes, expect_test_pass) in &steps {
        // 1. Clean hermetic oracle (brand-new workspace + brand-new store every step).
        let clean_tmp = tempfile::tempdir().unwrap();
        apply_state(clean_tmp.path(), files, mtimes);
        let (obs_clean, _, _) = observe_build_and_test(
            clean_tmp.path(),
            &xdg,
            &cfg_clean,
            "//app:bundle",
            "//app:check",
        );
        assert_eq!(
            obs_clean.test_ok, *expect_test_pass,
            "{name}: clean oracle test_ok mismatch: {obs_clean:?}"
        );
        if *name == "step0_initial" {
            step0_clean_artifacts = Some(obs_clean.artifacts.clone());
        }
        if *name == "step5_revert_to_step0" {
            assert_eq!(
                Some(&obs_clean.artifacts),
                step0_clean_artifacts.as_ref(),
                "reversion must reproduce exact step0 artifacts"
            );
        }

        // 2. Incremental in-place workspace.
        apply_state(&ws_inc, files, mtimes);
        let (obs_inc, build_inc_json, test_inc_json) =
            observe_build_and_test(&ws_inc, &xdg, &cfg_inc, "//app:bundle", "//app:check");
        assert_eq!(
            obs_inc, obs_clean,
            "{name}: incremental diverged from clean oracle"
        );
        if *name == "step3_mtime_only_touch_unchanged_bytes" || *name == "step5_revert_to_step0" {
            assert_eq!(
                cache_field(&build_inc_json, "//app:bundle").as_deref(),
                Some("local"),
                "{name}: expected incremental local cache hit: {build_inc_json}"
            );
            assert_eq!(
                cache_field(&test_inc_json, "//app:check").as_deref(),
                Some("local"),
                "{name}: expected incremental test local cache hit: {test_inc_json}"
            );
        }

        // 3. Shared store across two distinct workspaces (A writes, B reuses).
        apply_state(&ws_shared_a, files, mtimes);
        let (obs_sa, _, _) = observe_build_and_test(
            &ws_shared_a,
            &xdg,
            &cfg_shared,
            "//app:bundle",
            "//app:check",
        );
        assert_eq!(
            obs_sa, obs_clean,
            "{name}: shared_a diverged from clean oracle"
        );

        apply_state(&ws_shared_b, files, mtimes);
        let (obs_sb, build_sb_json, test_sb_json) = observe_build_and_test(
            &ws_shared_b,
            &xdg,
            &cfg_shared,
            "//app:bundle",
            "//app:check",
        );
        assert_eq!(
            obs_sb, obs_clean,
            "{name}: shared_b diverged from clean oracle"
        );
        assert_eq!(
            cache_field(&build_sb_json, "//app:bundle").as_deref(),
            Some("local"),
            "{name}: expected shared_b to hit shared store populated by shared_a: {build_sb_json}"
        );
        if *expect_test_pass {
            assert_eq!(
                cache_field(&test_sb_json, "//app:check").as_deref(),
                Some("local"),
                "{name}: expected shared_b test hit from shared store: {test_sb_json}"
            );
        }

        // 4. Remote HTTP cache: wipe local `.anneal` every step to force remote lookup.
        let _ = fs::remove_dir_all(ws_remote.join(".anneal"));
        apply_state(&ws_remote, files, mtimes);
        let (obs_rem, build_rem_json, _) =
            observe_build_and_test(&ws_remote, &xdg, &cfg_remote, "//app:bundle", "//app:check");
        assert_eq!(
            obs_rem, obs_clean,
            "{name}: remote diverged from clean oracle"
        );
        if *name == "step1_same_length_edit" || *name == "step8_revert_upstream_http_file_v1" {
            assert_eq!(
                cache_field(&build_rem_json, "//asset:data").as_deref(),
                Some("remote"),
                "{name}: expected remote cache hit on promotable http_file: {build_rem_json}"
            );
        }
    }
}

#[test]
fn differential_cargo_workspace_clean_vs_incremental_vs_shared_vs_remote() {
    let remote = RemoteCacheServer::start("cargo-diff-token");

    let make_cargo_state = |val: i32, data: &str, expect_val: i32, extra_test: Option<&str>| {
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
        if let Some(src) = extra_test {
            files.insert("app/tests/extra.rs".to_owned(), src.as_bytes().to_vec());
        }
        files
    };

    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_inc = sandbox.path().join("inc");
    let ws_shared_a = sandbox.path().join("shared_a");
    let ws_shared_b = sandbox.path().join("shared_b");
    let shared_store = sandbox.path().join("shared_store");
    let ws_remote = sandbox.path().join("remote_ws");
    for d in [
        &xdg,
        &ws_inc,
        &ws_shared_a,
        &ws_shared_b,
        &shared_store,
        &ws_remote,
    ] {
        fs::create_dir_all(d).unwrap();
    }

    let shared_store_str = shared_store.to_str().unwrap();
    let cfg_clean = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: None,
    };
    let cfg_inc = RegimeConfig {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };
    let cfg_shared = RegimeConfig {
        store_dir: shared_store_str,
        exec_mode: "incremental",
        remote: None,
    };
    let cfg_remote = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "cargo-ns", false)),
    };

    let run_cargo_regime = |root: &Path, cfg: &RegimeConfig<'_>| -> (i32, String, i32, bool) {
        let mut run_cmd = anneal_cmd(root, &xdg);
        run_cmd.env("ANNEAL_STORE_DIR", cfg.store_dir).args([
            "run",
            "//:ws[bin:app]",
            "--exec-mode",
            cfg.exec_mode,
        ]);
        if let Some((url, token, ns, read_only)) = cfg.remote {
            run_cmd
                .args(["--remote-cache", url, "--remote-cache-namespace", ns])
                .env("ANNEAL_REMOTE_CACHE_TOKEN", token);
            if read_only {
                run_cmd.arg("--remote-cache-read-only");
            }
        }
        let bin_out = run_cmd.output().expect("anneal run");
        // The CLI also prints build progress. Compare the fixture's output,
        // independent of whether the preceding build executed or hit a cache.
        let bin_stdout = String::from_utf8_lossy(&bin_out.stdout)
            .lines()
            .filter(|line| line.starts_with("val="))
            .collect::<Vec<_>>()
            .join("\n");
        let (test_out, test_json) = run_json(root, &xdg, cfg, &["test", "//:ws"]);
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
            make_cargo_state(10, "v1\n", 10, None),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 1_700_000_100)]),
            "val=10 data=v1",
            true,
        ),
        (
            // Same byte length (`10` -> `20`) AND backdated mtime to 1999!
            "cargo_step1_lib_edit_backdated_mtime",
            make_cargo_state(20, "v1\n", 20, None),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 915_148_800)]),
            "val=20 data=v1",
            true,
        ),
        (
            // Same byte length `include_str!` / `build.rs` input edit (`v1` -> `v2`) with backdated mtime!
            "cargo_step2_include_str_edit_backdated_mtime",
            make_cargo_state(20, "v2\n", 20, None),
            BTreeMap::from([("app/data.txt".to_owned(), 915_148_800)]),
            "val=20 data=v2",
            true,
        ),
        (
            // Failing test edit (`value() == 99` vs expected `20`).
            "cargo_step3_failing_test",
            make_cargo_state(99, "v2\n", 20, None),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 915_148_800)]),
            "val=99 data=v2",
            false,
        ),
        (
            // Revert back to exact step0 state.
            "cargo_step4_revert_to_step0",
            make_cargo_state(10, "v1\n", 10, None),
            BTreeMap::from([("corelib/src/lib.rs".to_owned(), 915_148_800)]),
            "val=10 data=v1",
            true,
        ),
        (
            // Add a failing integration test file `app/tests/extra.rs`.
            "cargo_step5_add_failing_integration_test",
            make_cargo_state(
                10,
                "v1\n",
                10,
                Some("#[test] fn extra_fail() { panic!(\"boom\"); }\n"),
            ),
            BTreeMap::new(),
            "val=10 data=v1",
            false,
        ),
        (
            // Delete `app/tests/extra.rs`: warm incremental tree must NOT keep stale ghost test binary!
            "cargo_step6_delete_integration_test",
            make_cargo_state(10, "v1\n", 10, None),
            BTreeMap::new(),
            "val=10 data=v1",
            true,
        ),
    ];

    for (name, files, mtimes, expected_line, expect_test_pass) in &steps {
        let clean_tmp = tempfile::tempdir().unwrap();
        apply_state(clean_tmp.path(), files, mtimes);
        let clean_res = run_cargo_regime(clean_tmp.path(), &cfg_clean);
        assert_eq!(
            clean_res.0, 0,
            "{name}: clean binary run failed: {clean_res:?}"
        );
        assert!(
            clean_res.1 == *expected_line,
            "{name}: expected {expected_line:?} in clean stdout: {:?}",
            clean_res.1
        );
        assert_eq!(
            clean_res.3, *expect_test_pass,
            "{name}: clean test_ok mismatch"
        );

        apply_state(&ws_inc, files, mtimes);
        let inc_res = run_cargo_regime(&ws_inc, &cfg_inc);
        assert_eq!(
            inc_res, clean_res,
            "{name}: incremental diverged from clean"
        );

        apply_state(&ws_shared_a, files, mtimes);
        let sa_res = run_cargo_regime(&ws_shared_a, &cfg_shared);
        assert_eq!(sa_res, clean_res, "{name}: shared_a diverged from clean");

        apply_state(&ws_shared_b, files, mtimes);
        let sb_res = run_cargo_regime(&ws_shared_b, &cfg_shared);
        assert_eq!(sb_res, clean_res, "{name}: shared_b diverged from clean");

        let _ = fs::remove_dir_all(ws_remote.join(".anneal"));
        apply_state(&ws_remote, files, mtimes);
        let rem_res = run_cargo_regime(&ws_remote, &cfg_remote);
        assert_eq!(rem_res, clean_res, "{name}: remote diverged from clean");
    }
}

#[test]
fn differential_remote_cache_namespaces_read_only_and_corrupted_blob_recovery() {
    let payload_a = b"namespace-a-artifact\n".to_vec();
    let payload_b = b"namespace-b-artifact\n".to_vec();
    let sha_a = Digest::of(&payload_a).to_hex();
    let sha_b = Digest::of(&payload_b).to_hex();
    let mut http_files = HashMap::new();
    http_files.insert("/a.txt".to_owned(), payload_a.clone());
    http_files.insert("/b.txt".to_owned(), payload_b.clone());
    let upstream = FileServer::start(http_files);
    let remote = RemoteCacheServer::start("sec-token");

    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    fs::create_dir_all(&xdg).unwrap();

    let make_ws = |url_path: &str, sha: &str| {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "pkg/BUILD",
            format!(
                "http_file(name = \"asset\", url = \"{}{url_path}\", sha256 = \"{sha}\")\n",
                upstream.base_url
            )
            .as_bytes(),
        );
        dir
    };

    // 1. Populate namespace `ns-a`.
    let ws_a = make_ws("/a.txt", &sha_a);
    let out_a = sandbox.path().join("out_a");
    let cfg_ns_a = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "ns-a", false)),
    };
    let (res_a, _) = run_json(
        ws_a.path(),
        &xdg,
        &cfg_ns_a,
        &["build", "//pkg:asset", "--out", out_a.to_str().unwrap()],
    );
    assert!(res_a.status.success());
    let expected_a = read_tree(&out_a);

    // 2. Read-only consumer in `ns-a` (fresh workspace) hits remote cache and matches byte-for-byte.
    let ws_ro = make_ws("/a.txt", &sha_a);
    let out_ro = sandbox.path().join("out_ro");
    let cfg_ns_a_ro = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "ns-a", true)),
    };
    let (res_ro, json_ro) = run_json(
        ws_ro.path(),
        &xdg,
        &cfg_ns_a_ro,
        &["build", "//pkg:asset", "--out", out_ro.to_str().unwrap()],
    );
    assert!(res_ro.status.success());
    assert_eq!(read_tree(&out_ro), expected_a);
    assert_eq!(
        cache_field(&json_ro, "//pkg:asset").as_deref(),
        Some("remote"),
        "read-only consumer must hit remote cache: {json_ro}"
    );

    // 3. Different namespace `ns-b` with read-only must NOT hit `ns-a` and must NOT upload to `ns-b`.
    let ws_b_ro = make_ws("/b.txt", &sha_b);
    let out_b_ro = sandbox.path().join("out_b_ro");
    let cfg_ns_b_ro = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "ns-b", true)),
    };
    let (res_b_ro, json_b_ro) = run_json(
        ws_b_ro.path(),
        &xdg,
        &cfg_ns_b_ro,
        &["build", "//pkg:asset", "--out", out_b_ro.to_str().unwrap()],
    );
    assert!(res_b_ro.status.success());
    assert_eq!(
        cache_field(&json_b_ro, "//pkg:asset").as_deref(),
        Some("none"),
        "different namespace must miss: {json_b_ro}"
    );

    // 4. Corrupt the stored blob on disk inside the remote cache server for `ns-a`!
    //    Anneal's SHA-256 verification must reject the poisoned blob and recover cleanly
    //    from upstream, still producing the exact byte-identical artifact as clean.
    let mut corrupted = 0usize;
    fn corrupt_matching_blob(dir: &Path, needle: &str, count: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                corrupt_matching_blob(&path, needle, count);
            } else if path.to_string_lossy().contains(needle) {
                fs::write(&path, b"CORRUPTED-BY-ADVERSARY\n").unwrap();
                *count += 1;
            }
        }
    }
    corrupt_matching_blob(&remote.dir, &sha_a, &mut corrupted);
    assert!(
        corrupted >= 1,
        "expected to locate and corrupt remote blob {sha_a} in {}",
        remote.dir.display()
    );

    let ws_recover = make_ws("/a.txt", &sha_a);
    let out_recover = sandbox.path().join("out_recover");
    let (res_rec, json_rec) = run_json(
        ws_recover.path(),
        &xdg,
        &cfg_ns_a_ro,
        &[
            "build",
            "//pkg:asset",
            "--out",
            out_recover.to_str().unwrap(),
        ],
    );
    assert!(
        res_rec.status.success(),
        "must recover cleanly from corrupted remote blob: {json_rec}"
    );
    assert_eq!(
        read_tree(&out_recover),
        expected_a,
        "recovered artifact must be byte-identical to clean oracle"
    );
    assert_eq!(
        cache_field(&json_rec, "//pkg:asset").as_deref(),
        Some("none"),
        "corrupted remote blob must be rejected, not served as a remote hit: {json_rec}"
    );
}

/// Linux can promote a sealed action to a shared cache. A conflict between
/// independent publishers must be visible to a third, entirely cold checkout.
#[cfg(target_os = "linux")]
#[test]
fn remote_conflict_blocks_reuse_after_restart() {
    let remote = RemoteCacheServer::start("determinism-test");
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let cfg = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "recheck", false)),
    };
    let workspace = || {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "BUILD",
            br#"
genrule(name="nonce", outs=["nonce.txt"], deterministic=True, toolchains=["python"],
        cmd="python3 -I -c 'import os; print(os.urandom(32).hex())' > nonce.txt")
"#,
        );
        dir
    };
    let run = |root: &Path, args: &[&str]| run_json(root, &xdg, &cfg, args);
    let first = workspace();
    let (result, report) = run(first.path(), &["build", "//:nonce"]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(report["remote"]["uploads"], 1, "{report}");
    // A sampled remote hit must be compared to a fresh result even when
    // this reader has no local mapping. No provisional remote hit survives.
    let sampled = workspace();
    let (result, report) = run(
        sampled.path(),
        &[
            "build",
            "//:nonce",
            "--cache-sample-percent",
            "100",
            "--quarantine-family",
            "--remote-cache-read-only",
        ],
    );
    assert!(!result.status.success(), "{report}");
    assert!(report.to_string().contains("quarantin"), "{report}");
    let local =
        anneal_store::ActionCache::open(sampled.path().join(".anneal/store/actions")).unwrap();
    let conflict = local.list_quarantined().unwrap();
    assert_eq!(conflict.len(), 1);
    assert!(local.lookup(&conflict[0].key).unwrap().is_none());
    assert_eq!(local.list_quarantined_families().unwrap().len(), 1);
    let second = workspace();
    let (result, report) = run(second.path(), &["build", "//:nonce", "--recheck-cache"]);
    assert!(!result.status.success(), "{report}");
    assert!(report.to_string().contains("quarantin"), "{report}");
    let server_cache =
        anneal_store::ActionCache::open(remote.dir.join("ns/recheck/actions")).unwrap();
    assert_eq!(server_cache.list_quarantined().unwrap().len(), 1);
    let third = workspace();
    for dir in [&third, &third, &second] {
        let (result, report) = run(dir.path(), &["build", "//:nonce"]);
        assert!(result.status.success(), "{result:?}");
        assert_eq!(report["summary"]["executed"], 1, "{report}");
        assert_eq!(report["remote"]["uploads"], 0, "{report}");
    }
}

/// Evidence is local to its store. Neither trusted writers nor an enforced
/// sandbox can vouch for an unseen result on behalf of another checkout.
#[cfg(target_os = "linux")]
#[test]
fn validated_remote_admission_checks_both_directions() {
    let server = RemoteCacheServer::start("assurance-test");
    let tmp = tempfile::tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let cfg = RegimeConfig {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&server.url, &server.token, "assurance", false)),
    };
    let workspace = || {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "BUILD",
            br#"genrule(name="emit",outs=["o"],cmd="echo hello > o",deterministic=True)"#,
        );
        write_file(
            dir.path(),
            "anneal.toml",
            b"[cache]\nremote_assurance='validated'\n",
        );
        dir
    };
    let run = |d: &tempfile::TempDir, args: &[&str]| {
        let (result, report) = run_json(d.path(), &xdg, &cfg, args);
        assert!(result.status.success(), "{result:?}");
        report
    };
    let producer = workspace();
    let build = &["build", "//:emit"];
    let check = &["reproducibility", "check", "//:emit"];
    assert_eq!(run(&producer, build)["remote"]["uploads"], 0);
    run(&producer, check);
    assert_eq!(
        run(&producer, &["build", "//:emit", "--recheck-cache"])["remote"]["uploads"],
        1
    );
    let fresh = workspace();
    let rejected = run(&fresh, build);
    assert_eq!(rejected["summary"]["remote_hits"], 0, "{rejected}");
    assert_eq!(rejected["summary"]["executed"], 1);
    let consumer = workspace();
    run(&consumer, check);
    let admitted = run(&consumer, build);
    assert_eq!(admitted["summary"]["remote_hits"], 1, "{admitted}");
}

#[test]
fn invalid_remote_evidence_settings_fail_without_printing_secrets() {
    let workspace = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let file = other.path().join("key");
    fs::write(&file, "test:private-invalid-string").unwrap();
    write_file(
        workspace.path(),
        "BUILD",
        br#"genrule(name="emit",outs=["o"],cmd="echo hello > o",deterministic=True)"#,
    );
    for name in [
        "ANNEAL_REMOTE_VERIFY_KEY_FILE",
        "ANNEAL_REMOTE_SIGNING_KEY_FILE",
        "ANNEAL_REMOTE_TRUST_VALIDATION",
    ] {
        let mut cmd = anneal_cmd(workspace.path(), other.path());
        cmd.env("ANNEAL_REMOTE_CACHE", "http://127.0.0.1:1");
        if name.ends_with("_FILE") {
            cmd.env(name, &file);
        } else {
            cmd.env(name, "1");
        }
        let out = cmd.args(["build", "//:emit", "--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let text = format!("{out:?}");
        assert!(text.contains(name), "{text}");
        assert!(!text.contains("private-invalid-string"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn signed_remote_validation_requires_both_a_trusted_key_and_explicit_import() {
    let server = RemoteCacheServer::start("test-token");
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("signer");
    let wrong = tmp.path().join("other");
    fs::write(&key, format!("ci:{}", "a".repeat(64))).unwrap();
    fs::write(&wrong, format!("ci:{}", "b".repeat(64))).unwrap();
    let workspace = || {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "BUILD",
            br#"genrule(name="emit",outs=["o"],cmd="echo hello > o",deterministic=True)"#,
        );
        dir
    };
    let command = |dir: &tempfile::TempDir| {
        let mut cmd = anneal_cmd(dir.path(), tmp.path());
        cmd.env("ANNEAL_REMOTE_CACHE", &server.url)
            .env("ANNEAL_REMOTE_CACHE_TOKEN", &server.token)
            .args([
                "--store-dir",
                "local",
                "--exec-mode",
                "hermetic",
                "--remote-assurance",
                "validated",
                "--local-assurance",
                "validated",
            ]);
        cmd
    };
    let producer = workspace();
    let check = command(&producer)
        .args(["reproducibility", "check", "//:emit", "--json"])
        .output()
        .unwrap();
    assert!(check.status.success(), "{check:?}");
    let build = |cmd: &mut Command| {
        let output = cmd.args(["build", "//:emit", "--json"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let published = build(command(&producer).env("ANNEAL_REMOTE_SIGNING_KEY_FILE", &key));
    assert_eq!(published["remote"]["evidence_uploads"], 1, "{published}");
    for (file, import, expected) in [(&wrong, "1", 0), (&key, "0", 0), (&key, "1", 1)] {
        let consumer = workspace();
        let mut cmd = command(&consumer);
        cmd.env("ANNEAL_REMOTE_VERIFY_KEY_FILE", file)
            .env("ANNEAL_REMOTE_TRUST_VALIDATION", import)
            .arg("--remote-cache-read-only");
        let report = build(&mut cmd);
        assert_eq!(report["summary"]["remote_hits"], expected, "{report}");
        assert_eq!(
            report["remote"]["validations_imported"], expected,
            "{report}"
        );
        let local = build(command(&consumer).env_remove("ANNEAL_REMOTE_CACHE"));
        assert_eq!(local["summary"]["local_hits"], expected, "{local}");
    }
}
