//! Phase 1 exit criterion: hand the kernel a hand-written action → get a sandboxed,
//! content-addressed, cached result; re-running the identical action is a cache hit
//! with no re-execution.

use std::collections::BTreeMap;

use anneal_action::{Action, CachePolicy};
use anneal_core::Digest;
use anneal_exec::{Executor, LocalExecutor};

mod support;

/// An action that reads a declared input and writes a transformed declared output.
fn copy_upper_action(input_digest: Digest) -> Action {
    support::shell_action(
        "upcase",
        // Read the materialized input, uppercase it, write the declared output.
        "tr a-z A-Z < in.txt > out.txt",
    )
    .source_input("src", "in.txt", input_digest)
    .output("result", "out.txt")
    .build()
}

#[test]
fn executes_then_serves_from_cache() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    let input = exec.cas().put(b"hello kernel").unwrap();
    let action = copy_upper_action(input);

    // First run: cache miss, real execution.
    let first = exec.execute(&action).unwrap();
    assert!(first.success());
    assert!(!first.cache_hit, "first run must execute");
    let out_digest = first.outputs.get("result").copied().unwrap();
    assert_eq!(
        exec.cas().get(&out_digest).unwrap().as_deref(),
        Some(&b"HELLO KERNEL"[..]),
        "output should be the uppercased input"
    );

    // Second run of the identical action: cache hit, no re-execution, same outputs.
    let second = exec.execute(&action).unwrap();
    assert!(second.cache_hit, "second run must hit the cache");
    assert_eq!(second.outputs, first.outputs);
}

#[test]
fn changing_input_content_busts_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    let a = exec
        .execute(&copy_upper_action(exec.cas().put(b"one").unwrap()))
        .unwrap();
    let b = exec
        .execute(&copy_upper_action(exec.cas().put(b"two").unwrap()))
        .unwrap();

    assert!(
        !a.cache_hit && !b.cache_hit,
        "different inputs are different actions"
    );
    assert_ne!(
        a.outputs, b.outputs,
        "different inputs produce different outputs"
    );
}

#[test]
fn non_cacheable_action_always_reruns() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    let input = exec.cas().put(b"data").unwrap();
    let action = support::shell_action("echo", "cat in.txt > out.txt")
        .source_input("src", "in.txt", input)
        .output("result", "out.txt")
        .cache_policy(CachePolicy::NonCacheable)
        .build();

    let first = exec.execute(&action).unwrap();
    let second = exec.execute(&action).unwrap();
    assert!(
        !first.cache_hit && !second.cache_hit,
        "non-cacheable never hits"
    );
    // ...but it still produces correct, content-identical outputs each time.
    assert_eq!(first.outputs, second.outputs);
}

#[test]
fn environment_is_scrubbed_but_declared_vars_pass_through() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    // A variable present in THIS process must not leak into the sandbox.
    std::env::set_var("ANNEAL_TEST_LEAK", "leaked");

    let action = support::shell_action(
        "env-probe",
        // Leaked var should be empty (-> CLEAN); declared var should pass through.
        r#"printf '%s|%s' "${ANNEAL_TEST_LEAK:-CLEAN}" "${DECLARED:-MISSING}" > out.txt"#,
    )
    .env("DECLARED", "present")
    .output("result", "out.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    let out = exec
        .cas()
        .get(result.outputs.get("result").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "CLEAN|present");
}

#[test]
fn missing_declared_output_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    // Command succeeds but never writes the declared output.
    let action = support::shell_action("noop", "true")
        .output("result", "out.txt")
        .build();

    let err = exec.execute(&action).unwrap_err();
    assert!(
        matches!(&err, anneal_exec::ExecError::MissingOutput(name) if name == "result"),
        "expected MissingOutput, got {err:?}"
    );
}

#[test]
fn execute_graph_threads_outputs_between_actions() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    let seed = exec.cas().put(b"seed\n").unwrap();

    // Producer uppercases its source into the output "produced.txt".
    let producer = support::shell_action("producer", "tr a-z A-Z < in.txt > produced.txt")
        .source_input("src", "in.txt", seed)
        .output("produced.txt", "produced.txt")
        .build();

    // Consumer reads the producer's output (materialized at from_producer.txt) and
    // appends a line — it references the producer by name + output name.
    let consumer = support::shell_action(
        "consumer",
        "cat from_producer.txt > final.txt; echo done >> final.txt",
    )
    .dependency_input("p", "from_producer.txt", "producer", "produced.txt")
    .output("final.txt", "final.txt")
    .build();

    let results = exec.execute_graph(&[producer, consumer]).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].success() && results[1].success());
    let out = exec
        .cas()
        .get(results[1].outputs.get("final.txt").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "SEED\ndone\n");
}

