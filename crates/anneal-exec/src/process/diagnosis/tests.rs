//! Fixtures are real tool output: macOS lines were captured under a
//! deny-default Seatbelt profile like the one in `sandbox.rs`; Linux lines are
//! what glibc, dash, coreutils, Python and Node print under bubblewrap; the
//! Cargo cases come from recorded benchmark runs in `docs/benchmarks`.

use super::*;
use anneal_action::Toolchain;
use anneal_core::Digest;

fn action(mode: ExecutionMode, network: bool) -> Action {
    Action::builder(
        "command_test //app:check",
        ["sh", "-c", "run"].map(String::from).to_vec(),
    )
    .mode(mode)
    .network(network)
    .source_input("srcs:config", "config.json", Digest::of(b"{}"))
    .source_input("srcs:main", "main.py", Digest::of(b"pass"))
    .output("out", "out/report.txt")
    .toolchain(
        Toolchain::new(
            "python",
            "test",
            vec!["/nix/store/abc-python/bin".into()],
            vec!["/nix/store/abc-python".into()],
        )
        .unwrap(),
    )
    .build()
}

fn sealed() -> Action {
    action(ExecutionMode::Sealed, false)
}

fn ctx(action: &Action, platform: Platform) -> Context<'_> {
    let mut ctx = Context::new(action);
    ctx.platform = platform;
    ctx.host_path_exists = |p| p == Path::new("/etc/ssl/certs/ca.pem");
    ctx
}

fn one(ctx: &Context<'_>, output: &str) -> Finding {
    let mut findings = diagnose(ctx, output);
    assert_eq!(findings.len(), 1, "{output}\n{findings:#?}");
    findings.remove(0)
}

fn kinds(ctx: &Context<'_>, output: &str) -> Vec<(FailureKind, Confidence, Option<String>)> {
    diagnose(ctx, output)
        .into_iter()
        .map(|f| (f.kind, f.confidence, f.subject))
        .collect()
}

#[test]
fn undeclared_relative_input_is_anchored_to_target_and_workspace_path() {
    let a = sealed();
    for (platform, line) in [
        (
            Platform::Linux,
            "cat: data/fixture.txt: No such file or directory",
        ),
        (
            Platform::MacOs,
            "Error: ENOENT: no such file or directory, open 'data/fixture.txt'",
        ),
        (
            Platform::Linux,
            "FileNotFoundError: [Errno 2] No such file or directory: '/work/data/fixture.txt'",
        ),
    ] {
        let f = one(&ctx(&a, platform), line);
        assert_eq!(f.kind, FailureKind::InaccessibleInput, "{line}");
        // A typo prints the same error, so this is never more than possible.
        assert_eq!(f.confidence, Confidence::Possible);
        assert_eq!(f.workspace_path.as_deref(), Some("app/data/fixture.txt"));
        assert!(f.suggestion.contains("//app:check"), "{}", f.suggestion);
        assert!(f.suggestion.contains("app/data/fixture.txt"));
        assert!(f.suggestion.contains("typo"));
        assert_eq!(f.evidence, vec![line.to_owned()]);
    }
}

#[test]
fn an_undeclared_file_in_the_checkout_is_a_missing_declaration() {
    let a = sealed();
    let checkout = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(checkout.path().join("app/data")).unwrap();
    std::fs::write(checkout.path().join("app/data/fixture.txt"), "x").unwrap();
    let mut c = ctx(&a, Platform::Linux);
    c.workspace_root = Some(checkout.path());
    let f = one(&c, "cat: data/fixture.txt: No such file or directory");
    assert_eq!(f.confidence, Confidence::Likely);
    assert!(
        f.suggestion.contains("exists in the checkout"),
        "{}",
        f.suggestion
    );
    assert!(!f.suggestion.contains("typo"));
    let f = one(&c, "cat: data/other.txt: No such file or directory");
    assert_eq!(f.confidence, Confidence::Possible);
}

