//! Real pnpm: one portable `pnpm_workspace` installation serves every matching
//! checkout, whatever its scripts declare (`docs/pnpm-sharing.md`).
//!
//! The fixture has a workspace member, three pinned registry packages and a
//! bin. pnpm records the install directory in that bin's shims. The run
//! covers a non-deterministic build and test plus one deterministic build.
//! Checkouts share an Anneal store. The first checkout's warm trees are
//! deleted before the others run, so any reference left in the snapshot
//! would fail there. A checkout-dependent `link:` keeps its install private,
//! and an install that cannot be made portable fails instead of sharing.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, Digest, Label, OptLevel, Platform};
use anneal_exec::{ActionResult, LocalExecutor};
use anneal_loader::load_package;
use anneal_rules::builtin_rules;

fn debug() -> Configuration {
    Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    )
}

/// `(name, package.json, files)` for each registry package.
type Package<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
const PACKAGES: &[Package<'_>] = &[
    (
        "helper",
        r#"{"name":"helper","version":"1.0.0","main":"index.js"}"#,
        &[("index.js", "module.exports = 'helped';\n")],
    ),
    (
        "tiny",
        r#"{"name":"tiny","version":"1.0.0","main":"index.js","dependencies":{"helper":"1.0.0"}}"#,
        &[("index.js", "module.exports = 42;\n")],
    ),
    // `tool` imports `helper` without declaring it, as many CLIs do: only
    // pnpm's hoisted `.pnpm/node_modules` (and the shim's NODE_PATH) has it.
    (
        "tool",
        r#"{"name":"tool","version":"1.0.0","bin":{"tool":"cli.js"}}"#,
        &[(
            "cli.js",
            r#"#!/usr/bin/env node
const fs = require('node:fs');
const path = require('node:path');
const root = process.env.WORKSPACE_ROOT;
const roots = [root, fs.realpathSync(root)].map((dir) => dir + path.sep);
const entries = (process.env.NODE_PATH || '').split(path.delimiter).filter(Boolean);
for (const entry of entries) {
  if (!roots.some((dir) => path.resolve(entry).startsWith(dir))) {
    console.error('NODE_PATH leaves the sandbox: ' + entry);
    process.exit(3);
  }
}
if (!entries.some((entry) => fs.existsSync(path.join(entry, 'helper')))) {
  console.error('NODE_PATH misses the hoisted packages: ' + process.env.NODE_PATH);
  process.exit(4);
}
console.log('tool:' + require('helper'));
"#,
        )],
    ),
];

struct Registry {
    lock_packages: String,
    tarballs: BTreeMap<String, Vec<u8>>,
}

fn registry() -> Registry {
    let mut lock_packages = String::new();
    let mut tarballs = BTreeMap::new();
    for (name, manifest, files) in PACKAGES {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("package");
        fs::create_dir(&pkg).unwrap();
        fs::write(pkg.join("package.json"), manifest).unwrap();
        for (file, body) in *files {
            fs::write(pkg.join(file), body).unwrap();
        }
        let tgz = dir.path().join("p.tgz");
        let status = std::process::Command::new("tar")
            .args(["czf", tgz.to_str().unwrap(), "package"])
            .env("COPYFILE_DISABLE", "1")
            .current_dir(dir.path())
            .status()
            .expect("tar available");
        assert!(status.success());
        let bytes = fs::read(&tgz).unwrap();
        let sri = format!(
            "sha512-{}",
            base64(anneal_core::Sha512Digest::of(&bytes).as_bytes())
        );
        let bin = if *name == "tool" {
            "\n    hasBin: true"
        } else {
            ""
        };
        lock_packages.push_str(&format!(
            "  {name}@1.0.0:\n    resolution: {{integrity: {sri}, tarball: @URL@/{name}-1.0.0.tgz}}{bin}\n\n"
        ));
        tarballs.insert(format!("/{name}-1.0.0.tgz"), bytes);
    }
    Registry {
        lock_packages,
        tarballs,
    }
}

/// Serve each tarball once on loopback. Every fetch with a cold store hits it.
/// The URL is part of the lockfile, so a cold store reuses the same address.
fn serve(registry: &Registry, addr: &str) -> (String, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind(addr).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let tarballs = registry.tarballs.clone();
    let handle = std::thread::spawn(move || {
        for _ in 0..tarballs.len() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "truncated request");
                request.extend_from_slice(&buf[..n]);
            }
            let line = String::from_utf8_lossy(&request);
            let path = line.split_whitespace().nth(1).unwrap().to_owned();
            let body = &tarballs[&path];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        }
    });
    (url, handle)
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

