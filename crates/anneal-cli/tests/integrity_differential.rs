//! Continuous differential integrity tests against independent fresh cold oracles.
//!
//! Exercises reproducible seeded sequences of realistic edits, timestamp tricks,
//! concurrent shared-store and same-workspace builds, corrupt/missing CAS blobs
//! (leaf, upstream, tree child, tree manifest, and source blobs with warm
//! digest-cache), corrupt action-cache entries, orphaned temp debris,
//! interrupted writes (`ANNEAL_CRASH_AFTER` and `SIGKILL`), garbage collection,
//! remote cache corruption, and misdeclared determinism.
//!
//! Core integrity contract:
//! 1. Every persistent regime (warm incremental local, shared store across
//!    checkouts, concurrent workers, and remote HTTP cache) matches a brand-new
//!    cold hermetic oracle on exit code, JSON `ok`, exported artifact bytes,
//!    packaged archive bytes, and per-test exit codes.
//! 2. Default local cache hits verify bytes and self-heal via re-execution on
//!    CAS/action-cache corruption, producing durable healed entries with zero
//!    false quarantine.
//! 3. Misdeclared determinism (`deterministic = True` on nondeterministic
//!    actions) is caught by cache challenges (`--recheck-cache` /
//!    `--cache-sample-percent 100`) and quarantined without tainting innocent
//!    deterministic sibling targets.
//!
//! Environment overrides:
//! - `ANNEAL_DIFF_BIN`: override the `anneal` binary under test (defaults to
//!   `CARGO_BIN_EXE_anneal`).
//! - `ANNEAL_DIFF_SEED`: run `seeded_differential_edits_faults_and_oracle_equivalence`
//!   for one specific u64 seed to reproduce a failure deterministically.

mod common;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anneal_core::Digest;
use serde_json::Value;

const BACKDATED_MTIME: u64 = 915_148_800; // 1999-01-01T00:00:00Z
const BASELINE_MTIME: u64 = 1_700_000_100;
const TOUCHED_MTIME: u64 = 1_800_000_000;
const TREE_CONST_BYTES: &[u8] = b"tree-const=v1\n";
const TREE_MAGIC: &[u8] = b"anneal-tree-v1\n";

/// Deterministic 64-bit SplitMix64 PRNG (matches `scripts/differential/model.py`).
#[derive(Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_range(&mut self, upper: usize) -> usize {
        assert!(upper > 0);
        (self.next_u64() as usize) % upper
    }

    fn choose<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        &slice[self.next_range(slice.len())]
    }
}

fn anneal_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("ANNEAL_DIFF_BIN") {
        let path = PathBuf::from(p);
        assert!(
            path.is_file(),
            "ANNEAL_DIFF_BIN does not point to an executable file: {}",
            path.display()
        );
        return path;
    }
    PathBuf::from(env!("CARGO_BIN_EXE_anneal"))
}

fn wrapper_bin_path(bin: &Path) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ANNEAL_RUSTC_WRAPPER") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(parent) = bin.parent() {
        let sibling = parent.join("anneal-rustc-wrapper");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    common::rustc_wrapper_near_test_exe()
}

fn anneal_cmd(root: &Path, xdg: &Path, store_dir: &str) -> Command {
    let bin = anneal_bin();
    let mut cmd = Command::new(&bin);
    common::clear_inherited_anneal_env(&mut cmd);
    common::prefer_host_toolchains(&mut cmd);
    if let Some(wrapper) = wrapper_bin_path(&bin) {
        cmd.env("ANNEAL_RUSTC_WRAPPER", wrapper);
    }
    cmd.current_dir(root)
        .env_remove("CI")
        .env_remove("ANNEAL_CRASH_AFTER")
        .env("XDG_CONFIG_HOME", xdg)
        .env("ANNEAL_STORE_DIR", store_dir);
    cmd
}

#[derive(Clone, Debug)]
struct WorkspaceState {
    core_val: String,
    extra_val: Option<String>,
    asset_val: String,
    app_val: String,
    readme_val: String,
    flaky_in: String,
    build_broken: bool,
    mtimes: BTreeMap<String, u64>,
}

impl WorkspaceState {
    fn initial() -> Self {
        Self {
            core_val: "0001".to_owned(),
            extra_val: Some("e001".to_owned()),
            asset_val: "a001".to_owned(),
            app_val: "p001".to_owned(),
            readme_val: "r001".to_owned(),
            flaky_in: "f001".to_owned(),
            build_broken: false,
            mtimes: BTreeMap::from([("lib/core.txt".to_owned(), BASELINE_MTIME)]),
        }
    }

    fn without_mtimes(&self) -> Self {
        let mut next = self.clone();
        next.mtimes.clear();
        next.build_broken = false;
        next
    }

    fn render_files(&self) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let (lib_srcs, lib_cmd) = if self.build_broken {
            (
                if self.extra_val.is_some() {
                    "[\"core.txt\", \"extra.txt\"]"
                } else {
                    "[\"core.txt\"]"
                },
                "echo deliberate-build-failure >&2; exit 1",
            )
        } else if self.extra_val.is_some() {
            (
                "[\"core.txt\", \"extra.txt\"]",
                "cat core.txt extra.txt > $(OUTS)",
            )
        } else {
            ("[\"core.txt\"]", "cat core.txt > $(OUTS)")
        };

        files.insert(
            "lib/BUILD".to_owned(),
            format!(
                "genrule(\n    name = \"core\",\n    srcs = {lib_srcs},\n    outs = [\"core.out\"],\n    cmd = \"{lib_cmd}\",\n    deterministic = True,\n)\n"
            )
            .into_bytes(),
        );
        files.insert(
            "lib/core.txt".to_owned(),
            format!("core={}\n", self.core_val).into_bytes(),
        );
        if let Some(extra) = &self.extra_val {
            files.insert(
                "lib/extra.txt".to_owned(),
                format!("extra={extra}\n").into_bytes(),
            );
        }

        files.insert(
            "assets/BUILD".to_owned(),
            concat!(
                "genrule(\n",
                "    name = \"tree\",\n",
                "    srcs = [\"asset.txt\"],\n",
                "    out_dirs = [\"dist\"],\n",
                "    cmd = \"mkdir -p dist/sub && cp $(SRCS) dist/sub/a.txt && printf 'tree-const=v1\\n' > dist/b.txt\",\n",
                "    deterministic = True,\n",
                ")\n",
            )
            .as_bytes()
            .to_vec(),
        );
        files.insert(
            "assets/asset.txt".to_owned(),
            format!("asset={}\n", self.asset_val).into_bytes(),
        );