#[test]
fn sibling_package_paths_resolve_inside_the_workspace() {
    let a = sealed();
    let f = one(
        &ctx(&a, Platform::Linux),
        "python3: can't open file '/work/../shared/schema.json': [Errno 2] No such file or directory",
    );
    // `/work/..` is outside the action tree on Linux: a host path.
    assert_eq!(f.place, Some(Place::Host));
    let f = one(
        &ctx(&a, Platform::Linux),
        "cat: ../shared/schema.json: No such file or directory",
    );
    assert_eq!(f.workspace_path.as_deref(), Some("shared/schema.json"));
    assert!(f.suggestion.contains("another package"));
    // Escaping the workspace never yields a workspace path.
    let f = one(
        &ctx(&a, Platform::Linux),
        "cat: ../../../etc/passwd: No such file or directory",
    );
    assert_eq!(f.workspace_path, None);
}

#[test]
fn declared_inputs_outputs_and_scratch_are_not_reported_missing() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    for line in [
        "cat: config.json: No such file or directory",
        "cat: out/report.txt: No such file or directory",
        "cat: /tmp/cache/x: No such file or directory",
        "cat: /home/anneal/.cache/x: No such file or directory",
        // A missing parent while writing is the tool's own problem.
        "/bin/sh: 1: cannot create out/missing/x.txt: Directory nonexistent",
        "touch: cannot touch 'build/x': No such file or directory",
    ] {
        assert!(diagnose(&c, line).is_empty(), "{line}");
    }
}

#[test]
fn host_paths_are_likely_only_when_the_host_has_them() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    let f = one(&c, "curl: (77) error setting certificate file: /etc/ssl/certs/ca.pem: No such file or directory");
    assert_eq!(f.kind, FailureKind::InaccessibleInput);
    assert_eq!(f.confidence, Confidence::Likely);
    assert_eq!(f.place, Some(Place::Host));
    let f = one(
        &c,
        "cat: /nonexistent_anneal_sandbox_probe: No such file or directory",
    );
    assert_eq!(f.confidence, Confidence::Possible);
    assert!(f.suggestion.contains("does not exist on this host"));
}

#[test]
fn seatbelt_denials_split_reads_from_writes() {
    let a = sealed();
    let c = ctx(&a, Platform::MacOs);
    let home = "/Users/dev/notes/hostfile";
    for (line, kind) in [
        (
            format!("cat: {home}: Operation not permitted"),
            FailureKind::InaccessibleInput,
        ),
        (
            format!("PermissionError: [Errno 1] Operation not permitted: '{home}'"),
            FailureKind::InaccessibleInput,
        ),
        (
            format!("Error: EPERM: operation not permitted, open '{home}'"),
            FailureKind::InaccessibleInput,
        ),
        (
            "fatal: unable to access '/Users/dev/.gitconfig': Operation not permitted".into(),
            FailureKind::InaccessibleInput,
        ),
        (
            format!("/bin/sh: {home}: Operation not permitted"),
            FailureKind::ReadOnlyWrite,
        ),
        (
            "touch: /usr/local/x: Operation not permitted".into(),
            FailureKind::ReadOnlyWrite,
        ),
        (
            "mkdir: /Users/dev/annealx: Operation not permitted".into(),
            FailureKind::ReadOnlyWrite,
        ),
    ] {
        let f = one(&c, &line);
        assert_eq!((f.kind, f.confidence), (kind, Confidence::Likely), "{line}");
    }
    // On Linux EPERM on a host path is not the bubblewrap signature.
    let f = one(
        &ctx(&a, Platform::Linux),
        &format!("cat: {home}: Operation not permitted"),
    );
    assert_eq!(f.confidence, Confidence::Possible);
}