const ROOT_MANIFEST: &str = r#"{
  "name": "web",
  "private": true,
  "dependencies": { "tiny": "1.0.0", "tool": "1.0.0", "lib": "workspace:*" },
  "scripts": {
    "inspect": "WORKSPACE_ROOT=\"$PWD\" tool > tool.txt && node \"$npm_execpath\" --filter lib run tools > member.txt && node inspect.js",
    "bundle": "node bundle.js",
    "test": "WORKSPACE_ROOT=\"$PWD\" tool && node -e \"if (require('lib') !== 'lib:42') process.exit(1)\""
  }
}
"#;

const MEMBER_MANIFEST: &str = r#"{
  "name": "lib",
  "version": "0.0.0",
  "main": "index.js",
  "dependencies": { "tiny": "1.0.0", "tool": "1.0.0" },
  "scripts": { "tools": "WORKSPACE_ROOT=\"$(cd ../.. && pwd)\" tool" }
}
"#;

/// One section per file, so the test needs no JSON parser.
const INSPECT: &str = r#"
const fs = require('node:fs');
const files = [
  'node_modules/.bin/tool',
  'packages/lib/node_modules/.bin/tool',
  'node_modules/.modules.yaml',
  'node_modules/.pnpm-workspace-state-v1.json',
  'tool.txt',
  'member.txt',
];
fs.writeFileSync('inspect.txt', files.map((file) =>
  '=== ' + file + '\n' + (fs.existsSync(file) ? fs.readFileSync(file, 'utf8') : '<missing>\n')).join(''));
"#;

fn write_checkout(root: &Path, registry: &Registry, settings: &str) {
    let web = root.join("web");
    fs::create_dir_all(web.join("packages/lib")).unwrap();
    fs::write(web.join("package.json"), ROOT_MANIFEST).unwrap();
    fs::write(
        web.join("pnpm-workspace.yaml"),
        format!("packages:\n  - packages/*\n{settings}"),
    )
    .unwrap();
    fs::write(web.join("packages/lib/package.json"), MEMBER_MANIFEST).unwrap();
    fs::write(
        web.join("packages/lib/index.js"),
        "module.exports = 'lib:' + require('tiny');\n",
    )
    .unwrap();
    fs::write(web.join("inspect.js"), INSPECT).unwrap();
    fs::write(
        web.join("bundle.js"),
        "require('node:fs').mkdirSync('dist', { recursive: true });\n\
         require('node:fs').writeFileSync('dist/out.txt', require('lib') + '\\n');\n",
    )
    .unwrap();
    fs::write(
        web.join("pnpm-lock.yaml"),
        format!(
            "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  excludeLinksFromLockfile: false\n\n\
             importers:\n\n  .:\n    dependencies:\n      lib:\n        specifier: workspace:*\n        \
             version: link:packages/lib\n      tiny:\n        specifier: 1.0.0\n        version: 1.0.0\n      \
             tool:\n        specifier: 1.0.0\n        version: 1.0.0\n\n  packages/lib:\n    dependencies:\n      \
             tiny:\n        specifier: 1.0.0\n        version: 1.0.0\n      tool:\n        specifier: 1.0.0\n        \
             version: 1.0.0\n\npackages:\n\n{}snapshots:\n\n  helper@1.0.0: {{}}\n\n  tiny@1.0.0:\n    \
             dependencies:\n      helper: 1.0.0\n\n  tool@1.0.0: {{}}\n",
            registry.lock_packages
        ),
    )
    .unwrap();
    // Only `bundle` may be cached. Sharing must not depend on that flag.
    fs::write(
        web.join("BUILD"),
        r#"pnpm_workspace(
    name = "web",
    scripts = {
        "inspect": {"kind": "build", "outputs": ["inspect.txt"]},
        "bundle": {"kind": "build", "output_dirs": ["dist"], "deterministic": True},
        "test": {"kind": "test"},
    },
)
"#,
    )
    .unwrap();
}

fn set_url(root: &Path, url: &str) {
    let lock = root.join("web/pnpm-lock.yaml");
    let text = fs::read_to_string(&lock).unwrap();
    fs::write(&lock, replace_url(&text, url)).unwrap();
}

