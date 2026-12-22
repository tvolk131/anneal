#![cfg(target_os = "macos")]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;

use anneal_action::{Action, CachePolicy, LocalIpc, Toolchain};
use anneal_core::Digest;
use anneal_exec::{Executor, LocalExecutor};

mod support;

fn output_text(exec: &LocalExecutor, result: &anneal_exec::ActionResult, name: &str) -> String {
    let digest = result.outputs.get(name).copied().unwrap();
    String::from_utf8(exec.cas().get(&digest).unwrap().unwrap()).unwrap()
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

#[test]
fn sealed_action_cannot_read_undeclared_host_file() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("host-secret.txt");
    fs::write(&secret, b"secret").unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if cat {} >/dev/null 2>&1; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&secret)
    );
    let action = support::shell_action("macos-host-read", script)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
}

#[test]
fn sealed_action_cannot_write_undeclared_host_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("host-write.txt");
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if (printf pwned > {}) 2>/dev/null; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&target)
    );
    let action = support::shell_action("macos-host-write", script)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
    assert!(!target.exists(), "sandbox wrote to an undeclared host path");
}

#[test]
fn sealed_action_cannot_escape_through_symlink_to_undeclared_host_file() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("host-secret.txt");
    fs::write(&secret, b"secret").unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "ln -s {} escape-link\n\
         if cat escape-link >/dev/null 2>&1; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&secret)
    );
    let action = support::shell_action("macos-symlink-escape", script)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
}

#[test]
fn sealed_action_reports_undeclared_host_metadata_as_visible() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("host-secret.txt");
    fs::write(&secret, b"secret").unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if test -e {}; then printf visible; else printf hidden; fi > out.txt",
        sh_quote(&secret)
    );
    let action = support::shell_action("macos-host-metadata", script)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "visible");
}

#[test]
fn sealed_action_can_read_declared_input_and_write_declared_output() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let input = exec.cas().put(b"declared").unwrap();
    let action = support::shell_action("macos-declared-io", "cat in.txt > out.txt")
        .source_input("in", "in.txt", input)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "declared");
}

#[test]
fn declared_toolchain_root_is_readable_but_not_writable() {
    let dir = tempfile::tempdir().unwrap();
    let tool_root = dir.path().join("fake-toolchain");
    let bin = tool_root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("fake-tool");
    let shell = support::shell_argv("true").remove(0);
    fs::write(
        &tool,
        format!(
            "#!{}\n\
             printf tool-ok > out.txt\n\
             if (printf bad > \"$TOOL_ROOT/touched\") 2>/dev/null; then\n\
               printf writable > root.txt\n\
             else\n\
               printf readonly > root.txt\n\
             fi\n",
            shell
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&tool).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&tool, perms).unwrap();

    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let toolchain = Toolchain::new(
        "fake",
        format!("fake-tool={}", tool.display()),
        vec![bin.clone()],
        vec![tool_root.clone()],
    )
    .unwrap();
    let path_env = format!("{}:{}", bin.to_string_lossy(), support::system_path_env());
    let action = Action::builder("macos-toolchain", ["fake-tool"])
        .toolchain(toolchain)
        .toolchain(support::system_runtime())
        .env("PATH", path_env)
        .env("TOOL_ROOT", tool_root.to_string_lossy())
        .output("out", "out.txt")
        .output("root", "root.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "tool-ok");
    assert_eq!(output_text(&exec, &result, "root"), "readonly");
    assert!(!tool_root.join("touched").exists());
}

#[test]
fn sealed_action_gets_private_writable_home_and_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = support::shell_action(
        "macos-private-dirs",
        "printf '%s|%s|%s' \"$HOME\" \"$TMPDIR\" \"$PWD\" > paths.txt\n\
         printf home > \"$HOME/home.txt\"\n\
         printf tmp > \"$TMPDIR/tmp.txt\"\n\
         if test -f \"$HOME/home.txt\" && test -f \"$TMPDIR/tmp.txt\"; then\n\
           printf writable > writable.txt\n\
         else\n\
           printf missing > writable.txt\n\
         fi\n",
    )
    .output("paths", "paths.txt")
    .output("writable", "writable.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    let paths = output_text(&exec, &result, "paths");
    assert!(paths.contains("|"), "{paths}");
    assert_eq!(output_text(&exec, &result, "writable"), "writable");
}

#[test]
fn sealed_action_cannot_connect_to_host_loopback_by_default() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if nc -z 127.0.0.1 {port} >/dev/null 2>&1; then\n\
           printf connected > out.txt\n\
         else\n\
           printf isolated > out.txt\n\
         fi\n"
    );
    let action = support::shell_action("macos-loopback-default", script)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "isolated");
}

