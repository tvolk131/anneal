//! End-to-end tests for `anneal cache serve` conflict detection & durable
//! quarantine across live server restarts, `--max-bytes` LRU eviction,
//! concurrent conflicting uploads, and `RemoteCache` client propagation.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use anneal_action::{action_digest, Action};
use anneal_core::Digest;
use anneal_exec::{RemoteCache, RemoteCacheConfig};
use anneal_store::{
    parse_quarantine, serialize_entry, ActionCache, CacheTier, EnforcementGrade, Provenance, Store,
    StoredResult,
};

struct LiveCacheServer {
    url: String,
    child: Child,
}

impl LiveCacheServer {
    fn start(dir: &Path, max_bytes: Option<&str>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        cmd.args([
            "cache",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--dir",
            dir.to_str().unwrap(),
        ]);
        if let Some(limit) = max_bytes {
            cmd.args(["--max-bytes", limit]);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn anneal cache serve");

        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).expect("read listen line");
        let url = line
            .split_whitespace()
            .find(|tok| tok.starts_with("http://127.0.0.1:"))
            .unwrap_or_else(|| panic!("expected listening URL in: {line:?}"))
            .to_owned();
        LiveCacheServer { url, child }
    }
}

impl Drop for LiveCacheServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn stored_entry(payload: &[u8], tier: CacheTier) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs: BTreeMap::from([("out".to_owned(), Digest::of(payload))]),
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier,
            warm_state: false,
        }),
    }
}

