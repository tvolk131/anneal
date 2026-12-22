//! Integration and pin-validation tests for `github_repository` and `git_repository`.
//!
//! Uses loopback HTTP fixtures (never live network) to verify:
//! - canonical GitHub archive URL and default `<repo>-<rev>` prefix derivation,
//! - explicit `archive_url` mirrors for GitHub and non-GitHub remotes (`.tar.gz` and `.zip`),
//! - SHA-256 and SHA-512 SRI pins, hash verification before extraction, and `FixedOutputMismatch`,
//! - offline CAS cache reuse after the mirror exits and cross-rule SHA-256 FOD cache sharing,
//! - repinning to a new commit/checksum producing a fresh immutable tree digest,
//! - rejection of invalid/unpinned revisions, missing/malformed hashes, unsafe remotes,
//!   and `archive_url` values not pinning the full 40-hex commit in their path,
//! - isolation guarantees (no host `git` invocation, no git config, no repo scripts executed,
//!   symlinked/missing `strip_prefix` failures).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use anneal_action::{Action, ArtifactKind, CachePolicy, InputSource};
use anneal_analysis::{demanded_actions, Analyzer};
use anneal_core::{AxisValues, Configuration, Digest, ExecMode, Label, Platform, Sha512Digest};
use anneal_exec::{ExecError, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::{
    builtin_rules, Analysis, ArtifactSource, AttrType, Attrs, GitRepository, GithubRepository,
    Rule, TestContext,
};

const REV_A: &str = "0123456789abcdef0123456789abcdef01234567";
const REV_B: &str = "fedcba9876543210fedcba9876543210fedcba98";

fn host_config() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            exec_mode: ExecMode::Incremental,
            ..Default::default()
        },
    )
}

fn analyze_rule(
    rule: &dyn Rule,
    label: &str,
    attrs: &Attrs,
    root: &std::path::Path,
    exec: &LocalExecutor,
) -> Result<(Analysis, TestContext), String> {
    let tc = TestContext::new().rule_kind(rule.kind());
    let cfg = host_config();
    let label = Label::parse(label).unwrap();
    let ctx = tc.context(label, attrs, &cfg, root, exec.cas(), &[]);
    let analysis = rule.analyze(&ctx).map_err(|e| e.to_string())?;
    Ok((analysis, tc))
}

/// Build a `.tar.gz` archive containing the given `(relative_path, contents)` files.
fn make_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let mut roots = Vec::new();
    for (rel, content) in entries {
        let dest = tmp.path().join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&dest, content).unwrap();
        let top = std::path::Path::new(rel)
            .components()
            .next()
            .unwrap()
            .as_os_str()
            .to_string_lossy()
            .into_owned();
        if !roots.contains(&top) {
            roots.push(top);
        }
    }
    let tar = Command::new("tar")
        .current_dir(tmp.path())
        .env("COPYFILE_DISABLE", "1")
        .arg("czf")
        .arg("-")
        .args(&roots)
        .output()
        .expect("run tar");
    assert!(
        tar.status.success(),
        "tar failed: {}",
        String::from_utf8_lossy(&tar.stderr)
    );
    tar.stdout
}

/// Build a tiny valid uncompressed ZIP archive with Unix file modes in memory.
fn make_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data, mode) in entries {
        let offset = out.len() as u32;
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&((mode & 0xffff) << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Start a one-shot loopback HTTP server serving `body` at `path`.
/// Returns `(url, request_count)` so tests can confirm offline cache hits never connect again.
fn serve_once(path: &str, body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}{path}");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        hits_bg.fetch_add(1, Ordering::SeqCst);
        for line in BufReader::new(&stream).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(&body).unwrap();
    });
    (url, hits)
}