/// Point every `tarball:` at `url`, keeping the path (the store key ignores it).
fn replace_url(text: &str, url: &str) -> String {
    text.lines()
        .map(|line| match line.find("tarball: ") {
            Some(at) => {
                let rest = &line[at + 9..];
                let path = &rest[rest.rfind('/').unwrap()..];
                format!("{}tarball: {url}{path}", &line[..at])
            }
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

struct Run {
    actions: Vec<Action>,
    results: Vec<ActionResult>,
}

impl Run {
    fn find(&self, needle: &str) -> (&Action, &ActionResult) {
        let i = self
            .actions
            .iter()
            .position(|a| a.name().contains(needle))
            .unwrap_or_else(|| panic!("no action containing {needle:?}"));
        (&self.actions[i], &self.results[i])
    }

    fn install_key(&self) -> Digest {
        self.find("pnpm_workspace install")
            .0
            .state_owner()
            .unwrap()
            .key
    }

    fn hit(&self, needle: &str) -> bool {
        self.find(needle).1.cache_hit
    }

    fn output(&self, exec: &LocalExecutor, needle: &str, name: &str) -> Vec<u8> {
        let digest = self.find(needle).1.outputs[name];
        exec.cas().get(&digest).unwrap().unwrap()
    }
}

fn analyze(root: &Path, exec: &LocalExecutor) -> Vec<Action> {
    let registry = builtin_rules();
    let graph = load_package(root, "web", &registry).unwrap();
    Analyzer::new(&graph, &registry, &debug(), root, exec.cas())
        .analyze(&Label::parse("//web:web").unwrap())
        .unwrap()
        .actions()
        .cloned()
        .collect()
}

fn build(root: &Path, exec: &LocalExecutor) -> Run {
    let actions = analyze(root, exec);
    let results = exec.execute_graph(&actions).unwrap();
    Run { actions, results }
}

fn build_ok(root: &Path, exec: &LocalExecutor) -> Run {
    let run = build(root, exec);
    for (action, result) in run.actions.iter().zip(&run.results) {
        assert!(
            result.success(),
            "{}: {:?}",
            action.name(),
            result.failure_output
        );
        if action.is_test() {
            assert_eq!(result.test_exit_code, Some(0), "{}", action.name());
        }
    }
    run
}

/// A checkout whose `.anneal/store` is the given shared Anneal store.
fn shared_checkout(store: &Path) -> (tempfile::TempDir, LocalExecutor) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".anneal")).unwrap();
    std::os::unix::fs::symlink(store, dir.path().join(".anneal/store")).unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    (dir, exec)
}

fn sections(report: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8(report.to_vec()).unwrap();
    text.split("=== ")
        .filter(|s| !s.is_empty())
        .map(|s| {
            let (name, body) = s.split_once('\n').unwrap();
            (name.to_owned(), body.to_owned())
        })
        .collect()
}

/// The restored installation names no checkout and runs bins from either importer.
fn assert_portable(report: &[u8], roots: &[&Path]) {
    let text = String::from_utf8(report.to_vec()).unwrap();
    for root in roots {
        for spelling in [root.to_path_buf(), root.canonicalize().unwrap()] {
            let spelling = spelling.to_string_lossy().into_owned();
            assert!(!text.contains(&spelling), "{spelling} leaked:\n{text}");
        }
    }
    let files = sections(report);
    for shim in [
        "node_modules/.bin/tool",
        "packages/lib/node_modules/.bin/tool",
    ] {
        let shim = &files[shim];
        assert!(shim.contains("NODE_PATH=\"$basedir/"), "{shim}");
        assert!(!shim.starts_with("#!/bin/sh\n"), "declared shell: {shim}");
    }
    let modules = &files["node_modules/.modules.yaml"];
    assert!(!modules.contains("prunedAt"), "{modules}");
    assert!(
        modules.contains("\"storeDir\": \".pnpm-store/"),
        "{modules}"
    );
    assert_eq!(
        files["node_modules/.pnpm-workspace-state-v1.json"],
        "<missing>\n"
    );
    assert_eq!(files["tool.txt"], "tool:helped\n");
    assert!(files["member.txt"].contains("tool:helped\n"), "{text}");
}

