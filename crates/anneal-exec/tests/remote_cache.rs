//! Integration tests for the content-addressed HTTP remote cache (`anneal-exec::remote`).
//!
//! Uses an in-process loopback HTTP server on `127.0.0.1:0` (no external network).

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anneal_action::{action_digest, Action};
use anneal_cas::Cas;
use anneal_core::{Digest, Sha512Digest};
use anneal_exec::{
    CacheTier, EnforcementGrade, Executor, LocalExecutor, Provenance, RemoteCache,
    RemoteCacheConfig,
};
use anneal_store::StoredResult;

mod support;

struct MockCacheState {
    objects: Mutex<HashMap<String, Vec<u8>>>,
    puts: AtomicUsize,
    gets: AtomicUsize,
    expected_token: Option<String>,
    force_500: AtomicBool,
    corrupt_blobs: AtomicBool,
}

struct MockServer {
    base_url: String,
    state: Arc<MockCacheState>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start(expected_token: Option<&str>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(MockCacheState {
            objects: Mutex::new(HashMap::new()),
            puts: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            expected_token: expected_token.map(str::to_owned),
            force_500: AtomicBool::new(false),
            corrupt_blobs: AtomicBool::new(false),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&state);
        let sd = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_http(&mut stream, &st);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        MockServer {
            base_url: format!("http://{addr}"),
            state,
            shutdown,
            handle: Some(handle),
        }
    }

    fn put_raw(&self, path: &str, bytes: Vec<u8>) {
        self.state
            .objects
            .lock()
            .unwrap()
            .insert(path.to_owned(), bytes);
    }

    fn put_count(&self) -> usize {
        self.state.puts.load(Ordering::SeqCst)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_http(stream: &mut std::net::TcpStream, state: &MockCacheState) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth_header = Some(v.trim().to_owned());
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    if let Some(expected) = &state.expected_token {
        let wanted = format!("Bearer {expected}");
        if auth_header.as_deref() != Some(wanted.as_str()) {
            write_resp(stream, "401 Unauthorized", b"unauthorized");
            return;
        }
    }

    if state.force_500.load(Ordering::SeqCst) {
        write_resp(stream, "500 Internal Server Error", b"boom");
        return;
    }

    match method {
        "HEAD" => {
            let exists = state.objects.lock().unwrap().contains_key(path);
            if exists {
                write_resp(stream, "200 OK", b"");
            } else {
                write_resp(stream, "404 Not Found", b"");
            }
        }
        "GET" => {
            state.gets.fetch_add(1, Ordering::SeqCst);
            let found = state.objects.lock().unwrap().get(path).cloned();
            match found {
                Some(mut bytes) => {
                    if state.corrupt_blobs.load(Ordering::SeqCst) && path.contains("/blobs/") {
                        bytes = b"POISONED-WRONG-BYTES".to_vec();
                    }
                    write_resp(stream, "200 OK", &bytes);
                }
                None => write_resp(stream, "404 Not Found", b"not found"),
            }
        }
        "PUT" => {
            state.puts.fetch_add(1, Ordering::SeqCst);
            state.objects.lock().unwrap().insert(path.to_owned(), body);
            write_resp(stream, "200 OK", b"ok");
        }
        _ => write_resp(stream, "405 Method Not Allowed", b""),
    }
}

fn write_resp(stream: &mut std::net::TcpStream, status: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

#[test]
fn remote_cache_uploads_promotable_file_and_tree_and_serves_fresh_executor() {
    let server = MockServer::start(Some("secret-token"));

    // Build an action with both a file output and a tree output, then upload its
    // `Promotable` result via `RemoteCache::upload_action` (simulating a Linux
    // CI runner with `EnforcementGrade::Enforced`).
    let producer_dir = tempfile::tempdir().unwrap();
    let producer_cas = Cas::open(producer_dir.path().join("cas")).unwrap();

    let file_digest = producer_cas.put(b"compiled-artifact").unwrap();
    let tree_src = producer_dir.path().join("dist");
    std::fs::create_dir_all(tree_src.join("assets")).unwrap();
    std::fs::write(tree_src.join("assets/app.js"), b"export const x = 42;").unwrap();
    let tree_digest = anneal_snapshot::tree::capture(&producer_cas, &tree_src).unwrap();

    // Command deliberately fails if ever executed locally — proves the consumer
    // served everything purely from the remote cache!
    let action = support::shell_action("build-with-tree", "exit 99")
        .output("bin", "out.bin")
        .output_tree("dist", "dist")
        .build();
    let key = action_digest(&action);

    let mut cfg = RemoteCacheConfig::new(&server.base_url);
    cfg.namespace = Some("my-repo".to_owned());
    cfg.bearer_token = Some("secret-token".to_owned());
    let client = RemoteCache::new(cfg.clone());

    let stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("bin".to_owned(), file_digest),
            ("dist".to_owned(), tree_digest),
        ]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };

    assert!(client
        .upload_action(&key, &action, &stored, &producer_cas)
        .unwrap());
    // A local extraction must skip both transfers, even with a matching
    // promotable entry already available on the server.
    let local = support::shell_action("unpack", "exit 99")
        .output("bin", "out.bin")
        .output_tree("dist", "dist")
        .local_extraction()
        .build();
    assert_eq!(action_digest(&local), key);
    assert!(!client
        .upload_action(&key, &local, &stored, &producer_cas)
        .unwrap());
    assert!(client
        .fetch_action(&key, &local, &producer_cas, false)
        .unwrap()
        .is_none());
    assert_eq!(server.state.gets.load(Ordering::Relaxed), 0);
    // Uploaded: file_digest + tree child blob + tree manifest blob + action entry = 4 PUTs.
    assert_eq!(server.put_count(), 4);

    // A brand-new local executor hits the remote cache without running `exit 99`.
    let consumer_dir = tempfile::tempdir().unwrap();
    let mut read_only_cfg = cfg;
    read_only_cfg.read_only = true;
    let exec = LocalExecutor::new(consumer_dir.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(read_only_cfg);

    let res = exec.execute(&action).unwrap();
    assert!(res.success());
    assert!(res.cache_hit, "must serve from remote cache");
    assert_eq!(res.outputs.get("bin"), Some(&file_digest));
    assert_eq!(res.outputs.get("dist"), Some(&tree_digest));
    assert_eq!(
        exec.cas().get(&file_digest).unwrap().as_deref(),
        Some(&b"compiled-artifact"[..])
    );
    assert!(
        anneal_snapshot::tree::has_all_blobs(exec.cas(), &tree_digest).unwrap(),
        "tree manifest and all child blobs must be downloaded into local CAS"
    );
    assert_eq!(server.put_count(), 4, "read_only consumer must never PUT");
}

#[test]
fn trust_gate_refuses_to_upload_local_tier_entries() {
    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let cas = Cas::open(tmp.path().join("cas")).unwrap();
    let blob = cas.put(b"local-only").unwrap();

    let action = support::shell_action("mutating-action", "echo hi > out.txt")
        .output("out", "out.txt")
        .state_mutate(Digest::of(b"cargo-target"), vec!["target".into()])
        .build();
    let key = action_digest(&action);

    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    let local_stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), blob)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Local,
            warm_state: true,
        }),
    };
    assert!(
        !client
            .upload_action(&key, &action, &local_stored, &cas)
            .unwrap(),
        "Local-tier entries must never be uploaded"
    );
    assert_eq!(server.put_count(), 0);

    // End-to-end through LocalExecutor as well: mutating action runs locally
    // and never issues any PUT to the remote cache.
    let exec = LocalExecutor::new(tmp.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));
    let res = exec.execute(&action).unwrap();
    assert!(res.success());
    assert_eq!(server.put_count(), 0);
}

