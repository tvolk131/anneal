//! End-to-end outcome tests for external Starlark rule libraries:
//! `anneal libraries sync|check|update|list|pack|gc`, offline `@alias//`
//! loads, upgrades and reverts, conflicts and cycles, tampering, hostile
//! archives and sources, URL pins, and libraries packaged from the stdlib.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde_json::Value;

struct Env {
    _tmp: tempfile::TempDir,
    base: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let env = Env { _tmp: tmp, base };
        env.write("ws/anneal.toml", "");
        env
    }

    fn ws(&self) -> PathBuf {
        self.base.join("ws")
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.base.join(rel)
    }

    fn write(&self, rel: &str, body: &str) {
        let path = self.p(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn write_bytes(&self, rel: &str, body: &[u8]) {
        let path = self.p(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    /// A directory release `index/<name>/<version>/`.
    fn lib(&self, name: &str, version: &str, deps: &[(&str, &str, &str)], files: &[(&str, &str)]) {
        let dir = format!("index/{name}/{version}");
        self.write(
            &format!("{dir}/anneal-library.toml"),
            &library_toml(name, version, deps),
        );
        for (path, body) in files {
            self.write(&format!("{dir}/{path}"), body);
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            if k.starts_with("ANNEAL_") || k.to_ascii_lowercase().ends_with("_proxy") || k == "CI" {
                cmd.env_remove(k);
            }
        }
        cmd.env("ANNEAL_STORE_DIR", "local")
            .env("HOME", self.p("home"))
            .env("XDG_CACHE_HOME", self.p("xdg-cache"))
            .env("XDG_CONFIG_HOME", self.p("xdg-config"))
            .current_dir(self.ws())
            .args(args)
            .output()
            .expect("run anneal")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "anneal {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.ok(args);
        serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    /// Run expecting failure; returns stdout + stderr.
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.status.success(),
            "anneal {args:?} unexpectedly succeeded:\n{text}"
        );
        text
    }

    fn targets(&self) -> String {
        self.ok(&["describe", "--json"])
    }

    fn lock(&self) -> String {
        fs::read_to_string(self.ws().join("anneal.libraries.lock")).unwrap()
    }

    fn store_entries(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.ws().join(".anneal/libraries"))
            .map(|rd| {
                rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    }
}

fn library_toml(name: &str, version: &str, deps: &[(&str, &str, &str)]) -> String {
    let mut s =
        format!("[library]\nname = \"{name}\"\nversion = \"{version}\"\n\n[dependencies]\n");
    for (alias, lib, req) in deps {
        s.push_str(&format!(
            "{alias} = {{ library = \"{lib}\", version = \"{req}\" }}\n"
        ));
    }
    s
}

const QUOTE: &str = "def quote(s):\n    return \"'\" + s.replace(\"'\", \"'\\\"'\\\"'\") + \"'\"\n";

/// web_rules@VERSION: `site(name)` declares `<name>_v<digits>`, using shell_kit.
fn web(env: &Env, version: &str, shell_req: &str) {
    let tag = version.replace('.', "");
    env.lib(
        "web_rules",
        version,
        &[("shell", "shell_kit", shell_req)],
        &[
            (
                "defs.bzl",
                "load(\"@shell//:quote.bzl\", \"quote\")\n\
                     load(\"//private:version.bzl\", \"TAG\")\n\n\
                     def site(name, title = \"home\"):\n    \
                     genrule(\n        name = name + TAG,\n        outs = [name + \".html\"],\n        \
                     cmd = \"echo \" + quote(\"<h1>\" + title + \"</h1>\") + \" > \" + name + \".html\",\n    )\n",
            ),
            ("private/version.bzl", &format!("TAG = \"_v{tag}\"\n")),
            ("README.md", "# web_rules\n"),
        ],
    );
}

fn basic(env: &Env) {
    env.lib("shell_kit", "1.0.0", &[], &[("quote.bzl", QUOTE)]);
    env.lib(
        "shell_kit",
        "1.1.0",
        &[],
        &[("quote.bzl", QUOTE), ("extra.bzl", "X = 1\n")],
    );
    web(env, "2.0.0", "^1.0");
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"^2\" }\n",
    );
    env.write(
        "ws/BUILD",
        "load(\"@web//:defs.bzl\", \"site\")\nload(\"//macros:own.bzl\", \"own\")\n\nsite(name = \"hello\")\nown(name = \"mine\")\n",
    );
    env.write(
        "ws/macros/own.bzl",
        "def own(name):\n    filegroup(name = name, srcs = [\"BUILD\"])\n",
    );
}

#[test]
fn sync_load_upgrade_revert_and_gc() {
    let env = Env::new();
    basic(&env);

    let out = env.fails(&["describe", "--json"]);
    assert!(out.contains("has no anneal.libraries.lock"), "{out}");
    assert!(out.contains("anneal libraries sync"), "{out}");

    let sync = env.json(&["libraries", "sync", "--json"]);
    assert_eq!(sync["lock"], "written");
    assert_eq!(
        sync["materialized"],
        serde_json::json!(["shell_kit@1.1.0", "web_rules@2.0.0"])
    );
    let lock_v2 = env.lock();
    assert!(
        lock_v2.contains("[[root]]\nalias = \"web\"\nlibrary = \"web_rules\""),
        "{lock_v2}"
    );
    assert!(
        lock_v2.contains("deps = [\"shell=shell_kit\"]"),
        "{lock_v2}"
    );
    let targets = env.targets();
    assert!(
        targets.contains("//:hello_v200") && targets.contains("//:mine"),
        "{targets}"
    );

    // Idempotent and offline: nothing is read from sources, the lock is byte-stable.
    let again = env.json(&["libraries", "sync", "--json"]);
    assert_eq!(again["lock"], "unchanged");
    assert_eq!(again["source_reads"], 0);
    assert_eq!(again["materialized"], serde_json::json!([]));
    assert_eq!(env.lock(), lock_v2);
    assert_eq!(env.json(&["libraries", "check", "--json"])["ok"], true);

    // A newer release appears: sync keeps the locked version; update moves.
    web(&env, "2.1.0", "^1.1");
    assert_eq!(
        env.json(&["libraries", "sync", "--json"])["lock"],
        "unchanged"
    );
    assert!(env.targets().contains("//:hello_v200"));
    let update = env.json(&["libraries", "update", "web_rules", "--json"]);
    assert_eq!(
        update["changes"],
        serde_json::json!([{"library": "web_rules", "from": "2.0.0", "to": "2.1.0"}])
    );
    let lock_v21 = env.lock();
    assert!(env.targets().contains("//:hello_v210"));

    // Reverting the lock (as `git checkout` would) works offline from the store.
    fs::rename(env.p("index"), env.p("index-away")).unwrap();
    fs::write(env.ws().join("anneal.libraries.lock"), &lock_v2).unwrap();
    let targets = env.targets();
    assert!(
        targets.contains("//:hello_v200") && !targets.contains("hello_v210"),
        "{targets}"
    );
    assert_eq!(env.json(&["libraries", "check", "--json"])["ok"], true);
    assert_eq!(
        env.json(&["libraries", "sync", "--locked", "--json"])["source_reads"],
        0
    );

    // gc drops the unreferenced 2.1.0 tree; restoring that lock then needs sync.
    let gc = env.json(&["libraries", "gc", "--json"]);
    assert_eq!(gc["removed"].as_array().unwrap().len(), 1, "{gc}");
    fs::write(env.ws().join("anneal.libraries.lock"), &lock_v21).unwrap();
    let out = env.fails(&["describe", "--json"]);
    assert!(
        out.contains("web_rules@2.1.0` is not materialized"),
        "{out}"
    );
    assert!(out.contains("loads never fetch"), "{out}");
    let check = env.run(&["libraries", "check", "--json"]);
    assert_eq!(check.status.code(), Some(1));
    let check: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check["problems"][0]["code"], "not_materialized", "{check}");
    fs::rename(env.p("index-away"), env.p("index")).unwrap();
    let restored = env.json(&["libraries", "sync", "--locked", "--json"]);
    assert_eq!(
        restored["materialized"],
        serde_json::json!(["web_rules@2.1.0"])
    );
    assert!(env.targets().contains("//:hello_v210"));

    let list = env.ok(&["libraries", "list"]);
    assert!(
        list.contains("@web -> web_rules 2.1.0 [ok] local:web_rules/2.1.0"),
        "{list}"
    );
    assert!(list.contains("  @shell -> shell_kit 1.1.0 [ok]"), "{list}");
}

#[test]
fn conflicts_cycles_and_consumer_owned_edges() {
    let env = Env::new();
    basic(&env);
    web(&env, "2.1.0", "^1.1");

    // The consumer's direct pin constrains the transitive choice: web_rules
    // falls back to 2.0.0, whose requirement admits shell_kit 1.0.0.
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"^2\" }\nshell = { library = \"shell_kit\", version = \"=1.0.0\" }\n",
    );
    let sync = env.json(&["libraries", "sync", "--json"]);
    let libs: Vec<String> = sync["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            format!(
                "{}@{}",
                l["name"].as_str().unwrap(),
                l["version"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(libs, ["shell_kit@1.0.0", "web_rules@2.0.0"]);

    // An unsatisfiable pin names every requirer.
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"=2.1.0\" }\nshell = { library = \"shell_kit\", version = \"=1.0.0\" }\n",
    );
    let out = env.fails(&["libraries", "sync"]);
    assert!(
        out.contains("no version of library `shell_kit` satisfies every requirement"),
        "{out}"
    );
    assert!(
        out.contains("workspace (`@shell`) requires =1.0.0"),
        "{out}"
    );
    assert!(
        out.contains("web_rules@2.1.0 (`@shell`) requires ^1.1"),
        "{out}"
    );
    let out = env.fails(&["libraries", "sync", "--locked"]);
    assert!(out.contains("out of date"), "{out}");

    // Cycles between libraries are rejected at resolution.
    env.lib(
        "cyc_a",
        "1.0.0",
        &[("b", "cyc_b", "1")],
        &[("a.bzl", "load(\"@b//:b.bzl\", \"B\")\nA = B\n")],
    );
    env.lib(
        "cyc_b",
        "1.0.0",
        &[("a", "cyc_a", "1")],
        &[("b.bzl", "load(\"@a//:a.bzl\", \"A\")\nB = A\n")],
    );
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\na = { library = \"cyc_a\", version = \"1\" }\n",
    );
    let out = env.fails(&["libraries", "sync"]);
    assert!(
        out.contains("library dependency cycle: cyc_a@1.0.0 -> cyc_b@1.0.0 -> cyc_a@1.0.0"),
        "{out}"
    );

    // Unknown library, ambiguous sources, and a library choosing its own source.
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nnope = \"^1\"\n",
    );
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("`nope` was not found in any source"));
    fs::create_dir_all(env.p("index2/web_rules/2.0.0")).unwrap();
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\na = { path = \"../index\" }\nb = { path = \"../index2\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"^2\" }\n",
    );
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("offered by several sources (a, b)"));
    env.lib("sneaky", "1.0.0", &[], &[]);
    env.write(
        "index/sneaky/1.0.0/anneal-library.toml",
        "[library]\nname = \"sneaky\"\nversion = \"1.0.0\"\n[dependencies]\nx = { library = \"shell_kit\", version = \"1\", url = \"https://evil.example/x.tar.gz\" }\n",
    );
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nsneaky = \"1\"\n",
    );
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("libraries may not choose sources or URLs"));

    // Edges are owned by the declaring side: the workspace cannot load a
    // library's dependency, and a library cannot load what it did not declare.
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"^2\" }\nleaky = \"1\"\n",
    );
    env.lib(
        "leaky",
        "1.0.0",
        &[],
        &[("defs.bzl", "load(\"@web//:defs.bzl\", \"site\")\n")],
    );
    env.ok(&["libraries", "sync"]);
    env.write("ws/BUILD", "load(\"@shell//:quote.bzl\", \"quote\")\n");
    let out = env.fails(&["describe", "--json"]);
    assert!(
        out.contains("`@shell` is not a library declared by this workspace"),
        "{out}"
    );
    env.write("ws/BUILD", "load(\"@leaky//:defs.bzl\", \"site\")\n");
    let out = env.fails(&["describe", "--json"]);
    assert!(
        out.contains(
            "library `leaky@1.0.0` loads `@web`, which its anneal-library.toml does not declare"
        ),
        "{out}"
    );
}