#[test]
fn one_portable_install_serves_every_checkout_and_matches_cold_installs() {
    let registry = registry();
    let first = tempfile::tempdir().unwrap();
    let first_exec = LocalExecutor::new(first.path().join(".anneal")).unwrap();
    let store = first_exec.store().store_root().to_path_buf();
    write_checkout(first.path(), &registry, "");
    let (url, server) = serve(&registry, "127.0.0.1:0");
    set_url(first.path(), &url);

    let cold = build_ok(first.path(), &first_exec);
    server.join().unwrap();
    assert!(!cold.hit("pnpm_workspace install"));
    let key = cold.install_key();
    let inspect = cold.output(&first_exec, "build //web:web inspect", "inspect.txt");
    let bundle = cold.find("build //web:web bundle").1.outputs["dist"];
    assert_portable(&inspect, &[first.path()]);

    // Nothing in the first checkout's working trees may be needed again.
    drop(first_exec);
    fs::remove_dir_all(first.path().join(".anneal/local")).unwrap();

    let mut checkouts = Vec::new();
    for _ in 0..2 {
        let (dir, exec) = shared_checkout(&store);
        write_checkout(dir.path(), &registry, "");
        set_url(dir.path(), &url);
        let run = build_ok(dir.path(), &exec);
        assert_eq!(run.install_key(), key, "same inputs, same installation");
        assert!(run.hit("pnpm_workspace install"), "one install per store");
        assert!(
            run.hit("build //web:web bundle"),
            "deterministic script reuse"
        );
        assert!(
            !run.hit("build //web:web inspect"),
            "script cache is opt-in"
        );
        assert!(!run.hit("test //web:web test"), "script cache is opt-in");
        let shared = run.output(&exec, "build //web:web inspect", "inspect.txt");
        assert_eq!(shared, inspect, "restored installation differs");
        checkouts.push((dir, exec));
    }

    // Two manifest edits: the second reinstalls over a warm working tree.
    let (dir, exec) = &checkouts[0];
    let edit = |root: &Path, description: &str| {
        let manifest = root.join("web/packages/lib/package.json");
        let text = MEMBER_MANIFEST.replace(
            "\"main\"",
            &format!("\"description\": \"{description}\",\n  \"main\""),
        );
        fs::write(manifest, text).unwrap();
    };
    edit(dir.path(), "one");
    let run = build_ok(dir.path(), exec);
    assert!(!run.hit("pnpm_workspace install"));
    edit(dir.path(), "two");
    let warm = build_ok(dir.path(), exec);
    assert!(!warm.hit("pnpm_workspace install"));
    assert_ne!(warm.install_key(), key);
    let warm_inspect = warm.output(exec, "build //web:web inspect", "inspect.txt");
    assert_portable(&warm_inspect, &[first.path(), dir.path()]);
    assert_eq!(warm_inspect, inspect, "only the member description changed");

    // A cold store installs the same inputs from scratch, byte for byte.
    let lone = tempfile::tempdir().unwrap();
    let lone_exec = LocalExecutor::new(lone.path().join(".anneal")).unwrap();
    write_checkout(lone.path(), &registry, "");
    edit(lone.path(), "two");
    let (_, server) = serve(&registry, url.trim_start_matches("http://"));
    set_url(lone.path(), &url);
    let fresh = build_ok(lone.path(), &lone_exec);
    server.join().unwrap();
    assert!(!fresh.hit("pnpm_workspace install"));
    assert_eq!(fresh.install_key(), warm.install_key());
    assert_eq!(
        fresh.output(&lone_exec, "build //web:web inspect", "inspect.txt"),
        warm_inspect
    );
    assert_eq!(
        fresh.find("build //web:web bundle").1.outputs["dist"],
        bundle,
        "bundle output must not depend on the store or checkout"
    );
}

#[test]
fn script_cache_policy_never_changes_the_install_but_outside_links_do() {
    let registry = registry();
    let key = |deterministic: bool, link: bool| {
        let dir = tempfile::tempdir().unwrap();
        let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
        write_checkout(dir.path(), &registry, "");
        if !deterministic {
            let build = dir.path().join("web/BUILD");
            let text = fs::read_to_string(&build).unwrap();
            fs::write(build, text.replace(", \"deterministic\": True", "")).unwrap();
        }
        if link {
            let lock = dir.path().join("web/pnpm-lock.yaml");
            let text = fs::read_to_string(&lock).unwrap().replacen(
                "\n  packages/lib:\n    dependencies:\n",
                "\n  packages/lib:\n    dependencies:\n      shared:\n        \
                 specifier: link:../../../shared\n        version: link:../../../shared\n",
                1,
            );
            fs::write(lock, text).unwrap();
        }
        analyze(dir.path(), &exec)
            .iter()
            .find_map(|a| a.state_owner().map(|s| s.key))
            .unwrap()
    };
    // Different checkouts, with and without a cacheable script.
    assert_eq!(key(true, false), key(false, false));
    // A link out of the package reads a different tree in each checkout.
    assert_ne!(key(false, true), key(false, true));
    assert_ne!(key(true, true), key(true, true));
}

#[test]
fn an_install_that_cannot_be_relocated_fails_instead_of_sharing() {
    let registry = registry();
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    // pnpm links packages into its working store, which no snapshot contains.
    write_checkout(dir.path(), &registry, "enableGlobalVirtualStore: true\n");
    // Reject the unsupported layout before starting a network fetch.
    let rules = builtin_rules();
    let graph = load_package(dir.path(), "web", &rules).unwrap();
    let error = Analyzer::new(&graph, &rules, &debug(), dir.path(), exec.cas())
        .analyze(&Label::parse("//web:web").unwrap())
        .expect_err("global virtual store should fail analysis")
        .to_string();
    assert!(error.contains("enableGlobalVirtualStore"), "{error}");
    assert!(error.contains("node_modules"), "{error}");
}