#[test]
fn poisoned_remote_blob_is_rejected_and_fails_open_to_local_execution() {
    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let cas = Cas::open(tmp.path().join("cas")).unwrap();

    let action = support::shell_action("echo-honest", "printf honest > out.txt")
        .output("out", "out.txt")
        .build();
    let key = action_digest(&action);

    let honest_digest = cas.put(b"honest").unwrap();
    let stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), honest_digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };
    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    assert!(client.upload_action(&key, &action, &stored, &cas).unwrap());

    // Now flip the server into poisoning mode so GET /blobs/* returns wrong bytes!
    server.state.corrupt_blobs.store(true, Ordering::SeqCst);

    let fresh_dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(fresh_dir.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));

    // Direct fetch_blob must reject without admitting to CAS.
    let err = client.fetch_blob(exec.cas(), &honest_digest).unwrap_err();
    assert!(err.contains("digest mismatch"), "got: {err}");
    assert!(
        !exec.cas().has(&honest_digest),
        "poisoned bytes must never enter local CAS"
    );

    // Executor must fail open and produce the real honest output locally.
    let res = exec.execute(&action).unwrap();
    assert!(res.success());
    assert!(!res.cache_hit, "corrupt remote hit must fall back to local");
    assert_eq!(res.outputs.get("out"), Some(&honest_digest));
    assert_eq!(
        exec.cas().get(&honest_digest).unwrap().as_deref(),
        Some(&b"honest"[..])
    );
}

#[test]
fn remote_outage_fails_open_to_local_execution() {
    let server = MockServer::start(None);
    server.state.force_500.store(true, Ordering::SeqCst);

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));

    let action = support::shell_action("outage-test", "printf ok > out.txt")
        .output("out", "out.txt")
        .build();

    let res = exec.execute(&action).unwrap();
    assert!(res.success());
    assert!(!res.cache_hit);
    assert_eq!(
        exec.cas()
            .get(res.outputs.get("out").unwrap())
            .unwrap()
            .as_deref(),
        Some(&b"ok"[..])
    );
}

#[test]
fn enforcement_floor_rejects_weak_remote_provenance() {
    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let cas = Cas::open(tmp.path().join("cas")).unwrap();
    let digest = cas.put(b"weak").unwrap();

    let action = support::shell_action("a", "true")
        .output("out", "out.txt")
        .build();
    let key = action_digest(&action);

    // Manually seed a remote entry claiming LoudBestEffort provenance.
    let weak_entry = anneal_store::serialize_entry(&StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), digest)]),
        provenance: Some(Provenance {
            platform: "macos-aarch64".to_owned(),
            grade: EnforcementGrade::LoudBestEffort,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    });
    server.put_raw(&format!("/blobs/{}", digest.to_hex()), b"weak".to_vec());
    server.put_raw(
        &format!("/actions/{}", key.to_hex()),
        weak_entry.into_bytes(),
    );

    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    let consumer_cas = Cas::open(tmp.path().join("consumer-cas")).unwrap();

    assert!(
        client
            .fetch_action(&key, &action, &consumer_cas, /*require_enforced*/ true)
            .unwrap()
            .is_none(),
        "require_enforced must reject LoudBestEffort remote entry"
    );
    assert!(
        client
            .fetch_action(
                &key,
                &action,
                &consumer_cas,
                /*require_enforced*/ false
            )
            .unwrap()
            .is_some(),
        "without require_enforced, verified entry is accepted"
    );
}