#[test]
fn fixed_output_action_with_network_capability_can_reach_host_loopback() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if nc -z 127.0.0.1 {port} >/dev/null 2>&1; then\n\
           printf connected > out.txt\n\
         else\n\
           printf isolated > out.txt\n\
         fi\n"
    );
    let expected = Digest::of(b"connected");
    let action = support::shell_action("macos-loopback-fixed-output", script)
        .output("out", "out.txt")
        .fixed_output(expected)
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "connected");
}

/// `nc` has no way to bind and then exit, so serve in the background and let
/// a client connection end it.
fn unix_round_trip(path: &str) -> String {
    format!(
        "nc -lU {path} </dev/null >/dev/null 2>&1 & server=$!\n\
         ok=denied\n\
         for _ in 1 2 3 4 5 6 7 8 9 10; do\n\
           if nc -U {path} </dev/null >/dev/null 2>&1; then ok=connected; break; fi\n\
           sleep 0.1\n\
         done\n\
         kill $server 2>/dev/null || true\n\
         printf $ok"
    )
}

#[test]
fn unix_sockets_work_only_in_private_directories() {
    let dir = tempfile::tempdir_in("/private/tmp").unwrap();
    let host = dir.path().join("host.sock");
    let _listener = UnixListener::bind(&host).unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "({}) > private.txt\n\
         ({}) > escaped.txt\n\
         if nc -U {} </dev/null >/dev/null 2>&1; then printf leaked; else printf denied; fi > host.txt\n",
        unix_round_trip("$PWD/s"),
        unix_round_trip(&dir.path().join("new.sock").display().to_string()),
        sh_quote(&host),
    );
    let action = support::shell_action("macos-unix", script)
        .output("private", "private.txt")
        .output("escaped", "escaped.txt")
        .output("host", "host.txt")
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "private"), "connected");
    assert_eq!(output_text(&exec, &result, "escaped"), "denied");
    assert_eq!(output_text(&exec, &result, "host"), "denied");
}

#[test]
fn tests_get_a_short_private_tmpdir_that_is_removed() {
    // A store this deep leaves no room for a socket below its own TMPDIR.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("deep".repeat(25)).join(".anneal");
    let exec = LocalExecutor::new(&root).unwrap();
    let script = format!(
        "({}) > sock.txt\n\
         mkdir $TMPDIR/locked; touch $TMPDIR/locked/f; chmod 500 $TMPDIR/locked\n\
         printf %s $TMPDIR > tmp.txt\n",
        unix_round_trip("$TMPDIR/a-name-chosen-by-the-test.sock"),
    );
    let action = support::shell_action("macos-short-tmp", script)
        .output("sock", "sock.txt")
        .output("tmp", "tmp.txt")
        .test_action()
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{:?}", result.failure_output);
    assert_eq!(output_text(&exec, &result, "sock"), "connected");
    let tmp = output_text(&exec, &result, "tmp");
    assert!(tmp.starts_with("/private/tmp/anneal-tmp-"), "{tmp}");
    assert!(!Path::new(&tmp).exists(), "{tmp} was not removed");
}

#[test]
fn host_loopback_allows_localhost_and_nothing_external() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    // 192.0.2.1 is reserved for documentation. Seatbelt refuses it at once;
    // a reachable network would wait for the one second limit instead.
    let script = format!(
        "nc -z 127.0.0.1 {port} && nc -z localhost {port} && printf ok > local.txt\n\
         nc -vz -G 1 192.0.2.1 80 2> external.txt || true\n"
    );
    let action = support::shell_action("macos-host-loopback", script)
        .output("local", "local.txt")
        .output("external", "external.txt")
        .test_action()
        .cache_policy(CachePolicy::NonCacheable)
        .local_ipc(LocalIpc::HostLoopback)
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{:?}", result.failure_output);
    assert_eq!(output_text(&exec, &result, "local"), "ok");
    let external = output_text(&exec, &result, "external");
    assert!(external.contains("not permitted"), "{external:?}");
}
