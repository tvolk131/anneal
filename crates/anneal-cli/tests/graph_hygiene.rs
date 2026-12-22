//! Production graph hygiene in `anneal audit`, strict verification and the
//! baseline-relative no-new-gaps policy.
//!
//! Consumers own dependency edges, so the audit derives reachability from
//! repository roots (tests, services, workspaces, exports, aliases, tools,
//! staged manifests, `[[materialize]]`, `[[verify.required]]`,
//! `[audit] entrypoints` and labels named by CI, task runners and docs). It
//! reports definite unused intermediates separately from uncertain ones.

mod common;
use common::write_file as put;

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

fn commit(root: &Path) {
    let status = Command::new("sh")
        .current_dir(root)
        .args([
            "-c",
            "git init -q -b main 2>/dev/null; git add -A && \
             git -c user.email=t@a.dev -c user.name=T -c commit.gpgsign=false commit -q --allow-empty -m snapshot",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

fn anneal(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_anneal"))
        .current_dir(root)
        .env("ANNEAL_STORE_DIR", "local")
        .env("XDG_CONFIG_HOME", root.join(".anneal/user"))
        .env_remove("ANNEAL_REMOTE_CACHE")
        .args(args)
        .output()
        .unwrap()
}

fn run_json(root: &Path, args: &[&str], code: i32) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    let out = anneal(root, &args);
    assert_eq!(
        out.status.code(),
        Some(code),
        "args={args:?}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json for {args:?}: {e}\nstdout={}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn subjects(report: &Value, section: &str, code: &str) -> Vec<String> {
    let mut out: Vec<String> = report[section]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == code)
        .map(|f| f["subject"].as_str().unwrap().to_owned())
        .collect();
    out.sort();
    out
}

fn finding<'a>(report: &'a Value, code: &str, subject: &str) -> &'a Value {
    report["facts"]
        .as_array()
        .unwrap()
        .iter()
        .chain(report["heuristics"].as_array().unwrap())
        .find(|f| f["code"] == code && f["subject"] == subject)
        .unwrap_or_else(|| panic!("missing {code} {subject}: {report:#}"))
}

/// Every reachability finding subject, to prove preserved roots stay silent.
fn hygiene_subjects(report: &Value) -> Vec<String> {
    let mut all = Vec::new();
    for (section, code) in [
        ("facts", "unused_intermediate"),
        ("heuristics", "unreachable_intermediate"),
    ] {
        all.extend(subjects(report, section, code));
    }
    all
}