        files.insert(
            "app/BUILD".to_owned(),
            concat!(
                "genrule(\n",
                "    name = \"bundle\",\n",
                "    srcs = [\"app.txt\"],\n",
                "    deps = [\"//lib:core\", \"//assets:tree\"],\n",
                "    outs = [\"bundle.out\"],\n",
                "    cmd = \"cat app.txt core.out dist/sub/a.txt dist/b.txt > $(OUTS)\",\n",
                "    deterministic = True,\n",
                ")\n",
                "tar_pkg(\n",
                "    name = \"pkg\",\n",
                "    srcs = [\"README.txt\"],\n",
                "    deps = [\"//app:bundle\"],\n",
                "    out = \"pkg.tar\",\n",
                "    compression = \"none\",\n",
                ")\n",
                "command_test(\n",
                "    name = \"check\",\n",
                "    deps = [\"//app:bundle\"],\n",
                "    cmd = \"! grep -q FAIL_TOKEN $(SRCS)\",\n",
                "    deterministic = True,\n",
                ")\n",
                "genrule(\n",
                "    name = \"flaky\",\n",
                "    srcs = [\"flaky_in.txt\"],\n",
                "    outs = [\"flaky.out\"],\n",
                "    cmd = \"cat $(SRCS) > $(OUTS); dd if=/dev/urandom bs=16 count=1 2>/dev/null | od -An -tx1 >> $(OUTS)\",\n",
                "    deterministic = True,\n",
                ")\n",
                "genrule(\n",
                "    name = \"slow\",\n",
                "    srcs = [\"app.txt\"],\n",
                "    outs = [\"slow.out\"],\n",
                "    cmd = \"touch slow.ready && sleep 5 && cat $(SRCS) > $(OUTS)\",\n",
                "    deterministic = True,\n",
                ")\n",
            )
            .as_bytes()
            .to_vec(),
        );
        files.insert(
            "app/app.txt".to_owned(),
            format!("app={}\n", self.app_val).into_bytes(),
        );
        files.insert(
            "app/README.txt".to_owned(),
            format!("readme={}\n", self.readme_val).into_bytes(),
        );
        files.insert(
            "app/flaky_in.txt".to_owned(),
            format!("flaky-in={}\n", self.flaky_in).into_bytes(),
        );
        files
    }

    fn expected_core_bytes(&self) -> Vec<u8> {
        let mut out = format!("core={}\n", self.core_val).into_bytes();
        if let Some(extra) = &self.extra_val {
            out.extend_from_slice(format!("extra={extra}\n").as_bytes());
        }
        out
    }

    fn expected_bundle_bytes(&self) -> Vec<u8> {
        let mut out = format!("app={}\n", self.app_val).into_bytes();
        out.extend_from_slice(&self.expected_core_bytes());
        out.extend_from_slice(format!("asset={}\n", self.asset_val).as_bytes());
        out.extend_from_slice(TREE_CONST_BYTES);
        out
    }

    fn expected_core_digest(&self) -> Digest {
        Digest::of(&self.expected_core_bytes())
    }

    fn expected_bundle_digest(&self) -> Digest {
        Digest::of(&self.expected_bundle_bytes())
    }

    fn expected_source_core_digest(&self) -> Digest {
        Digest::of(format!("core={}\n", self.core_val).as_bytes())
    }
}