#[test]
fn tampering_is_detected_and_loads_never_fetch() {
    let env = Env::new();
    basic(&env);
    env.ok(&["libraries", "sync"]);
    assert!(env.targets().contains("//:hello_v200"));

    // Edit a store file: load fails closed, check reports it, sync repairs it.
    let lock = env.lock();
    let tree = lock
        .split("name = \"web_rules\"")
        .nth(1)
        .and_then(|s| s.split("tree = \"sha256:").nth(1))
        .map(|s| s[..64].to_owned())
        .unwrap();
    let file = env
        .ws()
        .join(format!(".anneal/libraries/{tree}/private/version.bzl"));
    make_writable(&file);
    fs::write(&file, "TAG = \"_pwned\"\n").unwrap();
    let out = env.fails(&["describe", "--json"]);
    assert!(
        out.contains("does not match anneal.libraries.lock"),
        "{out}"
    );
    let check = env.run(&["libraries", "check", "--json"]);
    assert_eq!(check.status.code(), Some(1));
    let check: Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check["problems"][0]["code"], "tampered", "{check}");
    let repaired = env.json(&["libraries", "sync", "--json"]);
    assert_eq!(repaired["lock"], "unchanged");
    assert_eq!(
        repaired["materialized"],
        serde_json::json!(["web_rules@2.0.0"])
    );
    assert!(env.targets().contains("//:hello_v200"));

    // The published release changes under the lock: refused until accepted.
    fs::remove_dir_all(env.ws().join(".anneal/libraries")).unwrap();
    env.write(
        "index/web_rules/2.0.0/private/version.bzl",
        "TAG = \"_changed\"\n",
    );
    // A newer allowed release must not become a silent way around the pin.
    web(&env, "2.1.0", "^1.0");
    let out = env.fails(&["libraries", "sync"]);
    assert!(
        out.contains("content of `web_rules` 2.0.0 changed since it was locked"),
        "{out}"
    );
    assert!(out.contains("anneal libraries update web_rules"), "{out}");
    assert!(env.lock().contains("version = \"2.0.0\""));
    fs::remove_dir_all(env.p("index/web_rules/2.1.0")).unwrap();
    let out = env.fails(&["describe", "--json"]);
    assert!(
        out.contains("is not materialized"),
        "loads never fetch: {out}"
    );
    assert!(env
        .store_entries()
        .iter()
        .all(|e| !e.starts_with(&tree[..8])));
    let accepted = env.json(&["libraries", "update", "web_rules", "--json"]);
    assert_eq!(
        accepted["changes"],
        serde_json::json!([{"library": "web_rules", "from": "2.0.0", "to": "2.0.0"}])
    );
    assert!(env.targets().contains("//:hello_changed"));

    // A hand-edited lock is refused, not silently replaced.
    let lock = env.lock();
    fs::write(
        env.ws().join("anneal.libraries.lock"),
        lock.replace("alias = \"web\"", "alias = \"we b\""),
    )
    .unwrap();
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("invalid library alias"));
    assert!(env
        .fails(&["describe", "--json"])
        .contains("invalid library alias"));
    fs::write(env.ws().join("anneal.libraries.lock"), lock).unwrap();

    // Manifest drift is reported by check and refused by sync --locked.
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nweb = { library = \"web_rules\", version = \"^3\" }\n",
    );
    let check: Value =
        serde_json::from_slice(&env.run(&["libraries", "check", "--json"]).stdout).unwrap();
    assert_eq!(check["problems"][0]["code"], "lock_stale", "{check}");
    assert!(env
        .fails(&["libraries", "sync", "--locked"])
        .contains("does not satisfy `@web` = ^3"));
}