#[test]
fn cache_serve_quarantines_conflicts_across_eviction_and_restart_and_propagates_to_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let server_dir = tmp.path().join("cache-server");
    let server = LiveCacheServer::start(&server_dir, None);
    let agent = http_agent();

    let action = Action::builder("compile", ["./tool"])
        .output("out", "out.txt")
        .build();
    let key = action_digest(&action);
    let url = format!("{}/actions/{}", server.url, key.to_hex());
    let other_ns_url = format!("{}/ns-b/actions/{}", server.url, key.to_hex());

    let store_a = Store::open(tmp.path().join("ws-a/.anneal")).unwrap();
    let d_a = store_a.cas().put(b"output-alpha").unwrap();
    let r_a = stored_entry(b"output-alpha", CacheTier::Promotable);
    assert_eq!(r_a.outputs["out"], d_a);

    // 1. Producer A uploads promotable entry cleanly; identical upload with different provenance succeeds.
    let client_a = RemoteCache::new(RemoteCacheConfig::new(&server.url))
        .with_local_actions(store_a.actions().clone());
    assert!(client_a
        .upload_action(&key, &action, &r_a, store_a.cas())
        .unwrap());
    let r_a_local = stored_entry(b"output-alpha", CacheTier::Local);
    assert_eq!(
        agent
            .put(&url)
            .send(serialize_entry(&r_a_local).as_bytes())
            .unwrap()
            .status(),
        200
    );

    // 2. Producer B uploads conflicting output -> server quarantines (409) & client mirrors locally.
    let store_b = Store::open(tmp.path().join("ws-b/.anneal")).unwrap();
    let _d_b = store_b.cas().put(b"output-beta").unwrap();
    let r_b = stored_entry(b"output-beta", CacheTier::Promotable);
    let client_b = RemoteCache::new(RemoteCacheConfig::new(&server.url))
        .with_local_actions(store_b.actions().clone());
    let err = client_b
        .upload_action(&key, &action, &r_b, store_b.cas())
        .unwrap_err();
    assert!(err.contains(&key.to_hex()), "got: {err}");
    assert!(store_b.actions().is_quarantined(&key).unwrap());
    let mirrored = store_b.actions().quarantine_record(&key).unwrap().unwrap();
    assert_eq!(
        mirrored.existing.outputs["out"],
        Digest::of(b"output-alpha")
    );
    assert_eq!(
        mirrored.conflicting.outputs["out"],
        Digest::of(b"output-beta")
    );

    // 3. Subsequent GET, HEAD, and PUT on server all return 409 Conflict with X-Anneal-Quarantined.
    let mut get_q = agent.get(&url).call().unwrap();
    assert_eq!(get_q.status(), 409);
    assert_eq!(
        get_q
            .headers()
            .get("x-anneal-quarantined")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let rec = parse_quarantine(&get_q.body_mut().read_to_string().unwrap()).unwrap();
    assert_eq!(rec.key, key);
    assert_eq!(agent.head(&url).call().unwrap().status(), 409);
    assert_eq!(
        agent
            .put(&url)
            .send(serialize_entry(&r_a).as_bytes())
            .unwrap()
            .status(),
        409
    );

    // 4. Another namespace is isolated.
    assert_eq!(
        agent
            .put(&other_ns_url)
            .send(serialize_entry(&r_a).as_bytes())
            .unwrap()
            .status(),
        200
    );
    assert_eq!(agent.get(&other_ns_url).call().unwrap().status(), 200);
    assert_eq!(agent.get(&url).call().unwrap().status(), 409);

    // 5. Restart the live `anneal cache serve` process with `--max-bytes 1B` over
    //    the same directory. Trigger LRU eviction via a write in `ns-b`; active
    //    entries are evicted while the durable quarantine record survives!
    drop(server);
    let restarted = LiveCacheServer::start(&server_dir, Some("1B"));
    let restarted_url = format!("{}/actions/{}", restarted.url, key.to_hex());
    let restarted_other_ns = format!("{}/ns-b/actions/{}", restarted.url, key.to_hex());
    assert_eq!(agent.get(&restarted_url).call().unwrap().status(), 409);
    assert_eq!(agent.head(&restarted_url).call().unwrap().status(), 409);
    assert_eq!(
        agent
            .put(&restarted_url)
            .send(serialize_entry(&r_a).as_bytes())
            .unwrap()
            .status(),
        409
    );
    // Trigger eviction with a write in `ns-b`; active entries evict, quarantine persists!
    let evict_trigger = format!(
        "{}/ns-b/actions/{}",
        restarted.url,
        Digest::of(b"evict-trigger").to_hex()
    );
    assert_eq!(
        agent
            .put(&evict_trigger)
            .send(serialize_entry(&r_a).as_bytes())
            .unwrap()
            .status(),
        200
    );
    assert_eq!(agent.get(&restarted_other_ns).call().unwrap().status(), 404);
    assert_eq!(agent.get(&restarted_url).call().unwrap().status(), 409);

    // 6. Fresh consumer C attempts fetch_action -> refused with key diagnostic, 0 blobs fetched, mirrored locally.
    let store_c = Store::open(tmp.path().join("ws-c/.anneal")).unwrap();
    let client_c = RemoteCache::new(RemoteCacheConfig::new(&restarted.url))
        .with_local_actions(store_c.actions().clone());
    let fetch_err = client_c
        .fetch_action(&key, &action, store_c.cas(), false)
        .unwrap_err();
    assert!(fetch_err.contains(&key.to_hex()), "got: {fetch_err}");
    assert!(!store_c.cas().has(&d_a));
    assert!(store_c.actions().is_quarantined(&key).unwrap());

    // Local reopen of C's ActionCache still denies fetch/upload.
    let reopened_c = ActionCache::open(store_c.store_root().join("actions")).unwrap();
    assert!(reopened_c.is_quarantined(&key).unwrap());

    // 7. Concurrent differing PUTs against a live server (without 1B eviction) quarantine cleanly.
    drop(restarted);
    let race_server = LiveCacheServer::start(&server_dir, None);
    let race_key = Digest::of(b"live-server-concurrent-race");
    let race_url = format!("{}/actions/{}", race_server.url, race_key.to_hex());
    let body_1 = serialize_entry(&stored_entry(b"race-1", CacheTier::Promotable));
    let body_2 = serialize_entry(&stored_entry(b"race-2", CacheTier::Promotable));
    let barrier = Arc::new(Barrier::new(8));
    let statuses: Vec<u16> = thread::scope(|scope| {
        let mut handles = Vec::new();
        for idx in 0..8 {
            let race_url = race_url.clone();
            let body = if idx % 2 == 0 {
                body_1.clone()
            } else {
                body_2.clone()
            };
            let barrier = Arc::clone(&barrier);
            handles.push(scope.spawn(move || {
                let a = http_agent();
                barrier.wait();
                a.put(&race_url)
                    .send(body.as_bytes())
                    .unwrap()
                    .status()
                    .as_u16()
            }));
        }
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(statuses.contains(&200), "got {statuses:?}");
    assert!(statuses.contains(&409), "got {statuses:?}");
    let mut race_get = agent.get(&race_url).call().unwrap();
    assert_eq!(race_get.status(), 409);
    let race_rec = parse_quarantine(&race_get.body_mut().read_to_string().unwrap()).unwrap();
    let pair = (
        race_rec.existing.outputs["out"],
        race_rec.conflicting.outputs["out"],
    );
    assert!(
        pair == (Digest::of(b"race-1"), Digest::of(b"race-2"))
            || pair == (Digest::of(b"race-2"), Digest::of(b"race-1"))
    );
}
