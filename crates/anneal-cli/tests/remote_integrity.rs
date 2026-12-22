//! End-to-end server + client integrity, repair, tampering, quarantine, and
//! cross-machine provenance/assurance trust-boundary tests against live
//! `anneal cache serve` processes.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anneal_action::{action_digest, Action, ActionBuilder, Toolchain};
use anneal_core::Digest;
use anneal_exec::{Admission, Executor, LocalExecutor, RemoteCache, RemoteCacheConfig};
use anneal_store::assurance::Minimum;
use anneal_store::{
    parse_quarantine, serialize_entry, CacheTier, EnforcementGrade, Provenance, Store, StoredResult,
};

struct LiveCacheServer {
    url: String,
    child: Child,
}

impl LiveCacheServer {
    fn start(
        dir: &Path,
        bearer_token: Option<&str>,
        read_only: bool,
        max_bytes: Option<&str>,
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        cmd.args([
            "cache",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--dir",
            dir.to_str().unwrap(),
        ]);
        if let Some(tok) = bearer_token {
            cmd.args(["--bearer-token", tok]);
        }
        if read_only {
            cmd.arg("--read-only");
        }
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

fn server_blob_path(server_dir: &Path, ns: Option<&str>, digest: &Digest) -> PathBuf {
    let hex = digest.to_hex();
    let shard = &hex[..2];
    match ns {
        Some(n) => server_dir
            .join("ns")
            .join(n)
            .join("blobs")
            .join(shard)
            .join(hex),
        None => server_dir
            .join("default")
            .join("blobs")
            .join(shard)
            .join(hex),
    }
}

fn server_action_path(server_dir: &Path, ns: Option<&str>, key: &Digest) -> PathBuf {
    let hex = key.to_hex();
    let (shard, rest) = hex.split_at(2);
    match ns {
        Some(n) => server_dir
            .join("ns")
            .join(n)
            .join("actions")
            .join(shard)
            .join(rest),
        None => server_dir
            .join("default")
            .join("actions")
            .join(shard)
            .join(rest),
    }
}

fn server_evidence_path(server_dir: &Path, ns: Option<&str>, key: &Digest) -> PathBuf {
    let hex = key.to_hex();
    let shard = &hex[..2];
    match ns {
        Some(n) => server_dir
            .join("ns")
            .join(n)
            .join("evidence")
            .join(shard)
            .join(hex),
        None => server_dir
            .join("default")
            .join("evidence")
            .join(shard)
            .join(hex),
    }
}

fn cas_blob_path(store: &Store, digest: &Digest) -> PathBuf {
    let hex = digest.to_hex();
    store
        .store_root()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..])
}

fn shell_action(name: &str, script: &str) -> ActionBuilder {
    let sh = ["/bin/sh", "/usr/bin/sh", "/bin/bash"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .expect("POSIX shell");
    let bin_dirs: Vec<PathBuf> = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .collect();
    let roots: Vec<PathBuf> = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
        "/libexec",
    ]
    .iter()
    .map(PathBuf::from)
    .filter(|p| p.exists())
    .collect();
    let path_env = bin_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    let tc = Toolchain::new(
        "test-system-runtime",
        format!("shell={}", sh.display()),
        bin_dirs,
        roots,
    )
    .unwrap();
    Action::builder(
        name,
        [
            sh.to_string_lossy().into_owned(),
            "-c".into(),
            script.into(),
        ],
    )
    .toolchain(tc)
    .env("PATH", path_env)
}

fn promotable_result(outputs: BTreeMap<String, Digest>) -> StoredResult {
    StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs,
        provenance: Some(Provenance {
            platform: "linux-x86_64".to_owned(),
            grade: EnforcementGrade::Enforced,
            tier: CacheTier::Promotable,
            warm_state: false,
        }),
    }
}