/// A polyglot service repository: an API that generates its schema, a web
/// client, a release bundle, docs, vendored sources, a downloaded tool and
/// leftovers from a removed integration.
fn release_repository(root: &Path) {
    put(root, ".gitignore", ".anneal/\ndocs/snippets/\n");
    put(
        root,
        "api/BUILD",
        r#"
genrule(name = "schema", outs = ["openapi.json"], cmd = "echo '{}' > openapi.json", deterministic = True)
genrule(name = "client", deps = {"//api:schema": "openapi.json"}, outs = ["client.ts"], cmd = "cp openapi.json client.ts", deterministic = True)
command_test(name = "client_drift", deps = {"//api:client": "client.ts"}, cmd = "test -s client.ts")
genrule(name = "snapshot", outs = ["snapshot.json"], cmd = "echo '{}' > snapshot.json", deterministic = True)
alias(name = "latest", actual = "//api:snapshot")
genrule(name = "seed", outs = ["seed.sql"], cmd = "echo 'select 1;' > seed.sql", deterministic = True)
service(name = "server", cmd = "sleep 60", deps = {"//api:seed": "seed.sql"})
"#,
    );
    put(
        root,
        "release/BUILD",
        r#"
filegroup(name = "notes_src", srcs = ["NOTES.in"])
genrule(name = "notes", deps = {"//release:notes_src": "src"}, outs = ["NOTES.md"], cmd = "cp src/NOTES.in NOTES.md", deterministic = True)
tar_pkg(name = "bundle", deps = {"//api:schema": "openapi.json"}, out = "bundle.tar")
"#,
    );
    put(root, "release/NOTES.in", "notes\n");
    put(
        root,
        ".github/workflows/release.yml",
        "on: push\njobs:\n  release:\n    runs-on: ubuntu-latest\n    steps:\n      - run: anneal build //release:notes\n",
    );
    put(
        root,
        "docs/BUILD",
        r#"
genrule(name = "snippets", outs = ["snippets.md"], cmd = "echo x > snippets.md", deterministic = True)
genrule(name = "render", deps = {"//docs:snippets": "snippets"}, outs = ["site.html"], cmd = "cat snippets/snippets.md > site.html", deterministic = True)
genrule(name = "pdf", outs = ["book.pdf"], cmd = "echo pdf > book.pdf", deterministic = True)
"#,
    );
    put(root, "Makefile", "pdf:\n\tanneal build //docs:pdf\n");
    put(
        root,
        "compat/BUILD",
        r#"genrule(name = "fixtures", outs = ["fixtures.json"], cmd = "echo '[]' > fixtures.json", deterministic = True)"#,
    );
    put(
        root,
        "anneal.toml",
        r#"
[[materialize]]
target = "//docs:render"

[[verify.required]]
target = "//compat:fixtures"
kind = "build"
"#,
    );
    // Staged manifest: `anneal stage //site:manifests` writes package.json for pnpm.
    put(
        root,
        "site/BUILD",
        r#"
genrule(name = "manifests", srcs = ["package.json.in"], outs = ["package.json"], cmd = "cp package.json.in package.json", deterministic = True)
pnpm_workspace(name = "site")
"#,
    );
    put(root, "site/package.json.in", "{}\n");
    put(
        root,
        "tools/BUILD",
        r#"
http_file(name = "fmt", url = "https://example.invalid/fmt", sha256 = "0000000000000000000000000000000000000000000000000000000000000000", executable = True)
http_archive(name = "old_sdk", url = "https://example.invalid/sdk.tar.gz", sha256 = "1111111111111111111111111111111111111111111111111111111111111111")
patch_tree(name = "old_sdk_patched", src = "//tools:old_sdk", patches = ["sdk.patch"])
genrule(name = "old_codegen", deps = {"//tools:old_sdk_patched": "sdk"}, outs = ["gen.txt"], cmd = "ls sdk > gen.txt", deterministic = True)
"#,
    );
    put(root, "tools/sdk.patch", "");
    // A vendored library whose consuming crate was removed.
    put(
        root,
        "third_party/BUILD",
        r#"
http_archive(name = "zlib", url = "https://example.invalid/zlib.tar.gz", sha256 = "2222222222222222222222222222222222222222222222222222222222222222")
patch_tree(name = "zlib_patched", src = "//third_party:zlib", patches = ["zlib.patch"])
subtree(name = "zlib_src", src = "//third_party:zlib_patched", subdir = "src")
filegroup(name = "legacy_headers", srcs = ["zlib.patch"])
"#,
    );
    put(root, "third_party/zlib.patch", "");
}