/// Parse an `anneal-tree-v1` binary manifest from the CAS into `path -> file bytes` for regular files.
fn read_tree_files(exec: &LocalExecutor, tree_digest: &Digest) -> BTreeMap<String, Vec<u8>> {
    let raw = exec
        .cas()
        .get(tree_digest)
        .unwrap()
        .expect("tree manifest present in CAS");
    const MAGIC: &[u8] = b"anneal-tree-v1\n";
    assert!(raw.starts_with(MAGIC), "expected anneal-tree-v1 magic");
    let mut cur = &raw[MAGIC.len()..];

    fn take_u64(cur: &mut &[u8]) -> u64 {
        let (head, rest) = cur.split_at(8);
        *cur = rest;
        u64::from_le_bytes(head.try_into().unwrap())
    }
    fn take_bytes<'a>(cur: &mut &'a [u8]) -> &'a [u8] {
        let len = take_u64(cur) as usize;
        let (head, rest) = cur.split_at(len);
        *cur = rest;
        head
    }

    let count = take_u64(&mut cur);
    let mut files = BTreeMap::new();
    for _ in 0..count {
        let path = std::str::from_utf8(take_bytes(&mut cur))
            .unwrap()
            .to_owned();
        let kind = cur[0];
        cur = &cur[1..];
        match kind {
            0 => {}
            1 => {
                let _executable = cur[0];
                cur = &cur[1..];
                let (digest_bytes, rest) = cur.split_at(32);
                cur = rest;
                let hex: String = digest_bytes.iter().map(|b| format!("{b:02x}")).collect();
                let d = Digest::from_hex(&hex).unwrap();
                let bytes = exec.cas().get(&d).unwrap().unwrap();
                files.insert(path, bytes);
            }
            2 => {
                let _target = take_bytes(&mut cur);
            }
            other => panic!("unexpected tree entry kind: {other}"),
        }
    }
    assert!(cur.is_empty(), "trailing bytes in tree manifest");
    files
}