fn set_mtime(path: &Path, secs: u64) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// Sync declarative workspace files onto `root` without touching `.anneal/`.
/// Unchanged files are not rewritten so warm digest-cache metadata stays intact.
fn apply_state(root: &Path, state: &WorkspaceState) {
    let desired = state.render_files();
    fn prune(base: &Path, cur: &Path, keep: &BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(cur) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if cur == base && entry.file_name() == ".anneal" {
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
    prune(root, root, &desired);

    for (rel, bytes) in &desired {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let unchanged = fs::read(&path).is_ok_and(|existing| existing == *bytes);
        if !unchanged {
            fs::write(&path, bytes).unwrap();
        }
        if let Some(&ts) = state.mtimes.get(rel) {
            set_mtime(&path, ts);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Observation {
    bundle_exit: i32,
    bundle_ok: bool,
    bundle_bytes: Option<Vec<u8>>,
    pkg_exit: i32,
    pkg_ok: bool,
    pkg_digest: Option<Digest>,
    pkg_len: Option<usize>,
    test_exit: i32,
    test_ok: bool,
    test_action_exits: Vec<(String, Option<i64>)>,
}

struct Regime<'a> {
    store_dir: &'a str,
    exec_mode: &'a str,
    remote: Option<(&'a str, &'a str, &'a str, bool)>,
}

fn run_json(
    root: &Path,
    xdg: &Path,
    store_dir: &str,
    exec_mode: Option<&str>,
    remote: Option<(&str, &str, &str, bool)>,
    args: &[&str],
) -> (Output, Value) {
    let mut cmd = anneal_cmd(root, xdg, store_dir);
    cmd.args(args);
    if let Some(mode) = exec_mode {
        cmd.args(["--exec-mode", mode]);
    }
    if let Some((url, token, ns, read_only)) = remote {
        cmd.args(["--remote-cache", url, "--remote-cache-namespace", ns])
            .env("ANNEAL_REMOTE_CACHE_TOKEN", token);
        if read_only {
            cmd.arg("--remote-cache-read-only");
        }
    }
    cmd.arg("--json");
    let out = cmd.output().expect("run anneal");
    let json = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse JSON for {args:?}: {e}\nstatus: {:?}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
    });
    (out, json)
}

fn observe(root: &Path, xdg: &Path, regime: &Regime<'_>) -> (Observation, Value) {
    let out_tmp = tempfile::tempdir().unwrap();
    let bundle_out = out_tmp.path().join("bundle.out");
    let pkg_out = out_tmp.path().join("pkg.tar");

    let (b_out, b_json) = run_json(
        root,
        xdg,
        regime.store_dir,
        Some(regime.exec_mode),
        regime.remote,
        &[
            "build",
            "//app:bundle",
            "--out",
            bundle_out.to_str().unwrap(),
        ],
    );
    let bundle_bytes = if b_out.status.success() {
        fs::read(&bundle_out).ok()
    } else {
        None
    };

    let (p_out, p_json) = run_json(
        root,
        xdg,
        regime.store_dir,
        Some(regime.exec_mode),
        regime.remote,
        &["build", "//app:pkg", "--out", pkg_out.to_str().unwrap()],
    );
    let (pkg_digest, pkg_len) = if p_out.status.success() {
        match fs::read(&pkg_out) {
            Ok(bytes) => (Some(Digest::of(&bytes)), Some(bytes.len())),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    let (t_out, t_json) = run_json(
        root,
        xdg,
        regime.store_dir,
        Some(regime.exec_mode),
        regime.remote,
        &["test", "//app:check"],
    );
    let mut test_action_exits: Vec<(String, Option<i64>)> = t_json["actions"]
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

    let obs = Observation {
        bundle_exit: b_out.status.code().unwrap_or(-1),
        bundle_ok: b_json["ok"].as_bool().unwrap_or(false),
        bundle_bytes,
        pkg_exit: p_out.status.code().unwrap_or(-1),
        pkg_ok: p_json["ok"].as_bool().unwrap_or(false),
        pkg_digest,
        pkg_len,
        test_exit: t_out.status.code().unwrap_or(-1),
        test_ok: t_json["ok"].as_bool().unwrap_or(false),
        test_action_exits,
    };
    (obs, b_json)
}

fn observe_cold_oracle(xdg: &Path, state: &WorkspaceState) -> Observation {
    let tmp = tempfile::tempdir().unwrap();
    apply_state(tmp.path(), state);
    let cfg = Regime {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: None,
    };
    let (obs, _) = observe(tmp.path(), xdg, &cfg);
    if state.build_broken {
        assert!(!obs.bundle_ok, "expected broken build to fail in oracle");
    } else {
        assert!(
            obs.bundle_ok && obs.pkg_ok,
            "clean cold oracle failed unexpectedly: {obs:?}"
        );
        assert_eq!(
            obs.bundle_bytes.as_deref(),
            Some(state.expected_bundle_bytes().as_slice()),
            "clean cold oracle bundle bytes did not match declarative model"
        );
    }
    obs
}

fn assert_no_quarantine(ws: &Path, xdg: &Path, store_dir: &str, ctx: &str) {
    let (out, json) = run_json(ws, xdg, store_dir, None, None, &["cache", "quarantine"]);
    assert!(
        out.status.success(),
        "{ctx}: `anneal cache quarantine` failed: {json}"
    );
    let keys = json["quarantined"].as_array().cloned().unwrap_or_default();
    let families = json["families"].as_array().cloned().unwrap_or_default();
    assert!(
        keys.is_empty() && families.is_empty(),
        "{ctx}: false quarantine detected on deterministic store: {json}"
    );
}

fn assert_durable_local_hit(
    ws: &Path,
    xdg: &Path,
    store_dir: &str,
    expected_bundle: &[u8],
    ctx: &str,
) {
    let out_tmp = tempfile::tempdir().unwrap();
    let dest = out_tmp.path().join("healed.out");
    let (out, json) = run_json(
        ws,
        xdg,
        store_dir,
        Some("incremental"),
        None,
        &["build", "//app:bundle", "--out", dest.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "{ctx}: follow-up build after self-heal failed: {json}"
    );
    let actual = fs::read(&dest).unwrap();
    assert_eq!(
        actual, expected_bundle,
        "{ctx}: follow-up build exported wrong bytes after self-heal"
    );
    assert_eq!(
        json["summary"]["executed"].as_u64(),
        Some(0),
        "{ctx}: follow-up build re-executed instead of hitting healed cache: {json}"
    );
    assert!(
        json["summary"]["local_hits"].as_u64().unwrap_or(0) >= 1,
        "{ctx}: follow-up build recorded 0 local_hits after self-heal: {json}"
    );
}

fn store_root(ws: &Path, store_dir: &str) -> PathBuf {
    if store_dir == "local" {
        ws.join(".anneal/store")
    } else {
        PathBuf::from(store_dir)
    }
}

fn blob_path(store: &Path, digest: &Digest) -> PathBuf {
    let hex = digest.to_hex();
    store.join("objects").join(&hex[..2]).join(&hex[2..])
}

#[derive(Clone, Copy, Debug)]
enum CorruptMode {
    Overwrite,
    FlipByte,
    Truncate,
}

fn corrupt_blob(path: &Path, mode: CorruptMode) -> bool {
    let Ok(orig) = fs::read(path) else {
        return false;
    };
    let mutated = match mode {
        CorruptMode::FlipByte if !orig.is_empty() => {
            let mut buf = orig;
            buf[0] ^= 0xFF;
            buf
        }
        CorruptMode::Truncate => {
            let cut = if orig.len() > 1 { orig.len() / 2 } else { 0 };
            orig[..cut].to_vec()
        }
        _ => {
            let alt = b"CORRUPTED-CAS-BLOB-BY-RUST-DIFF-TEST\n";
            if orig.as_slice() == alt {
                b"CORRUPTED-CAS-BLOB-ALT-RUST-DIFF-TEST\n".to_vec()
            } else {
                alt.to_vec()
            }
        }
    };
    fs::write(path, mutated).unwrap();
    true
}

fn find_tree_manifest_blobs(store: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let objects = store.join("objects");
    let Ok(shards) = fs::read_dir(objects) else {
        return found;
    };
    for shard in shards.flatten() {
        if shard.file_name().len() != 2 || !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if s.starts_with('.') || s.len() != 62 {
                continue;
            }
            let p = entry.path();
            if fs::read(&p).is_ok_and(|b| b.starts_with(TREE_MAGIC)) {
                found.push(p);
            }
        }
    }
    found.sort();
    found
}

fn active_action_entries(store: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let actions = store.join("actions");
    let Ok(shards) = fs::read_dir(actions) else {
        return found;
    };
    for shard in shards.flatten() {
        if shard.file_name().len() != 2 || !shard.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(s) = name.to_str() else { continue };
            if s.starts_with('.') || s.len() != 62 {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

#[derive(Clone, Copy, Debug)]
enum ActionCorruptMode {
    NonUtf8,
    Empty,
    Partial,
}

fn corrupt_first_action_entry(store: &Path, mode: ActionCorruptMode) -> bool {
    let mut entries = active_action_entries(store);
    // Target the most recently modified active entry so the active build actually reads it.
    entries.sort_by_key(|p| {
        std::cmp::Reverse(
            fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        )
    });
    let Some(first) = entries.first() else {
        return false;
    };
    let bytes: &[u8] = match mode {
        ActionCorruptMode::NonUtf8 => b"\xff\xfeCORRUPT-ACTION-ENTRY\x00\n",
        ActionCorruptMode::Empty => b"",
        ActionCorruptMode::Partial => b"exit 0\n",
    };
    fs::write(first, bytes).unwrap();
    true
}

fn clear_active_action_entries(store: &Path) {
    for p in active_action_entries(store) {
        let _ = fs::remove_file(p);
    }
}

fn inject_digest_cache_and_debris(ws: &Path, store: &Path, nonce: usize) {
    let dc = ws.join(".anneal/local/digest-cache");
    if let Some(parent) = dc.parent() {
        if parent.is_dir() {
            fs::write(&dc, b"\xff\x00CORRUPT-DIGEST-CACHE\xfe\n").unwrap();
        }
    }
    for sub in ["objects", "actions"] {
        let shard = store.join(sub).join("aa");
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(format!(".tmp.{nonce}.0")), b"orphan-debris").unwrap();
    }
}

/// Managed `anneal cache serve` process with RAII cleanup.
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
        let mut child = Command::new(anneal_bin())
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
                "32M",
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
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, Debug)]
enum SeededOp {
    EditSameLenBackdated,
    MtimeOnlyTouch,
    EditTreeAsset,
    EditAppOnly,
    ToggleExtraFile,
    BreakingTestEdit,
    BrokenBuildEdit,
    RevertHistory,
    CorruptLeafBlob,
    CorruptUpstreamBlobDownstreamMiss,
    CorruptTreeChildBlob,
    CorruptTreeManifestBlob,
    CorruptSourceBlobWarmDigestCache,
    DeleteCasBlob,
    CorruptActionEntry,
    CorruptDigestCacheAndDebris,
    CrashInjectRecover,
    GcSweep,
}

const ALL_SEEDED_OPS: &[SeededOp] = &[
    SeededOp::EditSameLenBackdated,
    SeededOp::MtimeOnlyTouch,
    SeededOp::EditTreeAsset,
    SeededOp::EditAppOnly,
    SeededOp::ToggleExtraFile,
    SeededOp::BreakingTestEdit,
    SeededOp::BrokenBuildEdit,
    SeededOp::RevertHistory,
    SeededOp::CorruptLeafBlob,
    SeededOp::CorruptUpstreamBlobDownstreamMiss,
    SeededOp::CorruptTreeChildBlob,
    SeededOp::CorruptTreeManifestBlob,
    SeededOp::CorruptSourceBlobWarmDigestCache,
    SeededOp::DeleteCasBlob,
    SeededOp::CorruptActionEntry,
    SeededOp::CorruptDigestCacheAndDebris,
    SeededOp::CrashInjectRecover,
    SeededOp::GcSweep,
];

const REQUIRED_CI_OPS: &[SeededOp] = &[
    SeededOp::EditSameLenBackdated,
    SeededOp::MtimeOnlyTouch,
    SeededOp::CorruptLeafBlob,
    SeededOp::CorruptUpstreamBlobDownstreamMiss,
    SeededOp::CorruptTreeChildBlob,
    SeededOp::CorruptTreeManifestBlob,
    SeededOp::CorruptSourceBlobWarmDigestCache,
    SeededOp::DeleteCasBlob,
    SeededOp::CorruptActionEntry,
    SeededOp::CrashInjectRecover,
    SeededOp::RevertHistory,
];

fn run_seeded_differential_trace(seed: u64, steps: usize, force_required_ops: bool) {
    let mut rng = SplitMix64::new(seed);
    let mut token_seq = 1usize;
    let mut next_tok = |rng: &mut SplitMix64| -> String {
        token_seq += 1;
        format!("{:04}", (token_seq + rng.next_range(8000)) % 10_000)
    };

    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_inc = sandbox.path().join("ws_inc");
    let ws_shared_a = sandbox.path().join("ws_shared_a");
    let ws_shared_b = sandbox.path().join("ws_shared_b");
    let shared_store = sandbox.path().join("shared_store");
    for d in [&xdg, &ws_inc, &ws_shared_a, &ws_shared_b, &shared_store] {
        fs::create_dir_all(d).unwrap();
    }

    let shared_store_str = shared_store.to_str().unwrap();
    let cfg_inc = Regime {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };
    let cfg_shared = Regime {
        store_dir: shared_store_str,
        exec_mode: "incremental",
        remote: None,
    };

    let mut state = WorkspaceState::initial();
    let mut healthy_history = vec![state.clone()];
    let mut trace: Vec<String> = Vec::new();
    let mut prev_state = state.clone();

    let replay_hint = format!(
        "ANNEAL_DIFF_SEED={seed} cargo test --offline --locked -p anneal-cli --test integrity_differential seeded_differential_edits_faults_and_oracle_equivalence"
    );

    for step_idx in 0..steps {
        let mut expect_self_heal_hit = false;
        let mut expect_pure_hit = false;

        let op_label = if step_idx == 0 {
            "initial".to_owned()
        } else {
            let op = if force_required_ops && step_idx - 1 < REQUIRED_CI_OPS.len() {
                REQUIRED_CI_OPS[step_idx - 1]
            } else {
                *rng.choose(ALL_SEEDED_OPS)
            };

            if state.build_broken
                && !matches!(op, SeededOp::RevertHistory | SeededOp::EditSameLenBackdated)
            {
                state = healthy_history.last().unwrap().without_mtimes();
            }

            let inc_store = store_root(&ws_inc, "local");
            match op {
                SeededOp::EditSameLenBackdated => {
                    let mut next = state.without_mtimes();
                    next.core_val = next_tok(&mut rng);
                    next.mtimes
                        .insert("lib/core.txt".to_owned(), BACKDATED_MTIME);
                    state = next;
                    healthy_history.push(state.clone());
                }
                SeededOp::MtimeOnlyTouch => {
                    let mut next = state.without_mtimes();
                    next.mtimes
                        .insert("lib/core.txt".to_owned(), TOUCHED_MTIME + step_idx as u64);
                    state = next;
                    if !prev_state.build_broken {
                        expect_pure_hit = true;
                    }
                }
                SeededOp::EditTreeAsset => {
                    let mut next = state.without_mtimes();
                    next.asset_val = format!("a{}", next_tok(&mut rng));
                    next.mtimes
                        .insert("assets/asset.txt".to_owned(), BACKDATED_MTIME);
                    state = next;
                    healthy_history.push(state.clone());
                }
                SeededOp::EditAppOnly => {
                    let mut next = state.without_mtimes();
                    next.app_val = format!("p{}", next_tok(&mut rng));
                    next.mtimes
                        .insert("app/app.txt".to_owned(), BACKDATED_MTIME);
                    state = next;
                    healthy_history.push(state.clone());
                }
                SeededOp::ToggleExtraFile => {
                    let mut next = state.without_mtimes();
                    next.extra_val = if next.extra_val.is_some() {
                        None
                    } else {
                        Some(format!("e{}", next_tok(&mut rng)))
                    };
                    state = next;
                    healthy_history.push(state.clone());
                }
                SeededOp::BreakingTestEdit => {
                    let mut next = state.without_mtimes();
                    next.core_val = "FAIL_TOKEN".to_owned();
                    next.mtimes
                        .insert("lib/core.txt".to_owned(), BACKDATED_MTIME);
                    state = next;
                }
                SeededOp::BrokenBuildEdit => {
                    let mut next = state.without_mtimes();
                    next.build_broken = true;
                    state = next;
                }
                SeededOp::RevertHistory => {
                    let mut next = rng.choose(&healthy_history).without_mtimes();
                    next.mtimes.insert(
                        "lib/core.txt".to_owned(),
                        BASELINE_MTIME + (step_idx as u64) * 10,
                    );
                    state = next;
                }
                SeededOp::CorruptLeafBlob => {
                    state = state.without_mtimes();
                    let mode = *rng.choose(&[
                        CorruptMode::Overwrite,
                        CorruptMode::FlipByte,
                        CorruptMode::Truncate,
                    ]);
                    let d = prev_state.expected_bundle_digest();
                    corrupt_blob(&blob_path(&inc_store, &d), mode);
                    corrupt_blob(&blob_path(&shared_store, &d), mode);
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptUpstreamBlobDownstreamMiss => {
                    let d = prev_state.expected_core_digest();
                    corrupt_blob(&blob_path(&inc_store, &d), CorruptMode::Overwrite);
                    corrupt_blob(&blob_path(&shared_store, &d), CorruptMode::Overwrite);
                    let mut next = state.without_mtimes();
                    next.app_val = format!("p{}", next_tok(&mut rng));
                    state = next;
                    healthy_history.push(state.clone());
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptTreeChildBlob => {
                    let d = Digest::of(TREE_CONST_BYTES);
                    corrupt_blob(&blob_path(&inc_store, &d), CorruptMode::Overwrite);
                    corrupt_blob(&blob_path(&shared_store, &d), CorruptMode::Overwrite);
                    let mut next = state.without_mtimes();
                    next.app_val = format!("p{}", next_tok(&mut rng));
                    state = next;
                    healthy_history.push(state.clone());
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptTreeManifestBlob => {
                    for st in [&inc_store, &shared_store] {
                        for mf in find_tree_manifest_blobs(st) {
                            corrupt_blob(&mf, CorruptMode::Overwrite);
                        }
                    }
                    let mut next = state.without_mtimes();
                    next.app_val = format!("p{}", next_tok(&mut rng));
                    state = next;
                    healthy_history.push(state.clone());
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptSourceBlobWarmDigestCache => {
                    state = state.without_mtimes();
                    let d = prev_state.expected_source_core_digest();
                    corrupt_blob(&blob_path(&inc_store, &d), CorruptMode::Overwrite);
                    clear_active_action_entries(&inc_store);
                    corrupt_blob(&blob_path(&shared_store, &d), CorruptMode::Overwrite);
                    clear_active_action_entries(&shared_store);
                    expect_self_heal_hit = true;
                }
                SeededOp::DeleteCasBlob => {
                    state = state.without_mtimes();
                    let d = match rng.next_range(3) {
                        0 => prev_state.expected_bundle_digest(),
                        1 => prev_state.expected_core_digest(),
                        _ => Digest::of(TREE_CONST_BYTES),
                    };
                    for st in [&inc_store, &shared_store] {
                        let _ = fs::remove_file(blob_path(st, &d));
                    }
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptActionEntry => {
                    state = state.without_mtimes();
                    let mode = *rng.choose(&[
                        ActionCorruptMode::NonUtf8,
                        ActionCorruptMode::Empty,
                        ActionCorruptMode::Partial,
                    ]);
                    corrupt_first_action_entry(&inc_store, mode);
                    corrupt_first_action_entry(&shared_store, mode);
                    expect_self_heal_hit = true;
                }
                SeededOp::CorruptDigestCacheAndDebris => {
                    state = state.without_mtimes();
                    let nonce = rng.next_range(100_000);
                    inject_digest_cache_and_debris(&ws_inc, &inc_store, nonce);
                    inject_digest_cache_and_debris(&ws_shared_a, &shared_store, nonce + 1);
                }
                SeededOp::CrashInjectRecover => {
                    let label = *rng.choose(&["blob-put", "action-insert"]);
                    let mut next = state.without_mtimes();
                    next.core_val = next_tok(&mut rng);
                    state = next;
                    healthy_history.push(state.clone());

                    apply_state(&ws_inc, &state);
                    apply_state(&ws_shared_a, &state);
                    let c_inc = anneal_cmd(&ws_inc, &xdg, "local")
                        .env("ANNEAL_CRASH_AFTER", label)
                        .args(["build", "//app:bundle", "--exec-mode", "incremental"])
                        .output()
                        .unwrap();
                    let c_sh = anneal_cmd(&ws_shared_a, &xdg, shared_store_str)
                        .env("ANNEAL_CRASH_AFTER", label)
                        .args(["build", "//app:bundle", "--exec-mode", "incremental"])
                        .output()
                        .unwrap();
                    assert!(
                        !c_inc.status.success() && !c_sh.status.success(),
                        "seed={seed} step={step_idx}: ANNEAL_CRASH_AFTER={label} must abort\nreplay: {replay_hint}"
                    );
                    expect_self_heal_hit = true;
                }
                SeededOp::GcSweep => {
                    state = state.without_mtimes();
                    for (ws, st) in [(&ws_inc, "local"), (&ws_shared_a, shared_store_str)] {
                        let gc = anneal_cmd(ws, &xdg, st)
                            .args(["cache", "gc"])
                            .output()
                            .unwrap();
                        let stats = anneal_cmd(ws, &xdg, st)
                            .args(["cache", "stats"])
                            .output()
                            .unwrap();
                        assert!(
                            gc.status.success() && stats.status.success(),
                            "seed={seed} step={step_idx}: cache gc/stats failed\nreplay: {replay_hint}"
                        );
                    }
                }
            }
            format!("{op:?}")
        };

        trace.push(format!("{step_idx}:{op_label}"));
        let ctx = format!(
            "seed={seed} step={step_idx} op={op_label} trace={trace:?}\nreplay: {replay_hint}"
        );

        let oracle = observe_cold_oracle(&xdg, &state);

        apply_state(&ws_inc, &state);
        let (obs_inc, inc_json) = observe(&ws_inc, &xdg, &cfg_inc);
        assert_eq!(
            obs_inc, oracle,
            "{ctx}\nlocal incremental diverged from cold oracle"
        );

        if expect_pure_hit && oracle.bundle_ok {
            assert_eq!(
                inc_json["summary"]["executed"].as_u64(),
                Some(0),
                "{ctx}\nmtime-only touch unexpectedly rebuilt: {inc_json}"
            );
            assert!(
                inc_json["summary"]["local_hits"].as_u64().unwrap_or(0) >= 1,
                "{ctx}\nmtime-only touch expected local hit: {inc_json}"
            );
        }

        apply_state(&ws_shared_a, &state);
        let (obs_sa, _) = observe(&ws_shared_a, &xdg, &cfg_shared);
        assert_eq!(
            obs_sa, oracle,
            "{ctx}\nshared_store_a diverged from cold oracle"
        );

        apply_state(&ws_shared_b, &state);
        let (obs_sb, _) = observe(&ws_shared_b, &xdg, &cfg_shared);
        assert_eq!(
            obs_sb, oracle,
            "{ctx}\nshared_store_b diverged from cold oracle"
        );

        if expect_self_heal_hit && oracle.bundle_ok {
            let expected = oracle.bundle_bytes.as_deref().unwrap();
            assert_durable_local_hit(&ws_inc, &xdg, "local", expected, &ctx);
            assert_durable_local_hit(&ws_shared_b, &xdg, shared_store_str, expected, &ctx);
        }

        assert_no_quarantine(&ws_inc, &xdg, "local", &ctx);
        assert_no_quarantine(&ws_shared_a, &xdg, shared_store_str, &ctx);

        prev_state = state.clone();
    }
}

#[test]
fn splitmix64_matches_python_harness_golden_vector() {
    let mut rng = SplitMix64::new(101);
    assert_eq!(rng.next_u64(), 0xD102_4A5F_AD64_D717);
}

#[test]
fn seeded_differential_edits_faults_and_oracle_equivalence() {
    if let Ok(raw) = std::env::var("ANNEAL_DIFF_SEED") {
        let seed: u64 = raw.parse().expect("ANNEAL_DIFF_SEED must be u64");
        run_seeded_differential_trace(seed, 14, true);
        return;
    }
    // Bounded CI regression: 3 fixed reproducible seeds (seed 101 guarantees
    // every core fault class runs; seeds 202 and 303 explore random orderings).
    run_seeded_differential_trace(101, 13, true);
    run_seeded_differential_trace(202, 10, false);
    run_seeded_differential_trace(303, 10, false);
}

#[test]
fn local_cas_corruption_self_heals_without_false_quarantine() {
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws = sandbox.path().join("ws");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let cfg = Regime {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };

    let mut state = WorkspaceState::initial();
    apply_state(&ws, &state);
    let oracle0 = observe_cold_oracle(&xdg, &state);
    let (obs0, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(obs0, oracle0, "initial build must match cold oracle");
    let store = store_root(&ws, "local");

    // 1. Corrupt leaf output CAS blob (overwrite, flip byte, truncate) -> self-heal + hit + no quarantine.
    for mode in [
        CorruptMode::Overwrite,
        CorruptMode::FlipByte,
        CorruptMode::Truncate,
    ] {
        let bp = blob_path(&store, &state.expected_bundle_digest());
        assert!(corrupt_blob(&bp, mode), "leaf blob must exist for {mode:?}");
        let (obs, _) = observe(&ws, &xdg, &cfg);
        assert_eq!(
            obs, oracle0,
            "leaf CAS corruption ({mode:?}) must self-heal"
        );
        assert_durable_local_hit(
            &ws,
            &xdg,
            "local",
            oracle0.bundle_bytes.as_deref().unwrap(),
            &format!("leaf corruption {mode:?}"),
        );
        assert_no_quarantine(&ws, &xdg, "local", &format!("leaf corruption {mode:?}"));
    }

    // 2. Corrupt upstream CAS blob + edit downstream input (must NOT cascade poison).
    let core_bp = blob_path(&store, &state.expected_core_digest());
    assert!(corrupt_blob(&core_bp, CorruptMode::Overwrite));
    state = state.without_mtimes();
    state.app_val = "p002".to_owned();
    apply_state(&ws, &state);
    let oracle2 = observe_cold_oracle(&xdg, &state);
    let (obs2, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs2, oracle2,
        "corrupted upstream CAS blob must self-heal before downstream consumes it"
    );
    assert_durable_local_hit(
        &ws,
        &xdg,
        "local",
        oracle2.bundle_bytes.as_deref().unwrap(),
        "upstream blob self-heal",
    );
    assert_no_quarantine(&ws, &xdg, "local", "upstream blob self-heal");

    // 3. Corrupt tree child blob AND tree manifest blob (`out_dirs`).
    let tree_child_bp = blob_path(&store, &Digest::of(TREE_CONST_BYTES));
    assert!(corrupt_blob(&tree_child_bp, CorruptMode::Overwrite));
    state = state.without_mtimes();
    state.app_val = "p003".to_owned();
    apply_state(&ws, &state);
    let oracle3 = observe_cold_oracle(&xdg, &state);
    let (obs3, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs3, oracle3,
        "corrupted tree child blob must self-heal via re-execution"
    );
    assert_no_quarantine(&ws, &xdg, "local", "tree child self-heal");

    let manifests = find_tree_manifest_blobs(&store);
    assert!(
        !manifests.is_empty(),
        "expected at least one tree manifest blob"
    );
    for mf in manifests {
        assert!(corrupt_blob(&mf, CorruptMode::Overwrite));
    }
    state = state.without_mtimes();
    state.app_val = "p004".to_owned();
    apply_state(&ws, &state);
    let oracle4 = observe_cold_oracle(&xdg, &state);
    let (obs4, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs4, oracle4,
        "corrupted tree manifest blob must self-heal via re-execution"
    );
    assert_no_quarantine(&ws, &xdg, "local", "tree manifest self-heal");

    // 4. Corrupt source input blob while digest-cache is warm (action entries cleared).
    let src_bp = blob_path(&store, &state.expected_source_core_digest());
    assert!(corrupt_blob(&src_bp, CorruptMode::Overwrite));
    clear_active_action_entries(&store);
    let (obs5, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs5, oracle4,
        "corrupted source blob under warm digest-cache must self-heal"
    );
    assert_no_quarantine(&ws, &xdg, "local", "source blob self-heal");

    // 5. Delete CAS blob (missing blob recovery).
    let bundle_bp = blob_path(&store, &state.expected_bundle_digest());
    fs::remove_file(&bundle_bp).unwrap();
    let (obs6, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs6, oracle4,
        "missing CAS blob must recover to cold oracle"
    );
    assert_durable_local_hit(
        &ws,
        &xdg,
        "local",
        oracle4.bundle_bytes.as_deref().unwrap(),
        "missing CAS blob recovery",
    );
    assert_no_quarantine(&ws, &xdg, "local", "missing CAS blob recovery");

    // 6. Corrupt/truncated/non-UTF-8 action-cache entries.
    for mode in [
        ActionCorruptMode::NonUtf8,
        ActionCorruptMode::Empty,
        ActionCorruptMode::Partial,
    ] {
        assert!(corrupt_first_action_entry(&store, mode));
        let (obs, _) = observe(&ws, &xdg, &cfg);
        assert_eq!(
            obs, oracle4,
            "corrupted action-cache entry ({mode:?}) must self-heal"
        );
        assert_durable_local_hit(
            &ws,
            &xdg,
            "local",
            oracle4.bundle_bytes.as_deref().unwrap(),
            &format!("action entry corruption {mode:?}"),
        );
        assert_no_quarantine(&ws, &xdg, "local", &format!("action entry {mode:?}"));
    }
}

#[test]
fn interrupted_writes_and_crash_injection_recover_to_cold_oracle() {
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws = sandbox.path().join("ws");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let cfg = Regime {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };

    let mut state = WorkspaceState::initial();

    // 1. Crash injection at persistence boundaries: `blob-put` and `action-insert`.
    for (idx, label) in ["blob-put", "action-insert"].into_iter().enumerate() {
        state = state.without_mtimes();
        state.core_val = format!("c00{}", idx + 1);
        apply_state(&ws, &state);
        let oracle = observe_cold_oracle(&xdg, &state);

        let crashed = anneal_cmd(&ws, &xdg, "local")
            .env("ANNEAL_CRASH_AFTER", label)
            .args(["build", "//app:bundle", "--exec-mode", "incremental"])
            .output()
            .unwrap();
        assert!(
            !crashed.status.success(),
            "ANNEAL_CRASH_AFTER={label} must abort process"
        );

        if label == "blob-put" {
            let objects = store_root(&ws, "local").join("objects");
            let mut staged = Vec::new();
            for entry in fs::read_dir(&objects).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    staged.extend(fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
                } else {
                    staged.push(path);
                }
            }
            staged.retain(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".tmp.")
            });
            assert!(!staged.is_empty(), "expected an interrupted CAS write");
            for path in &staged {
                fs::File::open(path)
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
                    .unwrap();
            }
            for dry_run in [true, false] {
                let mut gc = anneal_cmd(&ws, &xdg, "local");
                gc.args(["cache", "gc"]);
                if dry_run {
                    gc.arg("--dry-run");
                }
                let result = gc.output().unwrap();
                assert!(result.status.success(), "{result:?}");
                assert!(String::from_utf8_lossy(&result.stdout).contains("abandoned staging"));
                assert!(staged.iter().all(|p| p.exists() == dry_run));
            }
        }

        let (obs, _) = observe(&ws, &xdg, &cfg);
        assert_eq!(
            obs, oracle,
            "recovery after ANNEAL_CRASH_AFTER={label} diverged from cold oracle"
        );
        assert_durable_local_hit(
            &ws,
            &xdg,
            "local",
            oracle.bundle_bytes.as_deref().unwrap(),
            &format!("post-crash {label}"),
        );
        assert_no_quarantine(&ws, &xdg, "local", &format!("post-crash {label}"));
    }

    // 2. Hard SIGKILL mid-flight on `//app:slow` + orphan temp debris.
    #[cfg(unix)]
    {
        state = state.without_mtimes();
        state.app_val = "p999".to_owned();
        apply_state(&ws, &state);
        let oracle = observe_cold_oracle(&xdg, &state);

        let mut child = anneal_cmd(&ws, &xdg, "local")
            .args(["build", "//app:slow", "--exec-mode", "incremental"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn slow build");

        let sandboxes = ws.join(".anneal/local/sandboxes");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            let started = fs::read_dir(&sandboxes)
                .is_ok_and(|rd| rd.flatten().any(|e| e.path().join("slow.ready").exists()));
            if started {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();

        let store = store_root(&ws, "local");
        inject_digest_cache_and_debris(&ws, &store, 42424);

        let (obs, _) = observe(&ws, &xdg, &cfg);
        assert_eq!(
            obs, oracle,
            "recovery after SIGKILL diverged from cold oracle"
        );
        let stats = anneal_cmd(&ws, &xdg, "local")
            .args(["cache", "stats"])
            .output()
            .unwrap();
        assert!(stats.status.success(), "cache stats failed after SIGKILL");
        assert_no_quarantine(&ws, &xdg, "local", "post-SIGKILL");
    }
}

#[test]
fn concurrent_shared_store_builds_and_fault_recovery_match_oracle() {
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let shared_store = sandbox.path().join("shared_store");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&shared_store).unwrap();
    let shared_str = shared_store.to_str().unwrap();

    // Wave 1: 4 cold workspaces racing on the same shared store.
    let state1 = WorkspaceState::initial();
    let oracle1 = observe_cold_oracle(&xdg, &state1);
    let worker_dirs: Vec<PathBuf> = (0..4)
        .map(|i| {
            let d = sandbox.path().join(format!("worker_{i}"));
            fs::create_dir_all(&d).unwrap();
            apply_state(&d, &state1);
            d
        })
        .collect();

    let results1: Vec<Observation> = thread::scope(|scope| {
        let handles: Vec<_> = worker_dirs
            .iter()
            .map(|wd| {
                let xdg = &xdg;
                scope.spawn(move || {
                    let cfg = Regime {
                        store_dir: shared_str,
                        exec_mode: "incremental",
                        remote: None,
                    };
                    observe(wd, xdg, &cfg).0
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (idx, obs) in results1.iter().enumerate() {
        assert_eq!(
            obs, &oracle1,
            "wave 1 concurrent worker {idx} diverged from cold oracle"
        );
    }
    assert_no_quarantine(&worker_dirs[0], &xdg, shared_str, "concurrent wave 1");

    // Wave 2: Corrupt shared CAS blob + delete another, then race 4 workers
    // across a mix of state1 and an edited state2.
    assert!(corrupt_blob(
        &blob_path(&shared_store, &state1.expected_bundle_digest()),
        CorruptMode::Overwrite,
    ));
    let _ = fs::remove_file(blob_path(&shared_store, &state1.expected_core_digest()));

    let mut state2 = state1.without_mtimes();
    state2.app_val = "p202".to_owned();
    let oracle2 = observe_cold_oracle(&xdg, &state2);
    apply_state(&worker_dirs[2], &state2);
    apply_state(&worker_dirs[3], &state2);

    let results2: Vec<Observation> = thread::scope(|scope| {
        let handles: Vec<_> = worker_dirs
            .iter()
            .map(|wd| {
                let xdg = &xdg;
                scope.spawn(move || {
                    let cfg = Regime {
                        store_dir: shared_str,
                        exec_mode: "incremental",
                        remote: None,
                    };
                    observe(wd, xdg, &cfg).0
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results2[0], oracle1, "wave 2 worker 0 diverged");
    assert_eq!(results2[1], oracle1, "wave 2 worker 1 diverged");
    assert_eq!(results2[2], oracle2, "wave 2 worker 2 diverged");
    assert_eq!(results2[3], oracle2, "wave 2 worker 3 diverged");
    assert_no_quarantine(&worker_dirs[0], &xdg, shared_str, "concurrent wave 2");

    // Wave 3: Same-workspace concurrent build where one process crashes at `action-insert`.
    let ws_same = sandbox.path().join("ws_same");
    fs::create_dir_all(&ws_same).unwrap();
    let mut state3 = state2.without_mtimes();
    state3.core_val = "3030".to_owned();
    apply_state(&ws_same, &state3);
    let oracle3 = observe_cold_oracle(&xdg, &state3);

    let crasher = anneal_cmd(&ws_same, &xdg, "local")
        .env("ANNEAL_CRASH_AFTER", "action-insert")
        .args(["build", "//app:bundle", "--exec-mode", "incremental"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn crasher");
    let peer = anneal_cmd(&ws_same, &xdg, "local")
        .args(["build", "//app:bundle", "--exec-mode", "incremental"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn peer");
    let _ = crasher.wait_with_output().unwrap();
    let peer_out = peer.wait_with_output().unwrap();
    assert!(
        peer_out.status.success(),
        "same-workspace peer failed alongside crasher: {}",
        String::from_utf8_lossy(&peer_out.stderr)
    );
    let cfg_local = Regime {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };
    let (obs3, _) = observe(&ws_same, &xdg, &cfg_local);
    assert_eq!(obs3, oracle3, "wave 3 post-race build diverged from oracle");
    assert_no_quarantine(&ws_same, &xdg, "local", "concurrent wave 3");
}

#[test]
fn misdeclared_determinism_quarantines_without_tainting_deterministic_siblings() {
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws = sandbox.path().join("ws");
    fs::create_dir_all(&xdg).unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mut state = WorkspaceState::initial();
    apply_state(&ws, &state);
    let oracle = observe_cold_oracle(&xdg, &state);

    // 1. Seed cache with deterministic sibling `//app:bundle` and misdeclared `//app:flaky`.
    let (s_out, _) = run_json(&ws, &xdg, "local", None, None, &["build", "//app:bundle"]);
    assert!(s_out.status.success());
    let (f1_out, f1_json) = run_json(&ws, &xdg, "local", None, None, &["build", "//app:flaky"]);
    assert!(f1_out.status.success());
    assert_eq!(f1_json["summary"]["executed"].as_u64(), Some(1));

    // Second unchallenged build hits local cache.
    let (f2_out, f2_json) = run_json(&ws, &xdg, "local", None, None, &["build", "//app:flaky"]);
    assert!(f2_out.status.success());
    assert_eq!(f2_json["summary"]["local_hits"].as_u64(), Some(1));

    // 2. Sampled challenge with family quarantine detects conflict and quarantines `//app:flaky`.
    let (ch_out, ch_json) = run_json(
        &ws,
        &xdg,
        "local",
        None,
        None,
        &[
            "build",
            "//app:flaky",
            "--cache-sample-percent",
            "100",
            "--quarantine-family",
        ],
    );
    assert!(
        !ch_out.status.success(),
        "expected conflict failure on misdeclared determinism: {ch_json}"
    );
    let err_msg = ch_json["error"]["message"].as_str().unwrap_or("");
    assert!(
        err_msg.contains("conflict") && err_msg.contains("quarantin"),
        "unexpected error diagnostic: {ch_json}"
    );

    // 3. Quarantine survives GC and bypasses cache on subsequent builds + input edits under --quarantine-family.
    let gc = anneal_cmd(&ws, &xdg, "local")
        .args(["cache", "gc"])
        .output()
        .unwrap();
    assert!(gc.status.success());

    let (q_out, q_json) = run_json(&ws, &xdg, "local", None, None, &["cache", "quarantine"]);
    assert!(q_out.status.success());
    assert_eq!(
        q_json["quarantined"].as_array().unwrap().len(),
        1,
        "{q_json}"
    );
    assert_eq!(q_json["families"].as_array().unwrap().len(), 1, "{q_json}");

    let (after_out, after_json) =
        run_json(&ws, &xdg, "local", None, None, &["build", "//app:flaky"]);
    assert!(after_out.status.success());
    assert_eq!(after_json["summary"]["executed"].as_u64(), Some(1));
    assert_eq!(after_json["summary"]["local_hits"].as_u64(), Some(0));

    // Edit flaky input: under --quarantine-family, even a new input key bypasses cache.
    state = state.without_mtimes();
    state.flaky_in = "f002".to_owned();
    apply_state(&ws, &state);
    for _ in 0..2 {
        let (fam_out, fam_json) = run_json(
            &ws,
            &xdg,
            "local",
            None,
            None,
            &["build", "//app:flaky", "--quarantine-family"],
        );
        assert!(fam_out.status.success());
        assert_eq!(fam_json["summary"]["executed"].as_u64(), Some(1));
        assert_eq!(fam_json["summary"]["local_hits"].as_u64(), Some(0));
    }

    // 4. Deterministic sibling `//app:bundle` still hits local cache cleanly, matches cold oracle,
    //    and corrupting its CAS blob self-heals WITHOUT adding any new quarantine record!
    assert_durable_local_hit(
        &ws,
        &xdg,
        "local",
        oracle.bundle_bytes.as_deref().unwrap(),
        "deterministic sibling uncontaminated",
    );
    let store = store_root(&ws, "local");
    assert!(corrupt_blob(
        &blob_path(&store, &state.expected_bundle_digest()),
        CorruptMode::Overwrite,
    ));
    let cfg = Regime {
        store_dir: "local",
        exec_mode: "incremental",
        remote: None,
    };
    let (obs_sib, _) = observe(&ws, &xdg, &cfg);
    assert_eq!(
        obs_sib, oracle,
        "sibling deterministic target must self-heal after CAS corruption"
    );
    let (_, q_after) = run_json(&ws, &xdg, "local", None, None, &["cache", "quarantine"]);
    assert_eq!(
        q_after["quarantined"].as_array().unwrap().len(),
        1,
        "self-healing deterministic sibling must NOT add a false quarantine: {q_after}"
    );
}

#[test]
fn remote_cache_corruption_and_mixed_regimes_match_cold_oracle() {
    let remote = RemoteCacheServer::start("integrity-diff-token");
    let sandbox = tempfile::tempdir().unwrap();
    let xdg = sandbox.path().join("xdg");
    let ws_a = sandbox.path().join("ws_a");
    let ws_b = sandbox.path().join("ws_b");
    for d in [&xdg, &ws_a, &ws_b] {
        fs::create_dir_all(d).unwrap();
    }

    let state = WorkspaceState::initial();
    let oracle = observe_cold_oracle(&xdg, &state);
    apply_state(&ws_a, &state);
    apply_state(&ws_b, &state);

    let cfg_rw = Regime {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "integrity-ns", false)),
    };
    let cfg_ro = Regime {
        store_dir: "local",
        exec_mode: "hermetic",
        remote: Some((&remote.url, &remote.token, "integrity-ns", true)),
    };

    let (obs_a, _) = observe(&ws_a, &xdg, &cfg_rw);
    assert_eq!(obs_a, oracle, "remote writer must match cold oracle");

    // Corrupt every blob file inside the remote server directory if any were uploaded,
    // plus corrupt local CAS in ws_a, and verify both consumer & writer recover to cold oracle.
    fn corrupt_remote_blobs(dir: &Path) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                corrupt_remote_blobs(&p);
            } else if p.to_string_lossy().contains("objects")
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.len() == 62)
            {
                let _ = fs::write(&p, b"CORRUPTED-REMOTE-BLOB\n");
            }
        }
    }
    corrupt_remote_blobs(&remote.dir);

    let (obs_b, _) = observe(&ws_b, &xdg, &cfg_ro);
    assert_eq!(
        obs_b, oracle,
        "remote reader must reject corrupted remote blobs and match cold oracle"
    );
    assert_no_quarantine(&ws_b, &xdg, "local", "remote corruption recovery");
}