#[test]
fn live_server_detects_and_repairs_corrupt_server_and_local_blobs_including_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let server_dir = tmp.path().join("cache-server");
    let server = LiveCacheServer::start(&server_dir, Some("srv-bearer-secret"), false, None);

    // Producer builds a file + multi-file tree artifact and uploads it to live server.
    let producer_store = Store::open(tmp.path().join("producer/.anneal")).unwrap();
    let file_bytes = b"binary-artifact-v1";
    let file_digest = producer_store.cas().put(file_bytes).unwrap();

    let tree_src = tmp.path().join("dist-src");
    fs::create_dir_all(tree_src.join("sub")).unwrap();
    let child_bytes = b"export const answer = 42;\n";
    fs::write(tree_src.join("sub/mod.js"), child_bytes).unwrap();
    let tree_digest = anneal_snapshot::tree::capture(producer_store.cas(), &tree_src).unwrap();
    let child_digest = Digest::of(child_bytes);

    let action = shell_action("bundle", "exit 99")
        .output("bin", "out.bin")
        .output_tree("dist", "dist")
        .build();
    let key = action_digest(&action);
    let stored = promotable_result(BTreeMap::from([
        ("bin".to_owned(), file_digest),
        ("dist".to_owned(), tree_digest),
    ]));

    let mut cfg = RemoteCacheConfig::new(&server.url);
    cfg.namespace = Some("team-a".to_owned());
    cfg.bearer_token = Some("srv-bearer-secret".to_owned());

    let producer =
        RemoteCache::new(cfg.clone()).with_local_actions(producer_store.actions().clone());
    assert!(producer
        .upload_action(&key, &action, &stored, producer_store.cas())
        .unwrap());
    assert!(producer.verify_remote_blob(&file_digest).unwrap());
    assert!(producer.verify_remote_blob(&tree_digest).unwrap());
    assert!(producer.verify_remote_blob(&child_digest).unwrap());

    // 1. Tamper with the tree child blob on SERVER disk!
    let server_child = server_blob_path(&server_dir, Some("team-a"), &child_digest);
    assert!(server_child.is_file());
    fs::write(&server_child, b"SERVER-DISK-CORRUPTION").unwrap();

    // Consumer attempts fetch -> server verifies on GET, detects corruption, purges it, returns 404!
    let consumer_store = Store::open(tmp.path().join("consumer-1/.anneal")).unwrap();
    let consumer =
        RemoteCache::new(cfg.clone()).with_local_actions(consumer_store.actions().clone());
    let miss = consumer
        .fetch_action(&key, &action, consumer_store.cas(), true)
        .unwrap();
    assert!(
        miss.is_none(),
        "corrupt server tree child blob must never serve as a hit"
    );
    assert!(
        !consumer_store.cas().has(&child_digest),
        "corrupt server bytes must never enter consumer CAS"
    );
    assert!(
        !server_child.exists(),
        "rw server must purge corrupt blob on GET"
    );
    assert!(consumer.stats().corrupt_remote_blobs >= 1);

    // 2. Healthy producer re-uploads -> repairs the missing/purged tree child blob on server,
    //    while skipping already-verified blobs via verified HEAD!
    let producer2 =
        RemoteCache::new(cfg.clone()).with_local_actions(producer_store.actions().clone());
    assert!(producer2
        .upload_action(&key, &action, &stored, producer_store.cas())
        .unwrap());
    assert_eq!(
        producer2.stats().blob_uploads,
        1,
        "only the purged tree child blob should be re-uploaded; intact verified blobs skip via verified HEAD"
    );
    assert!(producer2.verify_remote_blob(&child_digest).unwrap());

    // 3. Tamper with the top-level file blob on SERVER disk and repair DIRECTLY via producer upload
    //    (proving HEAD also verifies on disk, purges corruption, and triggers PUT repair!).
    let server_file = server_blob_path(&server_dir, Some("team-a"), &file_digest);
    fs::write(&server_file, b"TAMPERED-BEFORE-HEAD").unwrap();
    let repair_producer = RemoteCache::new(cfg.clone());
    assert!(
        repair_producer
            .upload_blob(producer_store.cas(), &file_digest)
            .unwrap(),
        "HEAD must detect server corruption and trigger verified PUT repair"
    );
    assert_eq!(repair_producer.stats().corrupt_remote_blobs, 1);
    assert_eq!(repair_producer.stats().remote_blobs_repaired, 1);
    assert_eq!(fs::read(&server_file).unwrap(), file_bytes);

    // 4. Fresh consumer now downloads cleanly; then tamper with LOCAL tree child blob & manifest
    //    in consumer CAS and prove fetch_action repairs BOTH corrupt local copies from server!
    let consumer2_store = Store::open(tmp.path().join("consumer-2/.anneal")).unwrap();
    let consumer2 =
        RemoteCache::new(cfg.clone()).with_local_actions(consumer2_store.actions().clone());
    assert!(consumer2
        .fetch_action(&key, &action, consumer2_store.cas(), true)
        .unwrap()
        .is_some());

    fs::write(
        cas_blob_path(&consumer2_store, &tree_digest),
        b"LOCAL-CORRUPT-MANIFEST",
    )
    .unwrap();
    fs::write(
        cas_blob_path(&consumer2_store, &child_digest),
        b"LOCAL-CORRUPT-CHILD",
    )
    .unwrap();

    let consumer2_repair =
        RemoteCache::new(cfg.clone()).with_local_actions(consumer2_store.actions().clone());
    let repaired = consumer2_repair
        .fetch_action(&key, &action, consumer2_store.cas(), true)
        .unwrap()
        .expect("server must repair corrupt local tree manifest and child blob");
    assert_eq!(repaired.outputs, stored.outputs);
    consumer2_store.cas().verify_blob(&file_digest).unwrap();
    consumer2_store.cas().verify_blob(&tree_digest).unwrap();
    consumer2_store.cas().verify_blob(&child_digest).unwrap();
    assert_eq!(consumer2_repair.stats().corrupt_local_blobs, 2);
    assert_eq!(consumer2_repair.stats().local_blobs_repaired, 2);
    assert_eq!(consumer2_repair.stats().local_blobs_verified, 1);

    // 5. Corrupt active action entry on server disk (non-quarantined) is purged on GET
    //    and repaired by the next PUT!
    let server_action = server_action_path(&server_dir, Some("team-a"), &key);
    fs::write(&server_action, b"NOT-A-VALID-ACTION-ENTRY\x00\xff").unwrap();
    let agent = http_agent();
    let action_url = format!("{}/team-a/actions/{}", server.url, key.to_hex());
    let bad_get = agent
        .get(&action_url)
        .header("Authorization", "Bearer srv-bearer-secret")
        .call()
        .unwrap();
    assert_eq!(bad_get.status(), 404);
    assert_eq!(
        bad_get
            .headers()
            .get("x-anneal-integrity")
            .and_then(|v| v.to_str().ok()),
        Some("corrupt-purged")
    );
    assert!(producer
        .upload_action(&key, &action, &stored, producer_store.cas())
        .unwrap());
    let fixed_get = agent
        .get(&action_url)
        .header("Authorization", "Bearer srv-bearer-secret")
        .call()
        .unwrap();
    assert_eq!(fixed_get.status(), 200);

    // 6. Restart server in --read-only mode with a tampered blob and a symlinked blob:
    //    both must fail closed (500) and NEVER serve 200 or leak target file bytes!
    drop(server);
    fs::write(&server_file, b"RO-TAMPERED-BLOB").unwrap();
    let secret_outside = tmp.path().join("host-secret.txt");
    fs::write(&secret_outside, b"TOP-SECRET-HOST-FILE").unwrap();
    let symlink_digest = Digest::of(b"TOP-SECRET-HOST-FILE");
    let symlink_blob_path = server_blob_path(&server_dir, Some("team-a"), &symlink_digest);
    fs::create_dir_all(symlink_blob_path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&secret_outside, &symlink_blob_path).unwrap();

    let ro_server = LiveCacheServer::start(&server_dir, Some("srv-bearer-secret"), true, None);
    let ro_file_url = format!("{}/team-a/blobs/{}", ro_server.url, file_digest.to_hex());
    let ro_resp = agent
        .get(&ro_file_url)
        .header("Authorization", "Bearer srv-bearer-secret")
        .call()
        .unwrap();
    assert_eq!(ro_resp.status(), 500);
    assert_eq!(
        ro_resp
            .headers()
            .get("x-anneal-integrity")
            .and_then(|v| v.to_str().ok()),
        Some("corrupt")
    );
    assert_eq!(
        agent
            .head(&ro_file_url)
            .header("Authorization", "Bearer srv-bearer-secret")
            .call()
            .unwrap()
            .status(),
        500
    );

    let symlink_url = format!("{}/team-a/blobs/{}", ro_server.url, symlink_digest.to_hex());
    let mut sym_resp = agent
        .get(&symlink_url)
        .header("Authorization", "Bearer srv-bearer-secret")
        .call()
        .unwrap();
    assert_eq!(
        sym_resp.status(),
        500,
        "server must refuse to follow blob symlinks"
    );
    let sym_body = sym_resp.body_mut().read_to_string().unwrap();
    assert!(!sym_body.contains("TOP-SECRET-HOST-FILE"));
}

