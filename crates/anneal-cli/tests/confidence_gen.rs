//! `anneal gen [--check|--watch]`: explicit generated copies for native
//! editors and tools.
//!
//! The genrule fixtures need only a POSIX shell. The example test runs the
//! real `examples/confidence-gen` chain (Rust binary → OpenAPI → TypeScript
//! client package → frontend) and skips without Rust and Node toolchains.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

fn command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root").arg(root).args(args);
    cmd
}

fn anneal(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().expect("run anneal")
}

fn text(out: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn ok(root: &Path, args: &[&str]) -> String {
    let out = anneal(root, args);
    assert!(out.status.success(), "anneal {args:?}: {}", text(&out));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn status(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = anneal(root, args);
    (out.status.code(), text(&out))
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Anneal Test")
        .env("GIT_AUTHOR_EMAIL", "test@anneal.local")
        .env("GIT_COMMITTER_NAME", "Anneal Test")
        .env("GIT_COMMITTER_EMAIL", "test@anneal.local")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit(root: &Path, message: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", message]);
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn has(stdout: &str, status: &str, path: &str) -> bool {
    stdout
        .lines()
        .any(|l| l.split_whitespace().collect::<Vec<_>>() == [status, path])
}

// One schema line per generated module. `app` is the ignored editor group,
// `docs` routes a sorted copy to a committed path (a tracked group).
const BUILD: &str = r#"
genrule(
    name = "client",
    srcs = ["schema.txt"],
    out_dirs = ["client"],
    cmd = "mkdir -p client && while read name; do printf 'export type %s = string\n' \"$name\" > client/$name.ts; done < schema.txt",
    deterministic = True,
)
genrule(
    name = "app",
    srcs = ["main.txt"],
    deps = {"//pkg:client": "generated"},
    outs = ["app.out"],
    cmd = "cat main.txt generated/*.ts > $(OUTS)",
)
genrule(
    name = "doc",
    srcs = ["schema.txt"],
    outs = ["doc.txt"],
    cmd = "sort schema.txt > $(OUTS)",
    deterministic = True,
)
genrule(
    name = "docs",
    deps = {"//pkg:doc": "committed/schema.txt"},
    outs = ["never"],
    cmd = "exit 42",
)
"#;

const CONFIG: &str = r#"
[[materialize]]
target = "//pkg:app"

[[materialize]]
target = "//pkg:docs"
tracked = ["pkg/committed/schema.txt"]
"#;

fn fixture() -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    fs::create_dir_all(root.join("pkg/committed")).unwrap();
    fs::write(root.join("pkg/BUILD"), BUILD).unwrap();
    fs::write(root.join("pkg/schema.txt"), "Alpha\nBeta\n").unwrap();
    fs::write(root.join("pkg/main.txt"), "main\n").unwrap();
    fs::write(root.join("pkg/committed/schema.txt"), "Alpha\nBeta\n").unwrap();
    fs::write(root.join("anneal.toml"), CONFIG).unwrap();
    fs::write(root.join(".gitignore"), ".anneal/\n/pkg/generated/\n").unwrap();
    git(root, &["init", "-q"]);
    commit(root, "initial");
    ws
}

#[test]
fn gen_is_explicit_mtime_stable_prunes_and_guards_edits() {
    let ws = fixture();
    let root = ws.path();
    let generated = root.join("pkg/generated");
    let alpha = generated.join("Alpha.ts");
    let tracked = root.join("pkg/committed/schema.txt");

    // A check reports missing copies and writes nothing.
    let (code, out) = status(root, &["gen", "--check"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(has(&out, "STALE", "pkg/generated/Alpha.ts"), "{out}");
    assert!(has(&out, "fresh", "pkg/committed/schema.txt"), "{out}");
    assert!(!generated.exists());

    // Ordinary builds never write the checkout.
    ok(root, &["build", "//pkg:app"]);
    assert!(!generated.exists(), "build must not write generated copies");

    let out = ok(root, &["gen"]);
    assert!(has(&out, "wrote", "pkg/generated/Alpha.ts"), "{out}");
    assert!(has(&out, "wrote", "pkg/generated/Beta.ts"), "{out}");
    assert_eq!(
        fs::read_to_string(&alpha).unwrap(),
        "export type Alpha = string\n"
    );
    assert_eq!(
        fs::metadata(&alpha).unwrap().permissions().mode() & 0o222,
        0
    );
    ok(root, &["gen", "--check"]);
    git(root, &["diff", "--exit-code"]);

    // Identical bytes keep their mtime, including after a consumer-only edit.
    let before = mtime(&alpha);
    fs::write(root.join("pkg/main.txt"), "main v2\n").unwrap();
    let out = ok(root, &["gen"]);
    assert!(has(&out, "unchanged", "pkg/generated/Alpha.ts"), "{out}");
    assert_eq!(mtime(&alpha), before);

    // A schema edit: build and test leave the editor copy alone.
    fs::write(root.join("pkg/schema.txt"), "Alpha\nGamma\n").unwrap();
    ok(root, &["build", "//pkg:app"]);
    assert!(generated.join("Beta.ts").exists());
    assert!(!generated.join("Gamma.ts").exists());
    let (code, out) = status(root, &["gen", "--check"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(has(&out, "STALE", "pkg/generated/Gamma.ts"), "{out}");
    assert!(has(&out, "STALE", "pkg/generated/Beta.ts"), "{out}");
    assert!(has(&out, "STALE", "pkg/committed/schema.txt"), "{out}");

    // gen writes new modules, prunes removed ones and refreshes the clean
    // committed copy. The untouched module keeps its mtime.
    let out = ok(root, &["gen"]);
    assert!(has(&out, "wrote", "pkg/generated/Gamma.ts"), "{out}");
    assert!(has(&out, "pruned", "pkg/generated/Beta.ts"), "{out}");
    assert!(has(&out, "unchanged", "pkg/generated/Alpha.ts"), "{out}");
    assert!(has(&out, "updated", "pkg/committed/schema.txt"), "{out}");
    assert!(!generated.join("Beta.ts").exists());
    assert_eq!(mtime(&alpha), before);
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "Alpha\nGamma\n");
    ok(root, &["gen", "--check"]);
    commit(root, "refresh committed schema");

    // A hand edit to a copy is refused and kept; other files still update.
    fs::set_permissions(&alpha, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&alpha, "export type Alpha = number // local\n").unwrap();
    fs::write(root.join("pkg/schema.txt"), "Alpha\nDelta\n").unwrap();
    let (code, out) = status(root, &["gen"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("refused    pkg/generated/Alpha.ts — edited since materialized"),
        "{out}"
    );
    assert!(has(&out, "wrote", "pkg/generated/Delta.ts"), "{out}");
    assert!(has(&out, "pruned", "pkg/generated/Gamma.ts"), "{out}");
    assert_eq!(
        fs::read_to_string(&alpha).unwrap(),
        "export type Alpha = number // local\n"
    );

    // A dirty committed copy is never overwritten.
    fs::write(&tracked, "local notes\n").unwrap();
    fs::write(root.join("pkg/schema.txt"), "Alpha\nEpsilon\n").unwrap();
    let (code, out) = status(root, &["gen", "//pkg:docs"]);
    assert_ne!(code, Some(0), "{out}");
    assert!(
        out.contains("must be a clean, tracked regular file"),
        "{out}"
    );
    assert_eq!(fs::read_to_string(&tracked).unwrap(), "local notes\n");
}

#[test]
fn gen_requires_configured_ignored_destinations() {
    let ws = fixture();
    let root = ws.path();
    let (code, out) = status(root, &["gen", "//pkg:client"]);
    assert_ne!(code, Some(0), "{out}");
    assert!(out.contains("no [[materialize]] entry"), "{out}");

    fs::write(root.join(".gitignore"), ".anneal/\n").unwrap();
    let (code, out) = status(root, &["gen", "//pkg:app"]);
    assert_ne!(code, Some(0), "{out}");
    assert!(out.contains("gitignored destinations"), "{out}");
    assert!(!root.join("pkg/generated").exists());

    for args in [
        &["gen", "--debounce-ms", "10"][..],
        &["gen", "--max-runs", "1"],
    ] {
        let (code, out) = status(root, args);
        assert_eq!(code, Some(2), "{args:?} must require --watch: {out}");
    }
}

/// Lines from a running watch, tagged by stream.
fn watch(root: &Path, args: &[&str]) -> (std::process::Child, mpsc::Receiver<(bool, String)>) {
    let mut child = command(root, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn anneal gen --watch");
    let (tx, rx) = mpsc::channel();
    for (is_err, stream) in [
        (
            false,
            Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
        ),
        (true, Box::new(child.stderr.take().unwrap())),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if tx.send((is_err, line)).is_err() {
                    break;
                }
            }
        });
    }
    (child, rx)
}

/// Collect output until the watch reports idle; None on timeout.
fn until_idle(rx: &mpsc::Receiver<(bool, String)>, timeout: Duration) -> Option<Vec<String>> {
    let deadline = Instant::now() + timeout;
    let mut lines = Vec::new();
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let (is_err, line) = rx.recv_timeout(left).ok()?;
        if is_err && line.starts_with("watching for source edits") {
            return Some(lines);
        }
        lines.push(line);
    }
}

#[test]
fn gen_watch_debounces_bursts_and_ignores_its_own_writes() {
    let ws = fixture();
    let root = ws.path();
    let tracked = root.join("pkg/committed/schema.txt");
    let (mut child, rx) = watch(
        root,
        &[
            "gen",
            "--watch",
            "--debounce-ms",
            "400",
            "--interval-ms",
            "100",
        ],
    );
    let first = until_idle(&rx, Duration::from_secs(120)).expect("first run");
    let first = first.join("\n");
    assert!(
        first.contains("wrote      pkg/generated/Alpha.ts"),
        "{first}"
    );

    // An editor save burst: several writes, one regeneration.
    for content in [
        "Alpha\n",
        "Alpha\nBe",
        "Alpha\nBeta\nEps",
        "Alpha\nBeta\nEpsilon\n",
    ] {
        fs::write(root.join("pkg/schema.txt"), content).unwrap();
        std::thread::sleep(Duration::from_millis(60));
    }
    let second = until_idle(&rx, Duration::from_secs(120)).expect("second run");
    let second = second.join("\n");
    assert_eq!(second.matches("//pkg:app:").count(), 1, "{second}");
    assert!(
        second.contains("wrote      pkg/generated/Epsilon.ts"),
        "{second}"
    );
    assert!(
        second.contains("updated  pkg/committed/schema.txt"),
        "{second}"
    );
    assert_eq!(
        fs::read_to_string(&tracked).unwrap(),
        "Alpha\nBeta\nEpsilon\n"
    );

    // Its own Git-visible write (the committed copy) and the ignored copies
    // must not schedule another run.
    let quiet = until_idle(&rx, Duration::from_millis(2500));
    assert!(quiet.is_none(), "self-triggered run: {quiet:?}");

    // An edit made after the run still triggers.
    fs::write(root.join("pkg/main.txt"), "main v2\n").unwrap();
    let third = until_idle(&rx, Duration::from_secs(120)).expect("third run");
    let third = third.join("\n");
    assert!(
        third.contains("unchanged  pkg/generated/Epsilon.ts"),
        "{third}"
    );
    child.kill().ok();
    child.wait().ok();
}

#[test]
fn gen_watch_returns_the_last_status_after_max_runs() {
    let ws = fixture();
    let out = command(ws.path(), &["gen", "--watch", "--check", "--max-runs", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!ws.path().join("pkg/generated").exists());
}

// ---------------------------------------------------------------------------
// examples/confidence-gen: Rust binary → OpenAPI → TypeScript → frontend.

fn example_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/confidence-gen")
        .canonicalize()
        .expect("examples/confidence-gen exists")
}

fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".anneal" | "target" | "node_modules" | ".git" | "generated" | "dist")
        ) {
            continue;
        }
        let to = dst.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), &to).unwrap();
        }
    }
}

