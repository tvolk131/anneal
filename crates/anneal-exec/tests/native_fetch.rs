//! Native fixed-output fetch (§FOD): the executor downloads pinned blobs
//! in-process — no curl, no sandbox, no host trust configuration — verifies
//! them against the pin (fail closed), and caches by output. Exercised against
//! a local HTTP server, so these tests are hermetic.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;

use anneal_action::Action;
use anneal_core::Digest;
use anneal_exec::{ExecError, Executor, LocalExecutor};

/// Serve each canned response to one connection, in order, then stop. Returns
/// the base URL and a handle yielding how many connections were served.
fn serve(responses: Vec<Vec<u8>>) -> (String, thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let mut served = 0;
        for response in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request); // request content is irrelevant
            let _ = stream.write_all(&response);
            served += 1;
        }
        served
    });
    (format!("http://{addr}"), handle)
}

fn http_response(status: &str, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn fetch_action(name: &str, url: &str, expected: Digest) -> Action {
    Action::builder(name, Vec::<String>::new())
        .output("crate", PathBuf::from("blob.crate"))
        .platform_independent()
        .fetch(url, expected)
        .try_build()
        .unwrap()
}

#[test]
fn downloads_verifies_admits_to_cas_and_then_hits_without_network() {
    let body = b"crate bytes".to_vec();
    let expected = Digest::of(&body);
    let (base, server) = serve(vec![http_response("200 OK", &body)]);

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = fetch_action("fetch ok", &format!("{base}/x.crate"), expected);

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert!(!result.cache_hit);
    assert_eq!(result.outputs["crate"], expected);
    assert_eq!(exec.cas().get(&expected).unwrap().unwrap(), body);
    assert_eq!(server.join().unwrap(), 1);

    // Cached by output: the second execute never touches the network (the
    // server is gone) and reports a cache hit.
    let result = exec.execute(&action).unwrap();
    assert!(result.cache_hit);
    assert_eq!(result.outputs["crate"], expected);
}

#[test]
fn hash_mismatch_fails_closed() {
    let (base, _server) = serve(vec![http_response("200 OK", b"not what was pinned")]);
    let expected = Digest::of(b"what was pinned");

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = fetch_action("fetch mismatch", &format!("{base}/x.crate"), expected);

    match exec.execute(&action) {
        Err(ExecError::FixedOutputMismatch {
            expected: e,
            actual,
        }) => {
            assert_eq!(e, anneal_action::ExpectedHash::Sha256(expected));
            assert_eq!(
                actual,
                anneal_action::ExpectedHash::Sha256(Digest::of(b"not what was pinned"))
            );
        }
        other => panic!("expected FixedOutputMismatch, got {other:?}"),
    }
}

#[test]
fn transient_5xx_is_retried() {
    let body = b"eventually fine".to_vec();
    let expected = Digest::of(&body);
    let (base, server) = serve(vec![
        http_response("500 Internal Server Error", b"flake"),
        http_response("200 OK", &body),
    ]);

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = fetch_action("fetch retry", &format!("{base}/x.crate"), expected);

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(server.join().unwrap(), 2, "the 500 should be retried once");
}

#[test]
fn definitive_4xx_fails_without_retry() {
    let (base, server) = serve(vec![http_response("404 Not Found", b"missing")]);

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = fetch_action(
        "fetch missing",
        &format!("{base}/x.crate"),
        Digest::of(b"irrelevant"),
    );

    match exec.execute(&action) {
        Err(ExecError::Fetch { action, error }) => {
            assert_eq!(action, "fetch missing");
            let message = error.to_string();
            assert!(
                message.contains("after 1 attempt(s)"),
                "a 404 must not retry: {message}"
            );
        }
        other => panic!("expected ExecError::Fetch, got {other:?}"),
    }
    assert_eq!(server.join().unwrap(), 1);
}

/// The fetch contract is validated at build time: no command, no inputs, no
/// toolchains, exactly one output.
#[test]
fn builder_rejects_malformed_fetch_actions() {
    let expected = Digest::of(b"x");

    let with_command = Action::builder("bad", vec!["sh".to_owned()])
        .output("crate", PathBuf::from("out"))
        .fetch("http://localhost/x", expected)
        .try_build();
    assert!(with_command.is_err(), "a fetch declares no command");

    let no_outputs = Action::builder("bad", Vec::<String>::new())
        .fetch("http://localhost/x", expected)
        .try_build();
    assert!(no_outputs.is_err(), "a fetch pins exactly one output");

    let two_outputs = Action::builder("bad", Vec::<String>::new())
        .output("a", PathBuf::from("a"))
        .output("b", PathBuf::from("b"))
        .fetch("http://localhost/x", expected)
        .try_build();
    assert!(two_outputs.is_err(), "a fetch pins exactly one output");

    let with_input = Action::builder("bad", Vec::<String>::new())
        .source_input("src", PathBuf::from("src"), expected)
        .output("crate", PathBuf::from("out"))
        .fetch("http://localhost/x", expected)
        .try_build();
    assert!(with_input.is_err(), "a fetch has no inputs");
}

#[test]
fn sha512_native_fetch_verifies_caches_and_rejects_mismatch() {
    use anneal_core::Sha512Digest;

    let body = b"tarball bytes for sha512 sri test".to_vec();
    let expected = Sha512Digest::of(&body);
    let (base, server) = serve(vec![http_response("200 OK", &body)]);

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = Action::builder("fetch sha512", Vec::<String>::new())
        .output("tgz", PathBuf::from("pkg.tgz"))
        .fetch_sha512(format!("{base}/pkg.tgz"), expected)
        .try_build()
        .unwrap();

    let first = exec.execute(&action).unwrap();
    assert!(first.success());
    assert!(!first.cache_hit);
    let cas_digest = *first.outputs.get("tgz").unwrap();
    assert_eq!(exec.cas().get(&cas_digest).unwrap().unwrap(), body);
    assert_eq!(server.join().unwrap(), 1);

    // Second run hits the cache without contacting the server.
    let second = exec.execute(&action).unwrap();
    assert!(second.cache_hit);
    assert_eq!(second.outputs.get("tgz"), Some(&cas_digest));

    // Wrong SHA-512 pin fails closed.
    let (base2, _server2) = serve(vec![http_response("200 OK", b"tampered")]);
    let bad = Action::builder("fetch sha512 bad", Vec::<String>::new())
        .output("tgz", PathBuf::from("pkg.tgz"))
        .fetch_sha512(format!("{base2}/pkg.tgz"), expected)
        .try_build()
        .unwrap();
    match exec.execute(&bad) {
        Err(ExecError::FixedOutputMismatch {
            expected: anneal_action::ExpectedHash::Sha512(e),
            actual: anneal_action::ExpectedHash::Sha512(a),
        }) => {
            assert_eq!(e, expected);
            assert_eq!(a, Sha512Digest::of(b"tampered"));
        }
        other => panic!("expected Sha512 FixedOutputMismatch, got {other:?}"),
    }
}

#[test]
fn concurrent_pinned_downloads_retry_a_bad_producer_and_publish_once() {
    use anneal_core::Sha512Digest;
    use anneal_store::Store;
    use std::sync::Barrier;

    for sha512 in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bytes = b"the requested package";
        // Exactly two requests can succeed at the transport layer. The first
        // must fail verification. All but one of the rest must use the cache.
        let (base, server) = serve(vec![
            http_response("200 OK", b"bad package"),
            http_response("200 OK", bytes),
        ]);
        let start = Barrier::new(6);
        let results = thread::scope(|scope| {
            let workers: Vec<_> = (0..6)
                .map(|i| {
                    let store =
                        Store::open_split(root.join("store"), root.join(i.to_string())).unwrap();
                    let guard = store.lock().unwrap();
                    let exec = LocalExecutor::with_store_guard(store, guard);
                    let builder = Action::builder(format!("fetch {i}"), Vec::<String>::new());
                    let name = if sha512 {
                        "tgz".to_owned()
                    } else {
                        format!("crate{i}")
                    };
                    let action = if sha512 {
                        builder
                            .output(&name, "pkg.tgz")
                            .fetch_sha512(format!("{base}/pkg"), Sha512Digest::of(bytes))
                    } else {
                        // Different mirrors and logical output names share a CAS pin.
                        builder
                            .output(&name, "pkg.crate")
                            .fetch(format!("{base}/mirror{i}"), Digest::of(bytes))
                    }
                    .build();
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        let result = exec.execute(&action)?;
                        assert!(result.success() && !result.remote_cache_hit);
                        assert_eq!(result.outputs[&name], Digest::of(bytes));
                        assert_eq!(
                            exec.cas().get(&result.outputs[&name]).unwrap().unwrap(),
                            bytes
                        );
                        assert!(!exec.cas().has(&Digest::of(b"bad package")));
                        Ok::<_, ExecError>(result.cache_hit)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut counts = [0; 3];
        for result in results {
            match result {
                Err(ExecError::FixedOutputMismatch { .. }) => counts[0] += 1,
                Ok(false) => counts[1] += 1,
                Ok(true) => counts[2] += 1,
                Err(e) => panic!("unexpected fetch failure: {e}"),
            }
        }
        assert_eq!(counts, [1, 1, 4]);
        assert_eq!(server.join().unwrap(), 2);
    }
}

#[test]
fn cargo_home_archive_is_a_verified_independent_local_hit() {
    // Set Cargo's home in a subprocess so parallel tests keep their environment.
    if std::env::var_os("ANNEAL_TEST_CRATE_IMPORT").is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cargo_home_archive_is_a_verified_independent_local_hit",
            ])
            .env("CARGO_HOME", tmp.path())
            .env("ANNEAL_TEST_CRATE_IMPORT", "1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env_remove("NO_PROXY")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let home = PathBuf::from(std::env::var_os("CARGO_HOME").unwrap());
    let cache = home.join("registry/cache/index.crates.io-1949cf8c6b5b557f");
    std::fs::create_dir_all(&cache).unwrap();
    let path = cache.join("probe-1.0.0.crate");
    let body = b"local bytes";
    std::fs::write(&path, body).unwrap();
    let pin = Digest::of(body);
    let exec = LocalExecutor::new(home.join("store")).unwrap();
    let action = fetch_action(
        "local crate",
        "https://static.crates.io/crates/probe/probe-1.0.0.crate",
        pin,
    );
    let result = exec.execute(&action).unwrap();
    assert!(result.success() && result.cache_hit && !result.remote_cache_hit);
    assert!(result.provenance.is_none());
    assert_eq!(result.outputs["crate"], pin);
    assert_eq!(std::fs::read(&path).unwrap(), body);
    std::fs::write(path, b"changed").unwrap();
    assert_eq!(exec.cas().get(&pin).unwrap().unwrap(), body);
}
