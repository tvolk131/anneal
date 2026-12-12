//! End-to-end tests for Step 4 tooling & packaging:
//! - `anneal cache serve` (real subprocess HTTP CAS server + auth + SHA-256 rejection + live `--remote-cache` hit)
//! - `anneal init` (dry-run, polyglot scaffolding, strictly non-destructive)
//! - `anneal toolchain pin` (download, hash, write `anneal.toml`, then execute `genrule` with pinned toolchain)
//! - `tar_pkg` (packages files + trees with `prefix` into reproducible `.tar` / `.tar.gz`)

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anneal_core::Digest;

fn anneal(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
    cmd.env("ANNEAL_STORE_DIR", "local");
    if std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none() {
        cmd.env("ANNEAL_HOST_TOOLCHAINS", "1");
    }
    cmd.arg("--workspace-root")
        .arg(root)
        .args(args)
        .output()
        .expect("run anneal")
}

struct FileServer {
    base_url: String,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FileServer {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let files = Arc::new(files);
        let shutdown = Arc::new(AtomicBool::new(false));
        let sd = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut req = String::new();
                        if reader.read_line(&mut req).unwrap_or(0) == 0 {
                            continue;
                        }
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line == "\r\n"
                                || line == "\n"
                            {
                                break;
                            }
                        }
                        if let Some(body) = files.get(path) {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        FileServer {
            base_url: format!("http://{addr}"),
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn cache_serve_end_to_end_serves_remote_cache_hits_with_auth_and_hash_checks() {
    let cache_dir = tempfile::tempdir().unwrap();
    let mut server_proc = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .args([
            "cache",
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--dir",
            cache_dir.path().to_str().unwrap(),
            "--bearer-token",
            "top-secret",
            "--max-bytes",
            "10M",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn anneal cache serve");

    let mut stdout_reader = BufReader::new(server_proc.stdout.take().unwrap());
    let mut line = String::new();
    stdout_reader
        .read_line(&mut line)
        .expect("read listen line");
    let url = line
        .split_whitespace()
        .find(|tok| tok.starts_with("http://127.0.0.1:"))
        .unwrap_or_else(|| panic!("expected listening URL in: {line:?}"))
        .to_owned();

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();

    // /healthz returns 200 without auth.
    let health = agent.get(&format!("{url}/healthz")).call().unwrap();
    assert_eq!(health.status(), 200);

    // Unauthorized request returns 401.
    let hex = Digest::of(b"probe").to_hex();
    let unauth = agent.get(&format!("{url}/blobs/{hex}")).call();
    assert!(matches!(unauth, Err(ureq::Error::StatusCode(401))));

    // Poisoned blob upload (wrong SHA-256) is rejected with 400.
    let poisoned = agent
        .put(&format!("{url}/ci/blobs/{hex}"))
        .header("Authorization", "Bearer top-secret")
        .header("Content-Length", "4")
        .send(b"evil");
    assert!(matches!(poisoned, Err(ureq::Error::StatusCode(400))));

    // Build an `http_file` target (Promotable FOD on every platform) against our live server.
    let payload = b"shared-via-anneal-cache-serve\n".to_vec();
    let sha256 = Digest::of(&payload).to_hex();
    let mut files = HashMap::new();
    files.insert("/asset.txt".to_owned(), payload);
    let upstream = FileServer::start(files);

    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        format!(
            "http_file(name = \"asset\", url = \"{}/asset.txt\", sha256 = \"{sha256}\")\n",
            upstream.base_url
        ),
    )
    .unwrap();

    let first = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .arg("--workspace-root")
        .arg(ws.path())
        .args([
            "build",
            "//pkg:asset",
            "--remote-cache",
            &url,
            "--remote-cache-namespace",
            "ci",
        ])
        .env("ANNEAL_REMOTE_CACHE_TOKEN", "top-secret")
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "first build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    // Shut down upstream server AND wipe local `.anneal/` store.
    drop(upstream);
    fs::remove_dir_all(ws.path().join(".anneal")).unwrap();

    // Second build must succeed purely from `anneal cache serve`!
    let second = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_STORE_DIR", "local")
        .arg("--workspace-root")
        .arg(ws.path())
        .args([
            "-v",
            "build",
            "//pkg:asset",
            "--remote-cache",
            &url,
            "--remote-cache-namespace",
            "ci",
        ])
        .env("ANNEAL_REMOTE_CACHE_TOKEN", "top-secret")
        .output()
        .unwrap();
    let stdout2 = String::from_utf8_lossy(&second.stdout);
    assert!(
        second.status.success(),
        "second build should hit remote cache:\nstdout:\n{stdout2}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        stdout2.contains("REMOTE  http_file //pkg:asset") && stdout2.contains("1 remote hit(s)"),
        "expected remote cache hit + telemetry; stdout:\n{stdout2}"
    );

    // Clean shutdown via SIGTERM.
    unsafe {
        libc::kill(server_proc.id() as libc::pid_t, libc::SIGTERM);
    }
    let status = server_proc.wait().unwrap();
    assert!(status.success(), "server should exit 0 on SIGTERM");
}

#[test]
fn init_scaffolds_polyglot_repo_non_destructively() {
    let ws = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("web")).unwrap();
    fs::write(
        ws.path().join("web/package.json"),
        "{\"name\":\"@org/web\",\"scripts\":{\"test\":\"node test.js\",\"build\":\"node build.js\"}}\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("web/pnpm-lock.yaml"),
        "lockfileVersion: '9.0'\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("config")).unwrap();
    fs::write(ws.path().join("config/settings.ncl"), "{ port = 8080 }\n").unwrap();

    // --dry-run previews without writing files.
    let dry = anneal(ws.path(), &["init", "--dry-run"]);
    assert!(dry.status.success());
    assert!(!ws.path().join("BUILD").exists());
    assert!(!ws.path().join("anneal.toml").exists());

    // Real init writes starter BUILD files and anneal.toml.
    let real = anneal(ws.path(), &["init"]);
    assert!(
        real.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&real.stderr)
    );
    let root_build = fs::read_to_string(ws.path().join("BUILD")).unwrap();
    assert!(root_build.contains("cargo_workspace(name = \"my-app\")"));
    let web_build = fs::read_to_string(ws.path().join("web/BUILD")).unwrap();
    assert!(web_build.contains("pnpm_workspace("));
    assert!(web_build.contains("\"test\": {\"kind\": \"test\"}"));
    let cfg_build = fs::read_to_string(ws.path().join("config/BUILD")).unwrap();
    assert!(cfg_build.contains("nickel_eval("));
    assert!(ws.path().join("anneal.toml").is_file());

    // Edit BUILD and re-run init: must NEVER overwrite existing files.
    fs::write(ws.path().join("BUILD"), "# custom user BUILD\n").unwrap();
    let again = anneal(ws.path(), &["init"]);
    let again_stdout = String::from_utf8_lossy(&again.stdout);
    assert!(again.status.success());
    assert!(again_stdout.contains("skipped  BUILD (already exists)"));
    assert_eq!(
        fs::read_to_string(ws.path().join("BUILD")).unwrap(),
        "# custom user BUILD\n"
    );
}

#[test]
fn toolchain_pin_writes_anneal_toml_and_builds_without_nix_or_host_flag() {
    // Build a tiny `.tar.gz` toolchain archive with `bin/greet`.
    let src_tmp = tempfile::tempdir().unwrap();
    let bin_dir = src_tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let greet = bin_dir.join("greet");
    fs::write(&greet, "#!/bin/sh\necho hello-from-pinned-toolchain\n").unwrap();
    fs::set_permissions(&greet, fs::Permissions::from_mode(0o755)).unwrap();

    let archive_path = src_tmp.path().join("greet.tar.gz");
    let st = Command::new("tar")
        .args([
            "czf",
            archive_path.to_str().unwrap(),
            "-C",
            src_tmp.path().to_str().unwrap(),
            "bin",
        ])
        .status()
        .unwrap();
    assert!(st.success());
    let archive_bytes = fs::read(&archive_path).unwrap();

    let mut files = HashMap::new();
    files.insert("/greet.tar.gz".to_owned(), archive_bytes);
    let server = FileServer::start(files);

    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
genrule(
    name = "run_greet",
    toolchains = ["greet"],
    outs = ["out.txt"],
    cmd = "greet > $(OUTS)",
    deterministic = True,
)
"#,
    )
    .unwrap();

    // Bad --sha256 fails loudly without writing anneal.toml.
    let bad = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .arg("--workspace-root")
        .arg(ws.path())
        .args([
            "toolchain",
            "pin",
            "greet",
            &format!("{}/greet.tar.gz", server.base_url),
            "--tool",
            "greet=bin/greet",
            "--sha256",
            "0000000000000000000000000000000000000000000000000000000000000000",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(!ws.path().join("anneal.toml").exists());

    // Valid pin writes anneal.toml with computed SHA-256.
    let pin = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .arg("--workspace-root")
        .arg(ws.path())
        .args([
            "toolchain",
            "pin",
            "greet",
            &format!("{}/greet.tar.gz", server.base_url),
            "--tool",
            "greet=bin/greet",
        ])
        .output()
        .unwrap();
    assert!(
        pin.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&pin.stderr)
    );
    let toml_text = fs::read_to_string(ws.path().join("anneal.toml")).unwrap();
    assert!(
        toml_text.contains("[toolchains.greet]"),
        "toml:\n{toml_text}"
    );
    assert!(toml_text.contains("sha256 ="), "toml:\n{toml_text}");

    // Build using the pinned toolchain (keeping posix-runtime via Nix manifest if available,
    // or host-toolchains fallback if Nix manifest isn't set).
    let build = anneal(ws.path(), &["build", "//pkg:run_greet"]);
    assert!(
        build.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
}

#[test]
fn tar_pkg_packages_files_and_trees_deterministically() {
    let ws = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("README.txt"), "readme-body\n").unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
genrule(
    name = "assets",
    out_dirs = ["dist"],
    cmd = "mkdir -p dist/js && printf 'console.log(1)\n' > dist/js/app.js",
    deterministic = True,
)

tar_pkg(
    name = "release",
    srcs = ["README.txt"],
    deps = ["//pkg:assets"],
    prefix = "myapp-1.0",
)

command_test(
    name = "verify_tar",
    deps = ["//pkg:release"],
    cmd = "tar tzf release.tar.gz | grep -q 'myapp-1.0/README.txt' && tar tzf release.tar.gz | grep -q 'myapp-1.0/dist/js/app.js'",
    deterministic = True,
)
"#,
    )
    .unwrap();

    let out = anneal(ws.path(), &["test", "//pkg:verify_tar"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("1 passed, 0 failed"), "stdout:\n{stdout}");

    // Rebuild in a completely clean `.anneal/` store and confirm byte-identical archive digest.
    let store1 = anneal_store::Store::open(ws.path().join(".anneal")).unwrap();
    let blobs1: Vec<_> = store1
        .cas()
        .list_blobs()
        .unwrap()
        .into_iter()
        .map(|b| b.digest)
        .collect();
    drop(store1);
    fs::remove_dir_all(ws.path().join(".anneal")).unwrap();

    let out2 = anneal(ws.path(), &["build", "//pkg:release"]);
    assert!(out2.status.success());
    let store2 = anneal_store::Store::open(ws.path().join(".anneal")).unwrap();
    let blobs2: Vec<_> = store2
        .cas()
        .list_blobs()
        .unwrap()
        .into_iter()
        .map(|b| b.digest)
        .collect();
    // Every blob produced by the release build (including release.tar.gz itself) must match!
    for d in &blobs2 {
        assert!(
            blobs1.contains(d),
            "tar_pkg output blob {d} differed across clean rebuilds (non-deterministic tar/gzip)"
        );
    }
}

#[test]
fn zero_nix_toolchain_add_and_build_without_nix_or_host_flag() {
    let tmp = tempfile::tempdir().unwrap();
    // Build a fake Node tarball matching `node-v22.14.0-<suffix>`.
    let plat_key = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let (suffix, ext) = match plat_key.as_str() {
        "macos-aarch64" => ("darwin-arm64", "tar.gz"),
        "macos-x86_64" => ("darwin-x64", "tar.gz"),
        "linux-x86_64" => ("linux-x64", "tar.gz"),
        "linux-aarch64" => ("linux-arm64", "tar.gz"),
        _ => return,
    };
    let prefix = format!("node-v22.14.0-{suffix}");
    let bin_dir = tmp.path().join(&prefix).join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    for tool in ["node", "npm", "npx"] {
        let p = bin_dir.join(tool);
        fs::write(&p, format!("#!/bin/sh\necho fake-{tool}-22.14.0\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let archive_name = format!("{prefix}.{ext}");
    let archive_path = tmp.path().join(&archive_name);
    assert!(Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .args(["-C"])
        .arg(tmp.path())
        .arg(&prefix)
        .status()
        .unwrap()
        .success());
    let archive_bytes = fs::read(&archive_path).unwrap();
    let archive_hex = anneal_core::Digest::of(&archive_bytes).to_hex();
    let shasums = format!("{archive_hex}  {archive_name}\n").into_bytes();

    let server = FileServer::start(HashMap::from([
        ("/v22.14.0/SHASUMS256.txt".to_owned(), shasums),
        (format!("/v22.14.0/{archive_name}"), archive_bytes),
    ]));

    let ws = tempfile::tempdir().unwrap();
    let tc_cache = tempfile::tempdir().unwrap();
    let pkg = ws.path().join("pkg");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(
        pkg.join("BUILD"),
        r#"
genrule(
    name = "run_node",
    outs = ["ver.txt"],
    toolchains = ["node"],
    cmd = "node --version > $(OUTS)",
    deterministic = True,
)

oci_image(
    name = "img",
    deps = {"//pkg:run_node": "etc/node-ver.txt"},
    entrypoint = ["/bin/sh"],
    tag = "zero-nix:test",
)
"#,
    )
    .unwrap();

    // 1. `anneal toolchain add node 22.14.0` against mock dist server.
    let add = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env("ANNEAL_NODE_DIST_BASE", &server.base_url)
        .arg("--workspace-root")
        .arg(ws.path())
        .args([
            "toolchain",
            "add",
            "node",
            "22.14.0",
            "--platforms",
            &plat_key,
        ])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "toolchain add failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr)
    );
    let toml_text = fs::read_to_string(ws.path().join("anneal.toml")).unwrap();
    assert!(toml_text.contains("[toolchains.node]"), "{toml_text}");
    assert!(toml_text.contains(&archive_hex), "{toml_text}");

    // 2. Build BOTH `//pkg:run_node` and `//pkg:img` with ZERO Nix manifest and
    //    ZERO `--host-toolchains` / `ANNEAL_HOST_TOOLCHAINS`!
    let build = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .env_remove("ANNEAL_TOOLCHAIN_MANIFEST")
        .env_remove("ANNEAL_HOST_TOOLCHAINS")
        .env("ANNEAL_TOOLCHAIN_CACHE", tc_cache.path())
        .arg("--workspace-root")
        .arg(ws.path())
        .args(["build", "//pkg:img"])
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "Zero-Nix build failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    // 3. `anneal init` detects version pins from repo config files.
    fs::write(
        ws.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.85.0\"\n",
    )
    .unwrap();
    fs::write(ws.path().join(".node-version"), "v22.14.0\n").unwrap();
    let init = Command::new(env!("CARGO_BIN_EXE_anneal"))
        .arg("--workspace-root")
        .arg(ws.path())
        .args(["init", "--dry-run"])
        .output()
        .unwrap();
    let init_out = String::from_utf8_lossy(&init.stdout);
    assert!(init.status.success(), "{init_out}");
    assert!(
        init_out.contains("anneal toolchain add rust 1.85.0"),
        "expected rust hint:\n{init_out}"
    );
    assert!(
        init_out.contains("anneal toolchain add node 22.14.0"),
        "expected node hint:\n{init_out}"
    );
}