#[test]
fn open_policy_preserves_roots_and_separates_definite_from_uncertain_chains() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    release_repository(root);
    commit(root);

    let report = run_json(root, &["audit"], 0);
    let h = &report["hygiene"];
    assert_eq!(h["entrypoints"], "open", "{h:#}");
    assert_eq!(h["unused_intermediates"], "warn");
    assert_eq!(h["complete"], true, "{h:#}");
    for why in [
        "test",
        "service",
        "alias",
        "export",
        "workspace",
        "tool",
        "staged",
        "materialize",
        "required",
        "mentioned",
    ] {
        assert!(h["roots"][why].as_u64().unwrap_or(0) >= 1, "{why}: {h:#}");
    }

    // Input-only chain beyond zero reverse dependencies: `zlib_patched` has a
    // consumer, but that consumer is itself unreachable.
    assert_eq!(
        subjects(&report, "facts", "unused_intermediate"),
        [
            "//third_party:legacy_headers",
            "//third_party:zlib_patched",
            "//third_party:zlib_src"
        ]
    );
    let patched = finding(&report, "unused_intermediate", "//third_party:zlib_patched");
    let evidence = patched["evidence"].to_string();
    assert!(evidence.contains("consumed only by unreachable target(s): //third_party:zlib_src"));
    assert!(evidence.contains("chain head(s): //third_party:zlib_src"));
    assert_eq!(patched["basis"], "fact");

    // Downloads and generators might be requested directly, so without a
    // closed entrypoint policy they stay uncertain.
    assert_eq!(
        subjects(&report, "heuristics", "unreachable_intermediate"),
        [
            "//third_party:zlib",
            "//tools:old_sdk",
            "//tools:old_sdk_patched"
        ]
    );
    let sdk = finding(
        &report,
        "unreachable_intermediate",
        "//tools:old_sdk_patched",
    );
    assert!(sdk["evidence"]
        .to_string()
        .contains("may be requested directly or exported: //tools:old_codegen (genrule)"));
    // The zero-consumer chain head keeps its existing finding, not a
    // duplicate. Configured roots (required, staged, tool) lose that advice;
    // text mentions are weaker evidence and keep it.
    assert_eq!(
        subjects(&report, "facts", "unconsumed_producer"),
        ["//docs:pdf", "//release:notes", "//tools:old_codegen"]
    );
    assert_eq!(h["definite_unused"], 3);
    assert_eq!(h["uncertain_unused"], 4);

    // Preserved: tests, services, aliases, exports, CI/Makefile requests,
    // materialized and required roots, staged manifests and tools.
    let flagged = hygiene_subjects(&report);
    for kept in [
        "//api:schema",
        "//api:client",
        "//api:snapshot",
        "//api:seed",
        "//release:notes",
        "//release:notes_src",
        "//docs:snippets",
        "//docs:render",
        "//docs:pdf",
        "//compat:fixtures",
        "//site:manifests",
        "//tools:fmt",
    ] {
        assert!(
            !flagged.iter().any(|s| s == kept),
            "{kept} flagged: {flagged:?}"
        );
    }

    // Default strict policy still treats hygiene as advisory.
    let strict = run_json(root, &["audit", "--strict"], 0);
    assert!(strict.get("blockers").is_none(), "{strict:#}");
    // `--deny-unused` adds exactly the definite findings.
    let denied = run_json(root, &["audit", "--strict", "--deny-unused"], 1);
    let unused: Vec<&Value> = denied["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["code"] == "unused_intermediate")
        .collect();
    assert_eq!(unused.len(), 3, "{unused:?}");

    let human = String::from_utf8(anneal(root, &["audit"]).stdout).unwrap();
    assert!(human.contains("Graph hygiene · "), "{human}");
    assert!(human.contains("3 definite unused, 4 uncertain"), "{human}");
}

#[test]
fn closed_entrypoints_make_generator_chains_definite_and_strict_enforceable() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\n"),
        (
            "BUILD",
            r#"
genrule(name = "fixture", outs = ["f.txt"], cmd = "echo ok > f.txt", deterministic = True)
command_test(name = "suite", deps = {"//:fixture": "f.txt"}, cmd = "test -s f.txt")
genrule(name = "release", outs = ["release.txt"], cmd = "echo r > release.txt", deterministic = True)
genrule(name = "legacy_config", outs = ["legacy.json"], cmd = "echo '{}' > legacy.json", deterministic = True)
genrule(name = "legacy_report", deps = {"//:legacy_config": "legacy.json"}, outs = ["report.txt"], cmd = "cp legacy.json report.txt", deterministic = True)
"#,
        ),
    ]);
    let root = tmp.path();
    commit(root);

    // Open policy: the legacy chain is uncertain and never blocks.
    let open = run_json(root, &["audit", "--strict"], 0);
    assert_eq!(
        subjects(&open, "heuristics", "unreachable_intermediate"),
        ["//:legacy_config"]
    );
    assert_eq!(
        subjects(&open, "facts", "unconsumed_producer"),
        ["//:legacy_report", "//:release"]
    );
    run_json(root, &["audit", "--strict", "--deny-unused"], 0);
    // --deny-unused only applies to strict audits.
    assert_eq!(
        anneal(root, &["audit", "--deny-unused"]).status.code(),
        Some(2)
    );

    // Declaring entrypoints closes the world: the release artifact is intended
    // and loses its zero-consumer advice; the legacy chain becomes definite.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoints = [\"//:release\"]\n",
    );
    let closed = run_json(root, &["audit", "--strict"], 0);
    assert_eq!(closed["hygiene"]["entrypoints"], "closed");
    assert_eq!(closed["hygiene"]["roots"]["entrypoint"], 1);
    assert_eq!(
        subjects(&closed, "facts", "unused_intermediate"),
        ["//:legacy_config", "//:legacy_report"]
    );
    assert!(subjects(&closed, "facts", "unconsumed_producer")
        .iter()
        .all(|s| s != "//:release"));
    assert!(closed["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["kind"] == "prune_unused_intermediate" && p["subject"] == "//:legacy_report"));

    // Repository policy enforces it in CI without extra flags.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoints = [\"//:release\"]\nunused_intermediates = \"deny\"\n",
    );
    let denied = run_json(root, &["audit", "--strict"], 1);
    assert_eq!(denied["hygiene"]["unused_intermediates"], "deny");
    assert_eq!(
        denied["blockers"],
        json!([
            {"code": "unused_intermediate", "subject": "//:legacy_config"},
            {"code": "unused_intermediate", "subject": "//:legacy_report"}
        ])
    );
    // A non-strict audit reports without failing.
    run_json(root, &["audit"], 0);

    // A CI request outside the declared list is still honored as a root.
    put(
        root,
        ".github/workflows/ci.yml",
        "jobs:\n  r:\n    steps:\n      - run: anneal build //:legacy_report\n",
    );
    commit(root);
    let requested = run_json(root, &["audit", "--strict"], 0);
    assert!(subjects(&requested, "facts", "unused_intermediate").is_empty());
    assert_eq!(requested["hygiene"]["roots"]["mentioned"], 1);
}