#[test]
fn fixed_output_sha256_and_sha512_round_trip_through_remote_cache() {
    let upstream = MockServer::start(None);
    let remote = MockServer::start(None);

    let payload256 = b"crate-tarball-sha256-payload".to_vec();
    let d256 = Digest::of(&payload256);
    upstream.put_raw("/pkg256.crate", payload256.clone());

    let payload512 = b"npm-tarball-sha512-payload".to_vec();
    let d512 = Sha512Digest::of(&payload512);
    upstream.put_raw("/pkg512.tgz", payload512.clone());

    let fod256 = Action::builder("fetch-256", Vec::<String>::new())
        .fetch(format!("{}/pkg256.crate", upstream.base_url), d256)
        .output("crate", "pkg.crate")
        .build();
    let fod512 = Action::builder("fetch-512", Vec::<String>::new())
        .fetch_sha512(format!("{}/pkg512.tgz", upstream.base_url), d512)
        .output("tgz", "pkg.tgz")
        .build();

    // First executor downloads from upstream and uploads to remote cache
    // (FOD is always CacheTier::Promotable on every OS).
    let store1 = tempfile::tempdir().unwrap();
    let exec1 = LocalExecutor::new(store1.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&remote.base_url));

    let r1 = exec1.execute(&fod256).unwrap();
    assert!(r1.success() && !r1.cache_hit);
    let r2 = exec1.execute(&fod512).unwrap();
    assert!(r2.success() && !r2.cache_hit);
    assert!(
        remote.put_count() >= 3,
        "FOD blobs + SHA-512 entry uploaded"
    );

    // Shut down upstream completely!
    drop(upstream);

    // Second fresh executor hits the remote cache without touching upstream.
    let store2 = tempfile::tempdir().unwrap();
    let exec2 = LocalExecutor::new(store2.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&remote.base_url));

    let h1 = exec2.execute(&fod256).unwrap();
    assert!(h1.success() && h1.cache_hit);
    assert_eq!(
        exec2.cas().get(&d256).unwrap().as_deref(),
        Some(&payload256[..])
    );

    let h2 = exec2.execute(&fod512).unwrap();
    assert!(h2.success() && h2.cache_hit);
    let out512 = h2.outputs.get("tgz").unwrap();
    assert_eq!(
        exec2.cas().get(out512).unwrap().as_deref(),
        Some(&payload512[..])
    );
}

#[test]
fn incremental_reuses_promotable_remote_hit_and_hermetic_rejects_warm_local_hit() {
    use anneal_core::{AxisValues, Configuration, ExecMode, Platform};

    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let producer_cas = Cas::open(tmp.path().join("producer-cas")).unwrap();
    let out_digest = producer_cas.put(b"clean-output\n").unwrap();

    let hermetic_cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode: ExecMode::Hermetic,
            ..Default::default()
        },
    );
    let incremental_cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    );

    let hermetic_action = support::shell_action("compile", "printf 'clean-output\\n' > out.txt")
        .output("out", "out.txt")
        .configured(hermetic_cfg, Vec::new())
        .build();
    let incremental_action = support::shell_action("compile", "printf 'clean-output\\n' > out.txt")
        .output("out", "out.txt")
        .configured(incremental_cfg, Vec::new())
        .state_mutate(Digest::of(b"cargo-target"), vec!["target".into()])
        .build();

    // Shared semantic action key!
    assert_eq!(
        action_digest(&hermetic_action),
        action_digest(&incremental_action)
    );

    // 1. Seed the remote cache with a Promotable Hermetic result.
    let key = action_digest(&hermetic_action);
    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    let stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), out_digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };
    assert!(client
        .upload_action(&key, &hermetic_action, &stored, &producer_cas)
        .unwrap());

    // An Incremental build on a fresh machine hits that Promotable remote entry!
    let dev_store = tempfile::tempdir().unwrap();
    let dev_exec = LocalExecutor::new(dev_store.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(RemoteCacheConfig::new(&server.base_url));
    let hit = dev_exec.execute(&incremental_action).unwrap();
    assert!(hit.success());
    assert!(
        hit.cache_hit,
        "Incremental build must reuse Promotable remote cache hit"
    );

    // 2. Locally: an Incremental run writes warm_state=true; a subsequent Hermetic
    //    run MUST reject the warm entry and re-verify cold, after which both
    //    Hermetic and Incremental hit the clean entry.
    let local_store = tempfile::tempdir().unwrap();
    let local_exec = LocalExecutor::new(local_store.path().join(".anneal")).unwrap();
    let warm_run = local_exec.execute(&incremental_action).unwrap();
    assert!(warm_run.success() && !warm_run.cache_hit);
    assert!(warm_run.provenance.as_ref().unwrap().warm_state);

    let herm_run = local_exec.execute(&hermetic_action).unwrap();
    assert!(herm_run.success());
    assert!(
        !herm_run.cache_hit,
        "Hermetic run must NOT accept a warm-state local cache hit"
    );
    assert!(!herm_run.provenance.as_ref().unwrap().warm_state);

    let herm_hit = local_exec.execute(&hermetic_action).unwrap();
    assert!(herm_hit.cache_hit);
    let inc_hit = local_exec.execute(&incremental_action).unwrap();
    assert!(inc_hit.cache_hit);
}