fn on_path(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{} lacks {from:?}", path.display());
    fs::write(path, text.replacen(from, to, 1)).unwrap();
}

/// Run the frontend's tests natively from the checkout, as an editor or a
/// developer would after `anneal gen`.
fn native_frontend_tests(root: &Path) {
    let out = Command::new("node")
        .args(["--test", "src/app.test.ts"])
        .current_dir(root.join("web"))
        .output()
        .expect("run node");
    assert!(out.status.success(), "native node --test: {}", text(&out));
}

fn line(stdout: &str, needle: &str) -> bool {
    stdout.lines().any(|l| l.contains(needle))
}

#[test]
fn example_rust_openapi_typescript_frontend_cuts_off_unchanged_bytes() {
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none()
        && !["cargo", "node", "npm"].iter().all(|bin| on_path(bin))
    {
        eprintln!("skipping confidence-gen example: no Rust and Node toolchains");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_tree(&example_src(), root);
    git(root, &["init", "-q"]);
    commit(root, "initial");
    let client = root.join("web/generated/client");
    let files = [
        "index.ts",
        "package.json",
        "models/NewOrder.ts",
        "models/Order.ts",
    ];
    let docs = root.join("docs/openapi.json");

    // The committed document matches the real exporter; the client is absent.
    let (code, out) = status(root, &["gen", "--check"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(has(&out, "fresh", "docs/openapi.json"), "{out}");
    assert!(has(&out, "STALE", "web/generated/client/index.ts"), "{out}");

    let started = Instant::now();
    let out = ok(root, &["gen"]);
    eprintln!("cold gen: {:?}", started.elapsed());
    for file in files {
        assert!(
            has(&out, "wrote", &format!("web/generated/client/{file}")),
            "{out}"
        );
    }
    let package: serde_json::Value =
        serde_json::from_slice(&fs::read(client.join("package.json")).unwrap()).unwrap();
    assert_eq!(package["name"], "@orders/api-client");
    assert_eq!(package["exports"]["."], "./index.ts");
    if on_path("node") {
        native_frontend_tests(root);
    }
    let stamps: Vec<_> = files.iter().map(|f| mtime(&client.join(f))).collect();
    let docs_stamp = mtime(&docs);
    let started = Instant::now();
    let out = ok(root, &["gen"]);
    eprintln!("no-op gen: {:?}", started.elapsed());
    assert!(
        has(&out, "unchanged", "web/generated/client/index.ts"),
        "{out}"
    );

    // gen runs only producers. Build the frontend once so the next build
    // can show its cache hits.
    ok(root, &["build", "//web:web"]);

    // An implementation-only edit rebuilds the exporter, whose output is
    // byte-identical: the generator and the frontend hit the cache.
    edit(
        &root.join("api/server/src/lib.rs"),
        "const DEFAULT_QUANTITY: i64 = 1;",
        "const DEFAULT_QUANTITY: i64 = 2;",
    );
    fs::write(
        root.join("api/server/src/bin/openapi.rs"),
        "fn main() {\n    let doc = orders_server::openapi_json();\n    assert!(doc.ends_with('\\n'), \"unterminated document\");\n    print!(\"{doc}\");\n}\n",
    )
    .unwrap();
    let build = ok(root, &["build", "//web:web"]);
    assert!(line(&build, "ok  genrule //api:openapi"), "{build}");
    assert!(
        line(
            &build,
            "CACHED  npm_workspace build //codegen:client generate"
        ),
        "{build}"
    );
    assert!(
        line(&build, "CACHED  npm_workspace build //web:web build"),
        "{build}"
    );
    let started = Instant::now();
    let out = ok(root, &["gen"]);
    eprintln!("cutoff gen: {:?}", started.elapsed());
    for file in files {
        let path = format!("web/generated/client/{file}");
        assert!(has(&out, "unchanged", &path), "{out}");
    }
    assert!(has(&out, "fresh", "docs/openapi.json"), "{out}");
    let after: Vec<_> = files.iter().map(|f| mtime(&client.join(f))).collect();
    assert_eq!(after, stamps, "cutoff must keep every mtime");
    assert_eq!(mtime(&docs), docs_stamp);

    // An API edit: managed tests see it at once, the checkout only on gen.
    let contract = root.join("api/server/src/contract.rs");
    edit(
        &contract,
        "                    field(\"quantity\", Type::Integer, true),\n                ],",
        "                    field(\"quantity\", Type::Integer, true),\n                    field(\"note\", Type::String, false),\n                ],",
    );
    ok(root, &["test", "//web:web"]);
    let after: Vec<_> = files.iter().map(|f| mtime(&client.join(f))).collect();
    assert_eq!(after, stamps, "test must not write generated copies");
    let (code, out) = status(root, &["gen", "--check"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        has(&out, "STALE", "web/generated/client/models/Order.ts"),
        "{out}"
    );
    assert!(has(&out, "STALE", "docs/openapi.json"), "{out}");
    let out = ok(root, &["gen"]);
    assert!(
        has(&out, "wrote", "web/generated/client/models/Order.ts"),
        "{out}"
    );
    assert!(
        has(&out, "unchanged", "web/generated/client/index.ts"),
        "{out}"
    );
    assert!(has(&out, "updated", "docs/openapi.json"), "{out}");
    assert_eq!(mtime(&client.join("index.ts")), stamps[0]);
    assert!(fs::read_to_string(client.join("models/Order.ts"))
        .unwrap()
        .contains("note?: string"));
    if on_path("node") {
        native_frontend_tests(root);
    }
    commit(root, "add order notes");

    // Renaming a schema removes its module from the generated package.
    let text = fs::read_to_string(&contract).unwrap();
    fs::write(&contract, text.replace("\"NewOrder\"", "\"OrderDraft\"")).unwrap();
    let out = ok(root, &["gen"]);
    assert!(
        has(&out, "pruned", "web/generated/client/models/NewOrder.ts"),
        "{out}"
    );
    assert!(
        has(&out, "wrote", "web/generated/client/models/OrderDraft.ts"),
        "{out}"
    );
    assert!(has(&out, "wrote", "web/generated/client/index.ts"), "{out}");
    assert!(!client.join("models/NewOrder.ts").exists());
    if on_path("node") {
        native_frontend_tests(root);
    }
    ok(root, &["gen", "--check"]);
    ok(root, &["verify", "--full"]);
}