#[test]
fn invalid_or_stale_policy_fails_closed_without_definite_claims() {
    let tmp = common::workspace(&[
        (".gitignore", ".anneal/\n"),
        (
            "BUILD",
            r#"
command_test(name = "suite", cmd = "true")
filegroup(name = "orphan", srcs = [])
"#,
        ),
    ]);
    let root = tmp.path();
    commit(root);
    let baseline = run_json(root, &["audit"], 0);
    assert_eq!(
        subjects(&baseline, "facts", "unused_intermediate"),
        ["//:orphan"]
    );

    // A misspelled key is a schema error, not a silent open policy.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoint = [\"//:suite\"]\n",
    );
    let typo = run_json(root, &["audit", "--strict"], 1);
    assert_eq!(
        subjects(&typo, "facts", "invalid_audit_policy"),
        ["anneal.toml"]
    );
    assert_eq!(typo["hygiene"]["complete"], false);
    assert!(subjects(&typo, "facts", "unused_intermediate").is_empty());
    assert_eq!(
        subjects(&typo, "heuristics", "unreachable_intermediate"),
        ["//:orphan"]
    );

    for bad in [
        "entrypoints = [\"//:suite[test]\"]",
        "entrypoints = [\"suite\"]",
        "unused_intermediates = \"error\"",
    ] {
        put(root, "anneal.toml", &format!("[audit]\n{bad}\n"));
        let report = run_json(root, &["audit"], 0);
        assert_eq!(
            subjects(&report, "facts", "invalid_audit_policy"),
            ["anneal.toml"],
            "{bad}"
        );
    }

    // A stale entrypoint is a strict blocker; other evidence stays definite.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoints = [\"//gone:artifact\", \"//:suite\"]\n",
    );
    let stale = run_json(root, &["audit", "--strict"], 1);
    assert!(stale["blockers"]
        .as_array()
        .unwrap()
        .contains(&json!({"code": "audit_entrypoint_unmatched", "subject": "//gone:artifact"})));
    assert_eq!(
        subjects(&stale, "facts", "unused_intermediate"),
        ["//:orphan"]
    );

    // An invalid [verify] policy hides required roots, so nothing is definite.
    put(
        root,
        "anneal.toml",
        "[[verify.required]]\ntarget = \"//:missing\"\nkind = \"test\"\n",
    );
    let partial = run_json(root, &["audit"], 0);
    assert_eq!(partial["hygiene"]["complete"], false);
    assert!(subjects(&partial, "facts", "unused_intermediate").is_empty());
    assert!(
        finding(&partial, "unreachable_intermediate", "//:orphan")["evidence"]
            .to_string()
            .contains("[verify] is invalid")
    );
}