#[test]
fn schemas_and_canonical_github_urls_and_isolation_invariants() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    // Schema contracts for both rules.
    assert_eq!(GithubRepository.kind(), "github_repository");
    assert_eq!(GitRepository.kind(), "git_repository");
    let gh_schema: BTreeMap<_, _> = GithubRepository
        .schema()
        .iter()
        .map(|s| (s.name, (s.ty, s.required)))
        .collect();
    assert_eq!(gh_schema["repo"], (AttrType::String, true));
    assert_eq!(gh_schema["rev"], (AttrType::String, true));
    assert_eq!(gh_schema["sha256"], (AttrType::String, false));
    assert_eq!(gh_schema["sha512"], (AttrType::String, false));
    assert_eq!(gh_schema["archive_url"], (AttrType::String, false));
    assert_eq!(gh_schema["out_dir"], (AttrType::String, false));
    assert_eq!(gh_schema["strip_prefix"], (AttrType::String, false));
    assert_eq!(gh_schema["archive_type"], (AttrType::String, false));

    let git_schema: BTreeMap<_, _> = GitRepository
        .schema()
        .iter()
        .map(|s| (s.name, (s.ty, s.required)))
        .collect();
    assert_eq!(git_schema["remote"], (AttrType::String, true));
    assert_eq!(git_schema["rev"], (AttrType::String, true));
    assert_eq!(git_schema["sha256"], (AttrType::String, false));
    assert_eq!(git_schema["archive_url"], (AttrType::String, false));

    let dummy_sha = Digest::of(b"placeholder").to_hex();

    // github_repository derives https://github.com/<owner>/<repo>/archive/<rev>.tar.gz by default.
    let gh_attrs = Attrs::builder()
        .string("repo", "acme/widget")
        .string("rev", REV_A.to_ascii_uppercase())
        .string("sha256", &dummy_sha)
        .build();
    let (gh, gh_tc) = analyze_rule(
        &GithubRepository,
        "//deps:widget",
        &gh_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    assert!(
        gh_tc.source_paths().paths().is_empty(),
        "repository rule must read zero workspace sources during analysis"
    );
    assert_eq!(gh.actions.len(), 2);
    let (fetch, extract) = (&gh.actions[0], &gh.actions[1]);
    assert_eq!(
        fetch.fetch_url(),
        Some(format!("https://github.com/acme/widget/archive/{REV_A}.tar.gz").as_str())
    );
    assert!(
        fetch.command().is_empty(),
        "fetch must be native in-process FOD"
    );
    assert!(matches!(
        fetch.cache_policy(),
        CachePolicy::FixedOutput { .. }
    ));
    assert!(!extract.allows_network(), "extract must run offline");
    assert!(extract.is_local_extraction());
    assert!(
        !extract.toolchains().contains_key("git"),
        "extract must never invoke git"
    );
    assert!(
        extract
            .command()
            .iter()
            .any(|arg| arg.contains(&format!("widget-{REV_A}"))),
        "default strip_prefix must strip GitHub's <repo>-<rev> root"
    );
    let provided = &gh.providers.files.as_ref().unwrap().files;
    assert_eq!(provided.len(), 1);
    assert_eq!(provided[0].path, PathBuf::from("widget"));
    assert_eq!(provided[0].kind, ArtifactKind::Tree);

    // github_repository with archive_type = "zip" derives .zip and uses pure-Rust zip_extract.
    let gh_zip_attrs = Attrs::builder()
        .string("repo", "acme/widget")
        .string("rev", REV_A)
        .string("sha256", &dummy_sha)
        .string("archive_type", "zip")
        .build();
    let (gh_zip, _) = analyze_rule(
        &GithubRepository,
        "//deps:widget_zip",
        &gh_zip_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    assert_eq!(
        gh_zip.actions[0].fetch_url(),
        Some(format!("https://github.com/acme/widget/archive/{REV_A}.zip").as_str())
    );
    assert!(gh_zip.actions[1].zip_extract_spec().is_some());
    assert_eq!(
        gh_zip.actions[1]
            .zip_extract_spec()
            .unwrap()
            .strip_prefix
            .as_deref(),
        Some(format!("widget-{REV_A}").as_str())
    );
    assert!(
        gh_zip.actions[1].toolchains().is_empty(),
        "zip extraction must require no external toolchains"
    );

    // git_repository with a GitHub remote (.git suffix) derives the exact same canonical archive URL.
    let git_gh_attrs = Attrs::builder()
        .string("remote", "https://github.com/acme/widget.git")
        .string("rev", REV_A)
        .string("sha256", &dummy_sha)
        .build();
    let (git_gh, _) = analyze_rule(
        &GitRepository,
        "//deps:widget_git",
        &git_gh_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    assert_eq!(
        git_gh.actions[0].fetch_url(),
        Some(format!("https://github.com/acme/widget/archive/{REV_A}.tar.gz").as_str())
    );
    assert!(git_gh.actions[1]
        .command()
        .iter()
        .any(|arg| arg.contains(&format!("widget-{REV_A}"))));
}

#[test]
fn github_repository_loopback_tar_gz_extracts_caches_offline_and_repins() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    let mut prev_tree = None;
    for (rev, version) in [(REV_A, "v1"), (REV_B, "v2")] {
        let prefix = format!("widget-{rev}");
        let tarball = make_tar_gz(&[
            (
                &format!("{prefix}/README.md"),
                format!("widget {version}\n").as_bytes(),
            ),
            (&format!("{prefix}/.hidden"), b"dotfile-kept\n"),
            (
                &format!("{prefix}/src/lib.rs"),
                format!("pub const VER: &str = \"{version}\";\n").as_bytes(),
            ),
        ]);
        let sha = Digest::of(&tarball);
        let (url, hits) = serve_once(&format!("/acme/widget/archive/{rev}.tar.gz"), tarball);

        let attrs = Attrs::builder()
            .string("repo", "acme/widget")
            .string("rev", rev)
            .string("archive_url", &url)
            .string("sha256", sha.to_hex())
            .string("out_dir", "third_party/widget")
            .build();
        let (analysis, _) = analyze_rule(
            &GithubRepository,
            "//deps:widget",
            &attrs,
            tmp.path(),
            &exec,
        )
        .unwrap();
        let results = exec.execute_graph(&analysis.actions).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].success(), "{:?}", results[0].failure_output);
        assert!(results[1].success(), "{:?}", results[1].failure_output);
        assert_eq!(results[0].outputs["archive"], sha);
        assert!(!results[0].cache_hit);
        assert!(!results[1].cache_hit);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let tree_digest = results[1].outputs["third_party/widget"];
        let files = read_tree_files(&exec, &tree_digest);
        assert_eq!(
            files.get("README.md").map(Vec::as_slice),
            Some(format!("widget {version}\n").as_bytes())
        );
        assert_eq!(
            files.get(".hidden").map(Vec::as_slice),
            Some(b"dotfile-kept\n".as_slice())
        );
        assert_eq!(
            files.get("src/lib.rs").map(Vec::as_slice),
            Some(format!("pub const VER: &str = \"{version}\";\n").as_bytes())
        );
        assert!(
            !files.keys().any(|k| k.starts_with(&prefix)),
            "default <repo>-<rev> prefix must be stripped: {files:?}"
        );

        if let Some(old) = prev_tree.replace(tree_digest) {
            assert_ne!(
                old, tree_digest,
                "repinning must produce a distinct tree digest"
            );
        }

        // The one-shot loopback server has exited. Re-executing must hit offline caches.
        let again = exec.execute_graph(&analysis.actions).unwrap();
        assert!(again[0].cache_hit, "fetch must hit offline CAS cache");
        assert!(
            again[1].cache_hit,
            "extract must hit offline local_extraction cache"
        );
        assert_eq!(again[1].outputs["third_party/widget"], tree_digest);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn github_repository_zip_and_custom_strip_prefix_work_pure_rust() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    let zip_bytes = make_zip(&[
        (&format!("mono-{REV_A}/README.md"), b"root\n", 0o100644),
        (
            &format!("mono-{REV_A}/crates/sub/Cargo.toml"),
            b"[package]\nname = \"sub\"\n",
            0o100644,
        ),
        (
            &format!("mono-{REV_A}/crates/sub/src/lib.rs"),
            b"pub fn hi() {}\n",
            0o100644,
        ),
    ]);
    let sha = Digest::of(&zip_bytes);
    let (url, hits) = serve_once(&format!("/acme/mono/archive/{REV_A}.zip"), zip_bytes);

    let attrs = Attrs::builder()
        .string("repo", "acme/mono")
        .string("rev", REV_A)
        .string("archive_url", &url)
        .string("sha256", sha.to_hex())
        .string("strip_prefix", format!("mono-{REV_A}/crates/sub"))
        .build();
    let (analysis, _) =
        analyze_rule(&GithubRepository, "//deps:sub", &attrs, tmp.path(), &exec).unwrap();
    assert!(analysis.actions[1].zip_extract_spec().is_some());
    assert!(analysis.actions[1].toolchains().is_empty());

    let results = exec.execute_graph(&analysis.actions).unwrap();
    assert!(results[0].success() && results[1].success());
    let files = read_tree_files(&exec, &results[1].outputs["sub"]);
    assert_eq!(files.len(), 2);
    assert!(files.contains_key("Cargo.toml"));
    assert!(files.contains_key("src/lib.rs"));
    assert!(!files.contains_key("README.md"));

    // Offline cache hit after mirror exits.
    let again = exec.execute_graph(&analysis.actions).unwrap();
    assert!(again[0].cache_hit && again[1].cache_hit);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn git_repository_non_github_mirror_and_downstream_immutable_tree_consumption() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    // Non-GitHub mirror with a custom wrapper prefix + executable script inside archive.
    // The archive script must never be executed by Anneal.
    let tarball = make_tar_gz(&[
        ("mirror-root/VERSION", b"2.4.0\n"),
        (
            "mirror-root/configure",
            b"#!/bin/sh\necho SHOULD_NEVER_RUN >&2; exit 99\n",
        ),
        ("mirror-root/nested/data.txt", b"immutable-payload\n"),
    ]);
    let sha = Digest::of(&tarball);
    let (url, hits) = serve_once(&format!("/mirrors/libfoo-{REV_A}.tar.gz"), tarball);

    let attrs = Attrs::builder()
        .string("remote", "https://git.example.invalid/org/libfoo.git")
        .string("rev", REV_A)
        .string("archive_url", &url)
        .string("sha256", sha.to_hex())
        .string("strip_prefix", "mirror-root")
        .string("out_dir", "libfoo")
        .build();
    let (analysis, _) =
        analyze_rule(&GitRepository, "//deps:libfoo", &attrs, tmp.path(), &exec).unwrap();

    // Wire the exported ArtifactKind::Tree into a downstream sealed offline action.
    let exported = &analysis.providers.files.as_ref().unwrap().files[0];
    assert_eq!(exported.kind, ArtifactKind::Tree);
    let ArtifactSource::Output {
        action: producer_action,
        name: producer_output,
    } = &exported.source
    else {
        panic!("expected output-backed tree artifact");
    };

    // Borrow the already-resolved posix-runtime toolchain from the tar extract action.
    let runtime = analysis.actions[1]
        .toolchains()
        .get("posix-runtime")
        .unwrap()
        .clone();
    let consumer = Action::builder(
        "consume libfoo",
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "set -eu\n\
             cat repo/VERSION repo/nested/data.txt > summary.txt\n\
             if sh -c 'echo mutated > repo/VERSION' 2>/dev/null; then\n\
               echo 'tree was unexpectedly writable' >&2\n\
               exit 1\n\
             fi\n"
                .to_owned(),
        ],
    )
    .toolchain(runtime)
    .data_tree_input(
        "repo",
        "repo",
        InputSource::Output {
            action: producer_action.clone(),
            name: producer_output.clone(),
        },
    )
    .output("summary", "summary.txt")
    .configured(host_config(), Vec::new())
    .try_build()
    .unwrap();

    let mut graph = analysis.actions;
    graph.push(consumer);

    let results = exec.execute_graph(&graph).unwrap();
    for r in &results {
        assert!(r.success(), "{:?}", r.failure_output);
    }
    let summary = exec
        .cas()
        .get(&results[2].outputs["summary"])
        .unwrap()
        .unwrap();
    assert_eq!(summary, b"2.4.0\nimmutable-payload\n");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