#[test]
fn macos_paths_under_the_sandbox_root_map_back_to_the_workspace() {
    let a = sealed();
    let mut c = ctx(&a, Platform::MacOs);
    let line =
        "cat: /Users/dev/ws/.anneal/local/sandboxes/ab12-7-0/data.txt: No such file or directory";
    // Without the root the store layout is still recognised.
    assert_eq!(
        one(&c, line).workspace_path.as_deref(),
        Some("app/data.txt")
    );
    let root = Path::new("/Users/dev/ws/.anneal/local/sandboxes/ab12-7-0");
    c.sandbox_root = Some(root);
    let f = one(&c, line);
    assert_eq!(f.place, Some(Place::Tree("data.txt".into())));
    let tmp =
        "cat: /Users/dev/ws/.anneal/local/sandboxes/ab12-7-0/.tmp/x: No such file or directory";
    assert!(diagnose(&c, tmp).is_empty());
}

#[test]
fn writes_to_declared_inputs_and_toolchains_are_read_only() {
    let a = sealed();
    for (platform, line) in [
        (
            Platform::Linux,
            "/bin/sh: 1: cannot create /work/config.json: Read-only file system",
        ),
        (
            Platform::Linux,
            "OSError: [Errno 30] Read-only file system: 'config.json'",
        ),
        (
            Platform::MacOs,
            "PermissionError: [Errno 13] Permission denied: 'config.json'",
        ),
        (
            Platform::MacOs,
            "Error: EACCES: permission denied, open 'config.json'",
        ),
    ] {
        let f = one(&ctx(&a, platform), line);
        assert_eq!(f.kind, FailureKind::ReadOnlyWrite, "{line}");
        assert_eq!(f.confidence, Confidence::Likely, "{line}");
        assert!(f.declared_input);
        assert!(f.suggestion.contains("app/config.json"), "{}", f.suggestion);
        assert!(f.suggestion.contains("$TMPDIR"));
    }
    let f = one(
        &ctx(&a, Platform::Linux),
        "error: could not create '/nix/store/abc-python/lib/__pycache__/x.pyc': Read-only file system",
    );
    assert_eq!(f.place, Some(Place::Toolchain));
    assert!(f.suggestion.contains("$HOME or $TMPDIR"));
    // A permission error on an undeclared file is ordinary file mode trouble.
    assert!(diagnose(
        &ctx(&a, Platform::Linux),
        "PermissionError: [Errno 13] Permission denied: 'notes.txt'"
    )
    .is_empty());
}

#[test]
fn missing_executables_across_shells_and_runtimes() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    for (line, name) in [
        ("/bin/sh: 1: protoc: not found", "protoc"),
        (
            "/bin/sh: nonexistent_tool_xyz: command not found",
            "nonexistent_tool_xyz",
        ),
        ("bash: line 1: jq: command not found", "jq"),
        ("zsh: command not found: rg", "rg"),
        ("env: 'node': No such file or directory", "node"),
        ("env: nope_tool: No such file or directory", "nope_tool"),
        ("Error: spawnSync nope_x ENOENT", "nope_x"),
        ("Error: spawn tsc ENOENT", "tsc"),
        ("error: linker `cc` not found", "cc"),
    ] {
        let f = one(&c, line);
        assert_eq!(f.kind, FailureKind::MissingExecutable, "{line}");
        assert_eq!(f.subject.as_deref(), Some(name));
        assert_eq!(f.confidence, Confidence::Likely);
        assert!(
            f.suggestion.contains("toolchains: [python]"),
            "{}",
            f.suggestion
        );
        assert!(f.suggestion.contains("//app:check"));
    }
    let python = "Traceback (most recent call last):\n  File \"/usr/lib/python3.12/subprocess.py\", line 1821, in _execute_child\n    raise child_exception_type(errno_num, err_msg, err_filename)\nFileNotFoundError: [Errno 2] No such file or directory: 'gcc_nope'";
    let f = one(&c, python);
    assert_eq!(
        (f.kind, f.subject.as_deref()),
        (FailureKind::MissingExecutable, Some("gcc_nope"))
    );
}