#[test]
fn requests_outside_git_and_unselected_output_groups_are_uncertain_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // No Git: the bounded workspace walk supplies task runner files.
    put(
        root,
        "BUILD",
        r#"
genrule(name = "report", outs = ["r.txt"], cmd = "echo r > r.txt", deterministic = True)
filegroup(name = "report_inputs", srcs = [])
genrule(name = "bundle", deps = {"//:report_inputs": "in"}, outs = ["b.txt"], cmd = "echo b > b.txt", deterministic = True)
pnpm_workspace(
    name = "web",
    scripts = {
        "build": {"kind": "build", "output_dirs": ["dist"]},
        "storybook": {"kind": "build", "output_dirs": ["storybook-static"]},
    },
)
command_test(name = "e2e", deps = {"//:web[build]": "dist"}, cmd = "test -d dist")
"#,
    );
    put(
        root,
        "package.json",
        "{\"scripts\":{\"build\":\"vite build\"}}\n",
    );
    put(root, "justfile", "bundle:\n    anneal build //:bundle\n");
    let report = run_json(root, &["audit"], 0);
    assert_eq!(report["summary"]["git_repo"], false);
    assert_eq!(
        report["hygiene"]["complete"], true,
        "{:#}",
        report["hygiene"]
    );
    let flagged = hygiene_subjects(&report);
    assert!(
        !flagged
            .iter()
            .any(|s| s == "//:bundle" || s == "//:report_inputs"),
        "{flagged:?}"
    );
    assert_eq!(
        subjects(&report, "facts", "unconsumed_producer"),
        ["//:bundle", "//:report"]
    );

    let output = finding(&report, "unused_output", "//:web[storybook]");
    assert_eq!(output["basis"], "heuristic");
    assert_eq!(output["severity"], "info");
    assert_eq!(report["hygiene"]["unused_outputs"], 1);
    // Advisory only, even with the strictest hygiene policy. The justfile
    // request keeps the bundle chain out of the closed policy's findings.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoints = [\"//:report\"]\nunused_intermediates = \"deny\"\n",
    );
    let strict = run_json(root, &["audit", "--strict"], 0);
    assert!(strict.get("blockers").is_none(), "{strict:#}");
    assert_eq!(strict["hygiene"]["definite_unused"], 0);
}

#[test]
fn strict_and_no_new_gaps_verification_enforce_definite_unused_intermediates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pytest_ok = "printf '%s\\n' \
        'tests/test_app.py::test_one PASSED [100%]' \
        '=== 1 passed in 0.01s ==='";
    put(root, ".gitignore", ".anneal/\n");
    put(root, "covered.py", "X = 1\n");
    let suite = format!("command_test(name=\"suite\", srcs=[\"covered.py\"], cmd={pytest_ok:?})\n");
    let legacy =
        "genrule(name=\"legacy\", outs=[\"l.txt\"], cmd=\"echo l > l.txt\", deterministic=True)\n";
    put(root, "BUILD", &format!("{suite}{legacy}"));
    commit(root);

    // Default policy: hygiene does not change strict verification.
    let advisory = run_json(root, &["verify", "--full", "--strict"], 0);
    assert_eq!(advisory["ok"], true, "{advisory:#}");

    // No direct requests or exports: every unreachable generator is definite.
    put(
        root,
        "anneal.toml",
        "[audit]\nentrypoints = []\nunused_intermediates = \"deny\"\n",
    );
    commit(root);
    let strict = run_json(root, &["verify", "--full", "--strict"], 1);
    assert_eq!(
        strict["blockers"],
        json!([{"code": "unused_intermediate", "subject": "//:legacy"}])
    );

    // Adopt with a baseline: the existing gap is tolerated, a new one is not.
    run_json(root, &["baseline", "create"], 0);
    let tolerated = run_json(root, &["verify", "--full", "--no-new-gaps"], 0);
    assert_eq!(tolerated["baseline_gaps"], 1, "{tolerated:#}");

    let added =
        "genrule(name=\"scratch\", outs=[\"s.txt\"], cmd=\"echo s > s.txt\", deterministic=True)\n";
    put(root, "BUILD", &format!("{suite}{legacy}{added}"));
    let regressed = run_json(root, &["verify", "--full", "--no-new-gaps"], 1);
    assert_eq!(
        regressed["blockers"],
        json!([{"code": "unused_intermediate", "subject": "//:scratch"}])
    );
}