fn sha512_sri(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let digest = Sha512Digest::of(bytes);
    let raw = digest.as_bytes();
    let mut out = String::from("sha512-");
    for chunk in raw.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[test]
fn git_repository_explicit_archive_url_without_strip_prefix_and_sha512_pin() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    // Flat archive (no wrapper dir) pinned with SHA-512 SRI.
    let tarball = make_tar_gz(&[("hello.txt", b"flat-tree\n")]);
    let sha512 = sha512_sri(&tarball);
    let (url, hits) = serve_once(&format!("/flat/{REV_A}.tar.gz"), tarball);

    let attrs = Attrs::builder()
        .string("remote", "https://gitlab.example.invalid/team/flat.git")
        .string("rev", REV_A)
        .string("archive_url", &url)
        .string("sha512", &sha512)
        .build();
    let (analysis, _) =
        analyze_rule(&GitRepository, "//deps:flat", &attrs, tmp.path(), &exec).unwrap();

    let results = exec.execute_graph(&analysis.actions).unwrap();
    assert!(results[0].success() && results[1].success());
    let files = read_tree_files(&exec, &results[1].outputs["flat"]);
    assert_eq!(
        files.get("hello.txt").map(Vec::as_slice),
        Some(b"flat-tree\n".as_slice())
    );

    // Offline cache reuse for SHA-512 FOD.
    let again = exec.execute_graph(&analysis.actions).unwrap();
    assert!(again[0].cache_hit && again[1].cache_hit);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[test]
fn digest_mismatch_fails_closed_before_extraction_for_both_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    let expected_hash = Digest::of(b"expected-archive-bytes").to_hex();

    // 1. github_repository mismatch
    let bad_gh = b"tampered-github-bytes".to_vec();
    let bad_gh_digest = Digest::of(&bad_gh);
    let (gh_url, _) = serve_once(&format!("/acme/widget/archive/{REV_A}.tar.gz"), bad_gh);
    let gh_attrs = Attrs::builder()
        .string("repo", "acme/widget")
        .string("rev", REV_A)
        .string("archive_url", &gh_url)
        .string("sha256", &expected_hash)
        .build();
    let (gh_analysis, _) = analyze_rule(
        &GithubRepository,
        "//deps:bad_gh",
        &gh_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let err = exec.execute_graph(&gh_analysis.actions).unwrap_err();
    assert!(
        matches!(err, ExecError::FixedOutputMismatch { .. }),
        "expected FixedOutputMismatch, got: {err}"
    );
    assert!(
        !exec.cas().has(&bad_gh_digest),
        "mismatched bytes must never be admitted to CAS"
    );

    // 2. git_repository mismatch
    let bad_git = b"tampered-git-bytes".to_vec();
    let bad_git_digest = Digest::of(&bad_git);
    let (git_url, _) = serve_once(&format!("/mirror/{REV_A}.tar.gz"), bad_git);
    let git_attrs = Attrs::builder()
        .string("remote", "https://git.example.invalid/org/repo.git")
        .string("rev", REV_A)
        .string("archive_url", &git_url)
        .string("sha256", &expected_hash)
        .build();
    let (git_analysis, _) = analyze_rule(
        &GitRepository,
        "//deps:bad_git",
        &git_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let err = exec.execute_graph(&git_analysis.actions).unwrap_err();
    assert!(
        matches!(err, ExecError::FixedOutputMismatch { .. }),
        "expected FixedOutputMismatch, got: {err}"
    );
    assert!(
        !exec.cas().has(&bad_git_digest),
        "mismatched bytes must never be admitted to CAS"
    );
}

#[test]
fn sha256_fod_cache_is_shared_offline_across_github_and_git_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    let prefix = format!("shared-{REV_A}");
    let tarball = make_tar_gz(&[(&format!("{prefix}/file.txt"), b"shared-bytes\n")]);
    let sha = Digest::of(&tarball);
    let (url, hits) = serve_once(&format!("/acme/shared/archive/{REV_A}.tar.gz"), tarball);

    // First populate CAS via github_repository.
    let gh_attrs = Attrs::builder()
        .string("repo", "acme/shared")
        .string("rev", REV_A)
        .string("archive_url", &url)
        .string("sha256", sha.to_hex())
        .build();
    let (gh, _) = analyze_rule(
        &GithubRepository,
        "//deps:shared_gh",
        &gh_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let res1 = exec.execute_graph(&gh.actions).unwrap();
    assert!(res1[0].success() && res1[1].success());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Now analyze git_repository pointing at an unreachable loopback port with the same SHA-256.
    // Because FOD cache is content-addressed by SHA-256, it succeeds completely offline.
    let git_attrs = Attrs::builder()
        .string("remote", "https://git.example.invalid/acme/shared.git")
        .string("rev", REV_A)
        .string(
            "archive_url",
            format!("http://127.0.0.1:1/offline/{REV_A}.tar.gz"),
        )
        .string("sha256", sha.to_hex())
        .string("strip_prefix", &prefix)
        .build();
    let (git, _) = analyze_rule(
        &GitRepository,
        "//deps:shared_git",
        &git_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let res2 = exec.execute_graph(&git.actions).unwrap();
    assert!(res2[0].success() && res2[1].success());
    assert!(
        res2[0].cache_hit,
        "identical SHA-256 must hit FOD cache offline"
    );
    assert_eq!(
        read_tree_files(&exec, &res2[1].outputs["shared_git"])
            .get("file.txt")
            .map(Vec::as_slice),
        Some(b"shared-bytes\n".as_slice())
    );
}

#[test]
fn missing_or_symlinked_strip_prefix_fails_extraction_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();

    // 1. Archive lacks expected <repo>-<rev> top-level directory.
    let wrong_prefix_tar = make_tar_gz(&[("unexpected-dir/file.txt", b"oops\n")]);
    let sha = Digest::of(&wrong_prefix_tar);
    let (url, _) = serve_once(
        &format!("/acme/widget/archive/{REV_A}.tar.gz"),
        wrong_prefix_tar,
    );
    let attrs = Attrs::builder()
        .string("repo", "acme/widget")
        .string("rev", REV_A)
        .string("archive_url", &url)
        .string("sha256", sha.to_hex())
        .build();
    let (analysis, _) = analyze_rule(
        &GithubRepository,
        "//deps:missing_prefix",
        &attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let results = exec.execute_graph(&analysis.actions).unwrap();
    assert!(results[0].success());
    assert!(
        !results[1].success(),
        "extraction must fail when strip_prefix directory is absent"
    );

    // 2. Archive where strip_prefix is a symlink instead of a real directory.
    let sym_tmp = tempfile::tempdir().unwrap();
    let real_dir = sym_tmp.path().join("real");
    fs::create_dir_all(&real_dir).unwrap();
    fs::write(real_dir.join("secret.txt"), b"escaped\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("real", sym_tmp.path().join("link-prefix")).unwrap();
    let tar = Command::new("tar")
        .current_dir(sym_tmp.path())
        .env("COPYFILE_DISABLE", "1")
        .args(["czf", "-", "real", "link-prefix"])
        .output()
        .unwrap();
    assert!(tar.status.success());
    let sym_sha = Digest::of(&tar.stdout);
    let (sym_url, _) = serve_once(&format!("/mirror/sym-{REV_A}.tar.gz"), tar.stdout);
    let sym_attrs = Attrs::builder()
        .string("remote", "https://git.example.invalid/org/sym.git")
        .string("rev", REV_A)
        .string("archive_url", &sym_url)
        .string("sha256", sym_sha.to_hex())
        .string("strip_prefix", "link-prefix")
        .build();
    let (sym_analysis, _) = analyze_rule(
        &GitRepository,
        "//deps:sym_prefix",
        &sym_attrs,
        tmp.path(),
        &exec,
    )
    .unwrap();
    let sym_results = exec.execute_graph(&sym_analysis.actions).unwrap();
    assert!(sym_results[0].success());
    assert!(
        !sym_results[1].success(),
        "extraction must reject symlinked strip_prefix"
    );
}

#[test]
fn invalid_and_unknown_pins_fail_during_analysis() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let good_sha = Digest::of(b"ok").to_hex();
    let good_sri = sha512_sri(b"ok");

    // --- github_repository invalid pins ---
    let gh_cases: Vec<(Attrs, &str)> = vec![
        // Unpinned / invalid rev
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", "main")
                .string("sha256", &good_sha)
                .build(),
            "40-character hexadecimal",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", "v1.0.0")
                .string("sha256", &good_sha)
                .build(),
            "40-character hexadecimal",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", "01234567")
                .string("sha256", &good_sha)
                .build(),
            "40-character hexadecimal",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", &good_sha) // 64-hex sha256 swapped into rev
                .string("sha256", &good_sha)
                .build(),
            "40-character hexadecimal",
        ),
        // Missing / conflicting / malformed hash
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .build(),
            "sha256",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .string("sha512", &good_sri)
                .build(),
            "not both",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha256", "not-a-sha256")
                .build(),
            "invalid `sha256`",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha512", "not-an-sri")
                .build(),
            "invalid `sha512`",
        ),
        // Invalid repo slug
        (
            Attrs::builder()
                .string("repo", "https://github.com/acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "not a URL",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            ".git",
        ),
        (
            Attrs::builder()
                .string("repo", "just-owner")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "owner/repo",
        ),
        // Invalid archive_url (missing pinned commit)
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string(
                    "archive_url",
                    format!("https://mirror.example/archive/{REV_B}.tar.gz"),
                )
                .string("sha256", &good_sha)
                .build(),
            "full pinned commit",
        ),
        // Invalid out_dir / strip_prefix / archive_type
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .string("out_dir", "../escape")
                .build(),
            "out_dir",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .string("strip_prefix", "../escape")
                .build(),
            "strip_prefix",
        ),
        (
            Attrs::builder()
                .string("repo", "acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .string("archive_type", "rar")
                .build(),
            "archive_type",
        ),
    ];

    for (attrs, expected) in gh_cases {
        let err = analyze_rule(&GithubRepository, "//deps:bad", &attrs, tmp.path(), &exec)
            .err()
            .expect("invalid github_repository pin must fail");
        assert!(
            err.contains(expected),
            "expected error containing {expected:?}, got: {err}"
        );
    }

    // --- git_repository invalid pins ---
    let git_cases: Vec<(Attrs, &str)> = vec![
        // Non-GitHub remote without explicit archive_url
        (
            Attrs::builder()
                .string("remote", "https://gitlab.com/group/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "archive_url",
        ),
        // Unsafe / non-HTTP(S) remotes
        (
            Attrs::builder()
                .string("remote", "git@github.com:acme/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "HTTP(S)",
        ),
        (
            Attrs::builder()
                .string("remote", "ssh://git@github.com/acme/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "https://",
        ),
        (
            Attrs::builder()
                .string("remote", "git://github.com/acme/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "https://",
        ),
        (
            Attrs::builder()
                .string("remote", "file:///tmp/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "HTTP(S)",
        ),
        (
            Attrs::builder()
                .string("remote", "http://github.com/acme/widget")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "https://",
        ),
        (
            Attrs::builder()
                .string("remote", "https://token:secret@github.com/acme/widget.git")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "credentials",
        ),
        (
            Attrs::builder()
                .string("remote", "https://github.com/acme/widget#main")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "fragment",
        ),
        (
            Attrs::builder()
                .string("remote", "https://github.com/acme/widget?branch=main")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "query",
        ),
        // Malformed GitHub remote path without archive_url
        (
            Attrs::builder()
                .string("remote", "https://github.com/only-owner")
                .string("rev", REV_A)
                .string("sha256", &good_sha)
                .build(),
            "https://github.com/<owner>/<repo>",
        ),
        // archive_url missing pinned commit in path
        (
            Attrs::builder()
                .string("remote", "https://gitlab.com/group/widget.git")
                .string("rev", REV_A)
                .string(
                    "archive_url",
                    "https://gitlab.com/group/widget/-/archive/main/widget-main.tar.gz",
                )
                .string("sha256", &good_sha)
                .build(),
            "full pinned commit",
        ),
        (
            Attrs::builder()
                .string("remote", "https://gitlab.com/group/widget.git")
                .string("rev", REV_A)
                .string(
                    "archive_url",
                    format!("https://mirror.example/archive.tar.gz?rev={REV_A}"),
                )
                .string("sha256", &good_sha)
                .build(),
            "full pinned commit",
        ),
        (
            Attrs::builder()
                .string("remote", "https://gitlab.com/group/widget.git")
                .string("rev", REV_A)
                .string(
                    "archive_url",
                    format!("https://user:pass@mirror.example/{REV_A}.tar.gz"),
                )
                .string("sha256", &good_sha)
                .build(),
            "credentials",
        ),
    ];

    for (attrs, expected) in git_cases {
        let err = analyze_rule(&GitRepository, "//deps:bad", &attrs, tmp.path(), &exec)
            .err()
            .expect("invalid git_repository pin must fail");
        assert!(
            err.contains(expected),
            "expected error containing {expected:?}, got: {err}"
        );
    }
}

#[test]
fn build_file_end_to_end_loads_analyzes_and_consumes_repository_trees() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pkg = root.join("deps");
    fs::create_dir_all(&pkg).unwrap();
    let exec = LocalExecutor::new(root.join(".anneal")).unwrap();

    let gh_tar = make_tar_gz(&[(&format!("alpha-{REV_A}/msg.txt"), b"from-github\n")]);
    let gh_sha = Digest::of(&gh_tar).to_hex();
    let (gh_url, gh_hits) = serve_once(&format!("/acme/alpha/archive/{REV_A}.tar.gz"), gh_tar);

    let git_zip = make_zip(&[("beta-root/msg.txt", b"from-git\n", 0o100644)]);
    let git_sha = Digest::of(&git_zip).to_hex();
    let (git_url, git_hits) = serve_once(&format!("/mirrors/beta-{REV_B}.zip"), git_zip);

    fs::write(
        pkg.join("BUILD"),
        format!(
            r#"
github_repository(
    name = "alpha",
    repo = "acme/alpha",
    rev = "{REV_A}",
    archive_url = "{gh_url}",
    sha256 = "{gh_sha}",
)

git_repository(
    name = "beta",
    remote = "https://git.example.invalid/org/beta.git",
    rev = "{REV_B}",
    archive_url = "{git_url}",
    sha256 = "{git_sha}",
    strip_prefix = "beta-root",
    out_dir = "vendor/beta",
)

genrule(
    name = "bundle",
    deps = ["//deps:alpha", "//deps:beta"],
    outs = ["combined.txt"],
    cmd = "cat alpha/msg.txt vendor/beta/msg.txt > $(OUTS)",
    deterministic = True,
)
"#
        ),
    )
    .unwrap();

    let rules = builtin_rules();
    let cfg = host_config();
    let label = Label::parse("//deps:bundle").unwrap();
    let graph = load_package(root, "deps", &rules).unwrap();
    let analyzed = Analyzer::new(&graph, &rules, &cfg, root, exec.cas())
        .with_executor(&exec)
        .analyze(&label)
        .unwrap();
    let actions = demanded_actions(&analyzed, &label, false);
    assert_eq!(actions.len(), 5, "2 fetches + 2 extracts + 1 genrule");

    let results = exec.execute_graph(&actions).unwrap();
    for r in &results {
        assert!(r.success(), "{:?}", r.failure_output);
    }
    let combined_digest = results.last().unwrap().outputs["combined.txt"];
    assert_eq!(
        exec.cas().get(&combined_digest).unwrap().unwrap(),
        b"from-github\nfrom-git\n"
    );
    assert_eq!(gh_hits.load(Ordering::SeqCst), 1);
    assert_eq!(git_hits.load(Ordering::SeqCst), 1);

    // Offline rerun after both loopback servers have exited.
    let again = exec.execute_graph(&actions).unwrap();
    assert!(again.iter().all(|r| r.success() && r.cache_hit));
}