#[test]
fn recorded_cargo_wrapper_failure_names_the_private_tmp() {
    let a = sealed();
    let out = "error: could not execute process `/tmp/.anneal-rustc-wrapper rustc -vV` (never executed)\n\nCaused by:\n  No such file or directory (os error 2)";
    let f = one(&ctx(&a, Platform::Linux), out);
    assert_eq!(f.kind, FailureKind::MissingExecutable);
    assert_eq!(f.subject.as_deref(), Some("/tmp/.anneal-rustc-wrapper"));
    assert!(f.suggestion.contains("private"), "{}", f.suggestion);
}

#[test]
fn a_tool_present_in_a_toolchain_is_only_possibly_missing() {
    let a = sealed();
    let mut c = ctx(&a, Platform::Linux);
    c.host_path_exists = |p| p == Path::new("/nix/store/abc-python/bin/python3");
    let f = one(&c, "/bin/sh: 1: python3: not found");
    assert_eq!(f.confidence, Confidence::Possible);
    assert!(f.suggestion.contains("interpreter"));
}

#[test]
fn exit_126_marks_a_present_but_unrunnable_program() {
    let a = sealed();
    let mut c = ctx(&a, Platform::Linux);
    let line = "/bin/sh: 1: ./gen.sh: Permission denied";
    c.exit_code = Some(126);
    let f = one(&c, line);
    assert_eq!(f.kind, FailureKind::MissingExecutable);
    assert_eq!(f.subject.as_deref(), Some("./gen.sh"));
}

#[test]
fn native_libraries_on_linux_and_macos() {
    let a = sealed();
    let f = one(
        &ctx(&a, Platform::Linux),
        "python3: error while loading shared libraries: libssl.so.3: cannot open shared object file: No such file or directory",
    );
    assert_eq!(
        (f.kind, f.confidence, f.subject.as_deref()),
        (
            FailureKind::MissingLibrary,
            Confidence::Likely,
            Some("libssl.so.3")
        )
    );
    let f = one(
        &ctx(&a, Platform::Linux),
        "ImportError: libgfortran.so.5: cannot open shared object file: No such file or directory",
    );
    assert_eq!(f.subject.as_deref(), Some("libgfortran.so.5"));

    let blocked = "dyld[7430]: Library not loaded: /opt/homebrew/lib/libf.dylib\n  Referenced from: <FC2C> /Users/dev/ws/m\n  Reason: tried: '/opt/homebrew/lib/libf.dylib' (file system sandbox blocked open()), '/System/Volumes/Preboot/Cryptexes/OS/opt/homebrew/lib/libf.dylib' (no such file)";
    let f = one(&ctx(&a, Platform::MacOs), blocked);
    assert_eq!(f.kind, FailureKind::MissingLibrary);
    assert_eq!(f.subject.as_deref(), Some("/opt/homebrew/lib/libf.dylib"));
    assert!(f.suggestion.contains("sandbox blocked"));
    assert_eq!(f.evidence.len(), 2, "{:?}", f.evidence);
    let absent = blocked.replace("file system sandbox blocked open()", "no such file");
    let f = one(&ctx(&a, Platform::MacOs), &absent);
    assert!(
        f.suggestion.contains("absent on this host"),
        "{}",
        f.suggestion
    );
}