#[test]
fn live_server_cross_machine_evidence_trust_boundaries_quarantine_and_secret_hygiene() {
    let tmp = tempfile::tempdir().unwrap();
    let server_dir = tmp.path().join("cache-server");
    let bearer = "transport-bearer-secret-never-attest";
    let signing_secret = "hmac-attestation-secret-key-v1";
    let server = LiveCacheServer::start(&server_dir, Some(bearer), false, None);

    let producer_store = Store::open(tmp.path().join("producer/.anneal")).unwrap();
    let action = shell_action("compile", "printf local > out.txt")
        .output("out", "out.txt")
        .build();
    let key = action_digest(&action);
    let out_digest = producer_store
        .cas()
        .put(b"replicated-remote-output")
        .unwrap();
    let stored = promotable_result(BTreeMap::from([("out".to_owned(), out_digest)]));
    producer_store
        .actions()
        .record_validation(&key, &stored, 2)
        .unwrap();

    // Producer uploads blob + action + signed evidence.
    let mut prod_cfg = RemoteCacheConfig::new(&server.url)
        .with_producer_id("ci-linux-builder-7")
        .with_execution_policy("standard")
        .with_signing_key("ci-signing-key-1", signing_secret);
    prod_cfg.bearer_token = Some(bearer.to_owned());
    let producer = RemoteCache::new(prod_cfg).with_local_actions(producer_store.actions().clone());
    assert!(producer
        .upload_action(&key, &action, &stored, producer_store.cas())
        .unwrap());
    assert_eq!(producer.stats().evidence_uploads, 1);

    // Server disk evidence file must NEVER contain bearer token or HMAC signing secret!
    let ev_disk = server_evidence_path(&server_dir, None, &key);
    let ev_text = fs::read_to_string(&ev_disk).unwrap();
    assert!(
        !ev_text.contains(bearer),
        "bearer token leaked to server evidence!"
    );
    assert!(
        !ev_text.contains(signing_secret),
        "signing secret leaked to server evidence!"
    );
    assert!(ev_text.contains("producer ci-linux-builder-7"));
    assert!(ev_text.contains("sig_key_id ci-signing-key-1"));

    // 1. Untrusted consumer (no trusted key) inspects evidence -> explicitly marked "untrusted".
    let mut untrusted_cfg = RemoteCacheConfig::new(&server.url);
    untrusted_cfg.bearer_token = Some(bearer.to_owned());
    let untrusted_client = RemoteCache::new(untrusted_cfg.clone());
    let report = untrusted_client
        .fetch_evidence_json(&key, &stored)
        .unwrap()
        .unwrap();
    assert_eq!(report["trust"], "untrusted");
    assert_eq!(report["signature_present"], true);
    assert_eq!(report["signature_valid"], false);
    assert_eq!(report["matches_result"], true);
    assert_eq!(report["replicates"], 2);
    assert!(!report.to_string().contains(bearer));
    assert!(!report.to_string().contains(signing_secret));

    // 2. Bearer token MUST NOT be accepted as an attestation signing key!
    let mut bearer_as_key_cfg = RemoteCacheConfig::new(&server.url)
        .with_trusted_key("ci-signing-key-1", bearer)
        .with_trust_remote_validation(true);
    bearer_as_key_cfg.bearer_token = Some(bearer.to_owned());
    let strict = Admission {
        local: Minimum::Validated,
        remote: Minimum::Validated,
        sample_percent: 0,
        quarantine_family: false,
    };
    let exec_wrong_key = LocalExecutor::new(tmp.path().join("consumer-wrong/.anneal"))
        .unwrap()
        .admission(strict)
        .with_remote_cache(bearer_as_key_cfg);
    let r_wrong = exec_wrong_key.execute(&action).unwrap();
    assert!(!r_wrong.remote_cache_hit);
    assert!(!exec_wrong_key
        .store()
        .actions()
        .is_validated(&key, &stored)
        .unwrap());

    // 3. Trusted consumer with explicit trust_remote_validation=true authenticates evidence,
    //    verifies blobs, imports local validation, and serves a Validated remote hit!
    let mut trusted_cfg = RemoteCacheConfig::new(&server.url)
        .with_trusted_key("ci-signing-key-1", signing_secret)
        .with_trust_remote_validation(true)
        .with_require_signed_evidence(true);
    trusted_cfg.bearer_token = Some(bearer.to_owned());
    let exec_trusted = LocalExecutor::new(tmp.path().join("consumer-trusted/.anneal"))
        .unwrap()
        .admission(strict)
        .with_remote_cache(trusted_cfg.clone());
    let r_trusted = exec_trusted.execute(&action).unwrap();
    assert!(r_trusted.success());
    assert!(r_trusted.cache_hit && r_trusted.remote_cache_hit);
    assert_eq!(r_trusted.outputs.get("out"), Some(&out_digest));
    assert!(exec_trusted
        .store()
        .actions()
        .is_validated(&key, &stored)
        .unwrap());

    // 4. Tamper with evidence on server disk (bump replicates 2 -> 9 without valid MAC):
    //    format is still structurally valid so server serves it, but consumer MUST reject the
    //    tampered MAC and MUST NOT upgrade local validation!
    fs::write(&ev_disk, ev_text.replace("replicates 2", "replicates 9")).unwrap();
    let exec_tampered = LocalExecutor::new(tmp.path().join("consumer-tampered/.anneal"))
        .unwrap()
        .admission(strict)
        .with_remote_cache(trusted_cfg.clone());
    let r_tampered = exec_tampered.execute(&action).unwrap();
    assert!(!r_tampered.remote_cache_hit);
    assert!(!exec_tampered
        .store()
        .actions()
        .is_validated(&key, &stored)
        .unwrap());
    assert!(
        exec_tampered
            .remote_cache_stats()
            .unwrap()
            .evidence_rejected
            >= 1
    );

    // 5. Corrupt evidence syntax on server disk -> server purges it on GET (404 + corrupt-purged).
    fs::write(&ev_disk, b"garbage-corrupt-evidence\n").unwrap();
    let agent = http_agent();
    let ev_url = format!("{}/evidence/{}", server.url, key.to_hex());
    let bad_ev = agent
        .get(&ev_url)
        .header("Authorization", &format!("Bearer {bearer}"))
        .call()
        .unwrap();
    assert_eq!(bad_ev.status(), 404);
    assert_eq!(
        bad_ev
            .headers()
            .get("x-anneal-integrity")
            .and_then(|v| v.to_str().ok()),
        Some("corrupt-purged")
    );

    // 6. Uploading CONFLICTING evidence for `key` triggers durable server quarantine (409)!
    let conflicting_out = producer_store.cas().put(b"divergent-evil-output").unwrap();
    let conflicting_result =
        promotable_result(BTreeMap::from([("out".to_owned(), conflicting_out)]));
    let mut conflict_client_cfg =
        RemoteCacheConfig::new(&server.url).with_signing_key("ci-signing-key-1", signing_secret);
    conflict_client_cfg.bearer_token = Some(bearer.to_owned());
    let conflict_store = Store::open(tmp.path().join("conflict-client/.anneal")).unwrap();
    let conflict_client =
        RemoteCache::new(conflict_client_cfg).with_local_actions(conflict_store.actions().clone());
    let err = conflict_client
        .upload_evidence(&key, &action, &conflicting_result, 2)
        .unwrap_err();
    assert!(err.contains(&key.to_hex()), "got: {err}");
    assert!(conflict_store.actions().is_quarantined(&key).unwrap());

    // Subsequent GET/HEAD on BOTH /actions/<key> and /evidence/<key> return 409 Conflict!
    let action_url = format!("{}/actions/{}", server.url, key.to_hex());
    for url in [&action_url, &ev_url] {
        let mut g = agent
            .get(url)
            .header("Authorization", &format!("Bearer {bearer}"))
            .call()
            .unwrap();
        assert_eq!(
            g.status(),
            409,
            "GET {url} must return 409 when quarantined"
        );
        assert_eq!(
            g.headers()
                .get("x-anneal-quarantined")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let rec = parse_quarantine(&g.body_mut().read_to_string().unwrap()).unwrap();
        assert_eq!(rec.key, key);
        assert_eq!(
            agent
                .head(url)
                .header("Authorization", &format!("Bearer {bearer}"))
                .call()
                .unwrap()
                .status(),
            409
        );
    }

    // 7. Quarantine survives server restart + aggressive `--max-bytes 1B` LRU eviction!
    drop(server);
    let restarted = LiveCacheServer::start(&server_dir, Some(bearer), false, Some("1B"));
    let other_key = Digest::of(b"evict-me-key");
    let other_url = format!("{}/actions/{}", restarted.url, other_key.to_hex());
    assert_eq!(
        agent
            .put(&other_url)
            .header("Authorization", &format!("Bearer {bearer}"))
            .send(serialize_entry(&stored).as_bytes())
            .unwrap()
            .status(),
        200
    );
    let restarted_ev_url = format!("{}/evidence/{}", restarted.url, key.to_hex());
    let restarted_action_url = format!("{}/actions/{}", restarted.url, key.to_hex());
    assert_eq!(
        agent
            .get(&restarted_action_url)
            .header("Authorization", &format!("Bearer {bearer}"))
            .call()
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        agent
            .get(&restarted_ev_url)
            .header("Authorization", &format!("Bearer {bearer}"))
            .call()
            .unwrap()
            .status(),
        409
    );

    // 8. Even a consumer with trust_remote_validation=true MUST refuse quarantined key
    //    and mirror quarantine locally!
    let mut post_q_cfg = RemoteCacheConfig::new(&restarted.url)
        .with_trusted_key("ci-signing-key-1", signing_secret)
        .with_trust_remote_validation(true);
    post_q_cfg.bearer_token = Some(bearer.to_owned());
    let post_q_store = Store::open(tmp.path().join("consumer-post-q/.anneal")).unwrap();
    let post_q_client =
        RemoteCache::new(post_q_cfg).with_local_actions(post_q_store.actions().clone());
    assert!(post_q_client
        .fetch_action(&key, &action, post_q_store.cas(), true)
        .is_err());
    assert!(post_q_store.actions().is_quarantined(&key).unwrap());
    assert!(!post_q_store.actions().is_validated(&key, &stored).unwrap());
}

#[test]
fn live_server_rejects_bad_auth_without_leaking_tokens_and_preserves_backward_compat() {
    let tmp = tempfile::tempdir().unwrap();
    let server_dir = tmp.path().join("cache-server");
    let bearer = "super-secret-bearer-token-42";
    let server = LiveCacheServer::start(&server_dir, Some(bearer), false, None);
    let agent = http_agent();

    // /healthz stays unauthenticated for liveness probes.
    assert_eq!(
        agent
            .get(&format!("{}/healthz", server.url))
            .call()
            .unwrap()
            .status(),
        200
    );

    // Wrong bearer token returns 401 and never echoes or leaks the expected token.
    let key = Digest::of(b"auth-check-key");
    let url = format!("{}/actions/{}", server.url, key.to_hex());
    let mut unauth = agent
        .get(&url)
        .header("Authorization", "Bearer wrong-token")
        .call()
        .unwrap();
    assert_eq!(unauth.status(), 401);
    let body = unauth.body_mut().read_to_string().unwrap();
    assert!(!body.contains(bearer));
    assert!(!body.contains("wrong-token"));

    // Client error messages also redact bearer tokens, URL credentials, and query secrets.
    let bad_store = Store::open(tmp.path().join("bad-client/.anneal")).unwrap();
    let mut wrong_tok_cfg = RemoteCacheConfig::new(&server.url);
    wrong_tok_cfg.bearer_token = Some("client-bearer-secret".to_owned());
    let wrong_tok_client = RemoteCache::new(wrong_tok_cfg);
    let err401 = wrong_tok_client
        .fetch_blob(bad_store.cas(), &key)
        .unwrap_err();
    assert!(
        err401.contains("401"),
        "expected HTTP 401 error, got: {err401}"
    );
    assert!(
        !err401.contains("client-bearer-secret"),
        "leaked bearer token: {err401}"
    );

    let mut bad_url_cfg =
        RemoteCacheConfig::new("http://user:url-secret-pass@127.0.0.1:1/cache?sig=query-secret");
    bad_url_cfg.bearer_token = Some("client-bearer-secret".to_owned());
    let bad_url_client = RemoteCache::new(bad_url_cfg);
    let err_conn = bad_url_client
        .fetch_blob(bad_store.cas(), &key)
        .unwrap_err();
    assert!(
        !err_conn.contains("url-secret-pass"),
        "leaked URL password: {err_conn}"
    );
    assert!(
        !err_conn.contains("query-secret"),
        "leaked query secret: {err_conn}"
    );
    assert!(
        !err_conn.contains("client-bearer-secret"),
        "leaked bearer token: {err_conn}"
    );
}