// ---------------------------------------------------------------------------
// GitHub Actions Cache v2 Twirp mock server + end-to-end tests
// ---------------------------------------------------------------------------

struct MockGhaState {
    expected_token: String,
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    committed: Mutex<HashMap<String, Vec<u8>>>,
    blocks: Mutex<Vec<(String, usize, Digest)>>,
    corrupt_downloads: AtomicBool,
}

struct MockGhaServer {
    base_url: String,
    state: Arc<MockGhaState>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockGhaServer {
    fn start(token: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind GHA mock");
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        listener.set_nonblocking(true).unwrap();

        let state = Arc::new(MockGhaState {
            expected_token: token.to_owned(),
            blobs: Mutex::new(HashMap::new()),
            committed: Mutex::new(HashMap::new()),
            blocks: Mutex::new(Vec::new()),
            corrupt_downloads: AtomicBool::new(false),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&state);
        let sd = Arc::clone(&shutdown);
        let base_clone = base_url.clone();

        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_gha_http(&mut stream, &base_clone, &st);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        MockGhaServer {
            base_url,
            state,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockGhaServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_gha_http(stream: &mut std::net::TcpStream, base_url: &str, state: &MockGhaState) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let mut content_length: usize = 0;
    let mut auth_header: Option<String> = None;
    let mut blob_type_header: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            match kl.as_str() {
                "content-length" => content_length = val.parse().unwrap_or(0),
                "authorization" => auth_header = Some(val),
                "x-ms-blob-type" => blob_type_header = Some(val),
                _ => {}
            }
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        let _ = reader.read_exact(&mut body);
    }

    // Signed blob upload/download endpoints (Azure SAS-style, no Bearer required).
    if let Some(key) = path.strip_prefix("/signed-blob/") {
        let key = key.split('?').next().unwrap_or(key).to_owned();
        match method {
            "PUT" => {
                if let Some((_, id)) = path.split_once("&comp=block&blockid=") {
                    state.blocks.lock().unwrap().push((
                        id.to_owned(),
                        body.len(),
                        Digest::of(&body),
                    ));
                } else if path.ends_with("&comp=blocklist") {
                    let blocks = state.blocks.lock().unwrap();
                    let expected: String = blocks
                        .iter()
                        .map(|(id, _, _)| format!("<Latest>{id}</Latest>"))
                        .collect();
                    assert!(String::from_utf8(body)
                        .unwrap()
                        .ends_with(&format!("<BlockList>{expected}</BlockList>")));
                    // Keep only the block checksums for the large fixture.
                    state.blobs.lock().unwrap().insert(key, Vec::new());
                } else {
                    assert_eq!(blob_type_header.as_deref(), Some("BlockBlob"));
                    state.blobs.lock().unwrap().insert(key, body);
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            "GET" => {
                let data = state.committed.lock().unwrap().get(&key).cloned();
                match data {
                    Some(mut bytes) => {
                        if state.corrupt_downloads.load(Ordering::SeqCst) && key.contains("-blob-")
                        {
                            bytes.push(b'!');
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&bytes);
                    }
                    None => {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
            _ => {
                let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
        let _ = stream.flush();
        return;
    }

    // Twirp endpoints require Bearer ACTIONS_RUNTIME_TOKEN.
    let expected_auth = format!("Bearer {}", state.expected_token);
    if auth_header.as_deref() != Some(expected_auth.as_str()) {
        let _ = stream.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let _ = stream.flush();
        return;
    }

    let req_json: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let key = req_json
        .get("key")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();

    let resp_json = match path {
        "/twirp/github.actions.results.api.v1.CacheService/CreateCacheEntry" => {
            if state.committed.lock().unwrap().contains_key(&key) {
                serde_json::json!({ "ok": false })
            } else {
                serde_json::json!({
                    "ok": true,
                    "signed_upload_url": format!("{base_url}/signed-blob/{key}?sig=test")
                })
            }
        }
        "/twirp/github.actions.results.api.v1.CacheService/FinalizeCacheEntryUpload" => {
            let staged = state.blobs.lock().unwrap().remove(&key);
            if let Some(bytes) = staged {
                state.committed.lock().unwrap().insert(key, bytes);
                serde_json::json!({ "ok": true, "entry_id": "42" })
            } else {
                serde_json::json!({ "ok": false })
            }
        }
        "/twirp/github.actions.results.api.v1.CacheService/GetCacheEntryDownloadURL" => {
            if state.committed.lock().unwrap().contains_key(&key) {
                serde_json::json!({
                    "ok": true,
                    "signed_download_url": format!("{base_url}/signed-blob/{key}?sig=dl"),
                    "matched_key": key
                })
            } else {
                serde_json::json!({ "ok": false })
            }
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
            return;
        }
    };

    let resp_bytes = serde_json::to_vec(&resp_json).unwrap();
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp_bytes.len()
    );
    let _ = stream.write_all(hdr.as_bytes());
    let _ = stream.write_all(&resp_bytes);
    let _ = stream.flush();
}

#[test]
fn github_actions_streams_two_full_blocks_and_one_tail_in_order() {
    use anneal_core::DigestHasher;
    let server = MockGhaServer::start("test-token");
    let tmp = tempfile::tempdir().unwrap();
    let cas = Cas::open(tmp.path()).unwrap();
    let remote = RemoteCache::new(RemoteCacheConfig::github_actions(
        &server.base_url,
        "test-token",
    ));
    const BLOCK: usize = 32 * 1024 * 1024;
    let mut whole = DigestHasher::new();
    let mut expected = Vec::new();
    for (byte, size) in [(1, BLOCK), (2, BLOCK), (3, 1)] {
        let part = vec![byte; size];
        whole.update(&part);
        expected.push((size, Digest::of(&part)));
    }
    let digest = whole.finalize();
    let len = 2 * BLOCK as u64 + 1;
    let data = std::io::repeat(1)
        .take(BLOCK as u64)
        .chain(std::io::repeat(2).take(BLOCK as u64))
        .chain(&b"\x03"[..]);
    cas.put_verified_reader(&digest, data, len).unwrap();
    assert!(remote.upload_blob(&cas, &digest).unwrap());
    assert!(!remote.upload_blob(&cas, &digest).unwrap());
    let blocks = server.state.blocks.lock().unwrap();
    assert_eq!(
        blocks
            .iter()
            .map(|(_, n, hash)| (*n, *hash))
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        blocks
            .iter()
            .map(|(id, _, _)| id)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    assert_eq!(remote.stats().bytes_uploaded, len);
}

#[test]
fn github_actions_cache_v2_roundtrip_telemetry_and_tamper_rejection() {
    let server = MockGhaServer::start("gha-secret-token");
    let tmp = tempfile::tempdir().unwrap();

    // Use a daemonless oci_image action: structurally Enforced + Promotable on
    // BOTH macOS and Linux, so producer uploads directly through LocalExecutor!
    let store1 = tempfile::tempdir().unwrap();
    let mut cfg1 = RemoteCacheConfig::github_actions(&server.base_url, "gha-secret-token");
    cfg1.namespace = Some("myrepo".to_owned());
    let exec1 = LocalExecutor::new(store1.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(cfg1);

    let input_blob = exec1.cas().put(b"hello-from-ci").unwrap();
    let action = Action::builder("oci-gha", Vec::<String>::new())
        .source_input("msg", "etc/msg.txt", input_blob)
        .output("img", "app.oci.tar")
        .oci_image(anneal_action::OciImageSpec {
            os: "linux".to_owned(),
            arch: "amd64".to_owned(),
            tag: Some("ci-test:1".to_owned()),
            base_input: None,
            entrypoint: vec!["/bin/true".to_owned()],
            cmd: vec![],
            env: BTreeMap::new(),
            workdir: None,
            user: None,
            labels: BTreeMap::new(),
            exposed_ports: vec![],
        })
        .build();

    // 1. Producer misses remote, builds OCI tarball, and uploads blob + action to GHA v2.
    let r1 = exec1.execute(&action).unwrap();
    assert!(r1.success() && !r1.cache_hit && !r1.remote_cache_hit);
    let s1 = exec1.remote_cache_stats().unwrap();
    assert_eq!(s1.action_misses, 1);
    assert_eq!(s1.action_uploads, 1);
    assert_eq!(s1.blob_uploads, 1);
    assert!(s1.bytes_uploaded > 0);

    // 2. Cold consumer hits GHA v2 remote cache and records exact telemetry!
    let store2 = tempfile::tempdir().unwrap();
    let mut cfg2 = RemoteCacheConfig::github_actions(&server.base_url, "gha-secret-token");
    cfg2.namespace = Some("myrepo".to_owned());
    let exec2 = LocalExecutor::new(store2.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(cfg2);
    let _ = exec2.cas().put(b"hello-from-ci").unwrap();
    let r2 = exec2.execute(&action).unwrap();
    assert!(r2.success());
    assert!(r2.cache_hit);
    assert!(r2.remote_cache_hit);
    assert_eq!(r2.outputs, r1.outputs);
    let s2 = exec2.remote_cache_stats().unwrap();
    assert_eq!(s2.action_hits, 1);
    assert_eq!(s2.blob_downloads, 1);
    assert!(s2.bytes_downloaded > 0);

    // 3. Tampered signed blob from GHA fails SHA-256 verification before CAS admission
    //    and fails open to local execution!
    server.state.corrupt_downloads.store(true, Ordering::SeqCst);
    let store3 = tempfile::tempdir().unwrap();
    let mut cfg3 = RemoteCacheConfig::github_actions(&server.base_url, "gha-secret-token");
    cfg3.namespace = Some("myrepo".to_owned());
    let exec3 = LocalExecutor::new(store3.path().join(".anneal"))
        .unwrap()
        .with_remote_cache(cfg3);
    let _ = exec3.cas().put(b"hello-from-ci").unwrap();
    let r3 = exec3.execute(&action).unwrap();
    assert!(r3.success());
    assert!(
        !r3.cache_hit,
        "corrupt GHA blob must be rejected and rebuilt locally"
    );
    assert_eq!(r3.outputs, r1.outputs);
    assert!(exec3.remote_cache_stats().unwrap().errors >= 1);
    let _ = tmp;
}

fn cas_blob_path(cas_root: &std::path::Path, digest: &Digest) -> std::path::PathBuf {
    let hex = digest.to_hex();
    cas_root.join("objects").join(&hex[..2]).join(&hex[2..])
}

#[test]
fn fetch_blob_and_tree_never_skip_corrupt_local_copies_and_repair_from_remote() {
    let server = MockServer::start(None);
    let producer_dir = tempfile::tempdir().unwrap();
    let producer_cas = Cas::open(producer_dir.path().join("cas")).unwrap();

    let file_bytes = b"verified-top-level-file";
    let file_digest = producer_cas.put(file_bytes).unwrap();

    let tree_src = producer_dir.path().join("dist");
    std::fs::create_dir_all(tree_src.join("nested")).unwrap();
    let child_a_bytes = b"export const a = 1;";
    let child_b_bytes = b"export const b = 2;";
    std::fs::write(tree_src.join("nested/a.js"), child_a_bytes).unwrap();
    std::fs::write(tree_src.join("nested/b.js"), child_b_bytes).unwrap();
    let tree_digest = anneal_snapshot::tree::capture(&producer_cas, &tree_src).unwrap();
    let child_a_digest = Digest::of(child_a_bytes);
    let child_b_digest = Digest::of(child_b_bytes);

    let action = support::shell_action("tree-repair", "exit 99")
        .output("bin", "out.bin")
        .output_tree("dist", "dist")
        .output("alias", "also-a.js")
        .build();
    let key = action_digest(&action);
    let stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([
            ("bin".to_owned(), file_digest),
            ("dist".to_owned(), tree_digest),
            ("alias".to_owned(), child_a_digest),
        ]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };

    let producer = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    assert!(producer
        .upload_action(&key, &action, &stored, &producer_cas)
        .unwrap());

    assert_eq!(
        producer.stats().local_blobs_verified,
        4,
        "the direct alias and its tree member share a verified upload"
    );

    // Seed consumer CAS with CORRUPT local copies of:
    //   1) top-level file blob
    //   2) tree manifest blob
    //   3) one tree child blob (while leaving the other tree child blob intact)
    let consumer_dir = tempfile::tempdir().unwrap();
    let consumer_cas_root = consumer_dir.path().join("cas");
    let consumer_cas = Cas::open(&consumer_cas_root).unwrap();
    consumer_cas.put(file_bytes).unwrap();
    consumer_cas.put(child_a_bytes).unwrap();
    consumer_cas.put(child_b_bytes).unwrap();
    let manifest_bytes = producer_cas.get(&tree_digest).unwrap().unwrap();
    consumer_cas.put(&manifest_bytes).unwrap();

    std::fs::write(
        cas_blob_path(&consumer_cas_root, &file_digest),
        b"LOCAL-TAMPER-FILE",
    )
    .unwrap();
    std::fs::write(
        cas_blob_path(&consumer_cas_root, &tree_digest),
        b"LOCAL-TAMPER-TREE",
    )
    .unwrap();
    std::fs::write(
        cas_blob_path(&consumer_cas_root, &child_a_digest),
        b"LOCAL-TAMPER-CHILD",
    )
    .unwrap();

    let consumer = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    let fetched = consumer
        .fetch_action(&key, &action, &consumer_cas, true)
        .unwrap()
        .expect("healthy remote must repair corrupt local file, tree manifest, and tree child");
    assert_eq!(fetched.outputs, stored.outputs);

    // Every blob in consumer CAS must now verify and contain the honest bytes!
    assert_eq!(
        consumer_cas.get(&file_digest).unwrap().as_deref(),
        Some(&file_bytes[..])
    );
    assert_eq!(
        consumer_cas.get(&tree_digest).unwrap().as_deref(),
        Some(&manifest_bytes[..])
    );
    assert_eq!(
        consumer_cas.get(&child_a_digest).unwrap().as_deref(),
        Some(&child_a_bytes[..])
    );
    assert_eq!(
        consumer_cas.get(&child_b_digest).unwrap().as_deref(),
        Some(&child_b_bytes[..])
    );
    consumer_cas.verify_blob(&file_digest).unwrap();
    consumer_cas.verify_blob(&tree_digest).unwrap();
    consumer_cas.verify_blob(&child_a_digest).unwrap();
    consumer_cas.verify_blob(&child_b_digest).unwrap();

    let stats = consumer.stats();
    assert_eq!(
        stats.corrupt_local_blobs, 3,
        "must detect all 3 corrupt local copies"
    );
    assert_eq!(
        stats.local_blobs_repaired, 3,
        "must repair all 3 corrupt local copies"
    );
    assert_eq!(
        stats.local_blobs_verified, 1,
        "intact child_b must still be SHA-256 verified"
    );
    assert_eq!(stats.blob_downloads, 3);
}

#[test]
fn upload_refuses_corrupt_local_blobs_and_repairs_unverified_corrupt_remote_copies() {
    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let cas_root = tmp.path().join("cas");
    let cas = Cas::open(&cas_root).unwrap();

    let good_bytes = b"verified-payload";
    let digest = cas.put(good_bytes).unwrap();
    let blob_path = format!("/blobs/{}", digest.to_hex());

    // 1. Seed the dumb mock server with CORRUPT bytes at `/blobs/<digest>`.
    //    MockServer returns `200 OK` on `HEAD` WITHOUT `X-Anneal-Blob-Verified: sha256`.
    //    Client MUST NOT do an unverified skip — it must PUT and overwrite the corrupt server copy!
    server.put_raw(&blob_path, b"CORRUPT-REMOTE-BYTES".to_vec());
    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    assert!(
        client.upload_blob(&cas, &digest).unwrap(),
        "must not skip upload when server HEAD does not prove SHA-256 verification"
    );
    assert_eq!(
        server
            .state
            .objects
            .lock()
            .unwrap()
            .get(&blob_path)
            .map(Vec::as_slice),
        Some(&good_bytes[..]),
        "corrupt remote copy on unverified server must be repaired by verified PUT"
    );

    // 2. Corrupt the local blob on disk -> upload_blob and upload_action MUST refuse!
    std::fs::write(cas_blob_path(&cas_root, &digest), b"LOCAL-BITROT").unwrap();
    let err = client.upload_blob(&cas, &digest).unwrap_err();
    assert!(
        err.contains("corrupt"),
        "expected corruption error, got: {err}"
    );
    assert!(client.stats().corrupt_local_blobs >= 1);

    // Server copy must remain the honest bytes (never overwritten with corrupt local bytes!).
    assert_eq!(
        server
            .state
            .objects
            .lock()
            .unwrap()
            .get(&blob_path)
            .map(Vec::as_slice),
        Some(&good_bytes[..])
    );

    // 3. Also test corrupt local tree child prevents upload_action before publishing action entry.
    let tree_src = tmp.path().join("tree");
    std::fs::create_dir_all(&tree_src).unwrap();
    std::fs::write(tree_src.join("leaf.txt"), b"leaf-data").unwrap();
    let tree_digest = anneal_snapshot::tree::capture(&cas, &tree_src).unwrap();
    let leaf_digest = Digest::of(b"leaf-data");
    std::fs::write(cas_blob_path(&cas_root, &leaf_digest), b"TAMPERED-LEAF").unwrap();

    let tree_action = support::shell_action("tree-up", "true")
        .output_tree("dist", "dist")
        .build();
    let tree_key = action_digest(&tree_action);
    let tree_stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("dist".to_owned(), tree_digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };
    let tree_err = client
        .upload_action(&tree_key, &tree_action, &tree_stored, &cas)
        .unwrap_err();
    assert!(tree_err.contains("corrupt"), "got: {tree_err}");
    assert!(
        !server
            .state
            .objects
            .lock()
            .unwrap()
            .contains_key(&format!("/actions/{}", tree_key.to_hex())),
        "action entry must never be published when a tree child blob is corrupt"
    );
}

#[test]
fn cross_machine_evidence_enforces_explicit_trust_boundaries_with_local_executor() {
    use anneal_exec::Admission;
    use anneal_store::assurance::Minimum;

    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let producer_cas = Cas::open(tmp.path().join("producer-cas")).unwrap();
    let producer_actions =
        anneal_store::ActionCache::open(tmp.path().join("producer-actions")).unwrap();

    let action = support::shell_action("validated-build", "printf 'rebuilt-locally' > out.txt")
        .output("out", "out.txt")
        .build();
    let key = action_digest(&action);
    let remote_digest = producer_cas.put(b"ci-validated-output").unwrap();
    let stored = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), remote_digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    };

    // Producer validates locally (3 replicates) and signs outbound evidence with key "ci-prod-1".
    producer_actions
        .record_validation(&key, &stored, 3)
        .unwrap();
    let producer_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_producer_id("ci-linux-01")
        .with_execution_policy("standard")
        .with_signing_key("ci-prod-1", "attestation-secret-key-material");
    let producer = RemoteCache::new(producer_cfg).with_local_actions(producer_actions);
    assert!(producer
        .upload_action(&key, &action, &stored, &producer_cas)
        .unwrap());
    assert_eq!(producer.stats().evidence_uploads, 1);

    // Verify the signing secret never appeared in the wire evidence stored on the server.
    let ev_path = format!("/evidence/{}", key.to_hex());
    let ev_wire = String::from_utf8(
        server
            .state
            .objects
            .lock()
            .unwrap()
            .get(&ev_path)
            .cloned()
            .expect("evidence uploaded"),
    )
    .unwrap();
    assert!(!ev_wire.contains("attestation-secret-key-material"));
    assert!(ev_wire.contains("sig_key_id ci-prod-1"));

    let strict_admission = Admission {
        local: Minimum::Validated,
        remote: Minimum::Validated,
        sample_percent: 0,
        quarantine_family: false,
    };

    // A valid tag from our signer still needs to match the requested policy.
    let other_policy = RemoteCache::new(
        RemoteCacheConfig::new(&server.base_url)
            .with_trusted_key("ci-prod-1", "attestation-secret-key-material")
            .with_require_signed_evidence(true)
            .with_execution_policy("normalized"),
    );
    assert!(other_policy
        .fetch_action(&key, &action, &producer_cas, false)
        .unwrap()
        .is_none());
    assert_eq!(other_policy.stats().evidence_rejected, 1);

    // 1. Default consumer (trust_remote_validation=false, even WITH trusted key) MUST NOT
    //    upgrade local validation and MUST reject the remote hit under Minimum::Validated!
    let c1_dir = tempfile::tempdir().unwrap();
    let c1_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_trusted_key("ci-prod-1", "attestation-secret-key-material");
    let exec1 = LocalExecutor::new(c1_dir.path().join(".anneal"))
        .unwrap()
        .admission(strict_admission)
        .with_remote_cache(c1_cfg);
    let r1 = exec1.execute(&action).unwrap();
    assert!(r1.success());
    assert!(
        !r1.cache_hit && !r1.remote_cache_hit,
        "default trust_remote_validation=false must never import remote validation"
    );
    assert!(!exec1.store().actions().is_validated(&key, &stored).unwrap());

    // 2. Consumer with trust_remote_validation=true but WRONG key MUST NOT upgrade local validation!
    let c2_dir = tempfile::tempdir().unwrap();
    let c2_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_trusted_key("ci-prod-1", "wrong-secret")
        .with_trust_remote_validation(true);
    let exec2 = LocalExecutor::new(c2_dir.path().join(".anneal"))
        .unwrap()
        .admission(strict_admission)
        .with_remote_cache(c2_cfg);
    let r2 = exec2.execute(&action).unwrap();
    assert!(r2.success());
    assert!(!r2.cache_hit && !r2.remote_cache_hit);
    assert!(!exec2.store().actions().is_validated(&key, &stored).unwrap());

    // 3. Consumer with EXPLICIT trust_remote_validation=true AND matching trusted key
    //    authenticates the HMAC-SHA256 evidence, verifies the output blobs, imports local
    //    validation, and serves a validated remote hit!
    let c3_dir = tempfile::tempdir().unwrap();
    let c3_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_trusted_key("ci-prod-1", "attestation-secret-key-material")
        .with_trust_remote_validation(true)
        .with_require_signed_evidence(true)
        .with_allowed_platforms(vec!["linux-x86_64".to_owned()]);
    let exec3 = LocalExecutor::new(c3_dir.path().join(".anneal"))
        .unwrap()
        .admission(strict_admission)
        .with_remote_cache(c3_cfg);
    let r3 = exec3.execute(&action).unwrap();
    assert!(r3.success());
    assert!(r3.cache_hit && r3.remote_cache_hit);
    assert_eq!(r3.outputs.get("out"), Some(&remote_digest));
    assert!(exec3.store().actions().is_validated(&key, &stored).unwrap());
    let s3 = exec3.remote_cache_stats().unwrap();
    assert_eq!(s3.evidence_verified, 1);
    assert_eq!(s3.validations_imported, 1);

    // 4. Platform allowlist policy rejects disallowed platform even with valid signature!
    let c4_dir = tempfile::tempdir().unwrap();
    let c4_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_trusted_key("ci-prod-1", "attestation-secret-key-material")
        .with_trust_remote_validation(true)
        .with_allowed_platforms(vec!["linux-aarch64".to_owned()]);
    let exec4 = LocalExecutor::new(c4_dir.path().join(".anneal"))
        .unwrap()
        .admission(strict_admission)
        .with_remote_cache(c4_cfg);
    let r4 = exec4.execute(&action).unwrap();
    assert!(!r4.cache_hit && !r4.remote_cache_hit);
    assert!(!exec4.store().actions().is_validated(&key, &stored).unwrap());

    // 5. If the remote blob is tampered, consumer MUST NOT import validation even though
    //    the evidence signature itself is valid!
    server.state.corrupt_blobs.store(true, Ordering::SeqCst);
    let c5_dir = tempfile::tempdir().unwrap();
    let c5_cfg = RemoteCacheConfig::new(&server.base_url)
        .with_trusted_key("ci-prod-1", "attestation-secret-key-material")
        .with_trust_remote_validation(true);
    let exec5 = LocalExecutor::new(c5_dir.path().join(".anneal"))
        .unwrap()
        .admission(strict_admission)
        .with_remote_cache(c5_cfg);
    let r5 = exec5.execute(&action).unwrap();
    assert!(r5.success());
    assert!(!r5.cache_hit && !r5.remote_cache_hit);
    assert!(
        !exec5.store().actions().is_validated(&key, &stored).unwrap(),
        "validation must never be imported when remote output blob fails SHA-256 verification"
    );
}

#[test]
fn remote_download_enforces_hermetic_and_tier_policies() {
    let server = MockServer::start(None);
    let tmp = tempfile::tempdir().unwrap();
    let cas = Cas::open(tmp.path().join("cas")).unwrap();
    let digest = cas.put(b"warm-bytes").unwrap();
    server.put_raw(
        &format!("/blobs/{}", digest.to_hex()),
        b"warm-bytes".to_vec(),
    );

    let hermetic_cfg = anneal_core::Configuration::new(
        anneal_core::Platform::new("host", "host"),
        anneal_core::AxisValues {
            exec_mode: anneal_core::ExecMode::Hermetic,
            ..Default::default()
        },
    );
    let action = support::shell_action("herm", "true")
        .output("out", "out.txt")
        .configured(hermetic_cfg, Vec::new())
        .build();
    let key = action_digest(&action);

    // Seed remote with a warm_state=true entry claiming Enforced + Promotable.
    let warm_entry = anneal_store::serialize_entry(&StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: true,
        }),
    });
    server.put_raw(
        &format!("/actions/{}", key.to_hex()),
        warm_entry.into_bytes(),
    );

    let client = RemoteCache::new(RemoteCacheConfig::new(&server.base_url));
    assert!(
        client
            .fetch_action(&key, &action, &cas, false)
            .unwrap()
            .is_none(),
        "hermetic action must reject warm_state remote entry"
    );
    assert!(
        client
            .fetch_action(&key, &action, &cas, true)
            .unwrap()
            .is_none(),
        "require_enforced must reject warm_state remote entry"
    );

    // Seed remote with tier=None -> must always be rejected on download.
    let none_entry = anneal_store::serialize_entry(&StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), digest)]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::None,
            warm_state: false,
        }),
    });
    server.put_raw(
        &format!("/actions/{}", key.to_hex()),
        none_entry.into_bytes(),
    );
    assert!(
        client
            .fetch_action(&key, &action, &cas, false)
            .unwrap()
            .is_none(),
        "CacheTier::None remote entry must always be rejected"
    );
}