#[test]
fn executing_an_unresolved_action_directly_errors() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();
    let action = support::shell_action("c", "true")
        .dependency_input("p", "x.txt", "no_such_producer", "out")
        .output("o", "o.txt")
        .build();
    let err = exec.execute(&action).unwrap_err();
    assert!(matches!(
        err,
        anneal_exec::ExecError::UnresolvedInput { .. }
    ));
}

#[test]
fn failed_action_reports_exit_code_and_is_not_cached() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap();

    let action = support::shell_action("fail", "exit 3").build();

    let result = exec.execute(&action).unwrap();
    assert_eq!(result.exit_code, 3);
    assert!(!result.success());
    assert_eq!(result.outputs, BTreeMap::new());

    // A subsequent run executes again (failures are not cached) and fails the same way.
    let again = exec.execute(&action).unwrap();
    assert!(!again.cache_hit);
    assert_eq!(again.exit_code, 3);
}

#[test]
fn concurrent_labels_extract_an_identical_archive_once() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path()).unwrap().jobs(4);
    let archive = exec.cas().put(b"same").unwrap();
    let actions: Vec<_> = (0..8)
        .map(|i| {
            support::shell_action(
                format!("unpack {i}"),
                "mkdir package && cat archive > package/file",
            )
            .source_input("archive", "archive", archive)
            .output_tree("tree", "package")
            .local_extraction()
            .build()
        })
        .collect();
    let results = exec.execute_graph(&actions).unwrap();
    assert!(results
        .iter()
        .all(|r| r.success() && r.outputs == results[0].outputs));
    assert_eq!(results.iter().filter(|r| !r.cache_hit).count(), 1);
}

#[test]
fn independent_processes_repair_interrupted_and_incomplete_extractions() {
    use anneal_store::Store;
    use std::process::{Command, Stdio};

    const WORKER: &str = "ANNEAL_TEST_EXTRACT";
    if let Ok(package) = std::env::var(WORKER) {
        let id = std::process::id();
        let root = std::env::current_dir().unwrap();
        let store =
            Store::open_split(root.join("shared"), root.join(format!("local-{id}"))).unwrap();
        let guard = store.lock().unwrap();
        let exec = LocalExecutor::with_store_guard(store, guard);
        let archive = exec.cas().put(package.as_bytes()).unwrap();
        // Identical command and path, different resolved archive digests.
        let action = support::shell_action(
            format!("unpack {id}"),
            "sleep 0.1 && mkdir package && tr a-z A-Z < archive > package/file",
        )
        .source_input("archive", "archive", archive)
        .output_tree("tree", "package")
        .local_extraction()
        .build();
        let r = exec.execute(&action).unwrap();
        assert!(r.success(), "{r:?}");
        let tree = r.outputs["tree"];
        let files = anneal_snapshot::tree::files_under(exec.cas(), &tree, std::path::Path::new(""))
            .unwrap();
        assert_eq!(files.len(), 1);
        let data = exec.cas().get(&files[0].1).unwrap().unwrap();
        assert_eq!(data, package.to_uppercase().as_bytes());
        if !r.cache_hit {
            println!("produced {package}");
        }
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let worker = |package: &str| {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.current_dir(temp.path())
            .args([
                "--exact",
                "independent_processes_repair_interrupted_and_incomplete_extractions",
                "--nocapture",
            ])
            .env(WORKER, package)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };
    // Abort with the tree in the CAS and the action entry still unpublished.
    let crash = worker("alpha")
        .env("ANNEAL_CRASH_AFTER", "action-insert")
        .output()
        .unwrap();
    assert!(!crash.status.success());
    assert!(
        String::from_utf8_lossy(&crash.stderr).contains("crash injection at `action-insert`"),
        "{crash:?}"
    );
    let race = || {
        let children = ["alpha", "beta", "alpha", "beta"].map(|name| worker(name).spawn().unwrap());
        let mut log = String::new();
        for child in children {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            log.push_str(&String::from_utf8(out.stdout).unwrap());
        }
        [
            log.matches("produced alpha").count(),
            log.matches("produced beta").count(),
        ]
    };
    assert_eq!(race(), [1, 1]);
    let store = Store::open_split(temp.path().join("shared"), temp.path().join("driver")).unwrap();
    assert!(store.cas().remove_blob(&Digest::of(b"ALPHA")).unwrap());
    assert_eq!(race(), [1, 0]);
}

#[test]
fn missing_tree_record_is_rebuilt_even_when_claims_are_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let action = support::shell_action("unpack", "mkdir package && echo good > package/file")
        .output_tree("tree", "package")
        .local_extraction()
        .build();
    // A non-directory at the lock location simulates a filesystem error.
    std::fs::write(exec.store().store_root().join("claims"), b"").unwrap();
    let key = anneal_action::action_digest(&action);
    let first = exec.execute(&action).unwrap();
    assert!(first.success() && !first.cache_hit);
    let mut partial = exec.store().actions().lookup(&key).unwrap().unwrap();
    // Simulate a torn entry without publishing a second conflicting result.
    assert!(exec.store().actions().remove_entry(&key).unwrap());
    partial.outputs.clear();
    exec.store().actions().insert(&key, &partial).unwrap();
    let repair = exec.execute(&action).unwrap();
    assert!(repair.success() && !repair.cache_hit);
    assert_eq!(repair.outputs, first.outputs);
    assert!(exec.execute(&action).unwrap().cache_hit);
}