#[test]
fn network_only_counts_when_the_sandbox_denied_it() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    for (line, host) in [
        ("curl: (6) Could not resolve host: example.com", Some("example.com")),
        (
            "urllib.error.URLError: <urlopen error [Errno -3] Temporary failure in name resolution>",
            None,
        ),
        (
            "urllib.error.URLError: <urlopen error [Errno 8] nodename nor servname provided, or not known>",
            None,
        ),
        ("} Error: getaddrinfo ENOTFOUND example.com", Some("example.com")),
        ("npm error request to https://registry.npmjs.org/x failed, reason: getaddrinfo EAI_AGAIN registry.npmjs.org", Some("registry.npmjs.org")),
        ("OSError: [Errno 101] Network is unreachable", None),
        ("pip._vendor.urllib3.exceptions.NameResolutionError: Failed to resolve 'pypi.org' ([Errno -3] Temporary failure in name resolution)", Some("pypi.org")),
    ] {
        let f = one(&c, line);
        assert_eq!(f.kind, FailureKind::NetworkDenied, "{line}");
        assert_eq!(f.confidence, Confidence::Likely);
        assert_eq!(f.subject.as_deref(), host, "{line}");
        assert!(f.suggestion.contains("pinned fetch"));
        assert!(f.suggestion.contains("does not enable network"));
    }
    let networked = action(ExecutionMode::Sealed, true);
    assert!(diagnose(
        &ctx(&networked, Platform::Linux),
        "curl: (6) Could not resolve host: example.com"
    )
    .is_empty());
    // Seatbelt refuses `connect` with a bare EPERM.
    let socket = "  File \"/lib/python3.9/socket.py\", line 831, in create_connection\n    sock.connect(sa)\nPermissionError: [Errno 1] Operation not permitted";
    let f = one(&ctx(&a, Platform::MacOs), socket);
    assert_eq!(
        (f.kind, f.confidence),
        (FailureKind::NetworkDenied, Confidence::Possible)
    );
}

#[test]
fn ordinary_tool_errors_produce_no_findings() {
    let a = sealed();
    for platform in [Platform::Linux, Platform::MacOs] {
        let c = ctx(&a, platform);
        for out in [
            "src/app.ts(3,1): error TS2307: Cannot find module './missing' or its corresponding type declarations.",
            "error[E0433]: failed to resolve: use of undeclared crate or module `foo`",
            "ModuleNotFoundError: No module named 'numpy_nope'",
            "Error: Cannot find module 'leftpad_nope'",
            "E   AssertionError: 'No such file or directory' != 'ok'",
            "FAILED tests/test_io.py::test_missing - assert 'Permission denied' in out",
            "thread 'main' panicked at src/main.rs:3:5: not found",
            "warning: unused variable: `x`",
            "1 failed, 3 passed in 0.12s",
            // Darwin's xcrun shim noise under Seatbelt.
            "python3: error: couldn't create cache file '/var/folders/2l/T/xcrun_db-kf3i' (errno=Operation not permitted)",
            "error: something not found",
        ] {
            assert!(diagnose(&c, out).is_empty(), "{platform:?}: {out}\n{:#?}", diagnose(&c, out));
        }
    }
}

#[test]
fn node_entry_script_by_path_is_an_input() {
    let a = sealed();
    let f = one(
        &ctx(&a, Platform::Linux),
        "Error: Cannot find module '/work/missing_script.js'",
    );
    assert_eq!(f.workspace_path.as_deref(), Some("app/missing_script.js"));
}

#[test]
fn pathless_permission_markers_are_possible_and_yield_to_better_evidence() {
    let a = sealed();
    let c = ctx(&a, Platform::MacOs);
    let f = one(
        &c,
        "  error: Current directory is invalid: Operation not permitted (os error 1)",
    );
    assert_eq!(f.confidence, Confidence::Possible);
    assert!(f.suggestion.contains("working directory"));
    assert_eq!(f.subject, None);
    let both = "permission denied\ncat: /Users/dev/secret: Operation not permitted";
    assert_eq!(
        kinds(&c, both),
        vec![(
            FailureKind::InaccessibleInput,
            Confidence::Likely,
            Some("/Users/dev/secret".into())
        )]
    );
}

#[test]
fn execution_mode_limits_what_the_sandbox_can_explain() {
    let native = action(ExecutionMode::Native, false);
    assert!(diagnose(
        &ctx(&native, Platform::Linux),
        "/bin/sh: 1: protoc: not found"
    )
    .is_empty());
    let permeable = action(ExecutionMode::Permeable, false);
    let c = ctx(&permeable, Platform::Linux);
    // PATH is still scrubbed, so a missing tool is worth naming.
    assert_eq!(
        kinds(&c, "/bin/sh: 1: protoc: not found")[0].0,
        FailureKind::MissingExecutable
    );
    // No network or host-file isolation applies.
    assert!(diagnose(&c, "curl: (6) Could not resolve host: example.com").is_empty());
    assert!(diagnose(&c, "cat: /etc/ssl/certs/ca.pem: No such file or directory").is_empty());
}

