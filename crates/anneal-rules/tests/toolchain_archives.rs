//! These tests exercise actual HTTP transport. Run them in the outer Cargo suite,
//! separate from the network-denied self-hosted rule unit tests.
use anneal_core::Digest;
use anneal_rules::provision_toolchain;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

fn archive(root: &Path, prefix: &str, tool: &str) -> Vec<u8> {
    let bin = root.join(prefix).join("bin");
    fs::create_dir_all(&bin).unwrap();
    // Unique contents keep a previous test run's user-level cache from
    // satisfying the downloads and leaving the HTTP fixture waiting.
    let path = bin.join(tool);
    fs::write(
        &path,
        format!("#!/bin/sh\necho {tool}\n# {}\n", root.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let out = Command::new("tar")
        .args(["-czf", "-", "-C"])
        .arg(root)
        .arg(prefix.split('/').next().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success());
    out.stdout
}

fn serve(files: Vec<(&'static str, Vec<u8>)>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            let (_, bytes) = files
                .iter()
                .find(|(name, _)| request.contains(name))
                .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            stream.write_all(bytes).unwrap();
        }
    });
    (format!("http://{addr}"), handle)
}

fn config(contents: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("anneal.toml"), contents).unwrap();
    ws
}

#[test]
fn anneal_toml_resolves_pinned_archive_and_rejects_hash_mismatch() {
    let src = tempfile::tempdir().unwrap();
    let bytes = archive(src.path(), "mytool-1.0", "mytool");
    let digest = Digest::of(&bytes).to_hex();
    let (url, server) = serve(vec![("mytool.tar.gz", bytes)]);
    let workspace = |sha: &str| {
        config(&format!(
            r#"
        [toolchains.mytool]
        url = "{url}/mytool.tar.gz"
        sha256 = "{sha}"
        strip_prefix = "mytool-1.0"
        tools = {{mytool = "bin/mytool"}}
        env = {{MYTOOL_FLAG = "1"}}
    "#
        ))
    };
    let bad = workspace(&Digest::of(b"wrong").to_hex());
    let err = provision_toolchain(bad.path(), "mytool").unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    let ws = workspace(&digest);
    let (tc, env) = provision_toolchain(ws.path(), "mytool").unwrap();
    assert!(!tc.is_host_probed());
    assert!(tc.identity().starts_with(&format!("archive:{digest}")));
    assert!(!tc.identity().contains(ws.path().to_str().unwrap()));
    assert!(tc.identity().contains("mytool=bin/mytool"));
    assert_eq!(env.get("MYTOOL_FLAG").map(String::as_str), Some("1"));
    assert!(tc.bin_dirs()[0].join("mytool").is_file());
    server.join().unwrap();
    let ws2 = workspace(&digest);
    let (tc2, _) = provision_toolchain(ws2.path(), "mytool").unwrap();
    assert_eq!(tc.identity(), tc2.identity());
}

#[test]
fn multi_component_rust_dist_layout_merges_cleanly() {
    let src = tempfile::tempdir().unwrap();
    let compiler = archive(src.path(), "rustc-1.85.0/rustc", "rustc");
    let cargo = archive(src.path(), "cargo-1.85.0/cargo", "cargo");
    let d1 = Digest::of(&compiler).to_hex();
    let d2 = Digest::of(&cargo).to_hex();
    let (url, server) = serve(vec![("rustc.tar.gz", compiler), ("cargo.tar.gz", cargo)]);
    let ws = config(&format!(
        r#"
        [toolchains.test_rust_dist]
        components = [
          {{url = "{url}/rustc.tar.gz", sha256 = "{d1}", subdir = "rustc"}},
          {{url = "{url}/cargo.tar.gz", sha256 = "{d2}", subdir = "cargo"}},
        ]
        host_abi = "none"
        tools = {{rustc = "bin/rustc", cargo = "bin/cargo"}}
    "#
    ));
    let (tc, _) = provision_toolchain(ws.path(), "test_rust_dist").unwrap();
    assert!(!tc.is_host_probed());
    assert!(tc.identity().starts_with("archive:"));
    for tool in ["rustc", "cargo"] {
        assert!(tc.bin_dirs()[0].join(tool).is_file());
        assert!(tc.identity().contains(&format!("{tool}=bin/{tool}")));
    }
    server.join().unwrap();
}

#[test]
fn explicit_provisioning_never_uses_a_configured_host_fallback() {
    let ws = config("[toolchains]\nprovider = \"host\"\n");
    assert!(provision_toolchain(ws.path(), "sh").is_err());
}