fn corrupt_regular_blob(exec: &LocalExecutor, digest: Digest) {
    use std::os::unix::fs::PermissionsExt;
    let hex = digest.to_hex();
    let path = exec
        .store()
        .store_root()
        .join("objects")
        .join(&hex[..2])
        .join(&hex[2..]);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn large_duplicate_outputs_repair_on_the_next_lookup() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let data = vec![b'a'; 2 * 1024 * 1024];
    let input = exec.cas().put(&data).unwrap();
    let action = support::shell_action("duplicates", "tr a-z A-Z < src > a && cp a b")
        .source_input("src", "src", input)
        .output("first", "a")
        .output_executable("second", "b")
        .build();
    let first = exec.execute(&action).unwrap();
    assert!(first.success(), "{:?}", first.failure_output);
    let digest = Digest::of(&data.to_ascii_uppercase());
    assert_eq!(first.outputs["first"], digest);
    assert_eq!(first.outputs["second"], digest);
    assert!(exec.execute(&action).unwrap().cache_hit);
    corrupt_regular_blob(&exec, digest);
    let repaired = exec.execute(&action).unwrap();
    assert!(repaired.success() && !repaired.cache_hit);
    assert_eq!(repaired.outputs, first.outputs);
    exec.cas().verify_blob(&digest).unwrap();
    assert!(exec.execute(&action).unwrap().cache_hit);
}

#[test]
fn equal_file_and_tree_addresses_still_require_the_child() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap();
    let tree = tempfile::tempdir().unwrap();
    std::fs::write(tree.path().join("child"), b"data").unwrap();
    let manifest = anneal_snapshot::tree::capture(exec.cas(), tree.path()).unwrap();
    let action = support::shell_action(
        "manifest",
        "cp src file && mkdir dir && printf data > dir/child",
    )
    .source_input("src", "src", manifest)
    .output("a", "file")
    .output_tree("b", "dir")
    .build();
    let first = exec.execute(&action).unwrap();
    assert_eq!(first.outputs["a"], first.outputs["b"]);
    assert!(exec.execute(&action).unwrap().cache_hit);
    corrupt_regular_blob(&exec, Digest::of(b"data"));
    let repaired = exec.execute(&action).unwrap();
    assert!(repaired.success() && !repaired.cache_hit);
    assert_eq!(repaired.outputs, first.outputs);
}

#[test]
fn strict_cold_staging_rejects_corrupt_inputs_before_execution() {
    use anneal_action::InputSource;
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path()).unwrap().recheck_cache(true);
    let tree = tempfile::tempdir().unwrap();
    std::fs::write(tree.path().join("child"), b"data").unwrap();
    let manifest = anneal_snapshot::tree::capture(exec.cas(), tree.path()).unwrap();
    let input = exec.cas().put(b"original").unwrap();
    // The command ignores the inputs. Staging itself must catch bad bytes.
    let action = support::shell_action("staging", "printf clean > out")
        .source_input("src", "src", input)
        .data_tree_input("tree", "dir", InputSource::Blob(manifest))
        .output("result", "out")
        .build();
    assert!(exec.execute(&action).unwrap().success());
    for bytes in [b"original".as_slice(), b"data"] {
        corrupt_regular_blob(&exec, Digest::of(bytes));
        let err = exec.execute(&action).unwrap_err();
        assert!(
            matches!(err, anneal_exec::ExecError::Io(ref e) if anneal_cas::is_corruption(e)),
            "{err}"
        );
        exec.cas().put(bytes).unwrap();
    }
    assert!(exec.execute(&action).unwrap().success());
    assert!(exec
        .store()
        .actions()
        .list_quarantined()
        .unwrap()
        .is_empty());
}