fn make_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
}

/// A gzip-compressed tar built from raw ustar headers, so hostile names and
/// entry types are written exactly as an attacker would.
type ArchiveMember<'a> = (&'a str, u8, &'a str, &'a [u8]);

fn raw_tar_gz(entries: &[ArchiveMember<'_>]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, kind, link, body) in entries {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", body.len()).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = *kind;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar.extend_from_slice(&h);
        tar.extend_from_slice(body);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }
    tar.extend([0u8; 1024]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

#[test]
fn hostile_archives_and_sources_are_refused() {
    let env = Env::new();
    env.write(
        "ws/anneal.libraries.toml",
        "[sources]\nlocal = { path = \"../index\" }\n\n[libraries]\nevil = \"1\"\n",
    );
    env.write("ws/BUILD", "load(\"@evil//:defs.bzl\", \"X\")\n");
    let manifest = library_toml("evil", "1.0.0", &[]);
    let m = manifest.as_bytes();
    let big = vec![0u8; 20 * 1024 * 1024];
    let cases: Vec<(&str, Vec<ArchiveMember<'_>>)> = vec![
        (
            "absolute paths, `..`",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("../evil.bzl", b'0', "", b"X = 1\n"),
            ],
        ),
        (
            "absolute paths, `..`",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("/tmp/evil.bzl", b'0', "", b"X = 1\n"),
            ],
        ),
        (
            "is a symlink",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("defs.bzl", b'2', "/etc/passwd", b""),
            ],
        ),
        (
            "is a hard link",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("defs.bzl", b'1', "anneal-library.toml", b""),
            ],
        ),
        (
            "is a device",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("defs.bzl", b'3', "", b""),
            ],
        ),
        (
            "equal ignoring case",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("defs.bzl", b'0', "", b"X = 1\n"),
                ("DEFS.bzl", b'0', "", b"X = 2\n"),
            ],
        ),
        (
            "is not allowed",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("install.sh", b'0', "", b"rm -rf /\n"),
            ],
        ),
        (
            "is not allowed",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("BUILD", b'0', "", b"genrule()\n"),
            ],
        ),
        (
            "decompression bomb",
            vec![
                ("anneal-library.toml", b'0', "", m),
                ("defs.bzl", b'0', "", &big),
            ],
        ),
        (
            "contains a manifest for `other`",
            vec![(
                "anneal-library.toml",
                b'0',
                "",
                library_toml("other", "1.0.0", &[]).leak().as_bytes(),
            )],
        ),
    ];
    for (expect, entries) in cases {
        env.write_bytes("index/evil/1.0.0.tar.gz", &raw_tar_gz(&entries));
        let out = env.fails(&["libraries", "sync"]);
        assert!(out.contains(expect), "expected {expect:?}:\n{out}");
        assert!(!env.p("evil.bzl").exists() && !Path::new("/tmp/evil.bzl").exists());
        assert!(
            env.store_entries().iter().all(|e| e.starts_with('.')),
            "nothing materialized: {:?}",
            env.store_entries()
        );
        assert!(!env.ws().join("anneal.libraries.lock").exists());
    }

    // A directory release containing a symlink is refused, not followed.
    fs::remove_file(env.p("index/evil/1.0.0.tar.gz")).unwrap();
    env.lib("evil", "1.0.0", &[], &[]);
    std::os::unix::fs::symlink("/etc/hosts", env.p("index/evil/1.0.0/defs.bzl")).unwrap();
    assert!(env.fails(&["libraries", "sync"]).contains("is a symlink"));

    // A wrapped, well-formed archive (GitHub-style top directory) is fine.
    fs::remove_dir_all(env.p("index/evil")).unwrap();
    env.write_bytes(
        "index/evil/1.0.0.tar.gz",
        &raw_tar_gz(&[
            ("evil-1.0.0/", b'5', "", b""),
            ("evil-1.0.0/anneal-library.toml", b'0', "", m),
            ("evil-1.0.0/defs.bzl", b'0', "", b"X = 1\n"),
            ("evil-1.0.0/.DS_Store", b'0', "", b"junk"),
        ]),
    );
    let sync = env.json(&["libraries", "sync", "--json"]);
    assert!(sync["libraries"][0]["archive"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    env.ok(&["describe", "--json"]);

    // Plain-http URLs to non-loopback hosts and unpinned URLs are rejected.
    env.write(
        "ws/anneal.libraries.toml",
        &format!("[libraries]\nevil = {{ url = \"http://example.com/evil.tar.gz\", sha256 = \"sha256:{}\" }}\n", "0".repeat(64)),
    );
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("plain http is allowed only for loopback"));
    env.write(
        "ws/anneal.libraries.toml",
        "[libraries]\nevil = { url = \"https://example.com/evil.tar.gz\" }\n",
    );
    assert!(env
        .fails(&["libraries", "sync"])
        .contains("requires `sha256"));
}