#[test]
fn findings_deduplicate_order_by_confidence_and_bound_evidence() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    let mut out = String::new();
    for _ in 0..20 {
        out.push_str("cat: data/x.txt: No such file or directory\n");
        out.push_str("/bin/sh: 1: protoc: not found\n");
    }
    out.push_str(&format!(
        "cat: data/{}: No such file or directory\n",
        "y".repeat(400)
    ));
    let findings = diagnose(&c, &out);
    assert_eq!(findings.len(), 2, "{findings:#?}");
    assert_eq!(findings[0].confidence, Confidence::Likely);
    assert!(findings.iter().all(|f| f.evidence.len() == 1));
    let many: String = (0..40)
        .map(|i| format!("cat: data/f{i}.txt: No such file or directory\n"))
        .collect();
    assert_eq!(diagnose(&c, &many).len(), MAX_FINDINGS);
}

#[test]
fn evidence_redacts_url_credentials_and_strips_color() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    let f = one(
        &c,
        "fatal: unable to access 'https://user:ghp_secret@github.com/o/r/': Could not resolve host: github.com",
    );
    assert!(
        !f.primary_evidence().contains("ghp_secret"),
        "{}",
        f.primary_evidence()
    );
    assert!(f.primary_evidence().contains("https://***@github.com"));
    assert_eq!(f.subject.as_deref(), Some("github.com"));
    let f = one(
        &c,
        "\x1b[31mcat: data/x.txt: No such file or directory\x1b[0m",
    );
    assert_eq!(
        f.primary_evidence(),
        "cat: data/x.txt: No such file or directory"
    );
}

#[test]
fn rendered_hint_keeps_the_sealed_prefix_and_is_not_reclassified() {
    let a = sealed();
    let c = ctx(&a, Platform::Linux);
    let out = "/bin/sh: 1: protoc: not found";
    let findings = diagnose(&c, out);
    let hint = render(&c, "enforced", &findings).unwrap();
    assert!(hint.starts_with("hint: sealed action failed under `enforced` sandbox"));
    assert!(hint.contains("likely missing executable `protoc`"));
    assert!(hint.contains("evidence: /bin/sh: 1: protoc: not found"));
    assert!(hint.contains("never widens"));
    let report = format!("{out}\n{hint}");
    assert_eq!(diagnose(&c, &report), findings);
    assert_eq!(render(&c, "enforced", &[]), None);
}

#[test]
fn refused_test_sockets_suggest_loopback() {
    // iroh through anyhow, then Node.
    let outputs = [
        "called `Result::unwrap()` on an `Err` value: Failed to bind sockets\n\nCaused by:\n    Operation not permitted (os error 1)\n",
        "Error: listen EPERM: operation not permitted 127.0.0.1\n",
    ];
    let test = || {
        Action::builder("command_test //app:check", ["./t"])
            .test_action()
            .cache_policy(anneal_action::CachePolicy::NonCacheable)
    };
    let (plain, looped) = (
        test().build(),
        test().local_ipc(LocalIpc::HostLoopback).build(),
    );
    let build = sealed();
    for output in outputs {
        let f = one(&ctx(&plain, Platform::MacOs), output);
        assert_eq!(f.kind, FailureKind::NetworkDenied);
        assert!(
            f.suggestion.contains("test_network = \"loopback\""),
            "{f:?}"
        );
        for other in [&looped, &build] {
            let f = one(&ctx(other, Platform::MacOs), output);
            assert!(!f.suggestion.contains("test_network"), "{f:?}");
        }
    }
    let c = ctx(&plain, Platform::MacOs);
    assert_eq!(
        place_of(&c, "/private/tmp/anneal-tmp-Ab12/x"),
        Place::Scratch
    );
    assert_ne!(place_of(&c, "/private/tmp/other/x"), Place::Scratch);
}