struct Server {
    url: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (Arc::clone(&hits), Arc::clone(&stop));
        let handle = thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req = String::new();
                if reader.read_line(&mut req).unwrap_or(0) == 0 {
                    continue;
                }
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                h.fetch_add(1, Ordering::SeqCst);
                match files.get(&path) {
                    Some(body) => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(body);
                    }
                    None => {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            }
        });
        Server {
            url,
            hits,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn url_archives_are_pinned_packed_deterministically_and_cached() {
    let env = Env::new();
    basic(&env);
    // Publish web_rules 3.0.0 as an archive outside any index.
    web(&env, "3.0.0", "^1");
    let src = env.p("index/web_rules/3.0.0");
    let pack = |out: &str| {
        env.json(&[
            "libraries",
            "pack",
            src.to_str().unwrap(),
            "--out",
            env.p(out).to_str().unwrap(),
            "--json",
        ])
    };
    let first = pack("dist/a.tar.gz");
    let second = pack("dist/b.tar.gz");
    assert_eq!(first["sha256"], second["sha256"]);
    let bytes = fs::read(env.p("dist/a.tar.gz")).unwrap();
    assert_eq!(
        bytes,
        fs::read(env.p("dist/b.tar.gz")).unwrap(),
        "pack is deterministic"
    );
    fs::remove_dir_all(&src).unwrap();
    let sha = first["sha256"].as_str().unwrap().to_owned();

    // Publishing into an index never overwrites a release with other bytes.
    let published = env.json(&[
        "libraries",
        "pack",
        env.p("index/shell_kit/1.0.0").to_str().unwrap(),
        "--index",
        env.p("index2").to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(published["status"], "written");
    env.write("index/shell_kit/1.0.0/README.md", "changed\n");
    let out = env.fails(&[
        "libraries",
        "pack",
        env.p("index/shell_kit/1.0.0").to_str().unwrap(),
        "--index",
        env.p("index2").to_str().unwrap(),
    ]);
    assert!(out.contains("published versions are immutable"), "{out}");

    let server = Server::start(HashMap::from([(
        "/web_rules-3.0.0.tar.gz".to_owned(),
        bytes,
    )]));
    let manifest = |sha: &str| {
        format!(
            "[sources]\nlocal = {{ path = \"../index\" }}\n\n[libraries]\nweb = {{ library = \"web_rules\", url = \"{}/web_rules-3.0.0.tar.gz\", sha256 = \"{sha}\" }}\n",
            server.url
        )
    };
    env.write(
        "ws/anneal.libraries.toml",
        &manifest(&format!("sha256:{}", "1".repeat(64))),
    );
    let out = env.fails(&["libraries", "sync"]);
    assert!(out.contains("but the pin is sha256:1111"), "{out}");
    assert_eq!(server.hits.load(Ordering::SeqCst), 1);

    env.write("ws/anneal.libraries.toml", &manifest(&sha));
    let sync = env.json(&["libraries", "sync", "--json"]);
    assert_eq!(sync["network_fetches"], 1);
    assert!(env.lock().contains(&format!("archive = \"{sha}\"")));
    assert!(env.targets().contains("//:hello_v300"));
    let again = env.json(&["libraries", "sync", "--json"]);
    assert_eq!(
        (again["network_fetches"].as_u64(), again["lock"].as_str()),
        (Some(0), Some("unchanged"))
    );
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);

    // Loads never fetch: with the store gone, describe fails without a request.
    fs::remove_dir_all(env.ws().join(".anneal/libraries")).unwrap();
    env.fails(&["describe", "--json"]);
    assert_eq!(server.hits.load(Ordering::SeqCst), 2);
    let locked = env.json(&["libraries", "sync", "--locked", "--json"]);
    assert_eq!(locked["network_fetches"], 1);
    assert!(env.targets().contains("//:hello_v300"));
}

/// Package stdlib Starlark as libraries and use them through `@alias//`.
#[test]
fn stdlib_macros_distribute_as_libraries() {
    let env = Env::new();
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    let compat = fs::read_to_string(stdlib.join("compatibility/compat.bzl")).unwrap();
    env.lib("anneal_compat", "0.1.0", &[], &[("compat.bzl", &compat)]);
    let core = fs::read_to_string(stdlib.join("contracts/core.bzl")).unwrap();
    let version = core
        .lines()
        .find_map(|l| l.strip_prefix("VERSION = \""))
        .and_then(|l| l.strip_suffix('"'))
        .unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(stdlib.join("contracts")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if name.ends_with(".bzl") || name == "README.md" {
            files.push((name, fs::read_to_string(&path).unwrap()));
        }
    }
    assert!(files.len() >= 9, "{files:?}");
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    env.lib("anneal_contracts", version, &[], &refs);
    env.write(
        "ws/anneal.libraries.toml",
        &format!(
            "[sources]\nstdlib = {{ path = \"../index\" }}\n\n[libraries]\ncompat = {{ library = \"anneal_compat\", version = \"0.1\" }}\ncontracts = {{ library = \"anneal_contracts\", version = \"={version}\" }}\n"
        ),
    );
    env.write(
        "ws/api/BUILD",
        "load(\"@compat//:compat.bzl\", \"openapi_compat_test\")\n\
         load(\"@contracts//:core.bzl\", \"json_contract\")\n\
         load(\"@contracts//:openapi.bzl\", \"openapi_spec\")\n\n\
         filegroup(name = \"released\", srcs = [\"released.json\"])\n\
         filegroup(name = \"current\", srcs = [\"current.json\"])\n\
         json_contract(name = \"orders\", src = \"//api:current\", path = \"orders.json\")\n\
         openapi_compat_test(name = \"compat\", previous = \"//api:released\", current = \"//api:current\")\n",
    );
    // Libraries carry Starlark only: the helper scripts the macros route stay
    // consumer-owned packages at the locations the macros name.
    env.write("ws/compat/compat.py", "print('engine')\n");
    env.write(
        "ws/compat/BUILD",
        "filegroup(name = \"engine\", srcs = [\"compat.py\"])\n",
    );
    env.write(
        "ws/third_party/anneal_contracts/tools/json_contract.py",
        "print('json')\n",
    );
    env.write(
        "ws/third_party/anneal_contracts/BUILD",
        "filegroup(name = \"json_contract\", srcs = [\"tools/json_contract.py\"])\n",
    );
    env.write("ws/api/released.json", "{}\n");
    env.write("ws/api/current.json", "{}\n");
    env.ok(&["libraries", "sync"]);
    let targets = env.targets();
    for t in ["//api:orders", "//api:compat", "//api:released"] {
        assert!(targets.contains(t), "{t}: {targets}");
    }
    // The compat macro routes the consumer-owned engine, not a library file.
    let deps = env.ok(&["deps", "//api:compat"]);
    assert!(deps.contains("//compat:engine"), "{deps}");
}
